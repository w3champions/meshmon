//! Probing shared types and prober modules.
//!
//! The agent runs four probers per target: ICMP reachability (`icmp.rs`,
//! surge-ping), TCP echo (`tcp.rs`), UDP echo (`udp.rs`), and trippy MTR
//! (`trippy.rs`). They feed the supervisor over two distinct channels
//! that carry different signal types:
//!
//! - **Reachability** — ICMP/TCP/UDP probers emit [`ProbeObservation`]s
//!   on the supervisor's `obs_tx`. One probe → one outcome → one sample
//!   in `RollingStats[Protocol]`. This is what `meshmon_path_failure_rate`
//!   reflects.
//! - **Topology** — trippy emits [`RouteTraceMsg`] on a dedicated
//!   `route_trace_tx`. One MTR round → many per-hop observations →
//!   one route-tracker update. Trippy never feeds `RollingStats`.
//!
//! Sharing a transport between the two would conflate per-round trippy
//! false-timeouts (a topology artifact of intermediate-hop behavior) with
//! per-probe reachability outcomes — the kind of conflation that turns a
//! healthy ICMP path's metric into double-digit phantom loss.
//!
//! ICMP pingers borrow from the process-wide [`IcmpClientPool`] so the
//! raw-socket count is one per address family regardless of target count.

pub mod echo_tcp;
pub mod echo_udp;
pub mod icmp;
mod icmp_pool;
pub use icmp_pool::IcmpClientPool;
pub mod oneshot;
pub mod tcp;
pub mod trippy;
pub mod udp;
pub mod wire;

// Re-export the shared allocator so `oneshot` can reach it via
// `crate::probing::next_trace_id()` without importing from trippy directly.
// Consumed by `probing::oneshot` once Task 3 wires real ICMP tracers.
#[allow(unused_imports)]
pub(crate) use trippy::next_trace_id;

use std::net::IpAddr;

/// One probe outcome reported by a prober. The supervisor maps these onto
/// `RollingStats` counters; see spec 02 § Probe outcomes.
#[derive(Debug, Clone)]
pub enum ProbeOutcome {
    /// Probe completed successfully.
    Success {
        /// Round-trip time in microseconds.
        rtt_micros: u32,
    },
    /// Probe sent but no response within the per-probe deadline.
    Timeout,
    /// Probe was actively refused. For TCP this is an RST (or equivalent
    /// "connection refused"). For UDP this is the peer's listener sending
    /// back the `0xFFFFFFFF` rejection marker (see spec 02 § UDP wire
    /// protocol).
    Refused,
    /// Local/socket-level error (bind failure, unreachable, etc.). Logged
    /// and counted as failure; the string is for operator diagnosis only.
    Error(String),
}

impl ProbeOutcome {
    /// Convenience: did this probe succeed?
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Success { .. })
    }

    /// RTT if present (only on success).
    pub fn rtt_micros(&self) -> Option<u32> {
        match self {
            Self::Success { rtt_micros } => Some(*rtt_micros),
            _ => None,
        }
    }
}

/// One observation emitted into the supervisor's mpsc channel.
#[derive(Debug, Clone)]
pub struct ProbeObservation {
    /// Protocol that produced this observation.
    pub protocol: meshmon_protocol::Protocol,
    /// Target agent ID this observation is for.
    pub target_id: String,
    /// Outcome.
    pub outcome: ProbeOutcome,
    /// Hop-level detail from trippy. `None` for TCP/UDP direct pings.
    pub hops: Option<Vec<HopObservation>>,
    /// Monotonic instant when the probe was sent. Used for window math
    /// (rolling stats, state-machine dwell timers). NOT wall-clock time.
    pub observed_at: tokio::time::Instant,
}

/// One hop observed during a traceroute probe.
#[derive(Debug, Clone, PartialEq)]
pub struct HopObservation {
    /// 1-indexed hop position (TTL).
    pub position: u8,
    /// IP of the responding router. `None` if the hop timed out (star).
    pub ip: Option<IpAddr>,
    /// RTT in microseconds. `None` if the hop timed out.
    pub rtt_micros: Option<u32>,
}

/// A completed MTR round from trippy. Distinct from `ProbeObservation` because
/// it represents *topology data*, not a *reachability sample* — it must never
/// flow into `RollingStats` / `meshmon_path_failure_rate`. The supervisor
/// routes it to the route tracker only.
#[derive(Debug, Clone)]
pub struct RouteTraceMsg {
    /// Target agent ID this trace is for.
    pub target_id: String,
    /// Protocol of the trace (always `Icmp` today; kept for symmetry).
    pub protocol: meshmon_protocol::Protocol,
    /// Per-hop observations from this round, ordered by TTL.
    pub hops: Vec<HopObservation>,
    /// Monotonic instant when the round completed.
    pub observed_at: tokio::time::Instant,
}

