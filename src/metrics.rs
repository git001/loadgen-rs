use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::time::Duration;

use hdrhistogram::Histogram;
use hdrhistogram::serialization::{
    Deserializer as HistDeserializer, Serializer as _, V2DeflateSerializer,
};
use serde::{Deserialize, Serialize};

use crate::bad::{BadConfig, BadSummary};

const STATUS_FASTPATH_MAX: usize = 600;

/// Highest value (µs) the latency/TTFB/connect histograms hold: 1 hour,
/// above any sensible --request-timeout. Larger values are clamped to it
/// and counted in `hist_clamped`.
pub const HIST_MAX_US: u64 = 3_600_000_000;

/// A histogram from 1 µs to `HIST_MAX_US` with 3 significant digits.
pub fn new_histogram() -> Histogram<u64> {
    Histogram::new_with_bounds(1, HIST_MAX_US, 3).expect("valid histogram bounds")
}

/// Records `value_us`, clamped to the histogram's highest value; counts a
/// clamped value in `clamped` instead of dropping it.
fn record_clamped(hist: &mut Histogram<u64>, value_us: u64, clamped: &mut u64) {
    if value_us > hist.high() {
        *clamped += 1;
    }
    hist.saturating_record(value_us);
}

/// Adds `from` into `into`. Histograms of this crate share their bounds, so
/// this cannot fail; if it does, the values of `from` are missing from the
/// percentiles, which is logged instead of dropped silently.
pub fn add_histogram(into: &mut Histogram<u64>, from: &Histogram<u64>, name: &str) {
    if let Err(e) = into.add(from) {
        tracing::error!("{name} histogram merge failed, its percentiles miss values: {e:?}");
    }
}

/// Per-worker metrics collected during a benchmark run.
/// Each worker/connection task owns one of these — no locks needed.
pub struct WorkerMetrics {
    pub latency_hist: Histogram<u64>,
    pub ttfb_hist: Histogram<u64>,
    pub connect_hist: Histogram<u64>,
    pub requests_started: u64,
    pub requests_completed: u64,
    pub ok: u64,
    pub err_connect: u64,
    pub err_tls: u64,
    pub err_timeout: u64,
    pub err_http: u64,
    /// Requests sent again as the server did not process them.
    pub refused_retries: u64,
    /// Latency/TTFB/connect values above `HIST_MAX_US`, recorded clamped.
    pub hist_clamped: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub connect_v4_count: u64,
    pub connect_v6_count: u64,
    pub connect_addr_counts: HashMap<String, u64>,
    pub status_counts_fast: [u64; STATUS_FASTPATH_MAX],
    pub status_counts_other: HashMap<u16, u64>,
    pub tls_protocol: Option<String>,
    pub tls_cipher: Option<String>,
    /// Counters of the --bad-<name> options; `None` without them.
    pub bad: Option<Box<BadSummary>>,
}

impl Default for WorkerMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerMetrics {
    pub fn new() -> Self {
        Self {
            latency_hist: new_histogram(),
            ttfb_hist: new_histogram(),
            connect_hist: new_histogram(),
            requests_started: 0,
            requests_completed: 0,
            ok: 0,
            err_connect: 0,
            err_tls: 0,
            err_timeout: 0,
            err_http: 0,
            refused_retries: 0,
            hist_clamped: 0,
            bytes_in: 0,
            bytes_out: 0,
            connect_v4_count: 0,
            connect_v6_count: 0,
            connect_addr_counts: HashMap::new(),
            status_counts_fast: [0; STATUS_FASTPATH_MAX],
            status_counts_other: HashMap::new(),
            tls_protocol: None,
            tls_cipher: None,
            bad: None,
        }
    }

