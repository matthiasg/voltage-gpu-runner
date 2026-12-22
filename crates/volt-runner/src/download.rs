//! Resumable, streaming-verified artifact downloads.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::bundle::Artifact;

#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    #[error("artifact {name}: size mismatch (expected {expected}, got {got})")]
    Size {
        name: String,
        expected: u64,
        got: u64,
    },
    #[error("artifact {name}: sha256 mismatch (expected {expected}, got {got})")]
    Sha {
        name: String,
        expected: String,
        got: String,
    },
}

async fn hash_file(path: &Path, hasher: &mut Sha256) -> Result<u64> {
    let mut f = tokio::fs::File::open(path).await?;
    let mut buf = vec![0u8; 1 << 20];
    let mut n_total = 0u64;
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        n_total += n as u64;
    }
    Ok(n_total)
}

/// Result of a download before verification.
pub struct Fetched {
    pub part_path: PathBuf,
    pub final_path: PathBuf,
    pub size: u64,
    pub sha256: String,
    /// The final file already existed and matched; nothing was downloaded.
    pub cached: bool,
}

/// Download `url` to `dir/name.part`, resuming an existing `.part` file when
/// the server honours range requests. Hashes while streaming. A body larger
/// than the declared size is aborted early.
pub async fn fetch(
    client: &reqwest::Client,
    url: url::Url,
    token: Option<&str>,
    a: &Artifact,
    dir: &Path,
    bytes_counter: &Arc<AtomicU64>,
) -> Result<Fetched> {
    tokio::fs::create_dir_all(dir)
        .await
        .with_context(|| format!("creating {}", dir.display()))?;
    let final_path = dir.join(&a.name);
    let part_path = dir.join(format!("{}.part", a.name));
    let expected = a.sha256.to_ascii_lowercase();

    // Already complete from an earlier attempt?
    if let Ok(meta) = tokio::fs::metadata(&final_path).await {
        if meta.len() == a.size {
            let mut h = Sha256::new();
            hash_file(&final_path, &mut h).await?;
            let got = hex::encode(h.finalize());
            if got == expected {
                return Ok(Fetched {
                    part_path,
                    final_path,
                    size: a.size,
                    sha256: got,
                    cached: true,
                });
            }
        }
        let _ = tokio::fs::remove_file(&final_path).await;
    }

    let mut hasher = Sha256::new();
    let mut have = match tokio::fs::metadata(&part_path).await {
        Ok(m) if m.len() > 0 && m.len() < a.size => hash_file(&part_path, &mut hasher).await?,
        Ok(_) => {
            let _ = tokio::fs::remove_file(&part_path).await;
            0
        }
        Err(_) => 0,
    };

    let mut req = client.get(url.clone());
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if have > 0 {
        req = req.header("range", format!("bytes={have}-"));
    }
    let resp = req.send().await.with_context(|| format!("GET {url}"))?;
    let status = resp.status();
    let mut file = if have > 0 && status == reqwest::StatusCode::PARTIAL_CONTENT {
        tracing::info!(target: "volt_runner", artifact = %a.name, resume_from = have, "resuming download");
        tokio::fs::OpenOptions::new()
            .append(true)
            .open(&part_path)
            .await?
    } else if status.is_success() {
        if have > 0 {
            tracing::info!(target: "volt_runner", artifact = %a.name, "server ignored range request, restarting download");
        }
        have = 0;
        hasher = Sha256::new();
        tokio::fs::File::create(&part_path).await?
    } else {
        bail!("artifact {}: GET returned HTTP {status}", a.name);
    };

    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("artifact {}: reading body", a.name))?;
        have += chunk.len() as u64;
        if have > a.size {
            drop(file);
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(VerifyError::Size {
                name: a.name.clone(),
                expected: a.size,
                got: have,
            }
            .into());
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
        bytes_counter.fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }
    file.flush().await?;
    file.sync_all().await.ok();
    drop(file);
    Ok(Fetched {
        part_path,
        final_path,
        size: have,
        sha256: hex::encode(hasher.finalize()),
        cached: false,
    })
}

