# EasyTier v4 Installation, Deployment & Configuration Guide

[简体中文指南](GUIDE_CN.md) | [English Home](../README.md) | [Benchmarks & v3 Migration Matrix](v4-performance-and-migration.md) | [Docs Index](README.md)

> [!IMPORTANT]
> This guide covers **EasyTier `v4` ([`lovitus/EasyTier`](https://github.com/lovitus/EasyTier/releases))**.
> Legacy `v3` manuals (embedded Leaf / Mihomo / GOST / HEV sidecars, `[policy_proxy]`, `quic-brutal://`, `--nic-backend`) are **deprecated and archived** (see [`docs/archive/v3-legacy/README.md`](archive/v3-legacy/README.md)). Upstream `easytier.cn` documentation describes official `v2.x` defaults, which differ from `v4`'s stealth-first default listener (`quic-hy2://:11014`) and flags.

---

## Table of Contents

1. [At a Glance: Official `v2.7.1` vs Legacy `v3` vs `v4`](#1-at-a-glance-official-v271-vs-legacy-v3-vs-v4)
2. [Installation & Service Deployment](#2-installation--service-deployment)
3. [5-Minute Quick Start (Default Stealth-First Mesh)](#3-5-minute-quick-start-default-stealth-first-mesh)
4. [Scenario Recipes (CLI & TOML)](#4-scenario-recipes-cli--toml)
   - [4.1 Zero-Maintenance Stealth-First Mesh (`quic-hy2://` Auto-SNI)](#41-zero-maintenance-stealth-first-mesh-quic-hy2-auto-sni)
   - [4.2 Full-Packet `Salamander` Obfuscation & Custom SNI / PEM Certs](#42-full-packet-salamander-obfuscation--custom-sni--pem-certs)
   - [4.3 Weak-Network & Cross-Border Tuning (`--quic-hy2-profile` & Brutal)](#43-weak-network--cross-border-tuning---quic-hy2-profile--brutal)
   - [4.4 Constrained Containers / Routers (`--no-tun` + `L4Mux` + `SOCKS5`) & External Clash / Mihomo / `sing-box` Chaining](#44-constrained-containers--routers---no-tun--l4mux--socks5--external-clash--mihomo--sing-box-chaining)
   - [4.5 100% Official Upstream `v2.6.x / v2.7.x` Interoperability](#45-100-official-upstream-v26x--v27x-interoperability)
   - [4.6 Dual-Stack IPv6 & True IPv6-Only Hosts](#46-dual-stack-ipv6--true-ipv6-only-hosts)
   - [4.7 Bootstrap Peer Snapshots & Disaster Recovery (`--state-dir`)](#47-bootstrap-peer-snapshots--disaster-recovery---state-dir)
   - [4.8 Subnet Proxy, Port Forwarding & WireGuard Portal](#48-subnet-proxy-port-forwarding--wireguard-portal)
5. [`v4` CLI Flags, Environment Variables & TOML Reference](#5-v4-cli-flags-environment-variables--toml-reference)
6. [Migrating from Legacy `v3` or Official `v2.x`](#6-migrating-from-legacy-v3-or-official-v2x)
7. [Verification & Troubleshooting](#7-verification--troubleshooting)

---

## 1. At a Glance: Official `v2.7.1` vs Legacy `v3` vs `v4`

EasyTier `v4` is rebuilt cleanly atop upstream `EasyTier v2.7.1`, retiring `v3`'s multi-process proxy sidecars while delivering stealth-first `quic-hy2://`, weak-network performance, high-throughput `--no-tun` (`L4Mux`), low memory footprint, and 100% opt-in upstream compatibility:

| Dimension | Official Upstream `v2.7.1` | Retired Legacy `v3` (`v3.0.16-4`) | Current `v4` (`v4.0.0-3+`) |
| --- | --- | --- | --- |
| **Packaging & Footprint** | Single binary | 5–9 binaries (embedded Leaf/Mihomo/GOST/HEV; `264–349 MiB` loaded RSS) | **Single static binary** (`~7.9 MiB` Linux x86_64 musl; `~28–31 MiB` idle RSS, `~34–66 MiB` under heavy load) |
| **Default Bare Listener (`-l 11010` or default)** | Unmasked `TCP/UDP 11010`, `WS/WG 11011`, `WSS/QUIC 11012` | Multi-scheme + custom outer XOR/AEAD (`~87 Mbps` double-AEAD ceiling) | **Stealth-First default**: binds only `quic-hy2://0.0.0.0:11014` (+ optional `[::]:11014`); suppresses `0xdeadbeef` STUN & raw hole-punching |
| **Anti-DPI & Stealth** | None (cleartext `ETQ1`/TCP/UDP/WG wire headers) | Custom rolling-window outer wrapper (incompatible wire with upstream) | Real **TLS 1.3 HTTP/3 (`ALPN="h3"`)** + deterministic `network_name`-bound **auto-SNI** + ephemeral P-256 certs + **RFC 9114 `404` active-probe decoy** + optional 8-byte **Salamander** obfuscation with kernel GSO/GRO & inline fallback |
| **Weak-Network & Congestion Control** | Standard TCP/UDP/KCP/QUIC proxy | Separate `quic-brutal://` scheme | Integrated in `quic-hy2://`: reordering-tolerant **`jitter-bbr`** default, opt-in **`hybrid-stream`** (`6.8x–26x` under 1–5% loss), and storm-safe **Brutal** (`--quic-tx-mbps`) |
| **Hardware Offload & `1x` AEAD** | Double encryption (TLS/QUIC + inner AEAD) | Double software AEAD copy | Direct 1-hop `Data` packets over mutually secret-authenticated `quic-hy2` skip redundant inner software AEAD (multi-hop relays & control frames retain full inner encryption) |
| **`--no-tun` & Built-in `SOCKS5`** | Basic single-thread `smoltcp` TCP-only `SOCKS5` | External `easytier-gost` / `hev` process hops | **Native `L4Mux` bypass + batched `smoltcp`**: `SOCKS5` TCP `CONNECT`, RFC 1929 auth, RFC 1928 `UDP ASSOCIATE` (incl. domain & IPv6), `--port-forward`, subnet proxy; `1.16–1.43 Gbps` LAN; automatic `--no-tun` fallback when `/dev/net/tun` is absent |
| **Official Upstream Interop** | — | Incompatible / required disabling multiple flags | Pass **`--transport-priority compatibility-first`** to restore all official schemes (`tcp`, `udp`, `ws`, `wss`, `wg`, `quic`, `faketcp`, `ring`, `txt://`, `srv://`), verified bidirectionally against official `v2.7.1` |
| **IPv6-Only & Disaster Recovery** | Standard IPv6, no peer-snapshot DR | Complex helper + sidecar state | Verified zero-IPv4 **IPv6-only** hosts (`quic-hy2://[::]:11014`, `--dhcpv6`, IPv6 `SOCKS5`) and **`--state-dir` peer snapshots** (survives permanent seed loss + `SIGKILL` restart) |
| **Retired from `v3`** | — | Embedded Leaf / Mihomo / GOST / HEV, rule subscriptions, `--nic-backend veth`, scoped `wan:...;lan:...` DSL | Permanently removed; chain external Clash / Mihomo / `sing-box` via standard `--socks5` |

---

## 2. Installation & Service Deployment

### 2.1 Prebuilt Binaries (Recommended, All Platforms)

Download the archive for your platform from **[`lovitus/EasyTier` Releases](https://github.com/lovitus/EasyTier/releases)**:

| Platform | Example Asset (`v4.0.0-3`) | Notes |
| --- | --- | --- |
| Linux x86_64 (static musl) | `easytier-linux-x86_64-v4.0.0-3.zip` | `easytier-core`, `easytier-cli`, `easytier-web`, `easytier-web-embed` |
| Linux ARM64 (aarch64) | `easytier-linux-aarch64-v4.0.0-3.zip` | Raspberry Pi / ARM64 servers / ARM64 OpenWrt |
| Linux ARMv7 / MIPS / MIPSEL | `easytier-linux-armv7hf-*.zip` / `easytier-linux-mipsel-*.zip` | Embedded routers / OpenWrt |
| macOS (Apple Silicon / Intel) | `easytier-macos-aarch64-*.zip` / `easytier-macos-x86_64-*.zip` + `.dmg` | CLI binaries + desktop GUI |
| Windows (x64 / ARM64) | `easytier-windows-x86_64-*.zip` / `.msi` / `.exe` | CLI (keep `wintun.dll` beside `.exe`) + GUI |
| Android | `app-arm64-release.apk` / `Easytier-Magisk-*.zip` | Android app / Magisk module |
| FreeBSD | `easytier-freebsd-13.2-x86_64-*.zip` | FreeBSD CLI |

### 2.2 Linux Installation (One-Liner or Manual + `systemd`)

#### Option A: Installer Script (Defaults to `lovitus/EasyTier`)

```bash
curl -fsSL "https://raw.githubusercontent.com/lovitus/EasyTier/codex/v4-trunk/script/install.sh" \
  | sudo bash -s install --no-gh-proxy

# Later upgrades (preserves /opt/easytier/config)
curl -fsSL "https://raw.githubusercontent.com/lovitus/EasyTier/codex/v4-trunk/script/install.sh" \
  | sudo bash -s update --no-gh-proxy
```

Edit `/opt/easytier/config/default.conf` with your `network_name`, `network_secret`, and `[[peer]]`, then run `sudo systemctl restart easytier@default`.

#### Option B: Manual Binary Install + `systemd` (Recommended for Production)

```bash
VERSION=v4.0.0-3
ARCH=x86_64   # or aarch64 / armv7hf / mipsel

curl -fL "https://github.com/lovitus/EasyTier/releases/download/${VERSION}/easytier-linux-${ARCH}-${VERSION}.zip" \
  -o /tmp/easytier.zip
sudo mkdir -p /etc/easytier /var/lib/easytier
sudo unzip -o /tmp/easytier.zip -d /tmp/easytier-extract
sudo install -m 0755 /tmp/easytier-extract/easytier-linux-${ARCH}/easytier-core /usr/local/bin/easytier-core
sudo install -m 0755 /tmp/easytier-extract/easytier-linux-${ARCH}/easytier-cli /usr/local/bin/easytier-cli
rm -rf /tmp/easytier.zip /tmp/easytier-extract

easytier-core --version
```

Create `/etc/systemd/system/easytier@.service`:

```ini
[Unit]
Description=EasyTier v4 Mesh (%i)
Wants=network-online.target
After=network-online.target

[Service]
Type=simple
ExecStart=/usr/local/bin/easytier-core -c /etc/easytier/%i.toml --state-dir /var/lib/easytier
Restart=always
RestartSec=2s
LimitNOFILE=65535

[Install]
WantedBy=multi-user.target
```

Enable and start:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now easytier@mesh
```

### 2.3 OpenWrt, macOS, Windows & Containers

- **OpenWrt**: Install the matching static binary (`x86_64` / `aarch64` / `armv7hf` / `mipsel`) under `/usr/bin/` or `/opt/easytier/` and manage via `procd`. If OpenClash / Mihomo / `sing-box` already owns a system TUN, prefer `--no-tun --socks5 127.0.0.1:1080` plus `--socket-mark` / `--bind-device true` (see [Section 4.4](#44-constrained-containers--routers---no-tun--l4mux--socks5--external-clash--mihomo--sing-box-chaining)).
- **Windows (Admin PowerShell)**:
  ```powershell
  irm "https://raw.githubusercontent.com/lovitus/EasyTier/codex/v4-trunk/script/install.ps1" | iex
  ```
  Or extract `easytier-windows-x86_64-*.zip` (keep `wintun.dll` beside `easytier-core.exe`) or install the `.msi` GUI package. Register as a service with `easytier-cli service install -- -c C:\EasyTier\mesh.toml`.
- **macOS**: Download `easytier-macos-aarch64-*.zip` (Apple Silicon), `easytier-macos-x86_64-*.zip` (Intel), or the `.dmg` GUI package. Kernel TUN requires `sudo`; `--no-tun --socks5 127.0.0.1:1080` runs unprivileged.
- **Unprivileged LXC / Proxmox / Docker**: If `/dev/net/tun` is missing or returns `EPERM`/`ENOENT`/`ENODEV`/`EOPNOTSUPP`, `easytier-core` automatically falls back to `--no-tun` instead of exiting. Pass `--no-tun` explicitly alongside `--socks5` or `--port-forward` for clean `L4Mux` operation without `CAP_NET_ADMIN`.

### 2.4 Firewall Ports

| Posture | Default Port(s) to Allow | Notes |
| --- | --- | --- |
| **Default Stealth-First (`auto` / `stealth-first`)** | **UDP `11014`** only | Bare `-l 11010` or default startup binds `quic-hy2://0.0.0.0:11014` (+ `[::]:11014`). Port `11010` is **not** bound. |
| **Explicit Listener** | Your chosen UDP port (e.g. `-l quic-hy2://0.0.0.0:443`) | UDP `443` blends naturally with standard HTTP/3 traffic. |
| **Upstream Compatibility (`compatibility-first`)** | TCP/UDP `11010`, `11011`, `11012` (+ UDP `11014` if used) | Required only when interoperating with official `v2.6.x`/`v2.7.x` nodes. |

---

## 3. 5-Minute Quick Start (Default Stealth-First Mesh)

1. **Node A (public host `203.0.113.10`, allow UDP `11014`)**:
   ```bash
   sudo easytier-core \
     --network-name my-corp-mesh \
     --network-secret replace-with-strong-secret \
     -i 10.144.144.1/24 \
     --state-dir /var/lib/easytier
   ```
   Node A listens on **UDP `11014`** (`quic-hy2://`) with deterministic auto-SNI and an ephemeral ECDSA P-256 certificate — zero domain or certificate setup required.

2. **Node B (laptop, office, or remote VPS)**:
   ```bash
   sudo easytier-core \
     --network-name my-corp-mesh \
     --network-secret replace-with-strong-secret \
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
   Confirm `tunnel_proto` shows `quic-hy2` and `cost` shows `p2p`.

---

## 4. Scenario Recipes (CLI & TOML)

### 4.1 Zero-Maintenance Stealth-First Mesh (`quic-hy2://` Auto-SNI)

**Public Hub TOML (`/etc/easytier/hub.toml`)**:

```toml
instance_name = "hub"
ipv4 = "10.144.144.1/24"
listeners = ["quic-hy2://0.0.0.0:11014", "quic-hy2://[::]:11014"]
rpc_portal = "127.0.0.1:15888"

[network_identity]
network_name = "my-corp-mesh"
network_secret = "replace-with-strong-secret"

[flags]
transport_priority = "auto"   # Stealth-First default
stealth_mode = "h3"           # Real TLS 1.3 HTTP/3 + RFC 9114 404 decoy
```

**Edge Node TOML (`/etc/easytier/edge.toml`)**:

```toml
instance_name = "edge"
ipv4 = "10.144.144.2/24"
listeners = ["quic-hy2://0.0.0.0:11014"]
rpc_portal = "127.0.0.1:15888"

[[peer]]
uri = "quic-hy2://203.0.113.10:11014"

[network_identity]
network_name = "my-corp-mesh"
network_secret = "replace-with-strong-secret"

[flags]
transport_priority = "auto"
```

Unauthorized scanners or active probes receive a compliant RFC 9114 HTTP/3 `404 Not Found` response and clean close with zero EasyTier frames emitted.

---

### 4.2 Full-Packet `Salamander` Obfuscation & Custom SNI / PEM Certs

Enable **Salamander** (8-byte random salt + BLAKE2b-256 keystream, preserving kernel GSO/GRO offload with `~2.3%` overhead) on networks that filter raw QUIC headers:

```bash
# Server (Node A)
sudo easytier-core \
  --network-name my-corp-mesh --network-secret replace-with-strong-secret \
  -i 10.144.144.1/24 \
  -l "quic-hy2://0.0.0.0:11014?stealth=salamander" \
  --stealth-mode salamander

# Client (Node B)
sudo easytier-core \
  --network-name my-corp-mesh --network-secret replace-with-strong-secret \
  -i 10.144.144.2/24 \
  -p "quic-hy2://203.0.113.10:11014?stealth=salamander" \
  --stealth-mode salamander
```

> Both ends must agree on `h3` vs `salamander` for a given port.

**Optional Operator-Managed SNI & PEM Certificate Chain** (e.g. on UDP `443`):

```bash
sudo easytier-core \
  --network-name my-corp-mesh --network-secret replace-with-strong-secret \
  -i 10.144.144.1/24 \
  -l quic-hy2://0.0.0.0:443 \
  --stealth-sni edge.example.com \
  --stealth-cert-path /etc/ssl/edge.example.com/fullchain.pem \
  --stealth-key-path /etc/ssl/edge.example.com/privkey.pem
```

> `--stealth-cert-path` and `--stealth-key-path` must always be configured as a pair.

---

### 4.3 Weak-Network & Cross-Border Tuning (`--quic-hy2-profile` & Brutal)

Select a transport tuning profile via `--quic-hy2-profile`, `ET_QUIC_HY2_PROFILE`, TOML `[flags].quic_hy2_profile`, or URL `?profile=`:

| Profile | Best For | Wire Compatible with `v4.0.0-2`? |
| --- | --- | --- |
| `auto` / `jitter-bbr` (**default**) | General LAN / WAN / moderate jitter (`packet_threshold=64`, `1200..PMTU` DPLPMTUD, tuned Quinn BBR) | Yes |
| **`hybrid-stream`** (**recommended for lossy / cross-border**) | Lossy (1–5%) or long-haul cross-border links: shards TCP flows across `8` reliable QUIC uni-streams while keeping UDP/FEC on `DATAGRAM` (`6.8x–26x` throughput under loss) | **No — requires `v4.0.0-3+` on both ends** |
| `jitter-brutal` + `--quic-tx-mbps N` | ISP rate-throttled paths where explicit Brutal pacing is desired (capped by peer `--quic-rx-mbps` and `0.5x` loss step-down) | Yes |

```bash
# Lossy / cross-border pair (both peers v4.0.0-3+)
sudo easytier-core \
  --network-name xborder-mesh --network-secret replace-with-strong-secret \
  -i 10.144.144.1/24 \
  -l "quic-hy2://0.0.0.0:11014?profile=hybrid-stream" \
  --quic-hy2-profile hybrid-stream \
  --quic-rx-mbps 200

sudo easytier-core \
  --network-name xborder-mesh --network-secret replace-with-strong-secret \
  -i 10.144.144.2/24 \
  -p "quic-hy2://203.0.113.10:11014?profile=hybrid-stream" \
  --quic-hy2-profile hybrid-stream
```

---

### 4.4 Constrained Containers / Routers (`--no-tun` + `L4Mux` + `SOCKS5`) & External Clash / Mihomo / `sing-box` Chaining

`v4` provides a single-binary `SOCKS5` server (`CONNECT` + RFC 1929 auth + RFC 1928 `UDP ASSOCIATE`) accelerated by automatically negotiated **`L4Mux`** (`1.16–1.43 Gbps` on LAN without a kernel TUN interface):

1. **Exit Node (`203.0.113.10`, TOML)**:
   ```toml
   instance_name = "exit-vps"
   ipv4 = "10.144.144.1/24"
   listeners = ["quic-hy2://0.0.0.0:11014"]

   [network_identity]
   network_name = "proxy-mesh"
   network_secret = "replace-with-strong-secret"

   [flags]
   enable_exit_node = true
   no_tun = true
   quic_hy2_profile = "hybrid-stream"
   ```
2. **Local Node / Router / Unprivileged Container**:
   ```bash
   easytier-core \
     --network-name proxy-mesh --network-secret replace-with-strong-secret \
     -i 10.144.144.2/24 \
     -p "quic-hy2://203.0.113.10:11014?profile=hybrid-stream" \
     --exit-nodes 10.144.144.1 \
     --no-tun \
     --quic-hy2-profile hybrid-stream \
     --socks5 "socks5://meshuser:meshpass@127.0.0.1:1080"
   ```
   `--socks5` accepts a bare port (`1080`), `<ip>:<port>` (`127.0.0.1:1080` or `[::1]:1080`), or a full `socks5://[user:pass@]<ip>:<port>` URL (in TOML, set top-level `socks5_proxy`).

3. **External Router Outbound Snippets**:
   - **Mihomo / Clash**:
     ```yaml
     proxies:
       - name: easytier-v4
         type: socks5
         server: 127.0.0.1
         port: 1080
         username: meshuser
         password: meshpass
         udp: true
     ```
   - **`sing-box`**:
     ```json
     {
       "type": "socks",
       "tag": "easytier-v4",
       "server": "127.0.0.1",
       "server_port": 1080,
       "username": "meshuser",
       "password": "meshpass",
       "version": "5"
     }
     ```

> [!CAUTION]
> **External TUN Loop-Prevention**: If Mihomo or `sing-box` enables a system default-route `tun` on the same host, you MUST exclude `easytier-core` (by process name/UID), configure `--socket-mark <fwmark>` + `--bind-device true` on Linux, or mark EasyTier peer endpoints `DIRECT` so EasyTier underlay UDP traffic is never captured back into the external TUN.

---

### 4.5 100% Official Upstream `v2.6.x / v2.7.x` Interoperability

Pass `--transport-priority compatibility-first` to restore official multi-scheme expansion (`tcp`, `udp`, `ws`, `wss`, `wg`, `quic`), `0xdeadbeef` STUN, and UDP/TCP hole punching:

```bash
# Join an official shared/community node or upstream v2.7.x mesh
sudo easytier-core -d \
  --network-name legacy-mesh --network-secret strong-secret \
  --transport-priority compatibility-first \
  -p tcp://203.0.113.20:11010

# Dual-mode bridge serving both v4 quic-hy2 and official upstream peers
sudo easytier-core \
  --network-name mixed-mesh --network-secret strong-secret \
  -i 10.144.144.1/24 \
  --transport-priority "quic-hy2,quic,tcp,udp" \
  -l 11010 -l quic-hy2://0.0.0.0:11014
```

All official protocols (`tcp`, `udp`, `ws`, `wss`, `wg`, `quic`, `faketcp`, `ring`, `txt://`, `srv://`) have been verified bidirectionally against official `v2.7.1`.

---

### 4.6 Dual-Stack IPv6 & True IPv6-Only Hosts

`v4` runs cleanly on hosts with zero IPv4 addresses or routes:

```bash
# Node A (IPv6-only host 2001:db8:1::10): bare -l 11010 survives IPv4 unavailability and binds quic-hy2://[::]:11014
sudo easytier-core \
  --network-name ipv6-mesh --network-secret strong-secret \
  --ipv6 fd00:144::1/64 \
  --dhcpv6 fd00:144::/64 \
  -l 11010

# Node B (IPv6-only client with --no-tun and IPv6 SOCKS5)
easytier-core \
  --network-name ipv6-mesh --network-secret strong-secret \
  --ipv6 fd00:144::2/64 \
  -p "quic-hy2://[2001:db8:1::10]:11014?stealth=salamander" \
  --no-tun \
  --socks5 "[::1]:1080"
```

> **Note**: `--no-tun` IPv6 `SOCKS5` TCP & `UDP ASSOCIATE` works over reliable transports (`quic-hy2`, `tcp`, `ws`, `wss`, `quic`) via `L4Mux`. If running over lossy transports (`udp://[::]`, `wg://[::]`), use Kernel TUN for IPv6 traffic (`smoltcp` is IPv4-only).

---

### 4.7 Bootstrap Peer Snapshots & Disaster Recovery (`--state-dir`)

Passing `--state-dir /var/lib/easytier` (`ET_STATE_DIR`) atomically persists `<state_dir>/bootstrap_peers_<instance_name>.json` every 30s (5s debounce) while running and on graceful shutdown:

```bash
sudo easytier-core \
  --network-name prod-mesh --network-secret strong-secret \
  -i 10.144.144.2/24 \
  -p quic-hy2://203.0.113.10:11014 \
  --state-dir /var/lib/easytier
```

Even if the initial seed node dies permanently and the local host suffers a power loss or `SIGKILL`, restarting recovers P2P connectivity to previously learned peers (preserving `?stealth=salamander`, `?profile=`, and IPv6 literals) while enforcing `StealthFirst` restore filtering so unmasked schemes cannot sneak back in under `auto` posture.

---

### 4.8 Subnet Proxy, Port Forwarding & WireGuard Portal

- **Subnet Proxy (`-n`)**:
  ```bash
  sudo easytier-core -i 10.144.144.2/24 \
    --network-name my-corp-mesh --network-secret strong-secret \
    -p quic-hy2://203.0.113.10:11014 \
    -n 192.168.10.0/24
  ```
- **Port Forwarding (`--port-forward`, `L4Mux`-accelerated in `--no-tun`)**:
  ```bash
  easytier-core --no-tun -i 10.144.144.2/24 \
    --network-name my-corp-mesh --network-secret strong-secret \
    -p quic-hy2://203.0.113.10:11014 \
    --port-forward tcp://127.0.0.1:8080/10.144.144.1:80 \
    --port-forward udp://127.0.0.1:5353/10.144.144.1:53
  ```
- **WireGuard Portal (for mobile / native WireGuard clients)**:
  ```bash
  sudo easytier-core -i 10.144.144.1/24 \
    --network-name my-corp-mesh --network-secret strong-secret \
    --vpn-portal wg://0.0.0.0:11013 \
    --vpn-portal-private-key "$(wg genkey)" \
    --vpn-portal-client phone=10.144.144.50

  easytier-cli vpn-portal
  ```

---

## 5. `v4` CLI Flags, Environment Variables & TOML Reference

| CLI Flag | Env Var | TOML Key | Default | Description |
| --- | --- | --- | --- | --- |
| `--transport-priority` | `ET_TRANSPORT_PRIORITY` | `[flags].transport_priority` | `""` (`auto`) | `auto` (Stealth-First), `stealth-first`, `speed-first`, `compatibility-first` (upstream interop), or CSV list (e.g. `quic-hy2,tcp,udp`) |
| `--stealth-mode` | `ET_STEALTH_MODE` | `[flags].stealth_mode` | `""` (`h3`) | `h3` (real TLS 1.3 HTTP/3 + RFC 9114 404 decoy) or `salamander` (8-byte BLAKE2b UDP obfuscation) |
| `--stealth-sni` | `ET_STEALTH_SNI` | `[flags].stealth_sni` | `""` (auto-SNI) | Optional SNI override (empty derives deterministic `network_name`-bound auto-SNI; URL `?sni=` takes precedence) |
| `--stealth-cert-path` / `--stealth-key-path` | `ET_STEALTH_CERT_PATH` / `ET_STEALTH_KEY_PATH` | `[flags].stealth_cert_path` / `stealth_key_path` | `""` (ephemeral P-256) | Optional paired PEM cert chain & private key |
| `--quic-hy2-profile` | `ET_QUIC_HY2_PROFILE` | `[flags].quic_hy2_profile` | `""` (`jitter-bbr`) | `auto`, `jitter-bbr`, `hybrid-stream`, `jitter-brutal`, `jitter-cubic`, `jitter-bbr-fixed-mtu`, `baseline` (also URL `?profile=`) |
| `--quic-tx-mbps` | `ET_QUIC_TX_MBPS` | `[flags].quic_tx_mbps` | `0` (tuned BBR) | `0` = tuned Quinn BBR; `>0` = storm-safe Brutal target rate (Mbps) |
| `--quic-rx-mbps` | `ET_QUIC_RX_MBPS` | `[flags].quic_rx_mbps` | `0` (unlimited) | Advertised max receive rate (Mbps) to bound remote Brutal senders |
| `--socks5` | `ET_SOCKS5` | `socks5_proxy` (top-level) | none | Single-binary `SOCKS5` listener: `1080`, `127.0.0.1:1080`, `[::1]:1080`, or `socks5://user:pass@127.0.0.1:1080` (`CONNECT` + `UDP ASSOCIATE`) |
| `--no-tun` | `ET_NO_TUN` | `[flags].no_tun` | `false` | User-space `smoltcp` + `L4Mux` mode (auto-latched if `/dev/net/tun` is unavailable) |
| `--state-dir` | `ET_STATE_DIR` | *(CLI/Env)* | none | Directory for `bootstrap_peers_<instance>.json` disaster-recovery snapshots |
| `--ipv6` / `--dhcpv6` | `ET_IPV6` / `ET_DHCPV6` | `ipv6` / `dhcpv6` (top-level) | none | Virtual IPv6 address & DHCPv6 pool |
| `--socket-mark` | `ET_SOCKET_MARK` | `[flags].socket_mark` | none | Linux `SO_MARK` (fwmark) for policy routing and external TUN loop avoidance |
| `--bind-device` | `ET_BIND_DEVICE` | `[flags].bind_device` | `true` | Bind outbound underlay sockets to the physical egress NIC |

---

## 6. Migrating from Legacy `v3` or Official `v2.x`

1. **Upgrading from Legacy `v3` (`v3.0.x`)**:
   - Remove `[policy_proxy]` sections and removed flags (`--policy-*`, `--nic-backend`, `--stealth-window-secs`, `--stealth-protocols`, `--underlay-*`, `--disable-legacy-udp-hole-punch`, `--disable-p2p-storm-throttle`).
   - Change boolean `[flags].stealth_mode = true` to string `"h3"` or `"salamander"`.
   - Replace `quic-brutal://host:port?tx_mbps=N` with `quic-hy2://host:port?tx_mbps=N`.
   - Replace scoped `--transport-priority "wan:...;lan:..."` strings with `auto`, `stealth-first`, `speed-first`, `compatibility-first`, or a simple CSV scheme list.
   - Replace `[vpn_portal_config].client_cidr` with `wireguard_private_key` + `[[vpn_portal_config.clients]]`.
   - See the exhaustive table in [`docs/v4-performance-and-migration.md`](v4-performance-and-migration.md#2-exhaustive-v3-cec4ad83---v4-migration-inventory).
2. **Upgrading from Official `v2.x` (Rolling Cutover)**:
   - Remember bare `-l 11010` in `v4` binds UDP `11014` (`quic-hy2`) only. During a rolling upgrade alongside `v2.x` nodes, start upgraded hubs with `--transport-priority compatibility-first -l 11010 -l quic-hy2://0.0.0.0:11014`, then switch back to default `auto` once all peers run `v4`.

---

## 7. Verification & Troubleshooting

### Inspection Commands

```bash
easytier-cli node
easytier-cli peer
easytier-cli route
easytier-cli connector
```

### Common Pitfalls

- **Why is UDP `11014` listening instead of `11010`?** Default `auto` (`Stealth-First`) binds only `quic-hy2://:11014` to avoid exposing cleartext `11010..11013` fingerprints. Connect with `-p quic-hy2://<IP>:11014`, or pass `--transport-priority compatibility-first` for upstream ports.
- **`hybrid-stream` peer cannot exchange data with `v4.0.0-2`?** `hybrid-stream` requires `v4.0.0-3+` on both ends. Keep default `auto` (`jitter-bbr`) for mixed `v4.0.0-2`/`v4.0.0-3` meshes.
- **How do I lock `--socks5` to localhost?** Pass `--socks5 127.0.0.1:1080` or `--socks5 socks5://user:pass@127.0.0.1:1080` (bare `--socks5 1080` binds wildcard `0.0.0.0:1080` / `[::]:1080`).
- **TOML `[file_logger]` / `[console_logger]` ignored warning?** Logging is process-wide in `v4`; configure it via CLI flags (`--console-log-level`, `--file-log-level`, `--file-log-dir`) or `ET_*_LOG_*` environment variables.
