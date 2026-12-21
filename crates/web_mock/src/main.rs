//! UI development harness for the WASM front end.
//!
//! Serves the front-end-facing HTTP surface (JSON REST + SSE) using the SAME
//! shared types (`charge-system-web-model` / `charge-system-common-model`)
//! and JSON wire format as the server's webserver, plus the repository's `static/`.
//!
//! **This is NOT a behavioral replica of the server.** It bypasses OCPP, the
//! dispatcher, the command queue, and the EVSE entirely. Use `client_simu` +
//! the real server for integration testing. NOT part of the shipped server.
//!
//! ## Control endpoints (`/__control/*`)
//!
//! Runtime control for UI iteration:
//! - `POST /__control/status/<Status>` — set charge status (any `ChargeStatus` variant)
//! - `POST /__control/plan` — apply a plan (JSON body: `ChargingPlan`)
//! - `POST /__control/soc/<f32>` — set current SoC (fraction 0–1)
//! - `POST /__control/disconnect` — broadcast Connection::ServerDisconnected (simulate CP loss)
//! - `POST /__control/scenario/<name>` — switch synthetic driver scenario
//! - `POST /__control/manual` — toggle manual mode (pause/resume synthetic driver)
//! - `POST /__control/chaos/<probability>` — set chaos mode (0.0–1.0, random 503s)
//! - `POST /__control/other_load/<watts>` — set the other-loads baseline (W,
//!   default 320 — deliberately unlike `AVG_STATIC_LOSS` (400) so the two
//!   components of the mains−CP gap stay distinguishable in the data)
//! - `GET  /__control/state` — current mock state (for debugging)
//!
//! ## Metrics
//!
//! Every meter value is paired with a `DpmData` sample (same timestamp and
//! cadence), built from the *true* CP state rather than the (possibly
//! gapped) meter report. The MV report carries the energy imported into
//! the EV (~7 kW when charging); the CP draws that plus its static loss
//! (`bms::AVG_STATIC_LOSS`), and the mains counter sees the CP's draw + the
//! other loads — never less than the CP's. Mains voltage is the supply
//! voltage at the counter, never less than the CP's after the feeder drop
//! (the CP sits ~12 m from the mains counter). The `idle` scenario emits
//! mains-only samples (other loads, no CP series).
//!
//! ## Scenarios
//!
//! - `loop` (default): repeating Available → Preparing → Charging → SuspendedEv
//!   with realistic high-SoC charging taper (slows above 95%)
//! - `idle`: stays Available with a Blocking plan, no session
//! - `error`: stays in Error status
//! - `deadline`: Available with a Deadline plan scheduled for later today
//! - `disconnected`: alternates SSE connect/disconnect every 10 s
//!
//! CLI: `cargo run -- [port] [--scenario <name>] [--no-wait]`
//!
//! History is seeded at startup. The scenario waits for the first SSE client
//! by default, then keeps running across client disconnects. `--no-wait`
//! starts the scenario immediately for headless tests.
//!
//! Listens on `0.0.0.0:<port>` (default 9180) so a phone on the LAN can
//! reach the UI — dev-only tool, the /__control endpoints are open to the
//! network too.
//!
//! `POST /api/cp/reboot` resets session state (BMS, plan, status).
//! `POST /api/cp/set_metrics_config` selects the dense synthetic cadence.
//! `POST /api/cp/reset_metrics_config` selects the sparse synthetic cadence.
//! `POST /api/cp/get_configuration` logs the current synthetic cadence.

use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration as StdDuration;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use charge_system_common_model::PlanPreview;
use chrono::{DateTime, Duration, Utc};
use futures::stream;
use serde::Deserialize;
use tokio::sync::{Mutex, Notify, broadcast};
use tower_http::ServiceExt;
use tower_http::services::ServeDir;
use tracing::{debug, info, warn};
use tracing_subscriber::{filter::LevelFilter, prelude::*};

use charge_system_common_model::{
    AppliedChargingPlan, Bms, ChargeStatus, ChargingPlan, DpmSelection, MeterValueSelection,
    MetricSource, Metrics, Notification, SoC, Ts, bms,
};
use charge_system_web_model::{EventLogEntry, MAX_EVENTS, MAX_METRICS, ServerState};

const STATIC_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../static");
const BROADCAST_CAPACITY: usize = 512;
const DENSE_SAMPLE_INTERVAL_SECS: u64 = 150;
const SPARSE_SAMPLE_INTERVAL_SECS: u64 = 4126;

// ---------------------------------------------------------------------
// Scenario selection
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Scenario {
    /// Repeating Available → Preparing → Charging → SuspendedEv loop.
    #[default]
    Loop,
    /// Stays Available with Blocking plan, no session activity.
    Idle,
    /// Stays in Error status.
    Error,
    /// Available with a Deadline plan scheduled for later today.
    Deadline,
    /// Alternates SSE connect/disconnect every 10 s.
    Disconnected,
}

impl FromStr for Scenario {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "loop" => Ok(Self::Loop),
            "idle" => Ok(Self::Idle),
            "error" => Ok(Self::Error),
            "deadline" => Ok(Self::Deadline),
            "disconnected" => Ok(Self::Disconnected),
            other => Err(format!(
                "unknown scenario '{other}', expected: loop|idle|error|deadline|disconnected"
            )),
        }
    }
}

impl std::fmt::Display for Scenario {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Loop => "loop",
            Self::Idle => "idle",
            Self::Error => "error",
            Self::Deadline => "deadline",
            Self::Disconnected => "disconnected",
        })
    }
}

// ---------------------------------------------------------------------
// World (simplified in-memory state for synthetic data)
// ---------------------------------------------------------------------

