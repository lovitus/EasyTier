# EasyTier v4 Architecture, Migration Reference & Performance Guide

> **Looking for hands-on installation & configuration recipes?** Start with the user guides: **[简体中文安装与配置指南](GUIDE_CN.md)** · **[English Installation & Configuration Guide](GUIDE.md)** · **[Documentation Index](README.md)**.

EasyTier `v4` (`v4.0.0-13+`, anchored on upstream `easytier-core` `v2.7.1`) delivers a single-binary, WASI-portable mesh core paired with dual real-TLS-1.3 stealth transports (`quic-hy2://` UDP with pure QUIC `DATAGRAM` + negotiated fragmentation + `0x4d` `L4Mux` shards, and `tls-stealth://` TCP on `:11014`), zero-config transparent WAN TUN TCP `L4Mux` termination (`et-l4-mux-tun-v1`), default `StealthFallback` (`auto`) zero-config backward compatibility (`:11010` TCP/UDP + `0xdeadbeef` STUN + hole-punching) alongside strict `--transport-priority stealth-first` lockdown, zero-maintenance automatic SNI and auto-rotating ephemeral certificates, optional `--stealth-fallback-addr` Trojan-style real-site splicing, High-BDP user-space `smoltcp` + `L4Mux` bypass, non-blocking high-BDP TUN/MPSC/UDP datapaths, full RFC 1928/1929 single-binary `SOCKS5` (`CONNECT` + password auth + `UDP ASSOCIATE`), and automatic `/dev/net/tun` fallback to `--no-tun`.

For archived `v3` (`origin/codex/archive/v3.0.16-legacy`, `cec4ad83`) historical notes and engineering postmortems, see [`docs/archive/v3-legacy/README.md`](archive/v3-legacy/README.md).

---

## 1. Key Capabilities in `v4` (Post-Realignment)

1. **3-State Transport Posture: Default `StealthFallback` (`auto`), Strict `StealthFirst` Lockdown & `Compatibility` (`v4.0.0-6+`)**:
   - **Default (`auto` / `""` / `stealth-fallback` -> `TransportPosture::StealthFallback`)**: Bare `-l 11010` and default CLI/GUI listeners bind 4 clean listeners: `quic-hy2://0.0.0.0:11014` (`11014/UDP`), `tls-stealth://0.0.0.0:11014` (`11014/TCP`), `tcp://0.0.0.0:11010` (`11010/TCP`), and `udp://0.0.0.0:11010` (`11010/UDP`) (+ `must_succeed: false` IPv6 `[::]` shadows when `enable_ipv6` is enabled; does not auto-bind `ws:11011`, `wg:11011`, `wss:11012` `CN=localhost`, `quic:11012`, or `faketcp:11013`). Outbound `DirectConnector` dials `quic-hy2://:11014` first, triggers `400ms` Happy-Eyeballs failover to `tls-stealth://:11014` if UDP is blocked, and falls back to `:11010` (`tcp`/`udp`, with a `60s` Phase-A cooldown on dead `:11014` targets) while keeping `0xdeadbeef` STUN and UDP/TCP hole-punching active for zero-config mixed `v2.x`/`v3`/`v4` and double-NAT interop.
   - **Strict Stealth Lockdown (`--transport-priority stealth-first` -> `TransportPosture::StealthFirst`)**: Binds **only** `quic-hy2://0.0.0.0:11014` + `tls-stealth://0.0.0.0:11014` (+ optional `[::]:11014`). Unmasked listeners (`:11010..11013`), `0xdeadbeef` STUN responders, and raw UDP/TCP hole-punching frames are suppressed, and `DirectConnector` + `--state-dir` snapshot restore strictly filter out unmasked schemes.
   - **Full Upstream Compatibility (`--transport-priority compatibility-first` -> `TransportPosture::Compatibility`)**: Expands full upstream `IpScheme::VARIANTS` (`tcp`, `udp`, `ws`, `wss`, `wg`, `quic`) + `:11014` stealth and promotes `default_protocol` first.
