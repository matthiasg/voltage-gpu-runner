//! End-to-end tests of catalog mode (`MODEL=...`): the real `volt-runner`
//! binary against a mock hub, artifact server and provider API, with the
//! machine facts injected through `PREFLIGHT_FACTS_FILE`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use serde_json::{json, Value};

use mock_services::hub::MockHub;
use mock_services::voltage::MockVoltage;
use mock_services::{artifact_router, serve, sha256_hex};

const TOKEN: &str = "tok-test";
const BATCH: &str = "batch-cat";
const ENGINE_NAME: &str = if cfg!(windows) {
    "mock-engine.exe"
} else {
    "mock-engine"
};

fn runner_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_volt-runner"))
}

/// Build (once per test binary) and return the mock-engine next to volt-runner.
fn mock_engine_bin() -> PathBuf {
    static BUILT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    let p = runner_bin().parent().unwrap().join(ENGINE_NAME);
    BUILT.get_or_init(|| {
        let st = std::process::Command::new(env!("CARGO"))
            .args([
                "build",
                "-j",
                "4",
                "-p",
                "mock-services",
                "--bin",
                "mock-engine",
            ])
            .status()
            .expect("cargo build mock-engine");
        assert!(st.success(), "building mock-engine failed");
    });
    p
}

fn tar_with(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (path, data, mode) in entries {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(*mode);
        h.set_cksum();
        b.append_data(&mut h, path, *data).unwrap();
    }
    b.into_inner().unwrap()
}