struct World {
    bms: Bms,
    last_ts: DateTime<Utc>,
    charging_plan: AppliedChargingPlan,
    initial_soc: Option<f32>,
    /// Cumulative CP meter register (Wh), carried across sessions and
    /// reboots — a real register never decreases. Session BMS copies are
    /// built from it so the energy chart never shows an impossible cliff.
    register: u64,
    /// Metric samples, sorted by `(ts, source)` like the real server's world.
    metrics: BTreeMap<(Ts, MetricSource), Metrics>,
    events: VecDeque<EventLogEntry>,
    scenario: Scenario,
    /// When set, the synthetic driver is paused (manual control mode).
    manual: bool,
    /// Sample cadence for the synthetic driver (seconds between meter values).
    sample_interval_secs: u64,
    /// Other-loads baseline (W) added to every mains sample's power.
    other_load_w: u32,
    /// Chaos mode: probability (0.0–1.0) of returning a 503 on API calls.
    chaos_probability: f32,
}

impl World {
    fn status(&self) -> ChargeStatus {
        self.events
            .back()
            .map(|e| e.status)
            .unwrap_or(ChargeStatus::Available)
    }

    fn server_state(&self) -> ServerState {
        ServerState {
            bms: self.bms.clone(),
            ts: Ts::from_utc(self.last_ts),
            status: self.status(),
            charging_plan: self.charging_plan.clone(),
        }
    }

    fn observe_ts(&mut self, ts: Ts) {
        let ts = ts.to_utc();
        if ts > self.last_ts {
            self.last_ts = ts;
        }
    }

    fn metrics_range(&self, from: Ts, to: Ts) -> Vec<Metrics> {
        if from > to {
            return Vec::new();
        }
        self.metrics
            .range((from, MetricSource::MeterValues)..=(to, MetricSource::DpmData))
            .map(|(_, m)| m.clone())
            .collect()
    }

    fn push_metric(&mut self, m: Metrics) {
        let ts = m.ts();
        self.metrics.insert((ts, m.source()), m);
        while self.metrics.len() > MAX_METRICS {
            self.metrics.pop_first();
        }
        self.observe_ts(ts);
    }

    fn push_event(&mut self, e: EventLogEntry) {
        self.events.push_back(e);
        self.events.retain_back(MAX_EVENTS);
    }

    /// Set the charge status: push an event log entry + broadcast.
    fn set_status(&mut self, status: ChargeStatus, tx: &broadcast::Sender<Notification>) {
        let ts = Ts::now();
        self.push_event(EventLogEntry { ts, status });
        self.observe_ts(ts);
        let _ = tx.send(Notification::Status { ts, status });
        debug!(?status, "status set");
    }

    /// Builds a mains sample from the true CP draw.
    ///
    /// The other-load baseline keeps mains power above the CP draw. Mains voltage
    /// is the supply voltage before the CP feeder drop.
    fn mains_sample(&self, ts: Ts, cp_draw_w: u32) -> DpmSelection {
        DpmSelection {
            ts,
            power: Some(cp_draw_w + self.other_load_w),
            voltage: Some(MAINS_V),
        }
    }

    /// Applies a plan and computes its schedule.
    ///
    /// Invalid target or power-limit values return an error. Computation failure
    /// installs Blocking without clearing the target.
    fn apply_plan(&mut self, plan: ChargingPlan) -> Result<AppliedChargingPlan, String> {
        use ChargingPlan::*;

        match &plan {
            Blocking | Unlimited => {
                let applied = AppliedChargingPlan {
                    plan,
                    periods: vec![],
                };
                self.charging_plan = applied.clone();
                self.bms.target_soc = plan.target_soc();
                Ok(applied)
            }
            Deadline {
                target_soc,
                power_limit,
                ..
            }
            | Asap {
                target_soc,
                power_limit,
            } => {
                if !(0.0..=1.0).contains(target_soc) {
                    return Err("target_soc must be in (0, 1]".to_string());
                }
                if *power_limit <= bms::AVG_STATIC_LOSS {
                    return Err(format!(
                        "power limit must exceed the {} W static loss",
                        bms::AVG_STATIC_LOSS
                    ));
                }

                self.bms.target_soc = plan.target_soc();

                match PlanPreview::try_from(&plan, Utc::now(), &self.bms) {
                    Ok(Some(preview)) => {
                        let applied = AppliedChargingPlan {
                            plan,
                            periods: preview.periods,
                        };
                        self.charging_plan = applied.clone();
                        Ok(applied)
                    }
                    Ok(None) => {
                        // The target is already reached, so no schedule is needed.
                        let applied = AppliedChargingPlan {
                            plan,
                            periods: vec![],
                        };
                        self.charging_plan = applied.clone();
                        Ok(applied)
                    }
                    Err(e) => {
                        warn!(%e, "plan computation failed, falling back to Blocking (target_soc preserved)");
                        let applied = AppliedChargingPlan {
                            plan: ChargingPlan::Blocking,
                            periods: vec![],
                        };
                        self.charging_plan = applied.clone();
                        Ok(applied)
                    }
                }
            }
        }
    }

