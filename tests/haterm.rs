//! Integration tests against HATerm, HAProxy's dummy HTTP server for
//! benchmarks (HTTP/1.1, HTTP/2, HTTP/3; clear and TLS). Its request
//! parameters (`?s=` size, `C=1` close, `t=` delay, `Q=` status codes, …)
//! produce the cases loadgen-rs must count correctly.
//!
//! The tests run only when `HATERM_IMAGE` names a HATerm container image with
//! QUIC (e.g. built from server-benchmark's `Containerfile-hap-haterm`);
//! otherwise each test prints a note and passes. Environment:
//!
//! - `HATERM_IMAGE`: image, e.g. `localhost/haterm:awslc-quic`
//! - `HATERM_PODMAN`: command that runs podman (default `podman`), e.g.
//!   `flatpak-spawn --host podman` inside a Flatpak
//! - `HATERM_BASE_PORT`: first port (default 19000). Each HATerm instance
//!   takes the next two ports (clear, TLS + QUIC): HATerm binds with
//!   SO_REUSEPORT, so a port used twice would not fail but mix the servers.
//!
//! ```text
//! HATERM_IMAGE=localhost/haterm:awslc-quic cargo test --test haterm
//! ```

use std::net::{SocketAddr, TcpStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use loadgen_rs::metrics::RunReport;
use loadgen_rs::{BenchConfig, run_from_config};
use serde_json::{Value, json};

/// Port offset of the next HATerm instance (two ports each).
static NEXT_PORT_OFFSET: AtomicU16 = AtomicU16::new(0);

/// A running HATerm container; removed on drop.
struct Haterm {
    podman: Vec<String>,
    name: String,
    clear_port: u16,
    tls_port: u16,
}

impl Haterm {
    /// Starts HATerm, or `None` (test skipped) when `HATERM_IMAGE` is unset.
    /// `global` / `frontend`: extra HAProxy config lines (`HATERM_GLOBAL`,
    /// `HATERM_FRONTEND` of the image).
    fn start(global: Option<&str>, frontend: Option<&str>) -> Option<Self> {
        let Ok(image) = std::env::var("HATERM_IMAGE") else {
            eprintln!("HATERM_IMAGE not set: HATerm integration test skipped");
            return None;
        };
        let podman = match std::env::var("HATERM_PODMAN") {
            Ok(command) => command,
            Err(std::env::VarError::NotPresent) => "podman".to_string(),
            Err(std::env::VarError::NotUnicode(raw)) => {
                panic!("HATERM_PODMAN is not valid UTF-8: {raw:?}")
            }
        };
        let podman: Vec<String> = podman.split_whitespace().map(str::to_string).collect();
        let base: u16 = std::env::var("HATERM_BASE_PORT")
            .ok()
            .map(|v| v.parse().expect("HATERM_BASE_PORT must be a port number"))
            .unwrap_or(19000);
        let offset = NEXT_PORT_OFFSET.fetch_add(2, Ordering::Relaxed);
        let clear_port = base.checked_add(offset).expect("ports exhausted");
        let tls_port = clear_port.checked_add(1).expect("ports exhausted");
        let name = format!("loadgen-it-{}-{clear_port}", std::process::id());

        let mut args: Vec<String> = ["run", "-d", "--rm", "--network", "host", "--name"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        args.push(name.clone());
        args.push("-e".into());
        args.push(format!("HATERM_LISTEN=127.0.0.1:{clear_port}:{tls_port}"));
        if let Some(line) = global {
            args.push("-e".into());
            args.push(format!("HATERM_GLOBAL={line}"));
        }
        if let Some(line) = frontend {
            args.push("-e".into());
            args.push(format!("HATERM_FRONTEND={line}"));
        }
        args.push(image);

        let status = Command::new(&podman[0])
            .args(&podman[1..])
            .args(&args)
            .stdout(Stdio::null())
            .status()
            .expect("run podman (HATERM_PODMAN)");
        assert!(status.success(), "podman run {args:?} failed: {status}");

        let haterm = Self {
            podman,
            name,
            clear_port,
            tls_port,
        };
        haterm.wait_ready();
        Some(haterm)
    }

    /// Waits until both TCP ports accept connections (QUIC binds with them).
    fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        for port in [self.clear_port, self.tls_port] {
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            while TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err() {
                assert!(
                    Instant::now() < deadline,
                    "HATerm {} not listening on {addr}",
                    self.name
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    fn clear_url(&self, query: &str) -> String {
        format!("http://127.0.0.1:{}/?{query}", self.clear_port)
    }

    fn tls_url(&self, query: &str) -> String {
        format!("https://127.0.0.1:{}/?{query}", self.tls_port)
    }
}

impl Drop for Haterm {
    fn drop(&mut self) {
        let result = Command::new(&self.podman[0])
            .args(&self.podman[1..])
            .args(["rm", "-f", "-t", "0", &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match result {
            Ok(status) if status.success() => {}
            other => eprintln!("could not remove container {}: {other:?}", self.name),
        }
    }
}

/// Runs loadgen-rs with `base` plus `extra` (JSON objects, as the FFI takes).
fn run(base: Value, extra: Value) -> RunReport {
    let mut config = base;
    let fields = config.as_object_mut().expect("config is an object");
    for (key, value) in extra.as_object().expect("extra is an object") {
        fields.insert(key.clone(), value.clone());
    }
    let config: BenchConfig = serde_json::from_value(config).expect("valid BenchConfig");
    run_from_config(config).expect("run_from_config")
}

fn assert_all_ok(r: &RunReport, n: u64) {
    assert_eq!(r.requests_started, n, "started: {r:?}");
    assert_eq!(r.requests_completed, n, "completed: {r:?}");
    assert_eq!(r.ok, n, "ok: {r:?}");
    assert_eq!(r.err_total, 0, "errors: {r:?}");
}

#[test]
fn h1_clear_counts_requests_bytes_and_connections() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    let r = run(
        json!({"url": ht.clear_url("s=1k"), "protocol": "h1"}),
        json!({"requests": 50, "clients": 4}),
    );
    assert_all_ok(&r, 50);
    assert_eq!(r.proto, "h1");
    assert_eq!(r.bytes_in, 50 * 1024);
    assert_eq!(r.status_counts.get(&200), Some(&50));
    assert_eq!(
        r.connect_v4_count, 4,
        "one keep-alive connection per client"
    );
    assert_eq!(r.tls_protocol, None);
}

#[test]
fn h1_h2_h3_over_tls() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    for (protocol, clients, streams, n) in [("h1", 2, 1, 40), ("h2", 2, 8, 400), ("h3", 2, 4, 200)]
    {
        let r = run(
            json!({"url": ht.tls_url("s=4k"), "protocol": protocol, "insecure": true}),
            json!({"requests": n, "clients": clients, "max_streams": streams}),
        );
        assert_all_ok(&r, n);
        assert_eq!(r.proto, protocol);
        assert_eq!(r.bytes_in, n * 4096, "{protocol}");
        assert_eq!(r.tls_protocol.as_deref(), Some("TLSv1.3"), "{protocol}");
        assert_eq!(
            r.connect_v4_count, clients as u64,
            "{protocol}: one connection per client"
        );
    }
}

#[test]
fn tls_untrusted_certificate_fails_each_request_once() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    // HATerm's generated certificate is not trusted: every request fails
    // with a TLS error, counted once (not once more for the connection made
    // ahead of the run), and the run ends after -n requests.
    for protocol in ["h1", "h2"] {
        let r = run(
            json!({"url": ht.tls_url("s=1"), "protocol": protocol}),
            json!({"requests": 5, "clients": 2}),
        );
        assert_eq!(r.requests_started, 5, "{protocol}: {r:?}");
        assert_eq!(r.requests_completed, 5, "{protocol}: {r:?}");
        assert_eq!(r.err_tls, 5, "{protocol}: {r:?}");
        assert_eq!(r.ok, 0, "{protocol}");
    }
}

#[test]
fn h1_connection_close_reconnects_without_errors() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    // C=1: "Connection: close" on every response
    let r = run(
        json!({"url": ht.clear_url("s=1k&C=1"), "protocol": "h1"}),
        json!({"requests": 30, "clients": 2}),
    );
    assert_all_ok(&r, 30);
    assert_eq!(r.connect_v4_count, 30, "a new connection per request");
}

#[test]
fn h1_random_close_reconnects_without_errors() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    // Y=500: close after 50 % of the responses
    let r = run(
        json!({"url": ht.clear_url("s=1k&Y=500"), "protocol": "h1"}),
        json!({"requests": 200, "clients": 4}),
    );
    assert_all_ok(&r, 200);
    assert!(r.connect_v4_count > 4 && r.connect_v4_count < 200, "{r:?}");
}

#[test]
fn h1_chunked_and_close_delimited_bodies() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    // k=1: chunked; b=0: no content-length, the body ends with the connection
    for query in ["s=2k&k=1", "s=2k&b=0"] {
        let r = run(
            json!({"url": ht.clear_url(query), "protocol": "h1"}),
            json!({"requests": 50, "clients": 2}),
        );
        assert_all_ok(&r, 50);
        assert_eq!(r.bytes_in, 50 * 2048, "{query}");
    }
}

#[test]
fn status_codes_are_ok_and_counted_by_class() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    // Q=: 200 and 503 at random, half each. ok counts complete responses,
    // whatever their status (as h2load); errors are transport failures.
    let r = run(
        json!({"url": ht.clear_url("s=1&Q=200:50:503:50"), "protocol": "h1"}),
        json!({"requests": 200, "clients": 2}),
    );
    assert_all_ok(&r, 200);
    assert_eq!(r.status_2xx + r.status_5xx, 200, "{r:?}");
    assert!(r.status_2xx > 0 && r.status_5xx > 0, "{r:?}");
    assert_eq!(r.status_counts.get(&503), Some(&r.status_5xx));
}

