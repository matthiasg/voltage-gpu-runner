//! Model catalog: which engines exist (pinned builds plus an upstream
//! fallback), which models run on them (pinned weights), and how to start
//! each. With `MODEL=<id>` the runner loads the catalog, gathers machine
//! facts ([`crate::preflight`]), and [`plan`] turns catalog + facts into an
//! ordinary bundle [`Manifest`] holding only the files this model needs, or
//! refuses with a preflight error before anything large is downloaded.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::bundle::{validate_dir, validate_name, Artifact, EngineSpec, Manifest};
use crate::config::EngineFallback;
use crate::preflight::{cmp_version, Facts};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Catalog {
    pub schema: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub engines: BTreeMap<String, EngineDef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cublas: Option<CublasDef>,
    pub models: BTreeMap<String, ModelDef>,
}

/// An artifact as listed in the catalog. CI-built artifacts are listed in
/// the repository's template with `sha256`/`size` = null and a `{release}`
/// URL; the release job fills them in. The runner refuses unpinned entries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatArtifact {
    pub name: String,
    pub url: String,
    pub sha256: Option<String>,
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub executable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpack: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Disk space after unpacking (estimate), for the disk check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpacked_size: Option<u64>,
}

impl CatArtifact {
    pub fn key(&self) -> String {
        match &self.dir {
            Some(d) => format!("{d}/{}", self.name),
            None => self.name.clone(),
        }
    }

    pub fn to_artifact(&self) -> Result<Artifact> {
        let (Some(sha), Some(size)) = (&self.sha256, self.size) else {
            bail!(
                "artifact {} is not pinned (no sha256/size): this catalog is the repository template; use the catalog.json attached to a release",
                self.key()
            );
        };
        if self.url.contains("{release}") {
            bail!(
                "artifact {} has a template URL; use the catalog.json attached to a release",
                self.key()
            );
        }
        Ok(Artifact {
            name: self.name.clone(),
            url: self.url.clone(),
            sha256: sha.to_ascii_lowercase(),
            size,
            executable: self.executable,
            unpack: self.unpack.clone(),
            dir: self.dir.clone(),
        })
    }

