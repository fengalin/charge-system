//! Data types for the scheduling / charging-plan model.
//!
//! Shared by the server, the WASM web front end and the web mock: the plan
//! itself (`Plan`, `ChargingPeriod`), its preview (`PlanPreview`) and the
//! live-progress view (`LivePlan`). The *computation* over these types lives
//! in [`crate::plan`].

use std::fmt::{self, Write};
use std::str::FromStr;

use chrono::{DateTime, Duration, Local, TimeDelta, Utc};
use tracing::error;

use crate::{
    bms::{self, Bms, BmsError},
    notification::Ts,
};

/// One consecutive block of a charging plan. Periods with `power_limit == 0`
/// (W) are intentional gaps (future TOU pause behaviour).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChargingPeriod {
    pub start: Ts,
    pub duration_s: u64,
    pub power_limit: u32,
}

impl fmt::Display for ChargingPeriod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.start.to_utc().naive_local().to_string())?;
        f.write_str(" -> ")?;
        f.write_str(
            &(self.start.to_utc() + TimeDelta::seconds(self.duration_s as _))
                .naive_local()
                .to_string(),
        )?;
        f.write_str(" (")?;
        f.write_fmt(format_args!("{:.3} kW", self.power_limit as f32 / 1_000.0))?;
        f.write_char(')')
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PlanKind {
    /// Must reach the target SoC by `deadline`.
    Deadline,
    /// Start as soon as possible, stop at the target SoC.
    Asap,
    /// Block charging (permanent 0 W plan).
    Blocking,
    /// No plan in effect (no restriction on charging power).
    Unlimited,
}

impl fmt::Display for PlanKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use PlanKind::*;
        f.write_str(match self {
            Deadline => "Deadline",
            Asap => "Asap",
            Blocking => "Blocking",
            Unlimited => "Unlimited",
        })
    }
}

impl FromStr for PlanKind {
    type Err = ChargingPlanError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "Deadline" => PlanKind::Deadline,
            "Asap" => PlanKind::Asap,
            "Blocking" => PlanKind::Blocking,
            "Unlimited" => PlanKind::Unlimited,
            _ => return Err(ChargingPlanError::UnknownPlanKind(s.to_string())),
        })
    }
}

/// The EVSE / CLI charging-plan model: what the server applies to the
/// charging point (OCPP `SetChargingProfile`) and what the web app requests /
/// is notified of (`notification::Notification::ChargingPlan`). Shared by the
/// server, the WASM web front end and the OLED status app.
///
/// The OCPP schedule computation for a plan lives in the server crate
/// (`schedule::ChargingSchedule::try_from_charging_plan`) — it builds the
/// server-local `ChargingSchedule` type.
#[derive(Debug, Default, Copy, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ChargingPlan {
    /// Permanent 0 W plan.
    #[default]
    Blocking,
    /// Reach `target_soc` (*fraction* 0–1) by the local time of day
    /// `deadline`.
    Deadline {
        deadline: Ts,
        target_soc: f32,
        power_limit: u32,
    },
    /// Start now, stop at `target_soc` (*fraction* 0–1).
    Asap { target_soc: f32, power_limit: u32 },
    /// No plan in effect (no restriction on charging power).
    // FIXME unlimited could come with a target SoC (needs a different name)
    Unlimited,
}

impl ChargingPlan {
    pub fn is_blocking(&self) -> bool {
        self.kind() == PlanKind::Blocking
    }

    pub fn is_unlimited(&self) -> bool {
        self.kind() == PlanKind::Unlimited
    }

    pub fn kind(&self) -> PlanKind {
        use ChargingPlan::*;
        match self {
            Blocking => PlanKind::Blocking,
            Deadline { .. } => PlanKind::Deadline,
            Asap { .. } => PlanKind::Asap,
            Unlimited => PlanKind::Unlimited,
        }
    }

    pub fn deadline(&self) -> Option<Ts> {
        match self {
            ChargingPlan::Deadline { deadline, .. } => Some(*deadline),
            _ => None,
        }
    }

    pub fn power_limit(&self) -> Option<u32> {
        match self {
            ChargingPlan::Deadline { power_limit, .. } | ChargingPlan::Asap { power_limit, .. } => {
                Some(*power_limit)
            }
            _ => None,
        }
    }

    /// The target SoC (*fraction* 0–1) this plan charges up to, if it has one.
    pub fn target_soc(&self) -> Option<f32> {
        match self {
            Self::Deadline { target_soc, .. } | Self::Asap { target_soc, .. } => Some(*target_soc),
            _ => None,
        }
    }

