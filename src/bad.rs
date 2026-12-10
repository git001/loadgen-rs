//! Badly behaving clients: named faults, each with a rate per request
//! (`--bad-<name> RATE`), for testing how a server copes with them.
//!
//! - Each request of a bad client draws at most one fault, weighted by the
//!   rates (their sum is at most 1.0).
//! - `--bad-share` makes only that share of the clients (connections) bad,
//!   spread evenly over the client indexes; the others behave.
//! - `--seed`: every lane (HTTP/3: every client) has its own random
//!   generator, derived from the seed and its index; whether its n-th request is disturbed depends
//!   only on the seed, the lane and n. With `-D` the number of requests
//!   depends on the run time; use `-n` to repeat a run exactly.
//! - A disturbed request counts in `requests_completed` and `bad_total`, not
//!   in `ok`, `err_*`, the latencies or `status_counts`, so that
//!   `requests_completed = ok + err_total + bad_total`.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::cli::Protocol;
use crate::metrics::ErrorClass;

/// Largest `--bad-cancel-after`: 1 TiB.
const CANCEL_AFTER_MAX: u64 = 1 << 40;
const SLOW_READ_FOR_MIN_S: f64 = 0.001;
const SLOW_READ_FOR_DEFAULT: Duration = Duration::from_secs(2);
const SLOW_READ_FOR_MAX_S: f64 = 3600.0;
const SLOW_SEND_PIECE_MAX: u32 = 16 * 1024;
const SLOW_SEND_GAP_MIN_S: f64 = 0.001;
const SLOW_SEND_GAP_DEFAULT: Duration = Duration::from_millis(500);
const SLOW_SEND_GAP_MAX_S: f64 = 60.0;
/// `--bad-share` in parts per million, for an exact share of the clients.
const SHARE_SCALE: u64 = 1_000_000;
/// Without `--bad-cancel-after` and without a known body length, a cancel
/// comes after a random 0..16 KiB of the body.
const CANCEL_UNKNOWN_LEN: u64 = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum SlowReadMode {
    /// Stop reading for `--bad-slow-read-for`, then go on.
    #[default]
    Pause,
    /// Never read again; the server has to end it.
    Stall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum SlowSendMode {
    /// Send in pieces with a gap between them.
    #[default]
    Drip,
    /// Send a part, then nothing more.
    Stall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum SlowSendPart {
    /// The request head (HTTP/1.1 only).
    #[default]
    Head,
    /// The request body.
    Body,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum BodyMode {
    /// content-length larger than the body sent, then wait.
    #[default]
    Short,
    /// More bytes than content-length says.
    Long,
    /// Close the connection (H1) or reset the stream (H2) in the body.
    Abort,
    /// HTTP/2 and HTTP/3 only: end of the stream before the announced end.
    EarlyEnd,
}

impl BodyMode {
    fn key(self) -> &'static str {
        match self {
            BodyMode::Short => "short",
            BodyMode::Long => "long",
            BodyMode::Abort => "abort",
            BodyMode::EarlyEnd => "early_end",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum DropMode {
    /// Close the connection normally (FIN).
    #[default]
    Close,
    /// Close it with SO_LINGER(0) (RST).
    Reset,
}

impl DropMode {
    fn key(self) -> &'static str {
        match self {
            DropMode::Close => "close",
            DropMode::Reset => "reset",
        }
    }
}

/// The options as given on the command line or in the FFI JSON config
/// (same names with `_`; durations in seconds with `_s`). Checked by
/// [`BadArgs::validate`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, clap::Args)]
#[serde(default)]
pub struct BadArgs {
    /// Seed for the faults (same seed and options: same requests disturbed
    /// per lane). Default: random, reported as `seed`.
    #[arg(long = "seed")]
    pub seed: Option<u64>,

    /// Share of the clients (connections) that behave badly, 0.0..=1.0;
    /// the others behave. Default 1.0.
    #[arg(long = "bad-share")]
    pub bad_share: Option<f64>,

    /// Rate (0.0..=1.0) of requests cancelled in the response: H1 closing
    /// the connection, H2 RST_STREAM(CANCEL), H3 STOP_SENDING.
    #[arg(long = "bad-cancel")]
    pub bad_cancel: Option<f64>,

    /// Cancel after this many body bytes (0 = right after the head).
    /// Default: random up to the length of the response.
    #[arg(long = "bad-cancel-after")]
    pub bad_cancel_after: Option<u64>,

    /// Rate of requests whose response is read slowly (H2: no
    /// WINDOW_UPDATE, H1: socket not read).
    #[arg(long = "bad-slow-read")]
    pub bad_slow_read: Option<f64>,

    /// How long a slow read stops reading (default 2s).
    #[arg(long = "bad-slow-read-for", value_parser = parse_duration_secs)]
    #[serde(rename = "bad_slow_read_for_s")]
    pub bad_slow_read_for: Option<f64>,

    /// pause: read again after --bad-slow-read-for; stall: never.
    #[arg(long = "bad-slow-read-mode")]
    pub bad_slow_read_mode: Option<SlowReadMode>,

    /// Rate of requests sent slowly (slowloris).
    #[arg(long = "bad-slow-send")]
    pub bad_slow_send: Option<f64>,

    /// Bytes per piece of a slow send (default 1).
    #[arg(long = "bad-slow-send-piece")]
    pub bad_slow_send_piece: Option<u32>,

    /// Gap between the pieces of a slow send (default 500ms).
    #[arg(long = "bad-slow-send-gap", value_parser = parse_duration_secs)]
    #[serde(rename = "bad_slow_send_gap_s")]
    pub bad_slow_send_gap: Option<f64>,

    /// drip: all pieces with gaps; stall: stop after a piece.
    #[arg(long = "bad-slow-send-mode")]
    pub bad_slow_send_mode: Option<SlowSendMode>,

    /// Which part is sent slowly: head (HTTP/1.1 only) or body.
    #[arg(long = "bad-slow-send-part")]
    pub bad_slow_send_part: Option<SlowSendPart>,

    /// Rate of requests with a wrong body (needs a body and a method
    /// that has one).
    #[arg(long = "bad-body")]
    pub bad_body: Option<f64>,

    /// short, long, abort, early-end (HTTP/2 and HTTP/3 only).
    #[arg(long = "bad-body-mode")]
    pub bad_body_mode: Option<BodyMode>,

    /// Rate of requests whose connection is just dropped.
    #[arg(long = "bad-drop")]
    pub bad_drop: Option<f64>,

    /// close (FIN) or reset (RST).
    #[arg(long = "bad-drop-mode")]
    pub bad_drop_mode: Option<DropMode>,
}

/// `--bad-slow-read-for 2s` → 2.0 (seconds, as in the FFI JSON).
fn parse_duration_secs(s: &str) -> Result<f64, String> {
    crate::cli::parse_duration(s).map(|d| d.as_secs_f64())
}

/// One fault a request can get.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadKind {
    Cancel,
    SlowRead,
    SlowSend,
    Body(BodyMode),
    Drop(DropMode),
}

impl BadKind {
    /// Its name in the report (`unexpected_reasons` keys).
    fn key(self) -> &'static str {
        match self {
            BadKind::Cancel => "cancel",
            BadKind::SlowRead => "slow_read",
            BadKind::SlowSend => "slow_send",
            BadKind::Body(_mode) => "body",
            BadKind::Drop(_mode) => "drop",
        }
    }

    /// Prefix of its `unexpected_reasons` keys: the name, with the mode
    /// for `body` and `drop` (e.g. `body.short`).
    fn reason_prefix(self) -> String {
        match self {
            BadKind::Body(mode) => format!("body.{}", mode.key()),
            BadKind::Drop(mode) => format!("drop.{}", mode.key()),
            kind => kind.key().to_string(),
        }
    }

    fn option(self) -> &'static str {
        match self {
            BadKind::Cancel => "--bad-cancel",
            BadKind::SlowRead => "--bad-slow-read",
            BadKind::SlowSend => "--bad-slow-send",
            BadKind::Body(_mode) => "--bad-body",
            BadKind::Drop(_mode) => "--bad-drop",
        }
    }

    /// Faults loadgen-rs can already cause; the others fail at start.
    /// Faults built for HTTP/3 too.
    fn on_h3(self) -> bool {
        match self {
            BadKind::Cancel | BadKind::SlowRead | BadKind::SlowSend => true,
            BadKind::Body(_mode) => true,
            BadKind::Drop(_mode) => true,
        }
    }

    fn implemented(self) -> bool {
        match self {
            BadKind::Cancel | BadKind::SlowRead | BadKind::SlowSend => true,
            BadKind::Body(_mode) => true,
            BadKind::Drop(_mode) => true,
        }
    }
}

/// The checked options.
#[derive(Debug, Clone)]
pub struct BadConfig {
    pub seed: u64,
    pub share: f64,
    /// The configured faults with their rates (> 0 or given as 0).
    kinds: Vec<(BadKind, f64)>,
    params: FaultParams,
}

/// The options of the faults, as each disturbed request needs them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FaultParams {
    cancel_after: Option<u64>,
    slow_read_for: Duration,
    slow_read_mode: SlowReadMode,
    slow_send: SlowSend,
}

