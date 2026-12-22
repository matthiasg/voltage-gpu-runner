//! All-in-one local mock stack for trying volt-runner by hand:
//! hub + artifact server + OTLP collector + Voltage API.
//!
//! ```text
//! mock-hub --engine target/debug/mock-engine --model some-file.bin --items 5
//! ```
//! Prints the environment variables to start volt-runner with (DRY_RUN=1).

use std::path::PathBuf;

use clap::Parser;
use serde_json::json;

use mock_services::collector::MockCollector;
use mock_services::hub::MockHub;
use mock_services::voltage::MockVoltage;
use mock_services::{artifact_router, serve, sha256_file};

#[derive(Parser)]
struct Args {
    /// Engine binary to serve as artifact (e.g. the mock-engine binary).
    #[arg(long)]
    engine: PathBuf,
    /// Any file to serve as "model weights".
    #[arg(long)]
    model: PathBuf,
    #[arg(long, default_value_t = 5)]
    items: usize,
    #[arg(long, default_value = "dev-token")]
    token: String,
    #[arg(long, default_value = "batch-dev")]
    batch: String,
    /// Directory for the generated manifest and served artifacts.
    #[arg(long, default_value = "mock-hub-data")]
    data_dir: PathBuf,
}

#[tokio::main]
async fn main() {
    let a = Args::parse();
    std::fs::create_dir_all(&a.data_dir).unwrap();
    let engine_name = if cfg!(windows) {
        "engine.exe"
    } else {
        "engine"
    };
    std::fs::copy(&a.engine, a.data_dir.join(engine_name)).unwrap();
    std::fs::copy(&a.model, a.data_dir.join("model.bin")).unwrap();
    let art = serve(artifact_router(&a.data_dir)).await;
    let manifest = json!({
        "schema": 1,
        "artifacts": [
            {"name": engine_name, "url": format!("http://{art}/{engine_name}"),
             "sha256": sha256_file(&a.data_dir.join(engine_name)),
             "size": std::fs::metadata(a.data_dir.join(engine_name)).unwrap().len(),
             "executable": true},
            {"name": "model.bin", "url": format!("http://{art}/model.bin"),
             "sha256": sha256_file(&a.data_dir.join("model.bin")),
             "size": std::fs::metadata(a.data_dir.join("model.bin")).unwrap().len()}
        ],
        "engine": {
            "command": [format!("{{artifact:{engine_name}}}"), "--port", "{port}", "--model", "{artifact:model.bin}"],
            "health_url": "http://127.0.0.1:{port}/health",
            "startup_timeout": "60s"
        }
    });
    std::fs::write(
        a.data_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let items = (0..a.items)
        .map(|i| json!({"id": format!("item-{i}"), "kind": "chat",
                        "request": {"model": "m", "messages": [{"role": "user", "content": format!("hello {i}")}]}}))
        .collect();
    let hub = MockHub::new(&a.token, &a.batch, items);
    let hub_addr = serve(hub.router()).await;
    let col = MockCollector::default();
    let col_addr = serve(col.router()).await;
    let volt = MockVoltage::default();
    let volt_addr = serve(volt.router()).await;

    println!("JOB_URL=http://{hub_addr}");
    println!("RUNNER_TOKEN={}", a.token);
    println!("BATCH_ID={}", a.batch);
    println!("BUNDLE=http://{art}/manifest.json");
    println!("OTEL_EXPORTER_OTLP_ENDPOINT=http://{col_addr}");
    println!("VOLTAGE_API_URL=http://{volt_addr}");
    println!("VOLTAGE_API_KEY=dev-key");
    println!("VOLTAGE_POD_ID=pod-dev");
    println!("DRY_RUN=1");
    println!("HEARTBEAT_INTERVAL=5s");
    println!("WORK_DIR=volt-work-dev");
    eprintln!("mock-hub: running; Ctrl+C to stop");

    let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tick.tick() => {
                let st = hub.state();
                eprintln!("mock-hub: queue={} results={} heartbeats={} finals={} | spans={} deletes={}",
                    st.queue.len(), st.results.len(), st.heartbeats.len(), st.finals.len(),
                    col.get().span_names.len(), volt.calls().len());
            }
        }
    }
}
