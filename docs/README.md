# EasyTier v4 Documentation Index / 文档导航

Welcome to the documentation hub for **EasyTier v4 (`lovitus/EasyTier`, `v4.0.0-6+`)** — a single-binary, dual-stealth (`quic-hy2://` UDP + `tls-stealth://` TCP with default `StealthFallback` zero-config interop), high-throughput (`L4Mux` + `SOCKS5`), low-footprint edition built on upstream `EasyTier v2.7.1`.

欢迎查阅 **EasyTier v4 (`lovitus/EasyTier`, `v4.0.0-6+`)** 文档中心。本版本基于上游 `EasyTier v2.7.1` 重建，主打单二进制部署、双栈隐蔽传输（`quic-hy2://` UDP + `tls-stealth://` TCP，默认 `auto` 隐蔽优先且向后兼容 `:11010` 与 STUN 打洞）、高性能 `--no-tun`（`L4Mux` + 原生 `SOCKS5`）以及 100% 上游协议互通。

---

## 1. Active `v4` User & Engineering Guides / 当前有效文档（推荐阅读）

| Document / 文档 | Audience / 适用人群 | Summary / 内容摘要 |
| --- | --- | --- |
| [**README_CN.md**](../README_CN.md) · [**README.md**](../README.md) | All users / 所有用户 | Project overview, `v2.7.1` vs `v3` vs `v4` highlights, installation shortcuts, and quick start. / 项目介绍、三方版本差异、快速安装与入门示例。 |
| [**docs/GUIDE_CN.md**](GUIDE_CN.md) · [**docs/GUIDE.md**](GUIDE.md) | Operators & users / 部署与运维用户 | **Primary `v4` User Manual**: differences vs upstream & `v3`, platform installation (Linux / OpenWrt / macOS / Windows / Docker / LXC / Android), scenario recipes (`quic-hy2` + `tls-stealth`, `stealth-first` lockdown, `--stealth-fallback-addr` real-site splice, `salamander`, weak-network profiles, `--no-tun` + `SOCKS5` + Mihomo/`sing-box`, `compatibility-first`, IPv6-only, `--state-dir` DR), full CLI/TOML reference, and troubleshooting. |
| [**docs/v4-performance-and-migration.md**](v4-performance-and-migration.md) | Engineers & upgraders / 工程与升级用户 | Full `v3 -> v4` flag/TOML/proto migration matrix, `v4.0.0-6` dual-stealth & `StealthFallback` architecture notes, measured R1–R5 LAN/WAN/Cross-Pacific benchmarks & violent soak evidence, official protocol & IPv6-only & DR verification ledger, 3-way comparison, and upstream replay guide. |
| [**AGENTS.md**](../AGENTS.md) · [**.github/CI.zh-CN.md**](../.github/CI.zh-CN.md) · [**.github/CI.md**](../.github/CI.md) | Contributors / 开发者 | `v4` architecture invariants, proto tag reservation (`180..189` with `180..188` assigned, `l4_mux = 12`, `PacketType 22..23`), and two-stage GitHub Actions CI rules. |

---

## 2. Deprecated & Superseded Manuals / 已废弃或已替代的旧文档

> [!WARNING]
> **Do NOT follow legacy `v3` sidecar guides or unadjusted upstream `v2.x` default-port manuals when deploying EasyTier `v4`.**
> 部署 EasyTier `v4` 时，请**不要**照搬已废弃的旧版 `v3` 手册，也请注意上游 `easytier.cn` 文档中的默认监听端口与 `v4` 存在差异。

- **Retired `v3` (`v3.0.16-legacy`) Manuals & Sidecar Guides — DEPRECATED / ARCHIVED**:
  - Embedded `easytier-leaf-worker`, `easytier-mihomo`, `easytier-gost`, `easytier-hev-socks-egress`, `[policy_proxy]`, `quic-brutal://`, `--nic-backend`, `--stealth-window-secs`, and `--stealth-protocols` are **permanently removed** in `v4`.
  - Historical archive index & distilled kernel/transport lessons live at [**docs/archive/v3-legacy/README.md**](archive/v3-legacy/README.md) and [**docs/archive/v3-legacy/lessons-learned-digest.md**](archive/v3-legacy/lessons-learned-digest.md).
- **Upstream `easytier.cn` (`v2.x`) Documentation — SUPERSEDED FOR `v4` DEFAULTS**:
  - Upstream documentation assumes bare `-l 11010` opens all unmasked schemes (`TCP/UDP 11010`, `WS/WG 11011`, `WSS/QUIC 11012`) and prioritizes `tcp://:11010`.
  - In `v4.0.0-6+`, default `auto` (`StealthFallback`) expands bare `-l 11010` to the 4 clean listeners `quic-hy2://0.0.0.0:11014` (`11014/UDP`), `tls-stealth://0.0.0.0:11014` (`11014/TCP`), `tcp://0.0.0.0:11010`, and `udp://0.0.0.0:11010` (prioritizing `quic-hy2` -> `400ms` Happy-Eyeballs `tls-stealth` while keeping `:11010` + STUN/hole-punching backward-compatible). Pass `--transport-priority stealth-first` for strict `:11014`-only stealth lockdown, or `--transport-priority compatibility-first` for full upstream `11010..11012` multi-scheme expansion (details in [GUIDE_CN.md](GUIDE_CN.md) / [GUIDE.md](GUIDE.md)).

---

## 3. Upstream Component Technical Notes (Carried from `EasyTier v2.7.1`)

These upstream reference documents describe portable core subsystems inherited unchanged from `EasyTier v2.7.1` and remain valid technical references for their respective features:

- [core-architecture.md](core-architecture.md) — Portable WASI-compatible `easytier-core` architecture
- [credential-peers.md](credential-peers.md) — Inspecting managed/issued credential peers via `easytier-cli`
- [magic-dns-records.md](magic-dns-records.md) — Static MagicDNS `[dns]` records in TOML
- [socket-protection.md](socket-protection.md) — Host VPN-bypass socket protection model
- [udp-fec-design.md](udp-fec-design.md) — Optional sliding-window UDP FEC (`--enable-udp-fec`)
- [android-management-storage.md](android-management-storage.md) & [ohos-downstream-builds.md](ohos-downstream-builds.md) — Mobile/HarmonyOS packaging notes
- *Upstream historical design/validation snapshots (`v2.6.x`–`v2.7.1`)*: `central-network-e2e.md`, `data-plane-runtime-plan.md`, `easytier-web-managed-config-sync-plan.md`, `kcp-control-reliability-design-2026-09-14.md`, `kcp-control-reliability-validation-2026-09-14.md`, `quic-proxy-memory-benchmark-2026-07-27.md`, `tcp-proxy-flow-key-validation-2026-09-13.md`, `tcp-proxy-half-close-validation-2026-09-14.md`, and `easytier/docs/*.md`.