#[test]
fn request_timeout_counts_timeouts() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    // t=2000: the response comes after 2 s, the timeout is 300 ms
    for (protocol, url) in [("h1", ht.clear_url("t=2000")), ("h3", ht.tls_url("t=2000"))] {
        let r = run(
            json!({"url": url, "protocol": protocol, "insecure": true}),
            json!({"requests": 4, "clients": 2, "request_timeout_s": 0.3}),
        );
        assert_eq!(r.requests_completed, 4, "{protocol}: {r:?}");
        assert_eq!(r.err_timeout, 4, "{protocol}: {r:?}");
        assert_eq!(r.ok, 0, "{protocol}");
    }
}

#[test]
fn h2_graceful_goaway_is_retried_with_retry_refused() {
    // HAProxy sends a graceful GOAWAY (NO_ERROR) after 50 streams per
    // connection and refuses the streams above it (REFUSED_STREAM)
    let Some(ht) = Haterm::start(Some("tune.h2.fe.max-total-streams 50"), None) else {
        return;
    };
    let base = json!({"url": ht.tls_url("s=1k"), "protocol": "h2", "insecure": true});
    let load = json!({"requests": 400, "clients": 2, "max_streams": 8});

    let without = run(base.clone(), load.clone());
    assert_eq!(without.requests_completed, 400);
    assert!(
        without.err_total > 0,
        "streams above the GOAWAY fail: {without:?}"
    );
    assert_eq!(without.refused_retries, 0);

    let mut load_retry = load;
    load_retry["retry_refused"] = json!(3);
    let with = run(base, load_retry);
    assert_all_ok(&with, 400);
    assert!(with.refused_retries > 0, "{with:?}");
}

