# Postponed Tasks

Items intentionally deferred from active batches to keep changes minimal, zero-regression, and low-diff against upstream (`EasyTier/EasyTier`).

## 待跟进延期项（Active Follow-Ups）

### 14. macOS NetworkExtension (`macos-ne`) FakeTCP Capability Advertisement Alignment

- **Status**: **延期（Deferred from `v4.0.0-14` external review, 2027-01-01）**
- **Context**: `v4.0.0-14` removed the unsafe `pnet_datalink::bpf` fallback on macOS (`easytier/src/socket/fake_tcp/netfilter/mod.rs`), making `macos-ne` return `io::ErrorKind::Unsupported` cleanly from `create_tun()`. However, `listeners.rs` / `protocol.rs` still gate FakeTCP capability advertisement solely on `cfg!(feature = "faketcp")`, allowing an explicit `faketcp://` listener on `macos-ne` builds to bind TCP before failing at dataplane creation.
- **Next Step**: Unify FakeTCP capability gating under a shared platform-and-feature predicate (`cfg!(all(feature = "faketcp", not(all(target_os = "macos", feature = "macos-ne"))))`) and align `fake_tcp/mod.rs` tests accordingly.

### 15. Discovery Endpoint (`?profile=...`) Override Propagation for L4Mux Eligibility

- **Status**: **延期（Pre-existing edge case noted in `v4.0.0-14` external review, 2027-01-01）**
- **Context**: When a manual discovery chain (`txt://`/`srv://`/`http://`) resolves to a `quic-hy2://` URL carrying a `?profile=hybrid-stream` query override while global flags remain `jitter-bbr`, `is_hybrid_stream_tunnel()` (`easytier-core/src/peers/conn/peer_conn.rs`) inspects the restored discovery `remote_addr` rather than the effective negotiated transport profile (and also checks the first `profile=` query param whereas `QuicHy2Profile::resolve` takes the last non-empty one).
- **Next Step**: Carry effective transport profile metadata on `TunnelInfo` / `Tunnel` independently of requested URL identity and align duplicate-query parsing.

### 16. Bootstrap Snapshot Deduplication for Distinct Query-Bearing Manual URLs

- **Status**: **延期（Pre-existing behavior noted in `v4.0.0-14` external review, 2027-01-01）**
- **Context**: `PeerManagerCore::live_outbound_peer_urls()` (`easytier-core/src/peers/peer_manager.rs`) currently deduplicates empty/root-path URLs by `(scheme, host, port)` without distinguishing transport-affecting query parameters (`?sni=`, `?stealth=`, `?profile=`). If two live manual connectors share host+port with different query overrides, snapshot persistence collapses them to one entry.
- **Next Step**: Include transport-affecting query parameters in the live-connector deduplication key while retaining rich-URL preference over bare cached listener URLs.

## 大概率不做（Low Priority / Likely Won't Do）

### 7. Multi-Connection / Multi-Port `tls-stealth://` Striping (`Peer` / `DirectConnector` / `easytier/src/tunnel/tls_stealth.rs`)

- **Status**: **大概率不做（Likely Won't Do，作者确认 2026-12-23）**
- **Context**: `tls-stealth://` currently rides a single outer TLS 1.3-over-TCP connection per `PeerConn`, making it subject to cross-flow TCP head-of-line blocking under physical packet loss when UDP/`quic-hy2` is completely blocked or severely QoS-throttled.
- **Decision**:
  1. **改动面过大、代码复用率过低**：即便不在 `tls_stealth.rs` 内部改线协议拆包，改为在 `Peer` 层做多 `PeerConn` 均衡，完整闭环仍需横跨 `Peer` 选路、`L4Mux`（TUN + SOCKS5 单流绑定）、`DirectConnector` 弹性扩缩容、`fast_ping` 判定及双端防 `2K` 建连竞态等 4–5 个核心模块（约 450–600 行），仅为 UDP 被彻底封死时的保底协议服务，逻辑几乎无法复用到其他传输协议，明显增加与上游的重放与维护成本。
  2. **调度策略收益受限（哈希碰撞 vs 批次轮询两难）**：静态流级哈希在少量并发大流场景下极易碰撞（如 `K = 4` 连接跑 4 条并发流，均匀落桶概率仅 `4! / 4^4 ≈ 9.4%`，超 90% 情况出现多条大流挤在同一连接而其他连接闲置）；改按新流 / Flowlet（发送间隙）批次轮询虽可避免碰撞且无乱序，但无法加速单条长流；而若在单条活跃 TCP 流内按包批次硬轮询，丢包弱网下缺乏接收端重排缓冲又会立即触发内层 TCP 乱序重传（加缓冲则会回到破坏向后兼容的重型线协议改动）。
  3. **Mesh 环境下多端口运维与资源膨胀**：固定多端口要求各节点在防火墙、云安全组与 NAT 上额外放行端口段，部署不便；自动随机开端口并互相通告在防火墙/NAT 环境下普遍不可达，且 Mesh Peer 数量增多时会引发端口与 FD 膨胀；退回同端口多连接则无法对抗运营商按目的端口的限速，且同样放大 Mesh 连接数、TLS 内存与心跳开销。
  4. **现有主备能力已满足核心需求**：主力 WAN 传输 `quic-hy2://` 在单 UDP 端口上原生无跨流 HoL 阻塞且已具备 QoS 容忍和自动 `fallover`；`tls-stealth://` 作为保底链路已具备 `L4Mux` 去双层拥塞、Linux BBR、`16 KiB` 写背压（`MAX_PENDING_TLS_WRITE_BYTES` + `TCP_NOTSENT_LOWAT`）与 `MpscTunnel` 稀疏流优先调度。
- **Revisit Trigger**: Only reconsider if production links suffer long-term full UDP blockage **and** live benchmarks prove single-connection `tls-stealth://` concurrency is a concrete bottleneck; if revisited, prefer minimal per-flow / flowlet round-robin over automatic mesh multi-port negotiation.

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

### 13. Shared Outbound `quic-hy2://` `Endpoint` Pool (`easytier/src/tunnel/quic_hy2/mod.rs`)

- **Status**: **确定不做（永久关闭 / Won't Do，作者确认 2026-12-26）**
- **Decision**: Audited during `v4.0.0-13` (`#4b`) and permanently closed (see [`docs/v4-performance-and-migration.md` Section 9.3](docs/v4-performance-and-migration.md#93-v400-13-b17ed41b-multi-sample-quic-hy2-evaluation-rejected-candidates--resource-reclamation-verification)). Client TLS/QUIC crypto configuration caching (`OnceLock<Arc<QuicClientConfig>>`, `#4a`) is already merged in `v4.0.0-13`, capturing the CPU/allocation savings cleanly with zero lifecycle coupling. Pooling outbound Quinn `Endpoint` instances across peers saves only ~1 UDP file descriptor per outbound peer while requiring an 8-dimensional isolation key (`BindDev::Auto` per-remote egress NIC selection, `StealthMode` + per-network `Salamander` PSK, IPv4 vs IPv6, `NetNS`, `socket_mark`, Android `VpnService::protect`, and instance boundaries) and introducing stale-socket recovery hazards on host roaming/interface changes as well as cross-peer blast-radius coupling if one socket rebinds or faults. Do not re-open.