    /// Record a successful request.
    pub fn record_success(
        &mut self,
        status: u16,
        latency_us: u64,
        ttfb_us: u64,
        bytes_in: u64,
        bytes_out: u64,
        record_timing: bool,
    ) {
        self.requests_completed += 1;
        self.ok += 1;
        if record_timing {
            record_clamped(&mut self.latency_hist, latency_us, &mut self.hist_clamped);
            record_clamped(&mut self.ttfb_hist, ttfb_us, &mut self.hist_clamped);
        }
        self.bytes_in += bytes_in;
        self.bytes_out += bytes_out;
        let idx = status as usize;
        if idx < STATUS_FASTPATH_MAX {
            self.status_counts_fast[idx] += 1;
        } else {
            *self.status_counts_other.entry(status).or_insert(0) += 1;
        }
    }

    /// Record a connection timing.
    pub fn record_connect(&mut self, connect_us: u64, remote_addr: Option<SocketAddr>) {
        record_clamped(&mut self.connect_hist, connect_us, &mut self.hist_clamped);
        if let Some(addr) = remote_addr {
            match addr {
                SocketAddr::V4(_) => self.connect_v4_count += 1,
                SocketAddr::V6(_) => self.connect_v6_count += 1,
            }
            *self
                .connect_addr_counts
                .entry(addr.to_string())
                .or_insert(0) += 1;
        }
    }

    /// Record a failed request with error classification.
    pub fn record_error(&mut self, class: ErrorClass) {
        self.requests_completed += 1;
        match class {
            ErrorClass::Connect => self.err_connect += 1,
            ErrorClass::Tls => self.err_tls += 1,
            ErrorClass::Timeout => self.err_timeout += 1,
            ErrorClass::Http => self.err_http += 1,
        }
    }

    pub fn record_tls_info(&mut self, protocol: Option<&str>, cipher: Option<&str>) {
        if self.tls_protocol.is_none()
            && let Some(protocol) = protocol
        {
            self.tls_protocol = Some(protocol.to_string());
        }
        if self.tls_cipher.is_none()
            && let Some(cipher) = cipher
        {
            self.tls_cipher = Some(cipher.to_string());
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ErrorClass {
    Connect,
    Tls,
    Timeout,
    Http,
}

/// Aggregated metrics from all workers for the final report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    // Configuration
    pub proto: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub h3_backend: Option<String>,
    pub clients: usize,
    pub threads: usize,
    pub max_streams: u32,
    pub mode: String,
    pub tls_protocol: Option<String>,
    pub tls_cipher: Option<String>,
    pub duration_s: f64,
    pub metrics_sample: u32,
    pub requests_target: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rps_target: Option<f64>,

    // Counters
    pub requests_started: u64,
    pub requests_completed: u64,
    /// Requests that got a complete response, whatever its status, as
    /// h2load's "succeeded". Successful ones (2xx): `status_2xx`.
    pub ok: u64,
    pub err_total: u64,
    pub status_counts: BTreeMap<u16, u64>,
    pub status_2xx: u64,
    pub status_3xx: u64,
    pub status_4xx: u64,
    pub status_5xx: u64,

    // Performance
    pub rps: f64,
    pub started_rps: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rps_target_achieved_pct: Option<f64>,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub mbps_in: f64,
    pub mbps_out: f64,

    // Latency (microseconds)
    pub latency_min_us: u64,
    pub latency_p50_us: u64,
    pub latency_p90_us: u64,
    pub latency_p99_us: u64,
    pub latency_mean_us: f64,
    pub latency_max_us: u64,
    pub latency_stdev_us: f64,

    // TTFB (microseconds)
    pub ttfb_min_us: u64,
    pub ttfb_p50_us: u64,
    pub ttfb_p90_us: u64,
    pub ttfb_p99_us: u64,
    pub ttfb_mean_us: f64,
    pub ttfb_max_us: u64,
    pub ttfb_stdev_us: f64,

    // Connect (microseconds)
    pub connect_min_us: u64,
    pub connect_p50_us: u64,
    pub connect_p90_us: u64,
    pub connect_p99_us: u64,
    pub connect_mean_us: f64,
    pub connect_max_us: u64,
    pub connect_stdev_us: f64,
    pub connect_v4_count: u64,
    pub connect_v6_count: u64,
    pub connect_addr_counts: BTreeMap<String, u64>,

    // Errors
    pub err_connect: u64,
    pub err_tls: u64,
    pub err_timeout: u64,
    pub err_http: u64,
    /// Requests sent again as the server did not process them
    /// (`--retry-refused`); added later, absent in older reports.
    #[serde(default)]
    pub refused_retries: u64,
    /// Latency/TTFB/connect values above 1 hour, recorded as 1 hour (so
    /// `*_max_us` is then a lower bound); added later, absent in older
    /// reports.
    #[serde(default)]
    pub hist_clamped: u64,

    // Actual elapsed time
    pub elapsed_s: f64,

    // Optional V2-Deflate histograms encoded as base64 (for distributed merge)
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub latency_hist_b64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ttfb_hist_b64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub connect_hist_b64: Option<String>,

    /// `seed`, `bad_share`, `bad_total`, `good`, `bad`,
    /// `unexpected_reasons`: only with --bad-<name> options.
    #[serde(flatten)]
    pub bad_run: Option<BadSummary>,
}

/// Serialize an HdrHistogram to V2-Deflate format, then base64-encode.
pub fn serialize_histogram_b64(hist: &Histogram<u64>) -> Option<String> {
    if hist.is_empty() {
        return None;
    }
    let mut buf = Vec::new();
    let mut serializer = V2DeflateSerializer::new();
    if serializer.serialize(hist, &mut buf).is_ok() {
        Some(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            &buf,
        ))
    } else {
        None
    }
}

/// Decode a base64-encoded V2-Deflate histogram back into an HdrHistogram.
/// Called via FFI from `loadgen-ffi` crate.
#[allow(dead_code)]
pub fn deserialize_histogram_b64(b64: &str) -> Result<Histogram<u64>, String> {
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64)
        .map_err(|e| format!("base64 decode error: {e}"))?;
    let mut deserializer = HistDeserializer::new();
    deserializer
        .deserialize(&mut &bytes[..])
        .map_err(|e| format!("histogram V2Deflate decode error: {e}"))
}

