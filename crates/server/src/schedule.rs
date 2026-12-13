use std::{fmt, time::Duration};

use charge_system_common_model::{
    AppliedChargingPlan, Bms, ChargingPlan, PlanKind, PlanPreview,
    plan::{ChargingPeriod, ChargingPlanError, ChargingPreviewError, RemainingDurationEnergy},
};
use chrono::{DateTime, Local, NaiveDate, TimeDelta, Utc};
use ocpp_rs::v16::{call, data_types as ocpp_v16, enums::*};
use tracing::{debug, info};

const DEFAULT_NB_OF_PHASES: i32 = 1;

#[derive(Debug, Clone, PartialEq)]
pub struct ChargingSchedule {
    pub id: i32,
    pub tid: Option<i32>,
    pub set_time: DateTime<Utc>,
    pub plan: ChargingPlan,
    pub state: ChargingScheduleState,
    pub periods: Vec<ChargingPeriod>,
}

impl ChargingSchedule {
    pub fn new_blocking_active() -> Self {
        Self::default()
    }

    pub fn new_unlimited_active() -> Self {
        ChargingSchedule {
            plan: ChargingPlan::Unlimited,
            state: ChargingScheduleState::Active,
            ..Default::default()
        }
    }

    pub fn set_tid(&mut self, tid: i32) {
        self.tid = Some(tid);
    }

    /// Compute the OCPP charging schedule for `plan` from the BMS (the energy to
    /// add, the duration at the net power limit, and which day to start on).
    pub fn try_from_charging_plan(
        plan: ChargingPlan,
        bms: &Bms,
    ) -> Result<ChargingSchedule, ChargingPreviewError> {
        use ChargingPlan::*;
        match &plan {
            Blocking => Ok(ChargingSchedule::new_blocking_active()),
            Deadline {
                target_soc,
                power_limit,
                ..
            }
            | Asap {
                target_soc,
                power_limit,
            } => {
                info!(%plan, %bms, "preparing plan");

                let preview =
                    PlanPreview::try_from(&plan, Utc::now(), bms)?.expect("defined for Deadline");

                let first = preview.periods.first().expect("at least one");

                let start_local = first.start.to_utc().with_timezone(&Local);
                info!(
                    start_local = %start_local,
                    end_local = %(start_local + Duration::from_secs(preview.duration)),
                    target_soc = %(*target_soc * 100.0),
                    power_limit = %(*power_limit as f32 / 1_000.0),
                    energy_needed = %(preview.energy_needed as f32 / 1_000.0),
                    "prepared charging schedule",
                );

                Ok(ChargingSchedule {
                    periods: preview.periods,
                    plan,
                    ..Default::default()
                })
            }
            Unlimited => Ok(ChargingSchedule {
                plan: ChargingPlan::Unlimited,
                ..Default::default()
            }),
        }
    }

    pub fn refresh(&mut self, bms: &Bms) -> Result<(), ChargingPreviewError> {
        use ChargingPlan::*;
        match self.plan {
            Blocking | Unlimited => self.reset_set_time(),
            Deadline { .. } | Asap { .. } => {
                *self = if self
                    .remaining(Utc::now(), bms)
                    .is_none_or(|rem| rem.is_zero())
                {
                    info!(plan = %self.plan.kind(), "plan expired => replacing with a blocking plan");
                    ChargingSchedule::new_blocking_active()
                } else {
                    ChargingSchedule::try_from_charging_plan(self.plan, bms)?
                };
            }
        }

        Ok(())
    }

    pub fn get_applied_plan(&self) -> AppliedChargingPlan {
        AppliedChargingPlan {
            plan: self.plan,
            periods: self.periods().cloned().collect(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.state.is_active()
    }

    pub fn add_period(mut self, period: ChargingPeriod) -> Self {
        self.periods.push(period);
        self
    }

    pub fn periods(&self) -> impl Iterator<Item = &ChargingPeriod> {
        self.periods.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.periods.is_empty()
    }

    pub fn reset_set_time(&mut self) {
        self.set_time = Utc::now();
        self.state = ChargingScheduleState::Active;
    }

    pub fn remaining(
        &self,
        from_instant: DateTime<Utc>,
        bms: &Bms,
    ) -> Option<RemainingDurationEnergy> {
        if !self.is_active() {
            return Some(RemainingDurationEnergy::default());
        }

        self.plan.remaining(from_instant, &self.periods, bms)
    }
}

impl Default for ChargingSchedule {
    fn default() -> Self {
        ChargingSchedule {
            id: 0,
            tid: None,
            set_time: Utc::now(),
            plan: Default::default(),
            state: ChargingScheduleState::Active,
            periods: Default::default(),
        }
    }
}

impl fmt::Display for ChargingSchedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("id ")?;
        self.id.fmt(f)?;
        f.write_str(", state ")?;
        self.state.fmt(f)?;
        f.write_str(", plan: ")?;
        self.plan.fmt(f)?;
        f.write_str(", set time ")?;
        self.set_time.with_timezone(&Local).fmt(f)?;

        if self.periods.is_empty() {
            f.write_str("\npermanent 0 W (blocking)")?;
            return Ok(());
        }
        for period in self.periods.iter() {
            f.write_fmt(format_args!("\n* {period}"))?
        }
        Ok(())
    }
}