#[test]
fn h1_idle_keepalive_close_is_retried_with_retry_refused() {
    // HAProxy closes keep-alive connections idle for 300 ms without
    // "Connection: close"; the client sends every 500 ms (rps 2 per client)
    let Some(ht) = Haterm::start(None, Some("timeout client 300ms")) else {
        return;
    };
    let base = json!({"url": ht.clear_url("s=1k"), "protocol": "h1"});
    let load = json!({"requests": 0, "duration_s": 3.0, "clients": 1, "rps": 2.0});

    let without = run(base.clone(), load.clone());
    assert!(
        without.err_total > 0,
        "requests on closed connections fail: {without:?}"
    );

    let mut load_retry = load;
    load_retry["retry_refused"] = json!(1);
    let with = run(base, load_retry);
    assert_eq!(with.err_total, 0, "{with:?}");
    assert!(with.refused_retries > 0, "{with:?}");
    assert_eq!(with.ok, with.requests_completed);
}

#[test]
fn h1_post_is_not_retried_after_idle_close() {
    // as above, but POST is not idempotent: never sent again
    let Some(ht) = Haterm::start(None, Some("timeout client 300ms")) else {
        return;
    };
    let r = run(
        json!({"url": ht.clear_url("s=1k"), "protocol": "h1", "method": "POST", "body": "x=1"}),
        json!({"requests": 0, "duration_s": 3.0, "clients": 1, "rps": 2.0, "retry_refused": 3}),
    );
    assert_eq!(r.refused_retries, 0, "{r:?}");
    assert!(r.err_total > 0, "{r:?}");
}