    /// Seeds 24 hours of synthetic metric history.
    ///
    /// Retention keeps the newest entries when the ring overflows.
    fn seed_history(&mut self) {
        let now = Utc::now();
        let mut soc = 0.10_f32;
        let start = now - Duration::hours(24);
        let mut t = start;
        let mut i = 0u64;
        // Derive each register value from the same SoC ramp used for the final BMS
        // so the seeded samples and BMS agree.
        let initial_energy = 5_000u64;
        let mut last_energy = initial_energy;
        while t < now {
            let charging = t > now - Duration::hours(3);
            // Build mains from the true CP draw rather than the gapped MV report.
            let ev_import = if charging { 7_000u32 } else { 0 };
            let cp_draw = cp_draw_w(ev_import);
            if charging {
                soc = (soc + 0.0001).min(0.90);
            }
            last_energy = initial_energy
                + ((soc - 0.10).clamp(0.0, 1.0) * bms::DEFAULT_CAPACITY as f32) as u64;
            let ts = Ts::from_utc(t);
            let mv = MeterValueSelection {
                ts,
                energy: (i % 7 != 3).then_some(last_energy),
                // Report zero power while idle rather than omitting the sample.
                power: (i % 5 != 1).then_some(ev_import),
                voltage: (!i.is_multiple_of(3)).then_some(cp_voltage_v(cp_draw)),
                temperature: (i % 9 != 4).then_some(25),
            };
            let dpm = self.mains_sample(ts, cp_draw);
            self.push_metric(Metrics::MeterValues(mv));
            self.push_metric(Metrics::DpmData(dpm));
            t += Duration::seconds(10);
            i += 1;
        }
        // Finish at the same register value as the last seeded sample.
        self.bms.update_energy(initial_energy);
        self.bms.update_initial_soc(0.10);
        let _ = self.bms.sync_current_soc(SoC::new_absolute(soc));
        debug_assert_eq!(self.bms.current_energy(), Some(last_energy));
        // The cumulative register carries into the live sessions.
        self.register = last_energy;
        self.push_event(EventLogEntry {
            ts: Ts::from_utc(now - Duration::hours(24)),
            status: ChargeStatus::Available,
        });
        debug!("seeded synthetic history");
    }
}

// ---------------------------------------------------------------------
// State
// ---------------------------------------------------------------------

struct ScenarioStart {
    started: AtomicBool,
    connection: Notify,
}

impl ScenarioStart {
    fn new(wait_for_client: bool) -> Self {
        Self {
            started: AtomicBool::new(!wait_for_client),
            connection: Notify::new(),
        }
    }

    /// Waits for the first SSE client when required.
    ///
    /// Returns immediately once started or in `--no-wait` mode.
    async fn wait(&self) {
        if self.started.load(Ordering::Acquire) {
            return;
        }
        info!("waiting for the first SSE client before starting the scenario");
        while !self.started.load(Ordering::Acquire) {
            self.connection.notified().await;
        }
    }

    /// Releases the scenario start on the first SSE connection.
    fn client_connected(&self) {
        if !self.started.swap(true, Ordering::AcqRel) {
            info!("first SSE client connected, releasing the scenario start");
            self.connection.notify_one();
        }
    }
}

#[derive(Clone)]
struct AppState {
    world: Arc<Mutex<World>>,
    front_end_tx: broadcast::Sender<Notification>,
    scenario_start: Arc<ScenarioStart>,
}

impl AppState {
    /// Returns a simulated 503 when the chaos roll succeeds.
    async fn chaos_check(&self) -> Option<Response> {
        let probability = {
            let w = self.world.lock().await;
            w.chaos_probability
        };
        if probability <= 0.0 {
            return None;
        }
        // Timestamp-based pseudo-randomness is sufficient for exercising error paths.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let roll = (nanos % 1000) as f32 / 1000.0;
        if roll < probability {
            warn!(probability, roll, "chaos: returning 503");
            Some(
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({ "error": "chaos mode: simulated failure" })),
                )
                    .into_response(),
            )
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------
// JSON helpers (same wire format as the server)
// ---------------------------------------------------------------------

fn json<T: serde::Serialize>(value: &T) -> Response {
    let bytes = serde_json::to_vec(value).expect("wire type serializes infallibly");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(bytes))
        .unwrap()
}

struct JsonBody<T>(T);

impl<S, T> axum::extract::FromRequest<S> for JsonBody<T>
where
    T: for<'de> serde::Deserialize<'de>,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(
        req: axum::http::Request<Body>,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let bytes = axum::body::to_bytes(req.into_body(), 64 * 1024)
            .await
            .map_err(|e| bad_request(format!("reading body: {e}")))?;
        let value = serde_json::from_slice::<T>(&bytes)
            .map_err(|e| bad_request(format!("json decode: {e}")))?;
        Ok(JsonBody(value))
    }
}

fn bad_request(msg: impl ToString) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": msg.to_string() })),
    )
        .into_response()
}

fn ok_json() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "ok": true }))
}

