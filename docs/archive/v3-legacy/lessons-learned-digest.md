# Distilled Engineering Lessons from Pre-`v4` Cycles

> [!WARNING]
> **HISTORICAL ARCHIVE (`v3.0.16-legacy` / Pre-`v4` Postmortem Digest)**: This document distills verified kernel, transport, and portability lessons from pre-`v4` investigations (`origin/codex/archive/v3.0.16-legacy`) using strictly redacted RFC 5737 / RFC 3849 example addresses. Current `v4` architecture and configuration are documented in [`docs/core-architecture.md`](../../core-architecture.md) and [`docs/v4-performance-and-migration.md`](../../v4-performance-and-migration.md).

---

## 1. External Proxy Global TUN Coexistence (Preventing Underlay Self-Capture)

- **Root Cause**: When an external proxy daemon (`Mihomo` / `Clash.Meta`, `sing-box`, or system VPN) installs a default-route `utun`/`tun` device on the same host as `easytier-core`, unbound wildcard underlay sockets (`0.0.0.0:0` / `[::]:0`) can be routed into the external TUN device and looped back through the mesh overlay, causing CPU saturation and packet amplification that bypasses overlay `forward_counter` hop limits.
- **`v4` Safeguards & Operator Rules**:
  1. Keep `--bind-device true` (default on desktop) so `easytier` binds underlay sockets to the physical egress interface (`IP_BOUND_IF` on macOS/iOS, `SO_BINDTODEVICE` on Linux, interface index binding on Windows).
  2. In external `Mihomo` / `sing-box` TUN rules, explicitly exclude the `easytier-core` process name (or configure matching `SO_MARK` / `routing-mark` bypass via `--socket-mark`).
  3.Loopback-bound `--socks5 127.0.0.1:1080` is automatically registered in `ProtectedTcpPortRegistry` so remote `--no-tun` mesh peers cannot loop traffic back into a local client-only SOCKS5 listener, whereas `--socks5 0.0.0.0:1080` intentionally remains open for remote mesh exit-node use.

---

## 2. UDP Buffers, GSO/GRO Offload, and Verified Negative Optimizations

- **OS Default UDP Buffers Cause Micro-Burst Drops**: Linux default `net.core.rmem_default` (`~212 KiB`) overflows under 300+ Mbps QUIC/UDP bursts (`RcvbufErrors`). `v4` requests `2 MiB` RX/TX socket buffers on underlay UDP sockets.
- **Uniform GSO Stride Requirement**: Kernel `UDP_SEGMENT` (Linux GSO) and Windows USO require every segment before the final tail segment to share an identical byte stride. `quic-hy2` `?stealth=salamander` preserves GSO/GRO hardware offload by adding a uniform `+8`-byte whitened salt to every segment (`wire_stride = quic_stride + 8`) and unmasking coalesced `UDP_GRO` buffers in place without heap allocation.
- **Falsified Micro-Optimizations (Do Not Re-Introduce)**:
  - **Oversized 64 KiB software GRO coalescing on WAN TCP**: Disrupts TCP ACK clocking and caused `-51%` WAN throughput regressions in controlled tests.
  - **Unconditional `recvmmsg` on low-rate 1:1 sockets**: Increased single-packet syscall CPU overhead by `+60%` when batch depth averaged `1`.
  - **Inserting `yield_now()` after every framed flush**: Degraded single-stream throughput by `-12%` due to unnecessary Tokio scheduler context switches.
  - **Tiny `16 KiB` user-space `smoltcp` windows on High-BDP WANs**: Capped `+50 ms` RTT `--no-tun --socks5` streams to `~2.5 Mbps` (`16 KiB / 50 ms`). `v4` uses `1 MiB` `smoltcp` RX/TX windows (`512 KiB` on 32-bit/WASI), TCP `Cubic`, `ack_delay = None`, and `64 KiB` bidirectional copy buffers.

---

## 3. Transport Priority Hysteresis, Quinn BBR vs Brutal, and Bootstrap Snapshots

- **WAN vs LAN Scope Classification**: Public IPv6 peers sharing a cloud provider's `/48` or `/64` allocation must not be misclassified as link-local LAN peers. `TransportPriority` (`wan:quic-hy2,quic,tcp;lan:udp,tcp`) applies upgrade hysteresis and prunes superseded direct lower-priority tunnels only after the higher-priority tunnel remains healthy past stabilization windows.
- **Why Quinn BBR Is Default (`quic_tx_mbps = 0`)**: Across standard cross-datacenter WAN paths (`198.51.100.0/24 <-> 203.0.113.0/24`), tuned Quinn BBR (`32 MiB` send window, `16 MiB` connection receive window) outperformed fixed-rate Brutal (`376–389 Mbps` vs `297 Mbps`) with `-36%` fewer retransmits. `BrutalController` should only be enabled explicitly (`--quic-tx-mbps > 0`) on paths with deterministic ISP policing, where its `4/5` Quinn pacer-gain cancellation, `2 * min_rtt` bufferbloat cap, and `0.5x` high-loss step-down prevent self-inflicted congestion collapse.
- **Cold-Start Partition Recovery**: Persisting last-known good peer endpoints in `<state_dir>/bootstrap_peers_<instance>.json` allows nodes to recover P2P mesh connectivity after simultaneous restarts even if static bootstrap DNS/IPs (`192.0.2.10:11010`) are temporarily unreachable.

---

## 4. Platform & Cross-Compilation Portability Gates

- **32-Bit MIPS Atomics**: `mips-unknown-linux-musl` and `mipsel-unknown-linux-musl` lack `std::sync::atomic::AtomicU64`. Always use `atomic_shim::AtomicU64` / `AtomicI64`.
- **Architecture-Specific `errno` Constants**: Never hardcode Linux `x86_64` raw `errno` integers (for example, `EOPNOTSUPP` is `95` on `x86_64` but `122` on MIPS); match `std::io::ErrorKind` and `nix::errno::Errno::from_raw(code)`.
- **macOS/Mobile Interface Enumeration**: Avoid polling `getifaddrs` or platform network-configuration CLIs inside tight packet/timer loops; rely on event-driven or bounded-interval interface snapshots.
