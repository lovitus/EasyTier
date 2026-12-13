# Postponed Tasks

Items intentionally deferred from active batches to keep changes minimal, zero-regression, and low-diff against upstream (`EasyTier/EasyTier`).

## 待跟进延期项（Active Follow-Ups）

### 1. Pre-existing `easytier-gui` ESLint Formatting & Rule Cleanup (Deferred from CI Optimization Batch)

- **Status**: 待跟进（Pending Follow-Up）
- **Context**: `fast.yml` (`Fast Frontend & GUI`) and `test.yml` (`Test frontend & GUI`) now enforce `easytier-web/frontend-lib` Vitest + `test-network-config.mjs`, all 5 `easytier-gui` Vitest suites, `vue-tsc --noEmit`, `vite build`, and `easytier-web/frontend` build.
- **Why Deferred**: Enabling `pnpm --dir easytier-gui lint` (`@antfu/eslint-config`) as a hard CI gate currently fails on pre-existing upstream formatting/style issues in `easytier-gui/src/main.ts`, `easytier-gui/src/composables/backend.ts`, `easytier-gui/src/composables/mobile_vpn.ts`, and generated `easytier-gui/auto-imports.d.ts`. Auto-fixing them inside the CI workflow batch would create a broad source diff in `easytier-gui/src/**` unrelated to product changes.
- **Next Action When Scheduled**: Run `pnpm --dir easytier-gui lint:fix` in a dedicated GUI hygiene PR aligned with upstream formatting, add `auto-imports.d.ts` / `components.d.ts` ignores if appropriate, and then append `pnpm --dir easytier-gui lint` to `fast.yml` and `test.yml`.

### 2. Pre-existing Async Startup Race in `easytier-ios::tests::port_forward_patch_roundtrip`

- **Status**: 待跟进（Pending Follow-Up）
- **Context**: `test.yml` (`pre-test`) and `fast.yml` (`scope=workspace-ext`) now execute 180+ previously uncovered unit/integration tests across `easytier-proto`, `easytier-web --features embed`, `easytier-ffi`, `easytier-mini`, `easytier-uptime`, `easytier-ios`, and `easytier-ohrs`.
- **Why Deferred**: In `easytier-contrib/easytier-ios/src/lib.rs:738-749`, `tests::port_forward_patch_roundtrip` calls `ConfigRpcService/PatchConfig` immediately after `InstanceGuard::run` without polling until the async instance finishes startup (`"instance is not ready; config patch rejected"` on 4-vCPU Linux CI runners), whereas `tests::port_forward_echo_roundtrip_over_ring` (`lib.rs:1147-1180`, which runs and passes in CI) already includes the readiness retry loop and covers the same `PatchConfig` port-forward path end-to-end. Skipping only `tests::port_forward_patch_roundtrip` avoids touching upstream `easytier-ios` Rust source during the CI workflow batch.
- **Next Action When Scheduled**: Add the same `instance not ready` retry helper from `lib.rs:1150` to `port_forward_patch_roundtrip` when `easytier-contrib/easytier-ios` is next touched, then remove `--skip tests::port_forward_patch_roundtrip`.

### 3. Optional Release Profile `lto = "thin"` Throughput Benchmark Evaluation

- **Status**: 待跟进（Pending Benchmark Evaluation）
- **Context**: Root `Cargo.toml` currently uses `[profile.release] lto = true` (Fat LTO) and `codegen-units = 1`.
- **Why Deferred**: Preserving `lto = true` + `codegen-units = 1` guarantees 0% dataplane throughput or binary-size change while feature unification (`--features=embed,easytier/$FEATURES` in `core.yml`) and `rustup --profile minimal` already remove the largest redundant release compile bottlenecks.
- **Next Action When Scheduled**: Benchmark `quic-hy2`, `tls-stealth`, and WireGuard throughput + UPX binary sizes comparing `lto = true` vs `lto = "thin"` before considering any `[profile.release]` adjustment.

## 已关闭（作者不考虑 / Won't Do）

### 4. Fork-Specific Adaptation of Upstream `docker.yml` & Scheduled `nightly*.yml`

- **Status**: **作者不考虑（无需求，永久关闭 / Won't Do）**
- **Decision**: Per author confirmation (2026-12-13), this fork has no requirement for Docker Hub image publishing (`docker.yml`) or scheduled rolling nightly builds (`nightly.yml` / `nightly-release.yml`). Validated releases continue to publish directly via `core.yml` + `gui.yml` + `mobile.yml` -> `release.yml` on `codex/v4-trunk` tags; keep upstream workflow files untouched and do not schedule follow-up work for them.