/// `--bad-slow-send`: how the request goes out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlowSend {
    /// Bytes per piece.
    pub piece: usize,
    /// Pause between pieces.
    pub gap: Duration,
    pub mode: SlowSendMode,
    pub part: SlowSendPart,
}

impl Default for SlowSend {
    fn default() -> Self {
        Self {
            piece: 1,
            gap: SLOW_SEND_GAP_DEFAULT,
            mode: SlowSendMode::Drip,
            part: SlowSendPart::Head,
        }
    }
}

impl SlowSend {
    /// How many bytes of a part of `len` bytes go out: all (`drip`), or
    /// the first half (`stall`, which then sends nothing more).
    pub fn bytes_to_send(&self, len: usize) -> usize {
        match self.mode {
            SlowSendMode::Drip => len,
            SlowSendMode::Stall => len / 2,
        }
    }
}

/// What a disturbed request does: its fault and what it needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadAction {
    pub kind: BadKind,
    /// Random value of this request (e.g. where to cancel).
    random: u64,
    params: FaultParams,
    /// `drop`: where the connection is dropped (set by `with_drop_point`).
    drop_at: DropPoint,
}

/// `drop`: the point in a request at which its connection is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropPoint {
    /// Before the request head is sent.
    BeforeHead,
    /// Within the request head (HTTP/1.1: half of it sent).
    InHead,
    /// After the request is sent, before the response.
    AfterHead,
    /// After the response head, within the body.
    InResponse,
    /// Within the TLS handshake of a new connection (half a ClientHello).
    InHandshake,
}

impl DropPoint {
    /// Its name in the report (`bad.drop.<mode>.at`).
    pub fn key(self) -> &'static str {
        match self {
            DropPoint::BeforeHead => "before_head",
            DropPoint::InHead => "in_head",
            DropPoint::AfterHead => "after_head",
            DropPoint::InResponse => "in_response",
            DropPoint::InHandshake => "in_handshake",
        }
    }
}

impl BadAction {
    /// `drop`: one of `points` (those the protocol has), drawn evenly.
    pub fn with_drop_point(mut self, points: &[DropPoint]) -> Self {
        if !points.is_empty() {
            self.drop_at = points[(self.random % points.len() as u64) as usize];
        }
        self
    }

    /// `drop`: where to drop the connection.
    pub fn drop_point(&self) -> DropPoint {
        self.drop_at
    }

    /// `slow-read`: how long reading stops, and whether it goes on after.
    pub fn slow_read(&self) -> (Duration, SlowReadMode) {
        (self.params.slow_read_for, self.params.slow_read_mode)
    }

    /// `slow-send`: pieces, gap, mode and part.
    pub fn slow_send(&self) -> SlowSend {
        self.params.slow_send
    }

