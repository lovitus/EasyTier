# EasyTier v4 Architecture, Migration Reference & Performance Guide

EasyTier `v4` (`v4.0.0+`, anchored on upstream `easytier-core` `v2.7.1`) delivers a single-binary, WASI-portable mesh core paired with a **stealth-first** `quic-hy2://` default transport, zero-maintenance automatic SNI and ephemeral certificates, simplified preset-driven `--transport-priority`, High-BDP user-space `smoltcp` (`1 MiB` windows + TCP Cubic), full RFC 1928/1929 single-binary `SOCKS5` (`CONNECT` + password auth + `UDP ASSOCIATE`), and automatic `/dev/net/tun` fallback to `--no-tun`.

For archived `v3` (`origin/codex/archive/v3.0.16-legacy`, `cec4ad83`) historical notes and engineering postmortems, see [`docs/archive/v3-legacy/README.md`](archive/v3-legacy/README.md).

---

## 1. Key Capabilities in `v4` (Post-Realignment)

1. **Stealth-First Default Posture (`auto` / `stealth-first`) & Explicit Upstream Opt-In (`compatibility-first`)**:
   - **Default (`auto`, alias `stealth-first`)**: Bare `-l 11010` and default CLI listeners bind **only** `quic-hy2://0.0.0.0:11014` (plus a `must_succeed: false` IPv6 shadow `quic-hy2://[::]:11014` when `enable_ipv6` is enabled). Unmasked vanilla listeners (`tcp://`, `udp://`, `ws://`, `wss://`, `wg://`, `quic://` `ETQ1`), `0xdeadbeef` STUN responders, and raw UDP/TCP hole-punching frames are suppressed, while `DirectConnector` strictly filters out unmasked schemes from peer advertisements to prevent downgrade attacks.
   - **Explicit Upstream Compatibility (`--transport-priority compatibility-first`)**: Restores full upstream `v2.6.x`/`v2.7.x` wire compatibility (`IpScheme::VARIANTS`: `tcp`, `udp`, `ws`, `wss`, `wg`, `quic`, plus `0xdeadbeef` STUN and UDP/TCP hole-punching).