    // FIXME energy that will be added also depends DPM profile: during winter, we might get lower avg_power
    fn duration_s(energy_needed: u32, avg_power: u32, soc: f32, target_soc: f32) -> u64 {
        // charging gets slower as battery fills up
        // let's consider one more hour to go from 95 to 100%,
        // with avg power quadractic decrease as we progress toward 100%
        // TODO adjust depending on empirical results
        const EXTRA_SOC_THRESHOLD: f32 = 0.95;
        const EXTRA_SOC_FULL_DELTA: f32 = 1.0 - EXTRA_SOC_THRESHOLD;
        const EXTRA_TIME_FULL_DELTA: f32 = 60.0 * 60.0;

        // baseline
        let mut duration = energy_needed as u64 * 60 * 60 / avg_power as u64;

        if target_soc > EXTRA_SOC_THRESHOLD {
            let extra_time_norm =
                f32::powi((target_soc - EXTRA_SOC_THRESHOLD) / EXTRA_SOC_FULL_DELTA, 2);

            let extra_dur_s = EXTRA_TIME_FULL_DELTA
                * if soc <= EXTRA_SOC_THRESHOLD {
                    extra_time_norm
                } else {
                    // SoC is already further from EXTRA_TIME_THRESHOLD => remove that duration
                    extra_time_norm
                        - f32::powi((soc - EXTRA_SOC_THRESHOLD) / EXTRA_SOC_FULL_DELTA, 2)
                };

            duration += extra_dur_s as u64;
        }

        duration
    }

    pub fn remaining(
        &self,
        // FIXME need to provide a way to indicate the ts of the last known BMS update
        // and current instant since they are used for different computations
        from_instant: DateTime<Utc>,
        periods: &[ChargingPeriod],
        bms: &Bms,
    ) -> Option<RemainingDurationEnergy> {
        let mut rem = RemainingDurationEnergy::default();

        if *self == ChargingPlan::Blocking {
            return Some(rem);
        }

        if *self == ChargingPlan::Unlimited {
            let Ok(energy) = bms
                .remaining_energy_to_add()
                .inspect_err(|err| error!(%err))
            else {
                return None;
            };

            // unlimited but we could compute the energy to add from the configured BMS
            let raw_soc = bms
                .current_soc()
                .absolute()
                .expect("checked by remaining_energy_to_add");
            let target_soc = bms
                .target_soc()
                .expect("checked by remaining_energy_to_add");

            let duration = Duration::seconds(Self::duration_s(
                energy,
                bms::MAX_AVAILABLE_POWER,
                raw_soc,
                target_soc,
            ) as _);

            return Some(RemainingDurationEnergy { duration, energy });
        }

        for period in periods.iter() {
            let period_end = period.start.to_utc() + Duration::seconds(period.duration_s as _);

            if from_instant >= period_end {
                continue;
            }
            if from_instant > period.start.to_utc() && from_instant < period_end {
                rem.add_duration(
                    period_end - from_instant,
                    period.power_limit - bms::STATIC_LOSS,
                );
                continue;
            }
            rem.add_duration(
                Duration::seconds(period.duration_s as _),
                period.power_limit - bms::STATIC_LOSS,
            );
        }

        Some(rem)
    }
}

impl fmt::Display for ChargingPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use ChargingPlan::*;
        match self {
            Blocking => f.write_str("Blocking")?,
            Unlimited => f.write_str("Unlimited")?,
            Deadline {
                deadline,
                target_soc,
                power_limit,
            } => {
                f.write_str("Deadline ")?;
                deadline.to_utc().with_timezone(&Local).fmt(f)?;
                f.write_str(", target SoC ")?;
                f.write_fmt(format_args!("{:.0}", target_soc * 100.0))?;
                f.write_str("%, power limit ")?;
                f.write_fmt(format_args!("{:.3}", *power_limit as f32 / 1_000.0))?;
                f.write_str("kWh")?;
            }
            Asap {
                target_soc,
                power_limit,
            } => {
                f.write_str("ASAP target SoC ")?;
                f.write_fmt(format_args!("{:.0}", target_soc * 100.0))?;
                f.write_str("%, power limit ")?;
                f.write_fmt(format_args!("{:.3}", *power_limit as f32 / 1_000.0))?;
                f.write_str("kWh")?;
            }
        }

        Ok(())
    }
}

