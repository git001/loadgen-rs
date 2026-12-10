use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Barrier;
use std::sync::Once;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::stream::{FuturesUnordered, StreamExt};

use crate::bad::{BadAction, BadConfig, BadKind, BadOutcome, BadSummary, DropPoint, LanePlan};
use crate::driver::{
    ConnectOptions, Connection, ConnectionFactory, Exchange, RequestConfig, RequestError, Retry,
};
use crate::metrics::{ErrorClass, WorkerMetrics, add_histogram};

static FIRST_REQUEST_ERROR_LOGGED: Once = Once::new();
const IDLE_SLEEP: Duration = Duration::from_millis(1);
/// Pause of a lane (H3: of a client) after a failed connect or TLS
/// handshake, before it connects again: without it, a server that refuses
/// or cannot be reached gets connect attempts in a tight loop (CPU, and
/// err_connect counts tens of thousands per second).
const CONNECT_RETRY_DELAY: Duration = Duration::from_millis(50);
const RPS_PACER_MAX_TOKENS: f64 = 2.0;

#[derive(Debug, Clone)]
struct RpsPacer {
    rate: f64,
    tokens: f64,
    last_refill: Instant,
    max_tokens: f64,
}

impl RpsPacer {
    fn new(rate: f64, max_tokens: f64, now: Instant) -> Self {
        Self {
            rate,
            tokens: 0.0,
            last_refill: now,
            max_tokens,
        }
    }

    fn activate(&mut self, now: Instant) {
        self.last_refill = now;
        self.tokens = 0.0;
    }

    fn refill(&mut self, now: Instant) {
        if self.rate <= 0.0 {
            return;
        }
        let dt = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.last_refill = now;
        self.tokens = (self.tokens + dt * self.rate).min(self.max_tokens);
    }

    fn try_acquire(&mut self, now: Instant) -> bool {
        if self.rate <= 0.0 {
            return true;
        }
        self.refill(now);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    fn time_until_next_token(&mut self, now: Instant) -> Duration {
        if self.rate <= 0.0 {
            return Duration::ZERO;
        }
        self.refill(now);
        if self.tokens >= 1.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64((1.0 - self.tokens) / self.rate)
        }
    }
}

fn maybe_activate_pacer(
    pacer: &mut Option<RpsPacer>,
    pacer_active: &mut bool,
    measuring: bool,
    now: Instant,
) {
    if !measuring || *pacer_active {
        return;
    }
    if let Some(p) = pacer.as_mut() {
        p.activate(now);
        *pacer_active = true;
    }
}

/// Run the benchmark with one current-thread tokio runtime per worker thread.
/// Returns per-worker metrics and the measured elapsed time.
#[allow(clippy::too_many_arguments)]
pub fn run_benchmark(
    factory: Arc<ConnectionFactory>,
    request_config: Arc<RequestConfig>,
    clients: usize,
    max_streams: u32,
    worker_threads: usize,
    tail_friendly: bool,
    metrics_sample: u32,
    total_requests: u64,
    duration: Option<Duration>,
    warm_up_time: Duration,
    ramp_up_time: Duration,
    rps_limit: Option<f64>,
    bad: Option<Arc<BadConfig>>,
) -> (Vec<WorkerMetrics>, Duration) {
    if clients == 0 {
        return (Vec::new(), Duration::ZERO);
    }

    let workers = worker_threads.max(1).min(clients);
    let is_duration_mode = duration.is_some();
    let measure_starts_in = if is_duration_mode {
        warm_up_time.saturating_add(ramp_up_time)
    } else {
        Duration::ZERO
    };
    let ramp_for_lanes = if is_duration_mode {
        ramp_up_time
    } else {
        Duration::ZERO
    };
    let lanes_per_client = if tail_friendly {
        1usize
    } else if factory.supports_multiplexed_lanes() {
        max_streams.max(1) as usize
    } else {
        1usize
    };
    let total_lanes = clients.saturating_mul(lanes_per_client).max(1);

    if is_duration_mode && measure_starts_in > Duration::ZERO {
        tracing::info!(
            "Sharded mode warm-up: warm_up={:.3}s ramp_up={:.3}s before {:.3}s measurement",
            warm_up_time.as_secs_f64(),
            ramp_up_time.as_secs_f64(),
            duration.map(|d| d.as_secs_f64()).unwrap_or(0.0),
        );
    }

    let worker_clients = split_u64_even(clients as u64, workers)
        .into_iter()
        .map(|v| v as usize)
        .collect::<Vec<_>>();
    let worker_budgets = if is_duration_mode {
        vec![0u64; workers]
    } else {
        split_u64_even(total_requests, workers)
    };

    let start_barrier = Arc::new(Barrier::new(workers.saturating_add(1)));
    let mut handles = Vec::with_capacity(workers);
    let mut lane_base = 0usize;

    for worker_id in 0..workers {
        let factory = factory.clone();
        let config = request_config.clone();
        let bad = bad.clone();
        let start_barrier = start_barrier.clone();
        let worker_clients = worker_clients[worker_id];
        let worker_budget = worker_budgets[worker_id];
        let worker_lane_base = lane_base;
        lane_base = lane_base.saturating_add(worker_clients.saturating_mul(lanes_per_client));

        let handle = std::thread::Builder::new()
            .name(format!("loadgen-worker-{worker_id}"))
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("failed to build worker current-thread runtime");
                rt.block_on(run_worker_eventloop(
                    factory,
                    config,
                    worker_clients,
                    lanes_per_client,
                    metrics_sample,
                    tail_friendly,
                    is_duration_mode,
                    worker_budget,
                    duration,
                    ramp_for_lanes,
                    measure_starts_in,
                    worker_lane_base,
                    total_lanes,
                    rps_limit,
                    bad,
                    start_barrier,
                ))
            })
            .expect("failed to spawn worker thread");
        handles.push(handle);
    }

    start_barrier.wait();
    let started = Instant::now();

    let mut all_metrics = Vec::with_capacity(workers);
    for handle in handles {
        match handle.join() {
            Ok(metrics) => all_metrics.push(metrics),
            Err(payload) => tracing::error!(
                "Worker thread panicked, its metrics are missing: {}",
                panic_message(payload.as_ref())
            ),
        }
    }

    let total_elapsed = started.elapsed();
    let measured_elapsed = if is_duration_mode {
        total_elapsed.saturating_sub(measure_starts_in)
    } else {
        total_elapsed
    };
    (all_metrics, measured_elapsed)
}

