# Postponed Tasks

Items intentionally deferred from active batches to keep changes minimal, zero-regression, and low-diff against upstream (`EasyTier/EasyTier`).

## 1. Pre-existing `easytier-gui` ESLint Formatting & Rule Cleanup (Deferred from CI Optimization Batch)

- **Context**: `fast.yml` (`Fast Frontend & GUI`) and `test.yml` (`Test frontend & GUI`) now enforce `easytier-web/frontend-lib` Vitest + `test-network-config.mjs`, all 5 `easytier-gui` Vitest suites, `vue-tsc --noEmit`, `vite build`, and `easytier-web/frontend` build.
- **Why Deferred**: Enabling `pnpm --dir easytier-gui lint` (`@antfu/eslint-config`) as a hard CI gate currently fails on pre-existing upstream formatting/style issues in `easytier-gui/src/main.ts`, `easytier-gui/src/composables/backend.ts`, `easytier-gui/src/composables/mobile_vpn.ts`, and generated `easytier-gui/auto-imports.d.ts`. Auto-fixing them inside the CI workflow batch would create a broad source diff in `easytier-gui/src/**` unrelated to product changes.
- **Next Action When Scheduled**: Run `pnpm --dir easytier-gui lint:fix` in a dedicated GUI hygiene PR aligned with upstream formatting, add `auto-imports.d.ts` / `components.d.ts` ignores if appropriate, and then append `pnpm --dir easytier-gui lint` to `fast.yml` and `test.yml`.

## 2. Optional Release Profile `lto = "thin"` Throughput Benchmark Evaluation

- **Context**: Root `Cargo.toml` currently uses `[profile.release] lto = true` (Fat LTO) and `codegen-units = 1`.
- **Why Deferred**: Preserving `lto = true` + `codegen-units = 1` guarantees 0% dataplane throughput or binary-size change while feature unification (`--features=embed,easytier/$FEATURES` in `core.yml`) and `rustup --profile minimal` already remove the largest redundant release compile bottlenecks.
- **Next Action When Scheduled**: Benchmark `quic-hy2`, `tls-stealth`, and WireGuard throughput + UPX binary sizes comparing `lto = true` vs `lto = "thin"` before considering any `[profile.release]` adjustment.

## 3. Fork-Specific Adaptation of Upstream `docker.yml` / `nightly*.yml`

- **Context**: `.github/workflows/docker.yml`, `nightly.yml`, and `nightly-release.yml` remain upstream-aligned manual/main-branch workflows (`EasyTier/EasyTier` namespaces/secrets).
- **Why Deferred**: Fork `lovitus/EasyTier` publishes validated releases directly via `core.yml` + `gui.yml` + `mobile.yml` -> `release.yml` on `codex/v4-trunk` tags.
- **Next Action When Scheduled**: Only adapt registry targets/secrets if automated Docker Hub or rolling `nightly` prereleases are explicitly requested for the fork.