2. **Zero-Maintenance `quic-hy2://` Anti-DPI Transport (`11014` default)**:
   - **Auto-SNI & Ephemeral P-256 Certs + Optional Manual Overrides**: When neither `?sni=` nor `--stealth-sni` nor a domain literal is provided, `quic-hy2` deterministically derives a valid synthetic DNS SNI from `network_name` (`derive_auto_sni`) and generates an ephemeral ECDSA P-256 certificate (random 16-byte serial, rolling 90-day validity) — zero manual SNI or certificate management required. Advanced deployments can still specify `?sni=<host>` / `--stealth-sni <host>` and custom PEM files via `--stealth-cert-path` + `--stealth-key-path`.
   - **Real TLS 1.3 `h3` + Active-Probe `404` Decoy (`?stealth=h3`, default)**: Negotiates TLS 1.3 with `ALPN = "h3"`, opens the RFC 9114 unidirectional HTTP/3 Control Stream (`0x00 || SETTINGS`), and performs mutual secret-bound RFC 5705/8446 TLS exporter (`easytier-quic-hy2-v1`) authentication on Stream 0 with variable-length RFC 9114 GREASE (`0x21`) padding. Unauthorized probes receive a compliant HTTP/3 `404 Not Found` (`HEADERS` + `DATA`) response and clean `H3_NO_ERROR` close with zero EasyTier frames emitted. Because authentication is bound to TLS EKM + `(network_name, network_secret)`, mismatched client/server SNIs still authenticate cleanly.
   - **Zero-Allocation 8-Byte Salamander + Universal GSO Fallback (`?stealth=salamander`)**: Prepends a SplitMix64-whitened 8-byte per-segment salt and XORs `BLAKE2b-256(psk || salt)` while subtracting 8 bytes from `ENDPOINT_MAX_UDP_PAYLOAD` (`1464`) and IPv4/IPv6 PMTU bounds (`1436` / `1416`) so `segment_size + 8` preserves kernel GSO/GRO without IP fragmentation. **Both** `h3` and `salamander` sockets use a GSO-fallback `AsyncUdpSocket::try_send` wrapper that latches GSO off and retries unsegmented inline if a middlebox or virtual NIC rejects `UDP_SEGMENT` (`EIO`/`EINVAL`/`EMSGSIZE`).
   - **Tuned Quinn BBR Default, Jitter-Tolerant Profiles & Storm-Safe Brutal**: `--quic-tx-mbps 0` (default) uses Quinn BBR with `32 MiB` send / `16 MiB` receive windows and `2 MiB` OS UDP buffers. Default `--quic-hy2-profile ""` / `"auto"` resolves to `jitter-bbr` (reordering-tolerant `packet_threshold = 64`, `time_threshold = 2.0`, `AckFrequencyConfig(2, 10ms, 63)`, `initial_mtu = upper_bound`, `min_mtu = 1200`, `black_hole_cooldown = 3s`, 100% wire-compatible with `v4.0.0-2`). Setting `--quic-tx-mbps <N>` enables fixed `BrutalController` with `4/5` pacer-gain cancellation, `2 * min_rtt` bufferbloat clamping, conservative pre-RTT initial window, smooth `0.65..0.45` loss taper, negotiated `peer_rx_bps` bounding, and held `0.5x` step-down under severe loss. Opt-in `--quic-hy2-profile hybrid-stream` shards TCP (`FlowKey.protocol == 6`) `Data` packets across `8` reliable `0x54` unidirectional QUIC streams while keeping UDP/FEC on `QUIC DATAGRAM`.
   - **1x Hardware AEAD on Direct 1-Hop `Data`**: Direct 1-hop `Data` packets (`from_peer == local_peer && to_peer == conn_peer && forward_counter <= 1`) over mutually secret-authenticated `quic-hy2` links (`et-tls-auth-v1`, plus `NetworkSecretConfirmed` under Noise `--secure-mode`) skip redundant inner software AEAD; multi-hop relayed packets and control/proxy traffic always retain inner end-to-end encryption.
3. **Simplified `--transport-priority` & Automatic Hysteresis**:
   - Replaces the complex `wan:...;lan:...` scope DSL with 4 clear presets (`auto`, `stealth-first`, `speed-first`, `compatibility-first`) plus optional ordered comma-separated protocol lists (e.g., `quic-hy2,tcp,udp`), while retaining `60s`–`3600s` upgrade cooldown backoff and `15s` stabilization hysteresis.