#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
pub enum ChargingScheduleState {
    #[default]
    Active,
    Inactive,
}
impl ChargingScheduleState {
    pub fn is_active(self) -> bool {
        matches!(self, ChargingScheduleState::Active)
    }
    pub fn as_i32(self) -> i32 {
        if !self.is_active() {
            return 0;
        }
        1
    }
}

impl From<i32> for ChargingScheduleState {
    fn from(value: i32) -> Self {
        if value == 0 {
            return ChargingScheduleState::Inactive;
        }

        ChargingScheduleState::Active
    }
}

impl fmt::Display for ChargingScheduleState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use ChargingScheduleState::*;
        f.write_str(match self {
            Active => "Active",
            Inactive => "Inactive",
        })
    }
}

#[derive(Debug)]
pub struct SetChargingProfile;
impl SetChargingProfile {
    pub fn builder(schedule: ChargingSchedule) -> SetChargingProfileBuilder {
        debug!(
            "SetCharingProfile start {}",
            schedule.set_time.with_timezone(&Local)
        );
        SetChargingProfileBuilder {
            start_schedule: schedule.set_time,
            tid: schedule.tid,
            periods: schedule.periods,
        }
    }
}

#[derive(Debug)]
pub struct SetChargingProfileBuilder {
    start_schedule: DateTime<Utc>,
    tid: Option<i32>,
    periods: Vec<ChargingPeriod>,
}

impl SetChargingProfileBuilder {
    // only intended at making tests predictable
    #[cfg(test)]
    fn set_schedule_instant(mut self, schedule_start: DateTime<Utc>) -> Self {
        debug!(local_time = %schedule_start.naive_local(), "Schedule start");
        self.start_schedule = schedule_start;
        self
    }

    pub fn build_charging_schedule(self) -> Vec<ocpp_v16::ChargingSchedulePeriod> {
        let start_schedule = self.start_schedule.into();
        let mut charging_schedule = vec![];
        let mut last_end = None;
        for period in self.periods.iter() {
            let start = period.start;
            let end = period.start + TimeDelta::seconds(period.duration_s as _);

            if last_end.is_none() {
                // first period
                if start >= start_schedule {
                    // first period starts in the future
                    last_end = Some(start_schedule);
                    // proceed as a regular period
                } else {
                    // first period starts in the past
                    if end > start_schedule {
                        // first period ends in the future
                        debug!(
                            ?period,
                            start_local = %self.start_schedule.naive_local(),
                            "Adding truncated first schedule period",
                        );
                        charging_schedule.push(ocpp_v16::ChargingSchedulePeriod {
                            start_period: 0,
                            limit: period.power_limit as _,
                            number_phases: Some(DEFAULT_NB_OF_PHASES),
                        });
                        last_end = Some(end);
                    } else {
                        debug!(
                            ?period,
                            "Skipping first schedule period entirely in the past"
                        );
                    }

                    continue;
                }
            }
            // else not first period

            let Some(ref mut last_end) = last_end else {
                unreachable!("checked / assigned above");
            };
            if start >= *last_end {
                if start > *last_end {
                    // add a gap
                    let gap = *last_end - start_schedule;
                    debug!(
                        seconds = (start - *last_end).num_seconds(),
                        "Adding schedule gap"
                    );
                    charging_schedule.push(ocpp_v16::ChargingSchedulePeriod {
                        start_period: gap.num_seconds() as i32,
                        limit: 0.0,
                        number_phases: Some(DEFAULT_NB_OF_PHASES),
                    })
                }

                let start_period = start - start_schedule;
                debug!(?period, "Adding schedule period");
                charging_schedule.push(ocpp_v16::ChargingSchedulePeriod {
                    start_period: start_period.num_seconds() as i32,
                    limit: period.power_limit as _,
                    number_phases: Some(DEFAULT_NB_OF_PHASES),
                });
            } else if end > *last_end {
                // this period is set to start before last period ends
                // and it ends after last period's end
                debug!(
                    ?period,
                    start_local = %last_end.to_utc().naive_local(),
                    "Adding truncated schedule period",
                );
                let last_end_period = *last_end - start_schedule;
                charging_schedule.push(ocpp_v16::ChargingSchedulePeriod {
                    start_period: last_end_period.num_seconds() as i32,
                    limit: period.power_limit as _,
                    number_phases: Some(DEFAULT_NB_OF_PHASES),
                });
            } else {
                debug!(
                    ?period,
                    "Skipping schedule period, overlapping previous period"
                );
            }

            if end > *last_end {
                *last_end = end;
            }
        }

        let last_end = last_end.unwrap_or(start_schedule);

        let last_end_start = last_end - start_schedule;
        if last_end_start.num_seconds() > 0 || charging_schedule.is_empty() {
            // add a zero limit to terminate the schedule
            // or as a safety measure if the configuration would result in an empty schedule
            charging_schedule.push(ocpp_v16::ChargingSchedulePeriod {
                start_period: last_end_start.num_seconds() as i32,
                limit: 0.0,
                number_phases: Some(DEFAULT_NB_OF_PHASES),
            });
        }

        debug!("resulting ChargingSchedule\n{charging_schedule:#?}");
        charging_schedule
    }

