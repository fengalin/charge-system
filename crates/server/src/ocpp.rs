use anyhow::Context;
use charge_system_common_model::{
    ChargingPlan, DpmSelection, MeterValueSelection, Ts,
    notification::{ChargeStatus, ChargeSystemConnectionState, Notification},
};
use chrono::Utc;
use ocpp_rs::{
    datetime::DateTimeWrapper,
    v16::{
        self,
        call::{self, Action, Call},
        call_result::{self, CallResultRaw},
        data_types,
        enums::*,
        parse::{self, Message},
        pending::PendingCalls,
        response_trait::Response,
        typed_call_result::TypedCallResult,
    },
};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, error, info, trace, warn};

use std::collections::VecDeque;
use std::time::Duration;

use crate::{ChargingSchedule, Evse, measurements::*, schedule};

const HEARTBEAT_INTERVAL_S: u32 = 3600;

#[derive(Debug)]
pub struct OcppInterface {
    notif_tx: broadcast::Sender<Notification>,
    can_send_actions: bool,
    pending_response: Option<Message>,
    pending_commands: VecDeque<CommandToChargingPoint>,
    call_response_tracker: PendingCalls,
}

impl OcppInterface {
    pub fn new(notif_tx: broadcast::Sender<Notification>) -> Self {
        OcppInterface {
            notif_tx,
            can_send_actions: false,
            pending_response: None,
            pending_commands: VecDeque::new(),
            call_response_tracker: PendingCalls::new(),
        }
    }

    pub fn push_command(&mut self, command: CommandToChargingPoint) {
        self.pending_commands.push_back(command);
    }

    /// Handles the incoming message
    ///
    /// Returns `Some(reponse)` if applicable.
    pub fn handle_incoming_message(&mut self, evse: &mut Evse, msg: &str) -> Option<String> {
        // FIXME for every early return, we should enqueue an error Message

        let Ok(msg) = parse::deserialize_to_message(msg) else {
            error!(msg, "Failed to deserialize");
            self.notif_error();
            return None;
        };
        match msg {
            Message::Call(call) => {
                if let Err(err) = self.handle_incoming_call(evse, call) {
                    error!(%err, "error handling incoming call");
                    self.notif_error();
                    return None;
                }

                if let Some(pending_response) = self.pending_response.take() {
                    match parse::serialize_message(&pending_response) {
                        Ok(response) => return Some(response),
                        Err(err) => {
                            error!(%err, ?pending_response, "Failed to serialize response");
                            self.notif_error();
                        }
                    }
                }
            }
            Message::CallResult(call_result) => self.handle_incoming_call_result(evse, call_result),
            Message::CallError(err) => {
                error!(?err);
                self.notif_error();
            }
        }

        None
    }

    fn notif_error(&self) {
        trace!("notifiying error");
        if let Err(err) = self.notif_tx.send(Notification::Connection {
            ts: Ts::now(),
            state: ChargeSystemConnectionState::Error,
        }) {
            error!("error sending notification: {err}");
        }
    }