    /// `cancel`: body bytes to read before cancelling. `--bad-cancel-after`,
    /// else random below the announced body length (so it cancels inside
    /// the body), else random below 16 KiB.
    pub fn cancel_after(&self, content_length: Option<u64>) -> u64 {
        match (self.params.cancel_after, content_length) {
            (Some(after), Some(_content_length)) => after,
            (Some(after), None) => after,
            (None, Some(0)) => 0,
            (None, Some(len)) => self.random % len,
            (None, None) => self.random % CANCEL_UNKNOWN_LEN,
        }
    }
}

/// How a disturbed request ended, if not with an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadOutcome {
    /// The fault was done as planned.
    Done,
    /// The response came complete (before the fault could act, e.g. a body
    /// shorter than where to cancel, or after a slow read).
    Completed,
    /// The server ended it: closed the connection, reset the stream.
    EndedByServer,
    /// The server answered with this status: 4xx/5xx count as ended by
    /// the server, others as unexpected (e.g. 200 for a wrong body).
    Answered(u16),
    /// `drop`: the connection was dropped at this point.
    Dropped(DropPoint),
}

impl BadArgs {
    /// Checks the options; `None` when no `--bad-<name>` is given.
    pub fn validate(
        &self,
        protocol: Protocol,
        method: &http::Method,
        has_body: bool,
        request_timeout: Duration,
    ) -> Result<Option<BadConfig>> {
        let rates = [
            ("--bad-cancel", self.bad_cancel),
            ("--bad-slow-read", self.bad_slow_read),
            ("--bad-slow-send", self.bad_slow_send),
            ("--bad-body", self.bad_body),
            ("--bad-drop", self.bad_drop),
        ];
        for (name, rate) in rates {
            if let Some(rate) = rate
                && !(rate.is_finite() && (0.0..=1.0).contains(&rate))
            {
                bail!("{name} must be a rate from 0.0 to 1.0, got {rate}");
            }
        }

        // options of a fault without the fault are a mistake, not ignored
        let needs = [
            (
                self.bad_cancel_after.is_some(),
                "--bad-cancel-after",
                self.bad_cancel,
                "--bad-cancel",
            ),
            (
                self.bad_slow_read_for.is_some(),
                "--bad-slow-read-for",
                self.bad_slow_read,
                "--bad-slow-read",
            ),
            (
                self.bad_slow_read_mode.is_some(),
                "--bad-slow-read-mode",
                self.bad_slow_read,
                "--bad-slow-read",
            ),
            (
                self.bad_slow_send_piece.is_some(),
                "--bad-slow-send-piece",
                self.bad_slow_send,
                "--bad-slow-send",
            ),
            (
                self.bad_slow_send_gap.is_some(),
                "--bad-slow-send-gap",
                self.bad_slow_send,
                "--bad-slow-send",
            ),
            (
                self.bad_slow_send_mode.is_some(),
                "--bad-slow-send-mode",
                self.bad_slow_send,
                "--bad-slow-send",
            ),
            (
                self.bad_slow_send_part.is_some(),
                "--bad-slow-send-part",
                self.bad_slow_send,
                "--bad-slow-send",
            ),
            (
                self.bad_body_mode.is_some(),
                "--bad-body-mode",
                self.bad_body,
                "--bad-body",
            ),
            (
                self.bad_drop_mode.is_some(),
                "--bad-drop-mode",
                self.bad_drop,
                "--bad-drop",
            ),
        ];
        for (given, option, rate, fault) in needs {
            if given && rate.is_none() {
                bail!("{option} needs {fault}");
            }
        }

        let any_fault = rates.iter().any(|(_kind, rate)| rate.is_some());
        if !any_fault {
            if self.seed.is_some() || self.bad_share.is_some() {
                bail!("--seed and --bad-share need at least one --bad-<name> option");
            }
            return Ok(None);
        }

        let sum: f64 = rates.iter().filter_map(|(_kind, rate)| *rate).sum();
        if sum > 1.0 + 1e-9 {
            bail!("the --bad-<name> rates add up to {sum}, at most 1.0 (one fault per request)");
        }
        let share = self.bad_share.unwrap_or(1.0);
        if !(share.is_finite() && (0.0..=1.0).contains(&share)) {
            bail!("--bad-share must be from 0.0 to 1.0, got {share}");
        }

        if let Some(after) = self.bad_cancel_after
            && after > CANCEL_AFTER_MAX
        {
            bail!("--bad-cancel-after must be at most {CANCEL_AFTER_MAX} bytes, got {after}");
        }
        if let Some(secs) = self.bad_slow_read_for
            && !(SLOW_READ_FOR_MIN_S..=SLOW_READ_FOR_MAX_S).contains(&secs)
        {
            bail!(
                "--bad-slow-read-for must be from {}ms to {}s, got {secs}s",
                SLOW_READ_FOR_MIN_S * 1000.0,
                SLOW_READ_FOR_MAX_S
            );
        }
        let slow_read_for = self
            .bad_slow_read_for
            .map_or(SLOW_READ_FOR_DEFAULT, Duration::from_secs_f64);
        let slow_read_mode = self.bad_slow_read_mode.unwrap_or_default();
        if self.bad_slow_read.is_some()
            && slow_read_mode == SlowReadMode::Pause
            && slow_read_for >= request_timeout
        {
            bail!(
                "--bad-slow-read-for ({slow_read_for:?}) must be shorter than --request-timeout ({request_timeout:?})"
            );
        }
        if let Some(piece) = self.bad_slow_send_piece
            && !(1..=SLOW_SEND_PIECE_MAX).contains(&piece)
        {
            bail!(
                "--bad-slow-send-piece must be from 1 to {SLOW_SEND_PIECE_MAX} bytes, got {piece}"
            );
        }
        if let Some(secs) = self.bad_slow_send_gap
            && !(SLOW_SEND_GAP_MIN_S..=SLOW_SEND_GAP_MAX_S).contains(&secs)
        {
            bail!(
                "--bad-slow-send-gap must be from {}ms to {}s, got {secs}s",
                SLOW_SEND_GAP_MIN_S * 1000.0,
                SLOW_SEND_GAP_MAX_S
            );
        }
        if self.bad_slow_send.is_some()
            && protocol != Protocol::H1
            && self.bad_slow_send_part.unwrap_or_default() == SlowSendPart::Head
        {
            bail!(
                "--bad-slow-send on HTTP/2 and HTTP/3 can send only the body slowly: add --bad-slow-send-part body"
            );
        }
        if self.bad_slow_send.is_some()
            && self.bad_slow_send_part == Some(SlowSendPart::Body)
            && (!has_body || matches!(*method, http::Method::GET | http::Method::HEAD))
        {
            bail!(
                "--bad-slow-send-part body needs a request body (--data/--data-file) and e.g. --method POST"
            );
        }
        let body_mode = self.bad_body_mode.unwrap_or_default();
        if self.bad_body.is_some() {
            if !has_body || matches!(*method, http::Method::GET | http::Method::HEAD) {
                bail!(
                    "--bad-body needs a request body (--data/--data-file) and e.g. --method POST"
                );
            }
            if body_mode == BodyMode::EarlyEnd && protocol == Protocol::H1 {
                bail!("--bad-body-mode early-end is for HTTP/2 and HTTP/3 only");
            }
        }

        let kinds: Vec<(BadKind, f64)> = [
            (BadKind::Cancel, self.bad_cancel),
            (BadKind::SlowRead, self.bad_slow_read),
            (BadKind::SlowSend, self.bad_slow_send),
            (BadKind::Body(body_mode), self.bad_body),
            (
                BadKind::Drop(self.bad_drop_mode.unwrap_or_default()),
                self.bad_drop,
            ),
        ]
        .into_iter()
        .filter_map(|(kind, rate)| rate.map(|rate| (kind, rate)))
        .collect();
        for (kind, _rate) in &kinds {
            if !kind.implemented() {
                bail!("{} is not implemented yet", kind.option());
            }
            if protocol == Protocol::H3 && !kind.on_h3() {
                bail!("{} is not implemented for HTTP/3 yet", kind.option());
            }
        }

        Ok(Some(BadConfig {
            seed: self.seed.unwrap_or_else(random_seed),
            share,
            kinds,
            params: FaultParams {
                cancel_after: self.bad_cancel_after,
                slow_read_for,
                slow_read_mode,
                slow_send: SlowSend {
                    piece: self.bad_slow_send_piece.unwrap_or(1) as usize,
                    gap: self
                        .bad_slow_send_gap
                        .map_or(SLOW_SEND_GAP_DEFAULT, Duration::from_secs_f64),
                    mode: self.bad_slow_send_mode.unwrap_or_default(),
                    part: self.bad_slow_send_part.unwrap_or_default(),
                },
            },
        }))
    }
}

