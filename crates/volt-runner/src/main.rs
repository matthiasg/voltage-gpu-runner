use std::path::PathBuf;

use clap::Parser;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

use volt_runner::config::{Config, DeleteSettings, Vars};
use volt_runner::telemetry::layer::OtlpLogLayer;
use volt_runner::{envfile, runner, terminate};

/// Batch runner for rented GPU machines: download and verify the engine and
/// model, process a batch from the hub, report, wipe, self-delete.
/// Configuration comes from environment variables (see README).
#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// Read variables from this env file (process environment wins).
    #[arg(long)]
    env_file: Option<PathBuf>,
    /// Delete the env file right after reading it (it contains secrets).
    #[arg(long, requires = "env_file")]
    consume_env_file: bool,
    /// Validate and print the (redacted) configuration, then exit.
    #[arg(long)]
    check_config: bool,
}

fn main() {
    let args = Args::parse();

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_filter(
                    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
                ),
        )
        .with(OtlpLogLayer.with_filter(tracing_subscriber::filter::LevelFilter::INFO))
        .init();

    let file_vars = match &args.env_file {
        Some(p) => match std::fs::read_to_string(p)
            .map_err(anyhow::Error::from)
            .and_then(|c| envfile::parse(&c))
        {
            Ok(m) => {
                if args.consume_env_file {
                    if let Err(e) = std::fs::remove_file(p) {
                        eprintln!("volt-runner: could not delete env file: {e}");
                    }
                }
                Some(m)
            }
            Err(e) => {
                eprintln!("volt-runner: cannot read env file {}: {e:#}", p.display());
                std::process::exit(2);
            }
        },
        None => None,
    };
    let vars = Vars::from_process_and_file(file_vars);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let cfg = match Config::from_vars(&vars) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("volt-runner: invalid configuration: {e:#}");
            if args.check_config {
                std::process::exit(2);
            }
            // A broken config must not leave a paid machine running: if we know
            // our pod id, still try to self-delete.
            let del = DeleteSettings::from_vars(&vars);
            if del.voltage_pod_id.is_some() {
                rt.block_on(terminate::self_delete(&del));
            }
            std::process::exit(2);
        }
    };
    if args.check_config {
        println!("{cfg:#?}");
        return;
    }
    let code = rt.block_on(runner::run(cfg));
    rt.shutdown_timeout(std::time::Duration::from_secs(2));
    std::process::exit(code);
}