/// Probe rate in probes per second. Zero means "do not probe."
///
/// A rate update is delivered via `tokio::sync::watch` to TCP and UDP
/// probers (trippy uses the richer `TrippyRate` because it also needs to
/// know the current primary protocol).
///
/// # NaN invariant
///
/// `PartialEq` is derived from the raw `f64`, where `NaN != NaN`. The
/// supervisor's `publish_if_changed` uses this equality to skip no-op
/// watch updates; if a `NaN` ever reached a rate watch channel, every
/// subsequent tick would compare unequal and re-wake the prober even on
/// identical inputs, defeating the dedup guard. Today `rates_for_mode`
/// cannot produce NaN because config validation rejects non-finite
/// values — but any future constructor must sanitize before
/// constructing `ProbeRate`. Zero is legal (idle); negatives are
/// treated as idle by `next_interval`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProbeRate(pub f64);

impl ProbeRate {
    /// Compute the per-probe interval with ±20% jitter, or `None` if the
    /// rate is zero / non-finite (caller should idle until the next rate
    /// update).
    pub fn next_interval(self, rng: &mut impl rand::RngExt) -> Option<std::time::Duration> {
        let pps = self.0;
        if !pps.is_finite() || pps <= 0.0 {
            return None;
        }
        let mean = 1.0 / pps;
        let jitter: f64 = mean * rng.random_range(-0.2..=0.2);
        let secs = (mean + jitter).max(0.001);
        Some(std::time::Duration::from_secs_f64(secs))
    }
}

/// Trippy rate update: both the primary protocol (which determines
/// trippy's MTR mode) and the pps. When `protocol` changes in a `watch`
/// update the trippy driver tears down its cached tracer and builds a new
/// one; pps changes alone do not rebuild.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrippyRate {
    pub protocol: meshmon_protocol::Protocol,
    /// Probes per second. Same NaN invariant as [`ProbeRate`]: the
    /// supervisor's `publish_if_changed` dedup relies on raw `f64`
    /// equality, so callers must not construct `TrippyRate` with a NaN
    /// pps. Zero is legal (idle).
    pub pps: f64,
}

impl TrippyRate {
    pub fn idle() -> Self {
        Self {
            protocol: meshmon_protocol::Protocol::Unspecified,
            pps: 0.0,
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_outcome_success_helpers() {
        let outcome = ProbeOutcome::Success { rtt_micros: 1_234 };
        assert!(outcome.is_success());
        assert_eq!(outcome.rtt_micros(), Some(1_234));
    }

    #[test]
    fn probe_outcome_failure_helpers() {
        for outcome in [
            ProbeOutcome::Timeout,
            ProbeOutcome::Refused,
            ProbeOutcome::Error("bind failed".to_string()),
        ] {
            assert!(!outcome.is_success());
            assert_eq!(outcome.rtt_micros(), None);
        }
    }

    #[test]
    fn probe_rate_zero_returns_none() {
        let mut rng = rand::rng();
        assert_eq!(ProbeRate(0.0).next_interval(&mut rng), None);
        assert_eq!(ProbeRate(-1.0).next_interval(&mut rng), None);
        assert_eq!(ProbeRate(f64::NAN).next_interval(&mut rng), None);
        assert_eq!(ProbeRate(f64::INFINITY).next_interval(&mut rng), None);
    }

    #[test]
    fn probe_rate_positive_stays_within_jitter_band() {
        let mut rng = rand::rng();
        // 10 pps → mean 100ms; ±20% jitter → [80ms, 120ms].
        let rate = ProbeRate(10.0);
        for _ in 0..256 {
            let interval = rate.next_interval(&mut rng).expect("positive rate");
            let micros = interval.as_micros();
            assert!(
                (80_000..=120_000).contains(&micros),
                "interval out of jitter band: {micros}us",
            );
        }
    }

    #[test]
    fn probe_rate_huge_rate_clamps_to_minimum() {
        let mut rng = rand::rng();
        // 1e9 pps would otherwise yield a nanosecond-scale interval; the
        // clamp floor is 1ms so the returned duration should be >= 1ms.
        let interval = ProbeRate(1e9).next_interval(&mut rng).expect("positive");
        assert!(interval >= std::time::Duration::from_millis(1));
    }

    #[test]
    fn trippy_rate_idle_is_zero_unspecified() {
        let idle = TrippyRate::idle();
        assert_eq!(idle.pps, 0.0);
        assert_eq!(idle.protocol, meshmon_protocol::Protocol::Unspecified);
    }
}
