# EasyTier v4 Architecture, Performance & Migration Guide

EasyTier `v4` (`v4.0.0+`) aligns cleanly with the upstream portable `easytier-core` architecture while adding high-throughput anti-DPI `quic-hy2://` transport, scope-aware `--transport-priority`, High-BDP user-space `smoltcp` (`1 MiB` windows + TCP Cubic + zero-copy `BytesMut`), full RFC 1928/1929 single-binary `SOCKS5` (`CONNECT` + password authentication + `UDP ASSOCIATE`), and automatic `--no-tun` fallback for unprivileged containers.

For archived `v3` (`v3.0.16-legacy`) historical notes and engineering postmortems, see [`docs/archive/v3-legacy/README.md`](archive/v3-legacy/README.md).

---

## 1. Key Capabilities in `v4`

1. **100% Upstream Wire Compatibility by Default**:
   - Bare `-l 11010` expands only upstream `IpScheme::VARIANTS` (`tcp`, `udp`, `ws`, `wss`, `wg`, `quic`), interoperating seamlessly with upstream `v2.6.x` and `v2.7.x` nodes.
2. **Explicit `quic-hy2://` Anti-DPI Transport (`11014` default)**:
   - **Real TLS 1.3 `h3` + Active-Probe `404` Decoy (`?stealth=h3`, default)**: Negotiates real TLS 1.3 `ALPN = "h3"` with configurable `--stealth-sni` (`CN`/SAN, random 16-byte serial, rolling 90-day validity), opens the RFC 9114 unidirectional HTTP/3 Control Stream (`0x00 || SETTINGS`), and performs mutual secret-bound RFC 5705/8446 EKM authentication on Stream 0 with variable-length RFC 9114 GREASE (`0x21`) padding. Unauthorized clients or active censors receive a standard HTTP/3 `404 Not Found` (`HEADERS` + `DATA`) response and clean `H3_NO_ERROR` close with zero EasyTier frames emitted.
   - **Zero-Allocation 8-Byte Salamander (`?stealth=salamander`)**: Prepends a SplitMix64-whitened 8-byte salt per UDP segment and masks the payload with `BLAKE2b-256(psk || salt)` while preserving uniform `segment_size + 8` kernel GSO (`UDP_SEGMENT` / Windows USO) and in-place GRO (`UDP_GRO` / Windows URO) batching.
   - **Tuned Quinn BBR Default & Optional Storm-Safe Brutal**: Uses Quinn BBR (`--quic-tx-mbps 0`, default) with 32 MiB send / 16 MiB receive windows and 2 MiB OS UDP buffers. Setting `--quic-tx-mbps <N>` enables `BrutalController` with `4/5` Quinn pacer cancellation, `2 * min_rtt` bufferbloat clamping, `peer_rx_bps` negotiation, and automatic `0.5x` step-down under severe loss.
   - **1x Hardware AEAD on Direct 1-Hop `Data`**: When `network_secret` is non-empty and both peers authenticate a direct `quic-hy2` session (`et-tls-auth-v1`), 1-hop `Data` frames skip redundant inner software AEAD while multi-hop relayed packets and control/proxy packets always retain inner end-to-end encryption.
3. **Scope-Aware `--transport-priority` & Automatic Failover**:
   - Example: `--transport-priority "wan:quic-hy2,quic,tcp;lan:udp,tcp"`.
   - Automatically prefers `quic-hy2` over public WAN paths while retaining low-overhead `udp`/`tcp` on LANs and seamlessly falling back to `tcp://` if UDP is completely blackholed.
4. **Constrained-Container `/dev/net/tun` Auto-Fallback & High-BDP `--socks5`**:
   - On unprivileged LXC/Docker containers where `/dev/net/tun` is missing or returns `EPERM`/`EACCES`/`ENODEV`/`EOPNOTSUPP`, `easytier-core` logs a warning and automatically falls back to `--no-tun` + user-space `smoltcp` instead of aborting startup.
   - Single-binary `--socks5 [ip:]port` + `--socks5-auth user:pass` supports RFC 1929 authentication, `64 KiB` bidirectional streaming buffers, `1 MiB` `smoltcp` TCP windows with Cubic congestion control, non-loopback mesh peer reachability (`--socks5 0.0.0.0:1080`), and RFC 1928 `UDP ASSOCIATE` (including domain `ATYP=0x03` resolution and overlay UDP routing).

---

## 2. Migration Matrix (`v3` -> `v4`)

