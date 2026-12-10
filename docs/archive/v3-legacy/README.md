# Archived `v3` (`v3.0.16-legacy`) Documentation Index

> [!WARNING]
> **HISTORICAL ARCHIVE (`v3.0.16-legacy` / Pre-`v4`)**: The documents indexed here belong to the frozen legacy branch `origin/codex/archive/v3.0.16-legacy` (`cec4ad83af9da50c5e8c04ceb82914abf6aea047`) and the `origin/codex/archive/research-2026-10-02/*` experiment branches. EasyTier `v4.0.0+` runs on the upstream-aligned `easytier-core` + `quic-hy2` single-binary architecture and permanently removes embedded Leaf/Mihomo/GOST/HEV sidecars and legacy `Stealth v1`. For current `v4` setup, migration, and benchmarks, read [`docs/GUIDE_CN.md`](../../GUIDE_CN.md) / [`docs/GUIDE.md`](../../GUIDE.md) and [`docs/v4-performance-and-migration.md`](../../v4-performance-and-migration.md).

---

## 1. Why Legacy `v3` Files Are Sealed Outside `v4` Trunk

1. **Architectural Retirement**: Over 140 legacy markdown reports, candidate manifests (`v2.6.9..v3.0.16-4`), and helper scripts targeted subsystems removed in `v4` (`easytier-policy`, `easytier-socks-egress`, `third_party/netstack-smoltcp`, `mihomo.rs`, `gost.rs`, and outer-wrapper `stealth.rs`).
2. **Invalidated Benchmark Baselines**: `v3` throughput numbers reflected pre-`easytier-core` packet paths, double software AEAD copies (`~87 Mbps` under legacy `stealth + secure`), `212 KiB` default OS UDP buffers, and multi-process sidecar overhead (`264–349 MiB` RSS). None of those bottlenecks apply to `v4` (`2 MiB` UDP buffers, `quinn-udp` GSO/GRO, 1-hop TLS 1.3 AEAD skip, `28–35 MiB` RSS).
3. **Strict Redaction Hygiene**: Raw `v3` operational notes remain preserved solely in immutable Git archive history rather than the active `v4` tree so the `v4` trunk contains zero legacy LAN/mesh addresses.

---

## 2. Distilled Engineering Lessons Preserved in `v4`

All reusable kernel networking, congestion control, anti-DPI, and external-TUN loop-prevention lessons from the `v3` cycle have been sanitized and consolidated into:

- [`lessons-learned-digest.md`](lessons-learned-digest.md) — Redacted engineering postmortems covering:
  1. External Clash/Mihomo/`sing-box` TUN loop-prevention invariants;
  2. Linux/macOS/Windows UDP `SO_RCVBUF`, GSO/GRO batching pitfalls, and negative performance findings;
  3. WAN/LAN `TransportPriority` scope classification, P2P storm backoff, and `bootstrap_peers` cold-start snapshots;
  4. Mobile/desktop interface enumeration and 32-bit MIPS `atomic_shim` portability gates.

---

## 3. Inspecting Historical Files Read-Only via Git

Maintainers who need to inspect an archived `v3` design note or experiment branch locally without checking out legacy files can query the frozen archive ref directly:

```bash
# List archived v3 documentation paths
git ls-tree -r --name-only origin/codex/archive/v3.0.16-legacy -- docs easytier/docs

# View a specific historical document read-only
git show origin/codex/archive/v3.0.16-legacy:easytier/docs/todo/performance_bottleneck_exclusions.md
```
