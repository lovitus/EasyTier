# EasyTier v4 安装、部署与配置使用指南

[English Guide](GUIDE.md) | [中文首页](../README_CN.md) | [性能基准与 v3 迁移明细](v4-performance-and-migration.md) | [文档导航](README.md)

> [!IMPORTANT]
> 本手册适用于 **EasyTier `v4`（[`lovitus/EasyTier`](https://github.com/lovitus/EasyTier/releases)）**。
> 旧版 `v3`（内置 Leaf / Mihomo / GOST / HEV sidecar、`[policy_proxy]`、`quic-brutal://`、`--nic-backend` 等）相关手册已**正式废弃并封存**（见 [`docs/archive/v3-legacy/README.md`](archive/v3-legacy/README.md)）；上游 `easytier.cn` 官网手册描述的是原版 `v2.x` 的默认行为，与 `v4` 的默认隐蔽监听端口和参数存在重要差异，请以本文为准。

---

## 目录

1. [版本差异速览：官方原版 `v2.7.1` vs 旧版 `v3` vs 当前 `v4`](#1-版本差异速览官方原版-v271-vs-旧版-v3-vs-当前-v4)
2. [安装与部署](#2-安装与部署)
3. [快速上手：5 分钟搭建默认隐蔽 Mesh](#3-快速上手5-分钟搭建默认隐蔽-mesh)
4. [常见场景配置模板（CLI & TOML）](#4-常见场景配置模板cli--toml)
   - [4.1 零维护默认隐蔽组网（`quic-hy2://` 自动 SNI）](#41-零维护默认隐蔽组网quic-hy2-自动-sni)
   - [4.2 全包混淆 `Salamander` 与自定义 SNI / 证书](#42-全包混淆-salamander-与自定义-sni--证书)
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

EasyTier `v4` 基于官方上游 `EasyTier v2.7.1` 架构重新构建，彻底丢弃了 `v3` 中臃肿的多进程 sidecar 和难以维护的大规模魔改，保留并重写了最核心的隐蔽传输、弱网加速、低占用高吞吐和灾备能力：

| 对比维度 | 官方原版 `v2.7.1` | 已废弃旧版 `v3`（`v3.0.16-4`） | 当前 `v4`（`v4.0.0-3+`） |
| --- | --- | --- | --- |
| **二进制形态与资源占用** | 单二进制 | 5–9 个二进制（内嵌 Leaf/Mihomo/GOST/HEV，加载态 RSS `264–349 MiB`） | **单静态二进制**（Linux x86_64 musl 约 `7.9 MiB`，待机 RSS `~28–31 MiB`，高负载稳定在 `~34–66 MiB`） |
| **默认监听端口与协议（裸 `-l 11010` 或省略 `-l`）** | 展开明文特征端口：`TCP/UDP 11010`、`WS/WG 11011`、`WSS/QUIC 11012` | 展开多协议 + 自定义外层 XOR/AEAD 封装（双重加密瓶颈约 `~87 Mbps`） | **默认 `Stealth-First`**：仅绑定 `quic-hy2://0.0.0.0:11014`（IPv6 开启时附带 `[::]:11014`），屏蔽 `0xdeadbeef` STUN 与裸打洞包 |
| **抗审查与隐蔽性** | 无（原版 `ETQ1`/TCP/UDP/WG 等带明文魔数） | 自定义滚动窗口外层封装，与原版线协议不兼容 | 真实 **TLS 1.3 HTTP/3（`ALPN="h3"`）** + `network_name` 确定性**自动 SNI** + 临时 P-256 证书 + **RFC 9114 `404` 主动探测诱饵** + 可选 8 字节 **Salamander** 全包混淆（支持内核 GSO/GRO 与自动降级） |
| **弱网与拥塞控制** | 普通 TCP/UDP/KCP/QUIC 代理 | 独立 `quic-brutal://` 协议 | 内置在 `quic-hy2://`：默认抗乱序调优 BBR（`jitter-bbr`），可选 **`hybrid-stream`**（高丢包/跨境 TCP 性能提升 `6.8x–26x`）与防风暴 **Brutal**（`--quic-tx-mbps`） |
| **硬件卸载与单重加密** | 双重加密（TLS/QUIC + 内层加密） | 双重软件 AEAD 拷贝 | 1 跳直连 `Data` 包在双向密钥认证 `quic-hy2` 上自动跳过冗余内层软件 AEAD（多跳中继和控制包始终保留端到端加密） |
| **`--no-tun` 与内置 `SOCKS5`** | 仅基础 TCP `smoltcp`，单线程瓶颈明显，缺少完整 `UDP ASSOCIATE` | 依赖外部 `easytier-gost` / `hev` 进程跳转 | **原生 `L4Mux` 零双层 TCP 旁路 + 批处理 `smoltcp`**：支持 `SOCKS5` TCP `CONNECT`、RFC 1929 鉴权、RFC 1928 `UDP ASSOCIATE`（含域名与 IPv6）、`--port-forward` 与子网代理；局域网吞吐 `1.16–1.43 Gbps`，无 `/dev/net/tun` 自动降级 `--no-tun` |
| **与官方原版互通** | — | 不兼容或需要手动关闭多项开关 | 加 **`--transport-priority compatibility-first`** 即可恢复全部官方协议（`tcp`/`udp`/`ws`/`wss`/`wg`/`quic`/`faketcp`/`ring` 及 `txt://`/`srv://`），已与官方 `v2.7.1` 双向实测通过 |
| **纯 IPv6 与节点快照灾备** | 基础 IPv6 支持，无断网重启节点快照 | 复杂 helper + sidecar 状态 | 完整支持**零 IPv4 纯 IPv6** 主机（`quic-hy2://[::]:11014`、`--dhcpv6`、`SOCKS5 IPv6`）与 **`--state-dir` 节点快照**（种子节点永久宕机 + 强杀重启仍可 P2P 自恢复） |
| **已彻底废弃的功能** | — | Leaf / Mihomo / GOST / HEV 内置代理与规则订阅、`--nic-backend veth`、复杂 `wan:...;lan:...` 作用域 DSL | 全部移除；如需规则分流，请用外部 Clash / Mihomo / `sing-box` 通过标准 `--socks5` 串联 |

---

## 2. 安装与部署

### 2.1 下载预编译发行包（推荐，全平台通用）

前往本仓库的 GitHub Releases 页面下载对应架构的压缩包：

- **发布页**：[`https://github.com/lovitus/EasyTier/releases`](https://github.com/lovitus/EasyTier/releases)

| 平台 | 常见发行包文件名（以 `v4.0.0-3` 为例） | 包含内容 |
| --- | --- | --- |
| Linux x86_64 (静态 musl) | `easytier-linux-x86_64-v4.0.0-3.zip` | `easytier-core`、`easytier-cli`、`easytier-web`、`easytier-web-embed` |
| Linux ARM64 (aarch64) | `easytier-linux-aarch64-v4.0.0-3.zip` | 树莓派 / ARM 服务器 / ARM64 OpenWrt |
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
VERSION=v4.0.0-3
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
| **默认隐蔽模式（`auto` / `stealth-first`）** | **UDP `11014`**（仅此一个端口） | 裸 `-l 11010` 或省略 `-l` 时自动绑定 `quic-hy2://0.0.0.0:11014`（及 `[::]:11014`）。端口 `11010` **不会**被监听。 |
| **显式自定义端口** | 您指定的 UDP 端口（如 `-l quic-hy2://0.0.0.0:443`） | 放行对应 UDP 端口即可（用 `443/UDP` 伪装为标准 HTTP/3 流量效果极佳）。 |
| **上游兼容模式（`compatibility-first`）** | TCP/UDP `11010`、TCP/UDP `11011`、TCP/UDP `11012`、UDP `11014`（按需） | 仅在需要与官方原版 `v2.6.x / v2.7.x` 互通时启用。 |

---

## 3. 快速上手：5 分钟搭建默认隐蔽 Mesh

1. **在具有公网 IP 的节点 A（如 `203.0.113.10`，防火墙放行 UDP `11014`）启动**：

   ```bash
   sudo easytier-core \
     --network-name my-corp-mesh \
     --network-secret replace-with-strong-secret \
     -i 10.144.144.1/24 \
     --state-dir /var/lib/easytier
   ```

   > 启动后节点 A 自动在 **UDP `11014`** 上开启 `quic-hy2://` 监听，自动生成与 `my-corp-mesh` 绑定的确定性 SNI 和临时 ECDSA P-256 证书，无需准备域名或证书。

2. **在节点 B（办公室、家里或另一台 VPS）接入**：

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

   在 `easytier-cli peer` 输出中，确认 `tunnel_proto` 为 `quic-hy2`、`cost` 为 `p2p` 即表示直连隐蔽隧道已生效。

---

## 4. 常见场景配置模板（CLI & TOML）

### 4.1 零维护默认隐蔽组网（`quic-hy2://` 自动 SNI）

**公网入口节点 TOML（`/etc/easytier/hub.toml`）**：

```toml
instance_name = "hub"
ipv4 = "10.144.144.1/24"
listeners = ["quic-hy2://0.0.0.0:11014", "quic-hy2://[::]:11014"]
rpc_portal = "127.0.0.1:15888"

[network_identity]
network_name = "my-corp-mesh"
network_secret = "replace-with-strong-secret"

[flags]
transport_priority = "auto"   # 默认即为 Stealth-First
stealth_mode = "h3"           # 默认：真实 TLS 1.3 HTTP/3 + RFC 9114 404 诱饵
```

**分支/客户端节点 TOML（`/etc/easytier/edge.toml`）**：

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

> **安全说明**：`quic-hy2` 的双向鉴权基于 RFC 8446 / RFC 5705 TLS Exporter 密钥材料与 `(network_name, network_secret)`，任何未授权扫描器或主动探测只会收到标准 HTTP/3 `404 Not Found` 响应并优雅断开，不会暴露任何 EasyTier 协议特征。

---

### 4.2 全包混淆 `Salamander` 与自定义 SNI / 证书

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

**进阶用户自定义域名 SNI 与自有 PEM 证书**（例如配合自有域名与 ACME 证书部署在 `443/UDP`）：

```bash
sudo easytier-core \
  --network-name my-corp-mesh --network-secret replace-with-strong-secret \
  -i 10.144.144.1/24 \
  -l quic-hy2://0.0.0.0:443 \
  --stealth-sni edge.example.com \
  --stealth-cert-path /etc/ssl/edge.example.com/fullchain.pem \
  --stealth-key-path /etc/ssl/edge.example.com/privkey.pem
```

> `--stealth-cert-path` 与 `--stealth-key-path` 必须成对提供；若留空则自动生成临时 ECDSA P-256 证书。

---

### 4.3 弱网 / 跨境 / 高抖动链路调优（`--quic-hy2-profile` 与 Brutal）

`v4` 提供可选的 `--quic-hy2-profile`（环境变量 `ET_QUIC_HY2_PROFILE`、TOML `[flags].quic_hy2_profile` 或 URL 参数 `?profile=`）：

| 档位 | 适用场景 | 与 `v4.0.0-2` 线协议兼容 |
| --- | --- | --- |
| `auto` / `jitter-bbr`（**默认**） | 绝大多数 LAN / 普通 WAN / 轻微抖动链路（抗乱序 `packet_threshold=64` + 1200..PMTU 探测） | 完全兼容 |
| **`hybrid-stream`**（**弱网/跨境强推**） | 跨境高丢包（1%–5%）或高延迟链路：TCP 流量分片走 `8` 条可靠 QUIC 单向流，UDP/FEC 保持 `DATAGRAM` 无队头阻塞，实测高丢包吞吐提升 `6.8x–26x` | **需要两端均为 `v4.0.0-3+`** |
| `jitter-brutal` + `--quic-tx-mbps N` | 运营商定向 QOS/限速场景：启用防风暴 Hysteria2 Brutal 定速拥塞控制（受对端 `--quic-rx-mbps` 上限与 `0.5x` 连续丢包退让保护） | 完全兼容 |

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

   > **提示**：`--socks5` 支持三种格式：纯端口（`--socks5 1080`，监听 `0.0.0.0:1080` 或纯 IPv6 `[::]:1080`）、`地址:端口`（`--socks5 127.0.0.1:1080` / `[::1]:1080`）、以及带账密的完整 URL（`--socks5 socks5://user:pass@127.0.0.1:1080`）。TOML 中使用顶层字段 `socks5_proxy = "socks5://user:pass@127.0.0.1:1080"`。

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

若网络中仍有官方原版节点或公共共享节点，启用 `--transport-priority compatibility-first` 即可恢复原版多协议监听展开（`tcp://:11010`、`udp://:11010`、`ws://:11011`、`wss://:11012`、`wg://:11011`、`quic://:11012`）、`0xdeadbeef` STUN 与 NAT 打洞：

```bash
# 连接官方共享节点或原版自建节点
sudo easytier-core -d \
  --network-name legacy-mesh --network-secret strong-secret \
  --transport-priority compatibility-first \
  -p tcp://203.0.113.20:11010

# 作为双模网关同时服务 v4 隐蔽节点与官方原版节点
sudo easytier-core \
  --network-name mixed-mesh --network-secret strong-secret \
  -i 10.144.144.1/24 \
  --transport-priority "quic-hy2,quic,tcp,udp" \
  -l 11010 -l quic-hy2://0.0.0.0:11014
```

> 支持的全部官方协议均已与官方 `v2.7.1` 完成双向实机验证：`tcp`、`udp`、`ws`、`wss`、`wg`、`quic`、`faketcp`、`ring`，以及 DNS 服务发现 `txt://` / `srv://`。

---

### 4.6 双栈 IPv6 与纯 IPv6（无 IPv4）主机组网

EasyTier `v4` 完整支持双栈以及**彻底无 IPv4 地址和路由的纯 IPv6 主机**：

```bash
# 节点 A（纯 IPv6 VPS 2001:db8:1::10）：裸 -l 11010 会自动在 IPv4 不可用时无缝回落并绑定 quic-hy2://[::]:11014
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

> **纯 IPv6 边界说明**：在 `--no-tun` 模式下，通过可靠隧道（`quic-hy2` / `tcp` / `ws` / `wss` / `quic`）走 IPv6 `SOCKS5` TCP & `UDP ASSOCIATE` 由 `L4Mux` 完整支持；若底层仅使用非可靠隧道（`udp://[::]` / `wg://[::]`），IPv6 数据面请使用内核 TUN 模式（`smoltcp` 用户态栈仅支持 IPv4）。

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

- **灾备效果**：即使初始 `-p` 指向的种子/中继节点永久宕机，且本机遭遇断电或 `SIGKILL` 强杀，重启后节点仍会自动读取快照中的其他直连 Peer 地址（完整保留 `?stealth=salamander`、`?profile=` 及 IPv6 地址）重新拉起 Mesh。
- **隐蔽防降级**：在默认 `auto` / `stealth-first` 模式下，快照恢复同样严格过滤未伪装的明文协议（如 `tcp://`/`udp://`），不会被快照中的旧地址降级。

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
| `--transport-priority` | `ET_TRANSPORT_PRIORITY` | `[flags].transport_priority` | `""`（等价 `auto`） | 传输优先级：`auto`（默认隐蔽优先）、`stealth-first`、`speed-first`、`compatibility-first`（官方兼容）、或逗号协议列表（如 `quic-hy2,tcp,udp`） |
| `--stealth-mode` | `ET_STEALTH_MODE` | `[flags].stealth_mode` | `""`（等价 `h3`） | `quic-hy2` 伪装模式：`h3`（TLS 1.3 HTTP/3 + 404 诱饵）或 `salamander`（8 字节 BLAKE2b 全包混淆） |
| `--stealth-sni` | `ET_STEALTH_SNI` | `[flags].stealth_sni` | `""`（自动 SNI） | 可选手动 SNI；留空则按 `network_name` 自动生成确定性 SNI（URL `?sni=` 优先级更高） |
| `--stealth-cert-path` / `--stealth-key-path` | `ET_STEALTH_CERT_PATH` / `ET_STEALTH_KEY_PATH` | `[flags].stealth_cert_path` / `stealth_key_path` | `""`（自动临时证书） | 可选自定义 PEM 证书链与私钥（需成对配置） |
| `--quic-hy2-profile` | `ET_QUIC_HY2_PROFILE` | `[flags].quic_hy2_profile` | `""`（`auto` -> `jitter-bbr`） | `quic-hy2` 调优档位：`auto`、`jitter-bbr`、`hybrid-stream`、`jitter-brutal`、`jitter-cubic`、`jitter-bbr-fixed-mtu`、`baseline`（也可通过 URL `?profile=` 设置） |
| `--quic-tx-mbps` | `ET_QUIC_TX_MBPS` | `[flags].quic_tx_mbps` | `0`（调优 BBR） | `0` 用 BBR；`>0` 启用防风暴 Brutal 发送速率目标（Mbps） |
| `--quic-rx-mbps` | `ET_QUIC_RX_MBPS` | `[flags].quic_rx_mbps` | `0`（不限） | 握手时通告给对端的最大接收速率上限（Mbps），约束对端 Brutal 发送 |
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
   - 将旧版 `--transport-priority "wan:quic-hy2,tcp;lan:udp,tcp"` 简化为 `--transport-priority auto`（或 `stealth-first` / `speed-first` / `compatibility-first` / `quic-hy2,tcp,udp`）。
   - 若旧版使用 `[vpn_portal_config]` 的 `client_cidr`，请迁移为 `wireguard_private_key` + `[[vpn_portal_config.clients]]`。
   - 完整逐字段迁移表请查阅 [`docs/v4-performance-and-migration.md`](v4-performance-and-migration.md#2-exhaustive-v3-cec4ad83---v4-migration-inventory)。
2. **从官方原版 `v2.x` 升级时的端口变化**：
   - 官方原版不传 `-l` 或传 `-l 11010` 时默认监听 `11010/11011/11012`；`v4` 默认仅监听 **`11014/UDP`（`quic-hy2`）**。
   - 灰度升级集群期间，可先在先升级的 `v4` 节点上加 `--transport-priority compatibility-first -l 11010 -l quic-hy2://0.0.0.0:11014`，待全集群升级完毕后再切回默认 `auto` 隐蔽模式。

---

## 7. 状态检查与常见问题排查

### 常用观测命令

```bash
easytier-cli node          # 查看本机虚拟 IP、监听地址、版本与 NAT 类型
easytier-cli peer          # 查看所有对端、延迟、丢包、tunnel_proto（应为 quic-hy2）与 cost（p2p/relay）
easytier-cli route         # 查看路由表、子网代理（proxy_cidrs）与版本
easytier-cli connector     # 查看主动连接器状态与连接失败原因
```

### 常见问题 FAQ

- **Q1：节点 A 用 `-l 11010` 启动，为什么 `ss -ulnp` 看不到 `11010` 端口，只看到 `11014`？**
  - 这是 `v4` 默认 `Stealth-First`（`auto`）策略的预期行为：自动避开带有明文协议特征的 `11010..11013`，仅绑定 `quic-hy2://:11014`。客户端应连 `-p quic-hy2://<IP>:11014`；如需兼容原版端口，请加 `--transport-priority compatibility-first`。
- **Q2：开启 `--quic-hy2-profile hybrid-stream` 后，与旧版 `v4.0.0-2` 节点连不上或无流量？**
  - `hybrid-stream` 使用了 `v4.0.0-3+` 引入的 `0x54` 分片单向流协议，**必须两端同时升级至 `v4.0.0-3+`**。混合版本集群请保持默认 `auto`（`jitter-bbr`），它与 `v4.0.0-2` 100% 线协议兼容。
- **Q3：为什么 `--socks5 1080` 可以被外部访问，如何限制仅本机使用？**
  - 传入纯端口 `--socks5 1080` 会绑定 `0.0.0.0:1080`（纯 IPv6 主机为 `[::]:1080`）。若仅给本机 Clash / Mihomo / `sing-box` 使用，请明确指定回环地址并建议加账密：`--socks5 socks5://user:pass@127.0.0.1:1080`。
- **Q4：启用了外置 Clash / Mihomo / `sing-box` 的系统 TUN 后，EasyTier 频繁断线或延迟飙升？**
  - 这是外层 UDP 流量被外置代理 TUN 拦截形成回环导致的。请按 [4.4 节防回环规则](#44-无特权容器--路由器---no-tun--l4mux--socks5-与外部-clash--mihomo--sing-box-串联) 排除 `easytier-core` 进程/UID 或配置 `--socket-mark`。
- **Q5：日志配置写在 TOML 的 `[file_logger]` / `[console_logger]` 里为什么提示被忽略？**
  - 在 `v4`（上游 `easytier-core`）中，日志订阅器是进程级全局初始化的，请改用 CLI 参数（`--console-log-level info`、`--file-log-level info --file-log-dir /var/log/easytier`）或环境变量 `ET_CONSOLE_LOG_LEVEL` / `ET_FILE_LOG_LEVEL`。
