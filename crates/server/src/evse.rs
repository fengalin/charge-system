use chrono::{DateTime, Local, NaiveDate, Utc};
use ocpp_rs::v16::{call, enums::*};
use tokio::sync::broadcast;
use tracing::{error, info, trace, warn};

use std::collections::VecDeque;

use charge_system_common_model::{
    AppliedChargingPlan, Bms, ChargingPlan, DpmSelection, MeterValueSelection, Notification,
    notification,
};

use crate::{
    ChargingSchedule, ChargingSession, ChargingSessionSnapshot, ChargingSessionState,
    CommandToChargingPoint, Database, measurements::*,
};

#[derive(Debug)]
pub struct Evse {
    bms: Bms,
    last_known_tid: i32,
    energy_tracker: EnergyTracker,
    last_known_stop_energy: Option<u64>,
    meter_value_observer: MeterValueObserver,
    last_dpm: Option<DpmSelection>,
    command_queue: VecDeque<CommandToChargingPoint>,
    charge_status: notification::ChargeStatus,
    charging_session: Option<ChargingSession>,
    charging_schedule: ChargingSchedule,
    notif_tx: broadcast::Sender<Notification>,
}

impl Evse {
    pub fn new(bms: Bms, notif_tx: broadcast::Sender<Notification>) -> Self {
        let mut this = Evse {
            bms,
            last_known_tid: 0,
            last_known_stop_energy: None,
            energy_tracker: Default::default(),
            meter_value_observer: Default::default(),
            last_dpm: None,
            command_queue: VecDeque::new(),
            charge_status: notification::ChargeStatus::Unknown,
            charging_session: None,
            charging_schedule: ChargingSchedule::new_blocking_active(),
            notif_tx,
        };

        let (last_charging_session, last_charging_sched_res) = {
            let db = Database::get();
            (
                db.get_last_charging_session(&mut this.bms)
                    .expect("valid db interface"),
                db.get_last_charging_schedule(),
            )
        };

        if let Some(ref cs) = last_charging_session {
            this.last_known_tid = cs.transaction_id();

            info!(session = %cs, "last known session");
            if cs.is_complete() {
                this.last_known_stop_energy = Some(cs.last_energy());
            } else {
                let first_snapshot = cs.first_snapshot().expect("at least one");
                this.last_known_stop_energy = Some(first_snapshot.energy);

                match last_charging_sched_res {
                    Ok(mut charging_schedule) => {
                        if !charging_schedule.is_active() {
                            warn!("Last charging schedule is inactive => will use a blocking plan");
                            charging_schedule = ChargingSchedule::new_blocking_active();
                            Database::get()
                                .insert_charging_schedule(&mut charging_schedule)
                                .expect("persist Blocking Plan");
                        } else {
                            this.bms.target_soc = charging_schedule.plan.target_soc();
                        }
                    }
                    Err(err) => {
                        error!(%err, "Error retrieving last charging schedule => will use a blocking plan");
                        let mut charging_schedule = ChargingSchedule::new_blocking_active();
                        Database::get()
                            .insert_charging_schedule(&mut charging_schedule)
                            .expect("persist Blocking Plan");
                    }
                };

                this.charging_session = last_charging_session;
            }
        } else {
            info!("no known charging session");
        }

        this.notif_state(Utc::now(), this.charge_status);

        info!(%this.charging_schedule, "applying charging schedule");
        this.notify_charging_plan(this.charging_schedule.get_applied_plan());

        info!(bms = %this.bms, "BMS");

        this
    }

    /// Updates the BMS initial SoC.
    pub fn set_initial_soc(&mut self, init_soc: f32) {
        if self.bms.update_initial_soc(init_soc) {
            info!(%init_soc, "## setting initial SoC");

            if let Some(cs) = self.charging_session.as_mut() {
                cs.apply_bms_updates(&Database::get(), &mut self.bms);
            }

            self.broadcast_bms_update(Utc::now());
        } else {
            warn!(%init_soc, "## not updating");
        }
    }

    pub fn broadcast_bms_update(&self, ts: DateTime<Utc>) {
        info!(bms = %self.bms, "## broadcasting BMS update");
        if let Err(err) = self.notif_tx.send(Notification::BmsUpdate {
            ts: ts.into(),
            bms: self.bms.clone(),
        }) {
            error!(%err, "error broadcasting BMS update");
        }
    }