fn gz(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

fn entry(name: &str, bytes: &[u8], unpack: Option<&str>) -> Value {
    let mut v =
        json!({"name": name, "url": name, "sha256": sha256_hex(bytes), "size": bytes.len()});
    if let Some(u) = unpack {
        v["unpack"] = json!(u);
    }
    v
}

struct Harness {
    dir: PathBuf,
    work_dir: PathBuf,
    hub: MockHub,
    hub_url: String,
    voltage: MockVoltage,
    voltage_url: String,
    art_url: String,
}

impl Harness {
    async fn new(name: &str) -> Harness {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join("catalog-e2e")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        let art = dir.join("artifacts-src");
        std::fs::create_dir_all(&art).unwrap();

        let engine = std::fs::read(mock_engine_bin()).unwrap();
        let fast = gz(&tar_with(&[(
            &format!("eng-fast/bin/{ENGINE_NAME}"),
            &engine,
            0o755,
        )]));
        let official = gz(&tar_with(&[(
            &format!("eng-official/bin/{ENGINE_NAME}"),
            &engine,
            0o755,
        )]));
        let mut cublas = Vec::new();
        let cublas_tar = tar_with(&[
            ("libcublas-x/lib/libcublas.so.13", b"fake", 0o644),
            ("libcublas-x/lib/libcublasLt.so.13", b"fake", 0o644),
        ]);
        lzma_rs::xz_compress(&mut &cublas_tar[..], &mut cublas).unwrap();
        let model: Vec<u8> = (0..1024 * 1024u32).map(|i| (i % 253) as u8).collect();
        let tok = br#"{"vocab": 1}"#.to_vec();
        for (n, b) in [
            ("eng-fast.tar.gz", &fast),
            ("eng-official.tar.gz", &official),
            ("cublas.tar.xz", &cublas),
            ("model.bin", &model),
            ("tokenizer.json", &tok),
        ] {
            std::fs::write(art.join(n), b).unwrap();
        }
        let art_addr = serve(artifact_router(&art)).await;
        let art_url = format!("http://{art_addr}");
        let abs = |v: Value| -> Value {
            let mut v = v;
            v["url"] = json!(format!("{art_url}/{}", v["name"].as_str().unwrap()));
            v
        };
        let mut tok_entry = abs(entry("tokenizer.json", &tok, None));
        tok_entry["dir"] = json!("tiny-model/tok");
        let catalog = json!({
            "schema": 1,
            "engines": {
                "mock": {
                    "version": "1.0.0",
                    "min_driver": "580.95.05",
                    "bad_drivers": [{"min": "615", "below": "615.71.09", "reason": "replies loop endlessly"}],
                    "compute_caps": ["12.0"],
                    "needs_cublas": true,
                    "builds": [
                        {"id": "sm120-v4", "cpu_flags": ["avx512f", "avx512bw", "avx512vl"],
                         "artifact": abs(entry("eng-fast.tar.gz", &fast, Some("tar.gz"))),
                         "vars": {"engine_root": "{artifact:eng-fast.tar.gz}/eng-fast"}},
                        {"id": "official", "fallback": true,
                         "artifact": abs(entry("eng-official.tar.gz", &official, Some("tar.gz"))),
                         "vars": {"engine_root": "{artifact:eng-official.tar.gz}/eng-official"}}
                    ]
                }
            },
            "cublas": {"version": "13.1.0.3", "libs": ["libcublas.so.13", "libcublasLt.so.13"],
                       "artifact": abs(entry("cublas.tar.xz", &cublas, Some("tar.xz"))),
                       "lib_dir": "libcublas-x/lib"},
            "models": {
                "tiny": {
                    "engine": "mock", "engine_version": "1.0.0", "min_vram_mib": 20000,
                    "weights": [abs(entry("model.bin", &model, None)), tok_entry],
                    "concurrency": 2,
                    "serve": {
                        "command": [format!("{{var:engine_root}}/bin/{ENGINE_NAME}"), "--port", "{port}",
                                    "--model", "{artifact:model.bin}", "--config", "{file:engine.json}"],
                        "health_url": "http://127.0.0.1:{port}/health",
                        "startup_timeout": "60s",
                        "files": [{"name": "engine.json", "content": {
                            "models": [{"model": "{artifact:model.bin}", "tokenizer": "{artifact:tiny-model/tok/tokenizer.json}"}],
                            "server": {"host": "127.0.0.1", "port": "{port}"}}}]
                    }
                }
            }
        });
        std::fs::write(
            art.join("catalog.json"),
            serde_json::to_vec_pretty(&catalog).unwrap(),
        )
        .unwrap();

        let items = (0..4)
            .map(|i| json!({"id": format!("item-{i}"), "request": {"model": "m", "messages": [{"role": "user", "content": "hi"}]}}))
            .collect();
        let hub = MockHub::new(TOKEN, BATCH, items);
        let hub_addr = serve(hub.router()).await;
        let voltage = MockVoltage::default();
        let voltage_addr = serve(voltage.router()).await;
        Harness {
            work_dir: dir.join("work"),
            dir,
            hub,
            hub_url: format!("http://{hub_addr}"),
            voltage,
            voltage_url: format!("http://{voltage_addr}"),
            art_url,
        }
    }

    fn facts(&self, driver: &str, cpu_flags: &[&str], cublas_present: bool) -> PathBuf {
        let p = self.dir.join("facts.json");
        let f = json!({
            "gpus": [{"name": "Fake RTX PRO 6000 Blackwell", "driver": driver, "compute_cap": "12.0",
                      "memory_total_mib": 97887}],
            "cpu_flags": cpu_flags,
            "disk_free_bytes": 1u64 << 40,
            "cublas_present": cublas_present
        });
        std::fs::write(&p, serde_json::to_vec(&f).unwrap()).unwrap();
        p
    }

    async fn run(&self, facts: &Path, extra: &[(&str, String)]) -> Output {
        let mut c = tokio::process::Command::new(runner_bin());
        for k in [
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "OTEL_EXPORTER_OTLP_HEADERS",
            "DRY_RUN",
            "BUNDLE",
            "CONCURRENCY",
            "LD_LIBRARY_PATH",
        ] {
            c.env_remove(k);
        }
        let base: Vec<(&str, String)> = vec![
            ("JOB_URL", self.hub_url.clone()),
            ("RUNNER_TOKEN", TOKEN.into()),
            ("BATCH_ID", BATCH.into()),
            ("MODEL", "tiny".into()),
            ("CATALOG", format!("{}/catalog.json", self.art_url)),
            ("PREFLIGHT_FACTS_FILE", facts.display().to_string()),
            ("VOLTAGE_API_URL", self.voltage_url.clone()),
            ("VOLTAGE_API_KEY", "volt-key".into()),
            ("VOLTAGE_POD_ID", "pod-cat".into()),
            ("HEARTBEAT_INTERVAL", "1s".into()),
            ("WORK_DIR", self.work_dir.display().to_string()),
            ("IDLE_TIMEOUT", "30s".into()),
            ("MAX_RUNTIME", "90s".into()),
            ("TELEMETRY_PULL_PORT", "0".into()),
            ("PULL_DRAIN_GRACE", "1s".into()),
            ("SHUTDOWN_FALLBACK", "false".into()),
            ("WIPE_MODE", "delete".into()),
            ("RUST_LOG", "info".into()),
        ];
        for (k, v) in base.into_iter().chain(extra.iter().cloned()) {
            c.env(k, v);
        }
        c.kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let child = c.spawn().expect("spawn volt-runner");
        let out = tokio::time::timeout(Duration::from_secs(120), child.wait_with_output())
            .await
            .expect("volt-runner timed out")
            .expect("volt-runner output");
        let _ = std::fs::write(self.dir.join("runner.stderr.log"), &out.stderr);
        out
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fallback_build_cublas_download_and_engine_file() {
    let h = Harness::new("fallback").await;
    // no AVX-512, no cuBLAS on the machine
    let facts = h.facts("580.95.05", &["sse2", "avx2"], false);
    let out = h.run(&facts, &[]).await;
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{err}");
    assert!(
        err.contains("engine build official (fallback)"),
        "fallback not chosen:\n{err}"
    );
    assert!(
        !err.contains("eng-fast.tar.gz"),
        "the optimized build must not be downloaded"
    );
    assert!(err.contains("cublas.tar.xz.d"), "cuBLAS not unpacked");
    let ld_line = err
        .lines()
        .find(|l| l.contains("mock-engine: LD_LIBRARY_PATH="))
        .expect("engine did not print LD_LIBRARY_PATH");
    assert!(
        ld_line.contains("cublas.tar.xz.d") && ld_line.contains("libcublas-x"),
        "{ld_line}"
    );
    assert!(
        err.contains("mock-engine: config ok"),
        "engine file not rendered"
    );
    assert!(
        err.contains("tokenizer.json"),
        "artifact in a sub-directory missing"
    );
    let st = h.hub.state();
    assert_eq!(st.results.len(), 4);
    assert_eq!(st.finals[0]["status"], "completed", "{}", st.finals[0]);
    // the catalog's concurrency (2 workers) is used when CONCURRENCY is unset
    let workers: std::collections::BTreeSet<u64> = st.next_workers.iter().copied().collect();
    assert_eq!(
        workers,
        [0u64, 1].into_iter().collect(),
        "workers {workers:?}"
    );
    assert_eq!(h.voltage.calls().len(), 1);
    assert!(!h.work_dir.exists(), "work dir must be wiped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn optimized_build_without_cublas_download() {
    let h = Harness::new("fast").await;
    let facts = h.facts(
        "590.44.01",
        &["avx2", "avx512f", "avx512bw", "avx512vl"],
        true,
    );
    let out = h
        .run(
            &facts,
            &[
                ("CONCURRENCY", "1".into()),
                ("LD_LIBRARY_PATH", "/opt/keep".into()),
            ],
        )
        .await;
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{err}");
    assert!(err.contains("engine build sm120-v4"), "{err}");
    assert!(!err.contains("(fallback)"));
    assert!(!err.contains("eng-official.tar.gz"));
    assert!(
        !err.contains("cublas.tar.xz"),
        "cuBLAS must not be downloaded"
    );
    let st = h.hub.state();
    assert_eq!(st.finals[0]["status"], "completed");
    assert!(
        st.next_workers.iter().all(|w| *w == 0),
        "CONCURRENCY=1 wins"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preflight_refuses_bad_driver_before_download() {
    let h = Harness::new("baddriver").await;
    let facts = h.facts("615.50.01", &["avx512f", "avx512bw", "avx512vl"], true);
    let out = h.run(&facts, &[]).await;
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "stderr:\n{err}");
    let st = h.hub.state();
    assert_eq!(st.next_calls, 0);
    let f = &st.finals[0];
    assert_eq!(f["status"], "failed");
    let reason = f["reason"].as_str().unwrap();
    assert!(
        reason.contains("preflight") && reason.contains("615.71.09"),
        "{reason}"
    );
    assert_eq!(f["bytes_downloaded"], 0, "nothing may be downloaded");
    assert!(!err.contains("starting engine"));
    let calls = h.voltage.calls();
    assert_eq!(calls.len(), 1, "machine must self-delete");
    assert_eq!(calls[0].pod_id, "pod-cat");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_fallback_none_refuses_without_avx512() {
    let h = Harness::new("nofallback").await;
    let facts = h.facts("580.95.05", &["avx2"], true);
    let out = h.run(&facts, &[("ENGINE_FALLBACK", "none".into())]).await;
    assert_eq!(out.status.code(), Some(1), "stderr:\n{}", stderr(&out));
    let st = h.hub.state();
    let reason = st.finals[0]["reason"].as_str().unwrap().to_string();
    assert!(reason.contains("ENGINE_FALLBACK=none"), "{reason}");
    assert_eq!(st.finals[0]["bytes_downloaded"], 0);
    assert_eq!(h.voltage.calls().len(), 1);
}
