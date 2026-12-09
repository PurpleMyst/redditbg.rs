#![recursion_limit = "512"]
#![cfg_attr(all(not(debug_assertions), windows), windows_subsystem = "windows")]

use std::{
    convert::Infallible,
    fs,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, TrySendError},
    time::{Duration, Instant},
};

use directories::ProjectDirs;
use eyre::{Result, WrapErr};
use image::ImageFormat;
use reqwest::Client;
use tokio::runtime::Runtime;
use tracing::{debug, error, info, warn, Level};

static DIRS: once_cell::sync::Lazy<ProjectDirs> = once_cell::sync::Lazy::new(|| {
    ProjectDirs::from("it", "PurpleMyst", env!("CARGO_PKG_NAME")).expect("could not create ProjectDirs")
});

mod utils;

mod wallhaven;

mod fetcher;

mod picker;

mod platform;

#[tracing::instrument(skip_all)]
fn set_next_background(runtime: &Runtime, client: &Client, path: &Path) -> Result<()> {
    let picked = match picker::pick() {
        Ok(img) => img,
        Err(error) if error.is::<picker::NoValidImage>() => {
            runtime.block_on(fetcher::refill(client, 1))?;
            picker::pick().wrap_err("No new wallpaper available from Wallhaven")?
        }
        Err(error) => return Err(error),
    };

    // The clipboard reader must see either the previous complete PNG or the new one.
    let mut file = tempfile::NamedTempFile::new_in(DIRS.cache_dir())?;
    {
        let mut writer = BufWriter::new(&mut file);
        picked.write_to(&mut writer, ImageFormat::Png)?;
        writer.flush()?;
    }
    file.persist(path)?;
    platform::set_background(path)
}

fn setup_dirs() -> Result<PathBuf> {
    use std::fs::create_dir_all;
    create_dir_all(DIRS.cache_dir())?;
    create_dir_all(DIRS.data_local_dir().join("images"))?;
    create_dir_all(DIRS.data_local_dir().join("logs"))?;
    let icon_path = DIRS.cache_dir().join("icon.ico");
    fs::write(&icon_path, include_bytes!("icon.ico"))?;
    Ok(icon_path)
}

fn setup_tracing(icon_path: &Path) {
    use tracing_subscriber::prelude::*;

    let file = std::sync::Mutex::new(file_rotator::RotatingFile::new(
        env!("CARGO_PKG_NAME"),
        DIRS.data_local_dir().join("logs"),
        file_rotator::RotationPeriod::Interval(std::time::Duration::from_secs(60 * 60 * 24)),
        std::num::NonZeroUsize::new(128).unwrap(),
        file_rotator::Compression::Zstd { level: 0 },
    ));

    let notifier = platform::Notifier {
        title: env!("CARGO_PKG_NAME").into(),
        icon: icon_path.into(),
    }
    .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
        metadata.is_event() && (*metadata.level() == Level::ERROR || metadata.target().ends_with("notification"))
    }));

    let filter = tracing_subscriber::filter::Targets::new()
        .with_default(tracing::Level::INFO)
        .with_target("redditbg", tracing::level_filters::STATIC_MAX_LEVEL);

    let fmt = tracing_subscriber::fmt::layer().event_format(tracing_subscriber::fmt::format().pretty());

    let bunyan = tracing_bunyan_formatter::JsonStorageLayer.and_then(
        tracing_bunyan_formatter::BunyanFormattingLayer::new(env!("CARGO_PKG_NAME").into(), file),
    );

    tracing_subscriber::registry()
        .with(fmt.and_then(bunyan).with_filter(filter))
        .with(notifier)
        .init();
}

fn setup_client() -> Result<Client> {
    Client::builder()
        .user_agent(concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(8))
        .connect_timeout(Duration::from_secs(4))
        .build()
        .wrap_err("Failed to create client")
}

enum Message {
    ChangeNow,
    CopyImage,
    Quit,
}