    fn handle_incoming_call(&mut self, evse: &mut Evse, call: Call) -> anyhow::Result<()> {
        trace!(?call, ">> incoming");

        match call.payload {
            Action::StatusNotification(status) => {
                // wait for connector 1 status before sending anything
                if !self.can_send_actions {
                    self.can_send_actions = status.connector_id > 0;
                }

                evse.have_charging_point_status(&status);
                self.prepare_response(status, call.unique_id, call_result::EmptyResponse {});
            }
            Action::StartTransaction(start) => {
                let transaction_id = evse.have_start_transaction(&start);
                self.prepare_response(
                    start,
                    call.unique_id,
                    call_result::StartTransaction {
                        id_tag_info: data_types::IdTagInfo {
                            expiry_date: None,
                            parent_id_tag: None,
                            status: AuthorizationStatus::Accepted,
                        },
                        transaction_id,
                    },
                );
            }
            Action::StopTransaction(stop) => {
                evse.have_stop_transaction(&stop);
                self.prepare_response(
                    stop,
                    call.unique_id,
                    call_result::StopTransaction { id_tag_info: None },
                );
            }
            Action::MeterValues(action_mv) => {
                let mut meter_val_selection: Vec<_> = action_mv
                    .meter_value
                    .iter()
                    .map(MeterValueSelection::from)
                    .collect();

                if meter_val_selection.len() > 1 {
                    info!(?meter_val_selection, ">> MeterValues");
                }

                if let Some(mv) = meter_val_selection.pop() {
                    evse.have_charge_point_meter_values(mv, action_mv.transaction_id);
                }

                self.prepare_response(action_mv, call.unique_id, call_result::EmptyResponse {});
            }
            Action::DataTransfer(action_dt) => {
                for d in action_dt.data.iter() {
                    let Ok(mut dpm_data_set) = serde_json::from_str::<Vec<Dpm>>(d) else {
                        error!(">> failed to parse DPM data set");
                        continue;
                    };

                    if dpm_data_set.len() > 1 {
                        info!(?dpm_data_set, ">> DPM data set");
                    }

                    if let Some(dpm_data) = dpm_data_set.pop() {
                        match DpmSelection::try_from(dpm_data) {
                            Ok(selection) => evse.have_dpm_data(selection),
                            Err(err) => {
                                warn!(%err, ">> invalid DPM timestamp; skipping sample");
                            }
                        }
                    }
                }

                self.prepare_response(
                    action_dt,
                    call.unique_id,
                    call_result::DataTransfer {
                        status: DataTransferStatus::Accepted,
                        data: None,
                    },
                );
            }
            Action::Heartbeat(heartbeat) => {
                debug!(?heartbeat, ">> incoming");
                if let Err(err) = self.notif_tx.send(Notification::Connection {
                    ts: Ts::now(),
                    state: ChargeSystemConnectionState::Heartbeat,
                }) {
                    error!(%err, "error sending notification");
                }
                self.prepare_response(
                    heartbeat,
                    call.unique_id,
                    call_result::Heartbeat {
                        current_time: DateTimeWrapper::new(chrono::Utc::now()),
                    },
                );
            }
            Action::BootNotification(boot_notif) => {
                info!(?boot_notif, ">> incoming");
                self.prepare_response(
                    boot_notif,
                    call.unique_id,
                    call_result::BootNotification {
                        current_time: DateTimeWrapper::new(chrono::Utc::now()),
                        interval: HEARTBEAT_INTERVAL_S as _,
                        status: RegistrationStatus::Accepted,
                    },
                );
            }
            Action::SecurityEventNotification(sec_evt_notif) => {
                if sec_evt_notif.event_type == "SettingSystemTime" {
                    trace!(?sec_evt_notif, ">> incoming");
                } else {
                    info!(?sec_evt_notif, ">> incoming");
                }
                self.prepare_response(sec_evt_notif, call.unique_id, call_result::EmptyResponse {});
            }
            Action::Authorize(authorize) => {
                info!(?authorize, ">> incoming");
                self.prepare_response(
                    authorize,
                    call.unique_id,
                    call_result::Authorize {
                        id_tag_info: data_types::IdTagInfo {
                            expiry_date: None,
                            parent_id_tag: None,
                            status: AuthorizationStatus::Accepted,
                        },
                    },
                );
            }
            _ => {
                error!(?call, ">> unhandled incoming");
            }
        };

        Ok(())
    }

    fn handle_incoming_call_result(&mut self, evse: &mut Evse, call_result: CallResultRaw) {
        debug!(?call_result, ">> incoming");

        match self
            .call_response_tracker
            .resolve(call_result)
            .context("resolving call result")
        {
            Ok(TypedCallResult::GetConfiguration(result)) => {
                info!(">> incoming {result:#?}");
            }
            Ok(TypedCallResult::ClearChargingProfile(result)) => {
                if result.payload.status == v16::enums::ClearChargingProfileStatus::Accepted {
                    info!(">> clear charging profile accepted");
                } else {
                    error!(status = ?result.payload.status, ">> clear charging profile");
                }
            }
            Ok(TypedCallResult::SetChargingProfile(result)) => {
                if result.payload.status == v16::enums::ChargingProfileStatus::Accepted {
                    info!(">> charging profile accepted");
                } else {
                    error!(status = ?result.payload.status, ">> charging profile");
                }
            }
            Ok(TypedCallResult::Reset(result)) => {
                if result.payload.status == v16::enums::ResetStatus::Accepted {
                    if let Err(err) = self.notif_tx.send(Notification::Status {
                        ts: Ts::now(),
                        status: ChargeStatus::Unknown,
                    }) {
                        error!(%err, "error sending notification");
                    }
                    info!(">> reset accepted");
                } else {
                    error!(">> reset rejected");
                }
            }
            Ok(TypedCallResult::ChangeAvailability(result)) => {
                info!(">> incoming {result:#?}");
            }
            Ok(TypedCallResult::RemoteStartTransaction(result)) => {
                info!(">> incoming {result:#?}");
            }
            Ok(TypedCallResult::RemoteStopTransaction(result)) => {
                info!(">> incoming {result:#?}");
                evse.have_session_stopped_status(
                    result.payload.status == RemoteStartStopStatus::Accepted,
                );
            }
            other => {
                info!(?other, ">> incoming");
            }
        }
    }

