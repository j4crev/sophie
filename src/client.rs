use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use bytes::Bytes;
use http::{Method, Request, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use serde::Serialize;
use serde::de::DeserializeOwned;

pub struct SophieClient {
    base_url: String,
    data_dir: PathBuf,
    autostart: bool,
    http: Client<HttpConnector, Full<Bytes>>,
}

impl SophieClient {
    pub fn new(base_url: String, data_dir: PathBuf, autostart: bool) -> Self {
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(Duration::from_secs(3)));
        let http = Client::builder(TokioExecutor::new()).build(connector);
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            data_dir,
            autostart,
            http,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Checks `/health` and transparently spawns a local `sophie serve` background process
    /// if the target is loopback and `autostart` is enabled.
    pub async fn ensure_running(&self) -> Result<(), String> {
        if self.ping().await {
            return Ok(());
        }
        if !self.autostart {
            return Err(format!(
                "sophie server not reachable at {} (start it with `sophie serve`)",
                self.base_url
            ));
        }
        let Some(listen) = loopback_host_port(&self.base_url) else {
            return Err(format!(
                "sophie server not reachable at {} (remote URL; not auto-starting)",
                self.base_url
            ));
        };

        // If a persistent user service (`systemd --user` / `launchd`) is installed for this
        // same `(listen, data_dir)`, start/reuse it instead of spawning a competing unmanaged
        // `sophie serve` process that could race for the exclusive `rodedb` database lock.
        let listen_check = listen.clone();
        let data_dir_check = self.data_dir.clone();
        let managed = tokio::task::spawn_blocking(move || {
            crate::service::try_start_installed_service_for(&listen_check, &data_dir_check)
        })
        .await
        .map_err(|e| format!("service check task panicked: {e}"))?;

        if let Some(res) = managed {
            res.map_err(|e| format!("failed to start installed sophie user service: {e}"))?;
            for _ in 0..50 {
                if self.ping().await {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            return Err(format!(
                "started installed sophie user service on {listen}, but `/health` did not respond within 5s"
            ));
        }

        let exe = std::env::current_exe()
            .map_err(|e| format!("cannot locate current sophie binary: {e}"))?;

        let mut cmd = Command::new(exe);
        cmd.args([
            "serve",
            "--listen",
            &listen,
            "--data-dir",
            &self.data_dir.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            // Detach into its own session so the background daemon survives CLI exit.
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
        }

        cmd.spawn()
            .map_err(|e| format!("failed to auto-start `sophie serve`: {e}"))?;

        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if self.ping().await {
                return Ok(());
            }
        }

        Err(format!(
            "auto-started `sophie serve` on {listen}, but `/health` did not respond within 5s"
        ))
    }

    pub async fn ping(&self) -> bool {
        self.health().await.is_some()
    }

    pub async fn health(&self) -> Option<serde_json::Value> {
        let url = format!("{}/health", self.base_url);
        let req = Request::builder()
            .method(Method::GET)
            .uri(&url)
            .body(Full::new(Bytes::new()))
            .ok()?;
        let resp = tokio::time::timeout(Duration::from_millis(500), self.http.request(req))
            .await
            .ok()?
            .ok()?;
        if resp.status() != StatusCode::OK {
            return None;
        }
        let bytes = resp.into_body().collect().await.ok()?.to_bytes();
        serde_json::from_slice(&bytes).ok()
    }

    pub async fn post_json<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        path: &str,
        payload: &Req,
    ) -> Result<Resp, String> {
        self.ensure_running().await?;

        let url = format!("{}{}", self.base_url, path);
        let body_bytes = serde_json::to_vec(payload)
            .map_err(|e| format!("failed serializing request for {path}: {e}"))?;

        let req = Request::builder()
            .method(Method::POST)
            .uri(&url)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body_bytes)))
            .map_err(|e| format!("failed building HTTP request: {e}"))?;

        let resp = self
            .http
            .request(req)
            .await
            .map_err(|e| format!("HTTP request to {url} failed: {e}"))?;

        let status = resp.status();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| format!("failed reading response body from {url}: {e}"))?
            .to_bytes();

        if !status.is_success() {
            let text = String::from_utf8_lossy(&bytes);
            return Err(format!("sophie server returned HTTP {status} on {path}: {text}"));
        }

        serde_json::from_slice(&bytes)
            .map_err(|e| format!("failed decoding response from {path}: {e}"))
    }
}

fn loopback_host_port(base_url: &str) -> Option<String> {
    let rest = base_url.strip_prefix("http://")?;
    let host_port = rest.split('/').next()?;
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h, p),
        None => (host_port, "80"),
    };
    match host {
        "127.0.0.1" | "localhost" => Some(format!("127.0.0.1:{port}")),
        _ => None,
    }
}
