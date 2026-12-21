# AGENTS.md

The charge system is a Rust OCPP 1.6 server for a home EV charge point (CP).
The `charge-system-server` crate talks OCPP to the CP over a websocket
(`ocpp_rs`), keeps charging sessions and schedules in SQLite (`rusqlite`),
hosts a **web app** (REST + SSE + static files) under `crates/server/src/webserver/`,
and pushes notifications to a local status app over the unix socket
notification channel.

> **Reference: WASM frontend.** Read `docs/wasm-frontend.md` before touching
> `crates/server/src/webserver/`, the front end (`crates/web-app`), or the
> model/serialization.

## Crates
- `crates/charge-system-server` (dir `server/`) — the binary: OCPP client,
  charging sessions, schedules, the webserver, and the unix-socket notifier.
  CLI: `run` starts the server; the other subcommands are one-shot OCPP
  actions that connect, do their thing, and exit (`reboot`, `stop-session`,
  `set-server-ip`, …).
- `crates/charge-system-common-model` (dir `common_model/`) — **everything
  shared amongst multiple crates: types AND logic.** Contains `Ts`,
  `MeterValueSelection` (the CP meter values) and `DpmSelection` (the
  mains counter sample, relayed by the CP as OCPP `DataTransfer`),
  wrapped by the `Metrics` enum (`MeterValues` / `DpmData`) + `MetricSource`
  in the `notification` module, the BMS model (`bms` module: `Bms`, `SoC`,
  `SoCProgress`), the unix-socket
  wire contract (`notification` module: `Notification` — with its SSE helpers
  `name()`/`to_sse_data()` —, `ChargeStatus`, `ChargeSystemConnectionState`,
  `UNIX_SOCKET_PATH`), and the scheduling/charging-plan computation (`plan`
  module: `ChargingPeriod`, `ChargingPlan` (the EVSE/CLI plan model:
  `Blocking`, `Deadline`, `Asap`, `Unlimited`), `PlanKind`, `PlanPreview`
  (with `PlanPreview::try_from` for computation), `AppliedChargingPlan` (a
  requested plan + its computed schedule periods — the payload of
  `Notification::ChargingPlan`), `RemainingDurationEnergy`) needed by the
  server and the web app. Must stay buildable standalone (own
  `version`/`edition`, no workspace inheritance) — it is pulled via git by
  the external repo that consumes the unix socket notification channel.
- `crates/charge-system-web-model` (dir `web_model/`) — **webapp-only** types
  & logic: the web/HTTP+SSE wire contract: `ServerState`, `EventLogEntry`,
  ring limits (`MAX_METRICS`, `MAX_EVENTS`) (the SSE events themselves
  are `common_model::Notification`s — there is no more `StreamEvent` relay
  type). Depends on `common_model` but does not re-export its types; consumers
  import them from `common_model`'s root re-exports where available.
- `crates/charge-system-web-mock` (dir `web_mock/`) — **UI development
  harness** for the WASM front end. Serves synthetic charging data with the
  same wire types for fast UI iteration without hardware. **Not a behavioral
  replica** — bypasses OCPP, dispatcher, and EVSE entirely. Use `client_simu`
  + the real server for integration testing.
  - Control endpoints (`/__control/*`): `POST /__control/status/<Status>`,
    `POST /__control/plan`, `POST /__control/soc/<f32>`,
    `POST /__control/disconnect`, `POST /__control/scenario/<name>`,
    `POST /__control/manual`, `POST /__control/chaos/<probability>`,
    `POST /__control/other_load/<watts>` (other-loads baseline added to
    every mains sample; default 320 W, deliberately unlike `AVG_STATIC_LOSS`),
    `GET /__control/state`.
  - Metrics: every meter value is paired with a `DpmData` sample (same
    timestamp/cadence), built from the *true* CP state, not the gapped
    report. The MV report carries the EV import (~7 kW charging); the CP
    draws that plus its static loss (`bms::AVG_STATIC_LOSS`), and mains
    power = CP draw + other loads, mains voltage = the supply voltage —
    so mains >= CP always (the mains counter feeds the CP; feeder drop on
    the ~12 m line). `idle` emits mains-only samples.
  - Metrics config actions select dense (150 s) or sparse (4126 s) synthetic
    sample cadences. Get configuration logs the current cadence.
  - Scenarios: `loop` (default), `idle`, `error`, `deadline`, `disconnected`.
    CLI: `cargo run -- [port] [--scenario <name>] [--no-wait]`.
    The first SSE client starts the scenario, which keeps running across
    later disconnects. `--no-wait` starts it immediately for headless tests.
- `crates/web-app/` — the WASM front end. A regular workspace **member**
  (the editor's rust-analyzer indexes the repo as one workspace root, so it
  must not be split out); built to wasm with wasm-pack, see Build & run.

