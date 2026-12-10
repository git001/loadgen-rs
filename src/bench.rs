use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use http::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};

use crate::bad::{BadArgs, BadConfig};
use crate::cli::Protocol;
use crate::driver::{ConnectionFactory, IpVersion, RequestConfig};
use crate::metrics::RunReport;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum BenchProtocol {
    #[default]
    H1,
    H2,
    H3,
}

impl From<BenchProtocol> for Protocol {
    fn from(value: BenchProtocol) -> Self {
        match value {
            BenchProtocol::H1 => Protocol::H1,
            BenchProtocol::H2 => Protocol::H2,
            BenchProtocol::H3 => Protocol::H3,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchHeader {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchConfig {
    pub url: String,
    #[serde(default)]
    pub protocol: BenchProtocol,
    #[serde(default = "default_method")]
    pub method: String,
    #[serde(default)]
    pub headers: Vec<BenchHeader>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default = "default_requests")]
    pub requests: u64,
    #[serde(default)]
    pub duration_s: Option<f64>,
    #[serde(default)]
    pub warm_up_time_s: f64,
    #[serde(default)]
    pub ramp_up_time_s: f64,
    #[serde(default = "default_clients")]
    pub clients: usize,
    #[serde(default = "default_threads")]
    pub threads: usize,
    #[serde(default = "default_max_streams")]
    pub max_streams: u32,
    #[serde(default = "default_connect_timeout_s")]
    pub connect_timeout_s: f64,
    #[serde(default = "default_request_timeout_s")]
    pub request_timeout_s: f64,
    /// As `--retry-refused`.
    #[serde(default)]
    pub retry_refused: u32,
    #[serde(default)]
    pub rps: Option<f64>,
    #[serde(default)]
    pub insecure: bool,
    #[serde(default)]
    pub tls_ciphers: Option<String>,
    #[serde(default)]
    pub tls_ca: Option<String>,
    #[serde(default)]
    pub tail_friendly: bool,
    #[serde(default = "default_metrics_sample")]
    pub metrics_sample: u32,
    #[serde(default)]
    pub tcp_quickack: bool,
    #[serde(default)]
    pub v4: bool,
    #[serde(default)]
    pub v6: bool,
    #[serde(default)]
    pub export_histograms: bool,
    /// As the --seed/--bad-* options (`seed`, `bad_share`, `bad_cancel`,
    /// ...; durations in seconds: `bad_slow_read_for_s`,
    /// `bad_slow_send_gap_s`).
    #[serde(default, flatten)]
    pub bad: crate::bad::BadArgs,
}

fn default_method() -> String {
    "GET".to_string()
}

const fn default_requests() -> u64 {
    1
}

const fn default_clients() -> usize {
    1
}

const fn default_threads() -> usize {
    1
}

const fn default_max_streams() -> u32 {
    1
}

/// Default `--connect-timeout` / `connect_timeout_s`, also for the FFI step
/// API. The CLI default string must match (test `cli_defaults_match`).
pub const DEFAULT_CONNECT_TIMEOUT_S: f64 = 10.0;
/// Default `--request-timeout` / `request_timeout_s`, as above.
pub const DEFAULT_REQUEST_TIMEOUT_S: f64 = 30.0;

const fn default_connect_timeout_s() -> f64 {
    DEFAULT_CONNECT_TIMEOUT_S
}

const fn default_request_timeout_s() -> f64 {
    DEFAULT_REQUEST_TIMEOUT_S
}

const fn default_metrics_sample() -> u32 {
    1
}

/// One benchmark run with typed values. The CLI (`main.rs`) and the JSON
/// config (`run_from_config`, FFI) both build one, so both run the same
/// checks and the same flow.
pub struct RunPlan<'a> {
    pub protocol: Protocol,
    pub url: &'a str,
    pub method: &'a str,
    pub headers: Vec<(HeaderName, HeaderValue)>,
    pub body: Option<Bytes>,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub retry_refused: u32,
    pub tail_friendly: bool,
    pub insecure: bool,
    pub tls_ciphers: Option<&'a str>,
    pub tls_ca: Option<&'a Path>,
    pub tcp_quickack: bool,
    pub v4: bool,
    pub v6: bool,
    pub clients: usize,
    pub threads: usize,
    pub max_streams: u32,
    pub metrics_sample: u32,
    /// `-n`; ignored when `duration` is set.
    pub requests: u64,
    pub duration: Option<Duration>,
    pub warm_up_time: Duration,
    pub ramp_up_time: Duration,
    /// Per client, as `--rps`.
    pub rps: Option<f64>,
    pub export_histograms: bool,
    pub bad: &'a BadArgs,
}

pub fn run_from_config(config: BenchConfig) -> Result<RunReport> {
    Ok(run_prepared(prepare_config(&config)?))
}

/// Every check of a run from the JSON config, without connecting: the FFI
/// calls it in `loadgen_create`, so a wrong config fails there, not at
/// `loadgen_run`.
pub fn check_config(config: &BenchConfig) -> Result<()> {
    prepare_config(config).map(drop)
}

fn prepare_config(config: &BenchConfig) -> Result<PreparedRun> {
    let headers = parse_headers(&config.headers)?;
    let body = config
        .body
        .as_ref()
        .map(|v| Bytes::copy_from_slice(v.as_bytes()));
    let duration = match config.duration_s {
        Some(v) => Some(duration_from_secs("duration_s", v)?),
        None => None,
    };
    prepare_plan(RunPlan {
        protocol: config.protocol.into(),
        url: &config.url,
        method: &config.method,
        headers,
        body,
        connect_timeout: duration_from_secs("connect_timeout_s", config.connect_timeout_s)?,
        request_timeout: duration_from_secs("request_timeout_s", config.request_timeout_s)?,
        retry_refused: config.retry_refused,
        tail_friendly: config.tail_friendly,
        insecure: config.insecure,
        tls_ciphers: config.tls_ciphers.as_deref(),
        tls_ca: config.tls_ca.as_deref().map(Path::new),
        tcp_quickack: config.tcp_quickack,
        v4: config.v4,
        v6: config.v6,
        clients: config.clients,
        threads: config.threads,
        max_streams: config.max_streams,
        metrics_sample: config.metrics_sample,
        requests: config.requests,
        duration,
        warm_up_time: duration_from_secs("warm_up_time_s", config.warm_up_time_s)?,
        ramp_up_time: duration_from_secs("ramp_up_time_s", config.ramp_up_time_s)?,
        rps: config.rps,
        export_histograms: config.export_histograms,
        bad: &config.bad,
    })
}

/// Check the plan, build the connection factory, run and merge the report.
pub fn run_plan(plan: RunPlan<'_>) -> Result<RunReport> {
    Ok(run_prepared(prepare_plan(plan)?))
}

/// A checked run, ready to start: connection factory (DNS resolved, TLS
/// configured) and request built, nothing connected yet.
pub struct PreparedRun {
    protocol: Protocol,
    url: String,
    tcp_quickack: bool,
    factory: Arc<ConnectionFactory>,
    request_config: Arc<RequestConfig>,
    bad: Option<Arc<BadConfig>>,
    clients: usize,
    threads: usize,
    max_streams: u32,
    metrics_sample: u32,
    requests: u64,
    duration: Option<Duration>,
    warm_up_time: Duration,
    ramp_up_time: Duration,
    rps: Option<f64>,
    tail_friendly: bool,
    export_histograms: bool,
}

/// Every check of `plan` (values, URL, method, headers, --bad-*, TLS, DNS),
/// without connecting.
pub fn prepare_plan(plan: RunPlan<'_>) -> Result<PreparedRun> {
    validate_plan(&plan)?;
    let protocol = plan.protocol;
    let url: http::Uri = plan.url.parse().context("Invalid URL")?;
    match url.scheme_str() {
        Some("http") | Some("https") => {}
        Some(s) => anyhow::bail!("Unsupported URL scheme: {s}"),
        None => anyhow::bail!("URL must have a scheme (http:// or https://)"),
    }

    let method: http::Method = plan.method.parse().context("Invalid HTTP method")?;
    let bad = plan
        .bad
        .validate(protocol, &method, plan.body.is_some(), plan.request_timeout)?
        .map(Arc::new);
    let ip_version = match (plan.v4, plan.v6) {
        (true, false) => Some(IpVersion::V4),
        (false, true) => Some(IpVersion::V6),
        // both set is rejected in validate_plan
        (false, false) | (true, true) => None,
    };
    let factory = Arc::new(build_factory(&plan, &url, ip_version)?);
    let request_config = Arc::new(RequestConfig {
        url: url.clone(),
        method,
        headers: plan.headers,
        body: plan.body,
        request_timeout: plan.request_timeout,
        tail_friendly: plan.tail_friendly,
        retry_refused: plan.retry_refused,
    });

    Ok(PreparedRun {
        protocol,
        url: plan.url.to_string(),
        tcp_quickack: plan.tcp_quickack,
        factory,
        request_config,
        bad,
        clients: plan.clients,
        threads: plan.threads,
        max_streams: plan.max_streams,
        metrics_sample: plan.metrics_sample,
        requests: plan.requests,
        duration: plan.duration,
        warm_up_time: plan.warm_up_time,
        ramp_up_time: plan.ramp_up_time,
        rps: plan.rps,
        tail_friendly: plan.tail_friendly,
        export_histograms: plan.export_histograms,
    })
}

/// Runs a prepared run and merges the report.
pub fn run_prepared(plan: PreparedRun) -> RunReport {
    let protocol = plan.protocol;
    maybe_warn_container_localhost_target(&plan.request_config.url);
    maybe_warn_tcp_quickack(protocol, plan.tcp_quickack);
    if let Some(bad) = &plan.bad {
        tracing::info!(
            "Badly behaving clients: seed={} share={}",
            bad.seed,
            bad.share
        );
    }

    let (total_requests, mode_str) = if plan.duration.is_some() {
        (u64::MAX, "duration")
    } else {
        (plan.requests, "count")
    };
    tracing::info!(
        "Starting benchmark: proto={protocol}, clients={}, threads={}, max_streams={}, mode={mode_str}",
        plan.clients,
        plan.threads,
        plan.max_streams,
    );

    let (worker_metrics, elapsed) = crate::runner::run_benchmark(
        plan.factory,
        plan.request_config,
        plan.clients,
        plan.max_streams,
        plan.threads,
        plan.tail_friendly,
        plan.metrics_sample,
        total_requests,
        plan.duration,
        plan.warm_up_time,
        plan.ramp_up_time,
        plan.rps,
        plan.bad.clone(),
    );

    crate::metrics::merge_metrics(
        worker_metrics,
        elapsed,
        crate::metrics::ReportSettings {
            proto: &protocol.to_string(),
            url: &plan.url,
            h3_backend: (protocol == Protocol::H3).then_some("quinn"),
            clients: plan.clients,
            threads: plan.threads,
            max_streams: plan.max_streams,
            mode: mode_str,
            duration_s: plan.duration.map_or(0.0, |d| d.as_secs_f64()),
            metrics_sample: plan.metrics_sample,
            requests_target: plan.requests,
            rps_target: plan.rps.map(|per_client| per_client * plan.clients as f64),
        },
        plan.export_histograms,
        plan.bad.as_deref(),
    )
}

fn validate_plan(plan: &RunPlan<'_>) -> Result<()> {
    if plan.clients == 0 {
        anyhow::bail!("clients (-c) must be >= 1");
    }
    if plan.threads == 0 {
        anyhow::bail!("threads (-t) must be >= 1");
    }
    if plan.max_streams == 0 {
        anyhow::bail!("max_streams (-m) must be >= 1");
    }
    if plan.metrics_sample == 0 {
        anyhow::bail!("metrics_sample must be >= 1");
    }
    if let Some(rps) = plan.rps
        && (!rps.is_finite() || rps <= 0.0)
    {
        anyhow::bail!("rps must be > 0");
    }
    if plan.v4 && plan.v6 {
        anyhow::bail!("v4 and v6 cannot both be true");
    }
    Ok(())
}

fn parse_headers(headers: &[BenchHeader]) -> Result<Vec<(HeaderName, HeaderValue)>> {
    let mut parsed = Vec::with_capacity(headers.len());
    for h in headers {
        let name = HeaderName::try_from(h.name.trim())
            .map_err(|e| anyhow::anyhow!("Invalid header name '{}': {e}", h.name.trim()))?;
        let value = HeaderValue::from_str(h.value.trim())
            .map_err(|e| anyhow::anyhow!("Invalid header value for '{}': {e}", name.as_str()))?;
        parsed.push((name, value));
    }
    Ok(parsed)
}

fn duration_from_secs(field: &str, value: f64) -> Result<Duration> {
    crate::cli::duration_from_secs_f64(value)
        .map_err(|e| anyhow::anyhow!("{field} must be a finite number >= 0 ({e})"))
}

fn build_factory(
    plan: &RunPlan<'_>,
    url: &http::Uri,
    ip_version: Option<IpVersion>,
) -> Result<ConnectionFactory> {
    match plan.protocol {
        Protocol::H1 => {
            let tls_config = crate::tls::build_rustls_config(
                Protocol::H1,
                plan.insecure,
                plan.tls_ciphers,
                plan.tls_ca,
            )?;
            Ok(ConnectionFactory::H1Raw(
                crate::driver::h1_raw::H1RawFactory::from_url(
                    url,
                    tls_config,
                    plan.connect_timeout,
                    plan.tcp_quickack,
                    ip_version,
                )?,
            ))
        }
        Protocol::H2 => {
            let tls_config = crate::tls::build_rustls_config(
                Protocol::H2,
                plan.insecure,
                plan.tls_ciphers,
                plan.tls_ca,
            )?;
            Ok(ConnectionFactory::H2(
                crate::driver::h2::H2Factory::from_url(
                    url,
                    tls_config,
                    plan.connect_timeout,
                    plan.tcp_quickack,
                    ip_version,
                )?,
            ))
        }
        Protocol::H3 => Ok(ConnectionFactory::H3(
            crate::driver::h3::H3Factory::from_url(
                url,
                plan.connect_timeout,
                plan.insecure,
                plan.tls_ciphers,
                plan.tls_ca,
                ip_version,
            )?,
        )),
    }
}

fn maybe_warn_container_localhost_target(url: &http::Uri) {
    let Some(host) = url.host() else {
        return;
    };

    let is_local_target = matches!(host, "localhost" | "127.0.0.1" | "::1");
    if !is_local_target || !running_in_container() || !likely_isolated_container_network() {
        return;
    }

    tracing::warn!(
        "Target host '{}' is loopback inside a container with likely isolated networking. If you intended the host machine, use --network host or a non-loopback host/IP.",
        host
    );
}

fn running_in_container() -> bool {
    std::env::var_os("container").is_some()
        || Path::new("/.dockerenv").exists()
        || Path::new("/run/.containerenv").exists()
}

/// Best-effort heuristic:
/// isolated container networking usually exposes only `lo` and one veth-style interface.
/// host networking typically exposes additional host interfaces.
fn likely_isolated_container_network() -> bool {
    let entries = match std::fs::read_dir("/sys/class/net") {
        Ok(entries) => entries,
        Err(e) => {
            tracing::debug!("Cannot read /sys/class/net: {e}");
            return false;
        }
    };

    let mut non_loopback = 0usize;
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str()
            && name != "lo"
        {
            non_loopback += 1;
        }
    }

    non_loopback <= 1
}

fn maybe_warn_tcp_quickack(protocol: Protocol, enabled: bool) {
    if !enabled {
        return;
    }

    if protocol == Protocol::H3 {
        tracing::warn!("--tcp-quickack (tcp_quickack) applies only to TCP (H1/H2); ignored for h3");
    }

    #[cfg(not(target_os = "linux"))]
    tracing::warn!("--tcp-quickack (tcp_quickack) is currently only supported on Linux");
}
