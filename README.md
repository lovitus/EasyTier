# EasyTier v4 (`lovitus/EasyTier`)

[![GitHub release](https://img.shields.io/github/v/release/lovitus/EasyTier)](https://github.com/lovitus/EasyTier/releases)
[![GitHub License](https://img.shields.io/github/license/lovitus/EasyTier)](LICENSE)
[![EasyTier Core CI](https://github.com/lovitus/EasyTier/actions/workflows/core.yml/badge.svg)](https://github.com/lovitus/EasyTier/actions/workflows/core.yml)
[![EasyTier GUI CI](https://github.com/lovitus/EasyTier/actions/workflows/gui.yml/badge.svg)](https://github.com/lovitus/EasyTier/actions/workflows/gui.yml)
[![EasyTier Test CI](https://github.com/lovitus/EasyTier/actions/workflows/test.yml/badge.svg)](https://github.com/lovitus/EasyTier/actions/workflows/test.yml)

[简体中文](README_CN.md) | [English](README.md)

> ✨ A single-binary, dual-stealth (`quic-hy2://` UDP + `tls-stealth://` TCP), low-footprint decentralized mesh VPN built atop upstream [EasyTier v2.7.1](https://github.com/EasyTier/EasyTier), with default `StealthFallback` zero-config mixed-cluster interop, high-throughput `--no-tun` (`L4Mux` + native `SOCKS5`), IPv6-only support, disaster-recovery peer snapshots, and 100% official protocol compatibility.

📘 **[User Installation & Configuration Guide (EN)](docs/GUIDE.md)** | 📕 **[安装部署与配置使用指南 (中文)](docs/GUIDE_CN.md)** | 📊 **[Benchmarks, v3 Migration & Replay Audit](docs/v4-performance-and-migration.md)** | 🗂️ **[Docs Index](docs/README.md)** | 📦 **[Download Releases](https://github.com/lovitus/EasyTier/releases)**

<p align="center">
<img src="assets/config-page.png" width="300" alt="config page">
<img src="assets/running-page.png" width="300" alt="running page">
</p>

> [!NOTE]
> **Documentation Notice**: Legacy `v3` manuals (`easytier-leaf-worker` / `easytier-mihomo` / `easytier-gost` / `hev` sidecars, `[policy_proxy]`, `quic-brutal://`, `--nic-backend`) are **deprecated and archived** in [`docs/archive/v3-legacy/`](docs/archive/v3-legacy/README.md). Official upstream docs at `easytier.cn` describe `v2.x` defaults (`11010..11012` vanilla-first) rather than `v4.0.0-6+` defaults (`quic-hy2://:11014` + `tls-stealth://:11014` stealth priority with `:11010` TCP/UDP fallback). Start with [`docs/GUIDE.md`](docs/GUIDE.md) or [`docs/GUIDE_CN.md`](docs/GUIDE_CN.md).

---

## Why EasyTier v4? (Official `v2.7.1` vs Retired `v3` vs `v4.0.0-6+`)

| Area | Official Upstream `v2.7.1` | Retired `v3` (`v3.0.16-4`) | EasyTier `v4` (`v4.0.0-6+`) |
| --- | --- | --- | --- |
| **Binaries & RAM** | Single binary | 5–9 binaries + Go/C sidecars (`264–349 MiB` loaded RSS) | **1 static binary** (`~7.9 MiB` musl; `~28–31 MiB` idle, `~34–66 MiB` loaded) |
| **Default Transport & Stealth** | Cleartext `TCP/UDP 11010`, `WS/WG 11011`, `WSS/QUIC 11012` | Custom outer wrapper (`~87 Mbps` double-AEAD cap) | **Dual Stealth (`quic-hy2://:11014` UDP -> `400ms` Happy-Eyeballs `tls-stealth://:11014` TCP)**: real TLS 1.3 (`h3` & `h2`/`http/1.1`), auto-SNI, auto-rotating P-256 certs, RFC `404`/`GOAWAY` decoys, optional `--stealth-fallback-addr` Trojan-style real-site splice, optional `Salamander` UDP obfuscation |
| **Weak-Network & Offload** | Vanilla TCP/UDP/KCP/QUIC | Separate `quic-brutal://` | Reordering-tolerant **`jitter-bbr`** default, opt-in **`hybrid-stream`** (`6.8x–26x` at 1–5% loss), storm-safe **Brutal** (`--quic-tx-mbps`), automatic Linux tunnel TCP **BBR** + vectored `writev`, kernel GSO/GRO + inline fallback, 1-hop `1x` hardware AEAD |
| **`--no-tun` & `SOCKS5`** | Single-thread `smoltcp` TCP-only `SOCKS5` | External `easytier-gost` sidecar | **Native `L4Mux` bypass (`<=16 KiB` single-TLS-record chunks) + batched `smoltcp`**: `1.16–1.43 Gbps` LAN `--no-tun` `SOCKS5` (`CONNECT`, RFC 1929 auth, RFC 1928 `UDP ASSOCIATE`) & `--port-forward`; automatic `/dev/net/tun` fallback |
| **Backward & Upstream Interop** | Baseline | Incompatible wire framing | **Zero-config default `auto` (`StealthFallback`)** keeps `tcp/udp :11010` + `0xdeadbeef` STUN + hole-punching active for seamless `v2.x`/`v3` interop; **`--transport-priority stealth-first`** locks down to `:11014` only; **`compatibility-first`** expands all official `11010..11012` schemes |
| **IPv6-Only & Recovery** | Standard IPv6, no peer snapshots | Complex helper + sidecars | Verified zero-IPv4 **IPv6-only** hosts + **`--state-dir`** atomic peer snapshots (recovers after permanent seed loss & `SIGKILL`) |

---

## Quick Installation

### Prebuilt Binaries (Recommended — Linux / OpenWrt / macOS / Windows / FreeBSD / Android)

Download the matching package directly from **[`lovitus/EasyTier` Releases](https://github.com/lovitus/EasyTier/releases)**.

### Linux One-Line Install / Update

```bash
# Install latest v4 release from lovitus/EasyTier (omit --no-gh-proxy if a GitHub proxy is needed)
curl -fsSL "https://raw.githubusercontent.com/lovitus/EasyTier/codex/v4-trunk/script/install.sh" \
  | sudo bash -s install --no-gh-proxy

# Update binaries in-place while preserving /opt/easytier/config
curl -fsSL "https://raw.githubusercontent.com/lovitus/EasyTier/codex/v4-trunk/script/install.sh" \
  | sudo bash -s update --no-gh-proxy
```

### Windows (Administrator PowerShell)

```powershell
irm "https://raw.githubusercontent.com/lovitus/EasyTier/codex/v4-trunk/script/install.ps1" | iex
```

For manual `systemd` units, OpenWrt, Docker, unprivileged LXC/Proxmox containers, and macOS/Windows GUI setup, see **[`docs/GUIDE.md`](docs/GUIDE.md#2-installation--service-deployment)**.

---

## Quick Start

### 1. Default Stealth-Fallback Mesh (`quic-hy2://` + `tls-stealth://` on `:11014` with `:11010` Interop)

1. **Node A** (public host `203.0.113.10`, allow **UDP+TCP `11014`** and **UDP+TCP `11010`** in firewall — or add `--transport-priority stealth-first` to bind and expose **UDP+TCP `11014` only**):
   ```bash
   sudo easytier-core \
     --network-name corp-mesh --network-secret strong-secret \
     -i 10.144.144.1/24 \
     --state-dir /var/lib/easytier
   ```
   Under default `auto` (`StealthFallback`), `easytier-core` binds `quic-hy2://0.0.0.0:11014` (`11014/UDP`), `tls-stealth://0.0.0.0:11014` (`11014/TCP`), `tcp://0.0.0.0:11010`, and `udp://0.0.0.0:11010` (+ `[::]` shadows when IPv6 is enabled). `v4` peers connect over `quic-hy2` first and fail over to `tls-stealth` within `~400ms` if UDP is blocked, while legacy `v2.x`/`v3` peers and double-NAT STUN/hole-punching continue to work out of the box.

2. **Node B** (any client or remote site — pass `quic-hy2://` for UDP stealth, or `tls-stealth://203.0.113.10:11014` on UDP-blocked networks):
   ```bash
   sudo easytier-core \
     --network-name corp-mesh --network-secret strong-secret \
     -i 10.144.144.2/24 \
     -p quic-hy2://203.0.113.10:11014 \
     --state-dir /var/lib/easytier
   ```

3. **Verify**:
   ```bash
   easytier-cli peer
   easytier-cli route
   ping -c 4 10.144.144.1
   ```

### 1b. Strict Stealth-Only Lockdown (`--transport-priority stealth-first` + Optional Real-Site Fallback)

```bash
# Binds ONLY 11014/UDP (quic-hy2) + 11014/TCP (tls-stealth), suppresses :11010 & 0xdeadbeef STUN,
# and optionally splices unauthenticated tls-stealth probes to a local nginx/Caddy web server:
sudo easytier-core \
  --network-name corp-mesh --network-secret strong-secret \
  -i 10.144.144.1/24 \
  --transport-priority stealth-first \
  --stealth-fallback-addr 127.0.0.1:8080 \
  --state-dir /var/lib/easytier
```

> **Note**: Do **not** place an L7 TLS-terminating CDN or HTTP reverse proxy in front of `tls-stealth://` (TLS termination breaks outer TLS 1.3 EKM session binding). Use L4 TCP SNI passthrough (`nginx stream` `ssl_preread`) or `--stealth-fallback-addr`.

### 2. Weak-Network / Cross-Border (`hybrid-stream`) & `Salamander` Obfuscation

```bash
# Lossy / cross-border links (requires v4.0.0-3+ on both peers):
# add --quic-hy2-profile hybrid-stream (and optional --stealth-mode salamander for full-packet UDP whitening)
sudo easytier-core \
  --network-name corp-mesh --network-secret strong-secret \
  -i 10.144.144.2/24 \
  -p "quic-hy2://203.0.113.10:11014?stealth=salamander&profile=hybrid-stream" \
  --stealth-mode salamander \
  --quic-hy2-profile hybrid-stream
```

### 3. Unprivileged Container / External Proxy Chaining (`--no-tun` + `L4Mux` + `SOCKS5`)

```bash
# No /dev/net/tun required; exposes RFC 1929 authenticated SOCKS5 (TCP CONNECT + RFC 1928 UDP ASSOCIATE)
easytier-core \
  --network-name corp-mesh --network-secret strong-secret \
  -i 10.144.144.2/24 \
  -p quic-hy2://203.0.113.10:11014 \
  --no-tun \
  --socks5 "socks5://meshuser:meshpass@127.0.0.1:1080"
```

Point external **Mihomo / Clash** or **`sing-box`** outbounds to `127.0.0.1:1080` (`udp: true`). When running an external system TUN on the same host, apply the loop-prevention rules in [`docs/GUIDE.md#44`](docs/GUIDE.md#44-constrained-containers--routers---no-tun--l4mux--socks5--external-clash--mihomo--sing-box-chaining).

### 4. Interoperating with Official Upstream `v2.6.x / v2.7.x` Peers

Default `auto` (`StealthFallback`) already keeps `tcp://:11010`, `udp://:11010`, `0xdeadbeef` STUN, and UDP/TCP hole-punching enabled out of the box! Use `--transport-priority compatibility-first` only when you also need full upstream `ws://:11011`, `wg://:11011`, `wss://:11012`, or `quic://:11012` (`ETQ1`) auto-expansion or vanilla-first dialing:

```bash
sudo easytier-core -d \
  --network-name legacy-mesh --network-secret strong-secret \
  -p tcp://203.0.113.20:11010
```

---

## Documentation Map

- **[`docs/GUIDE.md`](docs/GUIDE.md)** / **[`docs/GUIDE_CN.md`](docs/GUIDE_CN.md)** — Complete user installation, deployment, CLI/TOML recipes (IPv6-only, subnet proxy, WireGuard portal, `--state-dir` DR), and troubleshooting guide.
- **[`docs/v4-performance-and-migration.md`](docs/v4-performance-and-migration.md)** — Measured LAN / Metro WAN / Cross-Pacific benchmarks, 30-min/15-min violent soak results, exhaustive `v3 -> v4` flag migration ledger, official protocol / IPv6-only / DR verification, and upstream replay guide.
- **[`docs/README.md`](docs/README.md)** — Complete documentation index separating active `v4` docs from archived `v3` and upstream internal notes.
- **[`docs/archive/v3-legacy/README.md`](docs/archive/v3-legacy/README.md)** — Deprecated `v3` archive index and distilled engineering postmortems.

---

## Upstream Attribution & License

EasyTier `v4` is built on top of the open-source **[EasyTier](https://github.com/EasyTier/EasyTier)** project and is licensed under **[LGPL-3.0](LICENSE)**.

## Responsible Use

Use EasyTier only for lawful purposes and in compliance with applicable laws and regulations. You are responsible for ensuring that you are authorized to connect to and administer the networks and devices involved.
