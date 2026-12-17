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

### 5. KDF Upgrade (`derive_key_128` / `derive_key_256` from `DefaultHasher` to BLAKE2b / HKDF) (`easytier-core/src/tunnel/encrypt/mod.rs`)

- **Status**: 待跟进（Pending Capability Negotiation）
- **Context**: `derive_key_128` and `derive_key_256` in `easytier-core/src/tunnel/encrypt/mod.rs` currently derive symmetric keys from `network_secret` using `std::collections::hash_map::DefaultHasher` (SipHash-1-3).
- **Why Deferred**: Changing the key derivation function unconditionally without a negotiated peer capability flag would immediately break encrypted mesh compatibility with all deployed `v2.x` / `v3` / `v4.0.0-9` peers.
- **Next Action When Scheduled**: Introduce a capability/version negotiation bit (or `PeerFeatureFlag`) so upgraded peers negotiate BLAKE2b/HKDF key derivation while preserving legacy `DefaultHasher` derivation when interoperating with `v2.x` / `v4.0.0-9` nodes.

### 6. Multi-Stream `ETQ2` Negotiation for Vanilla `quic://` (`easytier/src/tunnel/quic.rs`)

- **Status**: 待跟进（Pending Protocol Negotiation）
- **Context**: Vanilla `quic://` (`ETQ1`/v1) uses a single bidirectional QUIC stream (`open_bi` / `accept_bi`), which exposes multi-flow traffic on `quic://` to single-stream HoL blocking under packet loss.
- **Why Deferred**: Upstream `v2.x` `quic://` listeners only call `accept_bi()` once per connection; opening multiple QUIC streams without a negotiated protocol bump (`ETQ2`) would blackhole streams `2..N` against `v2.x` peers. Meanwhile, `quic-hy2://` (`--quic-hy2-profile hybrid-stream`) already provides multi-stream sharded QUIC for `v4` peers.
- **Next Action When Scheduled**: Design and negotiate an `ETQ2` capability/ALPN/version bump for `quic://` so `ETQ2`-capable pairs shard flows across multiple streams while retaining `ETQ1`/v1 single-stream fallback for `v2.x`.

### 7. Multi-Connection Flow-Sharded `tls-stealth://` Striping (`easytier/src/tunnel/tls_stealth.rs`)

- **Status**: 待跟进（Pending Protocol Design）
- **Context**: `tls-stealth://` currently rides a single outer TLS 1.3-over-TCP connection per `PeerConn`, making it subject to TCP head-of-line blocking under physical packet loss.
- **Why Deferred**: Striping flows across multiple TCP connections requires a multi-connection session pairing/multiplexing handshake that is wire-incompatible with 1:1 `tls-stealth` `v4.0.0-9` peers without protocol negotiation. Unthrottled `64 KiB` `MAX_PENDING_TLS_WRITE_BYTES` + `128 KiB` `TCP_NOTSENT_LOWAT`, contiguous `TlsChunkDrain` + `poll_write_vectored`, `32 KiB` / `16 KiB` `FramedReader` spare, idle-TX `flush_notifier`, and `MpscTunnel` sparse-flow DRR eliminate single-connection pipeline stalls on `tls-stealth`, while QoS-tolerant `quic-hy2` retention + prompt active-flow failback (`fallover`) keeps traffic on `quic-hy2` whenever UDP is alive.
- **Next Action When Scheduled**: Specify an opt-in multi-connection pairing token in `tls-stealth` Stream/Control auth if multi-TCP striping on UDP-blocked lossy paths becomes a priority.

### 8. `udp://` Linux `recvmmsg` / `sendmmsg` & `quic_proxy` / `kcp_proxy` GSO-Split Refactor

- **Status**: 待跟进（Pending Platform-Specific Optimization）
- **Context**: Plain `udp://`, `quic_proxy`, and `kcp_proxy` still transmit one UDP datagram per syscall rather than using Linux `recvmmsg` / `sendmmsg` or GSO segmentation.
- **Why Deferred**: Raw `mmsghdr` / GSO-split refactoring carries high platform-specific regression risk across Linux/macOS/Windows/BSD/Android/iOS, whereas `512`-slot `UDP_SESSION_QUEUE_CAPACITY`, fixing `WouldBlock` async handling, and batching `UdpSession` draining eliminate burst drops safely across all platforms.
- **Next Action When Scheduled**: Implement Linux-gated `recvmmsg` / `sendmmsg` batching behind an isolated socket trait benchmarked with NetNS loss/throughput tests.

### 9. `FakeTCP` Windows `windivert.rs` `.set_sniff()` -> Divert & `pnet.rs` Deep Refactor (`easytier/src/socket/fake_tcp/`)

- **Status**: 待跟进（Pending Windows Integration Runner）
- **Context**: `FakeTcp` Windows WinDivert `.set_sniff()` vs true packet diversion and `pnet.rs` backend cleanup remain outside the Linux/macOS validation scope.
- **Why Deferred**: Untestable locally or in Linux-only NetNS CI without a dedicated Windows Driver/Admin integration runner.
- **Next Action When Scheduled**: Schedule dedicated Windows Admin CI/hardware validation before refactoring `windivert.rs` and `pnet.rs`.

### 12. `quic-hy2` `PeerConn` `7s` `send_timeout` Kills the Tunnel Under Sustained `-P 4`+ WAN Saturation (Known Issue in `v4.0.0-11`)