    fn prepare_response<A: Response + std::fmt::Debug>(
        &mut self,
        action: A,
        unique_id: String,
        response: A::ResponseType,
    ) {
        if let Some(prev) = self.pending_response.take() {
            error!(?prev, "un-sent previous response");
        }
        match action.get_response(unique_id, response) {
            Ok(response) => {
                self.pending_response = Some(response);
            }
            Err(err) => {
                error!(%err, ?action, "Failed to build response");
            }
        }
    }

    pub fn pending_calls(&mut self, evse: &mut Evse) -> Vec<String> {
        let mut res = vec![];

        if !self.can_send_actions {
            return res;
        }

        let ts = Utc::now().timestamp_millis();
        for (idx, command) in self
            .pending_commands
            .pop_front()
            .into_iter()
            .chain(evse.pop_command())
            .enumerate()
        {
            use CommandToChargingPoint::*;
            let actions = match command {
                ClearChargingProfile => {
                    info!("<< Clearing Charging Profile");
                    vec![Action::ClearChargingProfile(call::ClearChargingProfile {
                        id: None,
                        connector_id: None,
                        charging_profile_purpose: None,
                        stack_level: None,
                    })]
                }
                GetConfiguration => {
                    info!("<< Getting Configuration");
                    vec![Action::GetConfiguration(call::GetConfiguration {
                        key: None,
                    })]
                }
                Reboot => {
                    info!("<< sending Reset Soft");
                    vec![Action::Reset(call::Reset {
                        reset_type: ResetType::Soft,
                    })]
                }
                ResetDefaultMetricsConfig => {
                    info!("<< resetting metrics default metrics config");
                    vec![
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "ClockAlignedDataInterval".to_string(),
                            // July 26 default: 900, current default: 4126
                            value: 4126.to_string(),
                        }),
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "MeterValuesAlignedData".to_string(),
                            value: "Energy.Active.Import.Register, Energy.Reactive.Import.Register, Temperature, Voltage.L1, Voltage.L2, Voltage.L3".to_string(),
                        }),
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "MeterValueSampleInterval".to_string(),
                            // July 26 default: 60, seen 150 after an update
                            value: 150.to_string(),
                        }),
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "MeterValuesSampledData".to_string(),
                            value: "Current.Export, Current.Import, Current.Offered, Energy.Active.Export.Register, Energy.Active.Import.Register, Energy.Reactive.Export.Register, Energy.Reactive.Import.Register, Energy.Active.Export.Interval, Energy.Active.Import.Interval, Energy.Reactive.Export.Interval, Energy.Reactive.Import.Interval, Frequency, Power.Active.Export, Power.Active.Import, Power.Factor, Power.Offered, Power.Reactive.Export, Power.Reactive.Import, RPM, SoC, Temperature, Voltage".to_string(),
                        }),
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "CLOCK_ALIGNED_ADDITIONAL_DATA_INTERVAL".to_string(),
                            value: 3503.to_string(),
                        }),
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "METER_VALUES_ALIGNED_ADDITIONAL_DATA".to_string(),
                            value: "DPM.Voltage.L1,DPM.Voltage.L2,DPM.Voltage.L3, MID.Voltage.L1,MID.Voltage.L2,MID.Voltage.L3,MID.Energy.Active.Import.Register".to_string(),
                        }),
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "METER_VALUES_SAMPLED_ADDITIONAL_DATA".to_string(),
                            value: "DPM.Energy.Active.Import.Register,DPM.Power.Active.Import,MID.Energy.Active.Import.Register,MID.Power.Active.Import"
                                .to_string(),
                        }),
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "METER_VALUE_SAMPLE_ADDITIONAL_INTERVAL".to_string(),
                            value: 150.to_string(),
                        }),
                    ]
                }
                SetChargeSystemMetricsConfig => {
                    info!("<< setting Charge System metrics config");
                    vec![
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "ClockAlignedDataInterval".to_string(),
                            // these are not very informative (when EV is connected, we get the samples)
                            value: (2 * 60 * 60).to_string(),
                        }),
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "MeterValuesAlignedData".to_string(),
                            // Only L1 for my CP
                            value: "Energy.Active.Import.Register, Temperature, Voltage.L1"
                                .to_string(),
                        }),
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "MeterValueSampleInterval".to_string(),
                            value: (2 * 60 + 30).to_string(),
                        }),
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "MeterValuesSampledData".to_string(),
                            // CP doesn't return SoC & Voltage.L1 (also tried the default Voltage)
                            value:
                                "Energy.Active.Import.Register, Power.Active.Import, Temperature"
                                    .to_string(),
                        }),
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "CLOCK_ALIGNED_ADDITIONAL_DATA_INTERVAL".to_string(),
                            // these allow monitoring the house's mains, a by-product of Charge System
                            value: (15 * 60).to_string(),
                        }),
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "METER_VALUES_ALIGNED_ADDITIONAL_DATA".to_string(),
                            // Only L1 & no MID for my CP
                            value: "DPM.Power.Active.Import, DPM.Voltage.L1".to_string(),
                        }),
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "METER_VALUES_SAMPLED_ADDITIONAL_DATA".to_string(),
                            // No MID for my CP, not really interested in Active Import Energy
                            value: "DPM.Power.Active.Import, DPM.Voltage.L1".to_string(),
                        }),
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "METER_VALUE_SAMPLE_ADDITIONAL_INTERVAL".to_string(),
                            value: (2 * 60 + 30).to_string(),
                        }),
                    ]
                }
                SetServerAddress(address) => {
                    info!(address, "<< setting server");
                    vec![
                        Action::ChangeConfiguration(call::ChangeConfiguration {
                            key: "CS_URL".to_string(),
                            value: address,
                        }),
                        Action::SetChargingProfile(
                            schedule::SetChargingProfile::builder(
                                schedule::ChargingSchedule::new_blocking_active(),
                            )
                            .build(),
                        ),
                        Action::Reset(call::Reset {
                            reset_type: ResetType::Soft,
                        }),
                    ]
                }
                SetChargingSchedule(schedule) => {
                    info!("<< sending SetChargingProfile");
                    vec![Action::SetChargingProfile(
                        schedule::SetChargingProfile::builder(schedule).build(),
                    )]
                }
                StopTransaction => {
                    let transaction_id = evse.last_known_transaction_id();
                    info!(tid = transaction_id, "<< sending StopTransaction");
                    vec![Action::RemoteStopTransaction(call::RemoteStopTransaction {
                        transaction_id,
                    })]
                }
                // Local EVSE state updates, handled by the dispatcher — never
                // pushed on the command queue, so they should not reach here.
                SetInitialSoC(_) | SetChargingPlan(_) => {
                    unreachable!("local EVSE command must be handled by the dispatcher")
                }
            };

            for (sub_idx, action) in actions.into_iter().enumerate() {
                let call = Call::new(format!("{ts}-{idx}-{sub_idx}.charge-system"), action);
                match self
                    .call_response_tracker
                    .send_call(call)
                    .context("send_call")
                {
                    Ok(call) => res.push(call),
                    Err(err) => {
                        error!(%err, "skipping call due to error");
                    }
                }
            }
        }

        res
    }
}

