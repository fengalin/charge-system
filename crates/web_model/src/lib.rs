//! Data model for the web/HTTP+SSE wire contract.
//!
//! **Only types pertinent to the web app itself are defined here**
//! (`ServerState`, `PlanRequest`, ring limits). Everything shared with the
//! server's other consumers — `Ts`, `MeterValueSelection`, the status /
//! event-log types, the whole scheduling/charging-plan model plus its
//! computation, and the notification stream itself (the SSE events of
//! `GET /api/stream` are `charge_system_common_model::notification::Notification`s) —
//! lives in `charge-system-common-model` and is used directly from there
//! (no re-exports).

use serde::{Deserialize, Serialize};

use charge_system_common_model::{AppliedChargingPlan, Bms, ChargeStatus, Ts};

/// Metric values kept in memory (a few days at the default ~150 s cadence).
pub const MAX_METER_VALUES: usize = 2048;
/// Status-change entries kept in the event log.
pub const MAX_EVENTS: usize = 32;

/// Full state returned by `GET /api/state`.
///
/// [frontend] `soc` is a *fraction* 0–1 (rendered `* 100` by the frontend).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)] // catch version skew between server and front end
pub struct ServerState {
    pub ts: Ts,
    pub bms: Bms,
    pub status: ChargeStatus,
    pub charging_plan: AppliedChargingPlan,
}

/// A status-change event, as kept in the server's / front end's event log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventLogEntry {
    pub ts: Ts,
    pub status: ChargeStatus,
}
