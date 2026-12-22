//! Engine process: spawn from the manifest template, capture output, wait
//! for health, forward OpenAI-style requests.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

use crate::bundle::{render, render_value, EngineSpec};

pub struct Engine {
    pub child: Child,
    pub base_url: String,
    pub health_url: String,
}

fn free_port() -> Result<u16> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}

fn pump<R: tokio::io::AsyncRead + Unpin + Send + 'static>(r: R, stream: &'static str) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::info!(target: "engine", stream, "{line}");
        }
    });
}

pub fn spawn(
    spec: &EngineSpec,
    work_dir: &Path,
    artifacts_dir: &Path,
    paths: &HashMap<String, PathBuf>,
) -> Result<Engine> {
    let port = if spec.port == 0 {
        free_port()?
    } else {
        spec.port
    };
    // Generated files (engine config) first: the command may reference them.
    let mut paths = paths.clone();
    if !spec.files.is_empty() {
        let dir = work_dir.join("engine-files");
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        for f in &spec.files {
            paths.insert(format!("file:{}", f.name), dir.join(&f.name));
        }
        for f in &spec.files {
            let v = render_value(&f.content, port, work_dir, artifacts_dir, &paths)
                .with_context(|| format!("engine file {}", f.name))?;
            let path = dir.join(&f.name);
            std::fs::write(&path, serde_json::to_vec_pretty(&v)?)
                .with_context(|| format!("writing {}", path.display()))?;
            tracing::info!(target: "volt_runner", file = %path.display(), "engine file written");
        }
    }
    let paths = &paths;
    let argv: Vec<String> = spec
        .command
        .iter()
        .map(|t| render(t, port, work_dir, artifacts_dir, paths))
        .collect::<Result<_>>()?;
    let health_url = render(&spec.health_url, port, work_dir, artifacts_dir, paths)?;
    let base_url = match &spec.base_url {
        Some(b) => render(b, port, work_dir, artifacts_dir, paths)?,
        None => {
            let u = url::Url::parse(&health_url).context("health_url")?;
            format!(
                "{}://{}:{}",
                u.scheme(),
                u.host_str().unwrap_or("127.0.0.1"),
                u.port_or_known_default().unwrap_or(port)
            )
        }
    };
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Own process group, so stop() also reaches the engine's children
    // (e.g. a Python server that spawns the GPU process).
    #[cfg(unix)]
    cmd.process_group(0);
    for (k, v) in &spec.env {
        cmd.env(k, render(v, port, work_dir, artifacts_dir, paths)?);
    }
    // Never leak runner secrets into the engine's environment.
    for k in [
        "RUNNER_TOKEN",
        "VOLTAGE_API_KEY",
        "OTEL_EXPORTER_OTLP_HEADERS",
    ] {
        cmd.env_remove(k);
    }
    tracing::info!(target: "volt_runner", program = %argv[0], port, "starting engine");
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning engine {}", argv[0]))?;
    if let Some(o) = child.stdout.take() {
        pump(o, "stdout");
    }
    if let Some(e) = child.stderr.take() {
        pump(e, "stderr");
    }
    Ok(Engine {
        child,
        base_url: base_url.trim_end_matches('/').to_string(),
        health_url,
    })
}

impl Engine {
    /// Poll the health URL until 2xx, the process exits, or `timeout`.
    pub async fn wait_healthy(
        &mut self,
        client: &reqwest::Client,
        timeout: Duration,
    ) -> Result<()> {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait()? {
                bail!("engine exited during startup with {status}");
            }
            if let Ok(r) = client
                .get(&self.health_url)
                .timeout(Duration::from_secs(5))
                .send()
                .await
            {
                if r.status().is_success() {
                    return Ok(());
                }
            }
            if start.elapsed() > timeout {
                bail!("engine not healthy after {timeout:?}");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// SIGTERM to the engine's process group, SIGKILL after 15 s (unix);
    /// plain kill elsewhere.
    pub async fn stop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.child.id() {
            let pgid = pid as libc::pid_t;
            // SAFETY: kill(2) with a negative pid signals our own child's
            // process group; no memory is touched.
            unsafe {
                libc::kill(-pgid, libc::SIGTERM);
            }
            if tokio::time::timeout(Duration::from_secs(15), self.child.wait())
                .await
                .is_ok()
            {
                // the leader is gone; make sure no straggler keeps the GPU
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
                return;
            }
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.child.wait()).await;
    }
}

/// Map an item kind / explicit path to the engine endpoint path.
pub fn endpoint_path(kind: Option<&str>, path: Option<&str>) -> Result<String> {
    if let Some(p) = path {
        if !p.starts_with("/v1/") || p.contains("..") {
            bail!("item path must start with /v1/: {p:?}");
        }
        return Ok(p.to_string());
    }
    match kind.unwrap_or("chat") {
        "chat" => Ok("/v1/chat/completions".into()),
        "completions" => Ok("/v1/completions".into()),
        "embeddings" => Ok("/v1/embeddings".into()),
        "rerank" => Ok("/v1/rerank".into()),
        other => Err(anyhow!("unknown item kind {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn paths() {
        assert_eq!(
            super::endpoint_path(None, None).unwrap(),
            "/v1/chat/completions"
        );
        assert_eq!(
            super::endpoint_path(Some("embeddings"), None).unwrap(),
            "/v1/embeddings"
        );
        assert!(super::endpoint_path(None, Some("/admin")).is_err());
        assert!(super::endpoint_path(None, Some("/v1/../x")).is_err());
        assert!(super::endpoint_path(Some("x"), None).is_err());
    }
}