/// The counters of a run with --bad-<name> options add up, and the good
/// clients have no errors.
fn assert_bad_run_consistent(r: &RunReport) -> &loadgen_rs::bad::BadSummary {
    let bad = r.bad_run.as_ref().expect("bad counters reported");
    assert_eq!(
        r.requests_completed,
        r.ok + r.err_total + bad.bad_total,
        "completed = ok + err + bad: {r:?}"
    );
    assert_eq!(bad.good.err_total, 0, "good clients fail: {r:?}");
    assert_eq!(bad.good.ok, bad.good.requests, "{r:?}");
    assert!(bad.unexpected_reasons.is_empty(), "{r:?}");
    bad
}

#[test]
fn h1_cancel_closes_the_connection_and_good_clients_stay_clean() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    let r = run(
        json!({"url": ht.clear_url("s=256k"), "protocol": "h1"}),
        json!({"requests": 400, "clients": 8, "seed": 1,
               "bad_share": 0.5, "bad_cancel": 0.5}),
    );
    let bad = assert_bad_run_consistent(&r);
    let cancel = bad.bad.cancel.as_ref().expect("cancel counters");
    assert!(cancel.sent > 0, "{r:?}");
    assert_eq!(cancel.unexpected, 0, "{r:?}");
    assert!(bad.good.requests > 0, "{r:?}");
    assert_eq!(r.err_total, 0, "{r:?}");
    // each cancel closes its connection; a new one follows, but not after
    // the last cancel of each of the 4 bad clients
    assert!(
        r.connect_v4_count + 4 >= 8 + cancel.sent - cancel.completed,
        "a new connection after each cancel: {r:?}"
    );
}

#[test]
fn h2_cancel_resets_the_stream_and_keeps_the_connection() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    let r = run(
        json!({"url": ht.tls_url("s=256k"), "protocol": "h2", "insecure": true}),
        json!({"requests": 400, "clients": 2, "max_streams": 8, "seed": 2,
               "bad_cancel": 0.3}),
    );
    let bad = assert_bad_run_consistent(&r);
    let cancel = bad.bad.cancel.as_ref().expect("cancel counters");
    assert!(cancel.sent > 0, "{r:?}");
    assert_eq!(cancel.unexpected, 0, "{r:?}");
    assert_eq!(r.err_total, 0, "the other streams go on: {r:?}");
    assert!(r.ok > 0, "{r:?}");
    assert_eq!(
        r.connect_v4_count, 2,
        "RST_STREAM keeps the connection: {r:?}"
    );
}

#[test]
fn same_seed_disturbs_the_same_requests() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    let base = json!({"url": ht.clear_url("s=16k"), "protocol": "h1"});
    let load = json!({"requests": 200, "clients": 1, "seed": 42, "bad_cancel": 0.3});
    let a = run(base.clone(), load.clone());
    let b = run(base, load);
    let sent = |r: &RunReport| {
        let bad = assert_bad_run_consistent(r);
        assert_eq!(bad.seed, 42);
        bad.bad.cancel.as_ref().expect("cancel counters").sent
    };
    assert!(sent(&a) > 0);
    assert_eq!(sent(&a), sent(&b), "{a:?} {b:?}");
    assert_eq!(a.ok, b.ok);
}