fn setup_systray(icon_path: &Path) -> Result<(utils::JoinOnDrop, Receiver<Message>)> {
    let mut app = systray::Application::new()?;

    let (tx, rx) = channel();

    // systray 0.4 casts UTF-8 bytes to UTF-16 code units; keep the tooltip ASCII.
    app.set_tooltip("redditbg")?;

    {
        let tx = tx.clone();
        app.add_menu_item("Change now", move |_app| -> Result<(), Infallible> {
            info!(payload = "change now", "sending message");

            if let Err(error) = tx.send(Message::ChangeNow) {
                let error = eyre::Report::from(error);
                error!(?error, "could not send message");
            }

            Ok(())
        })?;
    }

    {
        let tx = tx.clone();
        app.add_menu_item("Copy background to clipboard", move |_app| -> Result<(), Infallible> {
            info!(payload = "copy image", "sending message");

            if let Err(error) = tx.send(Message::CopyImage) {
                let error = eyre::Report::from(error);
                error!(?error, "could not send message");
            }

            Ok(())
        })?;
    }

    app.add_menu_item("Quit", move |app| -> Result<(), Infallible> {
        info!(payload = "quit", "sending message");

        // at this point i'm praying this works
        if let Err(error) = app.shutdown() {
            let error = eyre::Report::from(error);
            error!(?error, "shutdown failed");
        }
        app.quit();

        if let Err(error) = tx.send(Message::Quit) {
            let error = eyre::Report::from(error);
            error!(?error, "could not send message");
        }

        Ok(())
    })?;

    // This should really support Path.. grumble grumble..
    app.set_icon_from_file(
        icon_path
            .to_str()
            .ok_or_else(|| eyre::eyre!("Icon path is not valid UTF-8"))?,
    )?;

    let handle = std::thread::Builder::new()
        .name("systray".to_owned())
        .spawn(move || app.wait_for_message().map_err(eyre::Error::from))?;

    Ok((utils::JoinOnDrop::new(handle), rx))
}

fn main() -> Result<()> {
    let icon_path = setup_dirs()?;
    setup_tracing(&icon_path);
    let client = setup_client()?;
    let runtime = Runtime::new()?;
    let path = DIRS.cache_dir().join("background.png");
    let worker_path = path.clone();

    // Only the worker changes wallpaper. Keep at most one pending rotation while it is busy.
    let (rotate, rotations) = sync_channel(1);
    std::thread::Builder::new().name("wallpaper".into()).spawn(move || {
        while rotations.recv().is_ok() {
            match set_next_background(&runtime, &client, &worker_path) {
                Ok(()) => info!("set background successfully"),
                Err(error) => {
                    error!(?error, "error while finding new background");
                    continue;
                }
            }
            if let Err(error) = runtime.block_on(fetcher::refill(&client, fetcher::CACHE_TARGET)) {
                warn!(?error, "could not refill wallpaper cache");
            }
        }
    })?;

    let (_guard, messages) = setup_systray(&icon_path)?;
    let interval = Duration::from_secs(60 * 60);
    let mut next_rotation = Instant::now() + interval;
    rotate.send(())?;
    loop {
        match messages.recv_timeout(next_rotation.saturating_duration_since(Instant::now())) {
            Ok(Message::ChangeNow) | Err(RecvTimeoutError::Timeout) => {
                match rotate.try_send(()) {
                    Ok(()) => {}
                    Err(TrySendError::Full(())) => debug!("wallpaper change already queued"),
                    Err(TrySendError::Disconnected(())) => {
                        error!("wallpaper worker stopped");
                    }
                }
                next_rotation = Instant::now() + interval;
            }
            Ok(Message::CopyImage) => {
                match image::open(&path)
                    .map_err(eyre::Error::from)
                    .and_then(|img| platform::copy_image(&img))
                {
                    Ok(()) => info!(target: "notification", "copied image"),
                    Err(error) => error!(?error, "copy image error"),
                }
            }
            Ok(Message::Quit) => break,
            Err(RecvTimeoutError::Disconnected) => {
                error!("sys tray hung up");
                break;
            }
        }
    }

    Ok(())
}