fn random_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_nanos() as u64;
    mix(nanos ^ (u64::from(std::process::id()) << 32))
}

/// SplitMix64: small, fast, and the same on every platform.
#[derive(Debug, Clone)]
pub struct SplitMix64(u64);

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in [0, 1).
    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
    }
}

fn mix(x: u64) -> u64 {
    SplitMix64::new(x).next_u64()
}

/// Whether client `index` is bad: exactly floor(n * share) of the first n
/// clients are, spread evenly.
fn client_is_bad(index: u64, share: f64) -> bool {
    let ppm = (share * SHARE_SCALE as f64).round() as u64;
    (index + 1) * ppm / SHARE_SCALE > index * ppm / SHARE_SCALE
}

impl BadConfig {
    /// The plans of `lanes` lanes starting at global lane `lane_base`;
    /// `lanes_per_client` lanes share a client (connection).
    pub fn lane_plans(
        &self,
        lane_base: usize,
        lanes: usize,
        lanes_per_client: usize,
    ) -> Vec<LanePlan> {
        let lanes_per_client = lanes_per_client.max(1);
        let mut cumulative = Vec::with_capacity(self.kinds.len());
        let mut sum = 0.0;
        for &(kind, rate) in &self.kinds {
            sum += rate;
            cumulative.push((kind, sum));
        }
        (0..lanes)
            .map(|idx| {
                let lane = (lane_base + idx) as u64;
                LanePlan {
                    bad: client_is_bad(lane / lanes_per_client as u64, self.share),
                    seed: mix(self.seed ^ mix(lane)),
                    index: 0,
                    cumulative: cumulative.clone(),
                    params: self.params,
                }
            })
            .collect()
    }

    /// Whether client `client` (global index) reads slowly at times
    /// (`--bad-slow-read`): its connections get small receive buffers.
    pub fn slows_reads(&self, client: usize) -> bool {
        self.kinds
            .iter()
            .any(|(kind, _rate)| *kind == BadKind::SlowRead)
            && client_is_bad(client as u64, self.share)
    }

    /// The configured `drop` fault, if any (for `collateral`).
    pub fn drop_kind(&self) -> Option<BadKind> {
        self.kinds
            .iter()
            .map(|(kind, _rate)| *kind)
            .find(|kind| matches!(kind, BadKind::Drop(_mode)))
    }

    /// Empty counters for the configured faults (so they show `sent: 0`).
    pub fn new_summary(&self) -> BadSummary {
        let mut summary = BadSummary {
            seed: self.seed,
            bad_share: self.share,
            ..BadSummary::default()
        };
        for &(kind, _rate) in &self.kinds {
            summary.bad.counts_mut(kind);
        }
        summary
    }
}

/// Which requests of one lane are disturbed, and how.
#[derive(Debug, Clone)]
pub struct LanePlan {
    bad: bool,
    seed: u64,
    /// Index of the lane's next measured request.
    index: u64,
    /// The faults with their cumulative rates.
    cumulative: Vec<(BadKind, f64)>,
    params: FaultParams,
}

impl LanePlan {
    /// Whether the lane belongs to a bad client.
    pub fn is_bad(&self) -> bool {
        self.bad
    }