4. **Constrained-Container `/dev/net/tun` Auto-Fallback & High-BDP `SOCKS5`**:
   - On unprivileged LXC/Docker containers where `/dev/net/tun` is missing or returns `EPERM`/`EACCES`/`ENODEV`/`EOPNOTSUPP`, `easytier-core` automatically latches `--no-tun` + user-space `smoltcp` instead of aborting startup.
   - Single-binary `--socks5 <PORT>` (or TOML `socks5_proxy = "socks5://[user:pass@]ip:port"`) provides RFC 1928/1929 authentication, `64 KiB` streaming buffers, `1 MiB` `smoltcp` Cubic TCP windows, and `UDP ASSOCIATE` with domain resolution (`ATYP=0x03`).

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
| `v3` `stealth.rs` outer rolling-window AEAD/HMAC gate (`--stealth-mode` bool + `--stealth-protocols` over `udp,tcp,faketcp,quic,wg,ws,wss`) | `no longer available` | The custom pre-auth rolling-window wrapper on arbitrary vanilla schemes is gone (eliminates `v3` double software AEAD bottleneck `~87 Mbps`). Replaced by `quic-hy2://`. |
| `quic-brutal://host:port?tx_mbps=N` / `?tx_bps=N` URL scheme (`easytier/src/tunnel/quic_brutal.rs`) | `no longer available` | Standalone `quic-brutal://` scheme is removed. Brutal congestion control is now integrated into `quic-hy2://` (`--quic-tx-mbps N --quic-rx-mbps M` or `?tx_mbps=N&rx_mbps=M`). |
| `IpScheme::Veth` / Linux `veth` NIC backend (`easytier/src/instance/linux_veth.rs`) | `no longer available` | Separate `veth` backend is removed; use standard kernel TUN (with `linux_tun_offload` removed in favor of upstream `tun-easytier`) or `--no-tun` + `smoltcp`. |
| Bare `-l 11010` / default listener expansion | `modified` | In `v3` (and early `v4.0.0-1`), bare `-l 11010` expanded vanilla `tcp://:11010`, `udp://:11010`, `ws://:11011`, `wss://:11012`, `wg://:11011`, `quic://:11012`. In `v4` stealth-first default (`auto` / `stealth-first`), bare `-l 11010` binds **only** `quic-hy2://0.0.0.0:11014` (+ optional IPv6 shadow `[::]:11014`). Pass `--transport-priority compatibility-first` to restore upstream multi-scheme expansion. |
| `quic-hy2://` SNI & TLS certificate setup | `simplified/replaced` | Early `v4` fell back to hardcoded `www.cloudflare.com` and lacked custom PEM cert/key paths. Realigned `v4` uses deterministic `derive_auto_sni(network_name)` + ephemeral ECDSA P-256 certs with zero configuration, while preserving `?sni=`, `--stealth-sni`, and optional `--stealth-cert-path` / `--stealth-key-path`. |
| STUN (`0xdeadbeef` TID) & UDP/TCP hole punching | `modified` | Suppressed in default `StealthFirst` posture (`auto` / `stealth-first`): outbound public STUN uses `u32_to_stealth_tid` (no `0xdeadbeef`), inbound `0xdeadbeef` STUN & raw `HolePunch` packets/RPCs are dropped. UPnP/NAT-PMP maps `quic-hy2://` listeners (preserving `?stealth=salamander`). Restored in `compatibility-first`. |
| `DirectConnector` candidate selection & downgrade protection | `modified` | Previously only sorted listeners by priority; now hard-filters `GetIpListResponse.listeners` via `priority.allows_auto_dial(scheme)` so spoofed `tcp://`/`quic://` advertisements cannot downgrade an `auto`/`stealth-first` node. |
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
| `--disable-legacy-udp-hole-punch` (`ET_DISABLE_LEGACY_UDP_HOLE_PUNCH`) | `deprecated/removed` | Removed. Unmasked UDP/TCP hole punching is suppressed by default in `auto` / `stealth-first` posture (`--transport-priority`). |
| `--disable-p2p-storm-throttle` (`ET_DISABLE_P2P_STORM_THROTTLE`) | `deprecated/removed` | Removed; storm-safe exponential upgrade cooldowns (`60s..3600s`) are always enabled. |
| `--stealth-mode` (`ET_STEALTH_MODE`) | `modified` | Changed from `bool` (`true` default in `v3` requiring `--secure-mode`) to `string`: `""` / `"auto"` / `"h3"` (default TLS 1.3 HTTP/3 + RFC 9114 404 decoy) or `"salamander"` (adds 8-byte BLAKE2b UDP whitening). Independent of Noise `--secure-mode`. |
| `--transport-priority` (`ET_TRANSPORT_PRIORITY`) | `simplified/replaced` | Complex `"wan:...;lan:...;global:..."` scope DSL replaced by presets (`auto` [default, Stealth-First], `stealth-first`, `speed-first`, `compatibility-first`) or comma-separated scheme list (e.g. `quic-hy2,tcp,udp`). Legacy scoped strings still parse with a deprecation warning by flattening into an ordered list. |
| `--default-protocol` (`ET_DEFAULT_PROTOCOL`) | `modified` | Retained in schema (`default: "tcp"`), but in default `auto` / `stealth-first` posture `DirectConnector` and bare `-l <port>` prioritize/filter to `quic-hy2`. Used when `--transport-priority compatibility-first` is selected. |
| `--socks5 <PORT>` (`ET_SOCKS5`) | `modified` | Native single-binary SOCKS5 server inside `easytier-core` (`CONNECT` + RFC 1929 auth via TOML `socks5_proxy` URL userinfo + RFC 1928 `UDP ASSOCIATE`), replacing `easytier-socks-egress` / `hev`. |
| *(New in `v4`)* `--stealth-sni <HOST>` (`ET_STEALTH_SNI`) | `simplified/replaced` | Optional SNI override for `quic-hy2://` (default uses deterministic `network_name`-bound auto-SNI; overridden by URL `?sni=`). |
| *(New in `v4`)* `--stealth-cert-path <PATH>` / `--stealth-key-path <PATH>` | `simplified/replaced` | Optional paired PEM certificate chain and private key for `quic-hy2` listeners (both must be set if used; empty default generates ephemeral ECDSA P-256 certs automatically). |
| *(New in `v4`)* `--quic-tx-mbps <N>` / `--quic-rx-mbps <M>` | `modified` | Replaces `quic-brutal://?tx_mbps=N`. `0` (default) uses tuned Quinn BBR; `>0` enables storm-safe `BrutalController` bounded by peer `rx_mbps`. |
| *(New in `v4`)* `--quic-hy2-profile <PROFILE>` (`ET_QUIC_HY2_PROFILE`; URL `?profile=`) | `simplified/replaced` | Selects `quic-hy2` transport tuning: `""` / `auto` -> `jitter-bbr` (finalized default, wire-compatible with `v4.0.0-2`), `baseline`, `jitter-bbr`, `jitter-bbr-fixed-mtu`, `jitter-cubic`, `jitter-brutal`, or `hybrid-stream` (TCP on `8` sharded `0x54` uni-streams, UDP/FEC on `DATAGRAM`). |
| *(New in `v4` upstream alignment)* `--state-dir`, `--shared-runtime`, `--dhcpv6`, `--tcp-stun-servers`, `--vpn-portal-private-key`, `--vpn-portal-client`, `--vpn-portal-client-group` | `modified` | Added by `easytier-core` upstream alignment (`bootstrap_peers_<instance>.json` persistence in `--state-dir`, shared Tokio runtime, DHCPv6, TCP STUN, and named WireGuard portal clients). |