## What the webserver does (crates/server/src/webserver/)
- `mod.rs` — `Webserver`: binds the HTTP port, spawns the recording task
  (`AppState::into_task`) + the axum serve task.
- `api.rs` — REST handlers + SSE `/api/stream` + static serving
  (`ServeDir::new("static")`). Endpoints: `GET /api/state`, `GET
  /api/metrics?from&to`, `GET /api/events?from`, `POST /api/plans/apply`,
  `POST /api/plans/stop`, `POST /api/session/stop`, `POST
  /api/cp/set_metrics_config`, `POST /api/cp/reset_metrics_config`, `POST
  /api/cp/get_configuration`, `POST /api/bms/init_soc`, `POST
  /api/cp/reboot`, `GET /api/stream`. SSE emits the raw `Notification`s under
  their `name()` (`bms_update`, `status`, `connection`, `metrics`,
  `charging_plan`); each connection subscribes to the shared notification
  channel directly (no relay), `Lagged` → synthetic `resync` event.
- `state.rs` — `AppState`: `World` (lock) + the shared notification channel's
  **sender** (`notif_tx`) + `cmd_tx` (commands to the CP). The sender is held
  (not a receiver) so the SSE endpoint subscribes per connection
  (`st.notif_tx.subscribe()`) — a request clone must not leave a receiver
  buffering messages nobody reads. `into_task(self, rx)` runs as the
  **recording task**: it drains the receiver handed to it and is the **sole
  recorder** of `World` (survives `Lagged` with a warn + continue), calling
  `record()` per notification. The recording task's receiver is subscribed in
  `Webserver::new` — which `main.rs` runs *before* the dispatcher — so the
  startup `BmsUpdate` from `Evse::new` is not missed.
- `world.rs` — `World`: the webserver's in-memory state (BMS copy, event
  log, metric samples, and the plan currently in effect on the EVSE, recorded
  from `Notification::ChargingPlan`). Metric samples live in a `BTreeMap`
  keyed by `(Ts, MetricSource)` — both sources carry their own device clock
  (the DPM timestamps come from the mains counter), so arrival order is
  not timestamp order; the source in the key lets both sources share a
  millisecond. Retention caps at `MAX_METRICS` (oldest evicted first) and
  `/api/metrics` is a plain range query. Event-log retention (`push_event`)
  keeps entries capped at `MAX_EVENTS` — the web app mirrors this rule
  client-side.

## Key invariants / conventions
- **SoC is a fraction 0–1 (f32), not a percent.** `Bms`/`SoC`
  (`common_model/src/bms.rs`) store full-precision ratios; `Display`
  multiplies by 100. The web model, plan math, and the frontend follow this
  (the UI renders `* 100`, plan requests send a fraction). SoC reaches the
  web app and the unix socket notification consumers through
  `Notification::BmsUpdate(Bms)` — emitted at
  startup, on init-SoC set and on **session start** (where `initial_energy`
  changes). During charging the live SoC rides on `BmsUpdate` notifications
  (broadcast by `evse.rs` on session progress) and is kept fresh from
  **meter values** that carry a defined energy — both the webserver recorder
  and the web app apply it to their BMS copy via `Bms::update_energy()`.
  The BMS `target_soc` mirrors the active plan (set by Deadline/Asap plans,
  cleared by Blocking/Unlimited). The status tab's *Session energy* tile is
  computed from the BMS (`current − initial`). Don't reintroduce percent on
  the wire.
- **The sample types are `MeterValueSelection` (CP meter values) and
  `DpmSelection` (mains counter sample), wrapped by `Metrics`.**
  Both are all-Option numeric fields + `ts: Ts`, defined in
  `charge-system-common-model` and imported directly from there by every
  crate. `Notification::Metrics(Metrics)` carries either variant
  (`Metrics::MeterValues` / `Metrics::DpmData`), tagged on the wire
  (`{"MeterValues":{…}}` / `{"DpmData":{…}}`) under the SSE event name
  `metrics` and in `/api/metrics` responses. `DpmSelection` carries power +
  voltage only (no energy: the mains cumulative register is not
  informative, and the installation is single-phase). The DPM data arrives
  as OCPP `DataTransfer` payloads relayed by the CP (`ocpp.rs` →
  `evse.rs::have_dpm_data`, which notifies every valid sample — malformed
  device timestamps are rejected; a newly connected client must see the
  latest values, and unchanged values are plottable data, not silence).
  **Both sources carry their own device clock**:
  storage and the client buffer stay sorted by `(ts, source)`, never by
  arrival order (see `world.rs`). Repeated keys replace the earlier sample.
  `Metrics::energy()` is `None` for DPM data, so
  only CP meter values feed the BMS `current_energy`.