    pub fn compute_charging_plan(&mut self, charging_plan: ChargingPlan) {
        self.bms.target_soc = charging_plan.target_soc();
        info!(
            plan = %charging_plan,
            cur_soc = %self.bms.current_soc(),
            "computing charging plan",
        );

        match ChargingSchedule::try_from_charging_plan(charging_plan, &self.bms) {
            Ok(schedule) => {
                self.charging_schedule = schedule;
                self.set_charging_schedule();
            }
            // Any other plan whose schedule couldn't be computed must NOT leave
            // the CP unrestricted: install the default (Blocking) plan instead.
            Err(err) => {
                warn!(%err, ?charging_plan,
                    "## error computing charging schedule => applying blocking plan"
                );
                self.charging_schedule = ChargingSchedule::new_blocking_active();
                self.set_charging_schedule();
            }
        }
    }

    // FIXME error out / rollback if the charging profile is not accepted
    /// Installs a plan whose schedule is already computed: persists it, queues
    /// the `SetChargingProfile`, and notifies clients of the applied plan + its
    /// computed schedule. The caller inactivated the previous schedule and
    /// mirrored the BMS target (the Deadline/Asap variants carry it in the
    /// notification, so no BmsUpdate is needed here).
    fn set_charging_schedule(&mut self) {
        Database::get()
            .insert_charging_schedule(&mut self.charging_schedule)
            .expect("persist charging schedule");

        if self.charging_schedule.plan.is_unlimited() {
            warn!("applying unlimited plan");
            self.command_queue
                .push_back(CommandToChargingPoint::ClearChargingProfile);
        } else {
            if let Some(target_soc) = self.charging_schedule.plan.target_soc() {
                self.bms.target_soc = Some(target_soc);
            }

            if let Some(ref cs) = self.charging_session {
                info!(plan = %self.charging_schedule.plan.kind(), "applying plan");

                self.charging_schedule.set_tid(cs.transaction_id());
            } else {
                info!(plan = %self.charging_schedule.plan.kind(), "defined pending plan");
            }
        }

        use notification::ChargeStatus::*;
        if matches!(
            self.charge_status,
            Preparing | Charging | SuspendedEvse | SuspendedEv
        ) {
            self.command_queue
                .push_back(CommandToChargingPoint::SetChargingSchedule(
                    self.charging_schedule.clone(),
                ));
        }

        self.notify_charging_plan(self.charging_schedule.get_applied_plan());
    }

    /// Broadcasts the current plan state (plan + computed schedule) to all
    /// notification consumers.
    fn notify_charging_plan(&self, applied: AppliedChargingPlan) {
        if let Err(err) = self.notif_tx.send(Notification::ChargingPlan(applied)) {
            error!(%err, "error broadcasting charging plan notification");
        }
        self.notif_session_progress(Utc::now());
    }

    pub fn have_session_stopped_status(&mut self, accepted: bool) {
        let Some(mut cs) = self.charging_session.take() else {
            return;
        };

        if !accepted {
            error!(tid = cs.transaction_id(), "## transaction NOT stopped");
            return;
        }

        let energy = self.energy_tracker.current();
        info!(
            tid = cs.transaction_id(),
            "## transaction stopped, last known energy: {:.3} kWh",
            energy.map_or(f64::NAN, |e| e as f64 / 1_000.0),
        );
        cs.stop(
            &mut self.bms,
            Utc::now(),
            energy.unwrap_or_default(),
            ChargingSessionState::StoppedByUser,
        );

        if let Some(energy) = energy {
            self.last_known_stop_energy = Some(energy);
        }
    }