    pub fn build(self) -> call::SetChargingProfile {
        let charging_profile_id = (Utc::now()
            - NaiveDate::from_ymd_opt(2026, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_utc())
        .num_seconds() as _;

        let start_ts = ocpp_v16::DateTimeWrapper::new(self.start_schedule);

        call::SetChargingProfile {
            connector_id: 1, // only 1 for my CP
            cs_charging_profiles: ocpp_v16::ChargingProfile {
                charging_profile_id, // FIXME keep track of this
                transaction_id: self.tid,
                stack_level: 0, // highest gets highest priority
                charging_profile_purpose: if self.tid.is_none() {
                    ChargingProfilePurposeType::ChargePointMaxProfile
                } else {
                    // FIXME this is only valid when the transaction is started by the CP
                    // (which is the only case supported ATM)
                    ChargingProfilePurposeType::TxDefaultProfile
                },
                // FIXME unsure whether this is considered by the charging point
                charging_profile_kind: ChargingProfileKindType::Absolute,
                // FIXME only weekly supported?
                recurrency_kind: None,
                valid_from: Some(start_ts),
                valid_to: None,
                charging_schedule: ocpp_v16::ChargingSchedule {
                    duration: None, // always open ended
                    // FIXME seems to be ignored by the charging point
                    // FIXME see if setting valid_from changes anything
                    // need to clarify (for absolute profile kind):
                    // * does the schedule starts running relatively to submission?
                    // * does the schedule starts running when the transaction starts?
                    // the later would also explain the behaviour observed
                    // when requesting the schedule
                    start_schedule: Some(start_ts),
                    charging_rate_unit: ChargingRateUnitType::W,
                    charging_schedule_period: self.build_charging_schedule(),
                    min_charging_rate: None,
                },
            },
        }
    }
}

pub(crate) trait CharginPlanExt {
    type ChargingPlan;
    fn from_db(
        plan_kind: &str,
        deadline: Option<DateTime<Utc>>,
        target_soc: Option<f32>,
        power_limit: Option<i64>,
    ) -> Result<ChargingPlan, ChargingPlanError>;
}

impl CharginPlanExt for ChargingPlan {
    type ChargingPlan = Self;
    fn from_db(
        plan_kind: &str,
        deadline: Option<DateTime<Utc>>,
        target_soc: Option<f32>,
        power_limit: Option<i64>,
    ) -> Result<Self, ChargingPlanError> {
        use ChargingPlanError::*;
        use std::str::FromStr;

        let kind = PlanKind::from_str(plan_kind)?;

        let get_power_limit = move || -> Result<_, _> {
            let Some(power_limit) = power_limit else {
                return Err(MissingPowerLimit { kind });
            };
            u32::try_from(power_limit).map_err(|_| PowerLimitOutOfRange { power_limit, kind })
        };

        let get_target_soc = move || -> Result<_, _> {
            let target_soc = target_soc.ok_or(MissingTargetSoC { kind })?;
            if !(0.0..=1.0).contains(&target_soc) {
                return Err(TargetSoCOutOfRange { target_soc, kind });
            }

            Ok(target_soc)
        };

        use PlanKind::*;
        let this = match kind {
            Blocking => ChargingPlan::Blocking,
            Deadline => ChargingPlan::Deadline {
                deadline: deadline.ok_or(MissingDeadline { kind })?.into(),
                power_limit: get_power_limit()?,
                target_soc: get_target_soc()?,
            },
            Asap => ChargingPlan::Asap {
                power_limit: get_power_limit()?,
                target_soc: get_target_soc()?,
            },
            Unlimited => ChargingPlan::Unlimited,
        };

        Ok(this)
    }
}

#[cfg(test)]
mod tests {
    use charge_system_common_model::bms::{
        DEFAULT_CAPACITY, MAX_AVAILABLE_POWER, MAX_POWER, STATIC_LOSS,
    };
    use chrono::NaiveTime;

