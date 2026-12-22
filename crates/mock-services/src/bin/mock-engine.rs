//! Mock OpenAI-compatible engine used by the integration tests.
//! `mock-engine --port N --model PATH [--host 127.0.0.1] [--startup-delay-ms N] [--config FILE]`
//!
//! With `--config` it reads a JSON file and requires `server.port` to be the
//! number given with `--port` (checks the runner's engine-file rendering).

use clap::Parser;

#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long)]
    port: u16,
    #[arg(long)]
    model: std::path::PathBuf,
    #[arg(long, default_value_t = 0)]
    startup_delay_ms: u64,
    #[arg(long)]
    config: Option<std::path::PathBuf>,
}

#[tokio::main]
async fn main() {
    let a = Args::parse();
    let meta = match std::fs::metadata(&a.model) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("mock-engine: cannot open model {}: {e}", a.model.display());
            std::process::exit(1);
        }
    };
    if let Some(c) = &a.config {
        let v: serde_json::Value = match std::fs::read(c)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        {
            Ok(v) => v,
            Err(e) => {
                eprintln!("mock-engine: bad config {}: {e}", c.display());
                std::process::exit(1);
            }
        };
        if v["server"]["port"].as_u64() != Some(a.port as u64) {
            eprintln!(
                "mock-engine: config port {} != --port {}",
                v["server"]["port"], a.port
            );
            std::process::exit(1);
        }
        println!("mock-engine: config ok: {v}");
    }
    println!(
        "mock-engine: LD_LIBRARY_PATH={}",
        std::env::var("LD_LIBRARY_PATH").unwrap_or_default()
    );
    println!(
        "mock-engine: loading model {} ({} bytes)",
        a.model.display(),
        meta.len()
    );
    tokio::time::sleep(std::time::Duration::from_millis(a.startup_delay_ms)).await;
    let name = a
        .model
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let l = tokio::net::TcpListener::bind((a.host.as_str(), a.port))
        .await
        .unwrap();
    eprintln!("mock-engine: listening on {}", l.local_addr().unwrap());
    axum::serve(l, mock_services::engine::router(name))
        .await
        .unwrap();
}