    pub fn have_charging_point_status(&mut self, status: &call::StatusNotification) {
        if status.connector_id != 0 {
            let connector_log = format!(
                ">> connector {}: {:?}{}",
                status.connector_id,
                status.status,
                if let Some(ts) = status.timestamp {
                    format!(", timestamp: {}", ts.inner().with_timezone(&chrono::Local))
                } else {
                    "".to_string()
                },
            );

            if !matches!(status.error_code, ChargePointErrorCode::NoError) {
                warn!(error_code = ?status.error_code, "{connector_log}");
            } else {
                let connector_ok_log = format!(
                    "{connector_log}{}",
                    if let Some(ref info) = status.info
                        && !info.is_empty()
                    {
                        format!(", info: {info}")
                    } else {
                        String::new()
                    },
                );

                let status_ts = status.timestamp.map_or_else(Utc::now, |ts| ts.inner());
                if matches!(status.status, ChargePointStatus::Charging) {
                    warn!("{connector_ok_log}");
                } else {
                    info!("{connector_ok_log}");
                }

                match status.status {
                    ChargePointStatus::Available => {
                        if let Some(ref mut cs) = self.charging_session
                            && !cs.is_complete()
                        {
                            // when the transaction was stopped by the server
                            // (SoC cap was reached), the status is Finishing.
                            // The only way to get it back to a status which
                            // would allow starting a new session is by unplugging
                            // the EV first or by rebooting the charging point.
                            warn!(
                                "## ending previous active session with id: {} \
                                due to connector status: {:?}",
                                cs.session_id(),
                                status.status,
                            );
                            cs.stop(
                                &mut self.bms,
                                status_ts,
                                cs.last_energy(),
                                ChargingSessionState::Error(
                                    "Got connector available while session was still active"
                                        .to_string(),
                                ),
                            );
                            self.charging_session = None;
                        }

                        self.bms.reset();

                        info!("clearing charging plan and default to blocking on next transaction");
                        // setting it to Blocking would prevent getting samples MV
                        // on next Charging status
                        self.command_queue
                            .push_back(CommandToChargingPoint::ClearChargingProfile);
                        // no charging schedule, but next session will block on Charging
                        self.charging_schedule = ChargingSchedule::new_blocking_active();
                        self.notify_charging_plan(self.charging_schedule.get_applied_plan());

                        self.notif_state(status_ts, notification::ChargeStatus::Available);
                    }
                    ChargePointStatus::Finishing => {
                        if let Some(ref mut cs) = self.charging_session {
                            if !cs.is_complete() {
                                // when the transaction was stopped by the server
                                // (SoC cap was reached), the status is Finishing.
                                // The only way to get it back to a status which
                                // would allow starting a new session is by unplugging
                                // the EV first or by rebooting the charging point.
                                // Finishing can also happen when the EV is unplugged
                                warn!(
                                    "## ending active session with id: {} \
                                due to connector status: {:?}",
                                    cs.session_id(),
                                    status.status,
                                );
                                cs.stop(
                                    &mut self.bms,
                                    status_ts,
                                    cs.last_energy(),
                                    ChargePointStatus::Finishing,
                                );
                            } else {
                                cs.set_state(status.status.clone());
                            }
                            self.notif_session_progress(status_ts);
                        }
                        self.notif_state(status_ts, notification::ChargeStatus::Finishing);
                    }
                    ChargePointStatus::Preparing
                    | ChargePointStatus::Charging
                    | ChargePointStatus::SuspendedEVSE => {
                        if let Some(ref mut cs) = self.charging_session {
                            // we can't ensure this is the same session
                            // and can only hope we got at least one MeterValue
                            // with the transaction id before getting this
                            // StatusNotification
                            cs.set_state(&status.status);

                            if matches!(
                                self.charge_status,
                                notification::ChargeStatus::SuspendedEvse
                                    | notification::ChargeStatus::SuspendedEv
                            ) && status.status == ChargePointStatus::Charging
                            {
                                // switching back to charging, let's recompute the plan
                                // so the CP uses the right version. This is specifically
                                // important because the CP I use resests on Mon 0:00 UTC,
                                // and can start charging without being told so.
                                if let Err(err) = self.charging_schedule.refresh(&self.bms) {
                                    error!(%err, "error refreshing charging schedule");
                                }
                                self.set_charging_schedule();
                            }

                            self.notif_state(
                                status_ts,
                                ChargingSessionState::from(&status.status).into(),
                            );
                            self.notif_session_progress(status_ts);
                        } else if matches!(status.status, ChargePointStatus::Preparing) {
                            self.notif_state(status_ts, notification::ChargeStatus::Preparing);
                        } else {
                            // FIXME start a new session instead
                            self.notif_state(status_ts, notification::ChargeStatus::Unknown);
                        }
                    }
                    ChargePointStatus::SuspendedEV => {
                        // FIXME reached 100% => not restarting the session?
                        // Note: this can also be triggered when unlocking the car
                        //       in which case the session might be restarted
                        if let Some(ref mut cs) = self.charging_session {
                            cs.set_state(status.status.clone());
                            self.notif_session_progress(status_ts);
                        }
                        self.notif_state(status_ts, notification::ChargeStatus::SuspendedEv);
                    }
                    ChargePointStatus::Faulted => {
                        // FIXME reached 100% => not restarting the session?
                        if let Some(ref mut cs) = self.charging_session {
                            cs.set_state(status.status.clone());
                            self.notif_session_progress(status_ts);
                        }
                        self.notif_state(status_ts, notification::ChargeStatus::Error);
                    }
                    _ => {
                        warn!("unhandled charging point status: {:?}", status.status);
                        self.notif_state(status_ts, notification::ChargeStatus::Error);
                    }
                }
            }
        }
    }

