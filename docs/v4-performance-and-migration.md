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
   - **Tuned Quinn BBR Default & Storm-Safe Brutal**: `--quic-tx-mbps 0` (default) uses Quinn BBR with `32 MiB` send / `16 MiB` receive windows and `2 MiB` OS UDP buffers. Setting `--quic-tx-mbps <N>` enables `BrutalController` with `4/5` pacer-gain cancellation, `2 * min_rtt` bufferbloat clamping, negotiated `peer_rx_bps` bounding, and automatic `0.5x` step-down under severe loss.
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
| *(New in `v4` upstream alignment)* `--state-dir`, `--shared-runtime`, `--dhcpv6`, `--tcp-stun-servers`, `--vpn-portal-private-key`, `--vpn-portal-client`, `--vpn-portal-client-group` | `modified` | Added by `easytier-core` upstream alignment (`bootstrap_peers_<instance>.json` persistence in `--state-dir`, shared Tokio runtime, DHCPv6, TCP STUN, and named WireGuard portal clients). |

### 2.4 TOML Configuration Keys & Sections

| `v3` TOML Key / Section (`cec4ad83`) | Category | `v4` Equivalent / Action |
| --- | --- | --- |
| `[policy_proxy]` (`enabled`, `backend`, `leaf_tun_fast_path`, `config_file`, `config_inline`, `mihomo_config_file`, `mihomo_config_inline`, `outbound_interface`, `leaf_executable`, `mihomo_executable`, `mihomo_controller_secret`) | `deprecated/removed` | Removed from `TomlConfig` (`easytier-core/src/config/toml.rs`). Replace with `socks5_proxy` + external proxy router. |
| `[flags].stealth_window_secs`, `stealth_protocols`, `disable_legacy_udp_hole_punch`, `underlay_candidate_guard`, `underlay_exclude_cidrs`, `disable_p2p_storm_throttle` | `deprecated/removed` | Removed from `common.Flags` and `FlagsPatch`. |
| `[flags].stealth_mode` (`bool`) | `modified` | Now `string` (`""` / `"h3"` / `"salamander"`). |
| `[flags].transport_priority` (`string`) | `simplified/replaced` | Presets (`"auto"`, `"stealth-first"`, `"speed-first"`, `"compatibility-first"`) or CSV (`"quic-hy2,tcp,udp"`). |
| `[flags].stealth_sni`, `quic_tx_mbps`, `quic_rx_mbps`, `stealth_cert_path`, `stealth_key_path` | `simplified/replaced` | Optional `v4` `[flags]` keys (`stealth_sni = ""`, `quic_tx_mbps = 0`, `quic_rx_mbps = 0`, `stealth_cert_path = ""`, `stealth_key_path = ""`). |
| `socks5_proxy = "socks5://[user:pass@]ip:port"` | `modified` | Now natively parses `user:pass` from URL userinfo into `Socks5AuthConfig` (RFC 1929) and supports `UDP ASSOCIATE`. |
| `[file_logger]` / `[console_logger]` in TOML | `modified` | Ignored with a startup warning in `v4` (`easytier/src/common/config.rs`) because logging is process-wide; configure via CLI flags or `ET_*_LOG_*` env vars. |
| `[vpn_portal_config]` (`client_cidr` in `v3`) | `modified` | `client_cidr` replaced by `enabled`, `wireguard_listen`, `wireguard_private_key`, and `[[vpn_portal_config.clients]]` (`name`, `virtual_ip`, `groups`). |
| `dhcp = true \| false \| "10.0.0.0/24"`, `dhcpv6`, `[dns]`, `tcp_stun_servers`, `[[managed_credentials]]` | `modified` | Upstream-aligned `v4` `TomlConfig` additions. |

### 2.5 Protobuf Schemas & RPC Services (`easytier-proto`)