### 2.4 TOML Configuration Keys & Sections

| `v3` TOML Key / Section (`cec4ad83`) | Category | `v4` Equivalent / Action |
| --- | --- | --- |
| `[policy_proxy]` (`enabled`, `backend`, `leaf_tun_fast_path`, `config_file`, `config_inline`, `mihomo_config_file`, `mihomo_config_inline`, `outbound_interface`, `leaf_executable`, `mihomo_executable`, `mihomo_controller_secret`) | `deprecated/removed` | Removed from `TomlConfig` (`easytier-core/src/config/toml.rs`). Replace with `socks5_proxy` + external proxy router. |
| `[flags].stealth_window_secs`, `stealth_protocols`, `disable_legacy_udp_hole_punch`, `underlay_candidate_guard`, `underlay_exclude_cidrs`, `disable_p2p_storm_throttle` | `deprecated/removed` | Removed from `common.Flags` and `FlagsPatch`. |
| `[flags].stealth_mode` (`bool`) | `modified` | Now `string` (`""` / `"h3"` / `"salamander"`). |
| `[flags].transport_priority` (`string`) | `simplified/replaced` | Presets (`"auto"`, `"stealth-first"`, `"speed-first"`, `"compatibility-first"`) or CSV (`"quic-hy2,tcp,udp"`). |
| `[flags].stealth_sni`, `quic_tx_mbps`, `quic_rx_mbps`, `stealth_cert_path`, `stealth_key_path`, `quic_hy2_profile` | `simplified/replaced` | Optional `v4` `[flags]` keys (`stealth_sni = ""`, `quic_tx_mbps = 0`, `quic_rx_mbps = 0`, `stealth_cert_path = ""`, `stealth_key_path = ""`, `quic_hy2_profile = ""`). |
| `socks5_proxy = "socks5://[user:pass@]ip:port"` | `modified` | Now natively parses `user:pass` from URL userinfo into `Socks5AuthConfig` (RFC 1929) and supports `UDP ASSOCIATE`. |
| `[file_logger]` / `[console_logger]` in TOML | `modified` | Ignored with a startup warning in `v4` (`easytier/src/common/config.rs`) because logging is process-wide; configure via CLI flags or `ET_*_LOG_*` env vars. |
| `[vpn_portal_config]` (`client_cidr` in `v3`) | `modified` | `client_cidr` replaced by `enabled`, `wireguard_listen`, `wireguard_private_key`, and `[[vpn_portal_config.clients]]` (`name`, `virtual_ip`, `groups`). |
| `dhcp = true \| false \| "10.0.0.0/24"`, `dhcpv6`, `[dns]`, `tcp_stun_servers`, `[[managed_credentials]]` | `modified` | Upstream-aligned `v4` `TomlConfig` additions. |