/// The run's settings as the report shows them.
pub struct ReportSettings<'a> {
    pub proto: &'a str,
    pub url: &'a str,
    pub h3_backend: Option<&'a str>,
    pub clients: usize,
    pub threads: usize,
    pub max_streams: u32,
    pub mode: &'a str,
    pub duration_s: f64,
    pub metrics_sample: u32,
    pub requests_target: u64,
    /// Aggregate over all clients (`--rps * -c`).
    pub rps_target: Option<f64>,
}

/// Sums of counters, maps and histograms, from workers (`merge_metrics`) or
/// from reports (`merge_distributed_reports`); `into_report` derives the
/// rest the same way for both.
struct Totals {
    latency: Histogram<u64>,
    ttfb: Histogram<u64>,
    connect: Histogram<u64>,
    requests_started: u64,
    requests_completed: u64,
    ok: u64,
    err_connect: u64,
    err_tls: u64,
    err_timeout: u64,
    err_http: u64,
    refused_retries: u64,
    hist_clamped: u64,
    bytes_in: u64,
    bytes_out: u64,
    connect_v4_count: u64,
    connect_v6_count: u64,
    connect_addr_counts: BTreeMap<String, u64>,
    status_counts: BTreeMap<u16, u64>,
    tls_protocol: Option<String>,
    tls_cipher: Option<String>,
    bad_run: Option<BadSummary>,
}

