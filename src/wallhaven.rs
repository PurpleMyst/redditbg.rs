use eyre::{Result, WrapErr};
use reqwest::{Client, Url};
use serde::Deserialize;

use crate::utils::get;

const SEARCH: &str = "https://wallhaven.cc/api/v1/search";

#[derive(Deserialize)]
pub struct Page {
    data: Vec<Wallpaper>,
    meta: Meta,
}

#[derive(Deserialize)]
struct Meta {
    last_page: u32,
}

#[derive(Deserialize)]
struct Wallpaper {
    path: String,
    purity: String,
    file_size: u64,
}

impl Page {
    pub fn into_urls(self, max_bytes: u64) -> impl Iterator<Item = Url> {
        self.data.into_iter().filter_map(move |wallpaper| {
            if wallpaper.purity != "sfw" || wallpaper.file_size > max_bytes {
                return None;
            }
            let url = Url::parse(&wallpaper.path).ok()?;
            (url.scheme() == "https" && url.host_str() == Some("w.wallhaven.cc")).then_some(url)
        })
    }

    pub fn last_page(&self) -> u32 {
        self.meta.last_page
    }
}

pub async fn search(client: &Client, (width, height): (u32, u32), page: u32) -> Result<Page> {
    let (mut a, mut b) = (width, height);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let response = get(client.get(SEARCH).query(&[
        ("purity", "100".to_owned()),
        ("sorting", "date_added".to_owned()),
        ("atleast", format!("{width}x{height}")),
        ("ratios", format!("{}x{}", width / a, height / a)),
        ("page", page.to_string()),
    ]))
    .await
    .wrap_err("Wallhaven search failed")?;
    response
        .json()
        .await
        .wrap_err("Failed to read Wallhaven search results")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accepts_sfw_images_from_wallhaven_within_size_limit() {
        let page: Page = serde_json::from_str(
            r#"{"data":[
                {"path":"https://w.wallhaven.cc/full/ab/wallhaven-ab.jpg","purity":"sfw","file_size":1024},
                {"path":"https://w.wallhaven.cc/full/bc/wallhaven-bc.jpg","purity":"sketchy","file_size":512},
                {"path":"https://w.wallhaven.cc/full/cd/wallhaven-cd.jpg","purity":"sfw","file_size":2048},
                {"path":"https://other.example/image.jpg","purity":"sfw","file_size":512}
            ],"meta":{"last_page":2}}"#,
        )
        .unwrap();
        let paths: Vec<_> = page.into_urls(1024).map(|url| url.to_string()).collect();
        assert_eq!(paths, ["https://w.wallhaven.cc/full/ab/wallhaven-ab.jpg"]);
    }
}
