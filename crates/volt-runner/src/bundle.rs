//! Bundle manifest: which artifacts to fetch and how to start the engine.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    #[serde(default = "one")]
    pub schema: u32,
    pub artifacts: Vec<Artifact>,
    pub engine: EngineSpec,
}

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Artifact {
    /// File name inside WORK_DIR/artifacts; `[A-Za-z0-9._-]` only.
    pub name: String,
    /// Absolute http(s) URL, or relative to the manifest URL.
    pub url: String,
    /// Lower-case hex SHA-256 of the downloaded file (before unpacking).
    pub sha256: String,
    /// Exact size in bytes.
    pub size: u64,
    #[serde(default)]
    pub executable: bool,
    /// `"tar"`, `"tar.gz"` or `"tar.xz"`: unpack into `WORK_DIR/artifacts/<name>.d/`.
    #[serde(default)]
    pub unpack: Option<String>,
    /// Optional sub-directory of `WORK_DIR/artifacts` (`a/b`, segments
    /// `[A-Za-z0-9._-]`). The artifact is then referenced as `{artifact:DIR/NAME}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
}

impl Artifact {
    /// Placeholder key: `NAME`, or `DIR/NAME` when `dir` is set.
    pub fn key(&self) -> String {
        match &self.dir {
            Some(d) => format!("{d}/{}", self.name),
            None => self.name.clone(),
        }
    }
}

/// A file the runner writes before starting the engine (e.g. the engine's
/// own config). String values in `content` are rendered like the command;
/// a string that is exactly `"{port}"` becomes a JSON number.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineFile {
    /// File name under `WORK_DIR/engine-files/`, `[A-Za-z0-9._-]` only.
    pub name: String,
    /// JSON content (written pretty-printed).
    pub content: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineSpec {
    /// argv template (no shell). Placeholders: `{artifact:NAME}`, `{port}`,
    /// `{work_dir}`, `{artifacts_dir}`.
    pub command: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Fixed port, or 0 = pick a free loopback port.
    #[serde(default)]
    pub port: u16,
    /// e.g. `http://127.0.0.1:{port}/health`
    pub health_url: String,
    /// e.g. `http://127.0.0.1:{port}`; defaults to scheme+host+port of health_url.
    #[serde(default)]
    pub base_url: Option<String>,
    /// Time allowed from spawn to healthy, humantime ("15m"). Default 20m.
    #[serde(default)]
    pub startup_timeout: Option<String>,
    /// Files written to `WORK_DIR/engine-files/` before the engine starts;
    /// referenced as `{file:NAME}`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<EngineFile>,
}

pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        bail!("invalid artifact name {name:?}");
    }
    Ok(())
}

/// Validate a relative directory: one or more `/`-separated valid names.
pub fn validate_dir(dir: &str) -> Result<()> {
    if dir.is_empty() {
        bail!("empty artifact dir");
    }
    for seg in dir.split('/') {
        validate_name(seg).map_err(|_| anyhow!("invalid artifact dir {dir:?}"))?;
    }
    Ok(())
}

impl Manifest {
    pub fn validate(&self) -> Result<()> {
        if self.schema != 1 {
            bail!("unsupported manifest schema {}", self.schema);
        }
        let mut seen = std::collections::HashSet::new();
        for a in &self.artifacts {
            validate_name(&a.name)?;
            if let Some(d) = &a.dir {
                validate_dir(d)?;
            }
            if !seen.insert(a.key()) {
                bail!("duplicate artifact name {}", a.key());
            }
            if a.sha256.len() != 64 || !a.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!("artifact {}: sha256 must be 64 hex chars", a.name);
            }
            match a.unpack.as_deref() {
                None | Some("tar") | Some("tar.gz") | Some("tar.xz") => {}
                Some(o) => bail!("artifact {}: unsupported unpack {o:?}", a.name),
            }
        }
        if self.engine.command.is_empty() {
            bail!("engine.command is empty");
        }
        let mut files = std::collections::HashSet::new();
        for f in &self.engine.files {
            validate_name(&f.name)?;
            if !files.insert(f.name.as_str()) {
                bail!("duplicate engine file {}", f.name);
            }
        }
        Ok(())
    }

    pub fn startup_timeout(&self) -> Result<Duration> {
        match &self.engine.startup_timeout {
            Some(s) => crate::config::parse_duration(s),
            None => Ok(Duration::from_secs(20 * 60)),
        }
    }
}

/// Load the manifest from a URL or a local path, optionally pinning its SHA-256.
/// Returns the manifest and the base URL used to resolve relative artifact URLs.
pub async fn load(
    client: &reqwest::Client,
    source: &str,
    token: &str,
    pin: Option<&str>,
) -> Result<(Manifest, Option<url::Url>)> {
    let (bytes, base) = if source.starts_with("http://") || source.starts_with("https://") {
        let u = url::Url::parse(source).context("BUNDLE url")?;
        let resp = client
            .get(u.clone())
            .bearer_auth(token)
            .send()
            .await
            .context("fetching bundle manifest")?;
        if !resp.status().is_success() {
            bail!("bundle manifest fetch returned HTTP {}", resp.status());
        }
        (resp.bytes().await?.to_vec(), Some(u))
    } else {
        (
            tokio::fs::read(source)
                .await
                .with_context(|| format!("reading bundle manifest {source}"))?,
            None,
        )
    };
    if let Some(pin) = pin {
        let got = hex::encode(Sha256::digest(&bytes));
        if !got.eq_ignore_ascii_case(pin) {
            bail!("bundle manifest sha256 mismatch: expected {pin}, got {got}");
        }
    }
    let m: Manifest = serde_json::from_slice(&bytes).context("parsing bundle manifest")?;
    m.validate()?;
    Ok((m, base))
}