    /// The fault for the lane's next measured request, if any.
    pub fn draw(&mut self) -> Option<BadAction> {
        if !self.bad {
            return None;
        }
        let index = self.index;
        self.index += 1;
        let mut rng = SplitMix64::new(self.seed ^ mix(index));
        let u = rng.next_f64();
        let kind = self
            .cumulative
            .iter()
            .find(|(_kind, upto)| u < *upto)
            .map(|(kind, _upto)| *kind)?;
        Some(BadAction {
            kind,
            random: rng.next_u64(),
            drop_at: DropPoint::AfterHead,
            params: self.params,
        })
    }
}

/// Requests of the clients that behave.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GoodCounts {
    pub requests: u64,
    pub ok: u64,
    pub err_total: u64,
}

/// Counters of one fault (one mode for `body` and `drop`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BadCounts {
    /// Requests disturbed so.
    pub sent: u64,
    /// The response came complete anyway (slow read/send).
    pub completed: u64,
    /// The server ended it (close, RST_STREAM, error status).
    pub ended_by_server: u64,
    /// Statuses the server answered with.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub status: BTreeMap<u16, u64>,
    /// `drop`: at which point of the request (`before_head`, `in_head`,
    /// `after_head`, `in_response`, `in_handshake`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub at: BTreeMap<String, u64>,
    /// The server did not behave as expected (reasons: `unexpected_reasons`).
    pub unexpected: u64,
    /// `drop` (HTTP/2, HTTP/3): other requests of the dropped connection
    /// that failed with it; not counted in `err_*`.
    pub collateral: u64,
}

impl BadCounts {
    fn add(&mut self, other: &BadCounts) {
        self.sent += other.sent;
        self.collateral += other.collateral;
        self.completed += other.completed;
        self.ended_by_server += other.ended_by_server;
        self.unexpected += other.unexpected;
        add_map(&mut self.status, &other.status);
        add_map(&mut self.at, &other.at);
    }
}

fn add_map<K: Ord + Clone>(into: &mut BTreeMap<K, u64>, from: &BTreeMap<K, u64>) {
    for (key, count) in from {
        *into.entry(key.clone()).or_insert(0) += count;
    }
}

/// Counters per fault; only the configured ones are present.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BadReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel: Option<BadCounts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slow_read: Option<BadCounts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slow_send: Option<BadCounts>,
    /// Per `--bad-body-mode`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub body: BTreeMap<String, BadCounts>,
    /// Per `--bad-drop-mode`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub drop: BTreeMap<String, BadCounts>,
}

impl BadReport {
    fn counts_mut(&mut self, kind: BadKind) -> &mut BadCounts {
        match kind {
            BadKind::Cancel => self.cancel.get_or_insert_default(),
            BadKind::SlowRead => self.slow_read.get_or_insert_default(),
            BadKind::SlowSend => self.slow_send.get_or_insert_default(),
            BadKind::Body(mode) => self.body.entry(mode.key().to_string()).or_default(),
            BadKind::Drop(mode) => self.drop.entry(mode.key().to_string()).or_default(),
        }
    }

    fn add(&mut self, other: &BadReport) {
        for (into, from) in [
            (&mut self.cancel, &other.cancel),
            (&mut self.slow_read, &other.slow_read),
            (&mut self.slow_send, &other.slow_send),
        ] {
            if let Some(from) = from {
                into.get_or_insert_default().add(from);
            }
        }
        for (into, from) in [(&mut self.body, &other.body), (&mut self.drop, &other.drop)] {
            for (mode, counts) in from {
                into.entry(mode.clone()).or_default().add(counts);
            }
        }
    }
}

/// The report fields of a run with `--bad-<name>` options (flattened into
/// `RunReport`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BadSummary {
    pub seed: u64,
    pub bad_share: f64,
    /// Disturbed requests (all faults).
    pub bad_total: u64,
    /// Requests of the clients that behave.
    pub good: GoodCounts,
    pub bad: BadReport,
    #[serde(default)]
    pub unexpected_reasons: BTreeMap<String, u64>,
}

impl BadSummary {
    /// A request that failed as a fault dropped its connection (HTTP/2,
    /// HTTP/3: the other streams of it); counted there, not as an error.
    pub fn record_collateral(&mut self, kind: BadKind) {
        self.bad_total += 1;
        self.bad.counts_mut(kind).collateral += 1;
    }

    /// A completed request of a good client.
    pub fn record_good(&mut self, ok: bool) {
        self.good.requests += 1;
        if ok {
            self.good.ok += 1;
        } else {
            self.good.err_total += 1;
        }
    }

    /// A disturbed request and how it ended; an error is unexpected,
    /// counted with its class as reason (e.g. `cancel.timeout`), as is a
    /// status below 400 (e.g. `body.short.status_200`).
    pub fn record(&mut self, kind: BadKind, outcome: Result<BadOutcome, ErrorClass>) {
        self.bad_total += 1;
        let counts = self.bad.counts_mut(kind);
        counts.sent += 1;
        let reason = match outcome {
            Ok(BadOutcome::Done) => None,
            Ok(BadOutcome::Completed) => {
                counts.completed += 1;
                None
            }
            Ok(BadOutcome::Dropped(point)) => {
                *counts.at.entry(point.key().to_string()).or_insert(0) += 1;
                None
            }
            Ok(BadOutcome::EndedByServer) => {
                counts.ended_by_server += 1;
                None
            }
            Ok(BadOutcome::Answered(status)) => {
                *counts.status.entry(status).or_insert(0) += 1;
                if status >= 400 {
                    counts.ended_by_server += 1;
                    None
                } else if kind == BadKind::SlowSend {
                    // the server waited for the whole slow request: allowed
                    counts.completed += 1;
                    None
                } else {
                    Some(format!("status_{status}"))
                }
            }
            Err(class) => Some(
                match class {
                    ErrorClass::Connect => "connect",
                    ErrorClass::Tls => "tls",
                    ErrorClass::Timeout => "timeout",
                    ErrorClass::Http => "http",
                }
                .to_string(),
            ),
        };
        if let Some(reason) = reason {
            counts.unexpected += 1;
            *self
                .unexpected_reasons
                .entry(format!("{}.{reason}", kind.reason_prefix()))
                .or_insert(0) += 1;
        }
    }

