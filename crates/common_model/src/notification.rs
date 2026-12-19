//! Wire types for the unix socket notification channel
//!
//! These types are serialized to JSON and written to [`UNIX_SOCKET_PATH`] by
//! the server's `UnixSocketNotifier`.

use chrono::{DateTime, TimeDelta, Utc};

use crate::bms::Bms;
use crate::dpm_data::DpmSelection;
use crate::meter_value::MeterValueSelection;
use crate::plan::AppliedChargingPlan;

pub const UNIX_SOCKET_PATH: &str = "/run/charge_system/socket";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum Notification {
    BmsUpdate {
        ts: Ts,
        bms: Bms,
    },
    Status {
        ts: Ts,
        status: ChargeStatus,
    },
    Connection {
        ts: Ts,
        state: ChargeSystemConnectionState,
    },
    Metrics(Metrics),
    /// A plan was applied on the EVSE (including the plan-less `Unlimited` and
    /// the default post-session `Blocking`, both with no periods): the
    /// requested plan + the schedule it computed.
    ChargingPlan(AppliedChargingPlan),
}

impl Notification {
    /// The SSE event name for this notification (the web server's
    /// `/api/stream` emits `Notification`s directly under these names).
    pub fn name(&self) -> &str {
        match self {
            Notification::BmsUpdate { .. } => "bms_update",
            Notification::Status { .. } => "status",
            Notification::Connection { .. } => "connection",
            Notification::Metrics(_) => "metrics",
            Notification::ChargingPlan(_) => "charging_plan",
        }
    }

    /// JSON encoding of this notification, for the SSE `data:` field (SSE
    /// payloads are text, so it is serialized straight to a JSON string).
    pub fn to_sse_data(&self) -> String {
        // Infallible for these shapes; never panic per event per connection —
        // a failure would only mean a broken SSE frame, which the client
        // reports and skips.
        serde_json::to_string(self).unwrap_or_else(|_| String::from("null"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ChargeStatus {
    Available,
    Preparing,
    Charging,
    SuspendedEvse,
    SoCTargetReached,
    SuspendedEv,
    StoppedByUser,
    Finishing,
    Unknown,
    Error,
}

impl ChargeStatus {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            ChargeStatus::Preparing | ChargeStatus::Charging | ChargeStatus::SuspendedEvse
        )
    }
}

#[derive(Debug, Copy, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ChargeSystemConnectionState {
    Heartbeat,
    MissedHeartbeat,
    ServerDisconnected,
    Error,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum Metrics {
    MeterValues(MeterValueSelection),
    DpmData(DpmSelection),
}

impl From<MeterValueSelection> for Notification {
    fn from(mv: MeterValueSelection) -> Self {
        Self::Metrics(Metrics::MeterValues(mv))
    }
}

impl From<DpmSelection> for Notification {
    fn from(dpm: DpmSelection) -> Self {
        Self::Metrics(Metrics::DpmData(dpm))
    }
}

/// The origin of a metric sample
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum MetricSource {
    MeterValues,
    DpmData,
}

impl Metrics {
    pub fn ts(&self) -> Ts {
        match self {
            Metrics::MeterValues(mv) => mv.ts,
            Metrics::DpmData(dpm) => dpm.ts,
        }
    }

    pub fn source(&self) -> MetricSource {
        match self {
            Metrics::MeterValues(_) => MetricSource::MeterValues,
            Metrics::DpmData(_) => MetricSource::DpmData,
        }
    }

    pub fn energy(&self) -> Option<u64> {
        match self {
            Metrics::MeterValues(mv) => mv.energy,
            Metrics::DpmData(_) => None,
        }
    }
}

/// A timestamp on the wire, as **milliseconds since the Unix epoch**.
///
/// We store/serialize epoch millis (not ISO-8601 strings) for two reasons:
///   1. it is the only time representation that can cross the `wasm-bindgen`
///      boundary (chrono types cannot), so the Rust frontend shares this exact
///      type with the server;
///   2. it is far smaller on the wire than an ISO string, which matters for the
///      per-sample SSE stream and the unix-socket notification stream.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
pub struct Ts(pub i64);

impl Ts {
    pub const fn from_utc(ts: DateTime<Utc>) -> Self {
        Self(ts.timestamp_millis())
    }

    pub fn to_utc(self) -> DateTime<Utc> {
        // Values read from the wire are untrusted: clamp out-of-range millis
        // to chrono's representable range instead of panicking (a corrupt
        // payload used to kill the process via `expect`).
        DateTime::from_timestamp_millis(self.0.clamp(
            DateTime::<Utc>::MIN_UTC.timestamp_millis(),
            DateTime::<Utc>::MAX_UTC.timestamp_millis(),
        ))
        .expect("clamped value is representable")
    }

    /// Returns the current wall-clock time at the wire type's millisecond precision
    pub fn now() -> Self {
        Self(Utc::now().timestamp_millis())
    }
}

impl From<DateTime<Utc>> for Ts {
    fn from(ts: DateTime<Utc>) -> Self {
        Self::from_utc(ts)
    }
}

impl From<Ts> for DateTime<Utc> {
    fn from(ts: Ts) -> Self {
        ts.to_utc()
    }
}

impl std::ops::Add<TimeDelta> for Ts {
    type Output = Ts;
    fn add(self, rhs: TimeDelta) -> Self::Output {
        // Saturate instead of wrapping on overflow.
        Ts(self.0.saturating_add(rhs.num_milliseconds()))
    }
}

impl std::ops::Sub for Ts {
    type Output = TimeDelta;
    fn sub(self, rhs: Ts) -> Self::Output {
        TimeDelta::milliseconds(self.0 - rhs.0)
    }
}
