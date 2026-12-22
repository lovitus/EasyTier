# Postponed Tasks

Items intentionally deferred from active batches to keep changes minimal, zero-regression, and low-diff against upstream (`EasyTier/EasyTier`).

## 待跟进延期项（Active Follow-Ups）

### 7. Multi-Connection Flow-Sharded `tls-stealth://` Striping (`easytier/src/tunnel/tls_stealth.rs`)

- **Status**: 待评估（Pending Evaluation）
- **Context**: `tls-stealth://` currently rides a single outer TLS 1.3-over-TCP connection per `PeerConn`, making it subject to TCP head-of-line blocking under physical packet loss when UDP/`quic-hy2` is blocked or severely QoS-throttled.
- **Why Deferred**: Striping flows across multiple TCP connections requires a backward-compatible multi-connection session pairing/multiplexing handshake so `v4.0.0-9`/`v4.0.0-11` single-connection peers remain interoperable. Existing `tls-stealth` pipeline optimizations (`MAX_PENDING_TLS_WRITE_BYTES`, `TCP_NOTSENT_LOWAT`, contiguous `TlsChunkDrain` + `poll_write_vectored`, `MpscTunnel` sparse-flow DRR) already handle clean WAN paths well, and QoS-tolerant `quic-hy2` retention + `fallover` keeps traffic on `quic-hy2` whenever UDP works.
- **Next Action When Scheduled**: Evaluate concrete design, compatibility boundary, and ROI for opt-in 2–4 connection striping on UDP-blocked lossy WANs before deciding whether to implement.

## 大概率不做（Low Priority / Likely Won't Do）

### 3. Optional Release Profile `lto = "thin"` Throughput Benchmark Evaluation

- **Status**: **大概率不做（Likely Won't Do，作者确认 2026-12-21）**
- **Context**: Root `Cargo.toml` currently uses `[profile.release] lto = true` (Fat LTO) and `codegen-units = 1`.
- **Decision**: Preserving `lto = true` + `codegen-units = 1` guarantees 0% dataplane throughput or binary-size regression, while feature unification (`--features=embed,easytier/$FEATURES` in `core.yml`) and `rustup --profile minimal` already removed the largest release compile bottlenecks. Only revisit if release CI compile time becomes a real pain point, and never change without benchmarking `quic-hy2` / `tls-stealth` / WireGuard throughput + UPX sizes first.

## 已关闭（确定不做 / Won't Do）

### 1. Pre-existing `easytier-gui` ESLint Formatting & Rule Cleanup

- **Status**: **确定不做（永久关闭 / Won't Do，作者确认 2026-12-21）**
- **Decision**: Running `pnpm --dir easytier-gui lint:fix` would generate broad formatting diffs across upstream `easytier-gui/src/**` files, hurting future upstream replayability. Existing `vue-tsc --noEmit`, `vite build`, `easytier-web/frontend-lib` checks, and all 5 `easytier-gui` Vitest suites already provide the required CI gate.

### 2. Pre-existing Async Startup Race in `easytier-ios::tests::port_forward_patch_roundtrip`

- **Status**: **确定不做（不单独排期，随上游演进 / Won't Do，作者确认 2026-12-21）**
- **Decision**: Pre-existing upstream test race in `easytier-contrib/easytier-ios/src/lib.rs:738-749`; `tests::port_forward_echo_roundtrip_over_ring` in the same file already retries readiness and covers the same `PatchConfig` port-forward path in CI. Keep `--skip tests::port_forward_patch_roundtrip` and do not touch upstream `easytier-ios` solely for this test.

### 4. Fork-Specific Adaptation of Upstream `docker.yml` & Scheduled `nightly*.yml`

- **Status**: **确定不做（无需求，永久关闭 / Won't Do，作者确认 2026-12-13）**
- **Decision**: Per author confirmation (2026-12-13), this fork has no requirement for Docker Hub image publishing (`docker.yml`) or scheduled rolling nightly builds (`nightly.yml` / `nightly-release.yml`). Validated releases continue to publish directly via `core.yml` + `gui.yml` + `mobile.yml` -> `release.yml` on `codex/v4-trunk` tags; keep upstream workflow files untouched and do not schedule follow-up work for them.

### 5. KDF Upgrade (`derive_key_128` / `derive_key_256` from `DefaultHasher` to BLAKE2b / HKDF)