    /// Bytes on disk: the download plus the unpacked tree (estimated as 3x
    /// the archive when not given).
    pub fn disk_bytes(&self) -> u64 {
        let size = self.size.unwrap_or(0);
        let unpacked = match (&self.unpack, self.unpacked_size) {
            (None, _) => 0,
            (Some(_), Some(u)) => u,
            (Some(_), None) => size.saturating_mul(3),
        };
        size.saturating_add(unpacked)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceRef {
    pub repo: String,
    pub commit: String,
}

/// Refuse drivers with `min <= version < below`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BadDriver {
    pub min: String,
    pub below: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineDef {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceRef>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub experimental: bool,
    /// Lowest NVIDIA driver (Linux) the engine supports.
    pub min_driver: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bad_drivers: Vec<BadDriver>,
    /// GPU compute capabilities the builds contain code for, e.g. `["12.0"]`.
    pub compute_caps: Vec<String>,
    /// In order of preference; the first whose CPU flags the machine has wins.
    pub builds: Vec<EngineBuild>,
    /// Shared extra artifacts (e.g. a Python runtime), needed by every build.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub support: Vec<CatArtifact>,
    /// `{var:NAME}` values available to model templates.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vars: BTreeMap<String, String>,
    /// Download the catalog's cuBLAS when the machine has none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_cublas: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineBuild {
    pub id: String,
    /// `/proc/cpuinfo` flags this build needs (e.g. avx512f).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cpu_flags: Vec<String>,
    /// The upstream build used when the CPU lacks a preferred build's flags.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fallback: bool,
    pub artifact: CatArtifact,
    /// Build-specific `{var:NAME}` values (override the engine's).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vars: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CublasDef {
    pub version: String,
    /// Library files whose presence means "cuBLAS is installed".
    pub libs: Vec<String>,
    pub artifact: CatArtifact,
    /// Directory inside the unpacked archive that holds the libraries.
    pub lib_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelDef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub engine: String,
    pub engine_version: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub experimental: bool,
    pub min_vram_mib: u64,
    pub weights: Vec<CatArtifact>,
    /// Engine start template (command, env, health URL, generated files).
    /// Placeholders: everything of the bundle manifest plus `{var:NAME}`.
    pub serve: EngineSpec,
    /// Parallel hub workers when `CONCURRENCY` is not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<usize>,
}

impl Catalog {
    pub fn validate(&self) -> Result<()> {
        if self.schema != 1 {
            bail!("unsupported catalog schema {}", self.schema);
        }
        for (id, e) in &self.engines {
            if e.builds.is_empty() {
                bail!("engine {id} has no builds");
            }
            for b in &e.builds {
                check_cat_artifact(&b.artifact)?;
            }
            for a in &e.support {
                check_cat_artifact(a)?;
            }
        }
        if let Some(c) = &self.cublas {
            check_cat_artifact(&c.artifact)?;
            validate_dir(&c.lib_dir)?;
        }
        for (id, m) in &self.models {
            if !self.engines.contains_key(&m.engine) {
                bail!("model {id} uses unknown engine {}", m.engine);
            }
            for w in &m.weights {
                check_cat_artifact(w)?;
            }
        }
        Ok(())
    }
}

fn check_cat_artifact(a: &CatArtifact) -> Result<()> {
    validate_name(&a.name)?;
    if let Some(d) = &a.dir {
        validate_dir(d)?;
    }
    if let Some(s) = &a.sha256 {
        if s.len() != 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("artifact {}: sha256 must be 64 hex chars", a.key());
        }
    }
    Ok(())
}

/// Fetch and parse the catalog from a URL or a local path. `token` is sent
/// only when given (the caller decides whether the origin is trusted).
pub async fn load(
    client: &reqwest::Client,
    source: &str,
    token: Option<&str>,
    pin: Option<&str>,
) -> Result<Catalog> {
    let bytes = if source.starts_with("http://") || source.starts_with("https://") {
        let mut req = client.get(source);
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await.context("fetching catalog")?;
        if !resp.status().is_success() {
            bail!("catalog fetch returned HTTP {}", resp.status());
        }
        resp.bytes().await?.to_vec()
    } else {
        tokio::fs::read(source)
            .await
            .with_context(|| format!("reading catalog {source}"))?
    };
    if let Some(pin) = pin {
        let got = hex::encode(Sha256::digest(&bytes));
        if !got.eq_ignore_ascii_case(pin) {
            bail!("catalog sha256 mismatch: expected {pin}, got {got}");
        }
    }
    let c: Catalog = serde_json::from_slice(&bytes).context("parsing catalog")?;
    c.validate()?;
    Ok(c)
}

/// The outcome of a successful preflight: what to download and run.
#[derive(Debug, Clone)]
pub struct Plan {
    pub manifest: Manifest,
    pub model: String,
    pub engine: String,
    pub engine_version: String,
    pub build_id: String,
    pub fallback_used: bool,
    pub cublas_download: bool,
    pub concurrency: Option<usize>,
    pub disk_needed: u64,
    pub notes: Vec<String>,
}

/// Disk headroom on top of the artifacts (engine logs, caches, configs).
pub const DISK_MARGIN: u64 = 2 * 1024 * 1024 * 1024;

/// Replace `{var:NAME}` in a template.
fn subst_vars(s: &str, vars: &BTreeMap<String, String>) -> Result<String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("{var:") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 5..];
        let end = after
            .find('}')
            .ok_or_else(|| anyhow!("unclosed {{var: in {s:?}"))?;
        let name = &after[..end];
        out.push_str(
            vars.get(name)
                .ok_or_else(|| anyhow!("unknown variable {{var:{name}}}"))?,
        );
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn subst_value(
    v: &serde_json::Value,
    vars: &BTreeMap<String, String>,
) -> Result<serde_json::Value> {
    use serde_json::Value;
    Ok(match v {
        Value::String(s) => Value::String(subst_vars(s, vars)?),
        Value::Array(a) => Value::Array(
            a.iter()
                .map(|x| subst_value(x, vars))
                .collect::<Result<_>>()?,
        ),
        Value::Object(o) => {
            let mut m = serde_json::Map::new();
            for (k, x) in o {
                m.insert(k.clone(), subst_value(x, vars)?);
            }
            Value::Object(m)
        }
        other => other.clone(),
    })
}