#[allow(clippy::too_many_arguments)]
async fn run_worker_eventloop(
    factory: Arc<ConnectionFactory>,
    config: Arc<RequestConfig>,
    worker_clients: usize,
    lanes_per_client: usize,
    metrics_sample: u32,
    tail_friendly: bool,
    is_duration_mode: bool,
    worker_budget: u64,
    duration: Option<Duration>,
    ramp_up_time: Duration,
    measure_starts_in: Duration,
    worker_lane_base: usize,
    total_lanes: usize,
    rps_per_client: Option<f64>,
    bad: Option<Arc<BadConfig>>,
    start_barrier: Arc<Barrier>,
) -> WorkerMetrics {
    let mut worker_metrics = WorkerMetrics::new();
    let is_h3 = matches!(factory.as_ref(), ConnectionFactory::H3(_h3));

    // global index of the worker's first client
    let worker_client_base = worker_lane_base / lanes_per_client.max(1);
    let connect_options = |client: usize| ConnectOptions {
        small_receive_buffers: bad
            .as_deref()
            .is_some_and(|cfg| cfg.slows_reads(worker_client_base + client)),
    };

    if is_h3 {
        let mut conns: Vec<Option<Connection>> = Vec::with_capacity(worker_clients);
        for client in 0..worker_clients {
            conns.push(
                timed_connect(
                    &factory,
                    &config,
                    &mut worker_metrics,
                    connect_options(client),
                )
                .await,
            );
        }

        start_barrier.wait();

        if conns.is_empty() {
            return worker_metrics;
        }

        return run_worker_loop_h3(
            factory,
            config,
            conns,
            worker_metrics,
            lanes_per_client.max(1),
            metrics_sample,
            tail_friendly,
            is_duration_mode,
            worker_budget,
            duration,
            ramp_up_time,
            measure_starts_in,
            worker_lane_base,
            total_lanes,
            rps_per_client,
            bad.as_deref(),
        )
        .await;
    }

    let mut conns: Vec<Option<Connection>> =
        Vec::with_capacity(worker_clients.saturating_mul(lanes_per_client));

    for client in 0..worker_clients {
        match timed_connect(
            &factory,
            &config,
            &mut worker_metrics,
            connect_options(client),
        )
        .await
        {
            Some(conn) => {
                conns.push(Some(conn));
                for _further_lane in 1..lanes_per_client {
                    let lane_conn = conns
                        .last()
                        .and_then(|slot| slot.as_ref())
                        .and_then(Connection::clone_stream_handle);
                    conns.push(lane_conn);
                }
            }
            None => {
                for _lane in 0..lanes_per_client {
                    conns.push(None);
                }
            }
        }
    }

    start_barrier.wait();

    if conns.is_empty() {
        return worker_metrics;
    }

    run_worker_loop(
        factory,
        config,
        conns,
        worker_metrics,
        metrics_sample,
        tail_friendly,
        is_duration_mode,
        worker_budget,
        duration,
        ramp_up_time,
        measure_starts_in,
        worker_lane_base,
        total_lanes,
        lanes_per_client,
        rps_per_client,
        bad.as_deref(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_worker_loop_h3(
    factory: Arc<ConnectionFactory>,
    config: Arc<RequestConfig>,
    conns: Vec<Option<Connection>>,
    mut worker_metrics: WorkerMetrics,
    max_streams_per_client: usize,
    metrics_sample: u32,
    tail_friendly: bool,
    is_duration_mode: bool,
    worker_budget: u64,
    duration: Option<Duration>,
    ramp_up_time: Duration,
    measure_starts_in: Duration,
    worker_lane_base: usize,
    total_lanes: usize,
    rps_per_client: Option<f64>,
    bad: Option<&BadConfig>,
) -> WorkerMetrics {
    let started_at = Instant::now();
    let run_deadline = duration.map(|d| measure_starts_in.saturating_add(d));
    // For H3 use client-based ramp-up offsets (h2load-like), not per-stream.
    let total_clients = (total_lanes / max_streams_per_client.max(1)).max(1);
    let worker_client_base = worker_lane_base / max_streams_per_client.max(1);
    let budget = Arc::new(AtomicU64::new(worker_budget));
    // one plan per client (connection), numbered by its global index
    let mut plans = bad
        .map(|cfg| cfg.lane_plans(worker_client_base, conns.len(), 1))
        .unwrap_or_default()
        .into_iter();

    let mut actors = FuturesUnordered::new();
    for (client_idx, conn) in conns.into_iter().enumerate() {
        let plan = plans.next();
        let summary = bad.map(BadConfig::new_summary);
        let connect = ConnectOptions {
            small_receive_buffers: bad
                .is_some_and(|cfg| cfg.slows_reads(worker_client_base + client_idx)),
        };
        let factory = factory.clone();
        let config = config.clone();
        let budget = budget.clone();
        let start_offset = scale_duration(
            ramp_up_time,
            worker_client_base.saturating_add(client_idx),
            total_clients,
        );
        actors.push(run_h3_client_actor(
            client_idx,
            factory,
            config,
            conn,
            max_streams_per_client,
            metrics_sample,
            tail_friendly,
            is_duration_mode,
            measure_starts_in,
            run_deadline,
            start_offset,
            rps_per_client,
            budget,
            started_at,
            plan,
            summary,
            connect,
            bad.and_then(BadConfig::drop_kind),
        ));
    }

    while let Some(actor_metrics) = actors.next().await {
        merge_worker_metrics(&mut worker_metrics, actor_metrics);
    }

    worker_metrics
}

#[allow(clippy::too_many_arguments)]
async fn run_h3_client_actor(
    client_idx: usize,
    factory: Arc<ConnectionFactory>,
    config: Arc<RequestConfig>,
    mut conn: Option<Connection>,
    max_streams_per_client: usize,
    metrics_sample: u32,
    tail_friendly: bool,
    is_duration_mode: bool,
    measure_starts_in: Duration,
    run_deadline: Option<Duration>,
    start_offset: Duration,
    rps_per_client: Option<f64>,
    budget: Arc<AtomicU64>,
    started_at: Instant,
    mut plan: Option<LanePlan>,
    summary: Option<BadSummary>,
    connect: ConnectOptions,
    summary_drop_kind: Option<BadKind>,
) -> WorkerMetrics {
    let mut metrics = WorkerMetrics::new();
    metrics.bad = summary.map(Box::new);
    let good_client = plan.as_ref().is_some_and(|p| !p.is_bad());
    let drop_kind = summary_drop_kind;
    let sample = metrics_sample as u64;
    let mut ok_seq: u64 = 0;
    let mut retry_at = Instant::now();
    let mut inflight = FuturesUnordered::new();
    let mut rps_pacer =
        rps_per_client.map(|rate| RpsPacer::new(rate, RPS_PACER_MAX_TOKENS, Instant::now()));
    let mut rps_pacer_active = false;
    let deadline_sleep =
        run_deadline.map(|deadline| tokio::time::sleep_until((started_at + deadline).into()));
    tokio::pin!(deadline_sleep);

    loop {
        let loop_now = Instant::now();
        let elapsed = loop_now.duration_since(started_at);
        if let Some(deadline) = run_deadline
            && elapsed >= deadline
        {
            break;
        }
        let mut rps_blocked = false;

        // Immediate top-up to m streams per client (h2load-like behavior).
        // The time of the loop head serves all of them (one clock read per
        // round, not per request; the deadline was checked there).
        let now = loop_now;
        while inflight.len() < max_streams_per_client {
            if elapsed < start_offset {
                break;
            }
            if now < retry_at {
                break;
            }

            let measuring = elapsed >= measure_starts_in;
            maybe_activate_pacer(&mut rps_pacer, &mut rps_pacer_active, measuring, now);

            if measuring && !is_duration_mode && budget.load(Ordering::Relaxed) == 0 {
                break;
            }
            if measuring
                && let Some(pacer) = rps_pacer.as_mut()
                && !pacer.try_acquire(now)
            {
                rps_blocked = true;
                break;
            }
            if measuring && !is_duration_mode && !try_take_budget(&budget) {
                break;
            }
            if measuring {
                metrics.requests_started += 1;
            }

            // a fault dropped it (--bad-drop): connect again
            if conn.as_ref().is_some_and(Connection::is_closed) {
                conn = None;
            }
            // after the budget: a failed connect is a failed request that
            // used its share of -n, as on H1/H2 (else -n never runs out)
            if conn.is_none() {
                let connect_start = Instant::now();
                match factory.create_connection(connect).await {
                    Ok(mut c) => {
                        c.prepare_request_template(&config);
                        let connect_us = connect_start.elapsed().as_micros() as u64;
                        metrics.record_connect(connect_us, Some(c.remote_addr()));
                        if let Some(info) = c.tls_info() {
                            metrics
                                .record_tls_info(info.protocol.as_deref(), info.cipher.as_deref());
                        }
                        conn = Some(c);
                    }
                    Err(e) => {
                        if measuring {
                            handle_request_error(&mut metrics, &e);
                        } else {
                            tracing::debug!("Warm-up request error: {e}");
                        }
                        retry_at = now + CONNECT_RETRY_DELAY;
                        break;
                    }
                }
            }

            let lane_conn = if conn.is_some() {
                conn.as_ref()
                    .and_then(Connection::clone_stream_handle)
                    .or_else(|| conn.take())
            } else {
                None
            };
            let lane_conn = if let Some(c) = lane_conn { c } else { break };

            // only measured requests are disturbed (and counted)
            let fault = if measuring {
                plan.as_mut()
                    .and_then(LanePlan::draw)
                    .map(|action| action.with_drop_point(factory.drop_points()))
            } else {
                None
            };
            inflight.push(run_h3_lane_once(
                client_idx,
                config.clone(),
                lane_conn,
                measuring,
                fault,
            ));

            if tail_friendly {
                break;
            }
        }

        if inflight.is_empty() {
            let now = Instant::now();
            let elapsed = now.duration_since(started_at);
            let measuring = elapsed >= measure_starts_in;
            let budget_empty =
                !is_duration_mode && measuring && budget.load(Ordering::Relaxed) == 0;
            if budget_empty {
                break;
            }
            if rps_blocked {
                if let Some(pacer) = rps_pacer.as_mut() {
                    tokio::time::sleep(pacer.time_until_next_token(Instant::now())).await;
                } else {
                    tokio::time::sleep(IDLE_SLEEP).await;
                }
            } else {
                tokio::time::sleep(IDLE_SLEEP).await;
            }
            continue;
        }

        let done = match deadline_sleep.as_mut().as_pin_mut() {
            // one timer per worker for the run's end, not one per request
            Some(sleep) => tokio::select! {
                // completions first (as tokio's timeout polls its future
                // first): mostly one is ready, and the timer is then not
                // polled at all; the loop head stops the run at the deadline
                biased;
                next = inflight.next() => match next {
                    Some(done) => done,
                    None => continue,
                },
                () = sleep => break,
            },
            None => inflight
                .next()
                .await
                .expect("inflight actor future should exist"),
        };

        if let Some(connect_us) = done.connect_us {
            metrics.record_connect(connect_us, done.connect_addr);
        }
        metrics.record_tls_info(done.tls_protocol.as_deref(), done.tls_cipher.as_deref());
        if done.collateral
            && let Some(kind) = drop_kind
        {
            // failed as a fault dropped its connection: not an error
            if done.measuring {
                metrics.requests_completed += 1;
                if let Some(summary) = metrics.bad.as_mut() {
                    summary.record_collateral(kind);
                }
            }
            conn = None;
            continue;
        }
        if let Some(kind) = done.bad {
            // disturbed on purpose: counted apart, not as ok/err
            metrics.requests_completed += 1;
            let outcome = bad_outcome(kind, &done.result);
            if let Some(summary) = metrics.bad.as_mut() {
                summary.record(kind, outcome);
            }
            if done.result.is_ok() {
                if conn.is_none() {
                    conn = done.conn;
                }
            } else {
                conn = None;
            }
            continue;
        }
        if done.measuring
            && good_client
            && let Some(summary) = metrics.bad.as_mut()
        {
            summary.record_good(done.result.is_ok());
        }

        match done.result {
            // counted above
            Ok(Exchange::Fault(_outcome)) => {}
            Ok(Exchange::Response(result)) => {
                if conn.is_none() {
                    conn = done.conn;
                }
                if done.measuring {
                    let record_timing = if sample <= 1 {
                        true
                    } else {
                        ok_seq = ok_seq.wrapping_add(1);
                        ok_seq.is_multiple_of(sample)
                    };
                    metrics.record_success(
                        result.status,
                        result.latency_us,
                        result.ttfb_us,
                        result.bytes_in,
                        result.bytes_out,
                        record_timing,
                    );
                }
            }
            Err(e) => {
                if done.measuring {
                    handle_request_error(&mut metrics, &e);
                } else {
                    tracing::debug!("Warm-up request error: {e}");
                }
                conn = None;
                if matches!(e.class, ErrorClass::Connect | ErrorClass::Tls) {
                    retry_at = Instant::now() + CONNECT_RETRY_DELAY;
                }
            }
        }

        if tail_friendly {
            tokio::task::yield_now().await;
        }
    }

    metrics
}

async fn run_h3_lane_once(
    lane_idx: usize,
    config: Arc<RequestConfig>,
    mut conn: Connection,
    measuring: bool,
    bad: Option<BadAction>,
) -> LaneCompletion {
    let result = conn.send_request(&config, bad).await;
    // a fault (this one's or another's) dropped the connection under it
    let collateral = result.is_err() && conn.dropped_by_fault();
    let bad = bad.map(|action| action.kind);
    if result.is_err() {
        return LaneCompletion {
            lane_idx,
            conn: None,
            result,
            measuring,
            connect_us: None,
            connect_addr: None,
            tls_protocol: None,
            tls_cipher: None,
            // HTTP/3 sends nothing again
            retries: 0,
            bad,
            collateral,
        };
    }
    LaneCompletion {
        lane_idx,
        conn: Some(conn),
        result,
        measuring,
        connect_us: None,
        connect_addr: None,
        tls_protocol: None,
        tls_cipher: None,
        retries: 0,
        bad,
        collateral: false,
    }
}

/// Takes one request from the shared budget; false when it is used up.
/// The message of a panic payload (`panic!("…")` gives a `&str` or a
/// `String`).
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

fn try_take_budget(budget: &AtomicU64) -> bool {
    budget
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_sub(1))
        .is_ok()
}

fn merge_worker_metrics(into: &mut WorkerMetrics, mut from: WorkerMetrics) {
    add_histogram(&mut into.latency_hist, &from.latency_hist, "latency");
    add_histogram(&mut into.ttfb_hist, &from.ttfb_hist, "ttfb");
    add_histogram(&mut into.connect_hist, &from.connect_hist, "connect");
    into.requests_started += from.requests_started;
    into.requests_completed += from.requests_completed;
    into.ok += from.ok;
    into.err_connect += from.err_connect;
    into.err_tls += from.err_tls;
    into.err_timeout += from.err_timeout;
    into.err_http += from.err_http;
    into.refused_retries += from.refused_retries;
    into.hist_clamped += from.hist_clamped;
    into.bytes_in += from.bytes_in;
    into.bytes_out += from.bytes_out;
    into.connect_v4_count += from.connect_v4_count;
    into.connect_v6_count += from.connect_v6_count;
    for (dst, src) in into
        .status_counts_fast
        .iter_mut()
        .zip(from.status_counts_fast.iter())
    {
        *dst += *src;
    }
    for (status, count) in from.status_counts_other.drain() {
        *into.status_counts_other.entry(status).or_insert(0) += count;
    }
    for (addr, count) in from.connect_addr_counts.drain() {
        *into.connect_addr_counts.entry(addr).or_insert(0) += count;
    }
    if into.tls_protocol.is_none() {
        into.tls_protocol = from.tls_protocol.take();
    }
    if into.tls_cipher.is_none() {
        into.tls_cipher = from.tls_cipher.take();
    }
    if let Some(from) = from.bad.take() {
        match into.bad.as_mut() {
            Some(into) => into.add(&from),
            None => into.bad = Some(from),
        }
    }
}

/// How a request with a fault ended, for its counters.
fn bad_outcome(
    kind: BadKind,
    result: &Result<Exchange, RequestError>,
) -> Result<BadOutcome, ErrorClass> {
    match result {
        Ok(Exchange::Fault(outcome)) => Ok(*outcome),
        Ok(Exchange::Response(_response)) => Ok(BadOutcome::Completed),
        Err(e) => {
            tracing::debug!("Unexpected end of a {kind:?} request: {e}");
            Err(e.class)
        }
    }
}

struct LaneCompletion {
    lane_idx: usize,
    conn: Option<Connection>,
    result: Result<Exchange, RequestError>,
    measuring: bool,
    connect_us: Option<u64>,
    connect_addr: Option<SocketAddr>,
    tls_protocol: Option<String>,
    tls_cipher: Option<String>,
    /// How often the request was sent again as the server did not process
    /// it.
    retries: u32,
    /// The fault the request was sent with (--bad-<name>).
    bad: Option<BadKind>,
    /// Failed as another request's fault (`--bad-drop`) dropped the
    /// connection (HTTP/2, HTTP/3): counted as `collateral`, not an error.
    collateral: bool,
}

/// How long a lane waits before it sends a request the server did not
/// process again.
const REFUSED_RETRY_DELAY: Duration = Duration::from_millis(10);

async fn run_lane_once(
    lane_idx: usize,
    factory: Arc<ConnectionFactory>,
    config: Arc<RequestConfig>,
    measuring: bool,
    mut conn: Option<Connection>,
    bad: Option<BadAction>,
    connect: ConnectOptions,
) -> LaneCompletion {
    let mut connect_us = None;
    let mut connect_addr = None;
    let mut tls_protocol = None;
    let mut tls_cipher = None;
    let mut retries = 0u32;

    // the server closed it after the last response: connect again instead
    // of counting a failed request
    if conn.as_ref().is_some_and(Connection::is_closed) {
        conn = None;
    }

    // --bad-drop in the TLS handshake: on a connection of its own; the
    // lane's stays as it is
    if let Some(action) = bad
        && let BadKind::Drop(mode) = action.kind
        && action.drop_point() == DropPoint::InHandshake
    {
        let result = factory
            .drop_in_handshake(mode, connect)
            .await
            .map(Exchange::Fault);
        return LaneCompletion {
            lane_idx,
            conn,
            result,
            measuring,
            connect_us,
            connect_addr,
            tls_protocol,
            tls_cipher,
            retries,
            bad: Some(action.kind),
            collateral: false,
        };
    }

    let result = loop {
        if conn.is_none() {
            let connect_start = Instant::now();
            match factory.create_connection(connect).await {
                Ok(mut c) => {
                    c.prepare_request_template(&config);
                    connect_us = Some(connect_start.elapsed().as_micros() as u64);
                    connect_addr = Some(c.remote_addr());
                    if let Some(info) = c.tls_info() {
                        tls_protocol = info.protocol.clone();
                        tls_cipher = info.cipher.clone();
                    }
                    conn = Some(c);
                }
                Err(e) => break Err(e),
            }
        }

        let lane_conn = conn.as_mut().expect("lane connection should be available");
        let result = lane_conn.send_request(&config, bad).await;
        match &result {
            // the server did not process it: sent again, as a browser does
            Err(e) if e.retry != Retry::No && retries < config.retry_refused => {
                retries += 1;
                // the connection refused it or is going away (GOAWAY)
                conn = None;
                tokio::time::sleep(REFUSED_RETRY_DELAY).await;
            }
            Ok(_exchange) => break result,
            Err(_not_retried) => break result,
        }
    };

    // a fault (this one's or another's) dropped the connection under it
    let collateral = result.is_err() && conn.as_ref().is_some_and(Connection::dropped_by_fault);
    // closed (by a fault, or by the server): dropped now, not when the
    // lane sends its next request
    if result.is_err() || conn.as_ref().is_some_and(Connection::is_closed) {
        conn = None;
    }

    LaneCompletion {
        lane_idx,
        conn,
        result,
        measuring,
        connect_us,
        connect_addr,
        tls_protocol,
        tls_cipher,
        retries,
        bad: bad.map(|action| action.kind),
        collateral,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_worker_loop(
    factory: Arc<ConnectionFactory>,
    config: Arc<RequestConfig>,
    mut conns: Vec<Option<Connection>>,
    mut worker_metrics: WorkerMetrics,
    metrics_sample: u32,
    tail_friendly: bool,
    is_duration_mode: bool,
    worker_budget: u64,
    duration: Option<Duration>,
    ramp_up_time: Duration,
    measure_starts_in: Duration,
    worker_lane_base: usize,
    total_lanes: usize,
    lanes_per_client: usize,
    rps_per_client: Option<f64>,
    bad: Option<&BadConfig>,
) -> WorkerMetrics {
    let lane_count = conns.len();
    let lanes_per_client = lanes_per_client.max(1);
    // connection options per lane: those of its client
    let lane_connect: Vec<ConnectOptions> = (0..lane_count)
        .map(|idx| ConnectOptions {
            small_receive_buffers: bad
                .is_some_and(|cfg| cfg.slows_reads((worker_lane_base + idx) / lanes_per_client)),
        })
        .collect();
    // None without --bad-<name>: one branch per request
    // --bad-drop: requests failed with a dropped connection count there
    let drop_kind = bad.and_then(BadConfig::drop_kind);
    let mut lane_plans: Option<Vec<LanePlan>> =
        bad.map(|cfg| cfg.lane_plans(worker_lane_base, lane_count, lanes_per_client));
    worker_metrics.bad = bad.map(|cfg| Box::new(cfg.new_summary()));
    let mut lane_retry_at = vec![Instant::now(); lane_count];
    let worker_clients = lane_count.div_ceil(lanes_per_client);
    let mut rps_pacers = rps_per_client.map(|rate| {
        std::iter::repeat_with(|| RpsPacer::new(rate, RPS_PACER_MAX_TOKENS, Instant::now()))
            .take(worker_clients)
            .collect::<Vec<_>>()
    });
    let mut rps_pacer_active = vec![false; worker_clients];
    let lane_start_offsets: Vec<Duration> = (0..lane_count)
        .map(|idx| {
            scale_duration(
                ramp_up_time,
                worker_lane_base.saturating_add(idx),
                total_lanes,
            )
        })
        .collect();
    let started_at = Instant::now();
    let run_deadline = duration.map(|d| measure_starts_in.saturating_add(d));

    let sample = metrics_sample as u64;
    let mut ok_seq: u64 = 0;
    let mut inflight = FuturesUnordered::new();
    // Idle lanes, in the order they get their next request (FIFO).
    // Scheduling takes lanes from the front until none is left or a limit
    // (budget, --rps) stops it; a finished lane goes to the back. Lanes that
    // wait for their ramp-up start or for CONNECT_RETRY_DELAY after a failed
    // connect are in `waiting_lanes` (usually empty) and move over when due.
    let mut ready_lanes: VecDeque<usize> = VecDeque::with_capacity(lane_count);
    let mut waiting_lanes: Vec<usize> = Vec::new();
    for (lane_idx, start_offset) in lane_start_offsets.iter().enumerate() {
        if start_offset.is_zero() {
            ready_lanes.push_back(lane_idx);
        } else {
            waiting_lanes.push(lane_idx);
        }
    }
    let mut budget_remaining = worker_budget;
    let mut budget_exhausted = !is_duration_mode && budget_remaining == 0;
    let deadline_sleep =
        run_deadline.map(|deadline| tokio::time::sleep_until((started_at + deadline).into()));
    tokio::pin!(deadline_sleep);

    loop {
        let now = Instant::now();
        let elapsed = now.duration_since(started_at);
        if let Some(deadline) = run_deadline
            && elapsed >= deadline
        {
            // h2load-style hard stop for timed runs.
            break;
        }

        if !waiting_lanes.is_empty() {
            waiting_lanes.retain(|&lane_idx| {
                let due = elapsed >= lane_start_offsets[lane_idx] && now >= lane_retry_at[lane_idx];
                if due {
                    ready_lanes.push_back(lane_idx);
                }
                !due
            });
        }

        let mut scheduled_any = false;
        let mut rps_blocked_client = None;
        while let Some(lane_idx) = ready_lanes.pop_front() {
            let client_idx = lane_idx / lanes_per_client;

            let measuring = elapsed >= measure_starts_in;
            maybe_activate_client_pacer(
                &mut rps_pacers,
                &mut rps_pacer_active,
                client_idx,
                measuring,
                now,
            );
            if measuring && !is_duration_mode && budget_remaining == 0 {
                budget_exhausted = true;
                ready_lanes.push_front(lane_idx);
                break;
            }

            if measuring
                && let Some(pacers) = rps_pacers.as_mut()
                && let Some(pacer) = pacers.get_mut(client_idx)
                && !pacer.try_acquire(now)
            {
                rps_blocked_client = Some(client_idx);
                ready_lanes.push_front(lane_idx);
                break;
            }

            if measuring && !is_duration_mode {
                budget_remaining = budget_remaining.saturating_sub(1);
            }
            if measuring {
                worker_metrics.requests_started += 1;
            }
            let lane_conn = conns[lane_idx].take();
            // only measured requests are disturbed (and counted)
            let fault = if measuring {
                lane_plans
                    .as_mut()
                    .and_then(|plans| plans[lane_idx].draw())
                    .map(|action| action.with_drop_point(factory.drop_points()))
            } else {
                None
            };
            inflight.push(run_lane_once(
                lane_idx,
                factory.clone(),
                config.clone(),
                measuring,
                lane_conn,
                fault,
                lane_connect[lane_idx],
            ));
            scheduled_any = true;
            if tail_friendly {
                break;
            }
        }

        if !is_duration_mode && budget_exhausted && inflight.is_empty() {
            break;
        }

        if inflight.is_empty() {
            if !scheduled_any {
                if let Some(client_idx) = rps_blocked_client {
                    if let Some(pacers) = rps_pacers.as_mut() {
                        let pacer = pacers.get_mut(client_idx).expect("valid client pacer");
                        tokio::time::sleep(pacer.time_until_next_token(Instant::now())).await;
                    } else {
                        tokio::time::sleep(IDLE_SLEEP).await;
                    }
                } else {
                    tokio::time::sleep(IDLE_SLEEP).await;
                }
            }
            continue;
        }

        let done = match deadline_sleep.as_mut().as_pin_mut() {
            // one timer per worker for the run's end, not one per request
            Some(sleep) => tokio::select! {
                // completions first (as tokio's timeout polls its future
                // first): mostly one is ready, and the timer is then not
                // polled at all; the loop head stops the run at the deadline
                biased;
                next = inflight.next() => match next {
                    Some(done) => done,
                    None => continue,
                },
                () = sleep => break,
            },
            None => inflight
                .next()
                .await
                .expect("inflight lane future should exist"),
        };

        // idle again; after a failed connect it waits (below)
        ready_lanes.push_back(done.lane_idx);
        if done.measuring {
            worker_metrics.refused_retries += u64::from(done.retries);
        }
        if let Some(connect_us) = done.connect_us {
            worker_metrics.record_connect(connect_us, done.connect_addr);
        }
        worker_metrics.record_tls_info(done.tls_protocol.as_deref(), done.tls_cipher.as_deref());
        conns[done.lane_idx] = done.conn;

        if done.collateral
            && let Some(kind) = drop_kind
        {
            // failed as a fault dropped its connection: not an error
            if done.measuring {
                worker_metrics.requests_completed += 1;
                if let Some(summary) = worker_metrics.bad.as_mut() {
                    summary.record_collateral(kind);
                }
            }
            conns[done.lane_idx] = None;
            continue;
        }
        if let Some(kind) = done.bad {
            // disturbed on purpose: counted apart, not as ok/err
            worker_metrics.requests_completed += 1;
            let outcome = bad_outcome(kind, &done.result);
            if let Some(summary) = worker_metrics.bad.as_mut() {
                summary.record(kind, outcome);
            }
            if done.result.is_err() {
                conns[done.lane_idx] = None;
            }
            continue;
        }
        if done.measuring
            && let Some(summary) = worker_metrics.bad.as_mut()
            && lane_plans
                .as_ref()
                .is_some_and(|plans| !plans[done.lane_idx].is_bad())
        {
            summary.record_good(done.result.is_ok());
        }

        match done.result {
            // counted above
            Ok(Exchange::Fault(_outcome)) => {}
            Ok(Exchange::Response(result)) => {
                if done.measuring {
                    let record_timing = if sample <= 1 {
                        true
                    } else {
                        ok_seq = ok_seq.wrapping_add(1);
                        ok_seq.is_multiple_of(sample)
                    };
                    worker_metrics.record_success(
                        result.status,
                        result.latency_us,
                        result.ttfb_us,
                        result.bytes_in,
                        result.bytes_out,
                        record_timing,
                    );
                }
            }
            Err(e) => {
                if done.measuring {
                    handle_request_error(&mut worker_metrics, &e);
                } else {
                    tracing::debug!("Warm-up request error: {e}");
                }
                conns[done.lane_idx] = None;
                if matches!(e.class, ErrorClass::Connect | ErrorClass::Tls) {
                    lane_retry_at[done.lane_idx] = Instant::now() + CONNECT_RETRY_DELAY;
                    // pushed last above: wait instead
                    if ready_lanes.back() == Some(&done.lane_idx) {
                        ready_lanes.pop_back();
                    }
                    waiting_lanes.push(done.lane_idx);
                }
            }
        }

        if tail_friendly {
            tokio::task::yield_now().await;
        }
    }

    worker_metrics
}

fn handle_request_error(metrics: &mut WorkerMetrics, e: &RequestError) {
    tracing::debug!("Request error: {e}");
    metrics.record_error(e.class);
    FIRST_REQUEST_ERROR_LOGGED.call_once(|| {
        tracing::warn!(
            "First request error observed: class={:?}, details={}",
            e.class,
            e
        );
    });
}

/// Create a connection and record the connect time in metrics.
async fn timed_connect(
    factory: &ConnectionFactory,
    config: &RequestConfig,
    metrics: &mut WorkerMetrics,
    options: ConnectOptions,
) -> Option<Connection> {
    let connect_start = Instant::now();
    match factory.create_connection(options).await {
        Ok(conn) => {
            let connect_us = connect_start.elapsed().as_micros() as u64;
            metrics.record_connect(connect_us, Some(conn.remote_addr()));
            let mut conn = conn;
            conn.prepare_request_template(config);
            // it waits for the run to start: the server may close it meanwhile
            conn.mark_idle();
            if let Some(info) = conn.tls_info() {
                metrics.record_tls_info(info.protocol.as_deref(), info.cipher.as_deref());
            }
            Some(conn)
        }
        Err(e) => {
            // no request was sent: not counted as a failed one. The lane
            // connects again for its first request, which counts if it fails.
            tracing::warn!("Failed to connect ahead of the run: {e}");
            None
        }
    }
}

fn scale_duration(total: Duration, index: usize, count: usize) -> Duration {
    if total == Duration::ZERO || count <= 1 || index == 0 {
        return Duration::ZERO;
    }
    let denominator = (count - 1) as u128;
    let numerator = index.min(count - 1) as u128;
    let nanos = total.as_nanos().saturating_mul(numerator) / denominator;
    Duration::from_nanos(nanos.min(u64::MAX as u128) as u64)
}

fn split_u64_even(total: u64, parts: usize) -> Vec<u64> {
    if parts == 0 {
        return Vec::new();
    }
    let base = total / parts as u64;
    let rem = total % parts as u64;
    (0..parts)
        .map(|i| base + u64::from((i as u64) < rem))
        .collect()
}

fn maybe_activate_client_pacer(
    pacers: &mut Option<Vec<RpsPacer>>,
    pacer_active: &mut [bool],
    client_idx: usize,
    measuring: bool,
    now: Instant,
) {
    if !measuring {
        return;
    }
    if pacer_active.get(client_idx).copied().unwrap_or(true) {
        return;
    }
    let Some(pacers) = pacers.as_mut() else {
        return;
    };
    let Some(pacer) = pacers.get_mut(client_idx) else {
        return;
    };
    pacer.activate(now);
    if let Some(active) = pacer_active.get_mut(client_idx) {
        *active = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rps_pacer_no_token_before_interval_then_token_available() {
        let base = Instant::now();
        let mut pacer = RpsPacer::new(10.0, 2.0, base);
        pacer.activate(base);

        assert!(!pacer.try_acquire(base));
        assert!(!pacer.try_acquire(base + Duration::from_millis(99)));
        assert!(pacer.try_acquire(base + Duration::from_millis(100)));
    }

    #[test]
    fn rps_pacer_respects_burst_cap() {
        let base = Instant::now();
        let mut pacer = RpsPacer::new(1000.0, 2.0, base);
        pacer.activate(base);
        pacer.refill(base + Duration::from_secs(10));

        assert!((pacer.tokens - 2.0).abs() < 1e-9);
        assert!(pacer.try_acquire(base + Duration::from_secs(10)));
        assert!(pacer.try_acquire(base + Duration::from_secs(10)));
        assert!(!pacer.try_acquire(base + Duration::from_secs(10)));
    }

    #[test]
    fn rps_pacer_time_until_next_token_shrinks() {
        let base = Instant::now();
        let mut pacer = RpsPacer::new(100.0, 2.0, base);
        pacer.activate(base);

        let wait_1 = pacer.time_until_next_token(base + Duration::from_millis(1));
        let wait_2 = pacer.time_until_next_token(base + Duration::from_millis(5));
        assert!(wait_2 < wait_1);
    }

    #[test]
    fn pacer_activation_is_measurement_gated() {
        let base = Instant::now();
        let mut pacer = Some(RpsPacer::new(100.0, 2.0, base));
        let mut active = false;

        maybe_activate_pacer(
            &mut pacer,
            &mut active,
            false,
            base + Duration::from_millis(50),
        );
        assert!(!active);
        assert_eq!(pacer.as_ref().map(|p| p.tokens), Some(0.0));

        maybe_activate_pacer(
            &mut pacer,
            &mut active,
            true,
            base + Duration::from_millis(50),
        );
        assert!(active);
        assert_eq!(pacer.as_ref().map(|p| p.tokens), Some(0.0));
    }

    #[test]
    fn panic_message_of_str_and_string_payloads() {
        let p = std::panic::catch_unwind(|| panic!("static text")).unwrap_err();
        assert_eq!(panic_message(p.as_ref()), "static text");
        let n = 7;
        let p = std::panic::catch_unwind(|| panic!("formatted {n}")).unwrap_err();
        assert_eq!(panic_message(p.as_ref()), "formatted 7");
        let p = std::panic::catch_unwind(|| std::panic::panic_any(42u8)).unwrap_err();
        assert_eq!(panic_message(p.as_ref()), "non-string panic payload");
    }
}