impl Totals {
    fn new(bad_run: Option<BadSummary>) -> Self {
        Self {
            latency: new_histogram(),
            ttfb: new_histogram(),
            connect: new_histogram(),
            requests_started: 0,
            requests_completed: 0,
            ok: 0,
            err_connect: 0,
            err_tls: 0,
            err_timeout: 0,
            err_http: 0,
            refused_retries: 0,
            hist_clamped: 0,
            bytes_in: 0,
            bytes_out: 0,
            connect_v4_count: 0,
            connect_v6_count: 0,
            connect_addr_counts: BTreeMap::new(),
            status_counts: BTreeMap::new(),
            tls_protocol: None,
            tls_cipher: None,
            bad_run,
        }
    }

    /// The counters both `WorkerMetrics` and `RunReport` have.
    #[allow(clippy::too_many_arguments)]
    fn add_counters(
        &mut self,
        requests_started: u64,
        requests_completed: u64,
        ok: u64,
        errors: [u64; 4],
        refused_retries: u64,
        hist_clamped: u64,
        bytes: [u64; 2],
        connects_v4_v6: [u64; 2],
    ) {
        let [err_connect, err_tls, err_timeout, err_http] = errors;
        let [bytes_in, bytes_out] = bytes;
        let [connect_v4_count, connect_v6_count] = connects_v4_v6;
        self.requests_started += requests_started;
        self.requests_completed += requests_completed;
        self.ok += ok;
        self.err_connect += err_connect;
        self.err_tls += err_tls;
        self.err_timeout += err_timeout;
        self.err_http += err_http;
        self.refused_retries += refused_retries;
        self.hist_clamped += hist_clamped;
        self.bytes_in += bytes_in;
        self.bytes_out += bytes_out;
        self.connect_v4_count += connect_v4_count;
        self.connect_v6_count += connect_v6_count;
    }

    fn add_tls(&mut self, protocol: &Option<String>, cipher: &Option<String>) {
        if self.tls_protocol.is_none() {
            self.tls_protocol.clone_from(protocol);
        }
        if self.tls_cipher.is_none() {
            self.tls_cipher.clone_from(cipher);
        }
    }

    fn add_worker(&mut self, w: WorkerMetrics) {
        add_histogram(&mut self.latency, &w.latency_hist, "latency");
        add_histogram(&mut self.ttfb, &w.ttfb_hist, "ttfb");
        add_histogram(&mut self.connect, &w.connect_hist, "connect");
        self.add_counters(
            w.requests_started,
            w.requests_completed,
            w.ok,
            [w.err_connect, w.err_tls, w.err_timeout, w.err_http],
            w.refused_retries,
            w.hist_clamped,
            [w.bytes_in, w.bytes_out],
            [w.connect_v4_count, w.connect_v6_count],
        );
        self.add_tls(&w.tls_protocol, &w.tls_cipher);
        for (status, &count) in w.status_counts_fast.iter().enumerate() {
            if count > 0 {
                *self.status_counts.entry(status as u16).or_insert(0) += count;
            }
        }
        for (status, count) in w.status_counts_other {
            *self.status_counts.entry(status).or_insert(0) += count;
        }
        for (addr, count) in w.connect_addr_counts {
            *self.connect_addr_counts.entry(addr).or_insert(0) += count;
        }
        if let (Some(into), Some(from)) = (self.bad_run.as_mut(), w.bad.as_deref()) {
            into.add(from);
        }
    }

    fn add_report(&mut self, r: &RunReport) -> Result<(), String> {
        for (name, b64, into) in [
            ("latency", &r.latency_hist_b64, &mut self.latency),
            ("ttfb", &r.ttfb_hist_b64, &mut self.ttfb),
            ("connect", &r.connect_hist_b64, &mut self.connect),
        ] {
            if let Some(b64) = b64 {
                let h = deserialize_histogram_b64(b64)?;
                into.add(&h).map_err(|e| format!("{name} merge: {e}"))?;
            }
        }
        self.add_counters(
            r.requests_started,
            r.requests_completed,
            r.ok,
            [r.err_connect, r.err_tls, r.err_timeout, r.err_http],
            r.refused_retries,
            r.hist_clamped,
            [r.bytes_in, r.bytes_out],
            [r.connect_v4_count, r.connect_v6_count],
        );
        self.add_tls(&r.tls_protocol, &r.tls_cipher);
        for (&code, &count) in &r.status_counts {
            *self.status_counts.entry(code).or_insert(0) += count;
        }
        for (addr, &count) in &r.connect_addr_counts {
            *self.connect_addr_counts.entry(addr.clone()).or_insert(0) += count;
        }
        if let Some(from) = &r.bad_run {
            match self.bad_run.as_mut() {
                Some(into) => into.add(from),
                None => self.bad_run = Some(from.clone()),
            }
        }
        Ok(())
    }