pub fn resolve_url(base: Option<&url::Url>, u: &str) -> Result<url::Url> {
    if u.starts_with("http://") || u.starts_with("https://") {
        return Ok(url::Url::parse(u)?);
    }
    match base {
        Some(b) => Ok(b.join(u)?),
        None => Err(anyhow!(
            "artifact url {u:?} is relative but the manifest was loaded from a local path"
        )),
    }
}

/// Substitute placeholders in a template string.
pub fn render(
    tpl: &str,
    port: u16,
    work_dir: &Path,
    artifacts_dir: &Path,
    paths: &HashMap<String, PathBuf>,
) -> Result<String> {
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after
            .find('}')
            .ok_or_else(|| anyhow!("unclosed '{{' in template {tpl:?}"))?;
        let key = &after[..end];
        let val = match key {
            "port" => port.to_string(),
            "work_dir" => work_dir.display().to_string(),
            "artifacts_dir" => artifacts_dir.display().to_string(),
            k if k.starts_with("artifact:") => {
                let name = &k["artifact:".len()..];
                paths
                    .get(name)
                    .ok_or_else(|| anyhow!("template references unknown artifact {name:?}"))?
                    .display()
                    .to_string()
            }
            // Generated engine files live in the same map under "file:NAME".
            k if k.starts_with("file:") => paths
                .get(k)
                .ok_or_else(|| anyhow!("template references unknown file {:?}", &k[5..]))?
                .display()
                .to_string(),
            other => bail!("unknown placeholder {{{other}}} in template"),
        };
        out.push_str(&val);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Render every string inside a JSON value. A string that is exactly
/// `"{port}"` becomes a number, so engine configs get a numeric port.
pub fn render_value(
    v: &serde_json::Value,
    port: u16,
    work_dir: &Path,
    artifacts_dir: &Path,
    paths: &HashMap<String, PathBuf>,
) -> Result<serde_json::Value> {
    use serde_json::Value;
    Ok(match v {
        Value::String(s) if s == "{port}" => Value::from(port),
        Value::String(s) => Value::String(render(s, port, work_dir, artifacts_dir, paths)?),
        Value::Array(a) => Value::Array(
            a.iter()
                .map(|x| render_value(x, port, work_dir, artifacts_dir, paths))
                .collect::<Result<_>>()?,
        ),
        Value::Object(o) => {
            let mut out = serde_json::Map::new();
            for (k, x) in o {
                out.insert(
                    k.clone(),
                    render_value(x, port, work_dir, artifacts_dir, paths)?,
                );
            }
            Value::Object(out)
        }
        other => other.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_placeholders() {
        let mut p = HashMap::new();
        p.insert(
            "model".to_string(),
            PathBuf::from("/w/artifacts/model.gguf"),
        );
        let s = render(
            "--model={artifact:model} --port {port} {work_dir}",
            8080,
            Path::new("/w"),
            Path::new("/w/artifacts"),
            &p,
        )
        .unwrap();
        assert_eq!(s, "--model=/w/artifacts/model.gguf --port 8080 /w");
        assert!(render("{artifact:nope}", 1, Path::new("/"), Path::new("/"), &p).is_err());
        assert!(render("{bogus}", 1, Path::new("/"), Path::new("/"), &p).is_err());
        assert!(render("{port", 1, Path::new("/"), Path::new("/"), &p).is_err());
    }

    #[test]
    fn render_files_and_json() {
        let mut p = HashMap::new();
        p.insert("w.bin".to_string(), PathBuf::from("/w/artifacts/w.bin"));
        p.insert(
            "file:cfg.json".to_string(),
            PathBuf::from("/w/engine-files/cfg.json"),
        );
        let s = render(
            "--config {file:cfg.json}",
            1,
            Path::new("/w"),
            Path::new("/w/artifacts"),
            &p,
        )
        .unwrap();
        assert_eq!(s, "--config /w/engine-files/cfg.json");
        assert!(render("{file:nope}", 1, Path::new("/"), Path::new("/"), &p).is_err());
        let v = serde_json::json!({"server": {"port": "{port}", "host": "127.0.0.1"},
            "models": [{"model": "{artifact:w.bin}", "kv": "int8", "max": 8}]});
        let r = render_value(&v, 8123, Path::new("/w"), Path::new("/w/artifacts"), &p).unwrap();
        assert_eq!(r["server"]["port"], serde_json::json!(8123));
        assert_eq!(r["models"][0]["model"], "/w/artifacts/w.bin");
        assert_eq!(r["models"][0]["max"], 8);
    }

    #[test]
    fn dirs() {
        assert!(validate_dir("qwen/tokenizer-compat").is_ok());
        assert!(validate_dir("a/../b").is_err());
        assert!(validate_dir("/abs").is_err());
        assert!(validate_dir("").is_err());
    }

    #[test]
    fn names() {
        assert!(validate_name("model-q4.gguf").is_ok());
        assert!(validate_name("../etc").is_err());
        assert!(validate_name("a/b").is_err());
        assert!(validate_name("..").is_err());
    }

    #[test]
    fn relative_urls() {
        let b = url::Url::parse("https://hub.example/bundles/b1/manifest.json").unwrap();
        assert_eq!(
            resolve_url(Some(&b), "model.gguf").unwrap().as_str(),
            "https://hub.example/bundles/b1/model.gguf"
        );
        assert!(resolve_url(None, "model.gguf").is_err());
    }
}