#[derive(Debug)]
pub enum CommandToChargingPoint {
    ClearChargingProfile,
    GetConfiguration,
    Reboot,
    // Local EVSE state update: sets the BMS initial SoC, the same way the CLI
    // does. No OCPP call is involved.
    SetInitialSoC(f32),
    // Local EVSE state update: applies a charging plan to the BMS + DB and
    // queues the SetChargingProfile, the same way the CLI does. No OCPP call
    // is involved here either.
    SetChargingPlan(ChargingPlan),
    ResetDefaultMetricsConfig,
    SetChargingSchedule(ChargingSchedule),
    SetChargeSystemMetricsConfig,
    SetServerAddress(String),
    StopTransaction,
}

/// How long a web command may wait for room in the command queue before the
/// request fails fast instead of hanging: the queue is only drained while the
/// CP websocket is connected, so a full queue means the CP is disconnected (or
/// stalled) and the command would otherwise pend forever.
pub const CMD_SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Sender side of the command queue to the charging point, with a bounded
/// wait (see [`CMD_SEND_TIMEOUT`]) so callers fail fast when the dispatcher
/// isn't draining the queue.
#[derive(Debug, Clone)]
pub struct CommandSender(mpsc::Sender<CommandToChargingPoint>);

impl CommandSender {
    pub fn new(tx: mpsc::Sender<CommandToChargingPoint>) -> Self {
        Self(tx)
    }

    pub async fn send(
        &self,
        cmd: CommandToChargingPoint,
    ) -> Result<(), mpsc::error::SendTimeoutError<CommandToChargingPoint>> {
        self.0.send_timeout(cmd, CMD_SEND_TIMEOUT).await
    }

    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }
}
