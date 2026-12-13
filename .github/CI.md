# CI

[中文](CI.zh-CN.md)

| Trigger | Core | GUI | Mobile |
| --- | --- | --- | --- |
| PR targeting `main`/`develop`, or push to either branch | Core/Web `cargo check`: Linux x64, Windows x64, macOS ARM64 | Linux frontend build and Rust check | Android ARM64 frontend build and Rust check |
| Push to `releases/**`, or manual dispatch | 16 targets and Magisk artifacts | Installers for 7 targets | APKs for 4 architectures |

Test runs CI script tests, fmt, clippy (including `easytier-web --features embed`),
WASI and `browser-config` WASM checks, Cargo.lock validation, frontend/GUI tests
(`easytier-web/frontend-lib`, `easytier-gui` Vitest + `vue-tsc` + Vite build, and
`easytier-web/frontend` build), auxiliary workspace crate tests (`easytier-proto`,
`easytier-web`, `easytier-ffi`, `easytier-mini`, `easytier-uptime`, `easytier-ios`,
`easytier-ohrs`, and `easytier-core --test feature_profiles`), and 4-shard Linux
nextest runs for `easytier`/`easytier-core` (including `three_node`). Full mode
also checks each `easytier` feature except `macos-ne` across 2 parallel
`cargo hack --partition` shards.

Linux tests run across 4 parallel nextest partition shards (`1/4`..`4/4`) with
32 concurrent processes per shard. Network integration tests use separate
namespaces and bridges for each test. Subnet proxy cases run at most eight at a
time. Tests that use host-wide network state, measure bandwidth, or make
time-sensitive connectivity assertions run first, exclusively, before the
parallel tests.

These four workflows skip build/test jobs for draft PRs. Path and duplicate
content checks can skip ordinary builds and Rust jobs. The result jobs are
`core-result`, `gui-result`, `mobile-result`, and `test`.

PR dashboard builds in Core run only for frontend, Core configuration, schema, or
build configuration changes. Ordinary branch pushes build the dashboard.
Core checks run independently; full release Web embedding shares the target
allocator feature (`--features=embed,easytier/$FEATURES`) with Core binaries.
Test runs `frontend-test` in parallel with Rust checks and test archiving.

PR runs can upload the test archive for reuse within CI. The dashboard is
uploaded only in full mode.
Core binaries, GUI installers, APKs, and Magisk artifacts require full mode.
Compilation outputs are cached. Ordinary pushes do not cancel full builds.

## Fast inner-loop CI (`fast.yml`)

`EasyTier Fast` provides a path-routed Linux + macOS + Frontend/GUI verification
loop before running the full platform matrices. It triggers automatically on
pushes to `codex/**`, `feat/**`, `fix/**`, and `perf/**` (ignoring
docs/assets-only commits and duplicate simultaneous `codex/current` +
default-branch pushes), on draft PRs from other branches, and via
`workflow_dispatch`.

- Routes jobs automatically via a lightweight blobless `changes` job:
  - Pure frontend/GUI changes run only `Fast Frontend & GUI` (`tauri-plugin-vpnservice`,
    `easytier-web/frontend-lib` tests, `easytier-gui` Vitest suites + `vue-tsc` +
    Vite build, and `easytier-web/frontend` build) in ~1 minute without launching
    Rust or macOS runners.
  - Rust changes run `fmt`, `Cargo.lock` verification, Linux `clippy` + 3 WASM
    checks (`wasm32-wasip1` default + `wasm-host-tunnel-outbound`,
    `wasm32-unknown-unknown --features browser-config`), conditional
    `easytier-web --features embed` and contrib/GUI Rust checks, native macOS
    `cargo check` (default features + `--features macos-ne`), and 4-shard Linux
    nextest runs with SHA-256-verified workspace crate caching.
- `workflow_dispatch` supports `scope` (`auto`, `rust-targeted`, `rust-linux`,
  `frontend`, `web-full`, `macos-only`, `workspace-ext`, `all`), `mode`
  (`fast-test` or `check-only`), `test_filter` (single-runner targeted Linux
  test run skipping `linux-check` and `macos`), `rust_test_scope` (`core-lib` or
  `all-targets` for `--bins`/`--tests`/`easytier-proto`/`easytier-web`),
  `frontend_filter` (targeted frontend/GUI Vitest run), `build_profile` (`fast`,
  `full-debug`, `release-perf`), and `run_macos_tests`.
- Cache governance: `fast.yml` saves caches only on the repository default branch
  and `codex/current` (`0 MB` written on `tmp/*`, `feat/*`, or PR refs) so total
  repository cache usage stays strictly below GitHub's 10 GiB eviction threshold.
- Branch protection boundary: `fast-result` is for development branches and
  draft PRs only and must **not** be added as a required status check on
  `main`, `develop`, or `releases/**` (where `fast.yml` skips Ready PRs and
  protected-branch pushes; keep `test`, `core-result`, `gui-result`, and
  `mobile-result` as the required checks).

## Nightly

Scheduled at 03:17 Asia/Shanghai, or started manually on `main`. Check Core,
GUI, Mobile, and Test separately. Compare main HEAD with that workflow's latest
successful `workflow_dispatch` run: skip matching commits; dispatch otherwise.
Core's `sign_windows` is set to `false` for nightly builds.

Nightly waits for the dispatched runs, retrying failed jobs once. A second
failure or a cancelled run fails Nightly and prevents publication. The build
and wait job has a three-hour timeout. Once all four components succeed at the
same commit, Nightly updates the rolling `nightly` prerelease using that commit,
even if main advances while builds are running. If main changes between the
dispatch requests and the builds target different commits, Nightly fails and
must be started again.

Builds dispatched with `GITHUB_TOKEN` do not trigger downstream `workflow_run`
jobs, so scheduled publication and retries run directly in Nightly. Completion
events still handle full main builds dispatched manually by a maintainer.
Nightly Release can also be started manually to publish existing main HEAD
builds without rebuilding them.

Nightly uses the same asset names and archive layout as version releases.
Core, Web, and Magisk ZIP names include the built commit's version (for example,
`easytier-linux-x86_64-v2.7.0.zip`). GUI installers and Android APKs retain their
original filenames without an extra ZIP wrapper. `SHA256SUMS` covers every
download. Asset URLs can change when the project version changes; use the
fixed `nightly` release page to find the current files.

## Manual builds and releases

Repository Write access is required. In Actions, run Core, GUI, and Mobile
separately on the PR branch to obtain full artifacts. The branch must contain
these workflow definitions. Fork PRs need a temporary branch in this repository.

Manual Core builds default to SignPath test signing (`sign_windows: true`).
Full macOS GUI builds are signed and notarized.

Release is a separate manual workflow. Its Core/GUI/Mobile run IDs must refer
to successful full builds from their respective workflows at the same commit.
It downloads their artifacts, filters out non-release `signpath-*` artifacts,
generates `SHA256SUMS`, and creates a draft release.

## Other workflows

- OHOS runs independently. Relevant PRs run bridge tests and check the bindings
  for the host and ARM64 OHOS. Non-PR runs build and upload HAR artifacts;
  publishing and downstream builds retain their existing main/manual conditions.
- Go, JavaScript Hosts, and Nix use their own path filters and also support
  manual `workflow_dispatch`.
- Docker is manual; it downloads a specified Core run's artifacts and pushes images.