2. **Zero-Maintenance Dual Stealth Transports (`quic-hy2://` UDP & `tls-stealth://` TCP, `:11014` default)**:
   - **Auto-SNI, Auto-Rotating Ephemeral P-256 Certs & Hot-Reloaded PEM Overrides**: When neither `?sni=` nor `--stealth-sni` nor a domain literal is provided, both `quic-hy2` and `tls-stealth` deterministically derive a synthetic DNS SNI from `network_name` (`derive_auto_sni`) and generate an ephemeral ECDSA P-256 certificate (randomized non-midnight `not_before` backdate, +90d validity, automatic 30-day in-memory rotation). Custom `--stealth-cert-path` + `--stealth-key-path` PEM files are hot-reloaded whenever disk `mtime` changes (e.g. ACME renewals).
   - **`quic-hy2://` Real TLS 1.3 `h3` + Active-Probe `404` Decoy (`?stealth=h3`, default)**: Negotiates TLS 1.3 with `ALPN = "h3"`, opens the RFC 9114 unidirectional HTTP/3 Control Stream (`0x00 || SETTINGS`), and performs mutual secret-bound RFC 5705/8446 TLS exporter (`easytier-quic-hy2-v1`) authentication on Stream 0 with variable-length RFC 9114 GREASE (`0x21`) padding. Unauthorized probes receive a compliant HTTP/3 `404 Not Found` (`HEADERS` + `DATA`) response and clean `H3_NO_ERROR` close with zero EasyTier frames emitted.
   - **`tls-stealth://` Real TLS 1.3 TCP (`ALPN = "h2", "http/1.1"`), Anti-Slowloris Supervisor & Optional `--stealth-fallback-addr`**: Negotiates TLS 1.3 over TCP and verifies mutual possession of `(network_name, network_secret)` via `ETS\x01` random-nonce HMAC-SHA256 bound to RFC 5705/8446 TLS exporter (`easytier-tls-stealth-v1`) with variable padding. Data plane splits OS read/write socket halves outside the `rustls` lock, stages multi-record TLS output into a contiguous `BytesMut` via `TlsChunkDrain` (zero per-record `Bytes::copy_from_slice` heap copies) with `MAX_PENDING_TLS_WRITE_BYTES = 64 KiB` (matching `MpscTunnel`'s `64 KiB` flush batch, paired with `128 KiB` `TCP_NOTSENT_LOWAT` so in-flight `cwnd` scales to full high-BDP WAN windows without multi-megabyte unsent `sk_write_queue` FIFO bufferbloat) flushed via `RuntimeTcpSocket::poll_write_vectored`, uses a `32 KiB` `FramedReader` spare buffer (`16 KiB` on 32-bit/WASI), wires `SharedTlsSession::flush_notifier` through `TunnelWrapper::with_flush_notifier` into `MpscTunnel` so idle-TX `KeyUpdate`/`CloseNotify` control frames flush promptly during unidirectional RX, negotiates Linux `TCP_CONGESTION = "bbr"` best-effort on tunnel sockets, and guards inbound handshakes with a two-stage `TlsStealthAdmissionSupervisor` (`256` cap, per-IP `/32`/`/64` cap `8`, `3s` TLS timeout, `10..15s` jittered post-TLS wait with `192` high-watermark FIFO eviction; `10s` outbound dial timeout in `DirectConnector`/`ManualConnector`). Unauthenticated probes receive compliant RFC 9113 H2 (`SETTINGS` + `GOAWAY` / `404`) or RFC 9110 H1 (`Date` header, `400`/`404`/`408`) decoys, or — when `--stealth-fallback-addr <host:port>` / `?fallback=<host:port>` is configured — are transparently spliced to a local real web server (`nginx`/Caddy). *(Note: L7 TLS-terminating CDNs/reverse-proxies in front of `tls-stealth://` are unsupported because outer TLS termination breaks EKM session binding; use L4 TCP SNI passthrough or `--stealth-fallback-addr`.)*
   - **Zero-Allocation 8-Byte Salamander + Universal GSO Fallback (`?stealth=salamander`)**: Prepends a SplitMix64-whitened 8-byte per-segment salt and XORs `BLAKE2b-256(psk || salt)` using thread-local scratch (`RefCell<Box<[u8; 65_536]>>`, lock-free across `try_send`), compacts `< 8 B` dropped RX slots in `poll_recv`, sets `EndpointConfig::max_udp_payload_size(1464)` while `SalamanderUdpSocket::poll_recv` dynamically expands RX buffers to `1472` (`ENDPOINT_MAX_UDP_PAYLOAD`) whenever Quinn supplies `< 1472 B` slices before unmasking and stripping the 8-byte salt, and subtracts 8 bytes from `ENDPOINT_MAX_UDP_PAYLOAD` (`1464`) and IPv4/IPv6 PMTU bounds (`1436` / `1416`) so `segment_size + 8` preserves kernel GSO/GRO without IP fragmentation. **Both** `h3` and `salamander` sockets use a GSO-fallback `AsyncUdpSocket::try_send` wrapper that latches GSO off and retries unsegmented inline if a middlebox or virtual NIC rejects `UDP_SEGMENT` (`EIO`/`EINVAL`/`EMSGSIZE`/`EOPNOTSUPP`/`ENOPROTOOPT`).
   - **Tuned `Hy2BbrController` Default, Pure-Datagram `quic-hy2` (`v4.0.0-11`), Transparent WAN TUN TCP `L4Mux` & Storm-Safe Brutal**: `--quic-tx-mbps 0` (default) uses round-based delivery-rate `Hy2BbrController` (`initial_window = 32 * 1444` with drain-gated smooth-paced `Drain` and loss-resilient pacing, replacing Quinn's `Bbr` to avoid immediate `ProbeRtt`, single-packet BW noise, and isolated-drop Startup exit) with unified full-BDP windows (`set_send_window` `2 * smoothed_cwnd + 64 KiB` clamped to `[512 KiB, 16 MiB]`, `16 MiB` conn receive, `8 MiB` stream receive, `4 MiB` datagram recv / `2 MiB` datagram send, `8 MiB` `quic-hy2` OS UDP buffers with `4M -> 2M -> 1M -> 512K -> 256K` fallback alongside a `2 MiB` `sys_tuning` warning floor, `allow_spin(false)`, `OnceLock<Arc<QuicClientConfig>>`, and `set_priority(10)` on Stream 0 + H3 control stream). Default `--quic-hy2-profile ""` / `"auto"` resolves to `jitter-bbr` (`packet_threshold = 6`, `time_threshold = 1.25`, `AckFrequencyConfig(1, 10ms, 3)`, `initial_mtu = 1200`, `min_mtu = 1200`, `black_hole_cooldown = 30s`, 100% wire-compatible with `v4.0.0-2`), routing all L3 `Data` packets over pure QUIC `DATAGRAM` (with EKM-bound `et-hy2-cap-dgram-frag-v1` negotiated 16-byte fragmentation/reassembly up to 64 fragments when packets exceed PMTU) while routing `L4MuxTcp` across `16` dedicated `ET_L4MUX_STREAM_MAGIC` (`0x4d`) reliable unidirectional QUIC shards (`max_concurrent_uni_streams(64)`, sequential `stream_id.wrapping_add(epoch)` shard key, `HybridShard` with per-shard `pending_shard_pkt` backpressure and lazy reopening). Opt-in `hybrid-stream` additionally shards raw L3 TCP `Data` onto `16` `0x54` streams and routes `Ping`/`Pong` over Stream 0. To eliminate TCP-over-TCP/QUIC double-congestion collapse on lossy WAN links with zero new config flags, `v4.0.0-11` introduces zero-config transparent WAN TUN TCP `L4Mux` termination (`et-l4-mux-tun-v1` + `PacketType::DataWithL4MuxSrcModified = 24`): on `quic-hy2` and `tls-stealth` WAN links (`>= 20ms` RTT or `>= 5%` loss) where both peers advertise `et-l4-mux-tun-v1`, outbound TUN TCP flows lazily initialize the local proxy listener on first eligible SYN and ride reliable `L4MuxTcp` streams with responder reverse-NAT preserving the client's virtual IP and bounded dedicated/shared-TUN shutdown flush barriers (automatically bypassed on LAN `< 20ms` 0% loss, or when `--no-tun` / `--enable-kcp-proxy` / `--enable-quic-proxy` is active). `QuicHy2PacketSink` and `QuicHy2DatagramBypassSink` drive lossy `Data` datagrams with `conn.send_datagram_wait` backpressure above `DATAGRAM_SEND_BUFFER_BYTES` (preventing silent Quinn head-drops) and route `Ping`/`Pong` over `send_datagram` when `!profile.is_hybrid_stream()`. Setting `--quic-tx-mbps <N>` (or peer `quic_rx_mbps > 0` when local `--quic-accept-peer-rx-mbps > 0` / `?accept_peer_rx_mbps=`) activates `BrutalController` (`DynamicHy2Controller`) with `4/5` pacer-gain cancellation, `2 * min_rtt` bufferbloat clamping, `BrutalActivityPool` active-bulk-sender tracking + CAS `record_tx_bytes`, smooth `0.65..0.45` loss taper, unified `bits_per_sec_to_bytes_per_sec` `peer_rx_bps` bounding (`(local_bps / active_senders).min(peer_rx_bps)`), and held `0.5x` step-down under severe loss. *(Vanilla `quic://` (`ETQ1`/v1) likewise uses `[256K,+64K,16M]` / `16 MiB` conn / `8 MiB` stream windows and `256` `QuicUdpSessionSocket` ring slots, eliminates `Box::pin` in `QuicUdpSessionPoller`, and rejects malformed `TransportParameters` with `TRANSPORT_PARAMETER_ERROR` instead of panicking.)*
   - **1x Hardware AEAD on Direct 1-Hop Data/L4Mux**: Direct 1-hop `Data`, `L4MuxTcp`, and `L4MuxUdp` packets (`from_peer == local_peer && to_peer == conn_peer && forward_counter <= 1`) over mutually secret-authenticated `quic-hy2` or `tls-stealth` links (`et-tls-auth-v1`, plus `NetworkSecretConfirmed` under Noise `--secure-mode`) skip redundant inner software AEAD; multi-hop relayed packets and control/proxy traffic always retain inner end-to-end encryption.
3. **Simplified `--transport-priority`, QoS-Resilient `quic-hy2` Retention, Fast Failback (`fallover`) & Legacy `2.6.9` `L4Mux` Guard**:
   - Replaces the complex `wan:...;lan:...` scope DSL with 5 clear presets (`auto`, `stealth-first`, `stealth-fallback`, `speed-first`, `compatibility-first`) plus ordered comma-separated protocol lists (e.g., `quic-hy2,tls-stealth,tcp,udp`), while retaining `15s`–`300s` traffic-gated upgrade cooldown backoff (`1s`–`60s` exponential manual reconnect backoff), `15s` stabilization hysteresis, QoS-tolerant `quic-hy2` retention (tolerating normal UDP loss/QoS up to `< 50%` and only failing over on `>= 4` consecutive missed pongs or severe `>= 70%` / `>= 50% + >= 2` collapse), **prompt active-flow failback (`fallover`)** within `~1–2s` (`2` consecutive `1s` `fast_ping` pongs on a 20-sample window) without waiting for `120s` flow idle timeout, and `L4Mux` Tag-12 suppression for `<= 2.6.x` / `3.0.x` legacy peers.
4. **Constrained-Container `/dev/net/tun` Auto-Fallback & High-BDP `SOCKS5` / `L4Mux`**:
   - On unprivileged LXC/Docker containers where `/dev/net/tun` is missing or returns `EPERM`/`EACCES`/`ENODEV`/`EOPNOTSUPP`, `easytier-core` automatically latches `--no-tun` + user-space `smoltcp` instead of aborting startup.
   - Single-binary `--socks5 <PORT>` (or TOML `socks5_proxy = "socks5://[user:pass@]ip:port"`) provides RFC 1928/1929 authentication, `64 KiB` streaming buffers, `L4_MUX_INITIAL_RX_WINDOW = 4 MiB` (`1 MiB` window update threshold, `PollSender` + `poll_write_vectored`) with `L4MUX_DATA_MAX_SLOTS = 128`, `1 MiB` `smoltcp` stream windows (with `< 512 MiB` physical RAM / 32-bit / WASI low-memory guard at `256 KiB` + `64`-socket cap), `assembler-max-segment-count-32`, prompt `RST` -> `ConnectionRefused` detection, and `UDP ASSOCIATE` with non-blocking DNS caching and domain resolution (`ATYP=0x03`).
5. **High-BDP Non-Blocking Core Datapath, Lock-Free Unix TUN & Classic Transport Fixes (`v4.0.0-9+`)**:
   - **Sized Channels + Per-Peer Fairness + `FqCodelScheduler` DRR Fairness**: `host_packet_channel` is `4096` slots with `MetricName::NicChannelDrops` + rate-limited `warn!` (never blocking `PeerPacketRouter`); `create_packet_recv_chan` is `1024` slots batch-drained up to `32` envelopes in `PeerPacketRouter::run`; `MpscTunnel` sets `ORDINARY_QUEUE_CAPACITY = 64` and `NETWORK_QUEUE_SLOTS = 2048` with `TrackedSlotPermit` per-peer fairness cap (`NETWORK_QUEUE_SLOTS / 2`) and **`FqCodelScheduler`** sparse-flow DRR round-robin (with CoDel packet dropping disabled by default on `PeerConn` so inner TUN TCP never suffers premature user-space drops during high-BDP BBR ramp-up).
   - **Lock-Free Unix TUN & Strict 1-Packet-Per-Write Invariant**: Unix TUN devices (`create_dev` and `create_dev_for_mobile`) wrap `tun::platform::Device` directly in `Arc<tokio::io::unix::AsyncFd<tun::platform::Device>>` (eliminating `BiLock<AsyncDevice>` RX/TX contention), batch-drain up to `64` packets per wakeup via `UnixTunSink` issuing **strictly 1 `send()` syscall per IP packet** (never coalescing multiple TUN packets into `writev`), and validate spare capacity + `infer_proto` bounds on `TunStream::poll_next`.
   - **Classic Tunnels, Crypto & Hot-Path**: `RingCipher` (`ring-crypto`) is preferred over zero-heap-alloc `OpenSslCipher` (`[u8; 2048]` stack scratch); `DefaultCompressor` and `Route` provide sync fast-paths; `UDP_SESSION_QUEUE_CAPACITY` scales to `512` with `MetricName::UdpSessionDrops` wired directly into `StatsManager` (`udp_session_drops`) and async `WouldBlock` handling; `ws`/`wss` bound inbound upgrades (`<= 64` concurrent) and cache TLS configs; `wg` retransmits handshake init and releases `Mutex<Tunn>` before `.await`; `FakeTcpSocket` segments writes to `<= MSS`; `FEC` batches `sink.feed()` + `sink.flush()`; `SecureDatagramSession` resists 10-packet spoof DoS; and `sys_tuning` recognizes `bbr`/`bbr2`/`bbr3`/`bbrplus` while warning if Linux `SO_RCVBUF`/`SO_SNDBUF` clamping falls below `requested / 2`.

---

## 2. Exhaustive `v3` (`cec4ad83`) -> `v4` Migration Inventory

Every custom `v3` (`origin/codex/archive/v3.0.16-legacy`, `cec4ad83`) feature, sidecar, workspace crate, CLI flag, environment variable, TOML key, protobuf field/RPC, Cargo feature, and helper script is classified below into the four migration categories:

- **`deprecated/removed`**: Intentionally eliminated from `v4` code, schemas, and packaging.
- **`no longer available`**: Capabilities present in `v3` with no drop-in runtime equivalent in `v4`.
- **`modified`**: Flags, protocols, or components carried forward with changed defaults, types, or semantics.
- **`simplified/replaced`**: Complex or manual `v3` mechanisms replaced by streamlined `v4` equivalents.

### 2.1 Sidecar Binaries, Workspace Crates, Bundled Assets & Platform Bridges

| `v3` Component (`cec4ad83`) | Category | `v4` Status & Migration Path |
| --- | --- | --- |
| `easytier-leaf-worker` binary & `easytier-policy` crate (`easytier-policy/`, `easytier/src/policy_proxy/*`) | `deprecated/removed` | Removed completely. EasyTier `v4` is a single static `easytier-core` binary. Chain external policy routers (`Mihomo`, `sing-box`, `xray`) via standard `SOCKS5` (`--socks5 <PORT>` / `socks5_proxy`). |
| `easytier-mihomo` sidecar & supervisor (`easytier/src/mihomo.rs`, `easytier/resources/mihomo/*`) | `deprecated/removed` | Removed completely. Run external `Mihomo` / `Clash.Meta` independently and point its outbound to EasyTier's `SOCKS5` listener. |
| `easytier-gost` & `easytier-gost-guardian` (`easytier/src/gost.rs`, `easytier/resources/gost/*`, `easytier-socks-egress/src/bin/easytier-gost-guardian.rs`) | `deprecated/removed` | Removed completely. UDP/TCP egress over the mesh is handled natively inside `easytier-core` (`--socks5` / `socks5_proxy` with RFC 1928 `UDP ASSOCIATE`). |
| `easytier-hev-socks-egress` & `easytier-socks-egress` crate (`easytier-socks-egress/`, `easytier/src/managed_child.rs`) | `deprecated/removed` | Removed completely along with `hev-socks5-tunnel` in-process/sidecar bridging. |
| Embedded Zashboard & GPL GeoIP/GeoSite assets (`easytier/resources/zashboard/*`, `easytier/resources/policy-rule-data/{geoip-lite.dat,geosite.dat,METACUBEX-GPL-3.0.txt}`) | `deprecated/removed` | Removed completely (`~6 MiB` embedded assets & GPL bundle eliminated). |
| Android `policy-probe` instrumentation (`easytier-gui/src-tauri/gen/android/policy-probe/*`) | `deprecated/removed` | Removed with the embedded `Leaf`/`HEV` dual-TUN mobile runtime. |
| Embedded rule-based policy-routing & GeoIP/GeoSite subscription downloads (`reqwest` rule-data fetcher, YAML/Mihomo inline config engine) | `no longer available` | EasyTier `v4` does not download or evaluate Clash/Leaf rule subscriptions inside `easytier-core`; use an external router (`Mihomo` / `sing-box`) chained over `SOCKS5`. |
| Multi-process Android/Desktop sidecar IPC (`hev-socks5-tunnel` + `leaf` socket bridge, `:11080..11082` internal relays) | `no longer available` | Replaced by single-process `easytier-core` (`-81%` to `-86%` FDs, `~90%` lower peak RSS). |
| Vendored third-party forks (`third_party/kcp-sys`, `third_party/netstack-smoltcp`, `third_party/quinn-udp`) | `simplified/replaced` | Replaced by upstream crates (`smoltcp 0.14.0`, `quinn-udp 0.5.16` with `fast-apple-datapath`, `EasyTier/kcp-sys`). |

### 2.2 Transports, Stealth Wire Formats, Offload & NAT Traversal

| `v3` Transport / Mechanism (`cec4ad83`) | Category | `v4` Status & Migration Path |
| --- | --- | --- |
| `v3` `stealth.rs` outer rolling-window AEAD/HMAC gate (`--stealth-mode` bool + `--stealth-protocols` over `udp,tcp,faketcp,quic,wg,ws,wss`) | `no longer available` | The custom pre-auth rolling-window wrapper on arbitrary vanilla schemes is gone (eliminates `v3` double software AEAD bottleneck `~87 Mbps`). Replaced by `quic-hy2://` (UDP) and `tls-stealth://` (TCP). |
| `quic-brutal://host:port?tx_mbps=N` / `?tx_bps=N` URL scheme (`easytier/src/tunnel/quic_brutal.rs`) | `no longer available` | Standalone `quic-brutal://` scheme is removed. Brutal congestion control is now integrated into `quic-hy2://` (`--quic-tx-mbps N --quic-rx-mbps M` or `?tx_mbps=N&rx_mbps=M`). |
| `IpScheme::Veth` / Linux `veth` NIC backend (`easytier/src/instance/linux_veth.rs`) | `no longer available` | Separate `veth` backend is removed; use standard kernel TUN (with `linux_tun_offload` removed in favor of upstream `tun-easytier`) or `--no-tun` + `smoltcp`. |
| Bare `-l 11010` / default listener expansion | `modified` | In `v3` (and early `v4.0.0-1`), bare `-l 11010` expanded vanilla `tcp://:11010`, `udp://:11010`, `ws://:11011`, `wss://:11012`, `wg://:11011`, `quic://:11012`. In `v4.0.0-6+` default `auto` (`StealthFallback`), bare `-l 11010` binds the 4 clean listeners `quic-hy2://0.0.0.0:11014`, `tls-stealth://0.0.0.0:11014`, `tcp://0.0.0.0:11010`, and `udp://0.0.0.0:11010` (+ optional `[::]` shadows). Pass `--transport-priority stealth-first` to bind **only** `:11014` (`quic-hy2` + `tls-stealth`), or `--transport-priority compatibility-first` to expand full upstream `IpScheme::VARIANTS`. |
| `quic-hy2://` & `tls-stealth://` SNI & TLS certificate setup | `simplified/replaced` | Early `v4` fell back to hardcoded `www.cloudflare.com` and lacked custom PEM cert/key paths. `v4.0.0-6+` uses deterministic `derive_auto_sni(network_name)` + auto-rotating ephemeral ECDSA P-256 certs with zero configuration, while supporting `?sni=`, `--stealth-sni`, hot-reloaded `--stealth-cert-path` / `--stealth-key-path`, and `--stealth-fallback-addr` (`?fallback=`) on `tls-stealth`. |
| STUN (`0xdeadbeef` TID) & UDP/TCP hole punching | `modified` | Enabled in default `auto` (`StealthFallback`) and `compatibility-first` for zero-config double-NAT traversal and legacy interop; suppressed in `--transport-priority stealth-first` (`StealthFirst` posture omits `0xdeadbeef` TID and drops passive `0xdeadbeef` STUN & raw `HolePunch` packets/RPCs). UPnP/NAT-PMP maps `quic-hy2://` listeners (preserving `?stealth=salamander`). |
| `DirectConnector` candidate selection & downgrade protection | `modified` | Ranks `quic-hy2` -> `400ms` Happy-Eyeballs `tls-stealth` first under `auto` (`StealthFallback`, with 60s Phase-A cooldown before falling back to `:11010`), and hard-filters `GetIpListResponse.listeners` via `priority.allows_auto_dial(scheme)` under `stealth-first` so spoofed `tcp://`/`quic://` advertisements cannot downgrade a locked-down node. |
| Physical NIC GSO/GRO offload vs stealth (`quic-hy2`) | `modified` | Prioritizes stealth correctness: Salamander clamps `ENDPOINT_MAX_UDP_PAYLOAD` (`1464`) and IPv4/IPv6 PMTU bounds (`1436`/`1416`) by `-8` bytes; **both** `h3` and `salamander` wrap `AsyncUdpSocket::try_send` to latch GSO off and retry unsegmented inline on `EIO`/`EINVAL`/`EMSGSIZE` when `segment_size.is_some()`. |
| `underlay_guard.rs` (`underlay_candidate_guard` / `underlay_exclude_cidrs`) | `simplified/replaced` | Replaced by unconditional core overlay-route loop filtering in `DirectConnector` + physical egress interface binding (`--bind-device` / `get_default_physical_interface`) and `SO_MARK` (`--socket-mark`). |

### 2.3 CLI Flags & Environment Variables (`easytier-core`)

| `v3` CLI Flag & Env Var (`cec4ad83`) | Category | `v4` Equivalent / Action |
| --- | --- | --- |
| `--policy-config` (`ET_POLICY_PROXY_CONFIG`) | `deprecated/removed` | Removed. Use `--socks5 <PORT>` / `socks5_proxy` with an external router (`Mihomo` / `sing-box`). |
| `--policy-leaf-executable` (`ET_POLICY_LEAF_EXECUTABLE`) | `deprecated/removed` | Removed (`easytier-leaf-worker` eliminated). |
| `--policy-outbound-interface` (`ET_POLICY_OUTBOUND_INTERFACE`) | `deprecated/removed` | Removed. Underlay egress binding is controlled by `--bind-device` (`ET_BIND_DEVICE`) and `--socket-mark` (`ET_SOCKET_MARK`). |
| `--policy-leaf-tun-fast-path` (`ET_POLICY_LEAF_TUN_FAST_PATH`) | `deprecated/removed` | Removed. |
| `--nic-backend <tun\|veth\|auto>` (`CliNicBackend`; `ET_NIC_BACKEND` shim) | `deprecated/removed` | Removed from CLI/clap (hidden no-op shim also removed in `v4` M2). Replaced by automatic `/dev/net/tun` probe -> `--no-tun` + `smoltcp` fallback (`simplified/replaced`); `veth` backend is `no longer available`. |
| `--underlay-candidate-guard` (`ET_UNDERLAY_CANDIDATE_GUARD`) | `deprecated/removed` | Removed; built-in overlay self-capture protection is always active. |
| `--underlay-exclude-cidrs` (`ET_UNDERLAY_EXCLUDE_CIDRS`) | `deprecated/removed` | Removed. |
| `--stealth-window-secs` (`ET_STEALTH_WINDOW_SECS`) | `deprecated/removed` | Removed (no rolling time-window gate in `quic-hy2://`; TLS 1.3 EKM binds directly to session handshake). |
| `--stealth-protocols` (`ET_STEALTH_PROTOCOLS`) | `deprecated/removed` | Removed. Stealth wire framing applies specifically to `quic-hy2://` (`--stealth-mode`). |
| `--disable-legacy-udp-hole-punch` (`ET_DISABLE_LEGACY_UDP_HOLE_PUNCH`) | `deprecated/removed` | Removed. Unmasked UDP/TCP hole punching is suppressed automatically under `--transport-priority stealth-first`. |
| `--disable-p2p-storm-throttle` (`ET_DISABLE_P2P_STORM_THROTTLE`) | `deprecated/removed` | Removed; storm-safe exponential upgrade cooldowns (`60s..3600s`) are always enabled. |
| `--stealth-mode` (`ET_STEALTH_MODE`) | `modified` | Changed from `bool` (`true` default in `v3` requiring `--secure-mode`) to `string`: `""` / `"auto"` / `"h3"` (default TLS 1.3 HTTP/3 + RFC 9114 404 decoy) or `"salamander"` (adds 8-byte BLAKE2b UDP whitening). Independent of Noise `--secure-mode`. |
| `--transport-priority` (`ET_TRANSPORT_PRIORITY`) | `simplified/replaced` | Complex `"wan:...;lan:...;global:..."` scope DSL replaced by presets (`auto` [default, `StealthFallback`], `stealth-first` [`:11014`-only lockdown], `stealth-fallback`, `speed-first`, `compatibility-first`) or comma-separated scheme list (e.g. `quic-hy2,tls-stealth,tcp,udp`). Legacy scoped strings still parse with a deprecation warning by flattening into an ordered list. |
| `--default-protocol` (`ET_DEFAULT_PROTOCOL`) | `modified` | Retained in schema (`default: "tcp"`), while `auto` (`StealthFallback`) and `stealth-first` prioritize `quic-hy2` -> `tls-stealth`. Used to promote rank 0 when `--transport-priority compatibility-first` is selected. |
| `--socks5 <PORT>` (`ET_SOCKS5`) | `modified` | Native single-binary SOCKS5 server inside `easytier-core` (`CONNECT` + RFC 1929 auth via TOML `socks5_proxy` URL userinfo + RFC 1928 `UDP ASSOCIATE`), replacing `easytier-socks-egress` / `hev`. |
| *(New in `v4`)* `--stealth-sni <HOST>` (`ET_STEALTH_SNI`) | `simplified/replaced` | Optional SNI override for `quic-hy2://` and `tls-stealth://` (default uses deterministic `network_name`-bound auto-SNI; overridden by URL `?sni=`). |
| *(New in `v4`)* `--stealth-cert-path <PATH>` / `--stealth-key-path <PATH>` | `simplified/replaced` | Optional paired PEM certificate chain and private key for `quic-hy2` and `tls-stealth` listeners (hot-reloaded on disk `mtime` change; empty default generates auto-rotating ephemeral ECDSA P-256 certs). |
| *(New in `v4.0.0-6`)* `--stealth-fallback-addr <HOST:PORT>` (`ET_STEALTH_FALLBACK_ADDR`; URL `?fallback=`) | `simplified/replaced` | Optional Trojan-style transparent bidirectional splice of unauthenticated `tls-stealth://` probes to a local web server (e.g. `127.0.0.1:8080`). |
| *(New in `v4`)* `--quic-tx-mbps <N>` / `--quic-rx-mbps <M>` / `--quic-accept-peer-rx-mbps <C>` | `modified` | Replaces `quic-brutal://?tx_mbps=N`. `0` (default) uses `Hy2BbrController`; `>0` enables storm-safe `BrutalController` bounded by peer `rx_mbps`; `--quic-accept-peer-rx-mbps > 0` (`0` default, or `?accept_peer_rx_mbps=`) opts in to dynamic `Hy2Bbr -> Brutal` downlinks triggered by peer `--quic-rx-mbps`. |
| *(New in `v4`)* `--quic-hy2-profile <PROFILE>` (`ET_QUIC_HY2_PROFILE`; URL `?profile=`) | `simplified/replaced` | Selects `quic-hy2` transport tuning: `""` / `auto` -> `jitter-bbr` (finalized default, pure QUIC `DATAGRAM` for L3 `Data` + negotiated `et-hy2-cap-dgram-frag-v1` fragmentation + `16` `0x4d` `L4Mux` shards, wire-compatible with `v4.0.0-2`), `baseline`, `jitter-bbr`, `jitter-bbr-fixed-mtu`, `jitter-cubic`, `jitter-brutal`, or `hybrid-stream` (raw L3 TCP on `16` sharded `0x54` uni-streams, UDP/FEC on `DATAGRAM`). |
| *(New in `v4` upstream alignment)* `--state-dir`, `--shared-runtime`, `--dhcpv6`, `--tcp-stun-servers`, `--vpn-portal-private-key`, `--vpn-portal-client`, `--vpn-portal-client-group` | `modified` | Added by `easytier-core` upstream alignment (`bootstrap_peers_<instance>.json` persistence in `--state-dir`, shared Tokio runtime, DHCPv6, TCP STUN, and named WireGuard portal clients). |

### 2.4 TOML Configuration Keys & Sections

| `v3` TOML Key / Section (`cec4ad83`) | Category | `v4` Equivalent / Action |
| --- | --- | --- |
| `[policy_proxy]` (`enabled`, `backend`, `leaf_tun_fast_path`, `config_file`, `config_inline`, `mihomo_config_file`, `mihomo_config_inline`, `outbound_interface`, `leaf_executable`, `mihomo_executable`, `mihomo_controller_secret`) | `deprecated/removed` | Removed from `TomlConfig` (`easytier-core/src/config/toml.rs`). Replace with `socks5_proxy` + external proxy router. |
| `[flags].stealth_window_secs`, `stealth_protocols`, `disable_legacy_udp_hole_punch`, `underlay_candidate_guard`, `underlay_exclude_cidrs`, `disable_p2p_storm_throttle` | `deprecated/removed` | Removed from `common.Flags` and `FlagsPatch`. |
| `[flags].stealth_mode` (`bool`) | `modified` | Now `string` (`""` / `"h3"` / `"salamander"`). Legacy `v3` boolean `stealth_mode = true \| false` in GUI `localStorage` and imported/service `.toml` files is automatically coerced to `""` on load. |
| `[flags].transport_priority` (`string`) | `simplified/replaced` | Presets (`"auto"`, `"stealth-first"`, `"stealth-fallback"`, `"speed-first"`, `"compatibility-first"`) or CSV (`"quic-hy2,tls-stealth,tcp,udp"`). |
| `[flags].stealth_sni`, `quic_tx_mbps`, `quic_rx_mbps`, `stealth_cert_path`, `stealth_key_path`, `quic_hy2_profile`, `stealth_fallback_addr`, `quic_accept_peer_rx_mbps` | `simplified/replaced` | Optional `v4` `[flags]` keys (`stealth_sni = ""`, `quic_tx_mbps = 0`, `quic_rx_mbps = 0`, `stealth_cert_path = ""`, `stealth_key_path = ""`, `quic_hy2_profile = ""`, `stealth_fallback_addr = ""`, `quic_accept_peer_rx_mbps = 0`). |
| `socks5_proxy = "socks5://[user:pass@]ip:port"` | `modified` | Now natively parses `user:pass` from URL userinfo into `Socks5AuthConfig` (RFC 1929), supports `UDP ASSOCIATE`, redacts passwords in `dump_redacted()`, and round-trips losslessly through `api.manage.NetworkConfig.socks5_proxy` (`tag 189`) in GUI Form <-> TOML editing. |
| `[file_logger]` / `[console_logger]` in TOML | `modified` | Ignored with a startup warning in `v4` (`easytier/src/common/config.rs`) because logging is process-wide; configure via CLI flags (`--console-log-level`, `--file-log-level`) or `ET_*_LOG_*` env vars. Out of the box (when both flags and `RUST_LOG` are unset), only `CORE=info` is logged to console; when `--console-log-level <info\|warn>` or `--file-log-level <info\|warn>` is enabled on `v4` hubs coexisting with un-upgraded `v3` stealth peers, set `RUST_LOG=<base_level>,easytier_core::socket::udp::layer=error` (e.g., `info,easytier_core::socket::udp::layer=error` or `warn,easytier_core::socket::udp::layer=error` matching your base level, since non-empty `RUST_LOG` replaces the flag level on active sinks; comma-separated `<target>=<level>` directives, no `[...]` span brackets) to filter legacy 32-byte `:11010/UDP` SYN `payload_len=32` warnings across both console (`journald`) and file loggers. |
| `[vpn_portal_config]` (`client_cidr` in `v3`) | `modified` | `client_cidr` replaced by `enabled`, `wireguard_listen`, `wireguard_private_key`, and `[[vpn_portal_config.clients]]` (`name`, `virtual_ip`, `groups`). |
| `dhcp = true \| false \| "10.0.0.0/24"`, `dhcpv6`, `[dns]`, `tcp_stun_servers`, `[[managed_credentials]]` | `modified` | Upstream-aligned `v4` `TomlConfig` additions. |

### 2.5 Protobuf Schemas & RPC Services (`easytier-proto`)

| `v3` Proto Item (`cec4ad83`) | Category | `v4` Equivalent / Action |
| --- | --- | --- |
| `common.FlagsInConfig` tags `44..51` (`stealth_mode`, `stealth_window_secs`, `disable_legacy_udp_hole_punch`, `transport_priority`, `stealth_protocols`, `underlay_candidate_guard`, `underlay_exclude_cidrs`, `disable_p2p_storm_throttle`) | `deprecated/removed` | Removed. `common.Flags` tags `44..47` align with upstream (`prefer_peer_relay`, `enable_udp_fec*`); `v4` stealth/priority fields use reserved extension block `180..189` (`transport_priority = 180`, `stealth_mode = 181`, `stealth_sni = 182`, `quic_tx_mbps = 183`, `quic_rx_mbps = 184`, `stealth_cert_path = 185`, `stealth_key_path = 186`, `quic_hy2_profile = 187`, `stealth_fallback_addr = 188`, `quic_accept_peer_rx_mbps = 189`; `185..189` carry `form: false`). |
| `common.PeerFeatureFlag` fields `12..14` (`stealth_supported`, `stealth_capabilities`, `proxy_prepare_ack_version`), `StealthTransportProtocol`, `TransportStealthCapability`, `LimiterConfig` | `deprecated/removed` | Removed from `common.proto`. |
| `api.manage.NetworkConfig` tags `68..86` (`stealth_*`, `transport_priority`, `underlay_*`, `enable_policy_proxy`, `policy_*`, `disable_p2p_storm_throttle`) | `deprecated/removed` | Removed; tags `68..80` match upstream `NetworkConfig`, and form-exposed `v4` fields use tags `180..184` (`transport_priority`, `stealth_mode`, `stealth_sni`, `quic_tx_mbps`, `quic_rx_mbps`) plus `socks5_proxy = 189`. |
| `api.manage.MihomoProcessStatus`, `NeutralMeshEntryStatus`, `PolicyConfigDiagnostic`, `NetworkInstanceRunningInfo` tags `10..13`, `WebClientService.{OpenMihomoConfig, SaveMihomoConfig, PrepareMihomoGeoxResources, GetMihomoDashboardUrl, ControlMihomoRuntime, UpdatePolicyRuleData, ListPolicyRuleDataCategories, ListPolicyOutboundInterfaces}` | `deprecated/removed` | Removed completely from `api_manage.proto` and `easytier-web`. |
| `peer_rpc.PolicyUdpRelayRpc` (`OpenPolicyUdpRelay*`, `ClosePolicyUdpRelay*`, `PreparePolicyTcpRelay*`), `ProxyPrepareAck*`, `KcpConnData.proxy_prepare_version`, `SelectPunchListener*.{use_stealth, stealth_enabled}`, `SendPunchPacketBothEasySym*.{use_stealth, stealth_enabled}`, `outer_cipher_suite` on Noise messages | `deprecated/removed` | Removed from `peer_rpc.proto` (`SelectPunchListener*` tag `3`/`2` aligned to upstream `transaction_id`, Noise messages aligned to upstream `repeated string features`). |

### 2.6 Cargo Features (`easytier/Cargo.toml`) & Scripts

| `v3` Feature / Script (`cec4ad83`) | Category | `v4` Equivalent / Action |
| --- | --- | --- |
| Cargo features: `leaf-policy-proxy`, `leaf-policy-mobile`, `leaf-policy-windows`, `mesh-socks-egress`, `stealth-aead` | `deprecated/removed` | Removed from `easytier/Cargo.toml`. |
| Cargo features: `hotpath`, `hotpath-cpu`, `hotpath-alloc` | `deprecated/removed` | Dead profiling feature aliases removed in `v4` M2 (`easytier/src/hotpath_off.rs` also removed). |
| Cargo feature: `ffi-dataplane` | `modified` | Retained only as an alias for `socks5`; no longer builds `easytier-policy` or `easytier-socks-egress`. |
| Cargo feature: `quic` | `modified` | Now enables both vanilla `quic://` and `quic-hy2://` (`quinn-udp` with `fast-apple-datapath`, `blake2`, `hmac`, `sha2`). |
| Legacy scripts: `scripts/leaf-*.sh`, `scripts/leaf-policy-dataplane-compare.py`, `scripts/fetch-mihomo-release.sh`, `scripts/fetch-gost-release.sh`, `scripts/build-hev-socks-egress.sh`, `scripts/prepare-gui-static-sidecars.sh`, `scripts/mesh-perf-selftest.sh`, `scripts/profiling-perf-selftest.sh`, `scripts/release-candidate-audit.sh`, `scripts/release-operator.sh`, `scripts/remote-*.sh`, `scripts/formal-rust-static-checks.sh`, `scripts/pre-commit-check.sh`, `scripts/check-command-environment.sh`, `scripts/ensure-codex-worktree-current.sh`, `scripts/tests/release-operator-test.sh` | `deprecated/removed` | Removed with `v3` sidecars and old release harnesses. Active `v4` helper scripts live under `script/` (`install.sh`, `install.ps1`, `install.cmd`, `build-wasi-core.sh`, `benchmark-two-node.sh`, `test-cli-multi-instance.sh`). |

---

## 3. Recommended `v4` Deployment & External Proxy Chaining Examples

### 3.1 Zero-Maintenance Dual-Stealth Mesh (Default `auto` / `StealthFallback` & `stealth-first` Lockdown)

```bash
# Node A (Public host 203.0.113.10): bare -l 11010 under default auto (StealthFallback) binds
# quic-hy2://0.0.0.0:11014 + tls-stealth://0.0.0.0:11014 + tcp/udp :11010 (auto-SNI + ephemeral P-256 cert).
# Add --transport-priority stealth-first to bind ONLY :11014 UDP+TCP and suppress :11010 & STUN.
sudo easytier-core \
  --network-name corp-mesh \
  --network-secret strong-secret-value \
  -i 10.144.144.1/24 \
  -l 11010

# Node B: connects over quic-hy2:// (or tls-stealth://203.0.113.10:11014 on UDP-blocked paths)
sudo easytier-core \
  --network-name corp-mesh \
  --network-secret strong-secret-value \
  -i 10.144.144.2/24 \
  -p quic-hy2://203.0.113.10:11014
```

- **Optional Advanced Overrides & Real-Site Fallback**: Pass `--stealth-sni edge.example.net` (or `?sni=edge.example.net`), optional `--stealth-cert-path /path/cert.pem --stealth-key-path /path/key.pem`, and optional `--stealth-fallback-addr 127.0.0.1:8080` (`?fallback=127.0.0.1:8080` on `tls-stealth://`) to splice unauthenticated probes to a local web server. *(L7 TLS-terminating CDNs/reverse-proxies in front of `tls-stealth://` are unsupported due to TLS 1.3 EKM binding; use L4 TCP SNI passthrough or `--stealth-fallback-addr`.)*
- **Full-Packet UDP Obfuscation**: Add `--stealth-mode salamander` (or `?stealth=salamander` on URLs).
- **Weak-Network & Lossy-Path Profile (`--quic-hy2-profile`)**: Default `""` / `"auto"` selects `jitter-bbr` (reordering-tolerant BBR, 100% wire-compatible with `v4.0.0-2`). On lossy or cross-border TCP links where both ends run `v4.0.0-3+`, opt into `--quic-hy2-profile hybrid-stream` (or `?profile=hybrid-stream`).
- **Upstream `v2.6.x`/`v2.7.x` & Legacy `v3` Hub-First Phased Migration**: Default `auto` (`StealthFallback`) already keeps `tcp/udp :11010` + `0xdeadbeef` STUN + hole-punching active, so upgrading public hubs first lets `v4` nodes prefer `:11014` stealth tunnels while un-upgraded legacy `v3` stealth peers and `v2.x` peers automatically fall back to `:11010` (pass `--transport-priority compatibility-first` only if legacy peers require `ws`/`wss`/`wg`/`quic` on `11011..11012`). On Linux kernel-TUN `v4` nodes in `/16`+ mixed meshes with strict `net.ipv4.conf.*.rp_filter=1`, omit `--enable-kcp-proxy` / `--enable-quic-proxy` (or set `rp_filter=2` on the TUN interface). If `--console-log-level <info|warn>` or `--file-log-level <info|warn>` is enabled on `v4` hubs while legacy `v3` stealth peers remain online, set `Environment="RUST_LOG=<level>,easytier_core::socket::udp::layer=error"` (in `systemd` `[Service]`) or `export RUST_LOG="<level>,easytier_core::socket::udp::layer=error"` — e.g., `info,easytier_core::socket::udp::layer=error` for `info` hubs or `warn,easytier_core::socket::udp::layer=error` for `warn` hubs (non-empty `RUST_LOG` replaces the flag level on active sinks) — to silence legacy 32-byte `:11010/UDP` SYN warnings across both `journald` and rolling log files.

### 3.2 External Clash / `Mihomo` / `sing-box` Chaining (`--no-tun` + `SOCKS5`)

1. **Exit Node (`10.144.144.2`, container or VM without TUN privileges, TOML with RFC 1929 auth)**:
   ```toml
   instance_name = "exit-node"
   ipv4 = "10.144.144.2/24"
   listeners = ["quic-hy2://0.0.0.0:11014"]
   socks5_proxy = "socks5://meshuser:meshpass@0.0.0.0:1080"

   [network_identity]
   network_name = "corp-mesh"
   network_secret = "strong-secret-value"

   [flags]
   no_tun = true
   ```
2. **Client Node (`10.144.144.1`, exposing local loopback SOCKS5 to `Mihomo` / `sing-box`)**:
   ```bash
   easytier-core \
     --network-name corp-mesh \
     --network-secret strong-secret-value \
     -i 10.144.144.1/24 \
     -p quic-hy2://203.0.113.10:11014 \
     --transport-priority stealth-first \
     --no-tun \
     --socks5 1080
   ```
   > **Loop-Prevention Rule**: If your external `Mihomo` or `sing-box` client enables a global system `tun` default route on the same host, always exclude the `easytier-core` process name/UID or configure `--socket-mark` / `--bind-device true` so EasyTier underlay packets are never routed back into the external proxy's TUN interface.

---

## 4. Measured `v4` Performance & Resource Benchmarks

### 4.1 Preliminary `v4.0.0-1` Baseline Reference (Pre-Realignment)

For reference prior to the M1–M3 stealth-first realignment, initial `v4.0.0-1` multi-host measurements compared against legacy `v3` sidecar deployments established:

- **Resource Footprint**: Reduced shipped executables from `5–9` binaries (`28–50 MiB` idle RSS, `81–117` FDs; `264–349 MiB` loaded RSS with sidecars, `323–527` FDs) to **1 binary** (`~7.3 MB` Linux `x86_64` static musl; `28.6–28.8 MiB` idle RSS, `15–16` FDs; `28.7–34.8 MiB` loaded RSS, `19–21` FDs).
- **Single-Stream `quic-hy2` vs `quic://` & `v3` `stealth + secure`**: Eliminated `v3`'s `~87 Mbps` double-AEAD bottleneck, reaching `757.2 Mbps` (`h3` BBR) / `686.6 Mbps` (`salamander` BBR) vs `578.9 Mbps` vanilla `quic://` on LAN, and `376.5 Mbps` (`h3`) / `389.5 Mbps` (`salamander`) vs `295.5 Mbps` vanilla `quic://` on cross-DC WAN.

### 4.2 Full `v4` Realignment Testbed, Methodology & Benchmark Matrix

#### Testbed & Reproducible Methodology

- **Tested Binaries (`2026-12-06`)**:
  - **`v4` Candidate**: `easytier-core 2.7.1-2d5c711c-20261206` (`7,696,680` bytes static binary, `-27.6%` vs `v3`).
  - **`v3` Legacy Baseline**: `easytier-core 3.0.16-4-391c191c` (`10,634,652` bytes).
- **Redacted Host Topology & Underlay Baselines**:
  - **LAN Pair (`Host-03 <-> Host-04`)**: 2 vCPU per node; unshaped underlay baseline `10,706.89 Mbps`, `0.11 ms` RTT.
  - **WAN Pair (`Host-06 <-> Host-07`)**: 1 vCPU per node; unshaped underlay baseline `7,595.14 Mbps`, `0.27 ms` RTT.
  - **2-Hop Relay Path (`Host-03 -> Host-06 -> Host-04`)**: Cross-host relay via `Host-06` (`~342–437 ms` overlay RTT).
- **Isolation, `tc netem` Port Scoping & Statistical Protocol**:
  - All benchmark traffic was strictly confined to isolated overlay TUN interface `etv4bench0`, dedicated scratch directories, and test ports `27410..27439` (leaving production meshes untouched).
  - Weak-network shaping used Linux `tc` `prio` (`priomap 0..0`) + `u32` filters scoped exclusively to benchmark ports `27410..27439`, guarded by an automatic 180-second `netem` rollback watchdog.
  - Throughput measurements report the **3-run median** and **interquartile range (IQR)** after a `3 s` warmup and `15 s` steady-state capture window, alongside sampled client/server CPU%, RSS (MiB), OS threads, and open FDs.
  - **Container Fallback Verification**: Removing `--nic-backend` (deprecated in `v4`) and exposing a read-only/unavailable `/dev/net/tun` automatically latches `--no-tun` + user-space `smoltcp` without startup failure.

#### Axis 1: Weak-Network (`tc netem`) LAN (`Host-03 <-> Host-04`) & Unshaped WAN (`Host-06 <-> Host-07`)

| Scenario | `quic-hy2` BBR Mbps (IQR) | `quic-hy2` Brutal 100M Mbps (IQR) | `compat` TCP Mbps (IQR) | `compat` UDP Mbps (IQR) | BBR p50 RTT (ms) | BBR CPU% |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `lan_00_baseline` (Unshaped LAN: 0% loss, +0 ms RTT, 0 ms jitter) | 807.75 (21.48) | 282.90 (6.71) | 1007.86 (92.53) | 608.88 (27.77) | 0.54 | 111.85% |
| `lan_01_loss_1pct_oneway` (LAN one-way 1% loss, ports 27410..27439) | 101.87 (5.38) | 91.73 (5.99) | 394.49 (69.42) | 110.35 (9.44) | 0.53 | 60.02% |
| `lan_02_loss_3pct_oneway` (LAN one-way 3% loss, ports 27410..27439) | 644.88 (241.24) | 46.32 (5.01) | 93.99 (17.52) | 53.56 (3.69) | 0.69 | 57.94% |
| `lan_03_loss_5pct_oneway` (LAN one-way 5% loss, ports 27410..27439) | 21.67 (5.87) | 23.61 (4.90) | 29.91 (14.30) | 20.59 (3.00) | 0.63 | 0.11% |
| `lan_04_rtt_50ms_sym` (LAN symmetric +50 ms RTT: +25 ms/dir) | 222.39 (8.59) | 76.84 (0.16) | 126.60 (77.20) | 124.12 (18.36) | 50.60 | 36.48% |
| `lan_05_rtt_150ms_sym` (LAN symmetric +150 ms RTT: +75 ms/dir) | 25.50 (2.11) | 29.64 (0.79) | 26.84 (1.57) | 25.41 (0.32) | 150.00 | 5.75% |
| `lan_06_jitter_20ms_sym` (LAN symmetric +50 ms RTT, 20 ms jitter: ±10 ms/dir) | 4.37 (0.18) | 7.37 (0.08) | 48.90 (13.95) | 42.45 (0.16) | 49.30 | 6.69% |
| `lan_07_comb_50ms_1pct_20ms_sym` (+50 ms RTT, ~1% RTT loss [0.5%/dir], 20 ms jitter) | 4.43 (0.16) | 7.43 (0.05) | 6.08 (0.93) | 3.59 (0.40) | 53.10 | 6.68% |
| `lan_08_comb_150ms_3pct_20ms_sym` (+150 ms RTT, ~3% RTT loss [1.5%/dir], 20 ms jitter) | 3.01 (1.15) | 2.83 (2.48) | 1.14 (0.47) | 1.16 (0.52) | 146.00 | 1.67% |
| `lan_09_comb_150ms_5pct_20ms_oneway` (One-way +150 ms RTT, 5% loss, 20 ms jitter) | 0.65 (0.56) | 0.24 (0.10) | 0.48 (0.37) | 0.28 (0.22) | 143.00 | 1.56% |
| `wan_unshaped` (Unshaped WAN `Host-06 <-> Host-07`, 15 s + 3 s warmup) | 248.17 (1.08) | 141.38 (1.52) | 183.34 (3.56) | 235.29 (6.25) | 0.80 | 33.40% |

#### Axis 2: Multi-Hop Relay (1-Hop Direct vs 2-Hop `Host-03 -> Host-06 -> Host-04`)

| Transport | 1-Hop Mbps (IQR) | 1-Hop p50 RTT (ms) | 1-Hop Client CPU% | 2-Hop Relay Mbps (IQR) | 2-Hop p50 RTT (ms) | 2-Hop Client / Relay CPU% |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `quic-hy2` (BBR) | 704.13 (51.69) | 0.55 | 99.63% | 0.16 (0.02) | 342.0 | 0.28% / 0.29% |
| `compat` TCP | 1070.45 (196.30) | 0.58 | 75.97% | 0.21 (0.01) | 437.0 | 0.09% / 0.19% |
| `compat` UDP | 617.06 (76.25) | 0.58 | 83.44% | 0.08 (0.04) | 346.0 | 0.09% / 0.09% |

#### Axis 3: Kernel TUN (`etv4bench0`) vs `--no-tun` `smoltcp` (`quic-hy2`)

| Path & Mode | TCP 1-Stream Mbps (IQR) | TCP 4-Stream Mbps (IQR) | UDP 100M Mbps / Loss% | Client CPU% | Client RSS (MiB) | Threads / FDs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `lan_h3_h4` Kernel TUN | 844.74 (24.08) | 764.72 (26.39) | 98.84 / 15.363% | 115.94% | 32.92 | 12 / 22 |
| `lan_h3_h4` `--no-tun` `smoltcp` | 454.10 (124.64) | 260.70 (22.39) | 99.97 / 0.031% | 85.20% | 31.24 | 10 / 21 |
| `wan_h6_h7` Kernel TUN | 244.28 (3.70) | 244.81 (3.76) | 99.99 / 0% | 32.17% | 29.88 | 10 / 21 |
| `wan_h6_h7` `--no-tun` `smoltcp` | 195.19 (154.34) | 156.25 (50.88) | 99.08 / 0.917% | 34.61% | 32.10 | 9 / 20 |

#### Axis 4: `SOCKS5` TCP `CONNECT` & `UDP ASSOCIATE`

##### 4a. `SOCKS5` TCP `CONNECT` (`v4 quic-hy2` vs `v4 compat tcp` vs `v3 tcp`)

| Path & Binary / Transport | TCP 1-Stream Mbps (IQR) | Setup / TTFB (ms) | TCP 8-Stream Mbps (IQR) | Client RSS (MiB) |
| --- | ---: | ---: | ---: | ---: |
| `lan_h3_h4` `v4_quic_hy2` | 343.98 (208.24) | 6.20 | 233.54 (133.42) | 44.02 |
| `lan_h3_h4` `v4_compat_tcp` | 624.91 (361.99) | 4.84 | 363.57 (196.83) | 46.37 |
| `lan_h3_h4` `v3_tcp` | 69.46 (3.29) | 3.30 | 819.78 (10.42) | 40.22 |
| `wan_h6_h7` `v4_quic_hy2` | 235.76 (159.12) | 5.03 | 171.08 (99.50) | 45.05 |
| `wan_h6_h7` `v4_compat_tcp` | 319.65 (229.80) | 5.57 | 240.98 (153.69) | 44.40 |
| `wan_h6_h7` `v3_tcp` | 74.32 (1.30) | 1.72 | 506.88 (24.15) | 39.22 |

##### 4b. `SOCKS5` `UDP ASSOCIATE` (`v4 quic-hy2` + RFC 1928/1929 Verification)

| Path & Target Rate | Achieved RX Mbps | RX PPS (median) | Loss % | RTT p95 (ms) | Jitter (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| `lan_h3_h4` `10M` | 9.99 | 1040.7 | 0.10% | 16.19 | 1.15 |
| `lan_h3_h4` `50M` | 49.83 | 5190.4 | 0.34% | 20.66 | 0.03 |
| `lan_h3_h4` `100M` | 99.94 | 10410.1 | 0.06% | 6.85 | 0.08 |
| `wan_h6_h7` `10M` | 10.00 | 1041.2 | 0.05% | 17.28 | 1.22 |
| `wan_h6_h7` `50M` | 49.86 | 5194.0 | 0.27% | 25.38 | 0.23 |
| `wan_h6_h7` `100M` | 100.00 | 10416.3 | 0.00% | 7.69 | 0.09 |

- **RFC 1928 / RFC 1929 Functional Checks**: Username/password authentication (`RFC 1929`) passed (`true`), `FRAG=0x01` datagram reassembly/handling passed (`true`), overlay UDP echo succeeded (`OVERLAY_ECHO:PING_OV`), and `ATYP=0x03` domain-name UDP echo succeeded (`DOMAIN_ECHO:PING_DOM`).

#### Axis 5: P2P Direct vs Forced Relay Convergence (`Host-03 <-> Host-04` via `Host-06`)

| Mode | First-Byte (ms) | P2P Converge (ms) | Steady-State Mbps (IQR) | Overlay p50 RTT (ms) |
| --- | ---: | ---: | ---: | ---: |
| `quic_hy2_p2p_direct` | 3109.4 | 4760.2 | 780.76 (6.26) | 0.59 |
| `compat_udp_p2p_direct` | 4328.0 | 4946.0 | 663.76 (47.39) | 0.57 |
| `quic_hy2_forced_relay` | 3119.2 | N/A (relay) | 0.08 (0.00) | 344.00 |

#### Axis 6: Stealth Modes, Posture Overhead & Active/Passive Wire Audit (`Host-06 <-> Host-07` WAN)

| Mode | Mbps (IQR) | p50 RTT (ms) | Client / Server CPU% | Client RSS (MiB) |
| --- | ---: | ---: | ---: | ---: |
| `v4_auto_stealth_first_h3` | 246.45 (5.21) | 0.73 | 31.34% / 31.19% | 29.89 |
| `v4_stealth_salamander` | 240.66 (6.28) | 0.75 | 31.25% / 31.35% | 29.90 |
| `v4_compat_tcp` | 209.57 (7.94) | 0.66 | 28.23% / 31.32% | 30.80 |
| `v4_compat_udp` | 236.81 (5.95) | 0.75 | 31.04% / 31.22% | 30.34 |
| `v3_stealth_tcp` | 273.65 (31.21) | 0.58 | 21.70% / 28.56% | 39.44 |
| `v3_stealth_udp` | 196.49 (2.61) | 0.57 | 26.90% / 30.63% | 39.17 |

##### Passive & Active Wire-Audit Summary (`auto` Default Posture, Bare `-l 27410`)

| Stealth Mode | Bound Ports (`-l 27410`) | Pcap Pkts | Legacy Markers (`0xd1e1a5e1`, `0xdeadbeef`, `ETQ1`, `network_name`) | Unique Initial 8-Byte Prefixes | Active `0xdeadbeef` STUN Reply Bytes (`27414` / `27410`) | Active Unauthorized Probe Decoy |
| --- | --- | ---: | ---: | ---: | ---: | --- |
| `h3` (default) | UDP `27414` only | 95 | `0` across all 4 markers | 8 | `0` / `0` | HTTP/3 `404` decoy verified (`0` peers connected, `1` decoy event logged, `27` decoy bytes before clean close) |
| `salamander` | UDP `27414` only | 99 | `0` across all 4 markers | 8 | `0` / `0` | None (`0` cleartext HTTP/3 decoy bytes exposed; unauthenticated UDP probes dropped) |

#### Key Analytical Takeaways

1. **Packet-Loss & WAN Resilience (`quic-hy2` BBR)**: At 3% one-way packet loss (`lan_02_loss_3pct_oneway`), `quic-hy2` BBR sustains `644.88 Mbps` — **`6.86x` (`~6.9x`) faster than `compat` TCP (`93.99 Mbps`)** and `12.0x` faster than `compat` UDP (`53.56 Mbps`). On unshaped 1-vCPU WAN (`wan_unshaped`), `quic-hy2` BBR leads all transports at `248.17 Mbps` (`+35.4%` over `compat` TCP's `183.34 Mbps`). Under severe combined RTT + loss + jitter (`lan_08` / `lan_09`), `quic-hy2` also maintains the highest median throughput (`3.01` and `0.65 Mbps`).
2. **Pure Jitter & Out-of-Order Reordering Sensitivity**: Under pure symmetric `20 ms` (`±10 ms`) jitter at `+50 ms` RTT (`lan_06_jitter_20ms_sym`), `tc netem` induces frequent packet reordering within each RTT flight. Because QUIC's default packet-threshold loss detection interprets persistent multi-packet reordering as congestion/loss events and triggers rapid recovery/pacing backoffs, `quic-hy2` BBR drops to `4.37 Mbps` (Brutal `7.37 Mbps`), whereas kernel `compat` TCP (`48.90 Mbps`) benefits from kernel TCP RACK/SACK reordering heuristics and `compat` UDP (`42.45 Mbps`) forwards datagrams without outer congestion pacing.
3. **Minimal Stealth Framing Overhead (`2.35%`) & Lower Memory Footprint (`~24%`)**: Adding full-packet BLAKE2b Salamander whitening on WAN (`240.66 Mbps`) introduces only **`2.35%` (`~2.3%`)** throughput overhead relative to `h3` (`246.45 Mbps`) with virtually identical p50 RTT (`0.75 ms` vs `0.73 ms`), CPU (`~31.3%`), and RSS (`29.90 MiB` vs `29.89 MiB`). Compared to `v3` stealth baselines (`39.17–39.44 MiB`), `v4` uses **`~24%–25%` less RSS** while eliminating all cleartext protocol signatures (`0xd1e1a5e1`, `0xdeadbeef`, `ETQ1`, `network_name`) on the wire.
4. **High-Throughput Single-Stream `SOCKS5` & `UDP ASSOCIATE`**: On single-stream `SOCKS5` TCP `CONNECT`, `v4` (`343.98 Mbps` LAN / `235.76 Mbps` WAN on `quic-hy2`; `624.91 Mbps` LAN / `319.65 Mbps` WAN on `compat` TCP) is **`4.95x` (`quic-hy2`) to `9.0x` (`compat` TCP) faster on LAN** than `v3` (`69.46 Mbps`), while `SOCKS5` `UDP ASSOCIATE` achieves `99.94–100.00 Mbps` (`>10,410 PPS`) at `≤0.06%` loss across both LAN and WAN.
5. **Faster P2P Convergence**: On `Host-03 <-> Host-04` direct P2P setup, `quic-hy2` reaches first-byte (`3,109.4 ms`) `1.22 s` sooner than `compat` UDP (`4,328.0 ms`) and stabilizes at `780.76 Mbps` (`0.59 ms` p50 RTT).

### 4.3 `quic-hy2` Weak-Network Optimization A/B/C Comparison (`2576c541` Historical Baseline & `v4.0.0-9+` Updated Parameters)

To resolve the weak-network jitter collapse (`lan_06`), spurious PMTU collapse to `1200` onto `Stream 0`, and `BrutalController` step-down/LAN-overrun defects identified in Section 4.2, `v4` exposes selectable `--quic-hy2-profile` strategies (CLI `--quic-hy2-profile`, env `ET_QUIC_HY2_PROFILE`, TOML `[flags].quic_hy2_profile`, or URL `?profile=<name>`). Note: commit `b3ec706c` and the subsequent `v4.0.0-9+` remediation updated `jitter-*` from the earlier experimental `64 / 2.0 / 63 / upper_bound` settings (`2576c541`) to `packet_threshold = 6`, `time_threshold = 1.25`, `reordering_threshold = 3`, and `initial_mtu = 1200` (`INITIAL_QUIC_MTU`) to eliminate `2.0 * RTT` HoL stalls on `L4MuxTcp`/Stream 0 and `<1444 B` blackholes:

| Profile Token | Wire Compat (`v4.0.0-2`) | Current Loss Detection & `AckFrequencyConfig` (`brutal.rs`) | Current PMTU (`initial` / `min` / `cooldown`) | Congestion Controller | Data Plane |
| --- | --- | --- | --- | --- | --- |
| `""` / `"auto"` -> **`jitter-bbr`** *(Finalized Default)* | Yes | `packet_threshold = 6`, `time_threshold = 1.25`, `AckFrequency(1, 10ms, 3)` | `1200` / `1200` / `30s` (discovers up to `upper_bound`) | `Hy2BbrController` (`Hy2BbrConfig::new(32 * 1444)` when `tx_mbps == 0`) or fixed `Brutal` (`tx_mbps > 0`) | `Data` TCP (`FlowKey.protocol == 6`) + `L4MuxTcp` -> `HybridShard` / Stream 0 with dynamic `set_send_window`; `DatagramBypassSink` routes lossy UDP/ICMP/`L4MuxUdp` + `Ping`/`Pong` over `DATAGRAM` (`send_datagram_wait` above `256 KiB` `Compact` / `512 KiB` `Standard` `DATAGRAM_SEND_BUFFER_BYTES`, `Ping`/`Pong` with Stream 0 fallback) |
| `baseline` | Yes | `3` / `1.125` / `None` | `1200` / `1200` / `60s` | `Hy2BbrController` (`tx_mbps == 0`) or `Brutal` | `is_lossy()` -> `DATAGRAM` / `Stream 0` |
| `jitter-bbr-fixed-mtu` | Yes | `6` / `1.25` / `(1, 10ms, 3)` | `upper_bound` / `upper_bound` / `30s` | `Hy2BbrController` (`tx_mbps == 0`) or `Brutal` | `is_lossy()` -> `DATAGRAM` (**caveat**: Initial padding to `upper_bound` breaks `<1444` MTU paths) |
| `jitter-cubic` | Yes | `6` / `1.25` / `(1, 10ms, 3)` | `1200` / `1200` / `30s` | `CubicConfig` (`initial_window = 32 * 1444`) | `is_lossy()` -> `DATAGRAM` / `Stream 0` |
| `jitter-brutal` | Yes | `6` / `1.25` / `(1, 10ms, 3)` | `1200` / `1200` / `30s` | Fixed `BrutalController` (`tx_mbps > 0`), else `Hy2BbrController` | `is_lossy()` -> `DATAGRAM` / `Stream 0` |
| **`hybrid-stream`** *(Opt-in Lossy/Cross-Border)* | Requires `v4.0.0-3+` on both peers | `6` / `1.25` / `(1, 10ms, 3)` | `1200` / `1200` / `30s` | `Hy2BbrController` (`tx_mbps == 0`) or `Brutal` (`tx_mbps > 0` or opt-in `accept_peer_rx_mbps > 0`) | `PacketType::Data` + TCP (`FlowKey.protocol == 6`) and `L4MuxTcp` -> `N=16` `0x54` uni-streams (backpressured via `pending_shard_pkt`, `32 KiB`/`64 KiB` `FramedWriter` cap, and dynamic `set_send_window` `[256K,+32K,8M]`/`[512K,+64K,16M]` with per-shard isolation); `DatagramBypassSink` bypasses only lossy UDP/FEC/`L4MuxUdp` (`send_datagram_wait`); `Ping`/`Pong` & Control -> `Stream 0` (non-`DATAGRAM`, `priority=10`) |

> **Historical Note**: The `2576c541` benchmark matrix immediately below was collected on the historical `2576c541` binary prior to `b3ec706c` (`6 / 1.25 / 3`) and the `v4.0.0-9+` pipeline remediation (see Section 4.5 for why those early tests missed high-BDP WAN TUN drops).

#### Weak-Network (`tc netem`) LAN (`Host-03 <-> Host-04`) & Unshaped WAN (`Host-06 <-> Host-07`) (`2576c541`)

- **Tested Binary (`2026-12-07`)**: `easytier-core 2.7.1-2576c541-20261207` (`7,715,396` bytes, SHA-256 `966770d222370dcb...`), isolated to `etv4bench0` and ports `27410..27439` with production daemons verified untouched.

| Scenario | `baseline` | `jitter-bbr` (`auto`) | `jitter-bbr-fixed-mtu` | `jitter-cubic` | `jitter-brutal` 100M | `jitter-brutal` 600M | `hybrid-stream` | `compat` TCP | `compat` UDP |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `lan_00_baseline` (Unshaped LAN baseline) | 719.16 (57.07) | 754.75 (36.0) | 876.4 (80.99) | 775.56 (21.07) | 79.85 (3.11) | 238.93 (9.53) | 774.68 (37.0) | 1022.34 (68.28) | 615.95 (48.19) |
| `lan_01_loss_1pct_oneway` (LAN one-way 1% loss) | 98.41 (7.26) | 100.36 (1.89) | 98.54 (1.43) | 104.65 (5.76) | 59.85 (2.48) | 90.15 (7.43) | 686.43 (25.07) | 408.81 (47.81) | 103.27 (6.42) |
| `lan_02_loss_3pct_oneway` (LAN one-way 3% loss) | 40.23 (2.76) | 43.63 (7.35) | 45.21 (6.57) | 39.62 (4.87) | 30.11 (0.35) | 44.0 (2.9) | 656.92 (8.95) | 90.01 (21.46) | 44.81 (4.11) |
| `lan_03_loss_5pct_oneway` (LAN one-way 5% loss) | 25.82 (1.6) | 23.68 (5.44) | 23.45 (5.56) | 21.82 (1.44) | 14.38 (2.45) | 21.73 (52.32) | 626.69 (22.89) | 30.71 (7.0) | 22.36 (3.59) |
| `lan_04_rtt_50ms_sym` (LAN +50 ms RTT symmetric) | 170.74 (28.1) | 173.8 (22.27) | 170.54 (10.09) | 179.41 (38.3) | 77.06 (0.1) | 194.84 (31.95) | 180.33 (21.7) | 99.31 (59.76) | 117.11 (20.3) |
| `lan_06_jitter_20ms_sym` (+50 ms RTT, 20 ms jitter ±10 ms/dir) | 4.53 (1.78) | 24.64 (1.9) | 30.42 (0.53) | 23.08 (0.39) | 24.03 (1.47) | 25.0 (0.84) | 30.64 (2.58) | 42.41 (12.04) | 32.52 (0.37) |
| `lan_07_comb_50ms_1pct_20ms_sym` (+50 ms RTT, ~1% loss, 20 ms jitter) | 4.55 (0.22) | 3.68 (0.55) | 3.28 (0.26) | 2.62 (0.32) | 3.03 (1.05) | 3.42 (0.44) | 21.07 (0.12) | 6.16 (0.4) | 3.6 (0.33) |
| `lan_08_comb_150ms_3pct_20ms_sym` (+150 ms RTT, ~3% loss, 20 ms jitter) | 3.94 (1.48) | 0.85 (0.17) | 0.75 (0.11) | 1.0 (0.13) | 0.9 (0.16) | 1.24 (0.24) | 3.5 (0.85) | 1.37 (0.37) | 1.1 (0.28) |
| `wan_unshaped` (Unshaped WAN `Host-06 <-> Host-07`) | 225.1 (8.57) | 236.26 (8.95) | 231.78 (7.26) | 232.85 (2.18) | 62.41 (2.39) | 126.5 (0.87) | 220.12 (8.24) | 158.3 (4.71) | 224.83 (4.5) |

#### UDP 50M Sanity (`Host-03 <-> Host-04`, `iperf3 -u -b 50M -l 1200`)

| Scenario | `jitter-bbr` Mbps / Loss% / Jitter | `hybrid-stream` Mbps / Loss% / Jitter | `compat` UDP Mbps / Loss% / Jitter |
| --- | ---: | ---: | ---: |
| `lan_00_baseline` | 49.19 / 8.788% / 0.009 ms | 49.19 / 7.663% / 0.011 ms | 49.19 / 9.802% / 0.014 ms |
| `lan_06_jitter_20ms_sym` | 49.19 / 46.456% / 0.002 ms | 49.19 / 51.577% / 0.008 ms | 49.19 / 96.842% / 0.394 ms |

#### Real Cross-Pacific Internet WAN (`Host-09 <-> Host-06`, `~180.6 ms` RTT, `--no-tun --socks5`)

| Profile | Route Converged | 15 s Download Bytes | Effective Rate (bytes/s) |
| --- | ---: | ---: | ---: |
| `baseline` | 1 | 118,579 | 7,905 |
| `jitter-bbr` | 1 | 120,007 | 8,000 |
| `hybrid-stream` | 1 | 1,236,098 | 82,407 |

- **Wire Audit (`2576c541`, `auto` Default)**: `h3` (`81` packets) and `salamander` (`62` packets) both emitted exclusively on UDP `27414` with `0` legacy markers (`0xd1e1a5e1`, `0xdeadbeef`, `ETQ1`, `network_name`).

#### Finalized Profile Recommendations

1. **Default `auto` -> `jitter-bbr` (Safe, Wire-Compatible Default)**: Eliminates the `lan_06` pure-jitter collapse (**`4.53 -> 24.64 Mbps`**, **`5.4x`**), leads unshaped WAN (`236.26 Mbps` vs `compat` TCP `158.30 Mbps`), avoids `<1444` MTU handshake failures (`min_mtu = 1200`), keeps Brutal target-respecting (`79.85 Mbps` on `100M` LAN instead of `282.90 Mbps` overrun), and preserves 100% wire compatibility with `v4.0.0-2` (`cecbd6a1`).
2. **Opt-In `hybrid-stream` for Lossy & Cross-Border TCP Paths (`v4.0.0-3+` Both Ends)**: Because QUIC handles packet recovery across `N=16` (`N=8` in `v4.0.0-3..12`) TCP-flow-sharded `0x54` streams without HoL-blocking UDP/FEC (`DATAGRAM`) or Control (`Stream 0`), `hybrid-stream` delivers **`626.69–686.43 Mbps` at 1–5% packet loss (`6.8x–26x` faster than pure-datagram profiles)**, **`21.07 Mbps` under `+50 ms + 1% loss + 20 ms` jitter (`5.7x` vs `jitter-bbr`)**, and **`10.3x` faster real cross-Pacific Internet transfer** (`82,407 B/s` vs `8,000 B/s` on `Host-09 <-> Host-06`). Use `--quic-hy2-profile hybrid-stream` (or `?profile=hybrid-stream`) whenever both peers run `v4.0.0-3+` over lossy WAN/cross-border links.

### 4.4 `L4Mux` + Track A `--no-tun` Dataplane Overhaul, R3 Multi-Comparator Benchmarks & R4 Violent Soak (`728be7e8`–`4f0e2724`)

Following `2576c541`, commit `728be7e8` (`perf(gateway): optimize --no-tun smoltcp/socks5 batching and add L4Mux bypass`, verified through `4f0e2724`) eliminated `--no-tun` single-thread `smoltcp` serialization and silent dataplane queue drops by introducing:
1. **Track A (`smoltcp`/SOCKS5 batching & reliable control delivery)**: bounded batched queue pumping, reliable backpressured control frame emission (no silent `BufferFull` drops), and RFC 1928 `UDP ASSOCIATE` teardown cleanup when the control TCP stream closes.
2. **`L4Mux` (`PacketType::L4MuxTcp = 22`, `PacketType::L4MuxUdp = 23`, `PeerFeatureFlag::l4_mux = 12`)**: sharded multiplexed L4 stream transport across reliable direct tunnels (`quic-hy2`, `quic`, `tcp`, `ws`, `wss`), avoiding double-TCP-over-TUN/smoltcp on `SOCKS5`, `--port-forward`, and subnet proxy while preserving automatic fast fallback to IPv4 `smoltcp` (or immediate `AddressTypeNotSupported` on IPv6 `--no-tun` when no `L4Mux`-capable direct peer exists).

*Host role legend (anonymized)*: `LAN-A`/`LAN-B` (`Host-03`/`Host-04`, 10GbE 2-vCPU pair), `VPS-A`/`VPS-B` (`Host-06`/`Host-07`, same-DC 1-vCPU metro WAN pair), `Router-Home`/`Edge-APAC` (`Host-09`, OpenWrt edge <-> `VPS-A` cross-Pacific ~180 ms WAN, ~42 Mbps uplink).

#### R3 Multi-Comparator Matrix (`6a70dc25` Full + `728be7e8` Spot-Checks, Medians of `3` x `10s` Runs)

| Path & Underlay | Comparator & Mode | UL P1 | UL P16 | DL P1 | DL P16 | Bidir P1 | Bidir P8 / P16 | Churn (`1000` ops, `c=32`) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| **10GbE LAN** (`LAN-A` <-> `LAN-B`, ping `0.16ms`, direct `12.6–21.2 Gbps`) | `v4_new_l4mux` (`socks5`) | **1319.06** | **1167.07** | **1250.70** | **1212.37** | **1434.92** | **1245.68 / 1251.18** | **3752.88 ops/s** (`err=0`, p99 `17.52ms`) |
| 10GbE LAN | `v4_new_l4mux` (`port_forward`) | **1320.69** | **1160.37** | **1264.66** | **1217.79** | **1402.68** | **1308.65 / 1264.44** | **4196.05 ops/s** (`err=0`, p99 `15.98ms`) |
| 10GbE LAN | `v4_new_l4mux` (`subnet_proxy`) | **1331.52** | **1170.04** | **1271.91** | **1206.03** | **1359.00** | **1275.67 / 1249.14** | — |
| 10GbE LAN (`728be7e8` spot) | `v4_new_l4mux` (`socks5` / `pf`) | — | — | — | 1174.71 (P8) | — | 1165.75 (P8) | **3636.88 / 4065.51 ops/s** (`err=0`) |
| 10GbE LAN | `v4_new_track_a` (`L4_MUX=0`) | 869.42 | FAIL (`0/3`) | 439.99 | FAIL (`0/3`) | 38.36 | 720.08 / FAIL | 189.54 ops/s (`err=49`, p99 `21.29ms`) |
| 10GbE LAN | `v4_base` (`2576c541`) | 708.13 | FAIL (`0/3`) | 290.62 | FAIL (`0/3`) | 99.24 | 343.43 / FAIL | 189.02 ops/s (`err=26`, p99 `28.02ms`) |
| 10GbE LAN | `v4_new_tun` (Kernel TUN) | 725.25 | 685.44 | 739.60 | 694.90 | 731.32 | 692.23 / 666.27 | **4698.08 ops/s** (`err=0`, p99 `10.18ms`) |
| 10GbE LAN | `v3` (`v3.0.16-4`, `socks5`) | 61.44 | 769.92 | 73.69 | 1055.15 | 232.63 | 901.41 / 913.83 | 115.66 ops/s (`err=399`, p99 `21.60ms`) |
| 10GbE LAN | `vanilla` (`v2.7.1`, `socks5`) | 306.35 | 762.31 | 292.68 | 301.37 | 44.14 | 675.40 / 762.57 | 191.21 ops/s (`err=16`, p99 `18.26ms`) |
| **Metro WAN** (`VPS-A` <-> `VPS-B`, ping `0.26ms`, direct `7.5–11.0 Gbps`) | `v4_new_l4mux` (`socks5`) | **649.22** | **554.71** | **937.99** | **957.51** | **789.78** | **781.85 / 784.77** | **2129.19 ops/s** (`err=0`, p99 `23.55ms`) |
| Metro WAN | `v4_new_l4mux` (`pf` / `subnet`) | **650–651** | **575–598** | **901–912** | **925–970** | **809–814** | **768–805 / 753–770** | **2110.79 ops/s** (`pf`, `err=0`) |
| Metro WAN | `v4_new_track_a` (`socks5`) | 396.34 | 294.16 (`2/3`) | 472.45 | FAIL (`0/3`) | 77.56 | 452.70 / 452.81 | 179.35 ops/s (`err=88`, p99 `23.36ms`) |
| Metro WAN | `v4_base` (`2576c541`) | 385.60 | 291.88 (`2/3`) | 238.88 | 106.83 (`1/3`) | 32.87 | 461.76 / 420.97 | 176.93 ops/s (`err=79`, p99 `25.45ms`) |
| Metro WAN | `v4_new_tun` (Kernel TUN) | 223.13 | 130.92 | 274.52 | 245.76 | 294.10 | 215.57 / 202.87 | 1423.44 ops/s (`err=0`) |
| Metro WAN | `v3` (`v3.0.16-4`, `socks5`) | 74.20 | 338.26 | 71.42 | 505.15 | 168.00 | 362.36 / 376.66 | 1153.98 ops/s (`err=498`, p99 `35.83ms`) |
| Metro WAN | `vanilla` (`v2.7.1`, `socks5`) | 264.02 | 209.04 | 232.22 | 93.07 | 34.59 | 327.73 / 347.94 | 186.53 ops/s (`err=16`, p99 `24.49ms`) |
| **Cross-Pacific** (`Edge-APAC` <-> `VPS-A`, ~180 ms RTT) | `v4_new_l4mux` (`728be7e8` spot) | — | **33.47** (`pf`) | — | **116.18** (`16/16`) | — | **75.45** (P16, `16/16`) | **21.78 (`socks5`) / 34.12 (`pf`) ops/s** (`err=0`) |
| Cross-Pacific | `v4_new_l4mux` (`6a70dc25`) | 22.96 | **32.98** (`pf`; `socks5` UL P16 `0/3`*) | **10.45–13.82** | **161.78–167.00** | — | **79.7–87.1 / 70.0–77.6** | **42.84 ops/s** (`pf`, `err=0`; `socks5` `21.90`, `err=86`*) |
| Cross-Pacific | `v4_new_track_a` (`L4_MUX=0`) | 5.76 | FAIL (`0/3`) | 0.05 | FAIL (`0/3`) | — | 13.23 (P4) / FAIL | 11.36 ops/s (`err=139`, p99 `5911.55ms`) |
| Cross-Pacific | `v4_base` (`2576c541`) | 7.82 | FAIL (`0/3`) | 0.04 | FAIL (`0/3`) | — | 12.12 (P4) / FAIL | 13.06 ops/s (`err=136`, p99 `7740.40ms`) |
| Cross-Pacific | `v3` (`v3.0.16-4`, `socks5`) | 0.77 | 70.46 | 0.02 | FAIL (`0/3`) | — | 24.83 (`1/3`) / FAIL | Timed out (`>120s`) |
| Cross-Pacific | `vanilla` (`v2.7.1`, `socks5`) | 0.38 | 18.02 | 0.02 | FAIL (`0/3`) | — | 16.90 (`1/3`) / FAIL | Timed out (`>120s`) |

- **R3 Note (`6a70dc25` -> `728be7e8`)**: *`6a70dc25` Cross-Pacific `socks5` UL P16 (`0/3`) and `churn_socks5` (`err=86`) were fixed in `728be7e8`, where `socks5` `dl/bidir P16` (`16/16`), `pf_ul_P16` (`16/16`), and `churn_socks5` (`1000/1000`, `err=0`) all passed cleanly.*
- **R3 UDP & Resource Telemetry**: On `v4_new_l4mux` LAN `socks5_bidir8`, Client RSS `56.42 MiB` (`VmHWM 66.98 MiB`), `28 FDs`, `8 threads`, avg CPU `110.85%` (Server `66.33 MiB`, `24 FDs`, `110.53%`), while delivering `50.0M` (`0.0%` loss) & `150.0M` (`0–0.04%` loss) UDP UL and `18.15–36.14 Mbps` Cross-Pacific `1400B` UDP bidir (`v3`/`vanilla` failed `socks5_udp` `0/3` and dropped Cross-Pacific UDP to `0.04–0.10 Mbps`).
- **R3 Interop Spot-Check (`LAN-A` <-> `LAN-B`)**: `v4_new` <-> `v3` (`tcp://`): `1380.34 Mbps` `socks5` / `1301.47 Mbps` `pf` / `19.95 Mbps` `pf_udp`; `v4_new` <-> `vanilla` (`tcp://`): `1002.10 Mbps` `socks5` / `1037.33 Mbps` `pf` / `20.00 Mbps` `pf_udp`; `v4_new` <-> `v4_base` (`quic-hy2://`): `762.02 Mbps` `socks5` / `20.00 Mbps` `socks5_udp`.

#### R4 Violent Mixed-Workload Soak + 60s Cooldown & Red->Green Stabilization History

Concurrent soak profile: `8`-stream bidir `socks5` + `4`-stream bidir `port_forward` + `20 Mbps` `socks5_udp` (`128B`/`1400B`) + every-60s burst (`200`-op churn @ `c=32` + `32`-op `SO_LINGER` `RST` @ `c=16`) + `2x` server kill/restart reconnects at `T/3` & `2T/3` (`client` kept alive).

| Run & Binary | `T0 -> Cool` Client FDs | `T0 -> Cool` Client RSS (`VmHWM`) | `T0 -> Cool` Threads | `init -> final` `socks_bidir8` | Load Errors | Hard Gates Passed |
| --- | --- | --- | --- | --- | --- | --- |
| **LAN Red (`df9cca3a`, 30m + 60s)** | `20 -> 425` (`FAIL`) | `30.4 -> 146.4 MiB` (`187.5 MiB`, `FAIL`) | `10 -> 8` | `710.55 -> 803.73 Mbps` | `0` (`4` reconnect window) | `3 / 6` (uncovered stream FD leak) |
| **LAN Green (`6a70dc25`, 30m + 60s)** | `20 -> 20` (**PASS**) | `30.5 -> 34.5 MiB` (`86.2 MiB`, **PASS**) | `10 -> 8` (**PASS**) | `727.25 -> 747.17 Mbps` (**+2.7%, PASS**) | **`0`** (`29` bursts, `151` samples) | **`6 / 6 PASS`** |
| **LAN Green (`728be7e8`, 30m + 60s)** | `20 -> 20` (**PASS**) | `30.3 -> 34.5 MiB` (`79.4 MiB`, **PASS**) | `10 -> 9` (**PASS**) | `750.89 -> 802.66 Mbps` (**+6.9%, PASS**) | **`0`** (`29` bursts, `152` samples) | **`6 / 6 PASS`** |
| **WAN Red (`6a70dc25`, 15m + 60s)** | `20 -> 44` (`FAIL`) | `30.4 -> 63.6 MiB` (`277.8 MiB`, `FAIL`) | `10 -> 8` | `72.93 -> 42.83 Mbps` (`FAIL`) | `25` (`FAIL`) | `1 / 6` (uncovered `confirmed_peers` / `Rst` drop bug) |
| **WAN Green (`728be7e8`, 15m + 60s)** | `20 -> 20` (**PASS**) | `30.4 -> 35.0 MiB` (`91.1 MiB`, **PASS**) | `10 -> 8` (**PASS**) | `73.09 -> 75.47 Mbps` (**+3.3%, PASS**) | **`1`** (`t=34.6s` `pf_bidir4 http_hdr:11`; `0` errors `t=35..900s`, `0` `socks_bidir8` errs) | **`5 / 6` Hard Gates PASS** (`0` leaks, `rss_tail_non_monotonic=True`) |

#### CI & Teamwork Gate Ledger (`728be7e8` & Final Verified Trunk `4f0e2724`)

- **Red->Green CI Proofs (All Temp Branches Deleted)**:
  - Track A + `L4Mux` (`30831f18`): Red CI `47998904430` (`2241 passed, 10 failed`) -> Green `48074159115` (`728be7e8`, `2254 passed, 0 failed`).
  - `SOCKS5` UDP Assoc Control-Close Cleanup (`2cb52855`): Red CI `48038019051` (`2251 passed, 1 failed`) -> Green `48074159115`.
  - `L4Mux` `confirmed_peers` + Reliable `Rst` (`acc89011`): Red CI `48074237140` (`2251 passed, 3 failed`) -> Green `48074159115`.
  - Pre-M1–M4 Red CI Proof (`18a55d6d` atop `728be7e8`): `48257035780` (`2255 passed, 7 failed, 5 skipped`) -> Fixed across M1–M4 (`bee933f8`..`4f0e2724`).
- **Final Code/Test CI Gates (Historical `4f0e2724` Replay Milestone; `v4.0.0-9+` M1–M4 Verification Runs on Current CI)**:
  - `rustup run 1.95 cargo fmt --all -- --check`: **PASS** (`exit 0`).
  - `rustup run 1.95 cargo metadata --format-version 1 --locked`: **PASS** (`exit 0`).
  - GitHub Actions `test.yml` (`48281511846`): **`success`** (`Node CI tests`, `clippy --all-targets --features full --all -- -D warnings`, `cargo hack --each-feature`, `wasm32-wasip1`, `Cargo.lock`, full Linux nextest).
  - GitHub Actions `core.yml` (`48281518215`): **`success`** (all **17/17** cross-platform musl/FreeBSD/macOS/Windows release targets + web + Magisk).

### 4.5 `v4.0.0-9` High-BDP WAN Root-Cause Postmortem & Mandatory Multi-Protocol Benchmark Methodology

A comprehensive audit following `v4.0.0-9` (`a432b4b6`) identified why the earlier Section 4.2–4.4 benchmarks missed a severe **`~14.6%` inner TCP packet drop (`54–58 Mbps` vs `164 Mbps` direct TCP, `4,816–6,079 Retr`)** observed on a real `146.2 ms` RTT trans-Atlantic/trans-continental WAN link, and led to the M1–M4 cross-protocol datapath remediation:

1. **Why Earlier Benchmarks Missed the `146 ms` WAN TUN Loss**:
   - **Tiny-BDP "WAN Pair" (`0.27 ms` RTT)**: `Host-06 <-> Host-07` in Section 4.2 had `0.27 ms` RTT (`~8.4 KiB` BDP at `248 Mbps`, ~6 packets), so `host_packet_channel(256)` (`~346 KiB`), `create_packet_recv_chan(128)` (`~173 KiB`), `MpscTunnel(32 + 480)`, and `tls-stealth` `MAX_PENDING_TLS_WRITE_BYTES(64 KiB)` never filled under steady-state traffic. Warning signs were already visible in `lan_05_rtt_150ms_sym` (`25.50 Mbps`, a 97% collapse from `807.75 Mbps`) and `lan_h3_h4` Kernel TUN UDP `100M` (`15.363%` loss).
   - **Missing `Retr` & Internal Drop Accounting**: Prior tables reported `iperf3` Mbps/IQR and `p50 RTT` without recording TCP retransmissions (`Retr`), `/proc/net/snmp` UDP errors, or `PeerManager` vs `tun0` packet deltas (`~5,918` packets silently dropped at `TRACE` inside `NicPacketProcessor::try_send` while `quic-hy2` had already ACKed the outer UDP flight).
   - **Over-Indexing on `L4Mux` & Omission of `v4_new_tun` on High-RTT WAN**: Section 4.4 R3/R4 focused on `--no-tun` `L4Mux` (which bypasses `host_packet_channel` and `BiLock<AsyncDevice>`) and omitted `v4_new_tun` on the `~180 ms` Cross-Pacific link (`Edge-APAC` was also uplink-limited to `~42 Mbps`), while leaving `tls-stealth://`, `quic://`, `ws://`, `wss://`, `wg://`, and `faketcp://` without high-BDP bulk/burst benchmarks.
   - **Mathematical `1 MiB` Window Ceilings on `--no-tun`**: Both `DEFAULT_SMOLTCP_STREAM_BUFFER_SIZE` (`1 MiB`) and `L4_MUX_INITIAL_RX_WINDOW` (`1 MiB`) mathematically capped single-stream TCP at `1 MiB * 8 / 0.1462s = 57.38 Mbps` on a `146.2 ms` link (`164 Mbps` underlay).
2. **Automated Deterministic High-BDP CI Coverage (`easytier::tests::high_bdp_netns`)**:
   - Isolated Linux `ip netns` + `tc qdisc replace ... netem limit 10000 delay 75ms` per direction (`150 ms` RTT) covering:
     - Kernel TUN `4 MiB` TCP bulk integrity + `> 512` (`600` variable-length) back-to-back UDP packet burst across **`quic-hy2` (`jitter-bbr`, `jitter-brutal` `100M` Brutal, `hybrid-stream`, `salamander`), `tls-stealth`, `quic`, `tcp`, `udp`, `ws`, `wss`, `wg`**, asserting `0` packet truncation/concatenation corruption and `0` `NicChannelDrops` / `MpscExpiredDrops` / `UdpSessionDrops`.
     - `--no-tun` `L4Mux` + `smoltcp` `4 MiB` TCP transfers and `SOCKS5 UDP ASSOCIATE` at `150 ms` RTT + closed-port `L4Mux` `ConnectionRefused` (`0x05`) and `smoltcp` prompt termination verification.
     - 3-node slow-peer isolation test (blackholed/saturated Peer B under `2500`-packet flood does not starve or deadlock concurrent `150 ms` RTT Peer A <-> Peer C traffic).
3. **Mandatory Live High-RTT (`> 100 ms`) Multi-Protocol Benchmark & Telemetry Checklist**:
   - Every future high-BDP WAN acceptance run MUST test **both** forward and `-R` `iperf3` TCP (`-t 8`, `-P 1` & `-P 4`) plus paced UDP (`-u -b 150M -t 5`) across **`quic-hy2` (`jitter-bbr`, `hybrid-stream`, `salamander`), `tls-stealth`, `quic`, `tcp`, `udp`, `ws`, `wss`, `wg`**, and `--no-tun --socks5` (`L4Mux` & `smoltcp`), and record:
     1. `iperf3` throughput (Mbps) **and** TCP `Retr` count,
     2. `easytier-cli -o json peer` RX/TX byte & packet deltas,
     3. `ip -s link show tun0` RX/TX byte & packet deltas (computing internal `PeerManager <-> tun0` loss),
     4. `StatsManager` / Prometheus `nic_channel_drops`, `mpsc_expired_drops`, and `udp_session_drops` deltas,
     5. `/proc/net/snmp` `Udp: RcvbufErrors` / `SndbufErrors` deltas.
   - **Live High-BDP WAN Multi-Protocol Re-Verification (`WAN-EU-1vCPU` `198.51.100.14` <-> `WAN-US` `203.0.113.13`, `145.75 ms` RTT, `0%` physical loss, MTU `1352`)**:
     - Direct physical underlay baseline: Rev TCP (`-R`, 8s) `165.47 Mbps` (`187.96 Mbps` steady 2–8s, `0` `Retr`; `-R -P 4` `528 Mbps`), Fwd TCP (5s) `122.61 Mbps` (`0` `Retr`), Rev UDP `150M` `149.99 Mbps` (`0.000%` loss).
     - Pre-fix `v4.0.0-9` (`a432b4b6`) `quic-hy2` baseline: Rev TCP `59.41 Mbps` (`66.80 Mbps` steady, **`7,930` `Retr`**) with **`8,373` packets silently dropped** between `PeerManager` (`57,227`) and `tun0` (`48,854`).
     - Post-remediation isolated sidecar results (**`0` reverse TCP `Retr` and `0` `nic_channel_drops` / silent TUN ingress drops across all 11 TUN protocol modes**; remaining single-stream L3 TUN vs GRO `eth0` `rwnd` difference is bounded by `WAN-EU-1vCPU`'s `net.ipv4.tcp_rmem = 6 MiB` un-coalesced `1352 B` `sk_buff` `truesize`, and forward single-flow TX by unmodified `net.core.wmem_max = 208 KiB` on `WAN-EU-1vCPU`):

       | Transport / Mode | Rev TCP Avg (`-R`, 8s) | Rev Steady (2–8s) | Rev `Retr` | Fwd TCP Avg (5s) | Rev UDP `150M` Loss | `nic_channel_drops` / Silent TUN Drops |
       | --- | ---: | ---: | ---: | ---: | ---: | ---: |
       | `quic-hy2` (`jitter-bbr`, default) | `91.77 Mbps` | `103.82 Mbps` | **`0`** | `65.88 Mbps` | `0.000%` (`149.99 Mbps`) | **`0`** (`74,667` vs `74,660`) |
       | `quic-hy2` (`hybrid-stream`) | `90.73 Mbps` | `102.59 Mbps` | **`0`** | `67.13 Mbps` | `0.000%` (`149.98 Mbps`) | **`0`** (`73,945` vs `73,938`) |
       | `quic-hy2` (`salamander`) | **`99.74 Mbps`** | **`112.86 Mbps`** | **`0`** | `68.75 Mbps` | `0.000%` (`149.97 Mbps`) | **`0`** (`80,775` vs `80,768`) |
       | `quic-hy2` (`Brutal 200M`) | `85.91 Mbps` | `97.08 Mbps` | **`0`** | **`77.40 Mbps`** | `0.000%` (`149.97 Mbps`) | **`0`** (`69,821` vs `69,814`) |
       | `tls-stealth` (HTTPS `404` decoy verified) | `78.71 Mbps` | `89.07 Mbps` | **`0`** | `60.70 Mbps` | `23.776%` (single-TCP cap) | **`0`** (`64,203` vs `64,198`) |
       | `quic` (`ETQ1`/v1) | `84.66 Mbps` | `95.76 Mbps` | **`0`** | `66.30 Mbps` | `0.000%` (`149.99 Mbps`) | **`0`** (`68,793` vs `68,785`) |
       | `tcp` | `83.64 Mbps` | `94.50 Mbps` | **`0`** | `36.90 Mbps` | `5.548%` | **`0`** (`68,793` vs `68,785`) |
       | `udp` | `76.83 Mbps` | `86.69 Mbps` | **`0`** | `75.21 Mbps` | `0.000%` (`149.98 Mbps`) | **`0`** (`63,634` vs `63,627`) |
       | `ws` | `84.66 Mbps` | `95.71 Mbps` | **`0`** | `50.58 Mbps` | `4.335%` | **`0`** (`68,792` vs `68,785`) |
       | `wss` | `88.28 Mbps` | `100.16 Mbps` | **`0`** | `56.66 Mbps` | `0.051%` (`149.99 Mbps`) | **`0`** (`71,883` vs `71,876`) |
       | `wg` | `79.45 Mbps` | `89.69 Mbps` | **`0`** | `67.12 Mbps` | `0.000%` (`149.97 Mbps`) | **`0`** (`64,669` vs `64,662`) |

     - `--no-tun --socks5` (`L4Mux`, `16 MiB` bulk + closed-port `0x05` probe at `145.75 ms` RTT): `quic-hy2` `88.57 Mbps` & `150.3 ms` (`1 RTT`) `0x05` (`0` drops); `tls-stealth` `74.54 Mbps` & `156.5 ms` (`1 RTT`) `0x05` (`0` drops).
     - Resource & `-R -P 4` telemetry: `quic-hy2` (`80.8 Mbps` 8s `-P 4` avg, `0` internal drops) `VmRSS` `20.7–33.2 MiB`, `22–25` FDs, sender CPU `29.1%` of 1 core (`WAN-US`), receiver CPU `84.5%` of 1 core (`WAN-EU-1vCPU`, incl. synchronous kernel `/dev/net/tun` `netif_rx` + netfilter `stime`); `tls-stealth` (`76.9 Mbps` 8s `-P 4` avg, `0` internal drops) `VmRSS` `31.4–32.7 MiB`, `23` FDs, sender CPU `21.5%` of 1 core, receiver CPU `84.4%` of 1 core.

---

## 5. Official Upstream Protocol Support & Interop Matrix (`vanilla-v2.7.1`)

All official upstream EasyTier protocols were audited at source level (`easytier-core/src/connectivity/protocol/`, `easytier-core/src/connectivity/manual/`, `easytier/src/tunnel/`) and verified after M1–M4 fixes in **both** GitHub Actions CI (`easytier::tests::protocol_compat::*`, `stealth_auto_mesh::*`) **and** live isolated WAN cluster runs (`VPS-A` `203.0.113.10` <-> `VPS-B` `203.0.113.20`) against official `vanilla-v2.7.1` (`2.7.1-0d9c52b1-20261115`).

### Audit & Defect Fixes Landed (M1–M4)
- **FakeTCP Early-Packet Race (`easytier/src/socket/fake_tcp/{stack.rs,mod.rs}`)**: Previously, `listen_socket()` dropped pre-`accept` inbound `SYN`/data frames arriving before socket allocation. Fixed with a bounded `early_packets` ring buffer in `StackState` (max 64 tuples, 8 packets/tuple, 5s TTL) + `FakeTcpSocketListener::prewarm_stack`, verified by `early_payload_packets_are_buffered_until_established_socket_is_allocated` and live `VPS-A <-> VPS-B` `faketcp` interop.
- **`txt://` & `srv://` Posture Filtering (`easytier-core/src/connectivity/manual/discovery.rs`)**: Previously tested only in static unit tests; audited and verified end-to-end under both `auto` (`StealthFirst` prefers `quic-hy2://`, emits `txt-quic-hy2` / `srv-quic-hy2`) and `compatibility-first` (dialed `txt-tcp` / `srv-tcp`, falls back to `tcp` when TXT/SRV advertises only vanilla schemes).

| Scheme | Prior Status | Code Audit Location | CI Tests (`4f0e2724`) | Live Cluster vs `vanilla-v2.7.1` (`VPS-A` <-> `VPS-B`) | Posture Behavior (`auto` vs `compat`) |
| --- | --- | --- | --- | --- | --- |
| `tcp` | Tested (perf only) | `easytier-core/src/tunnel/tcp.rs`, `protocol/raw.rs` | `all_upstream_schemes_smoke` | **PASS both ways** (`0.224ms` v4->van, `0.396ms` van->v4, `SOCKS5` OK) | Enabled as fallback in `auto` (`StealthFallback`) & `compatibility-first`; suppressed in `stealth-first` |
| `udp` | Tested (perf only) | `easytier-core/src/tunnel/udp.rs`, `udp_nat` | `all_upstream_schemes_smoke` | **PASS both ways** (`0.282ms` / `0.426ms`, `SOCKS5` OK) | Enabled as fallback in `auto` (`StealthFallback`) & `compatibility-first`; suppressed in `stealth-first` |
| `ws` | **Untested vs vanilla** | `easytier/src/tunnel/websocket.rs` | `all_upstream_schemes_smoke` | **PASS both ways** (`0.203ms` / `0.199ms`, `SOCKS5` OK) | Requires `compatibility-first` or explicit `-p`/`-l` |
| `wss` | **Untested vs vanilla** | `easytier/src/tunnel/websocket.rs` | `all_upstream_schemes_smoke` | **PASS both ways** (`0.215ms` / `0.516ms`, `SOCKS5` OK) | Requires `compatibility-first` or explicit `-p`/`-l` |
| `wg` | **Untested vs vanilla** | `easytier/src/tunnel/wireguard.rs` (`boringtun`) | `all_upstream_schemes_smoke` | **PASS both ways** (`0.560ms` / `0.541ms`, `SOCKS5` OK) | Requires `compatibility-first` or explicit `-p`/`-l` |
| `quic` (`ETQ1`/v1) | Tested v4<->v4 only | `easytier/src/tunnel/quic.rs` | `all_upstream_schemes_smoke`, `accepted_udp_session_supports_multiple_quic_connections` | **PASS both ways** (`0.274ms` / `0.450ms`; `VersionMismatch` v1 fallback verified) | Excluded from `auto` (`StealthFallback`) & `stealth-first` bare `-l`; enabled in `compatibility-first` |
| `faketcp` | **Untested on v4** | `easytier/src/socket/fake_tcp/` | `faketcp_ipv6_and_netns_listener_test`, `early_payload_packets_...` | **PASS both ways** (`0.277ms` / `0.169ms`, `SOCKS5` OK) | Requires `compatibility-first` (`CAP_NET_RAW`/BPF on Linux) |
| `ring` | **Untested explicitly** | `easytier-core/src/tunnel/ring.rs` | `all_upstream_schemes_smoke` (`ring://` node pair) | N/A (in-process memory ring, no network wire framing) | Always allowed locally (Exempt from `StealthFirst` network filter) |
| `txt://` / `srv://` | **Untested E2E/live** | `easytier-core/src/connectivity/manual/discovery.rs` | `srv_and_txt_discovery_respects_transport_priority` | **ALL 6 PASS** in `etm5_dns` netns (`txt_stealth` `0.30ms`, `txt_compat` `0.39ms`, `srv_stealth` `0.19ms`, `srv_compat` `0.43ms`, `txt_van_fallback` `0.27ms`, `srv_van_fallback` `0.27ms`) | `auto` / `stealth-first` prefers `quic-hy2` / `tls-stealth` & falls back to `tcp` if absent; `compat` selects `tcp` |
| `quic-hy2` & `tls-stealth` (v4 stealth) | Tested (wire audit) | `easytier/src/tunnel/{quic_hy2/,tls_stealth.rs}` | `stealth_auto_mesh::*`, `l4_mux_e2e::*`, `protocol_compat::*` | **Negative isolation PASS** under `stealth-first` (`:11014` only, `vanilla` `tcp://27410` & `quic://27414` dial attempts = `0` peers) + `400ms` Happy-Eyeballs failover | Primary stealth listeners (`11014/UDP` + `11014/TCP`) in `auto` (`StealthFallback`) & `stealth-first` |

---

## 6. Dual-Stack IPv6 & True IPv6-Only Verification (`4f0e2724`)

### Code Audit & Defects Fixed
1. **`L4MuxUdp` / `L4MuxUdpNat` IPv6 Default Bind Fix (`easytier/src/socket/udp.rs`)**: Previously, `create_udp_socket()` defaulted `local_addr: None` to `0.0.0.0:0` even when `SocketContext.ip_version == IpVersion::V6`, breaking `L4MuxUdpNat` (`proxy_nat()`) on IPv6 targets. Fixed to bind `[::]:0` with `only_v6 = true` when `ip_version == IpVersion::V6`; verified by `proxy_nat_ipv6_context_defaults_to_ipv6_bind_and_exchanges_datagram`.
2. **True IPv6-Only Listener Resilience (`easytier-core/src/listener/{plan.rs,transport.rs,mod.rs}`, `easytier-core/src/instance/mod.rs`)**: Verified via `wildcard_group` / `must_succeed: false` that when `0.0.0.0` bind fails or no IPv4 address exists on an IPv6-only host, bare `-l 11010` expands `quic-hy2://0.0.0.0:11014` (`must_succeed: false`) + `quic-hy2://[::]:11014`, surviving IPv4 bind failure cleanly without tearing down the node (`ipv6_only_bare_listener_succeeds_when_ipv4_unavailable`). Note also a minor non-blocking boundary for manual `-p quic-hy2://hostname:port`: external connectors resolve domains via `easytier/src/common/dns.rs::socket_addrs()` rather than the NetNS-scoped `RuntimeDnsResolver` (whereas IP literals and `DirectConnectorData::connect_ordinary` already use `RuntimeDnsResolver` / IP hosts).
3. **Architecture Boundaries Verified (Not Silent Failures)**:
   - **`--no-tun` `SOCKS5` TCP over IPv6**: Handled by `L4MuxTcp` across reliable schemes (`quic-hy2`, `tls-stealth`, `tcp`, `ws`, `wss`, `quic`). Lossy schemes (`udp`, `wg`) deliberately return `has_reliable_direct_conn() == false`, and `smoltcp` is IPv4-only (`wait_data_plane_net` carries `Ipv4Inet`), so `--no-tun` IPv6 `SOCKS5` TCP over `udp6`/`wg6` cleanly returns RFC 1928 `AddressTypeNotSupported` (`0x08`) while Kernel TUN over `udp6`/`wg6` passes full IPv6 traffic.
   - **IPv6 `MagicDNS` Scope**: `MagicDNS` local DNS zone maps IPv4 virtual interfaces/records; IPv6 overlay resolution uses explicit virtual IPv6 (`--ipv6`) or `--dhcpv6`.

### Isolated Linux `ip netns` (Zero IPv4) & Native Global IPv6 WAN Evidence

- **True IPv6-Only `ip netns` (`etm5_a` <-> `etm5_b`, `127.0.0.1` flushed on `lo`, zero IPv4 addresses or routes)**:
  - Bare `-l 27410` + `--socks5 27418` + `--port-forward "udp://[::1]:27419/[fd00:2740::2]:27439"`:
    - `SOCKS5 TCP` (`[::1]:27418` -> `[fd00:2740::2]:27438`): **PASS**
    - `SOCKS5 UDP ASSOCIATE` (`ATYP=0x04` IPv6, `512B` & `1500B` payloads): **PASS**
    - `PortForward IPv6 UDP` (`512B` & `1500B`): **PASS**
  - Kernel TUN + `--dhcpv6` inside zero-IPv4 `ip netns`: auto-assigned `fd00:2742::/64` peer address and passed `ping -6 fd00:2742::1`: **PASS**.
- **Native Global IPv6 WAN (`VPS-A` `2001:db8:1::10` <-> `VPS-B` `2001:db8:2::20`)**:

| Transport / Mode | `--no-tun` / TUN | Result | Measured Metrics |
| --- | --- | --- | --- |
| `quic-hy2://[::]:27414` (`h3`, `auto`-SNI) | `--no-tun` (`L4Mux`) | **PASS** | `2 MiB` SOCKS5 POST `164.34 Mbps`, `1450B` UDP echo `OK`, `0.17ms` `p2p`, RSS `31.9 MiB`, `20/20` IPv6 pcap pkts |
| `quic-hy2://[::]:27414?stealth=salamander` (IPv6 PMTU `1416`) | `--no-tun` (`L4Mux`) | **PASS** | `2 MiB` SOCKS5 POST `155.02 Mbps`, `1450B` UDP echo `OK`, `0.24ms` `p2p`, RSS `31.6 MiB`, `20/20` IPv6 pcap pkts |
| `tcp://[::]` / `ws://[::]` / `wss://[::]` / `quic://[::]` | `--no-tun` (`L4Mux`) | **ALL 4 PASS** | `tcp6` `0.19ms`, `ws6` `0.35ms`, `wss6` `0.26ms`, `quic6` `0.65ms` (`SOCKS5` HTTP OK) |
| `udp://[::]` / `wg://[::]` | Kernel TUN (`etm5tun0`) | **ALL 2 PASS** | `udp6` `0.29ms` (`ping -6` + HTTP OK), `wg6` `0.57ms` (`ping -6` + HTTP OK) |

---

## 7. Bootstrap Peer Snapshot & Disaster Recovery Verification (`4f0e2724`)

### Code Audit & Defect Fixed (M1)
- **Persistence Format & Scope (`easytier/src/instance/host.rs`, `easytier/src/core.rs`)**: `--state-dir <DIR>` persists `<state_dir>/bootstrap_peers_<instance>.json` (`{"version":1,"urls":[...]}` via atomic temp-file + rename every 30s with 5s debounce while running and on clean shutdown), preserving `quic-hy2://` URLs with `?stealth=salamander`, `?profile=`, and bracketed IPv6 literals (`[2001:db8:1::10]:27424`).
- **Root-Cause Defect Fixed (`easytier-core/src/connectivity/direct/mod.rs`)**: Previously, `collect_cacheable_listeners()` relied on `url.host()` parsing `"0.0.0.0"` on non-special schemes (`quic-hy2://0.0.0.0:27414?stealth=salamander`) as `Host::Domain("0.0.0.0")`, failing wildcard substitution when rewriting `GetIpListResponse` addresses from peers. Fixed by explicitly parsing `IpAddr` from `Host::Domain` strings and rewriting via `set_host`; verified by `cacheable_listeners_preserve_zero_ipv4_literal_and_v6_wildcard`.

### Verified Disaster Recovery Matrix
- **CI E2E (`4f0e2724`)**: `bootstrap_snapshot_persists_while_running_and_recovers_after_seed_loss` & `bootstrap_snapshot_restore_respects_stealth_first_filter` (**PASS**).
- **Live 3-Node Cluster DR (`Seed` + `NodeB` on `VPS-A`, `NodeA` on `VPS-B`, `--state-dir`, `salamander`)**:
  1. `NodeA` booted pointing only to `Seed`, formed P2P to `NodeB`, and persisted `bootstrap_peers_m5nodea.json` **while still running** (`live_snapshot_ok=True`, preserving both IPv4 & `[2001:db8:1::10]:27424?stealth=salamander` URLs).
  2. `Seed` was permanently terminated (`SIGKILL`), then `NodeA` was terminated (`SIGKILL`, no graceful shutdown) and restarted pointing **only** to the dead `Seed`: `NodeA` recovered `p2p quic-hy2` connectivity to `NodeB` (`0.27ms` latency) and served HTTP traffic (`M5_OK:dr_mesh:/dr_recover`, `sigkill_recovery_ok=True`).
  3. **StealthFirst Restore Filter (`R4-B3`)**: Injected an unmasked decoy `tcp://127.0.0.1:27451` alongside `quic-hy2://[2001:db8:1::10]:27424?stealth=salamander` into `bootstrap_peers_m5nodea.json` under `auto` posture, restarted `NodeA`: recovered mesh over IPv6 `quic-hy2` with **`TCP_DECOY_HITS=0`** (`stealth_first_restore_filter_ok=True`).

---

## 8. Three-Way Comparison (`Upstream v2.7.1` vs `Legacy v3` vs `v4`) & Upstream Replayability Audit

### 8.1 Three-Way Architecture & Feature Comparison

| Dimension | Official Upstream `v2.7.1` (`0d9c52b1`) | Archived Legacy `v3` (`cec4ad83` / `v3.0.16-4`) | Current `v4` (`4f0e2724`, atop `dbd665d2`) |
| --- | --- | --- | --- |
| **Diff Footprint vs Upstream** | Baseline (`0d9c52b1`, 35 commits behind fork base `dbd665d2`) | `1427` files changed (`+252,193` / `-269,266` lines) vs `v2.7.1` | **`161` files changed (`+32,280` / `-1,193` lines)** across `32` commits atop `dbd665d2` |
| **External Sidecars / C FFI** | None (single binary) | Required `easytier-gost` (`~34–37 MiB` extra RSS) + embedded `Mihomo`/`sing-box` Go core | **Removed (`0` sidecars)**: single pure-Rust binary (`7.92 MiB` musl static ELF) |
| **Stealth Wire & Obfuscation** | None (`ETQ1`/raw TCP/UDP/WG/WS/WSS/FakeTCP) | Custom XOR/padding across legacy schemes, incompatible wire with `v2.7.1` | **Dual TLS 1.3 stealth (`quic-hy2://` `h3` UDP + `tls-stealth://` `h2`/`http/1.1` TCP on `:11014`)** with auto-SNI, exporter auth, RFC `404`/`GOAWAY` decoys, optional `--stealth-fallback-addr` Trojan-style real-site splice, optional `Salamander` UDP obfuscation, default `auto` (`StealthFallback`) `:11010` + STUN interop, and `--transport-priority stealth-first` `:11014`-only lockdown |
| **Built-In `SOCKS5` & `--no-tun` Data Plane** | Basic `smoltcp` TCP-only `SOCKS5` (`UDP ASSOCIATE` broken/missing) | Delegated to `easytier-gost` sidecar (`2` process hops) | Native **`L4Mux` (`4 MiB` RX window, `<=16 KiB` single-TLS-record chunks, `PollSender` + `poll_write_vectored`) + Track A batched `smoltcp` (`1 MiB` stream window, with `< 512 MiB` / 32-bit / WASI low-memory guard at `256 KiB` + `64`-socket cap, `assembler-max-segment-count-32`, prompt `RST` -> `ConnectionRefused`)** (`SOCKS5` TCP + RFC 1928 `UDP ASSOCIATE` + RFC 1929 auth + `--port-forward` + subnet proxy; `2.4x–4.3x` faster LAN/WAN, `1000/1000` `err=0` churn) |
| **TUN Restriction Resilience** | Fatal exit on `EPERM` / `ENOENT` | Fatal exit (`easytier-core` + `Mihomo` crash) | **Auto-fallback** to `--no-tun` on unprivileged/no-`/dev/net/tun` hosts (unless explicit `--dev-name`/`--ipv4`/strict TUN) |
| **Bootstrap Disaster Recovery** | None (ephemeral peers lost if seed dies) | Complex `bootstrap_peer_helper` / pause cooldowns + sidecar state | Native `<state_dir>/bootstrap_peers_<instance>.json` periodic + shutdown snapshot with `StealthFirst` restore filtering |
| **Deprecated / Removed from `v3`** | N/A | Present in `v3` | Deprecated/removed: `easytier-gost` sidecar, `Mihomo`/`sing-box` Go embed & geoip/rule-provider plumbing, legacy `v3` obfuscated UDP/TCP dialers, heavyweight Tauri/C-library proxy chains |
| **Newly Added vs Both `v3` & `v2.7.1`** | — | — | `quic-hy2` (`h3`/`salamander`/tuned `Hy2BbrController`/Brutal + `jitter-bbr` + `hybrid-stream` shard isolation + `send_datagram_wait` / `DatagramBypassSink` + dynamic `set_send_window`), `tls-stealth` (`h2`/`http/1.1`, `512 KiB` `MAX_PENDING_TLS_WRITE_BYTES` + contiguous `TlsChunkDrain`, `32 KiB`/`16 KiB` `FramedReader` spare, idle-TX `flush_notifier`, Linux TCP BBR, anti-Slowloris supervisor, `--stealth-fallback-addr`), 3-state `TransportPosture` (`StealthFallback` default + `StealthFirst` + `Compatibility`) + `400ms` Happy-Eyeballs + QoS-tolerant `quic-hy2` retention & prompt active-flow failback (`fallover`), conditional 1-hop `1x` AEAD bypass, `4096` `host_packet_channel` + `512` `UDP_SESSION_QUEUE_CAPACITY` + `MpscTunnel` sparse-flow DRR + lock-free Unix `AsyncFd` 1-pkt-per-`send()` TUN sink, `L4Mux`, native UDP `SOCKS5` (with `< 512 MiB` `smoltcp` OOM guard), `--state-dir` DR |

### 8.2 Upstream Divergence Footprint & Proto Tag Ledger (`dbd665d2..4f0e2724`)

- **Diff Breakdown by Top-Level Directory** (`161` files: `18` newly added `A`, `2` deleted `D`, `141` modified `M`):
  - `easytier-core`: `93` files (`+19,349 / -853` lines; `6` new, `87` modified)
  - `easytier`: `39` files (`+11,355 / -282` lines; `7` new, `32` modified)
  - `.github`: `9` files (`+695 / -32`), `docs`: `4` files (`+454 / -1`), `easytier-web`: `8` files (`+304 / -9`), `README.md`/`README_CN.md`/`AGENTS.md`/`Cargo.*`/`easytier-go`: minor (`<100` lines each), `easytier-proto`: `2` files (`+16 / -0`).
- **Reserved Protocol & Protobuf Tag Ledger (Upstream Conflict-Free)**:
  - `common.Flags` (`easytier-proto/proto/common.proto`): **`180..189`** (`180` `transport_priority`, `181` `stealth_mode`, `182` `stealth_sni`, `183` `quic_tx_mbps`, `184` `quic_rx_mbps`, `185` `stealth_cert_path`, `186` `stealth_key_path`, `187` `quic_hy2_profile`, `188` `stealth_fallback_addr`, `189` `quic_accept_peer_rx_mbps`).
  - `common.PeerFeatureFlag`: **`12`** (`l4_mux`).
  - `PacketType` (`easytier-core/src/packet/mod.rs`): **`22..24`** (`22` `L4MuxTcp`, `23` `L4MuxUdp`, `24` `DataWithL4MuxSrcModified`).

### 8.3 Live Upstream Sync Check & Concrete Rebase / Replay Procedure

- **Fetched `upstream/main` Comparison (`dbd665d2` -> `d6a1b6dc`, `6` upstream commits ahead)**:
  - Upstream commits fetched: `42f076f2` (`gui`), `beef3adb` (`proxy` queue drop counter), `79a23e77` (`boringtun 0.7.1`), `bbd31564` (`socks5` half-closed progress), `4efa852c` (`Noise msg3` secret digest), `d6a1b6dc` (`proxy` non-TCP packet fix).
  - **Exact File Overlap** (`15` upstream-touched files $\cap$ `161` v4-touched files = **only `8` files**):
    1. `Cargo.lock` & `easytier/Cargo.toml` (`boringtun` bump)
    2. `easytier-core/src/gateway/socks5/{adapter.rs,server.rs}` (`bbd31564` half-close handling vs `L4Mux`/Track A)
    3. `easytier-core/src/peers/conn/{peer_conn.rs,peer_map.rs}` + `easytier-core/src/peers/{context.rs,tests.rs}` (`4efa852c` Noise msg3 + `1x` AEAD bypass hooks)
- **Top Upstream Conflict Hotspots (`dbd665d2..4f0e2724` modified core files)**:
  - `easytier-core/src/peers/peer_manager.rs` (`+1146 / -57`), `easytier-core/src/peers/conn/peer.rs` (`+813 / -33`), `easytier-core/src/connectivity/direct/mod.rs` (`+788 / -25`), `easytier-core/src/listener/mod.rs` (`+736 / -29`), `easytier/src/core.rs` (`+608 / -75`), `easytier-core/src/gateway/socks5/{server.rs,host.rs}` (`+1161 / -106`), `easytier/src/instance/host.rs` (`+466 / -6`), `easytier-core/src/connectivity/manual/mod.rs` (`+448 / -64`), `easytier-core/src/gateway/dataplane/mod.rs` (`+417 / -51`).
- **Recommended Rebase / Replay Procedure**:
  1. **Fetch & Branch**: `git fetch upstream main --no-tags` and create a clean replay branch `codex/v4-replay-<upstream-sha>` atop the target `upstream/main` commit.
  2. **Replay Order (Clean Patch Grouping rather than 32-commit raw history)**:
     - **Layer 1 (Proto & Flags)**: `easytier-proto` (`180..189` + `PeerFeatureFlag = 12` + `PacketType = 22..24`), resolve any adjacent `common.Flags` numbers only if upstream added `<=179`.
     - **Layer 2 (`quic-hy2` & `tls-stealth` Standalone Transports)**: cherry-pick `easytier/src/tunnel/{quic_hy2/*,tls_stealth.rs,stealth_tls.rs}` + `Cargo.toml`/`Cargo.lock` (`quinn`, `rustls`, `tokio-rustls`, `blake2`), verifying `boringtun` / `quinn` versions.
     - **Layer 3 (`TransportPriority` / Posture / Hysteresis / DR / `1x` AEAD)**: replay `connectivity/{direct,manual,transport_priority,hole_punch,stun}`, `listener`, and `peers/` (`conn/*`, `peer_manager.rs`), taking extra care on `peer_conn.rs` Noise `msg3` (`4efa852c`) and `1x` AEAD invariants.
     - **Layer 4 (`L4Mux` + Track A + SOCKS5/Dataplane)**: replay `gateway/{l4_mux,dataplane,socks5}`, re-applying upstream half-close guards (`bbd31564`) alongside `L4MuxTcp`.
     - **Layer 5 (Host Runtime, Bootstrap DR, Socket Fixes, Tests & CI)**: replay `easytier/src/{core.rs,instance/host.rs,socket/*,tests/*}` and `.github/workflows/*`.
  3. **Verification Gate**: Run `rustup run 1.95 cargo fmt --all -- --check` and `rustup run 1.95 cargo metadata --format-version 1 --locked` locally, push candidate branch to verify GitHub Actions `test.yml` (2260+ nextest, WASI, clippy, `cargo hack`) and `core.yml` (17 targets), then run sanitized cluster R2/R3/R4 spot-checks before moving `codex/v4-trunk`.

---

## 9. Rejected Performance Experiments & Postmortem Ledger (2026-12-17)

> [!CAUTION]
> **DO NOT RE-PROPOSE WITHOUT STRUCTURAL PREREQUISITES**: The experiments below were rigorously evaluated against historical repository evidence and back-to-back live A/B benchmarks on `v4.0.0-11` (`deb0fd1b`) and **permanently rejected** due to verified performance regressions or negative ROI. Reference this section directly instead of repeating the investigation.

### 9.1 Rejected Option B: Linux TUN `IFF_VNET_HDR` / `tun-rs` Software GSO/GRO Offload

- **Status**: **Permanently Rejected (Negative ROI / Won't Do)**
- **Proposal Evaluated**: Enable `IFF_VNET_HDR` (`virtio_net_hdr`) software TCP GSO/GRO batching on the Linux TUN interface (or via `tun-rs` offload paths) to amortize per-packet TUN syscalls and copy overhead.
- **Verified Historical Failure Evidence (Pre-`v4` Postmortem & Reverted Commits)**:
  - Archived postmortem ([`docs/archive/v3-legacy/lessons-learned-digest.md`](archive/v3-legacy/lessons-learned-digest.md)) and repository revert chain (`7f679765` *add isolated TUN GSO offload path* -> `35c81d5b` *revert: drop regressive GRO scratch expansion*; `8b48153a` *add Leaf Linux TUN offload candidate* -> `95f32790` *Revert*; `501116cd` *veth nic fallback and failover safeguards*):
    1. **Oversized 64 KiB software GRO coalescing on WAN TCP** broke TCP ACK clocking and caused a **`-51%` WAN throughput regression** in controlled benchmarks.
    2. **Unconditional `recvmmsg` / batching overhead** on low-depth sockets increased single-packet syscall CPU by **`+60%`**.
    3. **Kernel portability & failure surface**: Older production Linux hosts (for example CentOS 7 Linux `3.10`) lack modern TUN `IFF_VNET_HDR` / GSO/GRO capabilities, and malformed `virtio_net_hdr` checksum/segmentation flags create silent drops and fallback complexity across mixed kernel fleets.
    4. **Already superseded on the real bottleneck**: Under `v4`, outer underlay UDP already performs real OS/NIC offload via `quinn-udp` (`UDP_SEGMENT`, `UDP_GRO`, Windows USO/URO, Apple `sendmsg_x`/`recvmsg_x`), while WAN TUN TCP is already terminated via zero-config `L4Mux` (`et-l4-mux-tun-v1`) onto reliable QUIC/TLS streams instead of carrying double-TCP over raw L3 TUN frames.
- **Decision**: Permanently closed. Do not re-introduce Linux TUN `IFF_VNET_HDR` / software GRO/GSO offload.

### 9.2 Rejected Option A: `v4.0.0-12` Candidate (`6cd1d746` — `Hy2Bbr` 8-Phase Rewrite + `128 KiB` Local TUN Hairpin Buffer Cap)

- **Status**: **Fully Abandoned & Deleted (`perf/v4-0-0-12-hy2-bbr-l4mux-candidate` removed; `v4.0.0-11` `deb0fd1b` kept intact)**
- **Proposal Evaluated**:
  1. Rewrite `Hy2BbrController` (`easytier/src/tunnel/quic_hy2/brutal.rs`) to mirror Hysteria 2 / Chromium `bbr_sender.go` 8-phase `PROBE_BW_GAINS = [1.25, 0.75, 1.00×6]`, `exiting_quiescence` ProbeRtt guard, `ProfileConservative` `1.75` Startup gain, flat-round `>2%` loss Startup exit, and O(1) `extra_acked` (`<= bdp / 8`).
  2. Cap local TUN hairpin proxy sockets (`easytier/src/socket/tcp.rs`) to `SO_RCVBUF = SO_SNDBUF = 128 KiB` (Linux doubled & locked at `256 KiB`) to reduce loopback retransmissions.
  3. Add isolated bidirectional pure TCP ACK reserves in `TcpProxyService` / `ResponderTunNatTable` and extend `quic-hy2` `PeerConn` `send_timeout` from `7s` to `30s`.
- **Sanitized Back-to-Back Live A/B Evidence (`v4.0.0-11` `deb0fd1b` vs Candidate `6cd1d746`, all `quic_tx_mbps = 0`)**:

| Topology (Sanitized) | Transport & Flow | `v4.0.0-11` (`deb0fd1b`) | Candidate (`6cd1d746`) | Delta / Observation |
| --- | --- | ---: | ---: | --- |
| **WAN-A** (`137.2 ms` RTT, `0.0%` loss; Direct TCP `157.4 / 162.5 Mbps`) | `quic-hy2` `up_p1` | `87.00 Mbps` (`retx 1,677`) | `82.15 Mbps` (`retx 683`) | **`-5.6%`** throughput |
| **WAN-A** | `quic-hy2` `down_p1` | `66.59 Mbps` (sec-10 `117.83`) | `55.04 Mbps` (capped `66–72`) | **`-17.3%`** throughput |
| **WAN-A** | `quic-hy2` `up_p4` | `122.22 Mbps` (`retx 3,086`) | `105.57 Mbps` (`retx 1,260`) | **`-13.6%`** throughput |
| **WAN-A** | `quic-hy2` `down_p4` | Connection reset (`mpsc Timeout`) | `63.97 Mbps` (`retx 0`) | Avoided reset, but capped |
| **WAN-A** | `tls-stealth` `up_p1` | `86.17 Mbps` (`retx 1,286`) | `73.09 Mbps` (`retx 339`) | **`-15.2%`** throughput |
| **WAN-A** | `tls-stealth` `down_p1` | **`89.85 Mbps`** (`retx 165`) | **`60.13 Mbps`** (`retx 0`) | **`-33.1%`** throughput |
| **WAN-A** | `tls-stealth` `down_p4` | `68.10 Mbps` (`retx 687`) | `62.13 Mbps` (`retx 0`) | **`-8.8%`** throughput |
| **WAN-B** (`173.2 ms` RTT, `15.0%` loss; Direct TCP `41.8 / 8.9 Mbps`) | `quic-hy2` `up_p1` | **`52.73 Mbps`** (`med 54.92`) | `42.07 Mbps` (`med 40.54`) | **`-20.2%`** throughput |
| **WAN-B** | `quic-hy2` `down_p1` | **`16.53 Mbps`** (`med 9.70`) | `10.11 Mbps` (`med 9.09`) | **`-38.8%`** avg (`-6.3%` med) |
| **WAN-B** | `quic-hy2` `down_p4` | Client timeout (`rc=124`) | `10.80 Mbps` (`retx 50`) | Survived, low median (`1.69`) |
| **LAN-C** (`0.45 ms` same-DC, L4Mux bypassed) | `quic-hy2` `up_p1` / `down_p1` | `426.33` / `278.61 Mbps` | `412.70` / `287.96 Mbps` | Noise (`-3.2%` / `+3.4%`) |

- **Verified Root Causes of Regressions**:
  1. **`SO_RCVBUF = 128 KiB` hard-capped advertised TCP window (`ss -tin` proof)**: Setting `SO_RCVBUF = 128 KiB` on Linux sets `SOCK_RCVBUF_LOCK` (disabling kernel DRS autotuning). Under Linux `tcp_adv_win_scale` (`wscale:9,1`), the responder TUN hairpin socket's `rcv_ssthresh` collapsed from `2.17–3.54 MiB` (`v4.0.0-11`) to **`65,260 B` (`64 KiB`)**. Under loaded local TUN RTT (`9.7–13.2 ms`), the sender socket hit **`rwnd_limited = 54.9%–66.9%`** (`~65 KB / 10 ms ≈ 52–65 Mbps`), throttling **both** `quic-hy2` and `tls-stealth` by `-17%` to `-33%`.
  2. **Structural mismatch between Hysteria 2 BBRv1 and `quinn-proto`'s single-`window()` `Controller` trait**: Hysteria 2 decouples `pacing_rate` (`[1.25, 0.75, 1.0×6] * max_bw`) from `cwnd` (`2.0 * BDP + extra_acked`), whereas `quinn-proto` exposes only a single `window()` driving both in-flight limit and a fixed `1.25 * window / srtt` pacer. Tightening Drain to `0.75`, Startup `highCwndGain` to `1.75`, and flat-round Startup loss exit (`>2%`) made `Hy2BbrController` overly conservative on real `15%`-loss WAN paths (`-20%` to `-39%` slower than `v4.0.0-11`).
- **Decision**: Entire Option A candidate rejected and deleted. Never lock local TUN hairpin `SO_RCVBUF`/`SO_SNDBUF` to small fixed values (`128 KiB`), and do not invest further in Quinn single-`window()` `Hy2Bbr` rewrites unless `quinn-proto` adds decoupled pacing-rate control.

### 9.3 `v4.0.0-13` (`b17ed41b`) Multi-Sample `quic-hy2` Evaluation, Rejected Candidates & Resource Reclamation Verification

- **Status**: **Released & Production-Verified (`v4.0.0-13`, `2.7.1-b17ed41b-20261225`)**
- **Merged High-ROI Optimizations (`N = 3` × `32` arms = `96` sanitized live runs across `LAN-SameDC 0.43 ms`, `WAN-Clean 135.6 ms`, and `WAN-Lossy-NAT 179.5 ms`)**:
  1. **`#1` Sequential `L4Mux` Shard Key + `16` Shards + `max_concurrent_uni_streams(64)`**: Replaces hash-colliding `L4Mux` shard mapping with `stream_id.wrapping_add(epoch)` over `16` reliable QUIC `0x4d` shards and raises `max_concurrent_uni_streams` to `64`. Lifted `WAN-Clean` `down_p8` median from `63.85` (`2/3` ok, `3s` stall) to `81.70 Mbps` (`3/3` ok, `0s` stall), and combined `v4.0.0-13` lifted `WAN-Lossy-NAT` `down_p4` median from `65.35` to **`81.09 Mbps` (`+24.1%`)**.
  2. **`#2` `quic-hy2` `8 MiB` UDP Socket Buffers + `[4M, 2M, 1M, 512K, 256K]` Fallback + `2 MiB` `sys_tuning` Floor**: Eliminated `675,981` saturated WAN `RcvbufErrors` (`-> 0`) and lifted `LAN-SameDC` `up_p8` from `359.39` to `379.82 Mbps` without false `sys_tuning` warnings on macOS/BSD/MIPS/ARM32.
  3. **`#3` Disable QUIC Spin Bit (`allow_spin(false)`)**: RFC 9000 short-header spin bit randomized (`73:73` vs baseline `54:85` in packet capture) at zero throughput cost.
  4. **`#4a` Client `OnceLock<Arc<QuicClientConfig>>` Caching**: Avoids repeated `rustls::ClientConfig` / `ring` provider reconstruction across dial/retry paths with zero lifecycle coupling.
  5. **`#5` Stream 0 & H3 Control Stream Priority (`set_priority(10)`)**: Lifted `WAN-Clean` `down_p4` from `76.82` to `84.84 Mbps` and `up_p8` from `129.93` to `142.12 Mbps` while stabilizing saturated ping `p50` at `161–167 ms`.
  6. **`#6` Opt-in Dynamic Peer-RX Brutal (`--quic-accept-peer-rx-mbps` / `?accept_peer_rx_mbps=`, default `0`)**: Lifted single-stream `min1s` floor on `WAN-Clean` from `14.99` to **`61.15 Mbps`** and on `WAN-Lossy-NAT` from `7.41` to **`49.28 Mbps`** (`down_p1` median `56.47 -> 61.70 Mbps`, `+9.3%`), with `0/3` false upgrades under negative control (`accept = 0`).
- **Permanently Rejected / Closed Candidates (Do Not Re-Open)**:
  - **`#4b` Shared Outbound `quic-hy2://` `Endpoint` Pool (`Won't Do`)**: Permanently closed in [`postponed-tasks.md` #13](../postponed-tasks.md#13-shared-outbound-quic-hy2-endpoint-pool-easytiersrctunnelquic_hy2modrs); saves only `~1` UDP FD/peer while requiring an 8-dimensional isolation key and adding stale-socket roaming blast radius.
  - **`#7` Client `src_port` Hopping (`Endpoint::rebind_abstract`)**: Regressed `WAN-Clean` `up_p4` by `-16%`, introduced `4s` stalls with `4.8×` TCP retransmits (`5,839` vs `1,209`), regressed `WAN-Lossy-NAT` `down_p4` by `-23%` (`62.43` vs `81.09 Mbps`), and breaks symmetric/port-restricted NAT.
  - **`#8` Brutal `window()` Gain `4/5 -> 5/5` (and `9/10`)**: `5/5` dropped `WAN-Clean` `90M` downlink to `52.19 Mbps` (`4s` stall, `2/3` pass) and doubled `WAN-Lossy-NAT` saturated ping loss (`11%` vs `6%`); `9/10` still produced `2–3s` stalls. Kept `4/5` (`0` stalls).
  - **Phase-2 Single-Variable Regressions**: `initial_rtt = 100 ms` (`-81%` to `-95%` + `3s` stall), `IPV4_PMTU = 1452` (`-89%` + `7s` stall), and `MtuDiscoveryConfig::minimum_change(50)` (`-18%` to `-33%`).
- **Post-Release Supplemental Protocol Fallback, Flapping, NAT QoS & Dual-Path Resource Reclamation (`72/72` Gates Passed)**:

| Suite | Sanitized Topology & Mode | Workload / Fault Injection | Key Verified Result & Reclamation (`T0 -> Peak -> Cooldown`) |
| --- | --- | --- | --- |
| **`S1–S4`** | `WAN-Clean` (`135.6 ms`, Kernel TUN) | 3-tier auto-upgrade (`tcp -> tls-stealth -> quic-hy2`), `20%` UDP loss retention, `100%` blackout active-flow `fallover`, `stealth-first` strict lockdown | `4/4 PASS`; `20%` UDP loss `99.9%` retained on `quic-hy2`, `10.3s` `fallover` on recovery, `0` legacy `:11010` ports exposed under `stealth-first` |
| **`F1`** | `WAN-Clean` (`135.8 ms`, Kernel TUN) | Full 5-stage round-trip `quic-hy2 -> tls-stealth -> tcp -> tls-stealth -> quic-hy2` + superseded `Direct` prune under active `iperf3 -P 2` | `7/7 PASS`; clean switch at every tier + `2.6s` `tls-stealth` prune; FDs `29/23 -> 29/23` (`+0/+0`) |
| **`F2`** | `WAN-Clean` (`135.8 ms`, `salamander` + `--quic-accept-peer-rx-mbps 500` + `--quic-rx-mbps 150`) | `3` consecutive UDP blackout / recovery flap cycles (`5.6–13.3s` recovery) | `7/7 PASS`; Cycles `0..3` FDs locked `29/23 -> 29/23` (`+0/+0`), Threads `7/7`, `PeerConn = 2` |
| **`F3`** | `WAN-Lossy-NAT` (`~179 ms`, behind NAT) | Healthy `quic-hy2` -> `30%` random UDP QoS drop -> `100%` UDP blackout (`tls-stealth`) -> UDP restore | `6/6 PASS`; `30%` UDP loss retained (`121.63 Mbps`, `0` false downgrade), `22.0s` `quic-hy2` re-upgrade + `3.2s` `tls-stealth` prune |
| **`R1a`** | `WAN-Clean` (`135.8 ms`, Kernel TUN **16-shard `L4Mux`**) | `iperf3 -P 16` up/down + `80M 8KB` UDP frag + `500 c32` short TCP (`111.5 ops/s`, `0` err) + `256` `RST` + `3×` ephemeral `kill -9` + `45s` cooldown + `35s` disconnect | `12/12 PASS`; FDs `22/21 -> 61/59 -> 22/22` (`+0/+1`), idle CPU `0.0%/0.19%`; post-disconnect `active_conns = 0` in `15s`, `22 FDs` (`+0`) at `35s` |
| **`R1b`** | `LAN-SameDC` (`0.55 ms`, Kernel TUN **raw L3 `DATAGRAM`**) | `iperf3 -P 16` (`206.5 / 237.3 Mbps`) + `100M 8KB` UDP frag (`99.99 Mbps`) + `35s` cooldown | `10/10 PASS`; FDs `22/21 -> 22/21` (`+0/+0`), RSS `32.4/30.6 MiB`, idle CPU `0.19%/0.0%` |
| **`R2a`** | `LAN-SOCKS5` (`--no-tun --socks5 quic-hy2://`) | `8`-stream bidir (`957.4 Mbps`) + `50M` UDP + `500 c32` churn (`2,645 ops/s`) + `32×16` `RST` + `60` UDP junk probes + `3×` `kill -9` + `40s` cooldown | `10/10 PASS`; FDs `20/20 -> 34/34 -> 19/18` (`-1/-2`), RSS `34.4/34.6 MiB`, idle CPU `0.0%/0.38%` |
| **`R2b`** | `LAN-SOCKS5` (`--no-tun --socks5 tls-stealth://`) | `8`-stream bidir (`3,239.3 Mbps`) + `50M` UDP + `500 c32` churn (`3,835 ops/s`) + `32×16` `RST` + `180` H1/H2/abrupt TLS probes (`TLS_STEALTH_MAX_PER_IP_PREAUTH = 8` throttled excess cleanly) + `3×` `kill -9` + `40s` cooldown | `10/10 PASS`; FDs `21/20 -> 29/28 -> 20/18` (`-1/-2`), RSS `33.5/33.6 MiB`, idle CPU `0.19%/0.0%`, `0` tunnel errors |
| **`R3`** | `WAN-EdgeRouter` (`171.7 ms`, low-resource OpenWrt `--no-tun --socks5 quic-hy2://`) | `4`-stream bidir (`60.9 Mbps`) + `80 c8` churn (`0` err) + `30s` cooldown | `10/10 PASS`; router FDs `23 -> 29 -> 16` (`-7`), RSS `31.9 -> 46.7 -> 33.7 MiB`, idle CPU `0.19%`, `0` log errors |