`v4` intentionally removes embedded multi-binary proxy sidecars (`easytier-policy`, `easytier-mihomo`, `easytier-gost`, `easytier-leaf-worker`, `easytier-hev-socks-egress`) in favor of a single static `easytier-core` binary that chains cleanly with external routers (`Mihomo` / `Clash.Meta`, `sing-box`, `xray`) over standard `SOCKS5`.

| Legacy `v3` Option / Feature | `v4` Replacement |
| --- | --- |
| `--stealth-protocols udp,tcp` (legacy outer AEAD wrapper) | Explicit `-l quic-hy2://0.0.0.0:11014` and `-p quic-hy2://203.0.113.10:11014` (default TLS 1.3 `h3`, or `?stealth=salamander`). |
| `quic-brutal://host:port?tx_mbps=N` | `quic-hy2://203.0.113.10:11014?tx_mbps=N&rx_mbps=M` (or `--quic-tx-mbps N --quic-rx-mbps M`; leave `0` for BBR default). |
| `--nic-backend auto` (LXC container scripts) | Automatic in `v4` (`/dev/net/tun` probe + runtime fallback latches `--no-tun` + `smoltcp`); `--nic-backend` is accepted as a hidden deprecated no-op so existing startup scripts continue working. |
| Embedded policy proxy / sidecar binaries | Run `easytier-core --no-tun --socks5 127.0.0.1:1080 --socks5-auth user:secret` and point external `sing-box` / `Mihomo` outbound to `socks5://127.0.0.1:1080`. |

### External Clash / Mihomo / `sing-box` Chaining Example

1. **Exit Node (`10.144.144.2`, container or VM without TUN privileges)**:
   ```bash
   easytier-core \
     --network-name corp-mesh \
     --network-secret strong-secret-value \
     -i 10.144.144.2/24 \
     -l quic-hy2://0.0.0.0:11014 \
     --no-tun \
     --socks5 0.0.0.0:1080 \
     --socks5-auth meshuser:meshpass
   ```
2. **Client Node (`10.144.144.1`, exposing local loopback SOCKS5 to `Mihomo` / `sing-box`)**:
   ```bash
   easytier-core \
     --network-name corp-mesh \
     --network-secret strong-secret-value \
     -i 10.144.144.1/24 \
     -p quic-hy2://203.0.113.10:11014?sni=cdn.example.com \
     --transport-priority "wan:quic-hy2,quic,tcp;lan:udp,tcp" \
     --no-tun \
     --socks5 127.0.0.1:1080
   ```
   > **Loop-Prevention Rule**: If your external `Mihomo` or `sing-box` client enables a global system `tun` default route on the same host, always exclude the `easytier-core` process name/UID or set `routing-mark` / `--bind-device true` so EasyTier underlay UDP/TCP packets are never captured back into the external proxy's TUN interface.

---

## 3. Measured `v4` vs `v3` Resource & Throughput Summary

All measurements below were collected on multi-host Linux/macOS testbeds using redacted reference topologies:

### Resource Footprint

| Metric | Legacy `v3` (with sidecar runtime) | `v4` Single-Binary (`easytier-core`) | Delta |
| --- | --- | --- | --- |
| **Shipped Executables** | 5–9 binaries (sidecar workers + embedded web/geo assets) | **1 binary** (`~7.3 MB` Linux `x86_64` static musl) | Zero sidecar lifecycle drift |
| **Idle Daemon RSS & FDs** | `28–50 MiB` RSS, `81–117` open FDs | **`28.6–28.8 MiB` RSS**, `7–9` threads, **`15–16` FDs** | **-42% RSS**, **-81% to -86% FDs** |
| **Loaded Mesh + Proxy RSS** | `264–349 MiB` RSS, `67–75` threads, `323–527` FDs | **`28.7–34.8 MiB` RSS**, `5–9` threads, **`19–21` FDs** | **~90% lower peak memory** |

### Data-Plane Throughput (Single-Stream & Multi-Mode)

| Scenario | Vanilla `quic://` | `quic-hy2://` (`stealth=h3`, BBR) | `quic-hy2://` (`stealth=salamander`, BBR) | Notes |
| --- | ---: | ---: | ---: | --- |
| **LAN (`8.48 Gbps` underlay)** | `578.9 Mbps` | **`757.2 Mbps`** (`+30.8%`) | **`686.6 Mbps`** (`+18.6%`) | Eliminates legacy `v3` double-AEAD bottleneck (`~87 Mbps`). |
| **Public WAN (`7.97 Gbps` cross-DC underlay)** | `295.5 Mbps` | **`376.5 Mbps`** (`+27.4%`) | **`389.5 Mbps`** (`+31.8%`) | Zero-alloc GSO/GRO + 1-hop hardware TLS 1.3 AEAD. |