    fn into_report(
        self,
        settings: ReportSettings<'_>,
        elapsed_s: f64,
        export_histograms: bool,
    ) -> RunReport {
        let mut status_2xx = 0u64;
        let mut status_3xx = 0u64;
        let mut status_4xx = 0u64;
        let mut status_5xx = 0u64;
        for (&code, &count) in &self.status_counts {
            match code {
                200..=299 => status_2xx += count,
                300..=399 => status_3xx += count,
                400..=499 => status_4xx += count,
                500..=599 => status_5xx += count,
                // 1xx are not final; others are not valid HTTP status codes.
                // Both stay in status_counts only.
                0..=199 | 600..=u16::MAX => {}
            }
        }

        let per_sec = |value: f64| {
            if elapsed_s > 0.0 {
                value / elapsed_s
            } else {
                0.0
            }
        };
        let rps = per_sec(self.requests_completed as f64);
        let started_rps = per_sec(self.requests_started as f64);
        let rps_target_achieved_pct = settings.rps_target.map(|target| {
            if target > 0.0 {
                (started_rps / target) * 100.0
            } else {
                0.0
            }
        });
        let mbps_in = per_sec(self.bytes_in as f64 * 8.0) / 1_000_000.0;
        let mbps_out = per_sec(self.bytes_out as f64 * 8.0) / 1_000_000.0;
        let export = |hist: &Histogram<u64>| {
            if export_histograms {
                serialize_histogram_b64(hist)
            } else {
                None
            }
        };
        let (latency, ttfb, connect) = (&self.latency, &self.ttfb, &self.connect);

        RunReport {
            proto: settings.proto.to_string(),
            url: settings.url.to_string(),
            h3_backend: settings.h3_backend.map(str::to_string),
            clients: settings.clients,
            threads: settings.threads,
            max_streams: settings.max_streams,
            mode: settings.mode.to_string(),
            tls_protocol: self.tls_protocol,
            tls_cipher: self.tls_cipher,
            duration_s: settings.duration_s,
            metrics_sample: settings.metrics_sample,
            requests_target: settings.requests_target,
            rps_target: settings.rps_target,
            requests_started: self.requests_started,
            requests_completed: self.requests_completed,
            ok: self.ok,
            err_total: self.err_connect + self.err_tls + self.err_timeout + self.err_http,
            status_counts: self.status_counts,
            status_2xx,
            status_3xx,
            status_4xx,
            status_5xx,
            rps,
            started_rps,
            rps_target_achieved_pct,
            bytes_in: self.bytes_in,
            bytes_out: self.bytes_out,
            mbps_in,
            mbps_out,
            latency_min_us: latency.min(),
            latency_p50_us: latency.value_at_quantile(0.50),
            latency_p90_us: latency.value_at_quantile(0.90),
            latency_p99_us: latency.value_at_quantile(0.99),
            latency_mean_us: latency.mean(),
            latency_max_us: latency.max(),
            latency_stdev_us: latency.stdev(),
            ttfb_min_us: ttfb.min(),
            ttfb_p50_us: ttfb.value_at_quantile(0.50),
            ttfb_p90_us: ttfb.value_at_quantile(0.90),
            ttfb_p99_us: ttfb.value_at_quantile(0.99),
            ttfb_mean_us: ttfb.mean(),
            ttfb_max_us: ttfb.max(),
            ttfb_stdev_us: ttfb.stdev(),
            connect_min_us: connect.min(),
            connect_p50_us: connect.value_at_quantile(0.50),
            connect_p90_us: connect.value_at_quantile(0.90),
            connect_p99_us: connect.value_at_quantile(0.99),
            connect_mean_us: connect.mean(),
            connect_max_us: connect.max(),
            connect_stdev_us: connect.stdev(),
            connect_v4_count: self.connect_v4_count,
            connect_v6_count: self.connect_v6_count,
            connect_addr_counts: self.connect_addr_counts,
            err_connect: self.err_connect,
            err_tls: self.err_tls,
            err_timeout: self.err_timeout,
            err_http: self.err_http,
            refused_retries: self.refused_retries,
            hist_clamped: self.hist_clamped,
            elapsed_s,
            latency_hist_b64: export(latency),
            ttfb_hist_b64: export(ttfb),
            connect_hist_b64: export(connect),
            bad_run: self.bad_run,
        }
    }
}

