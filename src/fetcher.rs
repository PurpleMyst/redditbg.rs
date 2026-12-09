use std::{
    io::{BufWriter, Write},
    path::Path,
    time::Duration,
};

use base64::prelude::*;
use eyre::{ensure, Result, WrapErr};
use futures::{stream, StreamExt};
use image::{imageops::FilterType::Lanczos3, ImageFormat};
use reqwest::{Client, Url};
use tracing::{debug, info};

use crate::{
    platform,
    utils::{get, PersistentSet},
    wallhaven, DIRS,
};

pub const CACHE_TARGET: usize = 25;
const MAX_PAGES: u32 = 4;
const MAX_PARALLEL_DOWNLOADS: usize = 4;
const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
const ASPECT_RATIO_EPSILON: f64 = 0.01;

async fn download(client: &Client, url: &Url, dir: &Path, (width, height): (u32, u32)) -> Result<()> {
    let mut response = get(client.get(url.clone())).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= MAX_IMAGE_BYTES as usize,
            "image download too large"
        );
        bytes.extend_from_slice(&chunk);
    }

    let path = dir.join(format!("{}.png", BASE64_URL_SAFE_NO_PAD.encode(url.as_str())));
    let file = tokio::task::spawn_blocking(move || -> Result<tempfile::NamedTempFile> {
        let image = image::load_from_memory(&bytes)?;
        let ratio = f64::from(image.width()) / f64::from(image.height());
        ensure!(
            (ratio - f64::from(width) / f64::from(height)).abs() <= ASPECT_RATIO_EPSILON,
            "image doesn't match display aspect ratio"
        );

        let mut file = tempfile::NamedTempFile::new_in(DIRS.data_local_dir())?;
        {
            let mut writer = BufWriter::new(&mut file);
            image
                .resize(width, height, Lanczos3)
                .write_to(&mut writer, ImageFormat::Png)?;
            writer.flush()?;
        }
        Ok(file)
    })
    .await??;
    file.persist(path)?;
    Ok(())
}

/// Fill the cache up to target, with a bounded search even when no candidates fit.
pub async fn refill(client: &Client, target: usize) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(30), refill_cache(client, target))
        .await
        .wrap_err("Wallhaven refill timed out")?
}

async fn refill_cache(client: &Client, target: usize) -> Result<()> {
    let dir = DIRS.data_local_dir().join("images");
    let mut entries = tokio::fs::read_dir(&dir).await?;
    let mut count = 0;
    while entries.next_entry().await?.is_some() {
        count += 1;
    }
    let mut remaining = target.saturating_sub(count);
    if remaining == 0 {
        return Ok(());
    }

    let screen = platform::screen_size()?;
    let downloaded = PersistentSet::new("downloaded").await?;
    for page in 1..=MAX_PAGES {
        let results = wallhaven::search(client, screen, page).await?;
        let last_page = results.last_page();
        let mut urls = results.into_urls(MAX_IMAGE_BYTES);

        while remaining > 0 {
            let batch: Vec<_> = urls.by_ref().take(remaining.min(MAX_PARALLEL_DOWNLOADS)).collect();
            if batch.is_empty() {
                break;
            }
            let mut downloads = stream::iter(batch)
                .map(|url| {
                    let dir = &dir;
                    async move {
                        if downloaded.contains(url.to_string()).await? {
                            return Ok(false);
                        }
                        if let Err(error) = download(client, &url, dir, screen).await {
                            debug!(%url, ?error, "could not cache wallpaper");
                            return Ok(false);
                        }
                        downloaded.insert(url.to_string()).await?;
                        info!(%url, "cached wallpaper");
                        Ok::<_, eyre::Report>(true)
                    }
                })
                .buffer_unordered(MAX_PARALLEL_DOWNLOADS);
            while let Some(result) = downloads.next().await {
                if result? {
                    remaining -= 1;
                }
            }
        }
        if remaining == 0 || page >= last_page {
            break;
        }
    }
    Ok(())
}