#[derive(Debug, Default, Copy, Clone, PartialEq)]
pub struct RemainingDurationEnergy {
    pub duration: Duration,
    pub energy: u32,
}
impl RemainingDurationEnergy {
    fn zero() -> Self {
        Default::default()
    }

    pub fn is_zero(&self) -> bool {
        *self == RemainingDurationEnergy::zero()
    }

    fn add_duration(&mut self, duration: Duration, active_power: u32) {
        if duration.num_seconds() < 1 {
            return;
        }
        self.duration += duration;
        self.energy += active_power * duration.num_seconds() as u32 / 60 / 60;
    }
}

impl fmt::Display for RemainingDurationEnergy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_zero() {
            return f.write_char('—');
        }

        let total_secs = self.duration.num_seconds();
        let total_mins = total_secs / 60;
        let hours = total_mins / 60;
        let mins = total_mins % 60;
        let secs = total_secs % 60;
        if hours > 0 {
            f.write_fmt(format_args!("+{hours}:{mins:02}:{secs:02}",))?;
        } else {
            f.write_fmt(format_args!("+{mins:02}:{secs:02}"))?;
        }

        f.write_fmt(format_args!(", {:.3} kWh", self.energy as f32 / 1_000.0))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ChargingPlanError {
    #[error("Unknonw plan kind {0}")]
    UnknownPlanKind(String),
    #[error("Missing power limit for plan {kind}")]
    MissingPowerLimit { kind: PlanKind },
    #[error("Power limit {power_limit} out of range for plan {kind}")]
    PowerLimitOutOfRange { power_limit: i64, kind: PlanKind },
    #[error("Missing target SoC for plan {kind}")]
    MissingTargetSoC { kind: PlanKind },
    #[error("Target SoC {target_soc} out of range for plan {kind}")]
    TargetSoCOutOfRange { target_soc: f32, kind: PlanKind },
    #[error("Missing deadline for plan {kind}")]
    MissingDeadline { kind: PlanKind },
}

/// A charging plan as applied on the EVSE: the requested [`ChargingPlan`]
/// plus the schedule it computed — the periods the charging point will
/// actually follow (empty for `Unlimited` and for `Blocking` — a permanent 0 W
/// plan, which is also what gets applied when a plan's schedule could not be
/// computed). The payload of
/// [`crate::Notification::ChargingPlan`] and what the server reports as the
/// plan in effect (`ServerState`); shared by the server, the WASM web front
/// end and the OLED status app.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct AppliedChargingPlan {
    pub plan: ChargingPlan,
    /// The computed schedule (empty when the plan has no schedule).
    pub periods: Vec<ChargingPeriod>,
}

impl AppliedChargingPlan {
    /// End of the last period, if any.
    pub fn end_ts(&self) -> Option<Ts> {
        self.periods
            .last()
            .map(|p| Ts(p.start.0 + (p.duration_s as i64) * 1_000))
    }