#[test]
fn h3_cancel_stops_the_stream_and_keeps_the_connection() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    let r = run(
        json!({"url": ht.tls_url("s=256k"), "protocol": "h3", "insecure": true}),
        json!({"requests": 400, "clients": 4, "max_streams": 8, "seed": 3,
               "bad_share": 0.5, "bad_cancel": 0.3}),
    );
    let bad = assert_bad_run_consistent(&r);
    let cancel = bad.bad.cancel.as_ref().expect("cancel counters");
    assert!(cancel.sent > 0, "{r:?}");
    assert_eq!(cancel.unexpected, 0, "{r:?}");
    assert!(bad.good.requests > 0, "{r:?}");
    assert_eq!(r.err_total, 0, "the other streams go on: {r:?}");
    assert_eq!(
        r.connect_v4_count, 4,
        "STOP_SENDING keeps the connection: {r:?}"
    );
}

/// `--bad-slow-read` with a pause: every slow read gets its whole response,
/// on all protocols; the other requests (also on the same connection) and
/// the good clients have no errors. Duration mode: the bad clients, slowed
/// by their small receive buffers, would get few requests of a -n budget.
#[test]
fn slow_read_pause_completes_on_h1_h2_h3() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    for (protocol, url) in [
        ("h1", ht.clear_url("s=256k")),
        ("h2", ht.tls_url("s=256k")),
        ("h3", ht.tls_url("s=256k")),
    ] {
        let r = run(
            json!({"url": url, "protocol": protocol, "insecure": true}),
            json!({"requests": 0, "duration_s": 2.0, "clients": 4, "max_streams": 2,
                   "seed": 4, "bad_share": 0.5, "bad_slow_read": 0.3,
                   "bad_slow_read_for_s": 0.2}),
        );
        let bad = r.bad_run.as_ref().expect("bad counters reported");
        let slow = bad.bad.slow_read.as_ref().expect("slow_read counters");
        assert!(slow.sent > 0, "{protocol}: {r:?}");
        assert_eq!(slow.completed, slow.sent, "{protocol}: {r:?}");
        assert_eq!(slow.unexpected, 0, "{protocol}: {r:?}");
        assert_eq!(r.err_total, 0, "{protocol}: {r:?}");
        assert_eq!(bad.good.err_total, 0, "{protocol}: {r:?}");
        assert!(bad.good.requests > 0, "{protocol}: {r:?}");
    }
}

/// `--bad-slow-read-mode stall`: HATerm has no deadline for a client that
/// stops reading, so a stall ends with the request timeout; checked is
/// only that stalls are sent and the run ends, with each stall counted
/// once and the other streams of the stalled HTTP/2 connections going on.
#[test]
fn slow_read_stall_ends_and_other_streams_go_on() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    let r = run(
        json!({"url": ht.tls_url("s=8m"), "protocol": "h2", "insecure": true}),
        json!({"requests": 0, "duration_s": 3.0, "clients": 2, "max_streams": 4,
               "request_timeout_s": 1.0, "seed": 5, "bad_share": 0.5,
               "bad_slow_read": 0.2, "bad_slow_read_mode": "stall"}),
    );
    let bad = r.bad_run.as_ref().expect("bad counters reported");
    let slow = bad.bad.slow_read.as_ref().expect("slow_read counters");
    assert!(slow.sent > 0, "{r:?}");
    assert_eq!(
        slow.sent,
        slow.completed + slow.ended_by_server + slow.unexpected,
        "{r:?}"
    );
    assert_eq!(r.err_total, 0, "{r:?}");
    assert_eq!(
        r.requests_completed,
        r.ok + r.err_total + bad.bad_total,
        "{r:?}"
    );
}

const WRONG_BODY: &str = "0123456789abcdef0123456789abcdef";

/// `--bad-body` long and early-end (malformed): the server rejects each
/// (400, reset, close), on every protocol that has the mode; the other
/// requests have no errors.
#[test]
fn body_long_and_early_end_are_rejected() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    for (protocol, url, mode) in [
        ("h1", ht.clear_url("s=64"), "long"),
        ("h2", ht.tls_url("s=64"), "long"),
        ("h2", ht.tls_url("s=64"), "early-end"),
        ("h3", ht.tls_url("s=64"), "long"),
        ("h3", ht.tls_url("s=64"), "early-end"),
    ] {
        let r = run(
            json!({"url": url, "protocol": protocol, "insecure": true,
                   "method": "POST", "body": WRONG_BODY}),
            json!({"requests": 60, "clients": 2, "seed": 6, "bad_body": 0.5,
                   "bad_body_mode": mode}),
        );
        let bad = assert_bad_run_consistent(&r);
        let counts = bad.bad.body.values().next().expect("body counters");
        assert!(counts.sent > 0, "{protocol} {mode}: {r:?}");
        assert_eq!(
            counts.ended_by_server, counts.sent,
            "{protocol} {mode}: {r:?}"
        );
        assert_eq!(r.err_total, 0, "{protocol} {mode}: {r:?}");
    }
}