/// Merge the metrics of all workers into one RunReport.
pub fn merge_metrics(
    workers: Vec<WorkerMetrics>,
    elapsed: Duration,
    settings: ReportSettings<'_>,
    export_histograms: bool,
    bad: Option<&BadConfig>,
) -> RunReport {
    let mut totals = Totals::new(bad.map(BadConfig::new_summary));
    for w in workers {
        totals.add_worker(w);
    }
    totals.into_report(settings, elapsed.as_secs_f64(), export_histograms)
}

/// Merge multiple distributed `RunReport`s (each from a different worker) into one.
///
/// Histograms are deserialized from `*_hist_b64` fields, merged with `Histogram::add()`,
/// and the merged report's percentile fields are recomputed from the combined histogram.
/// Counters, clients, threads, `requests_target` and `rps_target` are summed;
/// `elapsed_s` is the max across workers; the other settings come from the first report.
/// The returned report has `*_hist_b64: None` (merged percentiles are sufficient).
/// Called via FFI from `loadgen-ffi` crate.
pub fn merge_distributed_reports(reports: Vec<RunReport>) -> Result<RunReport, String> {
    let mut iter = reports.into_iter();
    let Some(first) = iter.next() else {
        return Err("no reports to merge".to_string());
    };
    let rest: Vec<RunReport> = iter.collect();
    if rest.is_empty() {
        let mut r = first;
        r.latency_hist_b64 = None;
        r.ttfb_hist_b64 = None;
        r.connect_hist_b64 = None;
        return Ok(r);
    }

    let mut totals = Totals::new(None);
    let mut elapsed_s: f64 = 0.0;
    let mut clients = 0usize;
    let mut threads = 0usize;
    let mut requests_target = 0u64;
    let mut rps_target = Some(0.0);
    for r in std::iter::once(&first).chain(&rest) {
        totals.add_report(r)?;
        elapsed_s = elapsed_s.max(r.elapsed_s);
        clients += r.clients;
        threads += r.threads;
        requests_target += r.requests_target;
        rps_target = match (rps_target, r.rps_target) {
            (Some(sum), Some(target)) => Some(sum + target),
            // a worker without a target: no aggregate target
            (Some(_), None) | (None, Some(_)) | (None, None) => None,
        };
    }

    let settings = ReportSettings {
        proto: &first.proto,
        url: &first.url,
        h3_backend: first.h3_backend.as_deref(),
        clients,
        threads,
        max_streams: first.max_streams,
        mode: &first.mode,
        duration_s: first.duration_s,
        metrics_sample: first.metrics_sample,
        requests_target,
        rps_target,
    };
    Ok(totals.into_report(settings, elapsed_s, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(rps_target: Option<f64>) -> ReportSettings<'static> {
        ReportSettings {
            proto: "h1",
            url: "https://example.test/",
            h3_backend: None,
            clients: 1,
            threads: 1,
            max_streams: 1,
            mode: "count",
            duration_s: 0.0,
            metrics_sample: 1,
            requests_target: 10,
            rps_target,
        }
    }

    fn basic_worker_metrics() -> WorkerMetrics {
        let mut w = WorkerMetrics::new();
        w.requests_started = 20;
        w.requests_completed = 10;
        w.ok = 10;
        w.bytes_in = 1024;
        w.bytes_out = 128;
        w.status_counts_fast[200] = 10;
        w.latency_hist.record(100).expect("in range");
        w.ttfb_hist.record(50).expect("in range");
        w.record_connect(25, Some(SocketAddr::from(([127, 0, 0, 1], 443))));
        w
    }

    #[test]
    fn long_latencies_are_kept_and_clamped_values_counted() {
        let mut w = WorkerMetrics::new();
        // 90 s: above the former 60 s bound, which dropped it silently
        w.record_success(200, 90_000_000, 1_000, 0, 0, true);
        assert_eq!(w.latency_hist.len(), 1);
        assert_eq!(w.hist_clamped, 0);
        assert!(w.latency_hist.max() >= 90_000_000);

        // 2 h: above HIST_MAX_US, recorded as about 1 h and counted
        w.record_success(200, 7_200_000_000, 1_000, 0, 0, true);
        assert_eq!(w.latency_hist.len(), 2);
        assert_eq!(w.hist_clamped, 1);
        assert!(w.latency_hist.max() >= HIST_MAX_US);
        assert!(w.latency_hist.max() < 7_200_000_000);

        w.record_connect(HIST_MAX_US + 1, None);
        assert_eq!(w.hist_clamped, 2);
    }

    #[test]
    fn merge_metrics_reports_started_rps_and_target_pct() {
        let report = merge_metrics(
            vec![basic_worker_metrics()],
            Duration::from_secs(2),
            settings(Some(12.5)),
            false,
            None,
        );

        assert!((report.rps - 5.0).abs() < 1e-9);
        assert!((report.started_rps - 10.0).abs() < 1e-9);
        assert_eq!(report.rps_target_achieved_pct, Some(80.0));
        assert_eq!(report.connect_v4_count, 1);
        assert_eq!(report.connect_v6_count, 0);
        assert_eq!(
            report.connect_addr_counts.get("127.0.0.1:443").copied(),
            Some(1)
        );
    }

    #[test]
    fn merge_metrics_target_pct_absent_without_target() {
        let report = merge_metrics(
            vec![basic_worker_metrics()],
            Duration::from_secs(2),
            settings(None),
            false,
            None,
        );

        assert_eq!(report.rps_target, None);
        assert_eq!(report.rps_target_achieved_pct, None);
    }

    #[test]
    fn distributed_merge_sums_workers() {
        let one = || {
            let mut r = merge_metrics(
                vec![basic_worker_metrics()],
                Duration::from_secs(2),
                settings(Some(12.5)),
                true,
                None,
            );
            r.status_counts.insert(101, 1);
            r
        };
        let merged = merge_distributed_reports(vec![one(), one()]).expect("merge");
        assert_eq!(merged.clients, 2);
        assert_eq!(merged.requests_target, 20);
        assert_eq!(merged.requests_completed, 20);
        assert_eq!(merged.status_2xx, 20);
        assert_eq!(merged.status_counts.get(&101).copied(), Some(2));
        assert!((merged.rps - 10.0).abs() < 1e-9);
        assert_eq!(merged.rps_target, Some(25.0));
        assert_eq!(merged.rps_target_achieved_pct, Some(80.0));
        assert_eq!(merged.latency_p50_us, 100);
        assert_eq!(merged.latency_hist_b64, None);
        assert_eq!(
            merged.connect_addr_counts.get("127.0.0.1:443").copied(),
            Some(2)
        );
    }
}
