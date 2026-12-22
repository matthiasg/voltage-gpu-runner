//! End of life: wipe the work directory, delete the machine via the
//! Voltage API, last-resort power-off.

use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

use crate::config::{DeleteSettings, WipeMode};

/// Best-effort wipe: overwrite each regular file with zeros, then delete the
/// tree. Errors are logged, never fatal.
pub async fn wipe(dir: &Path, mode: WipeMode) {
    if mode == WipeMode::None || !dir.exists() {
        return;
    }
    let dir = dir.to_path_buf();
    let res = tokio::task::spawn_blocking(move || {
        if mode == WipeMode::Overwrite {
            overwrite_tree(&dir);
        }
        std::fs::remove_dir_all(&dir)
    })
    .await;
    match res {
        Ok(Ok(())) => tracing::info!(target: "volt_runner", "work dir wiped"),
        Ok(Err(e)) => tracing::warn!(target: "volt_runner", "work dir removal failed: {e}"),
        Err(e) => tracing::warn!(target: "volt_runner", "wipe task failed: {e}"),
    }
}

fn overwrite_tree(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        let p = entry.path();
        if ft.is_dir() {
            overwrite_tree(&p);
        } else if ft.is_file() {
            if let Err(e) = overwrite_file(&p) {
                tracing::debug!(target: "volt_runner", path = %p.display(), "overwrite failed: {e}");
            }
        }
        // symlinks are not followed
    }
}

fn overwrite_file(p: &Path) -> std::io::Result<()> {
    let len = std::fs::metadata(p)?.len();
    let mut f = std::fs::OpenOptions::new().write(true).open(p)?;
    f.seek(SeekFrom::Start(0))?;
    let zeros = vec![0u8; 1 << 20];
    let mut left = len;
    while left > 0 {
        let n = left.min(zeros.len() as u64) as usize;
        f.write_all(&zeros[..n])?;
        left -= n as u64;
    }
    f.sync_all()?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted,
    DryRun,
    Failed,
}

/// `DELETE {VOLTAGE_API_URL}/api/volt/pods/{id}` with `X-API-Key`.
/// Retries a few times; on final failure powers off (root on Linux only).
pub async fn self_delete(s: &DeleteSettings) -> DeleteOutcome {
    let Some(pod) = s.voltage_pod_id.as_deref() else {
        // Without a pod id we cannot be sure we run on a rented machine, so
        // there is deliberately no power-off fallback here.
        tracing::error!(target: "volt_runner", "VOLTAGE_POD_ID not set: cannot self-delete (no power-off fallback)");
        return DeleteOutcome::Failed;
    };
    let url = format!(
        "{}/api/volt/pods/{}",
        s.voltage_api_url.trim_end_matches('/'),
        pod
    );
    if s.dry_run {
        tracing::warn!(target: "volt_runner", %url, "DRY_RUN: would DELETE {url} (no request sent)");
        return DeleteOutcome::DryRun;
    }
    if s.voltage_api_key.is_empty() {
        tracing::error!(target: "volt_runner", "VOLTAGE_API_KEY not set: cannot self-delete");
        return fallback(s).await;
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("http client");
    for attempt in 1..=4u32 {
        match client
            .delete(&url)
            .header("X-API-Key", s.voltage_api_key.expose())
            .send()
            .await
        {
            // 404 is NOT treated as success: if we are still running, the pod id
            // is probably wrong, so we fall through to the power-off fallback.
            Ok(r) if r.status().is_success() => {
                tracing::info!(target: "volt_runner", status = r.status().as_u16(), "self-delete accepted");
                return DeleteOutcome::Deleted;
            }
            Ok(r) => {
                tracing::warn!(target: "volt_runner", attempt, status = r.status().as_u16(), "self-delete rejected")
            }
            Err(e) => {
                tracing::warn!(target: "volt_runner", attempt, "self-delete request failed: {e}")
            }
        }
        tokio::time::sleep(Duration::from_secs(2u64.pow(attempt))).await;
    }
    tracing::error!(target: "volt_runner", "self-delete failed after retries");
    fallback(s).await
}

#[cfg(target_os = "linux")]
fn is_root() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(2).map(|e| e == "0"))
        })
        .unwrap_or(false)
}

async fn fallback(s: &DeleteSettings) -> DeleteOutcome {
    if s.dry_run || !s.shutdown_fallback {
        tracing::warn!(target: "volt_runner", "power-off fallback skipped (DRY_RUN or SHUTDOWN_FALLBACK=false)");
        return DeleteOutcome::Failed;
    }
    #[cfg(target_os = "linux")]
    {
        if is_root() {
            tracing::error!(target: "volt_runner", "last resort: shutdown -h now");
            let _ = std::process::Command::new("shutdown")
                .args(["-h", "now"])
                .status();
        } else {
            tracing::error!(target: "volt_runner", "not root: cannot power off; rely on the provider-side hard stop");
        }
    }
    #[cfg(not(target_os = "linux"))]
    tracing::error!(target: "volt_runner", "power-off fallback is Linux-only; nothing done");
    DeleteOutcome::Failed
}