#[derive(Deserialize)]
struct MetricsQuery {
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct EventsQuery {
    #[allow(dead_code)]
    from: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct SetInitSoc {
    soc: f32,
}

// ---------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------

fn router(st: AppState) -> Router {
    Router::new()
        // Front-end-facing API (same surface as the real server)
        .route("/api/state", get(get_state))
        .route("/api/metrics", get(get_metrics))
        .route("/api/events", get(get_events))
        .route("/api/plans/apply", post(apply_plan))
        .route("/api/plans/stop", post(stop_plan))
        .route("/api/session/stop", post(stop_session))
        .route("/api/cp/set_metrics_config", post(set_metrics_config))
        .route("/api/cp/reset_metrics_config", post(reset_metrics_config))
        .route("/api/cp/get_configuration", post(get_configuration))
        .route("/api/cp/reboot", post(cp_reboot))
        .route("/api/bms/init_soc", post(set_init_soc))
        .route("/api/stream", get(stream))
        // Control endpoints for UI iteration (NOT part of the real server)
        .route("/__control/status/{status}", post(control_set_status))
        .route("/__control/plan", post(control_set_plan))
        .route("/__control/soc/{soc}", post(control_set_soc))
        .route("/__control/disconnect", post(control_disconnect))
        .route("/__control/scenario/{name}", post(control_set_scenario))
        .route("/__control/state", get(control_get_state))
        .route("/__control/manual", post(control_set_manual))
        .route("/__control/chaos/{probability}", post(control_set_chaos))
        .route(
            "/__control/other_load/{watts}",
            post(control_set_other_load),
        )
        // Static files
        .fallback_service(ServeDir::new(STATIC_DIR).override_response_header(
            http::header::CACHE_CONTROL,
            http::HeaderValue::from_static("no-cache"),
        ))
        .with_state(st)
}

// ---------------------------------------------------------------------
// Front-end API handlers
// ---------------------------------------------------------------------

async fn get_state(State(st): State<AppState>) -> Response {
    if let Some(err) = st.chaos_check().await {
        return err;
    }
    json(&st.world.lock().await.server_state())
}

async fn get_metrics(State(st): State<AppState>, Query(q): Query<MetricsQuery>) -> Response {
    if let Some(err) = st.chaos_check().await {
        return err;
    }
    let w = st.world.lock().await;
    let from = q.from.unwrap_or(w.last_ts - Duration::hours(1));
    let to = q.to.unwrap_or(w.last_ts);
    // Clamp the window to 24 h so a client can't request the full ring at once.
    let from = from.max(to - Duration::hours(24));
    let (from, to) = (Ts::from_utc(from), Ts::from_utc(to));
    json(&w.metrics_range(from, to))
}

async fn get_events(State(st): State<AppState>, Query(_q): Query<EventsQuery>) -> Response {
    if let Some(err) = st.chaos_check().await {
        return err;
    }
    let w = st.world.lock().await;
    let events: Vec<EventLogEntry> = w.events.iter().cloned().collect();
    json(&events)
}

#[allow(clippy::result_large_err)]
async fn apply_plan(
    State(st): State<AppState>,
    JsonBody(plan): JsonBody<ChargingPlan>,
) -> Result<Json<serde_json::Value>, Response> {
    if let Some(err) = st.chaos_check().await {
        return Err(err);
    }
    info!(%plan, "apply_plan");
    let applied = st
        .world
        .lock()
        .await
        .apply_plan(plan)
        .map_err(bad_request)?;
    let _ = st.front_end_tx.send(Notification::ChargingPlan(applied));
    Ok(ok_json())
}

async fn stop_plan(State(st): State<AppState>) -> Result<Json<serde_json::Value>, Response> {
    if let Some(err) = st.chaos_check().await {
        return Err(err);
    }
    info!("stop_plan");
    let applied = AppliedChargingPlan {
        plan: ChargingPlan::Blocking,
        periods: vec![],
    };
    let mut w = st.world.lock().await;
    w.charging_plan = applied.clone();
    w.bms.target_soc = None;
    drop(w);
    let _ = st.front_end_tx.send(Notification::ChargingPlan(applied));
    Ok(ok_json())
}

async fn stop_session(State(st): State<AppState>) -> Result<Json<serde_json::Value>, Response> {
    if let Some(err) = st.chaos_check().await {
        return Err(err);
    }
    info!("stop_session");
    let mut w = st.world.lock().await;
    w.set_status(ChargeStatus::Available, &st.front_end_tx);
    Ok(ok_json())
}

async fn set_metrics_config(State(st): State<AppState>) -> Json<serde_json::Value> {
    info!("set_metrics_config");
    st.world.lock().await.sample_interval_secs = DENSE_SAMPLE_INTERVAL_SECS;
    ok_json()
}

async fn reset_metrics_config(State(st): State<AppState>) -> Json<serde_json::Value> {
    info!("reset_metrics_config");
    st.world.lock().await.sample_interval_secs = SPARSE_SAMPLE_INTERVAL_SECS;
    ok_json()
}

async fn get_configuration(State(st): State<AppState>) -> Json<serde_json::Value> {
    let w = st.world.lock().await;
    info!(
        sample_interval_secs = w.sample_interval_secs,
        "get_configuration"
    );
    ok_json()
}

async fn cp_reboot(State(st): State<AppState>) -> Json<serde_json::Value> {
    info!("cp_reboot: resetting world state");
    let mut w = st.world.lock().await;
    // Simulate a CP reboot: clear session state, keep history.
    w.bms = Bms::builder(bms::DEFAULT_CAPACITY).build();
    w.charging_plan = AppliedChargingPlan {
        plan: ChargingPlan::Blocking,
        periods: vec![],
    };
    w.initial_soc = None;
    // The cumulative register survives a reboot, like a real CP's.
    w.set_status(ChargeStatus::Unknown, &st.front_end_tx);
    let _ = st.front_end_tx.send(Notification::BmsUpdate {
        ts: Ts::now(),
        bms: w.bms.clone(),
    });
    let _ = st
        .front_end_tx
        .send(Notification::ChargingPlan(w.charging_plan.clone()));
    ok_json()
}

#[allow(clippy::result_large_err)]
async fn set_init_soc(
    State(st): State<AppState>,
    JsonBody(req): JsonBody<SetInitSoc>,
) -> Result<Json<serde_json::Value>, Response> {
    if !(0.0..=1.0).contains(&req.soc) {
        return Err(bad_request("soc must be in [0, 1]"));
    }
    info!(soc = req.soc, "set_init_soc");
    let mut w = st.world.lock().await;
    w.initial_soc = Some(req.soc);
    // Mirror the real EVSE (`Evse::set_initial_soc`): correct the initial SoC
    // only — the current SoC re-derives from the energies and the cumulative
    // meter register is untouched. (The old code re-wrote `current_energy`
    // from register-minus-initial, which read as a decreasing register and
    // logged "inconsistent energy update".)
    w.bms.update_initial_soc(req.soc);
    let bms = w.bms.clone();
    let ts = Ts::now();
    drop(w);
    let _ = st.front_end_tx.send(Notification::BmsUpdate { ts, bms });
    Ok(ok_json())
}

async fn stream(State(st): State<AppState>) -> impl IntoResponse {
    let rx = st.front_end_tx.subscribe();
    st.scenario_start.client_connected();
    debug!("SSE client connected");
    let s = stream::unfold(rx, |mut rx| async move {
        match rx.recv().await {
            Ok(ev) => {
                let event = Event::default().event(ev.name()).data(ev.to_sse_data());
                Some((Ok::<Event, Infallible>(event), rx))
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                warn!(skipped = n, "SSE subscriber lagged, sending resync");
                Some((Ok(Event::default().event("resync").data("resync")), rx))
            }
            Err(broadcast::error::RecvError::Closed) => None,
        }
    });
    Sse::new(s).keep_alive(KeepAlive::default())
}

// ---------------------------------------------------------------------
// Control endpoint handlers (NOT part of the real server API)
// ---------------------------------------------------------------------

/// `POST /__control/status/{status}` — set the charge status directly.
/// Puts the mock in manual mode (pauses the synthetic driver).
async fn control_set_status(
    State(st): State<AppState>,
    Path(status): Path<String>,
) -> Result<Json<serde_json::Value>, Response> {
    let status = parse_charge_status(&status)
        .ok_or_else(|| bad_request(format!("unknown status '{status}'")))?;
    info!(?status, "control: set status");
    let mut w = st.world.lock().await;
    w.manual = true;
    w.set_status(status, &st.front_end_tx);
    Ok(ok_json())
}

/// `POST /__control/plan` — apply a plan directly (JSON body: `ChargingPlan`).
async fn control_set_plan(
    State(st): State<AppState>,
    JsonBody(plan): JsonBody<ChargingPlan>,
) -> Result<Json<serde_json::Value>, Response> {
    info!(%plan, "control: set plan");
    let mut w = st.world.lock().await;
    w.manual = true;
    let applied = w.apply_plan(plan).map_err(bad_request)?;
    drop(w);
    let _ = st.front_end_tx.send(Notification::ChargingPlan(applied));
    Ok(ok_json())
}

/// `POST /__control/soc/{soc}` — set the current SoC (fraction 0–1).
async fn control_set_soc(
    State(st): State<AppState>,
    Path(soc): Path<f32>,
) -> Result<Json<serde_json::Value>, Response> {
    if !(0.0..=1.0).contains(&soc) {
        return Err(bad_request("soc must be in [0, 1]"));
    }
    info!(soc, "control: set SoC");
    let mut w = st.world.lock().await;
    w.manual = true;
    // Ensure BMS is initialized so an absolute SoC can be set:
    // sync_current_soc needs both initial_energy and initial_soc.
    if w.bms.initial_energy().is_none() {
        w.bms.update_energy(0);
    }
    if w.bms.initial_soc().is_none() {
        w.bms.update_initial_soc(0.0);
    }
    w.bms
        .sync_current_soc(SoC::new_absolute(soc).round_per_1000())
        .map_err(|e| bad_request(format!("sync_current_soc: {e}")))?;
    let bms = w.bms.clone();
    let ts = Ts::now();
    w.observe_ts(ts);
    drop(w);
    let _ = st.front_end_tx.send(Notification::BmsUpdate { ts, bms });
    Ok(ok_json())
}

/// `POST /__control/disconnect` — broadcast a Connection::Error to simulate CP loss.
async fn control_disconnect(State(st): State<AppState>) -> Json<serde_json::Value> {
    info!("control: disconnect");
    use charge_system_common_model::notification::ChargeSystemConnectionState;
    let _ = st.front_end_tx.send(Notification::Connection {
        ts: Ts::now(),
        state: ChargeSystemConnectionState::ServerDisconnected,
    });
    ok_json()
}

/// `POST /__control/scenario/{name}` — switch the synthetic driver scenario.
async fn control_set_scenario(
    State(st): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, Response> {
    let scenario = Scenario::from_str(&name).map_err(bad_request)?;
    info!(%scenario, "control: set scenario");
    let mut w = st.world.lock().await;
    w.scenario = scenario;
    w.manual = false; // resume automatic driver
    Ok(ok_json())
}

/// `POST /__control/manual` — toggle manual mode (pause/resume synthetic driver).
async fn control_set_manual(State(st): State<AppState>) -> Json<serde_json::Value> {
    let mut w = st.world.lock().await;
    w.manual = !w.manual;
    info!(manual = w.manual, "control: manual mode toggled");
    ok_json()
}

/// `POST /__control/chaos/{probability}` — set chaos mode probability (0.0–1.0).
/// When > 0, API endpoints randomly return 503 Service Unavailable.
async fn control_set_chaos(
    State(st): State<AppState>,
    Path(probability): Path<f32>,
) -> Result<Json<serde_json::Value>, Response> {
    if !(0.0..=1.0).contains(&probability) {
        return Err(bad_request("probability must be in [0.0, 1.0]"));
    }
    info!(probability, "control: set chaos probability");
    let mut w = st.world.lock().await;
    w.chaos_probability = probability;
    Ok(ok_json())
}

/// `POST /__control/other_load/{watts}` — set the other-loads baseline
/// (W) added to every mains sample's power. Does not pause the driver.
async fn control_set_other_load(
    State(st): State<AppState>,
    Path(watts): Path<u32>,
) -> Result<Json<serde_json::Value>, Response> {
    if watts > 50_000 {
        return Err(bad_request("other loads must be in [0, 50000] W"));
    }
    info!(watts, "control: set other loads");
    let mut w = st.world.lock().await;
    w.other_load_w = watts;
    Ok(ok_json())
}

/// `GET /__control/state` — current mock state for debugging.
async fn control_get_state(State(st): State<AppState>) -> Response {
    let w = st.world.lock().await;
    json(&serde_json::json!({
        "scenario": w.scenario.to_string(),
        "manual": w.manual,
        "status": format!("{:?}", w.status()),
        "soc": w.bms.current_soc().inner(),
        "target_soc": w.bms.target_soc,
        "plan": format!("{:?}", w.charging_plan.plan.kind()),
        "metrics_count": w.metrics.len(),
        "events_count": w.events.len(),
        "sample_interval_secs": w.sample_interval_secs,
        "other_load_w": w.other_load_w,
        "chaos_probability": w.chaos_probability,
    }))
}

// ---------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------

/// Supply voltage at the mains counter. The CP sits ~12 m away on a
/// feeder line, so its voltage is always this minus the drop under load.
const MAINS_V: u16 = 234;

/// What the CP draws for a given EV import: the import plus the CP's own
/// static loss (electronics, contactor — `bms::AVG_STATIC_LOSS`, the same
/// constant the plan math uses). Zero when not charging. The MV report
/// carries the EV import, not this draw.
fn cp_draw_w(ev_import_w: u32) -> u32 {
    ev_import_w
        + if ev_import_w > 0 {
            bms::AVG_STATIC_LOSS
        } else {
            0
        }
}

/// The CP's voltage: the mains voltage minus the feeder drop, which grows
/// with the CP's draw (simplified: a few volts under load, ~1 V otherwise).
/// Always <= the mains counter's reading.
fn cp_voltage_v(cp_draw_w: u32) -> u16 {
    MAINS_V - if cp_draw_w > 0 { 4 } else { 1 }
}

/// Compute the SoC increment for one sample, with a realistic charging taper.
///
/// Mirrors the high-SoC slowdown from `ChargingPlan::duration_s` (common_model):
/// full speed until 95%, then quadratically decreasing increments toward 100%.
/// At 7 kW AC the taper is gentle and late — this is a simplification for UI
/// testing, not an empirical model.
fn soc_increment(current_soc: f32) -> f32 {
    const BASE_INCREMENT: f32 = 0.005;
    const TAPER_THRESHOLD: f32 = 0.95;
    if current_soc < TAPER_THRESHOLD {
        return BASE_INCREMENT;
    }
    // Quadratic taper: at 95% full speed, at 100% zero increment.
    let progress = (current_soc - TAPER_THRESHOLD) / (1.0 - TAPER_THRESHOLD);
    BASE_INCREMENT * (1.0 - progress * progress).max(0.0)
}

fn parse_charge_status(s: &str) -> Option<ChargeStatus> {
    match s {
        "Available" => Some(ChargeStatus::Available),
        "Preparing" => Some(ChargeStatus::Preparing),
        "Charging" => Some(ChargeStatus::Charging),
        "SuspendedEvse" => Some(ChargeStatus::SuspendedEvse),
        "SoCTargetReached" => Some(ChargeStatus::SoCTargetReached),
        "SuspendedEv" => Some(ChargeStatus::SuspendedEv),
        "StoppedByUser" => Some(ChargeStatus::StoppedByUser),
        "Finishing" => Some(ChargeStatus::Finishing),
        "Unknown" => Some(ChargeStatus::Unknown),
        "Error" => Some(ChargeStatus::Error),
        _ => None,
    }
}

// ---------------------------------------------------------------------
// Synthetic session driver
// ---------------------------------------------------------------------

impl AppState {
    /// Runs the selected scenario loop.
    async fn drive(self) {
        {
            let mut w = self.world.lock().await;
            w.seed_history();
        }
        self.scenario_start.wait().await;

        loop {
            let (scenario, manual) = {
                let w = self.world.lock().await;
                (w.scenario, w.manual)
            };

            if manual {
                debug!("manual mode, driver paused");
                sleep(StdDuration::from_secs(1)).await;
                continue;
            }

            match scenario {
                Scenario::Loop => self.drive_loop().await,
                Scenario::Idle => self.drive_idle().await,
                Scenario::Error => self.drive_error().await,
                Scenario::Deadline => self.drive_deadline().await,
                Scenario::Disconnected => self.drive_disconnected().await,
            }
        }
    }

    /// Runs the repeating charging-session loop.
    async fn drive_loop(&self) {
        let tx = &self.front_end_tx;
        let world = &self.world;
        let ts = Ts::now();

        {
            let mut w = world.lock().await;
            if w.manual {
                return;
            }
            let applied = AppliedChargingPlan {
                plan: ChargingPlan::Blocking,
                periods: vec![],
            };
            w.charging_plan = applied.clone();
            w.set_status(ChargeStatus::Available, tx);
            let _ = tx.send(Notification::ChargingPlan(applied));
        }
        sleep(StdDuration::from_secs(2)).await;

        {
            let mut w = world.lock().await;
            if w.manual {
                return;
            }
            // Preserve the cumulative register across sessions and reboots.
            if let Some(cur) = w.bms.current_energy() {
                w.register = cur;
            }
            w.bms = Bms::builder(bms::DEFAULT_CAPACITY)
                .initial_energy(w.register)
                .initial_soc(0.10)
                .current_energy(w.register)
                .build();
            w.bms.target_soc = Some(0.90);
            let plan = ChargingPlan::Asap {
                target_soc: 0.90,
                power_limit: 7_000,
            };
            if let Ok(Some(preview)) = PlanPreview::try_from(&plan, Utc::now(), &w.bms) {
                w.charging_plan = AppliedChargingPlan {
                    plan,
                    periods: preview.periods,
                };
            }
            w.set_status(ChargeStatus::Preparing, tx);
            let _ = tx.send(Notification::BmsUpdate {
                ts,
                bms: w.bms.clone(),
            });
            let _ = tx.send(Notification::ChargingPlan(w.charging_plan.clone()));
        }
        sleep(StdDuration::from_secs(2)).await;

        {
            let mut soc = 0.10_f32;
            let mut i = 0u64;
            loop {
                let interval_secs = {
                    let w = world.lock().await;
                    if w.manual {
                        return;
                    }
                    w.sample_interval_secs
                };
                let ts = Ts::now();
                let (mv, dpm) = {
                    let mut w = world.lock().await;
                    // Derive the meter register from the BMS after each SoC update so
                    // the two values cannot disagree.
                    let _ = w
                        .bms
                        .sync_current_soc(SoC::new_absolute(soc).round_per_1000());
                    let energy = w.bms.current_energy().unwrap_or(0);
                    // Build mains from the true CP draw rather than the gapped MV report.
                    let ev_import = 7_000u32;
                    let cp_draw = cp_draw_w(ev_import);
                    let mv = MeterValueSelection {
                        ts,
                        energy: Some(energy),
                        power: (i % 4 != 2).then_some(ev_import),
                        voltage: Some(cp_voltage_v(cp_draw)),
                        temperature: (i % 7 != 3).then_some(26),
                    };
                    let dpm = w.mains_sample(ts, cp_draw);
                    let _ = tx.send(Notification::BmsUpdate {
                        ts,
                        bms: w.bms.clone(),
                    });
                    w.push_metric(Metrics::MeterValues(mv.clone()));
                    w.push_metric(Metrics::DpmData(dpm.clone()));
                    (mv, dpm)
                };
                let _ = tx.send(Notification::Metrics(Metrics::MeterValues(mv)));
                let _ = tx.send(Notification::Metrics(Metrics::DpmData(dpm)));
                if i == 0 {
                    let mut w = world.lock().await;
                    w.set_status(ChargeStatus::Charging, tx);
                }
                soc = (soc + soc_increment(soc)).min(0.90);
                i += 1;
                if soc >= 0.90 {
                    break;
                }
                sleep(StdDuration::from_secs(interval_secs)).await;
            }
        }

        {
            let mut w = world.lock().await;
            if w.manual {
                return;
            }
            let _ = w.bms.sync_current_soc(SoC::new_absolute(0.90));
            w.set_status(ChargeStatus::SuspendedEv, tx);
        }
        sleep(StdDuration::from_secs(6)).await;
    }

    /// Keeps the world available with a Blocking plan.
    async fn drive_idle(&self) {
        let mut w = self.world.lock().await;
        if w.manual {
            return;
        }
        let applied = AppliedChargingPlan {
            plan: ChargingPlan::Blocking,
            periods: vec![],
        };
        w.charging_plan = applied.clone();
        w.bms.target_soc = None;
        w.set_status(ChargeStatus::Available, &self.front_end_tx);
        let _ = self.front_end_tx.send(Notification::ChargingPlan(applied));
        let dpm = w.mains_sample(Ts::now(), 0);
        w.push_metric(Metrics::DpmData(dpm.clone()));
        let _ = self
            .front_end_tx
            .send(Notification::Metrics(Metrics::DpmData(dpm)));
        drop(w);
        sleep(StdDuration::from_secs(5)).await;
    }

    /// Keeps the world in the Error status.
    async fn drive_error(&self) {
        let mut w = self.world.lock().await;
        if w.manual {
            return;
        }
        w.set_status(ChargeStatus::Error, &self.front_end_tx);
        drop(w);
        sleep(StdDuration::from_secs(5)).await;
    }

    /// Applies a Deadline plan scheduled for later today.
    async fn drive_deadline(&self) {
        let tx = &self.front_end_tx;
        let world = &self.world;

        {
            let mut w = world.lock().await;
            if w.manual {
                return;
            }
            w.bms = Bms::builder(bms::DEFAULT_CAPACITY)
                .initial_energy(w.register)
                .initial_soc(0.30)
                .current_energy(w.register)
                .build();
            w.set_status(ChargeStatus::Available, tx);
            let _ = tx.send(Notification::BmsUpdate {
                ts: Ts::now(),
                bms: w.bms.clone(),
            });

            let deadline = Utc::now() + Duration::hours(4);
            let plan = ChargingPlan::Deadline {
                deadline: Ts::from_utc(deadline),
                target_soc: 0.80,
                power_limit: 7_000,
            };
            if let Ok(Some(preview)) = PlanPreview::try_from(&plan, Utc::now(), &w.bms) {
                w.charging_plan = AppliedChargingPlan {
                    plan,
                    periods: preview.periods,
                };
                w.bms.target_soc = Some(0.80);
                let _ = tx.send(Notification::ChargingPlan(w.charging_plan.clone()));
                let _ = tx.send(Notification::BmsUpdate {
                    ts: Ts::now(),
                    bms: w.bms.clone(),
                });
            }
        }
        sleep(StdDuration::from_secs(10)).await;
    }

    /// Alternates connection states to simulate CP loss.
    async fn drive_disconnected(&self) {
        use charge_system_common_model::notification::ChargeSystemConnectionState;
        let tx = &self.front_end_tx;

        {
            let w = self.world.lock().await;
            if w.manual {
                return;
            }
        }

        let _ = tx.send(Notification::Connection {
            ts: Ts::now(),
            state: ChargeSystemConnectionState::ServerDisconnected,
        });
        debug!("disconnected: sent ServerDisconnected");
        sleep(StdDuration::from_secs(5)).await;

        let _ = tx.send(Notification::Connection {
            ts: Ts::now(),
            state: ChargeSystemConnectionState::Heartbeat,
        });
        debug!("disconnected: sent Heartbeat (reconnected)");
        sleep(StdDuration::from_secs(5)).await;
    }
}

async fn sleep(d: StdDuration) {
    tokio::time::sleep(d).await;
}

// ---------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------

#[tokio::main]
async fn main() {
    // Tracing setup (same pattern as the server).
    let env_filter = tracing_subscriber::EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy();
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer())
        .with(env_filter)
        .init();

    let args: Vec<String> = std::env::args().collect();
    let mut port: u16 = 9180;
    let mut scenario = Scenario::Loop;
    let mut wait_for_client = true;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--scenario" => {
                if i + 1 < args.len() {
                    scenario = Scenario::from_str(&args[i + 1]).unwrap_or_else(|e| {
                        eprintln!("{e}");
                        std::process::exit(1);
                    });
                    i += 2;
                } else {
                    eprintln!("--scenario requires a value");
                    std::process::exit(1);
                }
            }
            "--no-wait" => {
                wait_for_client = false;
                i += 1;
            }
            s if s.parse::<u16>().is_ok() => {
                port = s.parse().unwrap();
                i += 1;
            }
            other => {
                eprintln!("unknown argument: {other}");
                eprintln!(concat!(
                    "usage: cargo run -- [port] ",
                    "[--scenario loop|idle|error|deadline|disconnected] [--no-wait]"
                ));
                std::process::exit(1);
            }
        }
    }

    info!(port, %scenario, wait_for_client, "starting web_mock");

    let (front_end_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
    let world = World {
        bms: Bms::builder(bms::DEFAULT_CAPACITY).build(),
        last_ts: Utc::now(),
        charging_plan: AppliedChargingPlan {
            plan: ChargingPlan::Unlimited,
            periods: vec![],
        },
        initial_soc: None,
        register: 5_000,
        metrics: BTreeMap::new(),
        events: VecDeque::new(),
        scenario,
        manual: false,
        sample_interval_secs: 1,
        other_load_w: 320,
        chaos_probability: 0.0,
    };
    let st = AppState {
        world: Arc::new(Mutex::new(world)),
        front_end_tx,
        scenario_start: Arc::new(ScenarioStart::new(wait_for_client)),
    };

    let drive_st = st.clone();
    tokio::spawn(async move { drive_st.drive().await });

    let app = router(st);
    // Listen on all interfaces: the point of the harness is iterating on the
    // UI from a phone on the LAN, not just this machine. Dev-only tool —
    // anyone on the network can reach the API and the /__control endpoints.
    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    info!(%addr, static_dir = STATIC_DIR, "listening");
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world_with_other_load(other_load_w: u32) -> World {
        World {
            bms: Bms::builder(bms::DEFAULT_CAPACITY).build(),
            last_ts: Utc::now(),
            charging_plan: AppliedChargingPlan::default(),
            initial_soc: None,
            register: 0,
            metrics: BTreeMap::new(),
            events: VecDeque::new(),
            scenario: Scenario::Loop,
            manual: false,
            sample_interval_secs: 1,
            other_load_w,
            chaos_probability: 0.0,
        }
    }

    #[test]
    fn mains_samples_cover_cp_draw_and_feeder_drop() {
        assert_eq!(cp_draw_w(0), 0);
        assert_eq!(cp_draw_w(7_000), 7_000 + bms::AVG_STATIC_LOSS);
        let w = world_with_other_load(320);
        for ev_import in [0, 7_000] {
            let cp_draw = cp_draw_w(ev_import);
            let sample = w.mains_sample(Ts(0), cp_draw);
            assert_eq!(sample.power, Some(cp_draw + 320));
            assert!(sample.power.unwrap() >= ev_import);
            assert!(sample.voltage.unwrap() >= cp_voltage_v(cp_draw));
        }
    }

    #[tokio::test]
    async fn scenario_start_waits_for_first_client_only_once() {
        let start = Arc::new(ScenarioStart::new(true));
        assert!(
            tokio::time::timeout(StdDuration::from_millis(10), start.wait())
                .await
                .is_err()
        );

        let connected = start.clone();
        let (wait, _) = tokio::join!(
            tokio::time::timeout(StdDuration::from_secs(1), start.wait()),
            async {
                tokio::time::sleep(StdDuration::from_millis(10)).await;
                connected.client_connected();
            }
        );
        wait.expect("first SSE client releases the scenario start");

        start.client_connected();
        tokio::time::timeout(StdDuration::from_millis(10), start.wait())
            .await
            .expect("scenario start remains released");
    }

    #[tokio::test]
    async fn scenario_start_accepts_an_early_client() {
        let start = Arc::new(ScenarioStart::new(true));
        start.client_connected();
        tokio::time::timeout(StdDuration::from_millis(10), start.wait())
            .await
            .expect("an early SSE client releases the scenario start");
    }

    #[tokio::test]
    async fn scenario_start_can_skip_client_wait() {
        let start = Arc::new(ScenarioStart::new(false));
        tokio::time::timeout(StdDuration::from_millis(10), start.wait())
            .await
            .expect("immediate start does not wait for a client");
        start.client_connected();
    }
}
