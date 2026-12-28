//! Pure gateway watchdog decision shared by the runtime's full cutover path.
//!
//! Shadow mode deliberately does not run the timer because it must never restart or interfere
//! with the still-authoritative Node process. Full mode uses the same conservative contract as
//! Node: log sustained non-Ready state and ask the supervisor for a fresh process after 120s.
//! A long scheduler pause invalidates cached readiness and requires a fresh connection.
//! So does a shard that stops reporting: its last stage stays cached as Connected.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use serenity::gateway::ConnectionStage;

/// Default watchdog cadence.
pub const CHECK_INTERVAL_MS: i64 = 15_000;
/// A healthy gateway is logged once in this many checks, which is every five minutes.
pub const HEALTHY_LOG_CHECKS: u32 = 20;
/// Maximum sustained non-Ready period before the process should be restarted.
pub const MAX_DOWN_MS: i64 = 120_000;
/// A delayed supervisor tick can outlive the Discord session while shard stages stay cached.
pub const MAX_TICK_LAG_MS: i64 = 45_000;
/// Discord confirms a heartbeat of every shard about every 41 seconds. After two missing ones
/// Serenity connects again, which changes the stage. A shard without either is stuck.
pub const MAX_SILENCE: Duration = Duration::from_secs(120);

/// What a shard reports: its stage and the latency of its last confirmed heartbeat. The latency
/// has nanoseconds, so every confirmed heartbeat changes it.
pub type ShardReport = (ConnectionStage, Option<Duration>);

/// The last report of each shard and when it last changed.
pub struct ShardPulses {
    seen: BTreeMap<u64, (ShardReport, Instant)>,
    looked: Instant,
}

impl ShardPulses {
    pub fn new(now: Instant) -> Self {
        Self {
            seen: BTreeMap::new(),
            looked: now,
        }
    }

    /// Records one look at the live shards. A missing shard is left to the readiness check.
    pub fn observe(&mut self, live: &BTreeMap<u64, ShardReport>, now: Instant) {
        self.looked = now;
        self.seen = live
            .iter()
            .map(|(id, report)| {
                let since = match self.seen.get(id) {
                    Some((previous, since)) if previous == report => *since,
                    _ => now,
                };
                (*id, (*report, since))
            })
            .collect();
    }

