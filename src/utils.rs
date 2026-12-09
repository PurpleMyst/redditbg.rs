use std::{
    fmt::{Debug, Display},
    time::Duration,
};

use eyre::Result;
use reqwest::{header::RETRY_AFTER, RequestBuilder, Response, StatusCode};
use rusqlite::{params, OptionalExtension};
use tokio::sync::OnceCell;
use tracing::{debug, error, trace};

use crate::DIRS;

#[allow(clippy::needless_pass_by_value)]
pub fn report_ie(ie: deadpool_sqlite::InteractError) -> eyre::Report {
    eyre::format_err!("Interact error: {ie:?}")
}

static DB_POOL: OnceCell<deadpool_sqlite::Pool> = OnceCell::const_new();

#[derive(Clone, Copy, Debug)]
pub struct PersistentSet {
    name: &'static str,
}

impl PersistentSet {
    pub async fn new(name: &'static str) -> Result<Self> {
        let _pool = DB_POOL
            .get_or_try_init(|| async {
                let cfg = deadpool_sqlite::Config::new(DIRS.data_local_dir().join("db.sqlite3"));
                let pool = cfg.builder(deadpool_sqlite::Runtime::Tokio1)?.build()?;
                pool.get()
                    .await?
                    .interact(|conn| conn.execute_batch(include_str!("persistent_set.sql")))
                    .await
                    .map_err(report_ie)??;
                Ok::<_, eyre::Report>(pool)
            })
            .await?;
        Ok(Self { name })
    }

    pub async fn insert(&self, url: String) -> Result<()> {
        trace!(?self, ?url, "inserting into persistent set");
        let name = self.name; // so that the closure is able to Copy the static str into it
        let conn = DB_POOL.get().unwrap().get().await?;
        conn.interact(move |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO PersistentSets(name, url) VALUES (?, ?)",
                params![name, url],
            )
        })
        .await
        .map_err(report_ie)??;
        Ok(())
    }

    pub async fn contains(&self, url: String) -> Result<bool> {
        trace!(?self, ?url, "checking persistent set");
        let name = self.name;
        let conn = DB_POOL.get().unwrap().get().await?;
        Ok(conn
            .interact(move |conn| {
                conn.query_row(
                    "SELECT rowid FROM PersistentSets WHERE name = ? AND url = ?",
                    params![name, url],
                    |_| Ok(()),
                )
                .optional()
                .map(|o| o.is_some())
            })
            .await
            .map_err(report_ie)??)
    }
}

/// At most one retry for a transient failure. Never retry sooner than Retry-After.
pub(crate) async fn get(request: RequestBuilder) -> reqwest::Result<Response> {
    let response = request.try_clone().expect("GET has no streaming body").send().await;
    let delay = match &response {
        Ok(response) => {
            let status = response.status();
            if status.is_server_error()
                || status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
            {
                match response.headers().get(RETRY_AFTER) {
                    // A long or unrecognized delay is better left to the next rotation.
                    Some(value) => value
                        .to_str()
                        .ok()
                        .and_then(|value| value.parse().ok())
                        .filter(|&s| s <= 2),
                    None => Some(1),
                }
            } else {
                None
            }
        }
        Err(error) if error.is_timeout() || error.is_connect() => Some(1),
        Err(_) => None,
    };
    if let Some(seconds) = delay {
        drop(response);
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        request.send().await?.error_for_status()
    } else {
        response?.error_for_status()
    }
}

pub struct JoinOnDrop {
    handle: Option<std::thread::JoinHandle<Result<()>>>,
}

impl JoinOnDrop {
    pub fn new(handle: std::thread::JoinHandle<Result<()>>) -> Self {
        Self { handle: Some(handle) }
    }
}

impl Drop for JoinOnDrop {
    fn drop(&mut self) {
        match self.handle.take().unwrap().join() {
            Ok(Ok(())) => debug!("child thread joined"),

            Ok(Err(error)) => {
                error!(?error, "child thread returned error");
            }

            Err(error) => {
                let error: &dyn Display = if let Some(error) = error.downcast_ref::<String>() {
                    error
                } else if let Some(error) = error.downcast_ref::<&'static str>() {
                    error
                } else {
                    &"not of known type"
                };

                error!(%error, "child thread panic");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[tokio::test]
    async fn get_retries_only_transient_responses_within_wait_budget() {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        for (status, retry_after, retry) in [
            ("404 Not Found", "0", false),
            ("429 Too Many Requests", "0", true),
            ("429 Too Many Requests", "60", false),
            ("503 Service Unavailable", "0", true),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = async move {
                for status in std::iter::once(status).chain(retry.then_some("200 OK")) {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(socket.read_u8().await.unwrap());
                    }
                    socket
                        .write_all(
                            format!(
                                "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\nRetry-After: {retry_after}\r\n\r\n"
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                }
            };
            let (response, ()) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(get(client.get(url)), server)
            })
            .await
            .unwrap_or_else(|_| panic!("unexpected number of requests for {} / {}", status, retry_after));
            if retry {
                assert_eq!(response.unwrap().status(), StatusCode::OK);
            } else {
                assert_eq!(response.unwrap_err().status().unwrap().as_str(), &status[..3]);
            }
        }
    }
}
