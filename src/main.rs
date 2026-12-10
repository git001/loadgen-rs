use anyhow::Result;
use bytes::Bytes;
use clap::Parser;

use loadgen_rs::bench::{RunPlan, run_plan};
use loadgen_rs::cli::Cli;
use loadgen_rs::output;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> Result<()> {
    let cli = Cli::parse();

    let filter = match tracing_subscriber::EnvFilter::try_from_default_env() {
        Ok(filter) => filter,
        Err(e) => {
            // unset RUST_LOG is the normal case; a wrong one is worth a word
            if std::env::var_os("RUST_LOG").is_some() {
                eprintln!("Ignoring RUST_LOG ({e}); using \"warn\"");
            }
            tracing_subscriber::EnvFilter::new("warn")
        }
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();

    let report = run_plan(RunPlan {
        protocol: cli.protocol(),
        url: &cli.url,
        method: &cli.method,
        headers: cli.parsed_headers()?,
        body: cli.request_body()?.map(Bytes::from),
        connect_timeout: cli.connect_timeout,
        request_timeout: cli.request_timeout,
        retry_refused: cli.retry_refused,
        tail_friendly: cli.tail_friendly,
        insecure: cli.insecure,
        tls_ciphers: cli.tls_ciphers.as_deref(),
        tls_ca: cli.tls_ca.as_deref(),
        tcp_quickack: cli.tcp_quickack,
        v4: cli.v4,
        v6: cli.v6,
        clients: cli.clients,
        threads: cli.threads,
        max_streams: cli.max_streams,
        metrics_sample: cli.metrics_sample,
        requests: cli.requests,
        duration: cli.duration,
        warm_up_time: cli.warm_up_time,
        ramp_up_time: cli.ramp_up_time,
        rps: cli.rps,
        export_histograms: false,
        bad: &cli.bad,
    })?;

    if !cli.no_human {
        output::print_summary(&report);
    }
    output::write_report(&report, cli.format, cli.output.as_deref())?;
    Ok(())
}