    /// How long the quietest shard has not changed. Time without any look counts too.
    pub fn silence(&self, now: Instant) -> Duration {
        let oldest = self
            .seen
            .values()
            .map(|(_, since)| *since)
            .chain([self.looked])
            .min()
            .unwrap_or(now);
        now.saturating_duration_since(oldest)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatewayDecision {
    pub healthy: bool,
    pub unhealthy_since_ms: Option<i64>,
    pub down_ms: i64,
    pub should_restart: bool,
}

/// Pure watchdog state transition. `status_ready` is the aggregate gateway state, while
/// `unhealthy_since_ms` is fed back from the previous tick. A clock moving backwards cannot
/// produce a negative outage duration or trigger an early restart. Scheduler lag is measured
/// separately with a monotonic clock because cached Ready can survive an expired session.
pub fn evaluate_gateway(
    status_ready: bool,
    unhealthy_since_ms: Option<i64>,
    now_ms: i64,
    max_down_ms: i64,
    tick_lag_ms: i64,
) -> GatewayDecision {
    let scheduler_stalled = tick_lag_ms > MAX_TICK_LAG_MS;
    if status_ready && !scheduler_stalled {
        return GatewayDecision {
            healthy: true,
            unhealthy_since_ms: None,
            down_ms: 0,
            should_restart: false,
        };
    }
    let since = unhealthy_since_ms.unwrap_or(now_ms);
    let down_ms = now_ms.saturating_sub(since).max(0);
    GatewayDecision {
        healthy: false,
        unhealthy_since_ms: Some(since),
        down_ms,
        should_restart: scheduler_stalled || down_ms > max_down_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn healthy_tick_resets_an_existing_outage() {
        assert_eq!(
            evaluate_gateway(true, Some(10), 100, MAX_DOWN_MS, 0),
            GatewayDecision {
                healthy: true,
                unhealthy_since_ms: None,
                down_ms: 0,
                should_restart: false,
            }
        );
    }

    #[test]
    fn outage_starts_now_and_restarts_only_after_the_strict_limit() {
        let first = evaluate_gateway(false, None, 1_000, MAX_DOWN_MS, 0);
        assert_eq!(first.unhealthy_since_ms, Some(1_000));
        assert_eq!(first.down_ms, 0);
        assert!(!first.should_restart);

        let at_limit = evaluate_gateway(false, first.unhealthy_since_ms, 121_000, MAX_DOWN_MS, 0);
        assert_eq!(at_limit.down_ms, MAX_DOWN_MS);
        assert!(!at_limit.should_restart);

        let after_limit =
            evaluate_gateway(false, at_limit.unhealthy_since_ms, 121_001, MAX_DOWN_MS, 0);
        assert!(after_limit.should_restart);
    }

    #[test]
    fn clock_rollback_cannot_create_negative_down_time() {
        let decision = evaluate_gateway(false, Some(10_000), 9_000, MAX_DOWN_MS, 0);
        assert_eq!(decision.down_ms, 0);
        assert!(!decision.should_restart);
    }

    #[test]
    fn scheduler_stall_restarts_even_when_the_shard_still_reports_ready() {
        // The observed 99s pause delays a 15s supervisor tick by at least 84s.
        for lag_ms in [84_283, 99_283] {
            let decision = evaluate_gateway(true, None, 200_000, MAX_DOWN_MS, lag_ms);
            assert!(!decision.healthy);
            assert!(decision.should_restart);
        }
    }

    fn heartbeat(latency_ns: u64) -> ShardReport {
        (
            ConnectionStage::Connected,
            Some(Duration::from_nanos(latency_ns)),
        )
    }

    #[test]
    fn a_connected_shard_without_heartbeats_is_noticed_two_minutes_later() {
        let start = Instant::now();
        let mut pulses = ShardPulses::new(start);
        let mut noticed = None;
        for second in (0..=600).step_by(15) {
            // The last confirmed heartbeat was the one of 82 seconds.
            let latency = 95_000_000 + second.min(82) / 41;
            let now = start + Duration::from_secs(second);
            pulses.observe(&BTreeMap::from([(0, heartbeat(latency))]), now);
            if pulses.silence(now) >= MAX_SILENCE && noticed.is_none() {
                noticed = Some(second);
            }
        }
        assert_eq!(noticed, Some(210));
    }

    #[test]
    fn heartbeats_and_reconnections_both_count_as_life() {
        let start = Instant::now();
        let mut pulses = ShardPulses::new(start);
        for second in (0..=3_600).step_by(15) {
            let now = start + Duration::from_secs(second);
            let live = BTreeMap::from([(0, heartbeat(95_000_000 + second / 41))]);
            pulses.observe(&live, now);
            let silence = pulses.silence(now);
            assert!(silence < Duration::from_secs(60), "{second}: {silence:?}");
        }
        let later = start + Duration::from_secs(3_700);
        let resuming = BTreeMap::from([(0, (ConnectionStage::Resuming, None))]);
        pulses.observe(&resuming, later);
        assert_eq!(pulses.silence(later), Duration::ZERO);
    }

    #[test]
    fn one_quiet_shard_is_not_hidden_by_the_others() {
        let start = Instant::now();
        let mut pulses = ShardPulses::new(start);
        pulses.observe(
            &BTreeMap::from([(0, heartbeat(1)), (1, heartbeat(1))]),
            start,
        );
        let later = start + MAX_SILENCE;
        pulses.observe(
            &BTreeMap::from([(0, heartbeat(2)), (1, heartbeat(1))]),
            later,
        );
        assert_eq!(pulses.silence(later), MAX_SILENCE);
        // A replaced shard starts over, and no shard at all is not silence.
        pulses.observe(&BTreeMap::from([(2, heartbeat(1))]), later);
        assert_eq!(pulses.silence(later), Duration::ZERO);
        let empty = later + MAX_SILENCE;
        pulses.observe(&BTreeMap::new(), empty);
        assert_eq!(pulses.silence(empty), Duration::ZERO);
    }

    #[test]
    fn one_missed_look_is_not_silence_but_two_minutes_of_them_are() {
        let start = Instant::now();
        let mut pulses = ShardPulses::new(start);
        pulses.observe(&BTreeMap::from([(0, heartbeat(1))]), start);
        assert!(pulses.silence(start + Duration::from_secs(25)) < MAX_SILENCE);
        assert_eq!(pulses.silence(start + MAX_SILENCE), MAX_SILENCE);
        // Also when no look ever succeeded.
        assert_eq!(
            ShardPulses::new(start).silence(start + MAX_SILENCE),
            MAX_SILENCE
        );
    }

    #[test]
    fn brief_scheduler_delays_keep_a_healthy_connection() {
        for lag_ms in [0, 400, 1_827, MAX_TICK_LAG_MS] {
            let decision = evaluate_gateway(true, None, 200_000, MAX_DOWN_MS, lag_ms);
            assert!(decision.healthy);
            assert!(!decision.should_restart);
        }
        assert!(
            evaluate_gateway(true, None, 200_000, MAX_DOWN_MS, MAX_TICK_LAG_MS + 1).should_restart
        );
    }
}