/// Compare size and SHA-256 against the manifest; on success move the
/// `.part` file into place (and mark it executable if requested).
pub async fn verify_and_commit(f: &Fetched, a: &Artifact) -> Result<PathBuf> {
    if f.size != a.size {
        // A short file keeps its .part so a later attempt can resume.
        return Err(VerifyError::Size {
            name: a.name.clone(),
            expected: a.size,
            got: f.size,
        }
        .into());
    }
    let expected = a.sha256.to_ascii_lowercase();
    if f.sha256 != expected {
        let _ = tokio::fs::remove_file(&f.part_path).await;
        return Err(VerifyError::Sha {
            name: a.name.clone(),
            expected,
            got: f.sha256.clone(),
        }
        .into());
    }
    if !f.cached {
        tokio::fs::rename(&f.part_path, &f.final_path).await?;
    }
    #[cfg(unix)]
    if a.executable {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&f.final_path, std::fs::Permissions::from_mode(0o755)).await?;
    }
    Ok(f.final_path.clone())
}

/// Unpack a verified tar / tar.gz / tar.xz archive into `dest` (blocking
/// work on a worker thread). The `tar` crate refuses entries that escape
/// `dest`. `tar.xz` is first decompressed (pure Rust) into a temporary
/// `.tar` next to the archive, which is deleted afterwards.
pub async fn unpack(archive: PathBuf, kind: String, dest: PathBuf) -> Result<()> {
    tokio::task::spawn_blocking(move || -> Result<()> {
        if dest.exists() {
            std::fs::remove_dir_all(&dest)?;
        }
        std::fs::create_dir_all(&dest)?;
        let mut tmp_tar: Option<PathBuf> = None;
        let reader: Box<dyn std::io::Read> = match kind.as_str() {
            "tar.gz" => Box::new(flate2::read::GzDecoder::new(std::fs::File::open(&archive)?)),
            "tar" => Box::new(std::fs::File::open(&archive)?),
            "tar.xz" => {
                let tmp = archive.with_extension("xz-unpacked.tar");
                {
                    let mut input =
                        std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(&archive)?);
                    let mut out =
                        std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&tmp)?);
                    lzma_rs::xz_decompress(&mut input, &mut out)
                        .map_err(|e| anyhow::anyhow!("xz decompression failed: {e:?}"))?;
                    std::io::Write::flush(&mut out)?;
                }
                tmp_tar = Some(tmp.clone());
                Box::new(std::fs::File::open(&tmp)?)
            }
            other => bail!("unsupported unpack {other}"),
        };
        let res = (|| -> Result<()> {
            let mut ar = tar::Archive::new(reader);
            ar.set_preserve_permissions(true);
            for entry in ar.entries()? {
                let mut entry = entry?;
                if !entry.unpack_in(&dest)? {
                    bail!("archive entry escapes destination: {:?}", entry.path()?);
                }
            }
            Ok(())
        })();
        if let Some(t) = tmp_tar {
            let _ = std::fs::remove_file(t);
        }
        res
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tar_bytes() -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        let data = b"lib-bytes";
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o755);
        h.set_cksum();
        b.append_data(&mut h, "pkg/lib/libx.so.13", &data[..])
            .unwrap();
        b.into_inner().unwrap()
    }

    #[tokio::test]
    async fn unpack_tar_xz() {
        let dir = std::env::temp_dir().join(format!("vr-xz-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut xz = Vec::new();
        lzma_rs::xz_compress(&mut &tar_bytes()[..], &mut xz).unwrap();
        let archive = dir.join("pkg.tar.xz");
        std::fs::write(&archive, &xz).unwrap();
        let dest = dir.join("pkg.tar.xz.d");
        unpack(archive.clone(), "tar.xz".into(), dest.clone())
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(dest.join("pkg/lib/libx.so.13")).unwrap(),
            b"lib-bytes"
        );
        // the temporary .tar is gone, the archive stays
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
