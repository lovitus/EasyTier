# Repository Agent Instructions

These are project invariants. Detailed commands belong in maintained scripts and
runbooks, not in this file.

## Start and ownership

- The canonical checkout is /Volumes/micron512g/code/easytier on codex/current.
  Start each task with: scripts/ensure-codex-worktree-current.sh --update
- Develop in a named branch/worktree created from the guarded codex/current. Never
  continue from an old release worktree.
- Stop on unexpected changes. Never reset, clean, force-push, drop stashes, or remove
  unpreserved work. Unrelated parallel worktrees do not block a release.
- After publication, record evidence with [skip ci], fast-forward codex/current, and
  remove obsolete clean worktrees.

## Development

- Batch related code, tests, platform configuration, generated files, dependency pins,
  examples, and pre-build documentation into one candidate.
- Do not compile EasyTier on the maintainer's Mac, and do not use private or local
  runners (including legacy `.160`). All builds, tests, and releases run on GitHub
  Actions workflows.
- GitHub Actions is not an edit-by-edit compiler: finish the complete cross-layer batch
  and run `scripts/pre-commit-check.sh` locally before committing and pushing.
- Treat the first non-zero exit as evidence. Preserve its command, exit code, and stderr,
  diagnose it, then retry. Never hide required failures.
- Documentation/evidence-only commits use [skip ci] and never invalidate an already
  built SHA.

## Normal release

The complete runbook is easytier/docs/release/release_operator.md.

- Freeze version, scope, release notes, manifest, matrix, and dependency pins before
  candidate validation. Any later build-affecting change creates a new candidate.
- Run local static/formatting gates (`scripts/pre-commit-check.sh`) before pushing;
  legacy `.160` remote builder preflight is retired, and all compilation/test gates run
  in GitHub Actions workflows.
- `scripts/release-operator.sh validate` reuses exact-SHA runs, waits for Linux/required
  Android candidates, then starts Core, GUI, Mobile, OHOS, and Test together.
- As soon as candidate artifacts exist, validate artifacts and Linux/Android devices
  while the five formal workflows run. Publication remains blocked until both lanes pass.
- A formal failure cancels active formal peers. Use retry only for a diagnosed
  infrastructure/flaky failure on the unchanged SHA; a source fix requires a new SHA.
- Never push evidence or wording changes to the frozen release ref between validation
  and Release. Append them after publication with [skip ci].
- Cross-platform prereleases use X.Y.Z-N with numeric N <= 65535.

## Workflow safety

- `scripts/release-operator.sh` is the normal entry point for workflow dispatch, retry,
  and Release; legacy builder sync/preflight subcommands are retired.
- Deployable optimized artifacts and CI verification come only from GitHub Actions
  workflows.
- Query workflow status and failed logs only through the maintained bounded-backoff
  helper scripts; never poll `gh run view` or `gh run list` in loops.
- Existing successful or active exact-SHA runs are always reused. Failed runs fail closed
  until retry or a new source SHA is chosen.
- Core, GUI, Mobile, OHOS, and Test are dispatched together after candidate success; do
  not serialize Core first.

## Validation safety

- Never put private hostnames, addresses, aliases, credentials, or raw logs in the
  repository, PRs, issues, release notes, or workflows.
- Use exact artifacts, explicit non-production ports, bounded processes, and scoped
  cleanup. Stop immediately on storms, unbounded growth, lost connectivity, or watchdog
  failures.
- Android validation prefers ADB/CDP/API automation. Screenshots and coordinate clicks
  are final evidence only. Wireless outage tests must schedule device-side Wi-Fi recovery
  before disconnecting ADB.
- Policy traffic evidence must come from a VPN-captured application UID, not the EasyTier
  app, ADB shell, or run-as.
- Performance reports identify both endpoints, SHA, transport/path, IP family, samples,
  CPU, and resource baseline. Do not infer WAN performance from single-runner namespaces
  or noisy mobile links.

## Domain-specific gates

- Before changing Leaf/policy behavior, inspect and cite the corresponding Mihomo source
  and tests under /Users/fanli/Documents/mihomo-rev; use sing-box where needed. Document
  intentional semantic differences and add parity tests.
- Before auditing a Cargo Git dependency, read its exact locked URL/SHA and inspect that
  revision, not a cache or default branch.
- Experimental hot-path changes require focused Rust benchmark evidence in GitHub Actions
  before production integration. A microbenchmark never replaces exact-artifact validation.
- Every release requires successful exact-SHA MIPS and MIPSel Core jobs and the atomic
  portability gate in easytier/docs/release/atomic_u64_portability_gate.md.
- Workflow success alone is not artifact proof. Verify checksums/build info, required
  sidecars, architecture, permissions/signatures, and one installed-artifact smoke before
  Release.
- `release.yml` owns the full formal-artifact download, extraction, compliance audit and
  release assembly on GitHub runners. Never download the complete Core/GUI/Mobile/OHOS
  matrix locally. Locally download only exact Linux/Android candidate artifacts required
  for device tests and one representative formal asset for the installed-artifact smoke.