/// `--bad-body-mode abort`: sent and done; HTTP/2 and HTTP/3 keep the
/// connection (stream reset only).
#[test]
fn body_abort_keeps_h2_h3_connections() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    for (protocol, url) in [
        ("h1", ht.clear_url("s=64")),
        ("h2", ht.tls_url("s=64")),
        ("h3", ht.tls_url("s=64")),
    ] {
        let r = run(
            json!({"url": url, "protocol": protocol, "insecure": true,
                   "method": "POST", "body": WRONG_BODY}),
            json!({"requests": 60, "clients": 2, "seed": 7, "bad_body": 0.3,
                   "bad_body_mode": "abort"}),
        );
        let bad = assert_bad_run_consistent(&r);
        let counts = &bad.bad.body["abort"];
        assert!(counts.sent > 0, "{protocol}: {r:?}");
        assert_eq!(counts.unexpected, 0, "{protocol}: {r:?}");
        assert_eq!(r.err_total, 0, "{protocol}: {r:?}");
        if protocol != "h1" {
            assert_eq!(r.connect_v4_count, 2, "{protocol}: {r:?}");
        }
    }
}

/// `--bad-body-mode short`: HATerm has no deadline for a missing body byte,
/// so it ends with the request timeout; checked is that it is sent, counted
/// once, and the run ends with no errors elsewhere.
#[test]
fn body_short_ends() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    let r = run(
        json!({"url": ht.tls_url("s=64"), "protocol": "h2", "insecure": true,
               "method": "POST", "body": WRONG_BODY}),
        json!({"requests": 0, "duration_s": 2.0, "clients": 2, "max_streams": 4,
               "request_timeout_s": 0.5, "seed": 8, "bad_body": 0.2}),
    );
    let bad = r.bad_run.as_ref().expect("bad counters reported");
    let counts = &bad.bad.body["short"];
    assert!(counts.sent > 0, "{r:?}");
    assert_eq!(
        counts.sent,
        counts.completed + counts.ended_by_server + counts.unexpected,
        "{r:?}"
    );
    assert_eq!(r.err_total, 0, "{r:?}");
}

/// `--bad-slow-send` drip: the server waits for the whole slow request and
/// answers it (completed), HTTP/1.1 head and body, HTTP/2 and HTTP/3 body.
#[test]
fn slow_send_drip_completes() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    for (protocol, url, part) in [
        ("h1", ht.clear_url("s=64"), "head"),
        ("h1", ht.clear_url("s=64"), "body"),
        ("h2", ht.tls_url("s=64"), "body"),
        ("h3", ht.tls_url("s=64"), "body"),
    ] {
        let r = run(
            json!({"url": url, "protocol": protocol, "insecure": true,
                   "method": "POST", "body": WRONG_BODY}),
            json!({"requests": 20, "clients": 2, "seed": 9, "bad_slow_send": 0.5,
                   "bad_slow_send_piece": 8, "bad_slow_send_gap_s": 0.01,
                   "bad_slow_send_part": part}),
        );
        let bad = assert_bad_run_consistent(&r);
        let slow = bad.bad.slow_send.as_ref().expect("slow_send counters");
        assert!(slow.sent > 0, "{protocol} {part}: {r:?}");
        assert_eq!(slow.completed, slow.sent, "{protocol} {part}: {r:?}");
        assert_eq!(r.err_total, 0, "{protocol} {part}: {r:?}");
    }
}