- **Crate split rule:** `charge-system-web-model` holds only what is
  pertinent to the web app; anything shared by multiple crates (types *and*
  logic — e.g. plan/schedule computation) lives in
  `charge-system-common-model`.
- **Use `common_model` root re-exports; no intermediary re-export hubs**:
  import shared types from `charge_system_common_model` when they are
  re-exported at its root (e.g. `DpmSelection`, `Metrics`, `Notification`).
  Do not add convenience `pub use` shims in `web_model` or other intermediary
  crates. Module paths remain appropriate for items not re-exported at the
  `common_model` root and for crate-internal imports.
- **The plan the EVSE notifies is what everyone shows.** The web app
  previews locally with `PlanPreview::try_from`; `/api/plans/apply` only
  sends a command to the EVSE (which computes the OCPP schedule from its own
  BMS via `ChargingSchedule::try_from_charging_plan`), and the resulting
  `Notification::ChargingPlan` — an `AppliedChargingPlan { plan, periods }`:
  the plan actually applied plus its computed schedule, or `{ Unlimited, [] }`
  when no plan is in effect (an explicit unlimited apply) — updates the world
  and all clients. A plan whose schedule could *not* be computed is replaced
  by the default (Blocking) plan — a failed computation never leaves the CP
  unrestricted — and notified as `Blocking`. The computed start time is sent
  rather than re-derived client-side. No separate plan state lives in the
  webserver. `Blocking` is the *default* plan: the EVSE applies (and
  notifies) it on every Finishing → Available transition, so a fresh plug-in
  never starts an unmanaged session; `/api/plans/stop` also replaces whatever
  is active with `Blocking`. The BMS target SoC mirrors the active plan
  (Deadline/Asap set it, all other plans clear it). Applying `Unlimited`
  sends `ClearChargingProfile` so any profile installed on the CP is removed.
- **SSE + snapshot-then-catch-up** is the live-update protocol (not polling /
  WS). On (re)connect the client does a *serial* refresh — `/api/state` →
  `/api/events` → the visible `/api/metrics` window — and steady state is
  **fully event-driven: the front end has no periodic timers** (the only
  timer ever running is the adaptive remaining-time countdown); see
  `docs/wasm-frontend.md` ("Frontend update protocol"). All wire payloads
  are JSON — a MessagePack experiment was reverted for debuggability.
- Units: energy `u64` **Wh**, power `u32` **W**, voltage `u16` **V**,
  temperature `u16` **°C**, durations `u64` **s**.
- The frontend is the Rust→WASM app in `crates/web-app` (no framework,
  hand-rolled canvas plotter); it shares the exact wire types with the server
  via `web_model`/`common_model` (see `docs/wasm-frontend.md`).
- **Metrics charts plot both sources on one chart.** The power and voltage
  charts draw two series — mains (`DpmData`) first, then CP
  (`MeterValues`) on top, so the CP line is never covered (mains
  power/voltage always run >= the CP's) — on a shared time and y axis,
  with a click-to-hide legend and a scrub tooltip
  that snaps to the nearest timestamp (vertical crosshair) and lists every
  visible series' value at that instant (no row for a series without a
  sample near the crosshair; the popup survives data redraws). Each source is downsampled
  separately (bucketing the mixed buffer would average CP and mains
  values into fiction); energy keeps its last-in-bucket aggregation. The
  status tiles read the newest `MeterValues` sample only (both sources
  interleave in the buffer). `state::metric_value_of(key, source, sample)`
  is the single value-extraction point; the client buffer stays sorted by
  `(ts, source)` on insert (`state::push_metric`).

## Build & run
Layout: virtual workspace, all crates flat under `crates/` (rust-analyzer
style). `default-members` = `crates/server`, so plain cargo commands at the
root target the server; use `--workspace` (or `-p`) to reach the other crates.
`charge-system-web-mock` is a dev-only harness (member, but not a default).
```
cargo build                              # = the charge-system-server binary
cargo run -- run                         # run the server (web 9080 / OCPP 9000;
                                         # flags: --webserver-port, --ocpp-port, …)
cargo run -- reboot                      # one-shot OCPP command, then exit
cargo test                               # server unit tests
cargo clippy --workspace                 # all crates
cargo run -p charge-system-web-mock      # UI dev harness: synthetic data (0.0.0.0:9180,
                                         #   reachable from a phone on the LAN)
                                         #   --scenario loop|idle|error|deadline|disconnected
                                         #   starts on first SSE connection unless --no-wait is passed
                                         #   control: POST /__control/status/Charging etc.
wasm-pack build crates/web-app --target web --out-dir ../../static/wasm \
  --profile release-slim
                                         # emits charge_system_web_app.js + _bg.wasm
                                         # (bundle name follows the crate name)
```
`release-slim` (defined at the workspace root) is the size-optimized profile
for the wasm build: cargo has no per-package profiles, so a member crate uses
a named workspace profile instead.

