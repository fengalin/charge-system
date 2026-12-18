use std::collections::{BTreeMap, VecDeque};

use chrono::{DateTime, Utc};

use charge_system_common_model::{
    AppliedChargingPlan, Bms, ChargeStatus, ChargingPlan, MetricSource, Metrics, Ts,
};

use charge_system_web_model::{EventLogEntry, MAX_EVENTS, MAX_METRICS, ServerState};

/// The webserver's world: everything the REST endpoints serve, recorded from
/// the notification stream by the recording task.
#[derive(Debug)]
pub struct World {
    pub bms: Bms,
    pub last_ts: DateTime<Utc>,
    /// The plan currently in effect on the EVSE, with its computed schedule
    /// (recorded from `Notification::ChargingPlan`; `None` when none).
    pub charging_plan: AppliedChargingPlan,
    /// Metric samples sorted by `(ts, source)`
    ///
    /// The source key allows both metric sources to share a timestamp.
    pub metrics: BTreeMap<(Ts, MetricSource), Metrics>,
    pub events: VecDeque<EventLogEntry>,
}

impl World {
    /// Fresh world; history is recorded as notifications arrive.
    pub fn new(now: DateTime<Utc>, bms: Bms) -> Self {
        Self {
            bms,
            last_ts: now,
            charging_plan: AppliedChargingPlan {
                plan: ChargingPlan::Unlimited,
                periods: vec![],
            },
            metrics: BTreeMap::new(),
            events: VecDeque::with_capacity(MAX_EVENTS),
        }
    }

    /// The current charge status: the newest event in the log (the log is
    /// append-only and every status change lands there, so its last entry is
    /// the live status). `Available` until the first notification arrives.
    pub fn status(&self) -> ChargeStatus {
        self.events
            .back()
            .map(|e| e.status)
            .unwrap_or(ChargeStatus::Available)
    }

    pub fn server_state(&self) -> ServerState {
        ServerState {
            bms: self.bms.clone(),
            ts: Ts::from_utc(self.last_ts),
            status: self.status(),
            charging_plan: self.charging_plan.clone(),
        }
    }

    /// Advances the world clock to the newest timestamp seen
    pub fn observe_ts(&mut self, ts: Ts) {
        let ts = ts.to_utc();
        if ts > self.last_ts {
            self.last_ts = ts;
        }
    }

    /// Returns the inclusive metric window, ordered by `(ts, source)`
    ///
    /// Reversed bounds return an empty vector rather than panicking.
    pub fn metrics_range(&self, from: Ts, to: Ts) -> Vec<Metrics> {
        if from > to {
            return Vec::new();
        }
        // `MetricSource` declares MeterValues < DpmData, so these bounds
        // include both sources at each end of the window.
        self.metrics
            .range((from, MetricSource::MeterValues)..=(to, MetricSource::DpmData))
            .map(|(_, m)| m.clone())
            .collect()
    }

    pub fn push_metrics(&mut self, m: Metrics) {
        let ts = m.ts();
        // A repeated `(ts, source)` key is a newer observation of the same sample.
        // The other source may independently share the timestamp.
        self.metrics.insert((ts, m.source()), m);
        while self.metrics.len() > MAX_METRICS {
            self.metrics.pop_first();
        }
        self.observe_ts(ts);
    }

    pub fn push_event(&mut self, e: EventLogEntry) {
        self.events.push_back(e);
        self.events.retain_back(MAX_EVENTS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use charge_system_common_model::bms;

    fn entry(ts: i64, status: ChargeStatus) -> EventLogEntry {
        EventLogEntry { ts: Ts(ts), status }
    }

    #[test]
    fn event_log_is_capped() {
        let mut w = World::new(Utc::now(), Bms::builder(bms::DEFAULT_CAPACITY).build());
        for i in 0..MAX_EVENTS + 10 {
            // Alternate statuses so nothing collapses.
            let status = if i % 2 == 0 {
                ChargeStatus::Available
            } else {
                ChargeStatus::Preparing
            };
            w.push_event(entry(i as i64, status));
        }
        assert_eq!(w.events.len(), MAX_EVENTS);
        assert_eq!(
            w.events.front().unwrap().ts.0,
            10 // the oldest entry survives
        );
    }

    #[test]
    fn metrics_are_sorted_capped_and_keep_both_sources() {
        use charge_system_common_model::{DpmSelection, MeterValueSelection};

        let mut w = World::new(Utc::now(), Bms::builder(bms::DEFAULT_CAPACITY).build());
        // Out-of-order arrival, both sources sharing timestamps.
        for i in (0..MAX_METRICS as i64 + 10).rev() {
            w.push_metrics(Metrics::MeterValues(MeterValueSelection {
                ts: Ts(i * 1_000),
                ..Default::default()
            }));
            w.push_metrics(Metrics::DpmData(DpmSelection {
                ts: Ts(i * 1_000),
                ..Default::default()
            }));
        }
        assert_eq!(w.metrics.len(), MAX_METRICS);
        // Sorted by (ts, source): strictly increasing keys.
        let keys: Vec<(Ts, MetricSource)> = w.metrics.keys().copied().collect();
        assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
        // Both sources survive at a shared timestamp (source in the key).
        let newest_ts = keys.last().unwrap().0;
        assert!(
            w.metrics
                .contains_key(&(newest_ts, MetricSource::MeterValues))
        );
        assert!(w.metrics.contains_key(&(newest_ts, MetricSource::DpmData)));
        // The oldest samples were evicted first.
        assert!(keys.first().unwrap().0 > Ts(0));

        // Both sources are included at an inclusive one-instant boundary.
        assert_eq!(w.metrics_range(newest_ts, newest_ts).len(), 2);
        // Reversed bounds are empty rather than a BTreeMap range panic.
        assert!(w.metrics_range(Ts(2), Ts(1)).is_empty());
    }

    #[test]
    fn observation_never_moves_the_world_clock_backwards() {
        let start = Utc::now();
        let mut w = World::new(start, Bms::builder(bms::DEFAULT_CAPACITY).build());
        let newer = start + chrono::Duration::hours(1);
        w.observe_ts(Ts::from_utc(newer));
        w.observe_ts(Ts::from_utc(start));
        assert_eq!(w.last_ts, Ts::from_utc(newer).to_utc());
    }
}
