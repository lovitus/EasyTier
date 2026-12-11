# EasyTier v4 (`lovitus/EasyTier`)

[![GitHub release](https://img.shields.io/github/v/release/lovitus/EasyTier)](https://github.com/lovitus/EasyTier/releases)
[![GitHub License](https://img.shields.io/github/license/lovitus/EasyTier)](LICENSE)
[![EasyTier Core CI](https://github.com/lovitus/EasyTier/actions/workflows/core.yml/badge.svg)](https://github.com/lovitus/EasyTier/actions/workflows/core.yml)
[![EasyTier GUI CI](https://github.com/lovitus/EasyTier/actions/workflows/gui.yml/badge.svg)](https://github.com/lovitus/EasyTier/actions/workflows/gui.yml)
[![EasyTier Test CI](https://github.com/lovitus/EasyTier/actions/workflows/test.yml/badge.svg)](https://github.com/lovitus/EasyTier/actions/workflows/test.yml)

[简体中文](README_CN.md) | [English](README.md)

> ✨ 基于官方上游 [EasyTier v2.7.1](https://github.com/EasyTier/EasyTier) 重建的 **单二进制、双栈隐蔽传输（`quic-hy2://` UDP + `tls-stealth://` TCP）、低占用、高吞吐** 去中心化异地组网方案。默认 `auto`（`StealthFallback`）兼顾隐蔽优先与旧版 `:11010`/STUN 零配置互通，原生内置 `L4Mux` 加速 `--no-tun` 与 `SOCKS5`（含 `UDP ASSOCIATE`）、纯 IPv6 支持与节点快照灾备。

📕 **[中文安装、部署与配置使用指南](docs/GUIDE_CN.md)** | 📘 **[English User Guide](docs/GUIDE.md)** | 📊 **[实测性能基准与 v3 迁移明细](docs/v4-performance-and-migration.md)** | 🗂️ **[文档导航](docs/README.md)** | 📦 **[下载发行版](https://github.com/lovitus/EasyTier/releases)**

<p align="center">
<img src="assets/config-page.png" width="300" alt="配置页面">
<img src="assets/running-page.png" width="300" alt="运行页面">
</p>

> [!NOTE]
> **文档变更提示**：旧版 `v3`（内置 Leaf / Mihomo / GOST / HEV sidecar、`[policy_proxy]`、`quic-brutal://`、`--nic-backend` 等）使用手册已**正式废弃并封存**于 [`docs/archive/v3-legacy/`](docs/archive/v3-legacy/README.md)；上游官网 `easytier.cn` 面向官方 `v2.x` 默认行为（`11010..11012` 明文优先），与 `v4.0.0-6+` 默认 `StealthFallback`（优先 `quic-hy2://:11014` 与 `tls-stealth://:11014`，并保留 `:11010` TCP/UDP 与 STUN 向后兼容）存在差异。安装配置请直接查阅 **[`docs/GUIDE_CN.md`](docs/GUIDE_CN.md)**。

---

## 版本核心差异（官方原版 `v2.7.1` vs 已废弃 `v3` vs 当前 `v4.0.0-6+`）

| 维度 | 官方原版 `v2.7.1` | 已废弃旧版 `v3`（`v3.0.16-4`） | EasyTier `v4`（`v4.0.0-6+`） |
| --- | --- | --- | --- |
| **二进制与内存占用** | 单二进制 | 5–9 个二进制 + 外挂 sidecar（负载 RSS `264–349 MiB`） | **单静态二进制**（Linux x86_64 musl 约 `7.9 MiB`；待机 `~28–31 MiB`，高负载 `~34–66 MiB`） |
| **默认监听与隐蔽传输** | 明文 `TCP/UDP 11010`、`WS/WG 11011`、`WSS/QUIC 11012` | 自定义外层封装（双重软件 AEAD 瓶颈 `~87 Mbps`） | **双栈隐蔽传输（`quic-hy2://:11014` UDP -> `400ms` Happy-Eyeballs `tls-stealth://:11014` TCP）**：真实 TLS 1.3（`h3` 与 `h2`/`http/1.1`）、确定性自动 SNI、30 天自动轮换 P-256 临时证书、RFC `404`/`GOAWAY` 主动探测伪装、可选 `--stealth-fallback-addr` 本地真站回落与 `Salamander` UDP 全包混淆 |
| **弱网加速与卸载** | 常规 TCP/UDP/KCP/QUIC | 独立 `quic-brutal://` | 默认抗乱序 **`jitter-bbr`**；可选 **`hybrid-stream`**（1–5% 丢包提速 `6.8x–26x`）与防风暴 **Brutal**（`--quic-tx-mbps`）；Linux 隧道 TCP 自动协商内核 **BBR** + 无锁 `writev` 批量下刷；内核 GSO/GRO 自动降级；1 跳直连单重硬件 AEAD |
| **`--no-tun` 与原生 `SOCKS5`** | 单线程 `smoltcp` TCP-only `SOCKS5` | 依赖 `easytier-gost` 额外进程跳数 | **原生 `L4Mux` 旁路（`<=16 KiB` 单条 TLS Record 切块，消除尾包长度指纹）+ 批处理 `smoltcp`**：局域网 `--no-tun` `SOCKS5` / `--port-forward` 达 `1.16–1.43 Gbps`，支持 RFC 1929 鉴权与 RFC 1928 `UDP ASSOCIATE`；无 `/dev/net/tun` 容器自动降级 |
| **旧版与官方原版互通** | 基线 | 线协议不兼容 | **默认 `auto`（`StealthFallback`）开箱零配置兼容**：保留 `tcp/udp :11010`、`0xdeadbeef` STUN 与打洞（同时修复 `2.6.9-*` `L4Mux` 兼容）；**`--transport-priority stealth-first`** 一键锁定仅暴露 `:11014`；**`compatibility-first`** 展开全部官方 `11010..11012` 协议 |
| **纯 IPv6 与快照灾备** | 基础 IPv6，无快照灾备 | 复杂 helper + sidecar | 实测通过零 IPv4 **纯 IPv6** 主机 + **`--state-dir`** 原子节点快照（种子节点永久宕机 + 强杀重启自动 P2P 恢复） |

---

## 快速安装

### 下载预编译包（推荐，全平台静态二进制）

直接前往 **[`lovitus/EasyTier` Releases](https://github.com/lovitus/EasyTier/releases)** 下载对应系统与架构的发行包（支持 Linux x86_64/aarch64/armv7/mips/OpenWrt、macOS、Windows、FreeBSD、Android/Magisk）。

### Linux 一键安装 / 升级脚本

```bash
# 从 lovitus/EasyTier 安装最新 v4 版本（国内环境可去掉 --no-gh-proxy 或用 --gh-proxy 指定代理）
curl -fsSL "https://raw.githubusercontent.com/lovitus/EasyTier/codex/v4-trunk/script/install.sh" \
  | sudo bash -s install --no-gh-proxy

# 保留 /opt/easytier/config 配置平滑升级二进制
curl -fsSL "https://raw.githubusercontent.com/lovitus/EasyTier/codex/v4-trunk/script/install.sh" \
  | sudo bash -s update --no-gh-proxy
```

### Windows（管理员权限 PowerShell）

```powershell
irm "https://raw.githubusercontent.com/lovitus/EasyTier/codex/v4-trunk/script/install.ps1" | iex
```

更多部署方式（手动 `systemd`、OpenWrt、Docker、无特权 LXC / Proxmox、macOS / Windows GUI 与服务注册）请查阅 **[`docs/GUIDE_CN.md`](docs/GUIDE_CN.md#2-安装与部署)**。

---

## 快速上手

### 1. 默认零维护双栈隐蔽 Mesh（`quic-hy2://` + `tls-stealth://` `:11014` 优先，同时兼容 `:11010`）

1. **节点 A**（公网主机 `203.0.113.10`，防火墙默认放行 **UDP+TCP `11014`** 与 **UDP+TCP `11010`**；若仅需纯隐蔽入口可加 `--transport-priority stealth-first` 并只放行 **UDP+TCP `11014`**）：
   ```bash
   sudo easytier-core \
     --network-name corp-mesh --network-secret strong-secret \
     -i 10.144.144.1/24 \
     --state-dir /var/lib/easytier
   ```
   默认 `auto`（`StealthFallback`）模式下，节点自动绑定 `quic-hy2://0.0.0.0:11014`（`11014/UDP`）、`tls-stealth://0.0.0.0:11014`（`11014/TCP`）、`tcp://0.0.0.0:11010` 与 `udp://0.0.0.0:11010`（开启 IPv6 时附带 `[::]`）。`v4` 节点间优先走 `quic-hy2`，若 UDP 被阻断则在 `400ms` 内通过 Happy-Eyeballs 自动无感切换至 `tls-stealth`；同时存量 `v2.x`/`v3` 节点与双内网 STUN/打洞开箱直通。

2. **节点 B**（任意客户端或异地主机；UDP 受限网络可直接改为 `-p tls-stealth://203.0.113.10:11014`）：
   ```bash
   sudo easytier-core \
     --network-name corp-mesh --network-secret strong-secret \
     -i 10.144.144.2/24 \
     -p quic-hy2://203.0.113.10:11014 \
     --state-dir /var/lib/easytier
   ```

3. **验证连接**：
   ```bash
   easytier-cli peer
   easytier-cli route
   ping -c 4 10.144.144.1
   ```

### 1b. 严格纯隐蔽锁定（`--transport-priority stealth-first`）与本地真站回落（`--stealth-fallback-addr`）

```bash
# 仅监听 11014/UDP (quic-hy2) + 11014/TCP (tls-stealth)，彻底关闭 :11010 与 0xdeadbeef STUN，
# 并可选将未通过鉴权的 tls-stealth 探测连接透明转发给本机真实 nginx/Caddy 站点：
sudo easytier-core \
  --network-name corp-mesh --network-secret strong-secret \
  -i 10.144.144.1/24 \
  --transport-priority stealth-first \
  --stealth-fallback-addr 127.0.0.1:8080 \
  --state-dir /var/lib/easytier
```

> **重要提示**：请**不要**在 `tls-stealth://` 前置终止 TLS 的七层 CDN 或 HTTP 反向代理（终止外层 TLS 会破坏 TLS 1.3 EKM 会话密钥绑定导致双向鉴权失败）；如需前置网关请使用四层 TCP SNI 透传（如 `nginx stream` `ssl_preread`）或直接使用 `--stealth-fallback-addr`。

### 2. 弱网 / 跨境加速（`hybrid-stream`）与 `Salamander` 全包混淆

```bash
# 高丢包/跨境链路推荐（需两端均为 v4.0.0-3+）：
# 启用 --quic-hy2-profile hybrid-stream；如需全包 UDP 混淆可同时启用 --stealth-mode salamander
sudo easytier-core \
  --network-name corp-mesh --network-secret strong-secret \
  -i 10.144.144.2/24 \
  -p "quic-hy2://203.0.113.10:11014?stealth=salamander&profile=hybrid-stream" \
  --stealth-mode salamander \
  --quic-hy2-profile hybrid-stream
```

### 3. 无特权容器 / 外置代理串联（`--no-tun` + `L4Mux` + `SOCKS5`）

```bash
# 无需 /dev/net/tun，内置 RFC 1929 鉴权与 RFC 1928 UDP ASSOCIATE，支持与外部 Mihomo / Clash / sing-box 串联
easytier-core \
  --network-name corp-mesh --network-secret strong-secret \
  -i 10.144.144.2/24 \
  -p quic-hy2://203.0.113.10:11014 \
  --no-tun \
  --socks5 "socks5://meshuser:meshpass@127.0.0.1:1080"
```

在外部 **Mihomo / Clash** 或 **`sing-box`** 中添加 `socks5` 出站指向 `127.0.0.1:1080`（启用 `udp: true`）即可；若同机开启外置系统 TUN，请务必遵循 [`docs/GUIDE_CN.md#44`](docs/GUIDE_CN.md#44-无特权容器--路由器---no-tun--l4mux--socks5-与外部-clash--mihomo--sing-box-串联) 中的防回环配置。

### 4. 与官方原版 `EasyTier v2.6.x / v2.7.x` 互通

`v4.0.0-6+` 默认 `auto`（`StealthFallback`）已开箱保留 `tcp://:11010`、`udp://:11010`、`0xdeadbeef` STUN 与 UDP/TCP 打洞，可直接接入存量 `v2.x`/`v3` 节点！仅当需要自动展开原版 `ws://:11011`、`wg://:11011`、`wss://:11012`、`quic://:11012`（`ETQ1`）或强制优先拨号明文协议时，才需指定 `--transport-priority compatibility-first`：

```bash
sudo easytier-core -d \
  --network-name legacy-mesh --network-secret strong-secret \
  -p tcp://203.0.113.20:11010
```

---

## 文档导航

- **[`docs/GUIDE_CN.md`](docs/GUIDE_CN.md)** / **[`docs/GUIDE.md`](docs/GUIDE.md)** — 完整安装、部署、常见场景 CLI/TOML 模板（纯 IPv6、子网代理、WireGuard 接入、`--state-dir` 灾备）、全参数表与排错手册。
- **[`docs/v4-performance-and-migration.md`](docs/v4-performance-and-migration.md)** — 实测局域网/同城/跨太平洋性能基准、30 分钟/15 分钟暴力耐久数据、`v3 -> v4` 完整参数迁移清单、官方全协议/IPv6/灾备验证记录与上游重放审计。
- **[`docs/README.md`](docs/README.md)** — 全仓库文档索引（清晰区分有效 `v4` 文档、已废弃 `v3` 归档与上游内部设计文档）。
- **[`docs/archive/v3-legacy/README.md`](docs/archive/v3-legacy/README.md)** — 已封存的旧版 `v3` 文档索引与沉淀的内核/传输经验摘要。

---

## 上游致谢与许可证

EasyTier `v4` 基于开源项目 **[EasyTier](https://github.com/EasyTier/EasyTier)** 构建，遵循 **[LGPL-3.0](LICENSE)** 开源许可证。

## 使用规范

请仅将 EasyTier 用于合法用途，并遵守适用的法律法规。使用者有责任确保其已获授权连接和管理相关网络与设备。