- **Status**: 待跟进（Pending Fix — deferred to next batch per author, 2026-12-17）
- **Symptom (verified live on `v4.0.0-11` `deb0fd1b`, 37 trials)**: Under sustained 4+ parallel TCP flows saturating a high-throughput WAN `quic-hy2` path, the host logs `easytier_core::tunnel::mpsc: forward error e=Timeout(Elapsed(()))`, the `quic-hy2` `PeerConn` is torn down (`quic-hy2 connection lost` / `RouteError(None)`), and in-flight overlay TCP sessions on that tunnel receive `Connection reset by peer`. `quic-hy2` re-establishes within seconds.
- **Scope & Frequency**:
  - Reproduced on `-P 4` WAN saturation at `~20%–33%` per run across Linux `4.19`, `5.4`, and `6.7` hosts (not kernel-specific).
  - **`0%` reproduction** on `-P 1` / `-P 2`, same-DC LAN, `tls-stealth`-only tunnels, and normal production traffic (`0` occurrences in the last 5,000 production journal lines per hub before stress testing).
  - With default dual-tunnel peers (`quic-hy2,tls-stealth`) the node stays reachable (1–2 lost pings, worst case ~5 s); a `quic-hy2`-only peer loses the route for ~3–5 s until reconnect.
- **Root Cause**: `easytier-core/src/peers/conn/peer_conn.rs` `is_reliable_transport` grants the `30s` `send_timeout` to `tcp` / `tls-stealth` / `quic`, but `quic-hy2` falls into the UDP branch with `7s`. When QUIC congestion control legitimately back-pressures the `MpscTunnel` sink for >7 s under saturation, `PeerConn` treats it as a dead link and closes it.
- **Planned Minimal Fix (zero throughput risk)**: Add all `quic-hy2` profiles to `is_reliable_transport` so they use the same `30s` `send_timeout` as `tcp` / `tls-stealth` / `quic` (matching QUIC's `30s` idle timeout). **Do not** bundle `Hy2Bbr` changes or local TUN socket buffer caps (see rejected Item #11). Regression test: `quic_hy2_default_profile_peer_conn_tolerates_transient_backpressure_up_to_30s` (Red-verified on `deb0fd1b` in run `50015482673`; recreate it on the fix branch).
- **Evidence**: Live record (unredacted, private) `/Users/fanli/.codex/private/easytier-v4-next/v4_0_0_11_disconnect_severity.json`.

## 已关闭（作者不考虑 / Won't Do）

### 4. Fork-Specific Adaptation of Upstream `docker.yml` & Scheduled `nightly*.yml`

- **Status**: **作者不考虑（无需求，永久关闭 / Won't Do）**
- **Decision**: Per author confirmation (2026-12-13), this fork has no requirement for Docker Hub image publishing (`docker.yml`) or scheduled rolling nightly builds (`nightly.yml` / `nightly-release.yml`). Validated releases continue to publish directly via `core.yml` + `gui.yml` + `mobile.yml` -> `release.yml` on `codex/v4-trunk` tags; keep upstream workflow files untouched and do not schedule follow-up work for them.

### 10. Linux TUN `IFF_VNET_HDR` / `tun-rs` Software GSO/GRO Offload (Rejected Option B)

- **Status**: **永久放弃（负性价比，已落档 / Won't Do）**
- **Decision (2026-12-17)**: Rejected based on verified pre-`v4` postmortems ([`docs/archive/v3-legacy/lessons-learned-digest.md`](docs/archive/v3-legacy/lessons-learned-digest.md), reverted commits `7f679765` -> `35c81d5b`, `8b48153a` -> `95f32790`, `501116cd`) and documented in [`docs/v4-performance-and-migration.md` Section 9.1](docs/v4-performance-and-migration.md#91-rejected-option-b-linux-tun-iff_vnet_hdr--tun-rs-software-gsogro-offload): 64 KiB software GRO caused `-51%` WAN TCP regressions, `recvmmsg` added `+60%` single-packet CPU, legacy Linux `3.10` hosts lack support, and `v4` already uses `quinn-udp` underlay offload + `L4Mux` WAN TCP termination. Do not re-open.

### 11. `v4.0.0-12` Candidate `Hy2Bbr` 8-Phase Rewrite & `128 KiB` Local TUN Hairpin Buffer Cap (Rejected Option A)

- **Status**: **全部放弃并已清理分支（全线吞吐回退，已落档 / Won't Do）**
- **Decision (2026-12-17)**: Candidate branch `perf/v4-0-0-12-hy2-bbr-l4mux-candidate` (`6cd1d746`) was permanently abandoned and deleted after live back-to-back A/B benchmarks against `v4.0.0-11` (`deb0fd1b`) showed consistent throughput regressions (`-5.6%` to `-33.1%` on 0%-loss WAN due to `SO_RCVBUF = 128 KiB` collapsing `rcv_ssthresh` to `65,260 B` / `rwnd_limited = 55%–67%`, and `-20.2%` to `-38.8%` on 15%-loss WAN due to Quinn's single-`window()` `Controller` mismatch with Hysteria 2 BBRv1 pacing gains). Full redacted A/B record and root causes are archived in [`docs/v4-performance-and-migration.md` Section 9.2](docs/v4-performance-and-migration.md#92-rejected-option-a-v400-12-candidate-6cd1d746--hy2bbr-8-phase-rewrite--128-kib-local-tun-hairpin-buffer-cap).

