<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)"
            srcset="static/charge-system-logo.svg">
    <source media="(prefers-color-scheme: light)"
            srcset="static/charge-system-logo-light-bg.svg">
    <img src="static/charge-system-logo-light-bg.svg"
         alt="Charge System logo" width="320">
  </picture>
</p>

# Charge System

A small, personal OCPP 1.6 server for one home charge point. It stores charging
sessions in SQLite and provides a web app to monitor charging and apply simple
charging plans.

This is built for one particular installation, not as a general-purpose OCPP
server.

## Web-app screenshots

Screenshots of the status, plan, and metrics tabs will be added here.

## Build and run

Requirements: Rust and SQLite development files (`libsqlite3-dev` on
Debian/Ubuntu).

Install `wasm-pack` once:

```sh
cargo install wasm-pack
```

Build the frontend and start the server:

```sh
wasm-pack build crates/web-app --target web --out-dir ../../static/wasm \
  --profile release-slim
cargo run
```

Open `http://localhost:9080`. The OCPP websocket listens on port `9000`.
See `cargo run -- --help` for settings. A systemd example is in
`systemd/charge-system.service`.

## Local notification socket

The server writes newline-delimited JSON to `/run/charge_system/socket` for
local consumers: CP connection and charging-status changes, BMS/SoC updates,
and applied charging plans. Connections are handled one at a time. Other
clients wait until the active client disconnects. The socket directory must
exist and be writable. The supplied
[systemd service](systemd/charge-system.service) creates it automatically with
`RuntimeDirectory=charge_system`.

## Current limitations

- One charge point and one connector. Metering and scheduling are
  single-phase only. Only the OCPP messages needed by this installation are
  implemented.
- Tested with one specific CP and EV. Other hardware may require changes.
- Planning assumes a 7.4 kW CP limit and estimates average static loss at
  400 W.
- Battery capacity defaults to 48.1 kWh. Set `--battery-capacity` when
  starting the server to match the EV. It cannot currently be set from the app.
- Plans are deadline, ASAP, blocking, or unlimited. Off-peak/time-of-use and
  recurring schedules are not implemented yet.
- SoC and completion-time estimates use a simplified charging model. Behavior
  near 100% SoC is not extensively tested.
- No authentication or TLS. OCPP registration and ID-tag authorization are
  accepted unconditionally. Use only on a trusted LAN.

## License

This project is licensed under the [MIT License](LICENSE).

See [docs/wasm-frontend.md](docs/wasm-frontend.md) for frontend internals.
