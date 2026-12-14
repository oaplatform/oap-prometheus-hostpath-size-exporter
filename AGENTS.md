# AGENTS.md

This file provides guidance to coding agents working with code in this repository.

## Status

Implemented. Single-binary Prometheus exporter in Rust (a rewrite of the Go version). One crate, edition 2024: tokio,
`kube` + `k8s-openapi`, axum, `prometheus`, rustls with ring. Layout and conventions follow the sibling project
`oap-backup`; `flags`, `textfmt`, `tls` and `ci/` come from there.

Flags, error texts, log lines and metrics are those of the Go version; `tests/golden` has its output. Change a golden
file only together with a deliberate change of that output. Deliberate differences: `/metrics` is only the plain text
format and writes large numbers without an exponent, `--help` exits with 0, a port that cannot be opened ends the process
with code 1, `--metrics_path` must start with `/`, stopping interrupts a running scan, and a `--hostpath` has no series
(instead of `0`) until its first successful scan.

## Architecture

`src/main.rs` only dispatches, all logic is in the library (`src/lib.rs`), all tests are in `tests/`.

- `main.rs` — arguments, help, exit codes; SIGINT/SIGTERM cancel the `CancellationToken` that everything gets.
- `service.rs` — `run`: logger, auto mode check, listener (before the first scan), scanners or `Manager`, HTTP server, graceful shutdown (5 s for requests). `router` answers only `--metrics_path`.
- `config.rs` — `load(args)`: all flags (including `--auto*`) + validation; `--auto` and `--hostpath` are mutually exclusive. `flags.rs` — command line flags with the syntax of Go's `flag`. `textfmt.rs` — durations, quoting and tables as Go prints them.
- `log.rs` — `debug!`/`info!`/`warn!`/`error!(logger, "message", "key" => value, …)` in the `key=value` format of Go's `slog`.
- `scanner.rs` — `scan_once` walks a directory and sums the apparent size of regular files; it blocks, checks for cancellation at every entry, and follows no symlinks (root included). `run` is the loop per path: scan now, then every interval, on a blocking thread; every successful result goes to a callback, a failed or panicked scan is only logged.
- `metrics.rs` — `hostpath_usage_bytes{name,path,namespace,pod,volume}` in a dedicated registry.
- `k8s.rs` — in-cluster client, `request` (timeout, `not_found` / `forbidden`).
- `discovery.rs`, `discovery/{annotations,identity,localpv,manager}.rs` — `--auto` mode. Pure: `claims`, `discover` (pods + resolved local PVs → host path → owners + interval), `Settings` (`oap/host-path-{interval,refresh,exclude}`; a PV annotation beats the one of the pod, smallest interval of all owners). `self_identity` / `check_daemon_set`: error unless the own pod is controlled by a DaemonSet. `localpv::resolve`: per claim PVC → PV `get`, keeps filesystem-mode `spec.local.path`; NotFound and Forbidden skip the claim, other errors abort the reconcile. `Manager` lists the pods on its node every `--auto_refresh` and keeps one scanner per distinct host path, scanning `<host_root>/<path>` (only the scanner is replaced when the interval changes, the series stay). A failed request changes nothing.
- `tls.rs` — the rustls provider (ring), installed as the default of the process; call `tls::provider()` before creating a client.
- `tests/common` — `kube::FakeKube` (the used part of the Kubernetes API in memory, behind a real `kube::Client`), log buffer, golden files.
- `ci/` — `build.sh` runs inside the Docker build: fmt, clippy, tests with nextest, release build, reported to TeamCity.

`/metrics` only ever reads the last results, it never triggers a scan. The image runs as root, because auto mode reads
directories of other pods.

## Commands

- Build: `cargo build`
- Test: `cargo test`
- Test single file / test: `cargo test --test discovery local_pvs`
- Symlink tests are unix only; on Windows `docker build .` runs them
- Format: `cargo fmt`
- Lint: `cargo clippy --all-targets -- -D warnings`
- Docker build (all checks + image): `docker build --build-arg VERSION=<tag> -t hostpath-size-exporter:<tag> .`

## Purpose

Exports the disk usage of hostPath volumes and local PersistentVolumes as a Prometheus gauge, for use in Kubernetes. See
README.md for flags, metric semantics, annotations, RBAC and Kubernetes/Docker usage.