## Gotchas
- `ocpp_rs` / `rusqlite` must **not** enter the wasm frontend dependency
  graph. `charge-system-common-model`'s OCPP conversion is behind its
  `server` feature (server-only); the web app depends on it *without* that
  feature.
- `charge-system-common-model` is consumed by an external repo (the unix
  socket notification channel's status app) via git, so its manifest must
  not use workspace-inherited `version`/`edition`, and public API changes
  are breaking for that repo. `Notification::Metrics` carries the tagged
  `Metrics` enum (`{"MeterValues":{…}}` / `{"DpmData":{…}}`) on REST + SSE;
  the unix socket itself skips `Metrics`, so its wire contract is unchanged.
- `u64` (energy, battery capacity) crosses wasm-bindgen as JS `BigInt`; keep
  the JS-facing surface on `i64`/`f64`.
- `Cross.toml` configures ARM cross-compilation for the CP host; the wasm
  frontend builds natively (x86_64 → wasm32) — separate build paths.
- Static files are served with `Cache-Control: no-cache` (revalidate every
  load, ETag → 304 when unchanged) — phone browsers otherwise heuristically
  cache `styles.css`/JS and keep serving stale copies across dev iterations.
- The wasm bundle name follows the crate name: the build above emits
  `static/wasm/charge_system_web_app.js` + `charge_system_web_app_bg.wasm`,
  and `static/index.html` imports exactly that path. Always build with the
  documented command, verbatim (incl. `--profile release-slim` — a dev
  build works but is large and slow). If the crate is ever renamed or
  `--out-name` is passed, update the `index.html` import to match: a stale
  import loads an old/mismatched bundle, wasm init rejects, and the page
  sits at its static defaults (connection dot never leaves its initial
  state) with the error visible only on the plan tab / in the console.
- Charging-plan notifications are emitted from `evse.rs`
  (`compute_charging_plan` → `set_charging_schedule` → `notify_charging_plan`)
  as an `AppliedChargingPlan`: the plan actually applied + its computed
  schedule periods, or `{ Unlimited, [] }` for an explicit unlimited apply —
  a plan whose schedule can't be computed is installed as the default
  (Blocking) plan and notified as such. The web app applies them locally
  (status-tab plan card — with a Schedule row "start → end"; a compact stop
  button in the card header — shown for Deadline/Asap plans only — that
  confirms through the shared dialog and hits `/api/plans/stop`; the plan
  preview shows the same row; BMS target mirror; mirroring plan
  kind/deadline/power limit into the plan form — the kind selector is a chip
  row: Deadline / ASAP / Blocking / Unlimited, the last two hiding all option
  fields; applying over an active Deadline/Asap plan asks for confirmation).
  The countdown also runs before the plan starts, showing the *charging time*
  still to come. A fallback full refresh covers the race where the event
  arrives before the first `/api/state` snapshot. This extends the unix
  socket notification contract — **`NoLimit` was renamed `Unlimited`
  (breaking: the JSON wire string changed)** and `Blocking` is now a
  server-applied state; the external consumer repo must update its
  common_model git dep and handle both.
- CP commands (`cmd_tx`, wrapped in `CommandSender`) are consumed only inside
  the dispatcher's OCPP listen loop — i.e. **only while the CP websocket is
  connected**. While the CP is disconnected they queue in the mpsc (capacity
  8) and flush on reconnect, so apply/stop can take effect late (and the web
  server answers 200 before the command runs); once the queue is full, the
  `send_timeout` (`CMD_SEND_TIMEOUT`, 5 s) makes the POST fail fast with 503
  instead of hanging. The dispatcher bounds all CP websocket operations:
  handshake 10 s, reads `--ocpp-read-timeout` (default 120 s, the CP pings
  every 40 s but goes silent for over a minute while negotiating with the
  EV), writes 3 × 10 s then the connection is dropped and undelivered calls
  re-queued for the next connection; the unix-socket notifier drops a client
  that doesn't read within 5 s.
- The shared notification channel (`main.rs`, capacity 64) fans out to the
  unix-socket notifier, the recording task and one SSE subscriber per
  connection; each subscriber gets its own window, a lagging consumer
  resyncs from the REST snapshot. The unix-socket notifier (the unix socket
  notification wire contract) forwards only `Status`, `BmsUpdate`,
  `Connection` and `ChargingPlan` — the high-rate `Metrics` are skipped
  (`unix_socket.rs`).