    /// Adds the counters of `other` (seed and share stay).
    pub fn add(&mut self, other: &BadSummary) {
        self.bad_total += other.bad_total;
        self.good.requests += other.good.requests;
        self.good.ok += other.good.ok;
        self.good.err_total += other.good.err_total;
        self.bad.add(&other.bad);
        add_map(&mut self.unexpected_reasons, &other.unexpected_reasons);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Args {
        #[command(flatten)]
        bad: BadArgs,
    }

    fn args(list: &[&str]) -> BadArgs {
        let mut argv = vec!["test"];
        argv.extend_from_slice(list);
        Args::try_parse_from(argv).expect("valid arguments").bad
    }

    fn check(list: &[&str], protocol: Protocol) -> Result<Option<BadConfig>> {
        args(list).validate(protocol, &http::Method::GET, false, Duration::from_secs(30))
    }

    fn config(seed: u64, share: f64, kinds: Vec<(BadKind, f64)>) -> BadConfig {
        BadConfig {
            seed,
            share,
            kinds,
            params: FaultParams {
                cancel_after: None,
                slow_read_for: SLOW_READ_FOR_DEFAULT,
                slow_read_mode: SlowReadMode::Pause,
                slow_send: SlowSend::default(),
            },
        }
    }

    fn error(list: &[&str], protocol: Protocol) -> String {
        check(list, protocol).expect_err("start error").to_string()
    }

    #[test]
    fn no_fault_means_no_config() {
        assert!(check(&[], Protocol::H1).expect("valid").is_none());
    }

    #[test]
    fn invalid_options_fail_at_start() {
        assert!(error(&["--bad-cancel", "1.5"], Protocol::H1).contains("0.0 to 1.0"));
        assert!(error(&["--bad-cancel", "NaN"], Protocol::H1).contains("0.0 to 1.0"));
        assert!(error(&["--seed", "1"], Protocol::H1).contains("need at least one"));
        assert!(error(&["--bad-share", "0.5"], Protocol::H1).contains("need at least one"));
        assert!(error(&["--bad-cancel-after", "10"], Protocol::H1).contains("needs --bad-cancel"));
        assert!(error(&["--bad-drop-mode", "reset"], Protocol::H1).contains("needs --bad-drop"));
        assert!(
            error(&["--bad-cancel", "0.6", "--bad-drop", "0.6"], Protocol::H1)
                .contains("add up to")
        );
        assert!(
            error(&["--bad-cancel", "0.1", "--bad-share", "2"], Protocol::H1)
                .contains("--bad-share")
        );
        assert!(check(&["--bad-cancel", "0.1"], Protocol::H3).is_ok());
        assert!(
            error(
                &["--bad-slow-read", "0.1", "--bad-slow-read-for", "7200s"],
                Protocol::H1
            )
            .contains("--bad-slow-read-for")
        );
        assert!(
            error(
                &["--bad-slow-send", "0.1", "--bad-slow-send-piece", "0"],
                Protocol::H1
            )
            .contains("--bad-slow-send-piece")
        );
        assert!(
            error(
                &["--bad-slow-send", "0.1", "--bad-slow-send-gap", "0ms"],
                Protocol::H1
            )
            .contains("--bad-slow-send-gap")
        );
        assert!(error(&["--bad-slow-send", "0.1"], Protocol::H2).contains("only the body"));
        assert!(error(&["--bad-body", "0.1"], Protocol::H1).contains("needs a request body"));
        let early_end = args(&["--bad-body", "0.1", "--bad-body-mode", "early-end"]).validate(
            Protocol::H1,
            &http::Method::POST,
            true,
            Duration::from_secs(30),
        );
        assert!(
            early_end
                .expect_err("start error")
                .to_string()
                .contains("HTTP/2 and HTTP/3 only")
        );
    }

    #[test]
    fn faults_not_built_yet_fail_at_start() {
        assert!(
            check(
                &["--bad-drop", "0.1", "--bad-drop-mode", "reset"],
                Protocol::H3
            )
            .is_ok()
        );
        let body = args(&["--bad-body", "0.1", "--bad-body-mode", "early-end"]).validate(
            Protocol::H3,
            &http::Method::POST,
            true,
            Duration::from_secs(30),
        );
        assert!(body.is_ok(), "{body:?}");
        assert!(check(&["--bad-cancel", "0.1"], Protocol::H2).is_ok());
    }

    #[test]
    fn slow_read_options() {
        let cfg = check(
            &[
                "--bad-slow-read",
                "0.5",
                "--bad-slow-read-for",
                "1500ms",
                "--bad-share",
                "0.5",
            ],
            Protocol::H3,
        )
        .expect("valid")
        .expect("configured");
        assert_eq!(
            cfg.params.slow_read_for,
            Duration::from_millis(1500),
            "{cfg:?}"
        );
        assert_eq!(cfg.params.slow_read_mode, SlowReadMode::Pause);
        // only the bad clients get small receive buffers
        assert!(!cfg.slows_reads(0));
        assert!(cfg.slows_reads(1));
        let cancel_only = check(&["--bad-cancel", "1"], Protocol::H1)
            .expect("valid")
            .expect("configured");
        assert!(!cancel_only.slows_reads(1));

        let too_long = args(&["--bad-slow-read", "0.1", "--bad-slow-read-for", "30s"]).validate(
            Protocol::H2,
            &http::Method::GET,
            false,
            Duration::from_secs(30),
        );
        assert!(
            too_long
                .expect_err("start error")
                .to_string()
                .contains("shorter than --request-timeout")
        );
        // a stall waits for the server or the request timeout
        assert!(
            check(
                &["--bad-slow-read", "0.1", "--bad-slow-read-mode", "stall"],
                Protocol::H2
            )
            .is_ok()
        );
    }

    #[test]
    fn slow_send_options() {
        let cfg = check(
            &[
                "--bad-slow-send",
                "0.5",
                "--bad-slow-send-piece",
                "8",
                "--bad-slow-send-gap",
                "20ms",
                "--bad-slow-send-mode",
                "stall",
            ],
            Protocol::H1,
        )
        .expect("valid")
        .expect("configured");
        let s = cfg.params.slow_send;
        assert_eq!(
            (s.piece, s.gap, s.mode, s.part),
            (
                8,
                Duration::from_millis(20),
                SlowSendMode::Stall,
                SlowSendPart::Head
            )
        );
        assert_eq!(s.bytes_to_send(100), 50);
        assert_eq!(SlowSend::default().bytes_to_send(100), 100);
        assert!(
            error(
                &["--bad-slow-send", "0.1", "--bad-slow-send-part", "body"],
                Protocol::H1
            )
            .contains("needs a request body")
        );
        let body = args(&["--bad-slow-send", "0.1", "--bad-slow-send-part", "body"]).validate(
            Protocol::H3,
            &http::Method::POST,
            true,
            Duration::from_secs(30),
        );
        assert!(body.is_ok(), "{body:?}");
    }

    #[test]
    fn drop_points_and_counting() {
        let mut plan = config(12, 1.0, vec![(BadKind::Drop(DropMode::Reset), 1.0)])
            .lane_plans(0, 1, 1)
            .remove(0);
        let points = [
            DropPoint::BeforeHead,
            DropPoint::AfterHead,
            DropPoint::InResponse,
        ];
        let mut seen = std::collections::BTreeSet::new();
        for _draw in 0..200 {
            let action = plan.draw().expect("drawn").with_drop_point(&points);
            seen.insert(action.drop_point().key());
        }
        assert_eq!(seen.len(), 3, "all points drawn: {seen:?}");

        let kind = BadKind::Drop(DropMode::Reset);
        let mut s = config(1, 1.0, vec![(kind, 1.0)]).new_summary();
        s.record(kind, Ok(BadOutcome::Dropped(DropPoint::InHead)));
        s.record(kind, Ok(BadOutcome::Dropped(DropPoint::InHead)));
        s.record_collateral(kind);
        let counts = &s.bad.drop["reset"];
        assert_eq!(counts.sent, 2);
        assert_eq!(counts.at.get("in_head"), Some(&2));
        assert_eq!(counts.collateral, 1);
        assert_eq!(s.bad_total, 3, "collateral requests are disturbed ones too");
    }

    #[test]
    fn cancel_point() {
        let action = |after, random| BadAction {
            kind: BadKind::Cancel,
            random,
            drop_at: DropPoint::AfterHead,
            params: FaultParams {
                cancel_after: after,
                slow_read_for: SLOW_READ_FOR_DEFAULT,
                slow_read_mode: SlowReadMode::Pause,
                slow_send: SlowSend::default(),
            },
        };
        assert_eq!(action(Some(5), 99).cancel_after(Some(3)), 5);
        assert_eq!(action(None, 99).cancel_after(Some(10)), 9);
        assert_eq!(action(None, 99).cancel_after(Some(0)), 0);
        assert_eq!(action(None, 99).cancel_after(None), 99);
        assert_eq!(action(None, CANCEL_UNKNOWN_LEN + 1).cancel_after(None), 1);
        // always inside a known body
        for random in 0..1000 {
            assert!(action(None, random).cancel_after(Some(64)) < 64);
        }
        let mut plan = config(3, 1.0, vec![(BadKind::Cancel, 1.0)])
            .lane_plans(0, 1, 1)
            .remove(0);
        let a = plan.draw().expect("drawn");
        let b = plan.draw().expect("drawn");
        assert_ne!(a.random, b.random, "random per request");
    }

    #[test]
    fn bench_config_json_names() {
        let json = serde_json::json!({
            "seed": 7, "bad_share": 0.5, "bad_slow_read": 0.25,
            "bad_slow_read_for_s": 1.5, "bad_slow_read_mode": "stall",
            "bad_body_mode": "early-end"
        });
        let parsed: BadArgs = serde_json::from_value(json).expect("valid JSON");
        assert_eq!(parsed.seed, Some(7));
        assert_eq!(parsed.bad_slow_read_for, Some(1.5));
        assert_eq!(parsed.bad_slow_read_mode, Some(SlowReadMode::Stall));
        assert_eq!(parsed.bad_body_mode, Some(BodyMode::EarlyEnd));
        let cli = args(&["--bad-slow-read", "0.25", "--bad-slow-read-for", "1500ms"]);
        assert_eq!(cli.bad_slow_read_for, Some(1.5));
    }

    #[test]
    fn share_picks_an_exact_even_share_of_clients() {
        let bad = |share: f64, n: u64| (0..n).filter(|&i| client_is_bad(i, share)).count();
        assert_eq!(bad(1.0, 100), 100);
        assert_eq!(bad(0.0, 100), 0);
        assert_eq!(bad(0.2, 10), 2);
        assert_eq!(bad(0.29, 100), 29);
        assert_eq!(bad(0.5, 7), 3);
        // spread evenly, not the first ones
        assert_eq!(
            (0..10).map(|i| client_is_bad(i, 0.2)).collect::<Vec<_>>(),
            [
                false, false, false, false, true, false, false, false, false, true
            ]
        );
    }

    #[test]
    fn lanes_of_one_client_share_its_behaviour() {
        let cfg = config(1, 0.5, vec![(BadKind::Cancel, 1.0)]);
        // 4 clients with 3 lanes each
        let plans = cfg.lane_plans(0, 12, 3);
        let bad: Vec<bool> = plans.iter().map(LanePlan::is_bad).collect();
        assert_eq!(
            bad,
            [
                false, false, false, true, true, true, false, false, false, true, true, true
            ]
        );
        // a worker's lanes continue the global lane numbering
        let rest = cfg.lane_plans(6, 6, 3);
        assert_eq!(
            rest.iter().map(LanePlan::is_bad).collect::<Vec<_>>(),
            bad[6..]
        );
    }

    fn draws(cfg: &BadConfig, lane_base: usize, n: usize) -> Vec<Option<BadKind>> {
        let mut plan = cfg.lane_plans(lane_base, 1, 1).remove(0);
        std::iter::repeat_with(|| plan.draw().map(|a| a.kind))
            .take(n)
            .collect()
    }

    #[test]
    fn same_seed_same_requests_disturbed() {
        let kinds = vec![
            (BadKind::Cancel, 0.2),
            (BadKind::Drop(DropMode::Reset), 0.1),
        ];
        let a = draws(&config(42, 1.0, kinds.clone()), 3, 1000);
        assert_eq!(a, draws(&config(42, 1.0, kinds.clone()), 3, 1000));
        assert_ne!(a, draws(&config(43, 1.0, kinds.clone()), 3, 1000));
        assert_ne!(a, draws(&config(42, 1.0, kinds), 4, 1000), "per lane");
    }

    #[test]
    fn draws_follow_the_rates() {
        let n = 100_000;
        let cfg = config(
            9,
            1.0,
            vec![
                (BadKind::Cancel, 0.1),
                (BadKind::SlowRead, 0.0),
                (BadKind::Body(BodyMode::Long), 0.3),
            ],
        );
        let d = draws(&cfg, 0, n);
        let count = |kind| d.iter().filter(|k| **k == Some(kind)).count() as f64 / n as f64;
        assert!((count(BadKind::Cancel) - 0.1).abs() < 0.01);
        assert_eq!(count(BadKind::SlowRead), 0.0);
        assert!((count(BadKind::Body(BodyMode::Long)) - 0.3).abs() < 0.01);
        let none = d.iter().filter(|k| k.is_none()).count() as f64 / n as f64;
        assert!((none - 0.6).abs() < 0.01);

        let all = draws(&config(9, 1.0, vec![(BadKind::Cancel, 1.0)]), 0, 1000);
        assert!(all.iter().all(|k| *k == Some(BadKind::Cancel)));
    }

    #[test]
    fn good_lanes_draw_nothing() {
        let cfg = config(5, 0.0, vec![(BadKind::Cancel, 1.0)]);
        assert!(draws(&cfg, 0, 100).iter().all(Option::is_none));
    }

    #[test]
    fn summary_counts_merge_and_json() {
        let cfg = config(
            11,
            0.25,
            vec![
                (BadKind::Cancel, 0.1),
                (BadKind::Drop(DropMode::Close), 0.1),
            ],
        );
        let mut a = cfg.new_summary();
        a.record_good(true);
        a.record_good(false);
        a.record(BadKind::Cancel, Ok(BadOutcome::Done));
        let mut b = cfg.new_summary();
        b.record_good(true);
        b.record(BadKind::Cancel, Err(ErrorClass::Timeout));
        b.record(BadKind::Drop(DropMode::Close), Ok(BadOutcome::Completed));
        a.add(&b);

        assert_eq!(a.seed, 11);
        assert_eq!(a.bad_total, 3);
        assert_eq!(
            a.good,
            GoodCounts {
                requests: 3,
                ok: 2,
                err_total: 1
            }
        );
        assert_eq!(a.bad.cancel.as_ref().map(|c| c.sent), Some(2));
        assert_eq!(a.bad.drop.get("close").map(|c| c.sent), Some(1));
        assert_eq!(a.bad.cancel.as_ref().map(|c| c.unexpected), Some(1));
        assert_eq!(a.bad.drop.get("close").map(|c| c.completed), Some(1));
        assert_eq!(a.unexpected_reasons.get("cancel.timeout"), Some(&1));

        // body: a status of 400 and above ends it as expected, below is unexpected
        let mut c = config(1, 1.0, vec![(BadKind::Body(BodyMode::Short), 1.0)]).new_summary();
        let short = BadKind::Body(BodyMode::Short);
        c.record(short, Ok(BadOutcome::Answered(408)));
        c.record(short, Ok(BadOutcome::Answered(200)));
        c.record(short, Ok(BadOutcome::EndedByServer));
        let counts = &c.bad.body["short"];
        assert_eq!(counts.sent, 3);
        assert_eq!(counts.ended_by_server, 2);
        assert_eq!(counts.unexpected, 1);
        assert_eq!(counts.status.get(&408), Some(&1));
        assert_eq!(counts.status.get(&200), Some(&1));
        assert_eq!(c.unexpected_reasons.get("body.short.status_200"), Some(&1));

        // slow-send: a server that waits for the whole request may answer
        let mut d = config(1, 1.0, vec![(BadKind::SlowSend, 1.0)]).new_summary();
        d.record(BadKind::SlowSend, Ok(BadOutcome::Answered(200)));
        d.record(BadKind::SlowSend, Ok(BadOutcome::Answered(408)));
        let counts = d.bad.slow_send.as_ref().expect("slow_send counters");
        assert_eq!(
            (counts.completed, counts.ended_by_server, counts.unexpected),
            (1, 1, 0)
        );
        assert!(d.unexpected_reasons.is_empty());

        let json = serde_json::to_value(&a).expect("serializable");
        assert_eq!(json["bad"]["cancel"]["sent"], 2);
        assert_eq!(json["bad"]["cancel"]["unexpected"], 1);
        assert_eq!(json["bad"]["drop"]["close"]["sent"], 1);
        assert!(
            json["bad"].get("slow_read").is_none(),
            "only configured faults"
        );
        assert_eq!(json["good"]["err_total"], 1);
        let back: BadSummary = serde_json::from_value(json).expect("round trip");
        assert_eq!(back, a);
    }

    #[test]
    fn configured_faults_show_zero_counters() {
        let cfg = config(1, 1.0, vec![(BadKind::Body(BodyMode::EarlyEnd), 0.0)]);
        let json = serde_json::to_value(cfg.new_summary()).expect("serializable");
        assert_eq!(json["bad"]["body"]["early_end"]["sent"], 0);
    }
}
