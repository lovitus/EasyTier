# Repository Agent Instructions

These are project invariants for the v4 upstream-aligned EasyTier trunk.

## Architecture Overview

- **`easytier-proto`**: Protobuf schemas and compile-time flag metadata (`annotations.proto` + `build/flags.rs`). Every field added to `common.Flags` must carry an `[(easytier.flag) = { ... }]` annotation (and a matching `api.manage.NetworkConfig` field when `form: true`), using reserved extension tag block `180..189` to remain conflict-free with upstream tags.
- **`easytier-core`**: Portable, WASI-compatible (`wasm32-wasip1`) mesh core owning peer management, routing, `TransportPriority` selection/upgrade hysteresis, conditional 1-hop transport-authenticated AEAD bypass, bounded RPC servers, single-binary SOCKS5 (`CONNECT` + RFC 1929 auth + `UDP ASSOCIATE`), and runtime bootstrap helpers. Never introduce OS sockets, `tokio::net`, or `unsafe` into `easytier-core`.
- **`easytier`**: Native host runtime, CLI, TUN/TAP data plane, socket protection/marking/interface binding, bootstrap peer snapshot persistence (`<state_dir>/bootstrap_peers_<instance>.json`), vanilla `quic://` (`ETQ1`/v1), and `quic-hy2://` (`easytier/src/tunnel/quic_hy2/`).

## `quic-hy2` Transport Invariants

- **Vanilla Compatibility**: Bare `-l 11010` expands only `IpScheme::VARIANTS` so default deployments remain 100% wire-compatible with upstream EasyTier. `quic-hy2` uses explicit scheme registration (default port offset `+4` -> `11014`).
- **Real TLS 1.3 `h3` + Active-Probe Decoy**: `quic-hy2` negotiates TLS 1.3 with `ALPN = "h3"` over ephemeral ECDSA P-256 certificates (configured `stealth_sni` CN/SAN, random 16-byte serial, rolling 90-day validity), opens the RFC 9114 unidirectional HTTP/3 Control Stream (`0x00 || SETTINGS`), and verifies mutual possession of length-prefixed `(network_name, network_secret)` on bidirectional Stream 0 using RFC 8446 / RFC 5705 TLS exporter keying material (`easytier-quic-hy2-v1`) with variable-length RFC 9114 GREASE (`0x21`) padding. Unauthorized clients or active censors receive a standard RFC 9114 / RFC 9204 HTTP/3 `HEADERS` (`:status=404`, `content-type=text/plain;charset=utf-8`) + `DATA` response on Stream 0 and graceful close with zero EasyTier bytes emitted.
- **Native Offload + Zero-Alloc Salamander**: `quic-hy2` binds native OS UDP sockets (2 MiB RX/TX target buffers, `SO_MARK`, Android `VpnService::protect`, physical egress interface binding to prevent default-route TUN self-capture) wrapped directly in `quinn-udp` (`UDP_SEGMENT`, `UDP_GRO`, Windows USO/URO, Apple `fast-apple-datapath` `sendmsg_x`/`recvmsg_x`). Optional `?stealth=salamander` / `--stealth-mode salamander` prepends a SplitMix64-whitened 8-byte per-segment salt and XORs a 32-byte `BLAKE2b-256(psk || salt)` keystream into a pre-allocated buffer while preserving uniform `segment_size + 8` GSO and in-place GRO stride unmasking.
- **Tuned BBR Default & Storm-Safe Brutal**: `quic_tx_mbps == 0` uses Quinn BBR; `quic_tx_mbps > 0` activates `BrutalController` with `smoothed_rtt` capped at `2 * min_rtt`, `4 / 5` pacer-gain cancellation, dynamic clamping to `min(local_tx_bps, peer_rx_bps) / active_conns`, and `0.5x` step-down on persistent congestion or `ack_rate < 0.5`.
- **1x Hardware AEAD Safety**: Inner payload encryption may only be skipped on direct 1-hop `Data` packets (`from_peer == local_peer && to_peer == conn_peer && forward_counter <= 1`) when `network_secret` is non-empty and the exact selected `PeerConn` completed mutual secret-bound `quic-hy2` TLS 1.3 authentication (`et-tls-auth-v1`, plus `NetworkSecretConfirmed` when Noise `--secure-mode` is active). Multi-hop relayed packets and non-`Data` control/proxy packets always retain inner encryption.

## Build, CI, and Portability Gates

- **GitHub Actions Only for Compilation**: Never run `cargo build`, `cargo check`, `cargo test`, or `cargo clippy` on local developer Macs or private runners. All compilation, clippy, feature-matrix (`cargo hack --each-feature`), WASI (`wasm32-wasip1`), and nextest suites run exclusively on GitHub Actions workflows.
- **Local Static Checks**: Run `rustup run 1.95 cargo fmt --all -- --check` and `rustup run 1.95 cargo metadata --format-version 1 --locked` locally before committing and pushing a complete cross-layer batch.
- **32-Bit Atomic Portability**: Use `atomic_shim::AtomicU64` / `AtomicI64` instead of `std::sync::atomic::AtomicU64` whenever 64-bit atomics are needed in crates built for `mips-unknown-linux-musl` and `mipsel-unknown-linux-musl`.
- **Failure Discipline**: Treat the first non-zero exit code as diagnostic evidence. Preserve command, exit code, and stderr; never mask required gates.

## Validation & Security Hygiene

- Never commit or post private hostnames, private/ISP IP addresses, SSH aliases, tokens, credentials, or unredacted logs in source code, tests, comments, issues, PRs, release notes, or workflows. Use RFC 5737 (`192.0.2.0/24`, `198.51.100.0/24`, `203.0.113.0/24`), RFC 3849 (`2001:db8::/32`), or loopback (`127.0.0.1`, `::1`) in tests and documentation.
- Stop immediately on unexpected dirty worktree changes; never `git reset --hard`, `git clean`, or force-push over unpreserved work.