    /// Handles incoming start transaction from charging point
    ///
    /// Returns the assigned transaction id
    pub fn have_start_transaction(&mut self, start: &call::StartTransaction) -> i32 {
        if let Some(mut cs) = self.charging_session.take()
            && !cs.state().is_complete()
        {
            warn!(
                "## new session start ending previous session with id: {}, tid {}, state: {}",
                cs.session_id(),
                cs.transaction_id(),
                cs.state(),
            );
            cs.stop(
                &mut self.bms,
                Utc::now(),
                cs.last_energy(),
                ChargingSessionState::Error(
                    "Got start transaction while session was still active".to_string(),
                ),
            );
        }

        // We can't block a start transaction due to SoC cap being reached
        // as the charging point attempts to restart in a loop.
        // That's not really a problem though: if a new transaction
        // starts and the server previously stopped a transaction,
        // it means either:
        // * the EV was unplugged / plugged again => it's up to the
        //   user to configure the server as needed.
        // * the charging point was rebooted, in which case an
        //   permanent 0 W charging plan is applied.
        // * TODO check what happens after a reboot due to
        //   main power interuption.
        let tid = Self::get_transaction_id();
        self.start_session(start.timestamp.inner(), tid, start.meter_start);

        tid
    }

    fn get_transaction_id() -> i32 {
        (Utc::now()
            - NaiveDate::from_ymd_opt(2026, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_utc())
        .num_seconds() as _
    }

    pub fn start_session(&mut self, ts: DateTime<Utc>, tid: i32, energy: u64) {
        let cs = ChargingSession::new(&mut self.bms, ts, tid, energy);
        info!(
            timestamp = %ts.with_timezone(&chrono::Local),
            tid,
            "## starting session meter start: {:.3} kWh",
            // FIXME need a wrapper to format energy & co for logs
            energy as f64 / 1_000.0,
        );
        self.charging_session = Some(cs);

        if let Err(err) = self.charging_schedule.refresh(&self.bms) {
            error!(%err, "error refreshing charging schedule");
        }
        self.set_charging_schedule();
    }

    /// Handles incoming stop transaction from charging point
    pub fn have_stop_transaction(&mut self, stop: &call::StopTransaction) {
        if let Some(mut cs) = self.charging_session.take() {
            let cur_transaction_id = cs.transaction_id();
            if cur_transaction_id == stop.transaction_id {
                info!(
                    tid = stop.transaction_id,
                    reason = ?stop.reason,
                    ts = %stop.timestamp.inner().with_timezone(&chrono::Local),
                    "## transaction stopped, meter stop: {:.3} kWh",
                    stop.meter_stop as f64 / 1_000.0,
                );
                cs.stop(
                    &mut self.bms,
                    stop.timestamp.inner(),
                    stop.meter_stop,
                    stop.reason.as_ref(),
                )
            } else {
                warn!(
                    tid = stop.transaction_id,
                    expected_tid = cur_transaction_id,
                    reason = ?stop.reason,
                    ts = %stop.timestamp.inner().with_timezone(&chrono::Local),
                    "## unexpected transaction stop, meter stop: {:.3} kWh",
                    stop.meter_stop as f64 / 1_000.0,
                );
                self.have_transaction_id(stop.transaction_id);
                cs.stop(
                    &mut self.bms,
                    Utc::now(),
                    cs.last_energy(),
                    ChargingSessionState::Error(
                        "Got stop transaction for another session".to_string(),
                    ),
                );
            }
        } else {
            warn!(
                tid = stop.transaction_id,
                reason = ?stop.reason,
                ts = %stop.timestamp.inner().with_timezone(&chrono::Local),
                "## unexpected transaction stop, meter stop: {:.3} kWh",
                stop.meter_stop as f64 / 1_000.0,
            );
            self.have_transaction_id(stop.transaction_id);
            ChargingSession::save_missing_stopped_session(
                Some(stop.timestamp.inner()),
                stop.reason.as_ref(),
                stop.meter_stop,
                stop.transaction_id,
            );
        }

        self.energy_tracker.have_energy(stop.meter_stop);
        self.last_known_stop_energy = Some(stop.meter_stop);
    }

    pub fn have_charge_point_meter_values(
        &mut self,
        mut mv: MeterValueSelection,
        tid: Option<i32>,
    ) {
        self.meter_value_observer.consolidate(&mut mv);

        if self.meter_value_observer.pertinent_to_user(&mv) {
            info!(%mv, ">> MeterValues");
        } else {
            trace!(?mv, ">> MeterValues");
        }

        self.maybe_have_energy(&mv, tid);

        // Always notif, it adds data points in case user just connected
        if let Err(err) = self.notif_tx.send(mv.into()) {
            error!(%err, "error sending notification");
        }
    }

    fn maybe_have_energy(&mut self, mv: &MeterValueSelection, tid: Option<i32>) {
        // expecting only one connector and one CP for this system
        // and the CP sometimes doesn't send the sampled MVs (those which come with tid)
        // so consider incoming energy significant for current charging session, if any

        if let Some(energy) = mv.energy {
            let ts = mv.ts.to_utc();

            use EnergyTracker::*;
            self.energy_tracker.have_energy(energy);
            match self.energy_tracker {
                Increasing(_) => {
                    if let Some(cs) = self.charging_session.as_mut() {
                        if let Some(tid) = tid {
                            if cs.transaction_id() == tid {
                                self.update_current_session(mv, energy);
                            } else {
                                warn!(
                                    received_tid = tid,
                                    expected_tid = cs.transaction_id(),
                                    ts = %ts.with_timezone(&Local),
                                    "## Increasing energy & tid mismatch",
                                );
                                cs.set_state(ChargingSessionState::Error(
                                    "transaction id mismatch".to_string(),
                                ));

                                self.start_session(ts, tid, energy);
                            }
                        } else {
                            warn!(
                                tid = cs.transaction_id(),
                                ts = %ts.with_timezone(&Local),
                                "## Increasing energy & missing tid - updating current session anyway",
                            );
                            self.update_current_session(mv, energy);
                        }
                    } else if let Some(tid) = tid {
                        warn!(tid, ts = %ts.with_timezone(&Local), "## Increasing energy & tid for unknown session");

                        self.start_session(ts, tid, energy);
                    }
                }
                Stationnary(_) => {
                    if let Some(cs) = self.charging_session.as_mut() {
                        if let Some(tid) = tid {
                            if cs.transaction_id() == tid {
                                if let Some(last_snapshot) = cs.last_snapshot()
                                    && last_snapshot.energy != energy
                                {
                                    warn!(ts = %ts.with_timezone(&Local), "## Stationary energy, but session is not up to date");
                                    self.update_current_session(mv, energy);
                                }
                            } else {
                                warn!(
                                    received_tid = tid,
                                    expected_tid = cs.transaction_id(),
                                    ts = %ts.with_timezone(&Local),
                                    "## Stationary energy & tid mismatch",
                                );
                                cs.set_state(ChargingSessionState::Error(
                                    "transaction id mismatch".to_string(),
                                ));

                                self.start_session(ts, tid, energy);
                            }
                        } else if let Some(last_snapshot) = cs.last_snapshot()
                            && last_snapshot.energy != energy
                        {
                            warn!(
                                expected_tid = cs.transaction_id(),
                                ts = %ts.with_timezone(&Local),
                                "## Stationary energy & missing tid - updating session which is not up to date",
                            );
                            self.update_current_session(mv, energy);
                        }
                    } else if let Some(tid) = tid {
                        warn!(tid, ts = %ts.with_timezone(&Local), "## Stationary energy with tid & for unknown session");

                        self.start_session(ts, tid, energy);
                    }
                }
                Probation(_) => {
                    if let Some(ref cs) = self.charging_session
                        && !cs.state().is_complete()
                        && let Some(last_snapshot) = cs.last_snapshot()
                        && last_snapshot.energy < energy
                    {
                        self.update_current_session(mv, energy);
                    }

                    info!(ts = %ts.with_timezone(&Local), ">> MeterValue with energy set to probation");
                }
                Unknown => unreachable!("energy added"),
            }
        }
    }

    pub fn update_current_session(&mut self, mv: &MeterValueSelection, energy: u64) {
        let Some(cs) = self.charging_session.as_mut() else {
            return;
        };

        let ts = mv.ts.to_utc();

        let snapshot = ChargingSessionSnapshot::builder(ts, energy)
            .power(mv.power)
            .l1_voltage(mv.voltage)
            .temperature(mv.temperature)
            .build();

        let soc_progress = cs.add_snapshot(&mut self.bms, snapshot);

        if self.charging_schedule.plan.is_unlimited()
            && !cs.is_complete()
            && soc_progress.is_complete()
        {
            // just reached the target SoC with an unlimited plan
            // don't stop now if we are nearly done with the scheduled energy
            // (less than 1% here) so we can start a new one without unplugging
            // FIXME could be an option
            // FIXME implement an optional intermediate SoC target for multi-period scheds
            let remain_sched = self.charging_schedule.remaining(ts, &self.bms);
            if remain_sched.is_some_and(|rem| rem.energy as f32 > self.bms.capacity() / 100.0) {
                info!(tid = %cs.transaction_id(), % soc_progress, "## Stopping session");

                cs.set_state(ChargingSessionState::SoCTargetReached);
                self.command_queue
                    .push_back(CommandToChargingPoint::StopTransaction);
                self.notif_state(ts, ChargingSessionState::SoCTargetReached.into());
            }
        }
        // else: other non-blocking charging plans are deadline bound

        self.notif_session_progress(ts);
    }

    pub fn have_dpm_data(&mut self, dpm_data: DpmSelection) {
        if dpm_data.power.is_some()
            && self
                .last_dpm
                .as_ref()
                .is_some_and(|last_dpm| *last_dpm != dpm_data)
            || self.last_dpm.is_none()
        {
            info!(%dpm_data, ">> DPM data");
            self.last_dpm = Some(dpm_data.clone());
        } else {
            trace!(?dpm_data, ">> DPM data");
        }

        // Always notif, it adds data points in case user just connected
        if let Err(err) = self.notif_tx.send(dpm_data.into()) {
            error!(%err, "error sending notification");
        }
    }

    /// Call this when a permanent 0 W (Blocking) schedule was set
    pub fn permanent_0w_set(&mut self) {
        self.charging_schedule = ChargingSchedule::new_blocking_active();
        self.set_charging_schedule();
    }

    fn notif_session_progress(&self, ts: DateTime<Utc>) {
        if let Some(ref cs) = self.charging_session
            && !cs.is_complete()
        {
            let remain_sched = self
                .charging_schedule
                .remaining(ts, &self.bms)
                .map_or(String::from('—'), |rem| rem.to_string());

            info!(
                %cs,
                ts = %ts.with_timezone(&Local),
                remain_sched,
                soc_target = %self.bms.target_soc_str(),
                "## session",
            );
        }

        self.broadcast_bms_update(ts);
    }

    fn notif_state(&mut self, ts: DateTime<Utc>, status: notification::ChargeStatus) {
        trace!(?status, "notifiying");
        if let Err(err) = self.notif_tx.send(Notification::Status {
            ts: ts.into(),
            status,
        }) {
            error!(%err, "error sending notification");
        }

        self.charge_status = status;
    }

    pub fn last_known_transaction_id(&mut self) -> i32 {
        self.last_known_tid
    }

    fn have_transaction_id(&mut self, transaction_id: i32) {
        if self.last_known_tid < transaction_id {
            self.last_known_tid = transaction_id;
        }
    }

    pub fn pop_command(&mut self) -> Option<CommandToChargingPoint> {
        self.command_queue.pop_front()
    }
}