    pub fn remaining(
        &self,
        from_instant: DateTime<Utc>,
        bms: &Bms,
    ) -> Option<RemainingDurationEnergy> {
        self.plan.remaining(from_instant, &self.periods, bms)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PlanState {
    Active,
    Completed,
    Cancelled,
}

/// The computed preview of a plan; applying the plan stores these periods
/// verbatim.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlanPreview {
    pub energy_needed: u32,
    pub soc_delta: f32,
    pub target_soc: f32,
    pub duration: u64,
    pub completes_at: Ts,
    /// Average power received by the battery, in W.
    pub avg_power: u32,
    pub periods: Vec<ChargingPeriod>,
    pub warning: Option<String>,
}

impl PlanPreview {
    pub fn try_from(
        plan: &ChargingPlan,
        now: DateTime<Utc>,
        bms: &Bms,
    ) -> Result<Option<PlanPreview>, ChargingPreviewError> {
        use ChargingPlan::*;
        let preview = match plan {
            Blocking | Unlimited => return Ok(None),
            Asap {
                target_soc,
                power_limit,
            }
            | Deadline {
                target_soc,
                power_limit,
                ..
            } => {
                let energy_needed = bms.target_soc_to_energy(*target_soc)?;
                if energy_needed == 0 {
                    return Ok(None);
                }

                let power_limit = (*power_limit).min(bms::MAX_POWER);
                if power_limit <= bms::STATIC_LOSS {
                    // The grid limit wouldn't even cover the static loss: no power would
                    // reach the battery (and the duration math below divides by zero).
                    return Err(ChargingPreviewError::InsufficientPowerLimit {
                        limit: power_limit,
                        loss: bms::STATIC_LOSS,
                    });
                }

                let avg_power = power_limit - bms::STATIC_LOSS;
                let raw_abs_cur_soc = bms
                    .current_soc()
                    .absolute()
                    .expect("energy needed could be computed");

                let duration_s = ChargingPlan::duration_s(
                    energy_needed,
                    avg_power,
                    raw_abs_cur_soc,
                    *target_soc,
                );

                match plan {
                    Asap { .. } => PlanPreview {
                        energy_needed,
                        soc_delta: target_soc - raw_abs_cur_soc,
                        target_soc: *target_soc,
                        duration: duration_s,
                        completes_at: Ts::from_utc(now + Duration::seconds(duration_s as i64)),
                        avg_power,
                        periods: vec![ChargingPeriod {
                            start: now.into(),
                            duration_s,
                            power_limit,
                        }],
                        warning: None,
                    },
                    Deadline { deadline, .. } => {
                        let mut start = deadline.to_utc() - Duration::seconds(duration_s as i64);
                        let desired_start = start;

                        loop {
                            if start + TimeDelta::minutes(2) > now {
                                // FIXME added a safety margin, needs more thinking + const / conf
                                break;
                            }
                            // charging would have needed to start earlier => select next day
                            start += TimeDelta::days(1);
                        }

                        PlanPreview {
                            energy_needed,
                            soc_delta: target_soc - raw_abs_cur_soc,
                            target_soc: *target_soc,
                            duration: duration_s,
                            completes_at: Ts::from_utc(
                                start + Duration::seconds(duration_s as i64),
                            ),
                            avg_power,
                            periods: vec![ChargingPeriod {
                                start: start.into(),
                                duration_s,
                                power_limit,
                            }],
                            warning: if start.date_naive() == desired_start.date_naive() {
                                None
                            } else {
                                Some("target not reachable by the deadline".to_string())
                            },
                        }
                    }
                    Blocking | Unlimited => unreachable!(),
                }
            }
        };

        Ok(Some(preview))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ChargingPreviewError {
    #[error("end {end} is earlier than start {start}")]
    EndEarlierThanStart { start: String, end: String },
    #[error("{0}")]
    TargetSoCToEnergy(#[from] BmsError),
    #[error("Power limit {limit}W must exceed static loss {loss}W")]
    InsufficientPowerLimit { limit: u32, loss: u32 },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn bms(init_soc: f32) -> Bms {
        Bms::builder(bms::DEFAULT_CAPACITY)
            .initial_energy(1_000)
            .current_energy(1_000)
            .initial_soc(init_soc)
            .build()
    }

    #[test]
    fn asap_math() {
        let now = Utc::now();
        let p = PlanPreview::try_from(
            &ChargingPlan::Asap {
                target_soc: 0.80,
                power_limit: bms::MAX_POWER,
            },
            now,
            &bms(0.30),
        )
        .unwrap()
        .unwrap();
        let energy = 48_100 / 2; // Wh
        assert_eq!(p.energy_needed, energy);
        let expected_duration = energy as u64 * 60 * 60 / bms::MAX_AVAILABLE_POWER as u64;
        assert_eq!(p.duration, expected_duration);
        assert_eq!(p.periods.len(), 1);
        assert_eq!(p.periods[0].power_limit, 7400);
        assert!(p.warning.is_none());
        assert_eq!(p.avg_power, 7000);
        assert_eq!(
            p.completes_at,
            Ts::from_utc(now + Duration::seconds(expected_duration as i64))
        );
        assert!((p.soc_delta - 0.5).abs() < f32::EPSILON);
        assert!((p.target_soc - 0.80).abs() < f32::EPSILON);
    }

    #[test]
    fn deadline_charges_at_limit_before_deadline() {
        let now = Utc::now();
        let deadline = now + Duration::hours(5);
        let p = PlanPreview::try_from(
            &ChargingPlan::Deadline {
                target_soc: 0.80,
                power_limit: bms::MAX_POWER,
                deadline: Ts::from_utc(deadline),
            },
            now,
            &bms(0.30),
        )
        .unwrap()
        .unwrap();
        let energy: f64 = 0.5 * 48_100.0; // Wh
        // The duration comes from the energy and the battery power (7000 W),
        // not from the now->deadline window; the period ends exactly at the
        // deadline and charges at the limit.
        let expected_duration = (energy / 7000.0 * 3600.0) as u64;
        assert!(p.warning.is_none());
        assert_eq!(p.duration, expected_duration);
        assert!(p.duration < 5 * 3600);
        assert_eq!(p.avg_power, 7000);
        assert_eq!(p.periods[0].power_limit, 7400);
        assert_eq!(p.completes_at, deadline.into());
        assert_eq!(
            p.periods[0].start,
            Ts::from_utc(deadline - Duration::seconds(expected_duration as i64))
        );
    }

    #[test]
    fn deadline_infeasible_shifts_to_next_day() {
        let now = Utc::now();
        let deadline = now + Duration::hours(1);
        let p = PlanPreview::try_from(
            &ChargingPlan::Deadline {
                target_soc: 0.80,
                power_limit: bms::MAX_POWER,
                deadline: Ts::from_utc(deadline),
            },
            now,
            &bms(0.30),
        )
        .unwrap()
        .unwrap();
        // 24 050 Wh at 7000 W takes ~206 min: it can't start early enough to
        // finish 1 h from now, so the whole window shifts one day later.
        assert!(p.warning.is_some());
        let expected_duration = (24_050.0 / 7000.0_f64 * 3600.0) as u64;
        assert_eq!(p.duration, expected_duration);
        assert!(p.duration > 3600);
        // The window is [d + 1 day - duration, d + 1 day].
        assert_eq!(p.completes_at, (deadline + Duration::days(1)).into());
        assert_eq!(
            p.periods[0].start,
            Ts::from_utc(
                deadline + Duration::days(1) - Duration::seconds(expected_duration as i64)
            )
        );
    }

    #[test]
    fn deadline_with_low_limit_shifts_to_next_day() {
        // A low user limit stretches the duration past the now->deadline
        // window, so the plan must start the next day.
        let now = Utc::now();
        let deadline = now + Duration::hours(4);
        let p = PlanPreview::try_from(
            &ChargingPlan::Deadline {
                target_soc: 0.80,
                power_limit: 2_000,
                deadline: Ts::from_utc(deadline),
            },
            now,
            &bms(0.30),
        )
        .unwrap()
        .unwrap();
        // 24 050 Wh at 1600 W takes ~901 min > the 4 h window.
        assert!(p.warning.is_some());
        let expected_duration = (24_050.0 / 1_600.0_f64 * 3600.0) as u64;
        assert_eq!(p.duration, expected_duration);
        assert!(p.duration > 4 * 3600);
        assert_eq!(p.periods[0].power_limit, 2_000);
        assert_eq!(p.avg_power, 1_600);
        assert_eq!(p.completes_at, Ts::from_utc(deadline + Duration::days(1)));
    }

    #[test]
    fn limit_is_clamped_to_cp_max() {
        let now = Utc::now();
        let p = PlanPreview::try_from(
            &ChargingPlan::Asap {
                target_soc: 0.80,
                power_limit: 99_000,
            },
            now,
            &bms(0.30),
        )
        .unwrap()
        .unwrap();
        assert_eq!(p.periods[0].power_limit, 7400);
        assert_eq!(p.avg_power, 7000);
    }

    #[test]
    fn already_at_target() {
        let now = Utc::now();
        let p = PlanPreview::try_from(
            &ChargingPlan::Asap {
                target_soc: 0.80,
                power_limit: bms::MAX_POWER,
            },
            now,
            &bms(0.90),
        )
        .unwrap();
        assert!(p.is_none());
    }

    #[test]
    fn high_soc_extra_duration() {
        let duration_90_95 = ChargingPlan::duration_s(
            (bms::DEFAULT_CAPACITY as f64 * 0.05) as _,
            bms::MAX_AVAILABLE_POWER,
            0.90,
            0.95,
        );

        let duration_95_100 = ChargingPlan::duration_s(
            (bms::DEFAULT_CAPACITY as f64 * 0.05) as _,
            bms::MAX_AVAILABLE_POWER,
            0.95,
            1.0,
        );

        // 95 to 100% takes 1 hour more than 90 to 95%
        assert_eq!(duration_90_95, duration_95_100 - 60 * 60);

        let duration_98_100 = ChargingPlan::duration_s(
            (bms::DEFAULT_CAPACITY as f64 * 0.02) as _,
            bms::MAX_AVAILABLE_POWER,
            0.98,
            1.0,
        );

        // 98 to 100% takes less than 95 to 100% but more than half an hour
        assert!(duration_98_100 < duration_95_100);
        assert!(duration_98_100 > 30 * 60);
    }
}