/// `--bad-slow-send-mode stall` of the head (slowloris): HATerm with a
/// request deadline answers 408, counted as ended by the server.
#[test]
fn slow_send_head_stall_gets_408() {
    let Some(ht) = Haterm::start(None, Some("timeout http-request 500ms")) else {
        return;
    };
    let r = run(
        json!({"url": ht.clear_url("s=64"), "protocol": "h1"}),
        json!({"requests": 20, "clients": 2, "seed": 10, "bad_slow_send": 0.5,
               "bad_slow_send_piece": 8, "bad_slow_send_gap_s": 0.01,
               "bad_slow_send_mode": "stall", "request_timeout_s": 5.0}),
    );
    let bad = assert_bad_run_consistent(&r);
    let slow = bad.bad.slow_send.as_ref().expect("slow_send counters");
    assert!(slow.sent > 0, "{r:?}");
    assert_eq!(slow.ended_by_server, slow.sent, "{r:?}");
    assert_eq!(slow.status.get(&408), Some(&slow.sent), "{r:?}");
    assert_eq!(r.err_total, 0, "{r:?}");
}

/// `--bad-slow-send-mode stall` of the body: HATerm has no deadline for
/// it, so it ends with the request timeout; checked is that it is sent,
/// counted once, and the run ends with no errors elsewhere.
#[test]
fn slow_send_body_stall_ends() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    let r = run(
        json!({"url": ht.tls_url("s=64"), "protocol": "h2", "insecure": true,
               "method": "POST", "body": WRONG_BODY}),
        json!({"requests": 0, "duration_s": 2.0, "clients": 2, "max_streams": 4,
               "request_timeout_s": 0.5, "seed": 11, "bad_slow_send": 0.2,
               "bad_slow_send_piece": 8, "bad_slow_send_gap_s": 0.01,
               "bad_slow_send_mode": "stall", "bad_slow_send_part": "body"}),
    );
    let bad = r.bad_run.as_ref().expect("bad counters reported");
    let slow = bad.bad.slow_send.as_ref().expect("slow_send counters");
    assert!(slow.sent > 0, "{r:?}");
    assert_eq!(
        slow.sent,
        slow.completed + slow.ended_by_server + slow.unexpected,
        "{r:?}"
    );
    assert_eq!(r.err_total, 0, "{r:?}");
}

/// `--bad-drop` on HTTP/1.1 over TLS: every point is drawn, in_handshake
/// included; the good clients and the other requests have no errors.
#[test]
fn drop_h1_tls_all_points() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    for mode in ["close", "reset"] {
        let r = run(
            json!({"url": ht.tls_url("s=16k"), "protocol": "h1", "insecure": true}),
            json!({"requests": 0, "duration_s": 1.0, "clients": 4, "seed": 13,
                   "bad_share": 0.5, "bad_drop": 0.2, "bad_drop_mode": mode}),
        );
        let bad = assert_bad_run_consistent(&r);
        let counts = &bad.bad.drop[mode];
        assert!(counts.sent > 0, "{mode}: {r:?}");
        for point in [
            "before_head",
            "in_head",
            "after_head",
            "in_response",
            "in_handshake",
        ] {
            assert!(
                counts.at.get(point).is_some_and(|n| *n > 0),
                "{mode} {point}: {r:?}"
            );
        }
        assert_eq!(
            counts.at.values().sum::<u64>(),
            counts.sent,
            "{mode}: {r:?}"
        );
        assert_eq!(r.err_total, 0, "{mode}: {r:?}");
    }
}

/// `--bad-drop` on HTTP/2 and HTTP/3: the other streams of a dropped
/// connection count as collateral, not as errors; the good clients have
/// none.
#[test]
fn drop_h2_h3_collateral_is_no_error() {
    let Some(ht) = Haterm::start(None, None) else {
        return;
    };
    for (protocol, mode) in [
        ("h2", "close"),
        ("h2", "reset"),
        ("h3", "close"),
        ("h3", "reset"),
    ] {
        let r = run(
            json!({"url": ht.tls_url("s=16k"), "protocol": protocol, "insecure": true}),
            json!({"requests": 0, "duration_s": 1.0, "clients": 4, "max_streams": 4,
                   "seed": 14, "bad_share": 0.5, "bad_drop": 0.2, "bad_drop_mode": mode}),
        );
        let bad = assert_bad_run_consistent(&r);
        let counts = &bad.bad.drop[mode];
        assert!(counts.sent > 0, "{protocol} {mode}: {r:?}");
        assert_eq!(counts.unexpected, 0, "{protocol} {mode}: {r:?}");
        assert_eq!(r.err_total, 0, "{protocol} {mode}: {r:?}");
    }
}