    use super::*;

    #[test]
    pub fn disjointed_in_the_future() {
        crate::tests::init();

        let today = Utc::now().date_naive();
        let set_schedule_instant = today.and_time(NaiveTime::from_hms_opt(12, 00, 00).unwrap());

        let period1_start_delta = TimeDelta::hours(1);
        let period1_start = set_schedule_instant + period1_start_delta;
        let period1_duration = TimeDelta::hours(2);
        let period1_limit = 5_000;

        let period2_start_delta = TimeDelta::hours(6);
        let period2_start = set_schedule_instant + period2_start_delta;
        let period2_duration = TimeDelta::hours(3);

        let charging_schedule_today = SetChargingProfile::builder(
            ChargingSchedule::new_blocking_active()
                .add_period(ChargingPeriod {
                    start: period1_start.and_utc().into(),
                    duration_s: period1_duration.num_seconds() as _,
                    power_limit: period1_limit,
                })
                .add_period(ChargingPeriod {
                    start: period2_start.and_utc().into(),
                    duration_s: period2_duration.num_seconds() as _,
                    power_limit: MAX_POWER,
                }),
        )
        .set_schedule_instant(set_schedule_instant.and_utc())
        .build_charging_schedule();

        assert_eq!(
            charging_schedule_today,
            vec![
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: 0,
                    limit: 0.0,
                    number_phases: Some(1),
                },
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: period1_start_delta.num_seconds() as _,
                    limit: period1_limit as _,
                    number_phases: Some(1),
                },
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: (period1_start_delta + period1_duration).num_seconds() as _,
                    limit: 0.0,
                    number_phases: Some(1),
                },
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: period2_start_delta.num_seconds() as _,
                    limit: MAX_POWER as _,
                    number_phases: Some(1),
                },
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: (period2_start_delta + period2_duration).num_seconds() as _,
                    limit: 0.0,
                    number_phases: Some(1),
                },
            ],
        );
    }

    #[test]
    pub fn disjointed_first_starting_in_the_past() {
        crate::tests::init();

        let today = Utc::now().date_naive();
        let set_schedule_instant = today.and_time(NaiveTime::from_hms_opt(12, 00, 00).unwrap());

        let period1_start_delta = TimeDelta::hours(1);
        let period1_start = set_schedule_instant - period1_start_delta;
        let period1_duration = TimeDelta::hours(2);
        let period1_limit = 5_000;

        let period2_start_delta = TimeDelta::hours(6);
        let period2_start = set_schedule_instant + period2_start_delta;
        let period2_duration = TimeDelta::hours(3);

        let charging_schedule = SetChargingProfile::builder(
            ChargingSchedule::new_blocking_active()
                .add_period(ChargingPeriod {
                    start: period1_start.and_utc().into(),
                    duration_s: period1_duration.num_seconds() as _,
                    power_limit: period1_limit,
                })
                .add_period(ChargingPeriod {
                    start: period2_start.and_utc().into(),
                    duration_s: period2_duration.num_seconds() as _,
                    power_limit: MAX_POWER,
                }),
        )
        .set_schedule_instant(set_schedule_instant.and_utc())
        .build_charging_schedule();

        assert_eq!(
            charging_schedule,
            vec![
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: 0,
                    limit: period1_limit as _,
                    number_phases: Some(1),
                },
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: (period1_duration - period1_start_delta).num_seconds() as _,
                    limit: 0.0,
                    number_phases: Some(1),
                },
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: period2_start_delta.num_seconds() as _,
                    limit: MAX_POWER as _,
                    number_phases: Some(1),
                },
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: (period2_start_delta + period2_duration).num_seconds() as _,
                    limit: 0.0,
                    number_phases: Some(1),
                },
            ],
        );
    }

    #[test]
    pub fn disjointed_first_entirely_in_the_past() {
        crate::tests::init();

        let today = Utc::now().date_naive();
        let set_schedule_instant = today.and_time(NaiveTime::from_hms_opt(12, 00, 00).unwrap());

        let period1_start_delta = TimeDelta::hours(3);
        let period1_start = set_schedule_instant - period1_start_delta;
        let period1_duration = TimeDelta::hours(2);
        let period1_limit = 5_000;

        let period2_start_delta = TimeDelta::hours(6);
        let period2_start = set_schedule_instant + period2_start_delta;
        let period2_duration = TimeDelta::hours(3);

        let charging_schedule = SetChargingProfile::builder(
            ChargingSchedule::new_blocking_active()
                .add_period(ChargingPeriod {
                    start: period1_start.and_utc().into(),
                    duration_s: period1_duration.num_seconds() as _,
                    power_limit: period1_limit,
                })
                .add_period(ChargingPeriod {
                    start: period2_start.and_utc().into(),
                    duration_s: period2_duration.num_seconds() as _,
                    power_limit: MAX_POWER,
                }),
        )
        .set_schedule_instant(set_schedule_instant.and_utc())
        .build_charging_schedule();

        assert_eq!(
            charging_schedule,
            vec![
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: 0,
                    limit: 0.0,
                    number_phases: Some(1),
                },
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: period2_start_delta.num_seconds() as _,
                    limit: MAX_POWER as _,
                    number_phases: Some(1),
                },
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: (period2_start_delta + period2_duration).num_seconds() as _,
                    limit: 0.0,
                    number_phases: Some(1),
                },
            ],
        );
    }

    #[test]
    pub fn second_partially_overlapping_first() {
        crate::tests::init();

        let today = Utc::now().date_naive();
        let set_schedule_instant = today.and_time(NaiveTime::from_hms_opt(12, 00, 00).unwrap());

        let period1_start_delta = TimeDelta::hours(1);
        let period1_start = set_schedule_instant + period1_start_delta;
        let period1_duration = TimeDelta::hours(2);
        let period1_limit = 5_000;

        let period2_start_delta = TimeDelta::hours(2);
        let period2_start = set_schedule_instant + period2_start_delta;
        let period2_duration = TimeDelta::hours(3);

        let charging_schedule = SetChargingProfile::builder(
            ChargingSchedule::new_blocking_active()
                .add_period(ChargingPeriod {
                    start: period1_start.and_utc().into(),
                    duration_s: period1_duration.num_seconds() as _,
                    power_limit: period1_limit,
                })
                .add_period(ChargingPeriod {
                    start: period2_start.and_utc().into(),
                    duration_s: period2_duration.num_seconds() as _,
                    power_limit: MAX_POWER,
                }),
        )
        .set_schedule_instant(set_schedule_instant.and_utc())
        .build_charging_schedule();

        assert_eq!(
            charging_schedule,
            vec![
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: 0,
                    limit: 0.0,
                    number_phases: Some(1),
                },
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: period1_start_delta.num_seconds() as _,
                    limit: period1_limit as _,
                    number_phases: Some(1),
                },
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: (period1_start_delta + period1_duration).num_seconds() as _,
                    limit: MAX_POWER as _,
                    number_phases: Some(1),
                },
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: (period2_start_delta + period2_duration).num_seconds() as _,
                    limit: 0.0,
                    number_phases: Some(1),
                },
            ],
        );
    }

    #[test]
    pub fn second_overlapping_first() {
        crate::tests::init();

        let today = Utc::now().date_naive();
        let set_schedule_instant = today.and_time(NaiveTime::from_hms_opt(12, 00, 00).unwrap());

        let period1_start_delta = TimeDelta::hours(1);
        let period1_start = set_schedule_instant + period1_start_delta;
        let period1_duration = TimeDelta::hours(2);
        let period1_limit = 5_000;

        let period2_start_delta = TimeDelta::hours(2);
        let period2_start = set_schedule_instant + period2_start_delta;
        let period2_duration = TimeDelta::minutes(30);

        let charging_schedule = SetChargingProfile::builder(
            ChargingSchedule::new_blocking_active()
                .add_period(ChargingPeriod {
                    start: period1_start.and_utc().into(),
                    duration_s: period1_duration.num_seconds() as _,
                    power_limit: period1_limit,
                })
                .add_period(ChargingPeriod {
                    start: period2_start.and_utc().into(),
                    duration_s: period2_duration.num_seconds() as _,
                    power_limit: MAX_POWER,
                }),
        )
        .set_schedule_instant(set_schedule_instant.and_utc())
        .build_charging_schedule();

        assert_eq!(
            charging_schedule,
            vec![
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: 0,
                    limit: 0.0,
                    number_phases: Some(1),
                },
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: period1_start_delta.num_seconds() as _,
                    limit: period1_limit as _,
                    number_phases: Some(1),
                },
                ocpp_v16::ChargingSchedulePeriod {
                    start_period: (period1_start_delta + period1_duration).num_seconds() as _,
                    limit: 0.0,
                    number_phases: Some(1),
                },
            ],
        );
    }

    #[test]
    pub fn deadline() {
        crate::tests::init();

        const INITIAL_SOC: f32 = 0.30;
        const TARGET_SOC: f32 = 0.60;
        const ENERGY_TO_ADD: u32 = ((TARGET_SOC - INITIAL_SOC) * DEFAULT_CAPACITY as f32) as u32;
        const DURATION_S: u64 = ENERGY_TO_ADD as u64 * 60 * 60 / MAX_AVAILABLE_POWER as u64;

        let now = Utc::now();

        let end_time_can_start_today = now + TimeDelta::seconds(DURATION_S as _);
        let end_time_can_not_start_today =
            now + TimeDelta::seconds(DURATION_S as _) - TimeDelta::minutes(10);

        // unknown initial SoC
        let bms = Bms::builder(DEFAULT_CAPACITY)
            .target_soc(TARGET_SOC)
            .build();
        let plan = ChargingPlan::Deadline {
            deadline: end_time_can_start_today.into(),
            target_soc: TARGET_SOC,
            power_limit: MAX_POWER,
        };
        assert!(ChargingSchedule::try_from_charging_plan(plan, &bms).is_err());

        // known initial SoC, can start today
        let bms = Bms::builder(DEFAULT_CAPACITY)
            .initial_energy(1000)
            .current_energy(1000)
            .initial_soc(INITIAL_SOC)
            .target_soc(TARGET_SOC)
            .build();
        let plan = ChargingPlan::Deadline {
            deadline: end_time_can_start_today.into(),
            target_soc: TARGET_SOC,
            power_limit: MAX_POWER,
        };
        let charging_schedule = ChargingSchedule::try_from_charging_plan(plan, &bms).unwrap();
        let start = (end_time_can_start_today - TimeDelta::seconds(DURATION_S as _)).into();
        let ref_schedule = ChargingSchedule {
            plan,
            periods: vec![ChargingPeriod {
                start,
                duration_s: DURATION_S,
                power_limit: MAX_POWER,
            }],
            ..charging_schedule
        };
        assert_eq!(ref_schedule, charging_schedule);

        // known initial SOC, can't start today
        let bms = Bms::builder(DEFAULT_CAPACITY)
            .initial_energy(1000)
            .current_energy(1000)
            .initial_soc(INITIAL_SOC)
            .target_soc(TARGET_SOC)
            .build();
        let plan = ChargingPlan::Deadline {
            deadline: end_time_can_not_start_today.into(),
            target_soc: TARGET_SOC,
            power_limit: MAX_POWER,
        };
        let charging_schedule = ChargingSchedule::try_from_charging_plan(plan, &bms).unwrap();
        // needs to start tomorrow
        let start = (end_time_can_not_start_today + TimeDelta::days(1)
            - TimeDelta::seconds(DURATION_S as _))
        .into();
        let ref_schedule = ChargingSchedule {
            plan,
            periods: vec![ChargingPeriod {
                start,
                duration_s: DURATION_S,
                power_limit: MAX_POWER,
            }],
            ..charging_schedule
        };
        assert_eq!(ref_schedule, charging_schedule);
    }

    #[test]
    fn remaining() {
        crate::tests::init();

        let bms = Bms::builder(DEFAULT_CAPACITY)
            .initial_energy(1000)
            .initial_soc(20.0)
            .current_energy(1635)
            .target_soc(0.55)
            .build();

        let today = Utc::now().date_naive();

        let period1_start = today
            .and_time(NaiveTime::from_hms_opt(1, 28, 00).unwrap())
            .and_utc();
        let period1_duration = TimeDelta::hours(2);
        let period1_limit = 5_000;

        let period2_start = today
            .and_time(NaiveTime::from_hms_opt(13, 58, 00).unwrap())
            .and_utc();
        let period2_duration = TimeDelta::hours(1);

        let mut schedule = ChargingSchedule::default()
            .add_period(ChargingPeriod {
                start: period1_start.into(),
                duration_s: period1_duration.num_seconds() as _,
                power_limit: period1_limit,
            })
            .add_period(ChargingPeriod {
                start: period2_start.into(),
                duration_s: period2_duration.num_seconds() as _,
                power_limit: MAX_POWER,
            });
        // TODO multiple periods are not supported yet but we still want to test this
        // just fake it with an ASAP charging plan for now
        schedule.plan = ChargingPlan::Asap {
            target_soc: 0.55,
            power_limit: MAX_POWER,
        };

        let before_period1 = period1_start - TimeDelta::minutes(30);
        assert_eq!(
            Some(RemainingDurationEnergy {
                duration: period1_duration + period2_duration,
                energy: ((period1_limit as u64 - STATIC_LOSS as u64)
                    * (period1_duration.num_seconds() as u64)
                    / 60
                    / 60
                    + MAX_AVAILABLE_POWER as u64 * (period2_duration.num_seconds() as u64)
                        / 60
                        / 60) as u32
            }),
            schedule.remaining(before_period1, &bms),
        );

        let during_period1 = period1_start + TimeDelta::minutes(30);
        let during_period1_dur = period1_start + period1_duration - during_period1;
        assert_eq!(
            Some(RemainingDurationEnergy {
                duration: during_period1_dur + period2_duration,
                energy: ((period1_limit as u64 - STATIC_LOSS as u64)
                    * (during_period1_dur.num_seconds() as u64)
                    / 60
                    / 60
                    + MAX_AVAILABLE_POWER as u64 * (period2_duration.num_seconds() as u64)
                        / 60
                        / 60) as u32
            }),
            schedule.remaining(during_period1, &bms),
        );

        let between_periods = period1_start + period1_duration + TimeDelta::minutes(30);
        assert!(between_periods < period2_start);
        assert_eq!(
            Some(RemainingDurationEnergy {
                duration: period2_duration,
                energy: (MAX_AVAILABLE_POWER as u64 * (period2_duration.num_seconds() as u64)
                    / 60
                    / 60) as u32
            }),
            schedule.remaining(between_periods, &bms),
        );

        let during_period2 = period2_start + TimeDelta::minutes(30);
        let during_period2_dur = period2_start + period2_duration - during_period2;
        assert_eq!(
            Some(RemainingDurationEnergy {
                duration: during_period2_dur,
                energy: (MAX_AVAILABLE_POWER as u64 * (during_period2_dur.num_seconds() as u64)
                    / 60
                    / 60) as u32
            }),
            schedule.remaining(during_period2, &bms),
        );

        let after_period2 = period2_start + period2_duration + TimeDelta::minutes(30);
        let rem = schedule.remaining(after_period2, &bms).unwrap();
        assert!(rem.is_zero());
    }

    #[test]
    fn remaining_unlimited() {
        crate::tests::init();

        let bms = Bms::builder(DEFAULT_CAPACITY)
            .initial_energy(1000)
            .current_energy(1000)
            .initial_soc(0.20)
            .target_soc(0.55)
            .build();

        let energy_to_add = ((0.55 - 0.2) * DEFAULT_CAPACITY as f32) as u64;

        // FIXME unlimited could come with a target SoC
        let schedule = ChargingSchedule::new_unlimited_active();
        assert_eq!(
            Some(RemainingDurationEnergy {
                duration: chrono::Duration::seconds(
                    (energy_to_add * 60 * 60 / MAX_AVAILABLE_POWER as u64) as _
                ),
                energy: energy_to_add as u32,
            }),
            schedule.remaining(Utc::now(), &bms),
        );
    }
}