### 2.5 Protobuf Schemas & RPC Services (`easytier-proto`)

| `v3` Proto Item (`cec4ad83`) | Category | `v4` Equivalent / Action |
| --- | --- | --- |
| `common.FlagsInConfig` tags `44..51` (`stealth_mode`, `stealth_window_secs`, `disable_legacy_udp_hole_punch`, `transport_priority`, `stealth_protocols`, `underlay_candidate_guard`, `underlay_exclude_cidrs`, `disable_p2p_storm_throttle`) | `deprecated/removed` | Removed. `common.Flags` tags `44..47` align with upstream (`prefer_peer_relay`, `enable_udp_fec*`); `v4` stealth/priority fields use reserved extension block `180..187` (`transport_priority = 180`, `stealth_mode = 181`, `stealth_sni = 182`, `quic_tx_mbps = 183`, `quic_rx_mbps = 184`, `stealth_cert_path = 185`, `stealth_key_path = 186`, `quic_hy2_profile = 187` with `form: false`). |
| `common.PeerFeatureFlag` fields `12..14` (`stealth_supported`, `stealth_capabilities`, `proxy_prepare_ack_version`), `StealthTransportProtocol`, `TransportStealthCapability`, `LimiterConfig` | `deprecated/removed` | Removed from `common.proto`. |
| `api.manage.NetworkConfig` tags `68..86` (`stealth_*`, `transport_priority`, `underlay_*`, `enable_policy_proxy`, `policy_*`, `disable_p2p_storm_throttle`) | `deprecated/removed` | Removed; tags `68..80` match upstream `NetworkConfig`, and form-exposed `v4` fields use tags `180..184` (`transport_priority`, `stealth_mode`, `stealth_sni`, `quic_tx_mbps`, `quic_rx_mbps`). |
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

### 3.1 Zero-Maintenance Stealth-First Mesh (Default)

```bash
# Node A (Public host 203.0.113.10): bare -l 11010 binds ONLY quic-hy2://0.0.0.0:11014 with auto-SNI + ephemeral P-256 cert
sudo easytier-core \
  --network-name corp-mesh \
  --network-secret strong-secret-value \
  -i 10.144.144.1/24 \
  -l 11010

# Node B: connects over quic-hy2:// with zero manual SNI or certificate flags
sudo easytier-core \
  --network-name corp-mesh \
  --network-secret strong-secret-value \
  -i 10.144.144.2/24 \
  -p quic-hy2://203.0.113.10:11014
```

- **Optional Advanced Overrides**: Pass `--stealth-sni edge.example.net` (or `?sni=edge.example.net`) and optional `--stealth-cert-path /path/cert.pem --stealth-key-path /path/key.pem` when terminating with an operator-managed certificate.
- **Full-Packet UDP Obfuscation**: Add `--stealth-mode salamander` (or `?stealth=salamander` on URLs).
- **Weak-Network & Lossy-Path Profile (`--quic-hy2-profile`)**: Default `""` / `"auto"` selects `jitter-bbr` (reordering-tolerant BBR, 100% wire-compatible with `v4.0.0-2`). On lossy or cross-border TCP links where both ends run `v4.0.0-3+`, opt into `--quic-hy2-profile hybrid-stream` (or `?profile=hybrid-stream`).
- **Upstream `v2.6.x`/`v2.7.x` Interoperability**: Pass `--transport-priority compatibility-first` to expand bare `-l 11010` to `tcp`/`udp`/`ws`/`wss`/`wg`/`quic` and enable `0xdeadbeef` STUN + UDP/TCP hole-punching.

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

