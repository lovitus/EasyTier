# EasyTier v4 安装、部署与配置使用指南

[English Guide](GUIDE.md) | [中文首页](../README_CN.md) | [性能基准与 v3 迁移明细](v4-performance-and-migration.md) | [文档导航](README.md)

> [!IMPORTANT]
> 本手册适用于 **EasyTier `v4`（`v4.0.0-6+`，[`lovitus/EasyTier`](https://github.com/lovitus/EasyTier/releases)）**。
> 旧版 `v3`（内置 Leaf / Mihomo / GOST / HEV sidecar、`[policy_proxy]`、`quic-brutal://`、`--nic-backend` 等）相关手册已**正式废弃并封存**（见 [`docs/archive/v3-legacy/README.md`](archive/v3-legacy/README.md)）；上游 `easytier.cn` 官网手册描述的是原版 `v2.x` 的默认行为，与 `v4` 的双栈隐蔽传输策略（默认 `auto` / `StealthFallback` 优先 `quic-hy2://:11014` UDP + `tls-stealth://:11014` TCP，并保留 `:11010` TCP/UDP 与 STUN 向后兼容）存在重要差异，请以本文为准。

---

## 目录

1. [版本差异速览：官方原版 `v2.7.1` vs 旧版 `v3` vs 当前 `v4`](#1-版本差异速览官方原版-v271-vs-旧版-v3-vs-当前-v4)
2. [安装与部署](#2-安装与部署)
3. [快速上手：5 分钟搭建默认双栈隐蔽 Mesh](#3-快速上手5-分钟搭建默认双栈隐蔽-mesh)
4. [常见场景配置模板（CLI & TOML）](#4-常见场景配置模板cli--toml)
   - [4.1 零维护双栈隐蔽组网（`quic-hy2://` + `tls-stealth://` 自动 SNI 与 `stealth-first` 纯隐蔽锁定）](#41-零维护双栈隐蔽组网quic-hy2--tls-stealth-自动-sni-与-stealth-first-纯隐蔽锁定)
   - [4.2 全包混淆 `Salamander`、自定义 SNI / 证书与 `--stealth-fallback-addr` 本地真站回落](#42-全包混淆-salamander自定义-sni--证书与---stealth-fallback-addr-本地真站回落)
   - [4.3 弱网 / 跨境 / 高抖动链路调优（`--quic-hy2-profile` 与 Brutal）](#43-弱网--跨境--高抖动链路调优--quic-hy2-profile-与-brutal)
   - [4.4 无特权容器 / 路由器 `--no-tun` + `L4Mux` + `SOCKS5` 与外部 Clash / Mihomo / `sing-box` 串联](#44-无特权容器--路由器---no-tun--l4mux--socks5-与外部-clash--mihomo--sing-box-串联)
   - [4.5 与官方原版 `EasyTier v2.6.x / v2.7.x` 100% 互通](#45-与官方原版-easytier-v26x--v27x-100-互通)
   - [4.6 双栈 IPv6 与纯 IPv6（无 IPv4）主机组网](#46-双栈-ipv6-与纯-ipv6无-ipv4主机组网)
   - [4.7 节点快照与灾难自恢复（`--state-dir`）](#47-节点快照与灾难自恢复---state-dir)
   - [4.8 子网代理、端口转发与 WireGuard 接入](#48-子网代理端口转发与-wireguard-接入)
5. [`v4` 核心参数与 TOML / 环境变量完整对照](#5-v4-核心参数与-toml--环境变量完整对照)
6. [从旧版 `v3` 或官方原版迁移时的注意事项](#6-从旧版-v3-或官方原版迁移时的注意事项)
7. [状态检查与常见问题排查](#7-状态检查与常见问题排查)

---

## 1. 版本差异速览：官方原版 `v2.7.1` vs 旧版 `v3` vs 当前 `v4`

EasyTier `v4` 基于官方上游 `EasyTier v2.7.1` 架构重新构建，彻底丢弃了 `v3` 中臃肿的多进程 sidecar 和难以维护的大规模魔改，提供双栈真实 TLS 1.3 隐蔽传输（`quic-hy2://` UDP + `tls-stealth://` TCP）、开箱向后兼容的 `StealthFallback` 默认策略、弱网加速、低占用高吞吐和灾备能力：

| 对比维度 | 官方原版 `v2.7.1` | 已废弃旧版 `v3`（`v3.0.16-4`） | 当前 `v4`（`v4.0.0-6+`） |
| --- | --- | --- | --- |
| **二进制形态与资源占用** | 单二进制 | 5–9 个二进制（内嵌 Leaf/Mihomo/GOST/HEV，加载态 RSS `264–349 MiB`） | **单静态二进制**（Linux x86_64 musl 约 `7.9 MiB`，待机 RSS `~28–31 MiB`，高负载稳定在 `~34–66 MiB`） |
| **默认监听端口与协议（裸 `-l 11010` 或省略 `-l`）** | 展开明文特征端口：`TCP/UDP 11010`、`WS/WG 11011`、`WSS/QUIC 11012` | 展开多协议 + 自定义外层 XOR/AEAD 封装（双重加密瓶颈约 `~87 Mbps`） | **默认 `auto`（`StealthFallback`）**：仅绑定 4 项干净监听 `quic-hy2://0.0.0.0:11014`（`11014/UDP`）、`tls-stealth://0.0.0.0:11014`（`11014/TCP`）、`tcp://0.0.0.0:11010`、`udp://0.0.0.0:11010`（IPv6 开启时附带 `[::]`），并保留 `0xdeadbeef` STUN 与打洞；传 **`--transport-priority stealth-first`** 则严格锁定仅绑定 `:11014` UDP+TCP |
| **抗审查与隐蔽性** | 无（原版 `ETQ1`/TCP/UDP/WG 等带明文魔数） | 自定义滚动窗口外层封装，与原版线协议不兼容 | **双栈真实 TLS 1.3**：`quic-hy2`（`ALPN="h3"`，RFC 9114 `404` 伪装，可选 8 字节 **Salamander** GSO/GRO 全包混淆）+ `tls-stealth`（`ALPN="h2","http/1.1"`，RFC 9113/9110 `GOAWAY`/`404` 伪装，单条 TLS Record `<=16 KiB` `L4Mux` 切块，可选 **`--stealth-fallback-addr`** 本地真站回落）+ 确定性**自动 SNI** 与 30 天自动轮换 P-256 临时证书 |
| **弱网与拥塞控制** | 普通 TCP/UDP/KCP/QUIC 代理 | 独立 `quic-brutal://` 协议 | `quic-hy2://` 默认抗乱序 BBR（`jitter-bbr`），可选 **`hybrid-stream`**（高丢包/跨境 TCP 提速 `6.8x–26x`）与防风暴 **Brutal**（`--quic-tx-mbps`）；UDP 被阻断时 `400ms` Happy-Eyeballs 无感切至 `tls-stealth://`（Linux 隧道自动协商内核 **BBR** + 无锁 `writev`） |
| **硬件卸载与单重加密** | 双重加密（TLS/QUIC + 内层加密） | 双重软件 AEAD 拷贝 | 1 跳直连 `Data`、`L4MuxTcp`、`L4MuxUdp` 包在双向密钥认证 `quic-hy2` 或 `tls-stealth` 上自动跳过冗余内层软件 AEAD（多跳中继和控制包始终保留端到端加密） |
| **`--no-tun` 与内置 `SOCKS5`** | 仅基础 TCP `smoltcp`，单线程瓶颈明显，缺少完整 `UDP ASSOCIATE` | 依赖外部 `easytier-gost` / `hev` 进程跳转 | **原生 `L4Mux` 零双层 TCP 旁路 + 批处理 `smoltcp`**：支持 `SOCKS5` TCP `CONNECT`、RFC 1929 鉴权、RFC 1928 `UDP ASSOCIATE`（含域名与 IPv6）、`--port-forward` 与子网代理；局域网吞吐 `1.16–1.43 Gbps`，无 `/dev/net/tun` 自动降级 `--no-tun` |
| **旧版与官方原版互通** | — | 不兼容或需要手动关闭多项开关 | **默认 `auto`（`StealthFallback`）开箱零配置兼容 `tcp/udp :11010` 与 STUN**（同时修复 `2.6.9-*` `L4Mux` 兼容）；加 **`--transport-priority compatibility-first`** 可展开全部官方 `11010..11012` 协议（`ws`/`wss`/`wg`/`quic`） |
| **纯 IPv6 与节点快照灾备** | 基础 IPv6 支持，无断网重启节点快照 | 复杂 helper + sidecar 状态 | 完整支持**零 IPv4 纯 IPv6** 主机（`quic-hy2://[::]:11014`、`--dhcpv6`、`SOCKS5 IPv6`）与 **`--state-dir` 节点快照**（种子节点永久宕机 + 强杀重启仍可 P2P 自恢复） |
| **已彻底废弃的功能** | — | Leaf / Mihomo / GOST / HEV 内置代理与规则订阅、`--nic-backend veth`、复杂 `wan:...;lan:...` 作用域 DSL | 全部移除；如需规则分流，请用外部 Clash / Mihomo / `sing-box` 通过标准 `--socks5` 串联 |

---

## 2. 安装与部署

### 2.1 下载预编译发行包（推荐，全平台通用）

前往本仓库的 GitHub Releases 页面下载对应架构的压缩包：

- **发布页**：[`https://github.com/lovitus/EasyTier/releases`](https://github.com/lovitus/EasyTier/releases)

| 平台 | 常见发行包文件名（以 `v4.0.0-6` 为例） | 包含内容 |
| --- | --- | --- |
| Linux x86_64 (静态 musl) | `easytier-linux-x86_64-v4.0.0-6.zip` | `easytier-core`、`easytier-cli`、`easytier-web`、`easytier-web-embed` |
| Linux ARM64 (aarch64) | `easytier-linux-aarch64-v4.0.0-6.zip` | 树莓派 / ARM 服务器 / ARM64 OpenWrt |
| Linux ARMv7 / MIPS / MIPSEL | `easytier-linux-armv7hf-*.zip` / `easytier-linux-mipsel-*.zip` 等 | 嵌入式路由器 / OpenWrt |
| macOS (Apple Silicon / Intel) | `easytier-macos-aarch64-*.zip` / `easytier-macos-x86_64-*.zip` + `.dmg` | CLI 二进制 + 桌面 GUI |
| Windows (x64 / ARM64) | `easytier-windows-x86_64-*.zip` / `.msi` / `.exe` | CLI（含 `wintun.dll`）+ 桌面 GUI |
| Android | `app-arm64-release.apk` / `Easytier-Magisk-*.zip` | Android 客户端 / Magisk 模块 |
| FreeBSD | `easytier-freebsd-13.2-x86_64-*.zip` | FreeBSD CLI |

### 2.2 Linux 快速安装（一键脚本或手动 + `systemd`）

#### 方式 A：使用一键安装脚本（默认从 `lovitus/EasyTier` 拉取最新版）

```bash
# 直接从 GitHub 安装（国内主机可省略 --no-gh-proxy 或使用 --gh-proxy 指定代理）
curl -fsSL "https://raw.githubusercontent.com/lovitus/EasyTier/codex/v4-trunk/script/install.sh" \
  | sudo bash -s install --no-gh-proxy

# 后续升级（保留 /opt/easytier/config 下的现有配置）
curl -fsSL "https://raw.githubusercontent.com/lovitus/EasyTier/codex/v4-trunk/script/install.sh" \
  | sudo bash -s update --no-gh-proxy
```

> 安装完成后请编辑 `/opt/easytier/config/default.conf` 修改 `network_name`、`network_secret` 和 `[[peer]]`，再执行 `sudo systemctl restart easytier@default`。

#### 方式 B：手动解压并注册 `systemd` 服务（生产环境推荐）

```bash
VERSION=v4.0.0-6
ARCH=x86_64   # 按需替换为 aarch64 / armv7hf / mipsel 等

curl -fL "https://github.com/lovitus/EasyTier/releases/download/${VERSION}/easytier-linux-${ARCH}-${VERSION}.zip" \
  -o /tmp/easytier.zip
sudo mkdir -p /opt/easytier /etc/easytier /var/lib/easytier
sudo unzip -o /tmp/easytier.zip -d /tmp/easytier-extract
sudo install -m 0755 /tmp/easytier-extract/easytier-linux-${ARCH}/easytier-core /usr/local/bin/easytier-core
sudo install -m 0755 /tmp/easytier-extract/easytier-linux-${ARCH}/easytier-cli /usr/local/bin/easytier-cli
rm -rf /tmp/easytier.zip /tmp/easytier-extract

easytier-core --version
```

创建 `/etc/systemd/system/easytier@.service`：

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

启用并启动：

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now easytier@mesh
sudo systemctl status easytier@mesh
```

### 2.3 OpenWrt 路由器部署

OpenWrt 建议使用对应架构的静态二进制（`x86_64`、`aarch64`、`armv7hf`、`mipsel` 等），放入 `/usr/bin/` 或 `/opt/easytier/`，通过 `/etc/init.d/easytier`（procd）启动：

- 如果路由器已经启用了外置代理（如 OpenClash / Mihomo / `sing-box` 的 TUN 模式），**强烈建议**在 EasyTier 侧使用 `--no-tun --socks5 127.0.0.1:1080` 并配置 `--bind-device true` 或 `--socket-mark`，避免与外置代理的 TUN 默认路由形成环路（详见 [4.4 节](#44-无特权容器--路由器---no-tun--l4mux--socks5-与外部-clash--mihomo--sing-box-串联)）。
- 路由器内存/闪存紧张时，静态二进制 `easytier-core` 约 `7.9 MiB`（无需任何 sidecar），运行时仅占用约 `30–40 MiB` 内存。

### 2.4 Windows 与 macOS 部署

- **Windows（管理员 PowerShell）**：
  ```powershell
  irm "https://raw.githubusercontent.com/lovitus/EasyTier/codex/v4-trunk/script/install.ps1" | iex
  ```
  或直接从 [Releases](https://github.com/lovitus/EasyTier/releases) 下载 `easytier-windows-x86_64-*.zip`（保留压缩包中的 `wintun.dll` 与 `easytier-core.exe` 在同一目录）或桌面 `.msi`/`.exe` 安装包。
  注册系统服务可执行：`easytier-cli service install -- -c C:\EasyTier\mesh.toml`（需管理员权限）。
- **macOS**：
  从 [Releases](https://github.com/lovitus/EasyTier/releases) 下载 `easytier-macos-aarch64-*.zip`（Apple Silicon）或 `easytier-macos-x86_64-*.zip`（Intel），或直接安装桌面 `.dmg`。若通过命令行启用内核 TUN，需使用 `sudo easytier-core ...`；若使用 `--no-tun --socks5 127.0.0.1:1080`，普通用户权限即可运行。

### 2.5 Docker 与无特权 LXC / Proxmox 容器部署

- **标准内核 TUN 容器**（需挂载 `/dev/net/tun` 和 `NET_ADMIN`）：
  ```bash
  docker run -d --name easytier-v4 --restart unless-stopped \
    --network host --cap-add NET_ADMIN --device /dev/net/tun:/dev/net/tun \
    -v /etc/easytier:/etc/easytier:ro -v /var/lib/easytier:/var/lib/easytier \
    debian:bookworm-slim \
    /etc/easytier/easytier-core -c /etc/easytier/mesh.toml --state-dir /var/lib/easytier
  ```
- **无特权 LXC / Docker 容器（无 `/dev/net/tun`、无 `CAP_NET_ADMIN`）**：
  EasyTier `v4` 会在检测到 `/dev/net/tun` 不可用（`EPERM` / `ENOENT` / `ENODEV` / `EOPNOTSUPP`）时**自动降级为 `--no-tun`**，不会像旧版那样直接崩溃退出；也推荐直接显式加上 `--no-tun --socks5 127.0.0.1:1080` 或 `--port-forward`，借助 `v4` 的 **`L4Mux`** 旁路获得接近甚至超过内核 TUN 的高吞吐与极低内存占用。

### 2.6 防火墙放行说明

| 工作模式 | 默认需放行端口 | 说明 |
| --- | --- | --- |
| **默认隐蔽兼容模式（`auto` / `stealth-fallback`）** | **UDP + TCP `11014`** 与 **UDP + TCP `11010`** | 裸 `-l 11010` 或省略 `-l` 时自动绑定 `quic-hy2://0.0.0.0:11014`（`11014/UDP`）、`tls-stealth://0.0.0.0:11014`（`11014/TCP`）、`tcp://0.0.0.0:11010` 与 `udp://0.0.0.0:11010`（及 `[::]`）。优先建立 `quic-hy2` -> `400ms` Happy-Eyeballs `tls-stealth` 隐蔽连接，同时保留 `:11010`、STUN 与打洞向后兼容。 |
| **严格纯隐蔽锁定（`--transport-priority stealth-first`）** | **UDP + TCP `11014`**（仅此端口对） | 仅绑定 `quic-hy2://0.0.0.0:11014` 与 `tls-stealth://0.0.0.0:11014`（及 `[::]:11014`），彻底关闭 `:11010`、`0xdeadbeef` STUN 响应与明文打洞。 |
| **显式自定义端口（如 `443`）** | 您指定的 UDP/TCP 端口（如 `-l quic-hy2://0.0.0.0:443 -l tls-stealth://0.0.0.0:443`） | 使用 `443/UDP+TCP` 可完美混入标准 HTTPS（`h3` + `h2`/`http/1.1`）流量；`tls-stealth` 还可配合 `--stealth-fallback-addr 127.0.0.1:8080` 回落到本机真实 Web 站点。 |
| **全协议上游兼容模式（`--transport-priority compatibility-first`）** | TCP/UDP `11010`、`11011`、`11012` 及 UDP/TCP `11014` | 额外展开 `ws`/`wg`（`11011`）与 `wss`/`quic`（`11012`）并以原版协议优先拨号。 |

---

## 3. 快速上手：5 分钟搭建默认双栈隐蔽 Mesh

1. **在具有公网 IP 的节点 A（如 `203.0.113.10`，防火墙默认放行 UDP+TCP `11014` 与 UDP+TCP `11010`）启动**：

   ```bash
   sudo easytier-core \
     --network-name my-corp-mesh \
     --network-secret replace-with-strong-secret \
     -i 10.144.144.1/24 \
     --state-dir /var/lib/easytier
   ```

   > 启动后节点 A 自动在 **UDP `11014`**（`quic-hy2://`）与 **TCP `11014`**（`tls-stealth://`）开启双栈隐蔽监听（自动派生 `my-corp-mesh` 绑定的确定性 SNI 与临时 ECDSA P-256 证书，无需域名或证书），并同时保留 **TCP/UDP `11010`** 供旧版节点和 NAT 打洞兼容。*(若公网节点无需兼容旧版 `:11010`，追加 `--transport-priority stealth-first` 即可严格锁定仅监听 `:11014` UDP+TCP。)*

2. **在节点 B（办公室、家里或另一台 VPS；若所处网络封禁 UDP 可直接填 `-p tls-stealth://203.0.113.10:11014`）接入**：

   ```bash
   sudo easytier-core \
     --network-name my-corp-mesh \
     --network-secret replace-with-strong-secret \
     -i 10.144.144.2/24 \
     -p quic-hy2://203.0.113.10:11014 \
     --state-dir /var/lib/easytier
   ```

3. **验证连通性与隧道协议**：

   ```bash
   easytier-cli peer
   easytier-cli route
   ping -c 4 10.144.144.1
   ```

   在 `easytier-cli peer` 输出中，确认 `tunnel_proto` 为 `quic-hy2`（UDP 阻断环境为 `tls-stealth`）、`cost` 为 `p2p` 即表示直连隐蔽隧道已生效。

---

## 4. 常见场景配置模板（CLI & TOML）

### 4.1 零维护双栈隐蔽组网（`quic-hy2://` + `tls-stealth://` 自动 SNI 与 `stealth-first` 纯隐蔽锁定）

**默认 `auto`（`StealthFallback`）公网入口节点 TOML（`/etc/easytier/hub.toml`，隐蔽优先 + 旧版 `:11010`/STUN 兼容）**：

```toml
instance_name = "hub"
ipv4 = "10.144.144.1/24"
listeners = [
    "quic-hy2://0.0.0.0:11014",
    "tls-stealth://0.0.0.0:11014",
    "tcp://0.0.0.0:11010",
    "udp://0.0.0.0:11010",
]
rpc_portal = "127.0.0.1:15888"

[network_identity]
network_name = "my-corp-mesh"
network_secret = "replace-with-strong-secret"

[flags]
transport_priority = "auto"   # 默认 StealthFallback：quic-hy2 -> 400ms tls-stealth -> tcp/udp :11010
stealth_mode = "h3"           # 默认：真实 TLS 1.3 HTTP/3 + RFC 9114 404 伪装
```

**严格纯隐蔽锁定入口节点 TOML（`--transport-priority stealth-first`，仅暴露 `11014/UDP+TCP`）**：

```toml
instance_name = "stealth-hub"
ipv4 = "10.144.144.1/24"
listeners = [
    "quic-hy2://0.0.0.0:11014",
    "tls-stealth://0.0.0.0:11014",
]
rpc_portal = "127.0.0.1:15888"

[network_identity]
network_name = "my-corp-mesh"
network_secret = "replace-with-strong-secret"

[flags]
transport_priority = "stealth-first"
stealth_mode = "h3"
# 可选：将未通过鉴权的 tls-stealth 探测流量透明转发给本机真实 Web 服务（如 nginx / Caddy）：
# stealth_fallback_addr = "127.0.0.1:8080"
```

**分支/客户端节点 TOML（`/etc/easytier/edge.toml`）**：

```toml
instance_name = "edge"
ipv4 = "10.144.144.2/24"
listeners = [
    "quic-hy2://0.0.0.0:11014",
    "tls-stealth://0.0.0.0:11014",
    "tcp://0.0.0.0:11010",
    "udp://0.0.0.0:11010",
]
rpc_portal = "127.0.0.1:15888"

[[peer]]
uri = "quic-hy2://203.0.113.10:11014"

[[peer]]
uri = "tls-stealth://203.0.113.10:11014"

[network_identity]
network_name = "my-corp-mesh"
network_secret = "replace-with-strong-secret"

[flags]
transport_priority = "auto"
```

> **安全说明**：`quic-hy2` 与 `tls-stealth` 的双向鉴权均基于 RFC 8446 / RFC 5705 TLS Exporter 密钥材料与 `(network_name, network_secret)`。任何未授权扫描器或主动探测只会收到合规的 HTTP/3 `404`（`quic-hy2`）或 RFC 9113 HTTP/2 `SETTINGS`+`GOAWAY`/`404`、RFC 9110 HTTP/1.1 `400`/`404`/`408` 伪装响应（`tls-stealth`，配置 `stealth_fallback_addr` 时则呈现真实网站），零 EasyTier 协议字节泄漏。

---

### 4.2 全包混淆 `Salamander`、自定义 SNI / 证书与 `--stealth-fallback-addr` 本地真站回落

当所处网络对 QUIC 报文头或 TLS 握手存在严格阻断时，开启 **Salamander**（8 字节随机盐 + BLAKE2b-256 全包混淆，保留内核 GSO/GRO 硬件卸载，吞吐开销仅约 `2.3%`）：

```bash
# 服务端（节点 A）
sudo easytier-core \
  --network-name my-corp-mesh --network-secret replace-with-strong-secret \
  -i 10.144.144.1/24 \
  -l "quic-hy2://0.0.0.0:11014?stealth=salamander" \
  --stealth-mode salamander

# 客户端（节点 B）
sudo easytier-core \
  --network-name my-corp-mesh --network-secret replace-with-strong-secret \
  -i 10.144.144.2/24 \
  -p "quic-hy2://203.0.113.10:11014?stealth=salamander" \
  --stealth-mode salamander
```

> **注意**：`h3` 与 `salamander` 必须两端一致（也可在同一节点分别监听不同端口同时提供两种入口）。

**进阶用户自定义域名 SNI、自有 PEM 证书与 Trojan 式本地真站回落（`443/UDP+TCP`）**：

```bash
sudo easytier-core \
  --network-name my-corp-mesh --network-secret replace-with-strong-secret \
  -i 10.144.144.1/24 \
  -l quic-hy2://0.0.0.0:443 \
  -l "tls-stealth://0.0.0.0:443?alpn=h2,http/1.1&fallback=127.0.0.1:8080" \
  --transport-priority stealth-first \
  --stealth-sni edge.example.com \
  --stealth-cert-path /etc/ssl/edge.example.com/fullchain.pem \
  --stealth-key-path /etc/ssl/edge.example.com/privkey.pem \
  --stealth-fallback-addr 127.0.0.1:8080
```

> - `--stealth-cert-path` 与 `--stealth-key-path` 必须成对提供，支持 ACME 续签后按磁盘 `mtime` 自动热加载；留空时自动生成每 30 天后台轮换的临时 ECDSA P-256 证书。
> - 配置 `--stealth-fallback-addr <host:port>`（或监听 URL 参数 `?fallback=<host:port>`）后，通过合法鉴权的节点直接进入 `1x` AEAD 高速隧道，而浏览器、爬虫或错误密钥的主动探测连接会将已读首包与解密后的 TLS 流双向透明转发给本机真实 `nginx` / Caddy 站点（如 `127.0.0.1:8080`），实现 100% 真实网站指纹。
> - **七层 CDN / 反向代理限制说明**：请**不要**在 `tls-stealth://` 前置终止 TLS 的七层 CDN 或 HTTP 反向代理（如普通 `nginx proxy_pass` / Cloudflare 橙云）。因为终止外层 TLS 会导致两侧 TLS 1.3 EKM（`easytier-tls-stealth-v1`）主密钥不一致且无法透传握手后 `ETS\x01` 二进制鉴权帧。若需与多域名共用 `443/TCP`，请使用**四层 TCP SNI 透传**（如 `nginx stream` `ssl_preread`），或由 `tls-stealth` 直接监听 `:443` 并通过 `--stealth-fallback-addr` 转发给本机 Web 服务。

---

### 4.3 弱网 / 跨境 / 高抖动链路调优（`--quic-hy2-profile` 与 Brutal）

`v4` 提供可选的 `--quic-hy2-profile`（环境变量 `ET_QUIC_HY2_PROFILE`、TOML `[flags].quic_hy2_profile` 或 URL 参数 `?profile=`）：

| 档位 | 适用场景 | 与 `v4.0.0-2` 线协议兼容 |
| --- | --- | --- |
| `auto` / `jitter-bbr`（**默认**） | 绝大多数 LAN / 普通 WAN / 轻微抖动链路（抗乱序 `packet_threshold=6` + `1200..PMTU` 探测 + `L4MuxTcp` 快速重传） | 完全兼容 |
| **`hybrid-stream`**（**弱网/跨境强推**） | 跨境高丢包（1%–20%+）或高延迟链路：TCP 流量分片走 `16` 条可靠 QUIC 单向流并启用 RFC 9002 快速重传（`packet_threshold=6` + 立即 gap-ACK），UDP/FEC 保持 `DATAGRAM` 无队头阻塞，实测高丢包吞吐提升 `6.8x–26x` | **需要两端均为 `v4.0.0-3+`** |
| `jitter-brutal` + `--quic-tx-mbps N` | 运营商定向 QOS/限速场景：启用防风暴 Hysteria2 Brutal 定速拥塞控制（仅在当前有实际发包流量的活跃连接间分摊，不受空闲驻留邻居拖累，受对端 `--quic-rx-mbps` 上限与 `0.5x` 连续丢包退让保护；配置 `--quic-accept-peer-rx-mbps > 0` 时亦允许对端 `--quic-rx-mbps` 动态触发下行 Brutal） | 完全兼容 |

> **宿主机系统参数提示（Linux 公网 Hub / 出口节点）**：由于 EasyTier 直接走物理网卡与内核 GSO/GRO 卸载（`quic-hy2` 请求 `8 MiB` UDP 收发缓冲并按 `4M -> 2M -> 1M -> 512K -> 256K` 阶梯降级，其余场景默认 `2 MiB`），且 L3 TUN 模式下内层 TCP 经过宿主机内核协议栈，建议在 Linux 节点开启内核 BBR 与 `16 MiB` UDP 缓冲区（`sysctl -w net.core.default_qdisc=fq net.ipv4.tcp_congestion_control=bbr net.core.rmem_max=16777216 net.core.wmem_max=16777216`）。EasyTier 启动时会按 `2 MiB` UDP 缓冲下限检测一次系统网络参数，若发现内核未启用 `bbr` 或 UDP 缓冲上限不足，会在日志中输出一次调优或升级内核提示。

**跨境高丢包链路推荐示例（两端均为 `v4.0.0-3+`）**：

```bash
# 服务端
sudo easytier-core \
  --network-name xborder-mesh --network-secret replace-with-strong-secret \
  -i 10.144.144.1/24 \
  -l "quic-hy2://0.0.0.0:11014?profile=hybrid-stream" \
  --quic-hy2-profile hybrid-stream \
  --quic-rx-mbps 200

# 客户端（若需 Brutal 加速可附加 --quic-tx-mbps 100；一般建议先用默认 BBR + hybrid-stream）
sudo easytier-core \
  --network-name xborder-mesh --network-secret replace-with-strong-secret \
  -i 10.144.144.2/24 \
  -p "quic-hy2://203.0.113.10:11014?profile=hybrid-stream" \
  --quic-hy2-profile hybrid-stream
```

---

### 4.4 无特权容器 / 路由器 `--no-tun` + `L4Mux` + `SOCKS5` 与外部 Clash / Mihomo / `sing-box` 串联

`v4` 内置单二进制高性能 `SOCKS5`（支持 `CONNECT`、RFC 1929 账密鉴权和 RFC 1928 `UDP ASSOCIATE`），并在两端均支持 `L4Mux`（`v4.0.0-3+` 自动协商）时绕过 `smoltcp` 双层 TCP 栈，实现 `1.2–1.4 Gbps` 局域网吞吐与跨太平洋高并发稳定传输。

1. **远端出口节点（如海外 VPS `203.0.113.10`，启用 `--enable-exit-node` 或子网代理，甚至可不建 TUN）**：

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

2. **本地节点 / 路由器 / LXC 容器（暴露带鉴权的本地 `SOCKS5` 入口）**：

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

   > **提示**：`--socks5`（以及 GUI「高级设置 → SOCKS5 服务器」输入框）均支持三种格式：纯端口（`1080`，监听 `0.0.0.0:1080` 或纯 IPv6 `[::]:1080`）、`地址:端口`（`127.0.0.1:1080` / `[::1]:1080`）、以及带账密的完整 URL（`socks5://user:pass@127.0.0.1:1080`）。TOML 中使用顶层字段 `socks5_proxy = "socks5://user:pass@127.0.0.1:1080"`，且在 GUI 表单与 TOML 编辑间往返保留绑定地址和账密。

3. **外部 Mihomo / Clash 或 `sing-box` 串联配置示例**：

   - **Mihomo / Clash YAML 片段**：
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
   - **`sing-box` JSON outbound 片段**：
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
   > **外置 TUN 防回环必读**：如果同机上的 Mihomo / `sing-box` 开启了全局系统 TUN 接管默认路由，**务必**执行以下任一防回环措施，防止 EasyTier 外层 `quic-hy2` UDP 流量被吸回外置 TUN 造成死循环：
   > 1. 在 Mihomo / `sing-box` 的 TUN 规则中排除 `easytier-core` 进程名或专用运行 UID；
   > 2. 在 Linux 上为 EasyTier 指定 `--socket-mark <fwmark>`（匹配路由策略表的直连 mark）并保持 `--bind-device true`；
   > 3. 将公网对端 IP / 端口加入外置代理的 `DIRECT` 规则。

---

### 4.5 与官方原版 `EasyTier v2.6.x / v2.7.x` 100% 互通

在 `v4.0.0-6+` 默认 `auto`（`StealthFallback`）模式下，节点已自动监听 `tcp://:11010` 与 `udp://:11010` 并保持 `0xdeadbeef` STUN 和 UDP/TCP 打洞开启，**无需额外参数即可与存量 `v2.x` / `v3` 节点零配置互通**。仅当需要自动展开原版 `ws://:11011`、`wg://:11011`、`wss://:11012`、`quic://:11012`（`ETQ1`）或以原版协议优先拨号时，才需启用 `--transport-priority compatibility-first`：

```bash
# 连接官方共享节点或原版自建节点（默认 auto 即可直通）
sudo easytier-core -d \
  --network-name legacy-mesh --network-secret strong-secret \
  -p tcp://203.0.113.20:11010

# 全协议上游兼容网关（展开 tcp/udp 11010、ws/wg 11011、wss/quic 11012 + 隐蔽 11014）
sudo easytier-core \
  --network-name mixed-mesh --network-secret strong-secret \
  -i 10.144.144.1/24 \
  --transport-priority compatibility-first \
  -l 11010
```

> 支持的全部官方协议均已与官方 `v2.7.1` 完成双向实机验证：`tcp`、`udp`、`ws`、`wss`、`wg`、`quic`、`faketcp`、`ring` 及 DNS 服务发现 `txt://` / `srv://`，同时已对 `2.6.4..2.6.10`（如 `2.6.9-*`）及 `3.0.x` 旧版节点的 Tag-12 `L4Mux` 标志位冲突做自动识别与兼容保护。

---

### 4.6 双栈 IPv6 与纯 IPv6（无 IPv4）主机组网

EasyTier `v4` 完整支持双栈以及**彻底无 IPv4 地址和路由的纯 IPv6 主机**：

```bash
# 节点 A（纯 IPv6 VPS 2001:db8:1::10）：裸 -l 11010 会自动在 IPv4 不可用时无缝回落并绑定 [::]:11014 与 [::]:11010
sudo easytier-core \
  --network-name ipv6-mesh --network-secret strong-secret \
  --ipv6 fd00:144::1/64 \
  --dhcpv6 fd00:144::/64 \
  -l 11010

# 节点 B（纯 IPv6 客户端，可配合 --no-tun 与 IPv6 SOCKS5）
easytier-core \
  --network-name ipv6-mesh --network-secret strong-secret \
  --ipv6 fd00:144::2/64 \
  -p "quic-hy2://[2001:db8:1::10]:11014?stealth=salamander" \
  --no-tun \
  --socks5 "[::1]:1080"
```

> **纯 IPv6 边界说明**：在 `--no-tun` 模式下，通过可靠隧道（`quic-hy2` / `tls-stealth` / `tcp` / `ws` / `wss` / `quic`）走 IPv6 `SOCKS5` TCP & `UDP ASSOCIATE` 由 `L4Mux` 完整支持；若底层仅使用非可靠隧道（`udp://[::]` / `wg://[::]`），IPv6 数据面请使用内核 TUN 模式（`smoltcp` 用户态栈仅支持 IPv4）。

---

### 4.7 节点快照与灾难自恢复（`--state-dir`）

通过 `--state-dir <目录>`（环境变量 `ET_STATE_DIR`），`easytier-core` 会在运行期间每 30 秒（5 秒防抖）及正常退出时原子持久化 `<state_dir>/bootstrap_peers_<instance_name>.json`：

```bash
sudo easytier-core \
  --network-name prod-mesh --network-secret strong-secret \
  -i 10.144.144.2/24 \
  -p quic-hy2://203.0.113.10:11014 \
  --state-dir /var/lib/easytier
```

- **灾备效果**：即使初始 `-p` 指向的种子/中继节点永久宕机，且本机遭遇断电或 `SIGKILL` 强杀，重启后节点仍会自动读取快照中的其他直连 Peer 地址（完整保留 `?stealth=salamander`、`?profile=`、`?alpn=` 及 IPv6 地址）重新拉起 Mesh。
- **隐蔽防降级**：当显式开启 `--transport-priority stealth-first` 时，快照恢复同样严格过滤未伪装的明文协议（如 `tcp://`/`udp://`），不会被快照中的旧地址降级。

---

### 4.8 子网代理、端口转发与 WireGuard 接入

- **子网代理（`-n`）**：把节点 B 所在内网 `192.168.10.0/24` 共享给整个 Mesh：
  ```bash
  sudo easytier-core -i 10.144.144.2/24 \
    --network-name my-corp-mesh --network-secret strong-secret \
    -p quic-hy2://203.0.113.10:11014 \
    -n 192.168.10.0/24
  ```
- **端口转发（`--port-forward`，支持 `--no-tun` + `L4Mux` 加速）**：
  ```bash
  easytier-core --no-tun -i 10.144.144.2/24 \
    --network-name my-corp-mesh --network-secret strong-secret \
    -p quic-hy2://203.0.113.10:11014 \
    --port-forward tcp://127.0.0.1:8080/10.144.144.1:80 \
    --port-forward udp://127.0.0.1:5353/10.144.144.1:53
  ```
- **WireGuard 客户端接入（手机 / iOS / 外部 WG 客户端）**：
  ```bash
  sudo easytier-core -i 10.144.144.1/24 \
    --network-name my-corp-mesh --network-secret strong-secret \
    --vpn-portal wg://0.0.0.0:11013 \
    --vpn-portal-private-key "$(wg genkey)" \
    --vpn-portal-client phone=10.144.144.50

  # 导出客户端配置（将输出中的通配 Endpoint 替换为本机公网 IP/域名即可导入）
  easytier-cli vpn-portal
  ```

---

## 5. `v4` 核心参数与 TOML / 环境变量完整对照

| CLI 参数 | 环境变量 | TOML 字段 | 默认值 | 说明 |
| --- | --- | --- | --- | --- |
| `--transport-priority` | `ET_TRANSPORT_PRIORITY` | `[flags].transport_priority` | `""`（`auto` -> `StealthFallback`） | 传输优先级：`auto` / `stealth-fallback`（默认：4 监听 `:11014` 双隐蔽优先 + `:11010` TCP/UDP 与 STUN 向后兼容）、`stealth-first`（严格仅 `:11014`，屏蔽 `:11010` 与 STUN）、`speed-first`、`compatibility-first`（官方全协议兼容）、或逗号协议列表（如 `quic-hy2,tls-stealth,tcp,udp`） |
| `--stealth-mode` | `ET_STEALTH_MODE` | `[flags].stealth_mode` | `""`（等价 `h3`） | `quic-hy2` 伪装模式：`h3`（TLS 1.3 HTTP/3 + 404 诱饵）或 `salamander`（8 字节 BLAKE2b 全包混淆） |
| `--stealth-sni` | `ET_STEALTH_SNI` | `[flags].stealth_sni` | `""`（自动 SNI） | 可选 `quic-hy2` 与 `tls-stealth` 手动 SNI；留空则按 `network_name` 自动生成确定性 SNI（URL `?sni=` 优先级更高） |
| `--stealth-cert-path` / `--stealth-key-path` | `ET_STEALTH_CERT_PATH` / `ET_STEALTH_KEY_PATH` | `[flags].stealth_cert_path` / `stealth_key_path` | `""`（自动临时证书） | 可选自定义 PEM 证书链与私钥（需成对配置，支持磁盘 `mtime` 自动热加载；默认临时证书每 30 天自动轮换） |
| `--stealth-fallback-addr` | `ET_STEALTH_FALLBACK_ADDR` | `[flags].stealth_fallback_addr` | `""`（内置 RFC 伪装） | 可选 `<host:port>`（如 `127.0.0.1:8080`，或监听 URL `?fallback=<host:port>`），将未通过鉴权的 `tls-stealth` 探测流量透明双向转发至本机真实 Web 服务 |
| `--quic-hy2-profile` | `ET_QUIC_HY2_PROFILE` | `[flags].quic_hy2_profile` | `""`（`auto` -> `jitter-bbr`） | `quic-hy2` 调优档位：`auto`、`jitter-bbr`、`hybrid-stream`、`jitter-brutal`、`jitter-cubic`、`jitter-bbr-fixed-mtu`、`baseline`（也可通过 URL `?profile=` 设置） |
| `--quic-tx-mbps` | `ET_QUIC_TX_MBPS` | `[flags].quic_tx_mbps` | `0`（调优 BBR） | `0` 用 BBR；`>0` 启用防风暴 Brutal 发送速率目标（Mbps） |
| `--quic-rx-mbps` | `ET_QUIC_RX_MBPS` | `[flags].quic_rx_mbps` | `0`（不限） | 握手时通告给对端的最大接收速率上限（Mbps），约束对端 Brutal 发送（并在对端启用 `--quic-accept-peer-rx-mbps` 时触发其下行 Brutal） |
| `--quic-accept-peer-rx-mbps` | `ET_QUIC_ACCEPT_PEER_RX_MBPS` | `[flags].quic_accept_peer_rx_mbps` | `0`（禁用） | 本地允许对端 `--quic-rx-mbps` 将己方 `Hy2Bbr` 下行动态切换为 Brutal 的上限（Mbps），默认 `0` 禁用（支持 `?accept_peer_rx_mbps=`） |
| `--socks5` | `ET_SOCKS5` | `socks5_proxy`（顶层） | 无 | 内置 `SOCKS5` 监听：`1080`、`127.0.0.1:1080`、`[::1]:1080` 或 `socks5://user:pass@127.0.0.1:1080`（含 `UDP ASSOCIATE`） |
| `--no-tun` | `ET_NO_TUN` | `[flags].no_tun` | `false` | 无 TUN 模式（容器无 `/dev/net/tun` 时自动降级开启）；与 `L4Mux` 协同提供高速 `SOCKS5` / `--port-forward` / 子网代理 |
| `--state-dir` | `ET_STATE_DIR` | （CLI/Env） | 无 | 持久化 `bootstrap_peers_<instance>.json` 快照目录，用于种子节点宕机灾备 |
| `--ipv6` / `--dhcpv6` | `ET_IPV6` / `ET_DHCPV6` | `ipv6` / `dhcpv6`（顶层） | 无 | 虚拟网 IPv6 地址与 DHCPv6 网段配置 |
| `--socket-mark` | `ET_SOCKET_MARK` | `[flags].socket_mark` | 无 | Linux 外层底层 Socket `SO_MARK`（fwmark），用于策略路由与外置 TUN 防回环 |
| `--bind-device` | `ET_BIND_DEVICE` | `[flags].bind_device` | `true` | 将底层出站 Socket 绑定到物理出口网卡，避免被虚拟网卡默认路由自捕获 |

---

## 6. 从旧版 `v3` 或官方原版迁移时的注意事项

1. **删除所有已废弃的 `v3` 配置项**：
   - 从 TOML 中删除 `[policy_proxy]` 整段以及 `[flags]` 下的 `stealth_window_secs`、`stealth_protocols`、`disable_legacy_udp_hole_punch`、`underlay_candidate_guard`、`underlay_exclude_cidrs`、`disable_p2p_storm_throttle`。
   - 从启动命令/systemd 单元中删除 `--policy-*`、`--nic-backend`、`--stealth-window-secs`、`--stealth-protocols`、`--underlay-*`、`--disable-p2p-storm-throttle`。
   - 将 `[flags].stealth_mode = true`（旧版布尔值）改为字符串 `stealth_mode = "h3"` 或 `"salamander"`。
   - 将 `quic-brutal://host:port?tx_mbps=100` 替换为 `quic-hy2://host:port?tx_mbps=100`（或配合 `--quic-tx-mbps 100`）。
   - 将旧版 `--transport-priority "wan:quic-hy2,tcp;lan:udp,tcp"` 简化为 `--transport-priority auto`（默认 `StealthFallback`）、`stealth-first`（仅 `:11014` 严格锁定）、`stealth-fallback`、`speed-first`、`compatibility-first` 或 `quic-hy2,tls-stealth,tcp,udp`。
   - 若旧版使用 `[vpn_portal_config]` 的 `client_cidr`，请迁移为 `wireguard_private_key` + `[[vpn_portal_config.clients]]`。
   - 完整逐字段迁移表请查阅 [`docs/v4-performance-and-migration.md`](v4-performance-and-migration.md#2-exhaustive-v3-cec4ad83---v4-migration-inventory)。
2. **从旧版 `v3` / 官方原版 `v2.x` 分批灰度升级（推荐“先公网 Hub、后内网边缘”）**：
   - `v4.0.0-6+` 默认 `auto`（`StealthFallback`）在不传 `-l` 或传 `-l 11010` 时，自动监听 **`11014/UDP`（`quic-hy2`）+ `11014/TCP`（`tls-stealth`）**，同时保留 **`11010/TCP+UDP`、`0xdeadbeef` STUN 与打洞**。建议**优先升级公网中继 / 种子 Hub 节点**：已升级的 `v4` 节点间会自动优先建立 `:11014` 隐蔽隧道，而尚未升级的旧版 `v3`（含开启了旧版 `Stealth-v1` 的节点）与官方 `v2.x` 节点会自动回退并在 `:11010` 上与 `v4` Hub 保持互通（仅当存量节点依赖 `11011/11012` 上的 `ws`/`wg`/`wss`/`quic` 时才需临时加 `--transport-priority compatibility-first`）。待全集群升级为 `v4` 后，可按需加上 `--transport-priority stealth-first` 关闭 `:11010`。
   - **Linux 内核 TUN 大网段（如 `/16`）混合组网注意 `rp_filter`**：在开启了严格反向路径校验（`net.ipv4.conf.*.rp_filter=1`）的 Linux 内核 TUN 节点上，与旧版节点混合组网时建议**不要额外开启 `--enable-kcp-proxy` / `--enable-quic-proxy`**（保持 `v4` 默认直通转发或内置 `L4Mux`），避免代理回包路径不对称被内核 `rp_filter=1` 丢弃（或对虚拟网卡设置 `rp_filter=2` 宽松模式）。
3. **混合集群过渡期（存量 `v3` 节点并存）的日志降噪配置（`RUST_LOG`）**：
   - **为什么默认裸跑不刷屏，而 `systemd` / 文件日志会刷屏？** 不传 `--console-log-level` 与 `--file-log-level` 且未设置 `RUST_LOG` 时，EasyTier 默认仅向控制台输出 `CORE=info` 并关闭文件日志，不会打印底层模块告警；但生产环境（如 `systemd` 服务或运维脚本）一旦配置了 `--console-log-level info` / `warn`（`ET_CONSOLE_LOG_LEVEL`）或 `--file-log-level info` / `warn`（`ET_FILE_LOG_LEVEL`），会放开所有模块的 `warn`（及 `info`）日志。在存量旧版 `v3` 隐蔽节点尚未全部升级前，旧版节点发往 `:11010/UDP` 的 32 字节旧式握手探测包会持续触发 `WARN easytier_core::socket::udp::layer: udp syn packet payload len not match payload_len=32`，造成 `journald` 或滚动日志文件高频写入。
   - **推荐配置（注意 `RUST_LOG` 会完整接管已启用输出端的过滤规则）**：设置环境变量 **`RUST_LOG=<基础级别>,easytier_core::socket::udp::layer=error`**——例如期望全局 `info` 时填 `info,easytier_core::socket::udp::layer=error`，若服务原本运行在 `--console-log-level warn` 则填 `warn,easytier_core::socket::udp::layer=error`。非空的 `RUST_LOG` 会**直接替换**（而非叠加在）所有已开启日志端（非 `off` 的控制台 `journald` 与文件日志）的默认级别上；若漏写开头的 `<基础级别>` 则其他模块默认会变为 `off`，若 `warn` 节点误填 `info,...` 则会把全局日志抬高到 `info`。（注意：内置 `RUST_LOG` 解析器仅支持逗号分隔的 `<level>` 与 `<模块前缀>=<level>`，不支持 `[span]` / `{field}` 括号语法。）
   - **`systemd` 服务单元（或 `EnvironmentFile`）配置示例**：
     ```ini
     [Service]
     # 若服务使用 --console-log-level warn，请将下方开头的 info 改为 warn
     Environment="RUST_LOG=info,easytier_core::socket::udp::layer=error"
     ExecStart=/usr/local/bin/easytier-core -i 10.144.144.1/24 --network-name my-corp-mesh --network-secret strong-secret -l 11010 --console-log-level info
     ```
   - **Shell / 启动脚本配置示例**：
     ```bash
     export RUST_LOG="info,easytier_core::socket::udp::layer=error" # warn 级别节点请改为 warn,easytier_core::socket::udp::layer=error
     sudo -E easytier-core -i 10.144.144.1/24 \
       --network-name my-corp-mesh --network-secret strong-secret \
       -l 11010 --console-log-level info --file-log-level info --file-log-dir /var/log/easytier
     ```

---

## 7. 状态检查与常见问题排查

### 常用观测命令

```bash
easytier-cli node          # 查看本机虚拟 IP、监听地址、版本与 NAT 类型
easytier-cli peer          # 查看所有对端、延迟、丢包、tunnel_proto（quic-hy2 / tls-stealth）与 cost（p2p/relay）
easytier-cli route         # 查看路由表、子网代理（proxy_cidrs）与版本
easytier-cli connector     # 查看主动连接器状态与连接失败原因
```

### 常见问题 FAQ

- **Q1：默认启动为什么同时监听了 `11014`（UDP+TCP）和 `11010`（UDP+TCP）？如何彻底隐藏 `11010`？**
  - `v4.0.0-6+` 默认 `auto` 采用 `StealthFallback` 策略：优先通过 `11014/UDP`（`quic-hy2`）与 `11014/TCP`（`tls-stealth`）建立隐蔽连接，同时保留 `11010/TCP+UDP` 与 STUN 以便混合集群和双内网打洞零配置工作。若需彻底隐藏 `11010` 并屏蔽 `0xdeadbeef` STUN，只需加 `--transport-priority stealth-first`（若使用 TOML/GUI 显式配置了 `listeners`，同时只保留 `:11014` 项即可）。
- **Q2：可以把 `tls-stealth://` 放在 Cloudflare 或 `nginx` 七层 HTTP 反向代理后面吗？**
  - **不可以。** 七层 CDN / HTTP 反向代理会终止外层 TLS 并重新建立后端连接，导致客户端与服务端计算的 TLS 1.3 EKM（`easytier-tls-stealth-v1`）会话主密钥不一致，且无法透传握手后的 `ETS\x01` 二进制鉴权帧。请改用**四层 TCP SNI 透传**（如 `nginx stream` `ssl_preread`），或让 `tls-stealth` 直接监听 `443/TCP` 并用 `--stealth-fallback-addr 127.0.0.1:8080` 将普通网页访问回落给本机 `nginx` / Caddy。
- **Q3：开启 `--quic-hy2-profile hybrid-stream` 后，与旧版 `v4.0.0-2` 节点连不上或无流量？**
  - `hybrid-stream` 使用了 `v4.0.0-3+` 引入的 `0x54` 分片单向流协议，**必须两端同时升级至 `v4.0.0-3+`**。混合版本集群请保持默认 `auto`（`jitter-bbr`），它与 `v4.0.0-2` 100% 线协议兼容。
- **Q4：为什么 `--socks5 1080` 可以被外部访问，如何限制仅本机使用？**
  - 传入纯端口 `--socks5 1080` 会绑定 `0.0.0.0:1080`（纯 IPv6 主机为 `[::]:1080`）。若仅给本机 Clash / Mihomo / `sing-box` 使用，请明确指定回环地址并建议加账密：`--socks5 socks5://user:pass@127.0.0.1:1080`。
- **Q5：启用了外置 Clash / Mihomo / `sing-box` 的系统 TUN 后，EasyTier 频繁断线或延迟飙升？**
  - 这是外层流量被外置代理 TUN 拦截形成回环导致的。请按 [4.4 节防回环规则](#44-无特权容器--路由器---no-tun--l4mux--socks5-与外部-clash--mihomo--sing-box-串联) 排除 `easytier-core` 进程/UID 或配置 `--socket-mark`。
- **Q6：日志配置写在 TOML 的 `[file_logger]` / `[console_logger]` 里为什么提示被忽略？以及与旧版 `v3` 混跑时如何屏蔽 `udp syn packet payload len not match payload_len=32` 刷屏？**
  - 在 `v4`（上游 `easytier-core`）中，日志订阅器是进程级全局初始化的，请改用 CLI 参数（`--console-log-level info`、`--file-log-level info --file-log-dir /var/log/easytier`）或环境变量 `ET_CONSOLE_LOG_LEVEL` / `ET_FILE_LOG_LEVEL`。
  - 默认不传 `--console-log-level` / `--file-log-level` 且未设 `RUST_LOG` 时仅输出 `CORE=info`；当显式开启 `--console-log-level <info|warn>` 或 `--file-log-level <info|warn>` 且网格中仍有未升级的旧版 `v3` 节点向 `:11010/UDP` 发送 32 字节探测包时，可在 `systemd` 或启动脚本中设置 `RUST_LOG=<基础级别>,easytier_core::socket::udp::layer=error`（例如 `info` 节点设 `info,easytier_core::socket::udp::layer=error`，`warn` 节点设 `warn,easytier_core::socket::udp::layer=error`；由于非空 `RUST_LOG` 会完整替换 `--console-log-level` / `--file-log-level` 的默认级别，开头务必写明目标基础级别，且切勿使用 `[...]` / `{...}` span 过滤语法，详见 [第 6 节第 3 条](#6-从旧版-v3-或官方原版迁移时的注意事项)）。