/// Decide, from catalog and machine facts, whether and how `model` can run.
/// Every refusal is an error whose message starts with what failed; nothing
/// has been downloaded at this point. `ld_library_path` is the runner's own
/// `LD_LIBRARY_PATH`, kept behind the cuBLAS directory.
pub fn plan(
    cat: &Catalog,
    model: &str,
    facts: &Facts,
    fallback: EngineFallback,
    ld_library_path: Option<&str>,
) -> Result<Plan> {
    let m = cat.models.get(model).ok_or_else(|| {
        anyhow!(
            "unknown model {model:?}; the catalog has: {}",
            cat.models.keys().cloned().collect::<Vec<_>>().join(", ")
        )
    })?;
    let e = cat
        .engines
        .get(&m.engine)
        .ok_or_else(|| anyhow!("model {model} uses unknown engine {}", m.engine))?;
    if e.version != m.engine_version {
        bail!(
            "model {model} needs {} {} but the catalog has {}",
            m.engine,
            m.engine_version,
            e.version
        );
    }
    let mut notes = Vec::new();
    if m.experimental || e.experimental {
        notes.push(format!(
            "model {model} / engine {} is experimental",
            m.engine
        ));
    }

    // GPU and driver: the engine runs on the first GPU.
    let gpu = facts
        .gpus
        .first()
        .ok_or_else(|| anyhow!("no NVIDIA GPU found"))?;
    if cmp_version(&gpu.driver, &e.min_driver).is_lt() {
        bail!(
            "NVIDIA driver {} is older than {} required by {} {}",
            gpu.driver,
            e.min_driver,
            m.engine,
            e.version
        );
    }
    for b in &e.bad_drivers {
        if cmp_version(&gpu.driver, &b.min).is_ge() && cmp_version(&gpu.driver, &b.below).is_lt() {
            bail!(
                "NVIDIA driver {} is refused (>= {}, < {}): {}",
                gpu.driver,
                b.min,
                b.below,
                b.reason
            );
        }
    }
    if !e
        .compute_caps
        .iter()
        .any(|c| cmp_version(c, &gpu.compute_cap).is_eq())
    {
        bail!(
            "GPU {} has compute capability {}, {} builds contain code for {} only",
            gpu.name,
            gpu.compute_cap,
            m.engine,
            e.compute_caps.join(", ")
        );
    }
    if gpu.memory_total_mib < m.min_vram_mib {
        bail!(
            "GPU {} has {} MiB VRAM, model {model} needs at least {} MiB",
            gpu.name,
            gpu.memory_total_mib,
            m.min_vram_mib
        );
    }

    // Engine build by CPU flags.
    let has_flags = |b: &EngineBuild| b.cpu_flags.iter().all(|f| facts.cpu_flags.contains(f));
    let missing = |b: &EngineBuild| -> Vec<String> {
        b.cpu_flags
            .iter()
            .filter(|f| !facts.cpu_flags.contains(*f))
            .cloned()
            .collect()
    };
    let preferred: Vec<&EngineBuild> = e.builds.iter().filter(|b| !b.fallback).collect();
    let fallback_build = e.builds.iter().find(|b| b.fallback && has_flags(b));
    let (build, fallback_used) = match fallback {
        EngineFallback::Always => (
            fallback_build.ok_or_else(|| {
                anyhow!(
                    "ENGINE_FALLBACK=always but engine {} has no usable fallback build",
                    m.engine
                )
            })?,
            true,
        ),
        _ => match preferred.iter().find(|b| has_flags(b)) {
            Some(b) => (*b, false),
            None => {
                let why = preferred
                    .iter()
                    .map(|b| format!("{} needs {}", b.id, missing(b).join(",")))
                    .collect::<Vec<_>>()
                    .join("; ");
                if fallback == EngineFallback::None {
                    bail!("CPU lacks the flags of every optimized build ({why}) and ENGINE_FALLBACK=none");
                }
                let b = fallback_build.ok_or_else(|| {
                    anyhow!("CPU lacks the flags of every optimized build ({why}) and engine {} has no fallback build", m.engine)
                })?;
                notes.push(format!(
                    "CPU lacks flags ({why}): using fallback build {}",
                    b.id
                ));
                (b, true)
            }
        },
    };

    // Artifacts: engine build, support files, cuBLAS (only if missing), weights.
    let mut cat_artifacts: Vec<&CatArtifact> = vec![&build.artifact];
    cat_artifacts.extend(e.support.iter());
    let mut env_extra: BTreeMap<String, String> = BTreeMap::new();
    let mut cublas_download = false;
    if e.needs_cublas && !facts.cublas_present {
        let c = cat.cublas.as_ref().ok_or_else(|| {
            anyhow!(
                "libcublas 13 is missing on this machine and the catalog lists no cuBLAS download"
            )
        })?;
        if c.artifact.unpack.is_none() {
            bail!("catalog cuBLAS artifact must be an archive (unpack)");
        }
        cat_artifacts.push(&c.artifact);
        let dir = format!("{{artifact:{}}}/{}", c.artifact.key(), c.lib_dir);
        let ld = match ld_library_path.filter(|s| !s.is_empty()) {
            Some(old) => format!("{dir}:{old}"),
            None => dir,
        };
        env_extra.insert("LD_LIBRARY_PATH".into(), ld);
        cublas_download = true;
        notes.push(format!(
            "cuBLAS {} not found on the machine: downloading it",
            c.version
        ));
    }
    cat_artifacts.extend(m.weights.iter());

    let mut artifacts = Vec::with_capacity(cat_artifacts.len());
    let mut seen = BTreeSet::new();
    for a in &cat_artifacts {
        if !seen.insert(a.key()) {
            bail!("duplicate artifact {} in the plan", a.key());
        }
        artifacts.push(a.to_artifact()?);
    }

    let disk_needed = cat_artifacts
        .iter()
        .map(|a| a.disk_bytes())
        .fold(DISK_MARGIN, u64::saturating_add);
    if facts.disk_free_bytes < disk_needed {
        bail!(
            "not enough disk space in WORK_DIR: {:.1} GiB free, {:.1} GiB needed",
            facts.disk_free_bytes as f64 / (1u64 << 30) as f64,
            disk_needed as f64 / (1u64 << 30) as f64
        );
    }

    // Engine spec with {var:...} resolved.
    let mut vars = e.vars.clone();
    vars.extend(build.vars.clone());
    let s = &m.serve;
    let mut env = BTreeMap::new();
    for (k, v) in &s.env {
        env.insert(k.clone(), subst_vars(v, &vars)?);
    }
    for (k, v) in env_extra {
        env.insert(k, v);
    }
    let spec = EngineSpec {
        command: s
            .command
            .iter()
            .map(|c| subst_vars(c, &vars))
            .collect::<Result<_>>()?,
        env,
        port: s.port,
        health_url: subst_vars(&s.health_url, &vars)?,
        base_url: s
            .base_url
            .as_ref()
            .map(|b| subst_vars(b, &vars))
            .transpose()?,
        startup_timeout: s.startup_timeout.clone(),
        files: s
            .files
            .iter()
            .map(|f| {
                Ok(crate::bundle::EngineFile {
                    name: f.name.clone(),
                    content: subst_value(&f.content, &vars)?,
                })
            })
            .collect::<Result<_>>()?,
    };
    let manifest = Manifest {
        schema: 1,
        artifacts,
        engine: spec,
    };
    manifest.validate()?;
    Ok(Plan {
        manifest,
        model: model.to_string(),
        engine: m.engine.clone(),
        engine_version: e.version.clone(),
        build_id: build.id.clone(),
        fallback_used,
        cublas_download,
        concurrency: m.concurrency,
        disk_needed,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preflight::GpuInfo;
    use serde_json::json;

    fn art(name: &str, size: u64) -> serde_json::Value {
        json!({"name": name, "url": format!("https://files.example/{name}"),
               "sha256": "ab".repeat(32), "size": size})
    }

    fn catalog() -> Catalog {
        let mut fast = art("eng-fast.tar.gz", 100);
        fast["unpack"] = json!("tar.gz");
        let mut off = art("eng-official.tar.gz", 100);
        off["unpack"] = json!("tar.gz");
        let mut py = art("python.tar.gz", 50);
        py["unpack"] = json!("tar.gz");
        let mut cub = art("cublas.tar.xz", 800);
        cub["unpack"] = json!("tar.xz");
        cub["unpacked_size"] = json!(2000);
        let mut tok = art("tokenizer.json", 5);
        tok["dir"] = json!("big-model/tok");
        let c = json!({
            "schema": 1,
            "engines": {
                "basalt": {
                    "version": "0.10.0",
                    "min_driver": "580.95.05",
                    "bad_drivers": [{"min": "615", "below": "615.71.09", "reason": "replies loop endlessly"}],
                    "compute_caps": ["12.0"],
                    "needs_cublas": true,
                    "support": [py],
                    "vars": {"python": "{artifact:python.tar.gz}/python/bin/python3"},
                    "builds": [
                        {"id": "sm120-v4", "cpu_flags": ["avx512f", "avx512bw", "avx512vl"], "artifact": fast,
                         "vars": {"engine_root": "{artifact:eng-fast.tar.gz}/eng-fast"}},
                        {"id": "official", "fallback": true, "artifact": off,
                         "vars": {"engine_root": "{artifact:eng-official.tar.gz}/eng-official"}}
                    ]
                }
            },
            "cublas": {"version": "13.1.0.3", "libs": ["libcublas.so.13", "libcublasLt.so.13"],
                       "artifact": cub, "lib_dir": "libcublas-archive/lib"},
            "models": {
                "nano": {
                    "engine": "basalt", "engine_version": "0.10.0", "min_vram_mib": 80000,
                    "weights": [art("nano.basalt", 1000)],
                    "concurrency": 8,
                    "serve": {
                        "command": ["{var:engine_root}/bin/basalt", "serve", "--config", "{file:basalt_config.json}",
                                    "--python", "{var:python}"],
                        "env": {"HOME": "{work_dir}"},
                        "health_url": "http://127.0.0.1:{port}/health",
                        "files": [{"name": "basalt_config.json", "content": {
                            "version": 2,
                            "models": [{"model": "{artifact:nano.basalt}", "kv": "int8", "max-running": 8}],
                            "server": {"host": "127.0.0.1", "port": "{port}"}}}]
                    }
                },
                "small": {
                    "engine": "basalt", "engine_version": "0.10.0", "min_vram_mib": 20000,
                    "weights": [art("small.basalt", 10), tok],
                    "serve": {"command": ["{var:engine_root}/bin/basalt"], "health_url": "http://127.0.0.1:{port}/health"}
                },
                "old": {
                    "engine": "basalt", "engine_version": "0.9.0", "min_vram_mib": 1,
                    "weights": [], "serve": {"command": ["x"], "health_url": "http://127.0.0.1:{port}/"}
                }
            }
        });
        let c: Catalog = serde_json::from_value(c).unwrap();
        c.validate().unwrap();
        c
    }

    fn facts() -> Facts {
        Facts {
            gpus: vec![GpuInfo {
                name: "NVIDIA RTX PRO 6000 Blackwell".into(),
                driver: "580.95.05".into(),
                compute_cap: "12.0".into(),
                memory_total_mib: 97887,
            }],
            cpu_flags: ["avx2", "avx512f", "avx512bw", "avx512vl"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            disk_free_bytes: 1 << 40,
            cublas_present: true,
        }
    }

    fn names(p: &Plan) -> Vec<String> {
        p.manifest.artifacts.iter().map(|a| a.key()).collect()
    }

    #[test]
    fn selects_only_the_models_files() {
        let p = plan(&catalog(), "nano", &facts(), EngineFallback::Official, None).unwrap();
        assert_eq!(p.build_id, "sm120-v4");
        assert!(!p.fallback_used && !p.cublas_download);
        assert_eq!(
            names(&p),
            ["eng-fast.tar.gz", "python.tar.gz", "nano.basalt"]
        );
        assert_eq!(p.concurrency, Some(8));
        let cmd = &p.manifest.engine.command;
        assert_eq!(cmd[0], "{artifact:eng-fast.tar.gz}/eng-fast/bin/basalt");
        assert_eq!(cmd[5], "{artifact:python.tar.gz}/python/bin/python3");
        assert!(!p.manifest.engine.env.contains_key("LD_LIBRARY_PATH"));
        let f = &p.manifest.engine.files[0];
        assert_eq!(f.content["models"][0]["model"], "{artifact:nano.basalt}");
        assert_eq!(f.content["server"]["port"], "{port}");

        let p = plan(
            &catalog(),
            "small",
            &facts(),
            EngineFallback::Official,
            None,
        )
        .unwrap();
        assert_eq!(
            names(&p),
            [
                "eng-fast.tar.gz",
                "python.tar.gz",
                "small.basalt",
                "big-model/tok/tokenizer.json"
            ]
        );
        assert_eq!(p.concurrency, None);
    }

    #[test]
    fn unknown_model_and_version_mismatch() {
        let e = plan(&catalog(), "nope", &facts(), EngineFallback::Official, None).unwrap_err();
        assert!(e.to_string().contains("nano"), "{e}");
        let e = plan(&catalog(), "old", &facts(), EngineFallback::Official, None).unwrap_err();
        assert!(e.to_string().contains("0.9.0"), "{e}");
    }

    #[test]
    fn fallback_when_cpu_lacks_avx512() {
        let mut f = facts();
        f.cpu_flags.remove("avx512bw");
        let p = plan(&catalog(), "nano", &f, EngineFallback::Official, None).unwrap();
        assert_eq!(p.build_id, "official");
        assert!(p.fallback_used);
        assert_eq!(names(&p)[0], "eng-official.tar.gz");
        assert_eq!(
            p.manifest.engine.command[0],
            "{artifact:eng-official.tar.gz}/eng-official/bin/basalt"
        );
        assert!(p.notes.iter().any(|n| n.contains("avx512bw")));
        let e = plan(&catalog(), "nano", &f, EngineFallback::None, None).unwrap_err();
        assert!(e.to_string().contains("ENGINE_FALLBACK=none"), "{e}");
        // always: fallback even on a capable CPU
        let p = plan(&catalog(), "nano", &facts(), EngineFallback::Always, None).unwrap();
        assert_eq!(p.build_id, "official");
        // no fallback build in the catalog
        let mut c = catalog();
        c.engines
            .get_mut("basalt")
            .unwrap()
            .builds
            .retain(|b| !b.fallback);
        let e = plan(&c, "nano", &f, EngineFallback::Official, None).unwrap_err();
        assert!(e.to_string().contains("no fallback"), "{e}");
    }

    #[test]
    fn cublas_only_when_missing() {
        let mut f = facts();
        f.cublas_present = false;
        let p = plan(
            &catalog(),
            "nano",
            &f,
            EngineFallback::Official,
            Some("/opt/x"),
        )
        .unwrap();
        assert!(p.cublas_download);
        assert!(names(&p).contains(&"cublas.tar.xz".to_string()));
        assert_eq!(
            p.manifest.engine.env["LD_LIBRARY_PATH"],
            "{artifact:cublas.tar.xz}/libcublas-archive/lib:/opt/x"
        );
        let p = plan(&catalog(), "nano", &f, EngineFallback::Official, None).unwrap();
        assert_eq!(
            p.manifest.engine.env["LD_LIBRARY_PATH"],
            "{artifact:cublas.tar.xz}/libcublas-archive/lib"
        );
        let mut c = catalog();
        c.cublas = None;
        assert!(plan(&c, "nano", &f, EngineFallback::Official, None).is_err());
    }

    #[test]
    fn driver_rules() {
        let check = |drv: &str| {
            let mut f = facts();
            f.gpus[0].driver = drv.into();
            plan(&catalog(), "nano", &f, EngineFallback::Official, None)
        };
        assert!(check("580.95.05").is_ok());
        assert!(check("590.44.01").is_ok());
        let e = check("575.57.08").unwrap_err();
        assert!(e.to_string().contains("older than 580.95.05"), "{e}");
        assert!(check("580.82.07").is_err());
        let e = check("615.50.01").unwrap_err();
        assert!(e.to_string().contains("loop"), "{e}");
        assert!(check("615.71.08").is_err());
        assert!(check("615.71.09").is_ok());
        assert!(check("616.10").is_ok());
    }

    #[test]
    fn gpu_vram_and_disk_rules() {
        let mut f = facts();
        f.gpus[0].compute_cap = "9.0".into();
        let e = plan(&catalog(), "nano", &f, EngineFallback::Official, None).unwrap_err();
        assert!(e.to_string().contains("compute capability 9.0"), "{e}");
        let mut f = facts();
        f.gpus[0].compute_cap = "12.1".into();
        assert!(plan(&catalog(), "nano", &f, EngineFallback::Official, None).is_err());
        let mut f = facts();
        f.gpus[0].memory_total_mib = 32607;
        let e = plan(&catalog(), "nano", &f, EngineFallback::Official, None).unwrap_err();
        assert!(e.to_string().contains("VRAM"), "{e}");
        assert!(plan(&catalog(), "small", &f, EngineFallback::Official, None).is_ok());
        let mut f = facts();
        f.gpus.clear();
        assert!(plan(&catalog(), "nano", &f, EngineFallback::Official, None).is_err());
        let mut f = facts();
        // engine 100 + 300 unpacked, python 50 + 150, weights 1000, margin
        let need = 100 + 300 + 50 + 150 + 1000 + DISK_MARGIN;
        f.disk_free_bytes = need - 1;
        let e = plan(&catalog(), "nano", &f, EngineFallback::Official, None).unwrap_err();
        assert!(e.to_string().contains("disk"), "{e}");
        f.disk_free_bytes = need;
        assert_eq!(
            plan(&catalog(), "nano", &f, EngineFallback::Official, None)
                .unwrap()
                .disk_needed,
            need
        );
        // the cuBLAS download counts too
        f.cublas_present = false;
        assert!(plan(&catalog(), "nano", &f, EngineFallback::Official, None).is_err());
    }

    #[test]
    fn template_catalog_is_refused() {
        let mut c = catalog();
        let b = &mut c.engines.get_mut("basalt").unwrap().builds[0];
        b.artifact.sha256 = None;
        b.artifact.size = None;
        b.artifact.url = "{release}/eng-fast.tar.gz".into();
        c.validate().unwrap();
        let e = plan(&c, "nano", &facts(), EngineFallback::Official, None).unwrap_err();
        assert!(e.to_string().contains("not pinned"), "{e}");
    }

    #[test]
    fn unknown_var_is_an_error() {
        let mut c = catalog();
        c.models.get_mut("nano").unwrap().serve.command[0] = "{var:nope}/basalt".into();
        let e = plan(&c, "nano", &facts(), EngineFallback::Official, None).unwrap_err();
        assert!(e.to_string().contains("var:nope"), "{e}");
    }

    #[test]
    fn repository_catalog_parses() {
        let text = include_str!("../../../catalog.json");
        let c: Catalog = serde_json::from_str(text).unwrap();
        c.validate().unwrap();
        for id in ["nano", "muse"] {
            assert!(c.models.contains_key(id), "{id} missing");
        }
        // weights, cuBLAS and the official fallback are pinned in the template already
        for m in c.models.values() {
            for w in &m.weights {
                w.to_artifact().unwrap();
            }
        }
        c.cublas.as_ref().unwrap().artifact.to_artifact().unwrap();
        let basalt = &c.engines["basalt"];
        basalt
            .builds
            .iter()
            .find(|b| b.fallback)
            .unwrap()
            .artifact
            .to_artifact()
            .unwrap();
    }
}