- **Status**: **确定不做（随上游演进 / Won't Do，作者确认 2026-12-21）**
- **Decision**: `v4` stealth transports (`quic-hy2`, `tls-stealth`) already rely on real TLS 1.3 + RFC 8446 EKM (and BLAKE2b-256 for Salamander), not `derive_key_128/256`. Adding a fork-only KDF negotiation bit increases upstream divergence while still forcing permanent legacy `DefaultHasher` retention for `v2.x`/`v3` interop; wait for upstream instead.

### 6. Multi-Stream `ETQ2` Negotiation for Vanilla `quic://` (`easytier/src/tunnel/quic.rs`)

- **Status**: **确定不做（永久关闭 / Won't Do，作者确认 2026-12-21）**
- **Decision**: Redundant with `quic-hy2://` (which already provides pure `DATAGRAM` + reliable `L4MuxTcp` shards + `hybrid-stream` for `v4` peers). Vanilla `quic://` (`ETQ1`) exists solely for upstream `v2.x` compatibility, and `v2.x` peers cannot speak `ETQ2`.

### 8. `udp://` Linux `recvmmsg` / `sendmmsg` & `quic_proxy` / `kcp_proxy` GSO-Split Refactor

- **Status**: **确定不做（永久关闭 / Won't Do，作者确认 2026-12-21）**
- **Decision**: Primary WAN traffic runs on `quic-hy2://` (already backed by `quinn-udp` `UDP_SEGMENT`/`UDP_GRO` offload). Historical benchmarks ([`docs/archive/v3-legacy/lessons-learned-digest.md`](docs/archive/v3-legacy/lessons-learned-digest.md)) confirmed unconditional `recvmmsg` increases single-packet syscall CPU by `+60%`, while raw `mmsghdr`/GSO-split carries high cross-platform regression risk across Linux/macOS/Windows/Android/MIPS.

### 9. `FakeTCP` Windows `windivert.rs` `.set_sniff()` -> Divert & `pnet.rs` Deep Refactor

- **Status**: **确定不做（永久关闭 / Won't Do，作者确认 2026-12-21）**
- **Decision**: Untestable without a dedicated Windows Driver/Admin CI runner, high risk on upstream code, and superseded by `tls-stealth://` for TCP-only stealth deployments.

### 10. Linux TUN `IFF_VNET_HDR` / `tun-rs` Software GSO/GRO Offload (Rejected Option B)

- **Status**: **确定不做（负性价比，已落档 / Won't Do，2026-12-17）**
- **Decision**: Rejected based on verified pre-`v4` postmortems ([`docs/archive/v3-legacy/lessons-learned-digest.md`](docs/archive/v3-legacy/lessons-learned-digest.md), reverted commits `7f679765` -> `35c81d5b`, `8b48153a` -> `95f32790`, `501116cd`) and documented in [`docs/v4-performance-and-migration.md` Section 9.1](docs/v4-performance-and-migration.md#91-rejected-option-b-linux-tun-iff_vnet_hdr--tun-rs-software-gsogro-offload): 64 KiB software GRO caused `-51%` WAN TCP regressions, `recvmmsg` added `+60%` single-packet CPU, legacy Linux `3.10` hosts lack support, and `v4` already uses `quinn-udp` underlay offload + `L4Mux` WAN TCP termination. Do not re-open.

### 11. `v4.0.0-12` Candidate `Hy2Bbr` 8-Phase Rewrite & `128 KiB` Local TUN Hairpin Buffer Cap (Rejected Option A)

- **Status**: **确定不做（全线吞吐回退，已落档 / Won't Do，2026-12-17）**
- **Decision**: Candidate branch `perf/v4-0-0-12-hy2-bbr-l4mux-candidate` (`6cd1d746`) was permanently abandoned and deleted after live back-to-back A/B benchmarks against `v4.0.0-11` (`deb0fd1b`) showed consistent throughput regressions (`-5.6%` to `-33.1%` on 0%-loss WAN due to `SO_RCVBUF = 128 KiB` collapsing `rcv_ssthresh` to `65,260 B` / `rwnd_limited = 55%–67%`, and `-20.2%` to `-38.8%` on 15%-loss WAN due to Quinn's single-`window()` `Controller` mismatch with Hysteria 2 BBRv1 pacing gains). Full redacted A/B record and root causes are archived in [`docs/v4-performance-and-migration.md` Section 9.2](docs/v4-performance-and-migration.md#92-rejected-option-a-v400-12-candidate-6cd1d746--hy2bbr-8-phase-rewrite--128-kib-local-tun-hairpin-buffer-cap).