| `v3` Proto Item (`cec4ad83`) | Category | `v4` Equivalent / Action |
| --- | --- | --- |
| `common.FlagsInConfig` tags `44..51` (`stealth_mode`, `stealth_window_secs`, `disable_legacy_udp_hole_punch`, `transport_priority`, `stealth_protocols`, `underlay_candidate_guard`, `underlay_exclude_cidrs`, `disable_p2p_storm_throttle`) | `deprecated/removed` | Removed. `common.Flags` tags `44..47` align with upstream (`prefer_peer_relay`, `enable_udp_fec*`); `v4` stealth/priority fields use reserved extension block `180..186` (`transport_priority = 180`, `stealth_mode = 181`, `stealth_sni = 182`, `quic_tx_mbps = 183`, `quic_rx_mbps = 184`, `stealth_cert_path = 185`, `stealth_key_path = 186`). |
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

> [!NOTE]
> **Pass 2 Benchmark Update Pending (Milestone M6)**: The comprehensive `v4` post-realignment multi-scenario benchmark matrix (weak-network `tc netem` loss/latency/jitter across BBR, Brutal, TCP, and UDP; multi-hop relay; TUN vs `--no-tun` `smoltcp`; `SOCKS5` TCP & `UDP ASSOCIATE`; P2P direct vs relay; stealth mode comparisons; and CPU/RSS/thread/FD footprint) will be populated here once Milestone M6 completes on GitHub Actions CI and the isolated validation testbed.

### 4.1 Preliminary `v4.0.0-1` Baseline Reference (Pre-Realignment)

For reference prior to the M1–M3 stealth-first realignment, initial `v4.0.0-1` multi-host measurements compared against legacy `v3` sidecar deployments established:

- **Resource Footprint**: Reduced shipped executables from `5–9` binaries (`28–50 MiB` idle RSS, `81–117` FDs; `264–349 MiB` loaded RSS with sidecars, `323–527` FDs) to **1 binary** (`~7.3 MB` Linux `x86_64` static musl; `28.6–28.8 MiB` idle RSS, `15–16` FDs; `28.7–34.8 MiB` loaded RSS, `19–21` FDs).
- **Single-Stream `quic-hy2` vs `quic://` & `v3` `stealth + secure`**: Eliminated `v3`'s `~87 Mbps` double-AEAD bottleneck, reaching `757.2 Mbps` (`h3` BBR) / `686.6 Mbps` (`salamander` BBR) vs `578.9 Mbps` vanilla `quic://` on LAN, and `376.5 Mbps` (`h3`) / `389.5 Mbps` (`salamander`) vs `295.5 Mbps` vanilla `quic://` on cross-DC WAN.

### 4.2 Full `v4` Realignment Benchmark Matrix (Placeholder — Populated in Pass 2)

| Benchmark Axis | Scenarios & Controls | Status |
| --- | --- | --- |
| **1. Weak-Network (`tc netem`) LAN & WAN** | `{0%, 1%, 3%, 5%} loss x {0ms, 50ms, 150ms} RTT x {0ms, 20ms} jitter` across `quic-hy2` (BBR), `quic-hy2` (Brutal), `tcp://`, `udp://` | *Pending M6 execution* |
| **2. Multi-Hop Relay** | Direct 1-hop vs 2-hop relay (`A -> R -> B`) across `quic-hy2`, `tcp://`, `udp://` | *Pending M6 execution* |
| **3. TUN vs `--no-tun` `smoltcp`** | Kernel TUN vs user-space `smoltcp` (`SOCKS5`) throughput, CPU%, RSS, FDs | *Pending M6 execution* |
| **4. `SOCKS5` TCP & `UDP ASSOCIATE`** | `CONNECT` throughput/latency & `UDP ASSOCIATE` pps/loss/jitter across rate caps | *Pending M6 execution* |
| **5. P2P Direct vs Relay** | Direct P2P (`quic-hy2` UPnP vs `compatibility-first` hole-punch) vs forced relay | *Pending M6 execution* |
| **6. Stealth Mode, Posture & Wire Audit** | `auto`/`stealth-first` `h3` vs `salamander` vs `compatibility-first` vs `v3` + packet capture zero-leak verification | *Pending M6 execution* |
