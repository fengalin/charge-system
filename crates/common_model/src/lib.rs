//! Common data model for the charge system.
//!
//! **Everything shared amongst multiple crates lives here: types AND logic.**
//! Shared, dependency-light types that are common to the server and to other
//! applications that consume its output — the WASM web front end *and* an
//! the server's unix socket (see [`notification`]), so the socket wire contract
//! ([`notification::Notification`] + friends) and the meter-value sample
//! ([`meter_value::MeterValueSelection`]) live here. The scheduling /
//! charging-plan data types ([`plan`]) are needed by both the server and the
//! web front end, so they live here too — `charge-system-web-model` holds only
//! what is pertinent to the web app itself.
//!
//! Intentionally OCPP-agnostic at the type level: the OCPP-specific conversions
//! are behind the `server` feature and are only compiled on the server — never in
//! the WASM front end nor on the UNIX-socket.

pub mod bms;
pub use bms::{Bms, SoC};

pub mod dpm_data;
pub use dpm_data::DpmSelection;

pub mod meter_value;
pub use meter_value::MeterValueSelection;

pub mod notification;
pub use notification::{ChargeStatus, MetricSource, Metrics, Notification, Ts};

pub mod plan;
pub use plan::{AppliedChargingPlan, ChargingPlan, PlanKind, PlanPreview};