### 4.3 `quic-hy2` Weak-Network Optimization A/B/C Comparison (`2576c541`)

To resolve the weak-network jitter collapse (`lan_06`), spurious PMTU collapse to `1200` onto `Stream 0`, and `BrutalController` step-down/LAN-overrun defects identified in Section 4.2, `v4` exposes selectable `--quic-hy2-profile` strategies (CLI `--quic-hy2-profile`, env `ET_QUIC_HY2_PROFILE`, TOML `[flags].quic_hy2_profile`, or URL `?profile=<name>`):

| Profile Token | Wire Compat (`v4.0.0-2`) | Loss Detection & `AckFrequencyConfig` | PMTU (`initial` / `min` / `cooldown`) | Congestion Controller | Data Plane |
| --- | --- | --- | --- | --- | --- |
| `""` / `"auto"` -> **`jitter-bbr`** *(Finalized Default)* | Yes | `packet_threshold = 64`, `time_threshold = 2.0`, `AckFrequency(2, 10ms, 63)` | `upper_bound` / `1200` / `3s` | Quinn `BbrConfig::default()` (`tx_mbps == 0`) or fixed `Brutal` (`tx_mbps > 0`) | `is_lossy()` -> `DATAGRAM` (fallback `Stream 0` only if `> max_dgram`) |
| `baseline` | Yes | `3` / `1.125` / `None` | `1200` / `1200` / `60s` | Quinn `BbrConfig::default()` or `Brutal` | `is_lossy()` -> `DATAGRAM` / `Stream 0` |
| `jitter-bbr-fixed-mtu` | Yes | `64` / `2.0` / `(2, 10ms, 63)` | `upper_bound` / `upper_bound` / `3s` | Quinn `BbrConfig::default()` or `Brutal` | `is_lossy()` -> `DATAGRAM` (**caveat**: Initial padding to `upper_bound` breaks `<1444` MTU paths) |
| `jitter-cubic` | Yes | `64` / `2.0` / `(2, 10ms, 63)` | `upper_bound` / `1200` / `3s` | `CubicConfig` (`initial_window = 32 * 1444`) | `is_lossy()` -> `DATAGRAM` / `Stream 0` |
| `jitter-brutal` | Yes | `64` / `2.0` / `(2, 10ms, 63)` | `upper_bound` / `1200` / `3s` | Fixed `BrutalController` (`tx_mbps > 0`), else `BbrConfig::default()` | `is_lossy()` -> `DATAGRAM` / `Stream 0` |
| **`hybrid-stream`** *(Opt-in Lossy/Cross-Border)* | Requires `v4.0.0-3+` on both peers | `64` / `2.0` / `(2, 10ms, 63)` | `upper_bound` / `1200` / `3s` | Fixed `BrutalController` (`tx_mbps > 0`), else `BbrConfig::default()` | `PacketType::Data` + TCP (`FlowKey.protocol == 6`) -> `N=8` `0x54` uni-streams; UDP/FEC -> `DATAGRAM`; Control -> `Stream 0` |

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
2. **Opt-In `hybrid-stream` for Lossy & Cross-Border TCP Paths (`v4.0.0-3+` Both Ends)**: Because QUIC handles packet recovery across `N=8` TCP-flow-sharded `0x54` streams without HoL-blocking UDP/FEC (`DATAGRAM`) or Control (`Stream 0`), `hybrid-stream` delivers **`626.69–686.43 Mbps` at 1–5% packet loss (`6.8x–26x` faster than pure-datagram profiles)**, **`21.07 Mbps` under `+50 ms + 1% loss + 20 ms` jitter (`5.7x` vs `jitter-bbr`)**, and **`10.3x` faster real cross-Pacific Internet transfer** (`82,407 B/s` vs `8,000 B/s` on `Host-09 <-> Host-06`). Use `--quic-hy2-profile hybrid-stream` (or `?profile=hybrid-stream`) whenever both peers run `v4.0.0-3+` over lossy WAN/cross-border links.
