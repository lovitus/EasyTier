use std::sync::{
    Once, OnceLock,
    atomic::{AtomicBool, Ordering},
};

use crate::tunnel::common::MIN_RECOMMENDED_UDP_SOCKET_BUFFER_SIZE;

static WARN_SUBOPTIMAL_SYS_NET_ONCE: Once = Once::new();
static WARNED_UDP_BUF_CEILING_ONCE: AtomicBool = AtomicBool::new(false);
static FD_LIMIT_ELEVATION_FAILURE: OnceLock<Option<String>> = OnceLock::new();

#[cfg_attr(not(unix), allow(dead_code))]
const TARGET_NOFILE_SOFT_LIMITS: [u64; 6] = [65_536, 32_768, 16_384, 10_240, 8_192, 4_096];

/// FreeBSD/OpenBSD/NetBSD FakeTCP still uses `pnet_datalink::bpf`, whose fixed `libc::fd_set`
/// aborts if a BPF file descriptor reaches the platform's `FD_SETSIZE` (`1024` on FreeBSD/OpenBSD,
/// `256` on NetBSD). Derive the cap directly from `nix::libc::FD_SETSIZE` on those targets when
/// `faketcp` is compiled in so automatic FD elevation never exposes `FD_SETSIZE` overflow.
#[cfg(all(
    any(target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"),
    feature = "faketcp"
))]
const MAX_AUTO_NOFILE_SOFT_LIMIT: u64 = nix::libc::FD_SETSIZE as u64;

#[cfg(not(all(
    any(target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"),
    feature = "faketcp"
)))]
#[cfg_attr(not(unix), allow(dead_code))]
const MAX_AUTO_NOFILE_SOFT_LIMIT: u64 = 65_536;

/// Generic checked conversions for `libc::rlim_t` (which is `u64` on 64-bit Linux/Darwin,
/// signed `i64` on FreeBSD, and `u32` on 32-bit Unix/Android) without triggering
/// `clippy::useless_conversion` on platforms where `rlim_t == u64`.
#[cfg(unix)]
#[inline]
fn rlim_to_u64<T: TryInto<u64>>(value: T) -> Option<u64> {
    value.try_into().ok()
}

#[cfg(unix)]
#[inline]
fn u64_to_rlim<T: TryFrom<u64>>(value: u64) -> Option<T> {
    T::try_from(value).ok()
}

/// Plans strictly descending `(rlim_cur, rlim_max)` candidates (`None` = `RLIM_INFINITY`) up to
/// `max_target` to raise a low soft `RLIMIT_NOFILE` limit while stepping down safely on OSes
/// (such as Darwin) where `RLIM_INFINITY` or values above `kern.maxfilesperproc` / `rlim_max`
/// return `EINVAL`/`EPERM`.
#[cfg_attr(not(unix), allow(dead_code))]
fn plan_nofile_limit_candidates_with_cap(
    current_soft: u64,
    current_hard: Option<u64>,
    max_target: u64,
) -> Vec<(u64, Option<u64>)> {
    if current_soft >= max_target {
        return Vec::new();
    }

    let mut desired_softs: Vec<u64> = TARGET_NOFILE_SOFT_LIMITS
        .iter()
        .copied()
        .filter(|&target| target > current_soft && target <= max_target)
        .collect();
    if max_target > current_soft && !desired_softs.contains(&max_target) {
        desired_softs.push(max_target);
    }
    if let Some(hard) = current_hard
        && hard > current_soft
        && hard <= max_target
        && !desired_softs.contains(&hard)
    {
        desired_softs.push(hard);
    }
    desired_softs.sort_unstable_by(|a, b| b.cmp(a));
    desired_softs.dedup();

    let mut out = Vec::with_capacity(desired_softs.len());
    for soft in desired_softs {
        let desired_hard = match current_hard {
            None => None,
            Some(hard) if hard >= soft => Some(hard),
            Some(_) => Some(soft),
        };
        out.push((soft, desired_hard));
    }
    out
}

#[cfg_attr(not(unix), allow(dead_code))]
fn plan_nofile_limit_candidates(
    current_soft: u64,
    current_hard: Option<u64>,
) -> Vec<(u64, Option<u64>)> {
    plan_nofile_limit_candidates_with_cap(current_soft, current_hard, MAX_AUTO_NOFILE_SOFT_LIMIT)
}

/// Best-effort one-time process `RLIMIT_NOFILE` elevation on Unix platforms so daemons started
/// under conservative defaults (notably macOS `launchd`'s `256` soft limit) do not exhaust FDs.
/// Any failure across all fallback tiers is stored in `FD_LIMIT_ELEVATION_FAILURE` so it is
/// reported once after tracing subscribers are initialized (`warn_suboptimal_system_network_params_once`).
pub fn raise_fd_limit_best_effort() {
    let _ = FD_LIMIT_ELEVATION_FAILURE.get_or_init(|| {
        #[cfg(unix)]
        {
            let mut rlim = nix::libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: `rlim` is a valid mutable `libc::rlimit` struct.
            let rc = unsafe { nix::libc::getrlimit(nix::libc::RLIMIT_NOFILE, &mut rlim) };
            if rc != 0 {
                return Some(format!(
                    "getrlimit(RLIMIT_NOFILE) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }

            let current_soft = rlim_to_u64(rlim.rlim_cur).unwrap_or(0);
            let current_hard = (rlim.rlim_max != nix::libc::RLIM_INFINITY)
                .then(|| rlim_to_u64(rlim.rlim_max))
                .flatten();

            let candidates = plan_nofile_limit_candidates(current_soft, current_hard);
            if candidates.is_empty() {
                return None;
            }

            let mut last_err: Option<std::io::Error> = None;
            for (soft_u64, hard_opt) in candidates {
                let Some(new_cur) = u64_to_rlim::<nix::libc::rlim_t>(soft_u64) else {
                    continue;
                };
                let new_max = match hard_opt {
                    None => nix::libc::RLIM_INFINITY,
                    Some(h) => match u64_to_rlim::<nix::libc::rlim_t>(h) {
                        Some(v) => v,
                        None => continue,
                    },
                };
                let desired = nix::libc::rlimit {
                    rlim_cur: new_cur,
                    rlim_max: new_max,
                };
                // SAFETY: `desired` is a valid `libc::rlimit` struct.
                if unsafe { nix::libc::setrlimit(nix::libc::RLIMIT_NOFILE, &desired) } == 0 {
                    return None;
                }
                last_err = Some(std::io::Error::last_os_error());
            }

            last_err.map(|err| {
                format!(
                    "failed to raise process RLIMIT_NOFILE soft limit (current_soft={current_soft}, current_hard={current_hard:?}): {err}"
                )
            })
        }
        #[cfg(not(unix))]
        {
            None
        }
    });
}

#[inline]
pub(crate) fn has_warned_udp_buffer_ceiling() -> bool {
    WARNED_UDP_BUF_CEILING_ONCE.load(Ordering::Relaxed)
}

/// Snapshot of host OS kernel networking parameters that materially affect
/// physical-NIC UDP/QUIC offload (`SO_RCVBUF`/`SO_SNDBUF`, GSO/GRO bursts) and
/// L3 TUN end-to-end TCP congestion control over lossy WAN links.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemNetTuningSnapshot {
    pub rmem_max: Option<usize>,
    pub wmem_max: Option<usize>,
    pub tcp_congestion_control: Option<String>,
    pub tcp_available_congestion_control: Option<String>,
    pub default_qdisc: Option<String>,
    pub probed_udp_recv_buf: Option<usize>,
    pub probed_udp_send_buf: Option<usize>,
    pub is_bsd_like: bool,
}

impl SystemNetTuningSnapshot {
    pub fn collect_current_os() -> Self {
        #[cfg(target_os = "linux")]
        {
            fn read_trimmed(path: &str) -> Option<String> {
                std::fs::read_to_string(path)
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            }
            fn read_usize(path: &str) -> Option<usize> {
                read_trimmed(path)?.parse::<usize>().ok()
            }

            let rmem_max = read_usize("/proc/sys/net/core/rmem_max");
            let wmem_max = read_usize("/proc/sys/net/core/wmem_max");
            let (probed_udp_recv_buf, probed_udp_send_buf) =
                probe_ephemeral_udp_buffers(MIN_RECOMMENDED_UDP_SOCKET_BUFFER_SIZE);

            Self {
                rmem_max,
                wmem_max,
                tcp_congestion_control: read_trimmed("/proc/sys/net/ipv4/tcp_congestion_control"),
                tcp_available_congestion_control: read_trimmed(
                    "/proc/sys/net/ipv4/tcp_available_congestion_control",
                ),
                default_qdisc: read_trimmed("/proc/sys/net/core/default_qdisc"),
                probed_udp_recv_buf,
                probed_udp_send_buf,
                is_bsd_like: false,
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            let (probed_udp_recv_buf, probed_udp_send_buf) =
                probe_ephemeral_udp_buffers(MIN_RECOMMENDED_UDP_SOCKET_BUFFER_SIZE);
            Self {
                probed_udp_recv_buf,
                probed_udp_send_buf,
                is_bsd_like: cfg!(any(target_os = "macos", target_os = "freebsd")),
                ..Self::default()
            }
        }
    }
}

fn probe_ephemeral_udp_buffers(target: usize) -> (Option<usize>, Option<usize>) {
    let Ok(sock) = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    ) else {
        return (None, None);
    };
    let _ = sock.set_recv_buffer_size(target);
    let _ = sock.set_send_buffer_size(target);
    (sock.recv_buffer_size().ok(), sock.send_buffer_size().ok())
}

#[inline]
fn is_bbr_congestion_control(cc: &str) -> bool {
    cc.eq_ignore_ascii_case("bbr")
        || cc.eq_ignore_ascii_case("bbr2")
        || cc.eq_ignore_ascii_case("bbr3")
        || cc.eq_ignore_ascii_case("bbrplus")
}

/// Evaluates a [`SystemNetTuningSnapshot`] against `target_udp_buf` (typically `2 MiB`)
/// and returns actionable human-readable recommendations for any suboptimal host setting.
pub fn evaluate_system_net_tuning(
    snap: &SystemNetTuningSnapshot,
    target_udp_buf: usize,
) -> Vec<String> {
    let mut advisories = Vec::new();
    let target_kib = target_udp_buf / 1024;

    let rmem_low = snap.rmem_max.is_some_and(|v| v < target_udp_buf);
    let wmem_low = snap.wmem_max.is_some_and(|v| v < target_udp_buf);
    if rmem_low || wmem_low {
        let rmem_desc = snap
            .rmem_max
            .map(|v| format!("{} KiB", v / 1024))
            .unwrap_or_else(|| "unknown".to_owned());
        let wmem_desc = snap
            .wmem_max
            .map(|v| format!("{} KiB", v / 1024))
            .unwrap_or_else(|| "unknown".to_owned());
        advisories.push(format!(
            "kernel UDP buffer ceiling is below {target_kib} KiB (net.core.rmem_max={rmem_desc}, net.core.wmem_max={wmem_desc}), which caps QUIC/UDP offload queues and causes burst drops; recommend `sysctl -w net.core.rmem_max=16777216 net.core.wmem_max=16777216` (persist in /etc/sysctl.d/99-easytier.conf)"
        ));
    } else {
        let rx_low = snap.probed_udp_recv_buf.is_some_and(|v| v < target_udp_buf);
        let tx_low = snap.probed_udp_send_buf.is_some_and(|v| v < target_udp_buf);
        if rx_low || tx_low {
            let rx_desc = snap
                .probed_udp_recv_buf
                .map(|v| format!("{} KiB", v / 1024))
                .unwrap_or_else(|| "unknown".to_owned());
            let tx_desc = snap
                .probed_udp_send_buf
                .map(|v| format!("{} KiB", v / 1024))
                .unwrap_or_else(|| "unknown".to_owned());
            let hint = if snap.is_bsd_like {
                "recommend `sysctl -w kern.ipc.maxsockbuf=8388608`"
            } else {
                "recommend increasing OS maximum UDP socket buffer limits (>= 2 MiB)"
            };
            advisories.push(format!(
                "OS capped UDP socket buffers below {target_kib} KiB (SO_RCVBUF={rx_desc}, SO_SNDBUF={tx_desc}); {hint}"
            ));
        }
    }

    if let Some(raw_cc) = &snap.tcp_congestion_control {
        let cc = raw_cc.trim();
        if !cc.is_empty() && !is_bbr_congestion_control(cc) {
            let bbr_available = snap
                .tcp_available_congestion_control
                .as_deref()
                .is_some_and(|avail| avail.split_whitespace().any(is_bbr_congestion_control));
            if bbr_available {
                advisories.push(format!(
                    "kernel TCP congestion control is '{cc}' while 'bbr' is available; L3 TUN TCP throughput degrades severely under WAN packet loss with '{cc}' — recommend `sysctl -w net.core.default_qdisc=fq net.ipv4.tcp_congestion_control=bbr`"
                ));
            } else {
                advisories.push(format!(
                    "kernel TCP congestion control is '{cc}' and 'bbr' is not loaded; recommend `modprobe tcp_bbr && sysctl -w net.core.default_qdisc=fq net.ipv4.tcp_congestion_control=bbr`, or upgrading to a kernel with TCP BBR support (Linux >= 4.9)"
                ));
            }
        } else if is_bbr_congestion_control(cc)
            && let Some(raw_qdisc) = &snap.default_qdisc
        {
            let qdisc = raw_qdisc.trim();
            if !qdisc.is_empty()
                && !qdisc.eq_ignore_ascii_case("fq")
                && !qdisc.eq_ignore_ascii_case("fq_codel")
                && !qdisc.eq_ignore_ascii_case("fq_pie")
                && !qdisc.eq_ignore_ascii_case("cake")
            {
                advisories.push(format!(
                    "kernel TCP BBR is active with net.core.default_qdisc='{qdisc}'; recommend `sysctl -w net.core.default_qdisc=fq` for accurate BBR pacing"
                ));
            }
        }
    }

    advisories
}

/// Checks host OS networking parameters at most once per process lifetime and emits a
/// single `tracing::warn!` if suboptimal UDP buffer ceilings or non-BBR Linux TCP defaults
/// are detected.
pub fn warn_suboptimal_system_network_params_once() {
    WARN_SUBOPTIMAL_SYS_NET_ONCE.call_once(|| {
        let snap = SystemNetTuningSnapshot::collect_current_os();
        let udp_buf_low = snap
            .rmem_max
            .is_some_and(|v| v < MIN_RECOMMENDED_UDP_SOCKET_BUFFER_SIZE)
            || snap
                .wmem_max
                .is_some_and(|v| v < MIN_RECOMMENDED_UDP_SOCKET_BUFFER_SIZE)
            || snap
                .probed_udp_recv_buf
                .is_some_and(|v| v < MIN_RECOMMENDED_UDP_SOCKET_BUFFER_SIZE)
            || snap
                .probed_udp_send_buf
                .is_some_and(|v| v < MIN_RECOMMENDED_UDP_SOCKET_BUFFER_SIZE);
        let mut advisories =
            evaluate_system_net_tuning(&snap, MIN_RECOMMENDED_UDP_SOCKET_BUFFER_SIZE);
        if let Some(Some(fd_err)) = FD_LIMIT_ELEVATION_FAILURE.get() {
            advisories.push(fd_err.clone());
        }
        if udp_buf_low {
            WARNED_UDP_BUF_CEILING_ONCE.store(true, Ordering::Relaxed);
        }
        if !advisories.is_empty() {
            tracing::warn!(
                target: "easytier::sys_tuning",
                issues = %advisories.join("; "),
                "suboptimal host network parameters detected for physical NIC / QUIC / TUN offload (checked once at startup)"
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluate_system_net_tuning_covers_linux_bbr_buffers_and_bsd_caps() {
        let target = 2 * 1024 * 1024;

        // 1. Optimal Linux BBR + fq + 16 MiB UDP buffers -> zero warnings.
        let optimal_linux = SystemNetTuningSnapshot {
            rmem_max: Some(16 * 1024 * 1024),
            wmem_max: Some(16 * 1024 * 1024),
            tcp_congestion_control: Some("bbr".to_owned()),
            tcp_available_congestion_control: Some("reno cubic bbr".to_owned()),
            default_qdisc: Some("fq".to_owned()),
            ..Default::default()
        };
        assert!(
            evaluate_system_net_tuning(&optimal_linux, target).is_empty(),
            "optimal Linux BBR + 16 MiB sysctls must emit no warnings"
        );

        // 2. Classic un-tuned VPS (wmem_max = 208 KiB, cubic active while bbr is compiled in).
        let untuned_vps = SystemNetTuningSnapshot {
            rmem_max: Some(4 * 1024 * 1024),
            wmem_max: Some(212_992),
            tcp_congestion_control: Some("cubic".to_owned()),
            tcp_available_congestion_control: Some("reno cubic bbr".to_owned()),
            default_qdisc: Some("fq".to_owned()),
            ..Default::default()
        };
        let vps_adv = evaluate_system_net_tuning(&untuned_vps, target);
        assert_eq!(vps_adv.len(), 2);
        assert!(vps_adv[0].contains("net.core.wmem_max=208 KiB"));
        assert!(vps_adv[1].contains("while 'bbr' is available"));
        assert!(vps_adv[1].contains("net.ipv4.tcp_congestion_control=bbr"));

        // 3. Stripped/older Linux kernel without tcp_bbr loaded -> advises modprobe / kernel upgrade.
        let no_bbr_kernel = SystemNetTuningSnapshot {
            rmem_max: Some(8 * 1024 * 1024),
            wmem_max: Some(8 * 1024 * 1024),
            tcp_congestion_control: Some("cubic".to_owned()),
            tcp_available_congestion_control: Some("reno cubic".to_owned()),
            default_qdisc: Some("pfifo_fast".to_owned()),
            ..Default::default()
        };
        let no_bbr_adv = evaluate_system_net_tuning(&no_bbr_kernel, target);
        assert_eq!(no_bbr_adv.len(), 1);
        assert!(no_bbr_adv[0].contains("modprobe tcp_bbr"));
        assert!(no_bbr_adv[0].contains("upgrading to a kernel with TCP BBR support"));

        // 4. Linux BBR active with legacy pfifo_fast qdisc -> advises fq qdisc.
        let bbr_bad_qdisc = SystemNetTuningSnapshot {
            rmem_max: Some(8 * 1024 * 1024),
            wmem_max: Some(8 * 1024 * 1024),
            tcp_congestion_control: Some("bbr".to_owned()),
            tcp_available_congestion_control: Some("reno cubic bbr".to_owned()),
            default_qdisc: Some("pfifo_fast".to_owned()),
            ..Default::default()
        };
        let qdisc_adv = evaluate_system_net_tuning(&bbr_bad_qdisc, target);
        assert_eq!(qdisc_adv.len(), 1);
        assert!(qdisc_adv[0].contains("net.core.default_qdisc=fq"));

        // 5. macOS / BSD host with capped kern.ipc.maxsockbuf below 2 MiB vs healthy >= 2 MiB.
        let capped_bsd = SystemNetTuningSnapshot {
            probed_udp_recv_buf: Some(512 * 1024),
            probed_udp_send_buf: Some(512 * 1024),
            is_bsd_like: true,
            ..Default::default()
        };
        let bsd_adv = evaluate_system_net_tuning(&capped_bsd, target);
        assert_eq!(bsd_adv.len(), 1);
        assert!(bsd_adv[0].contains("kern.ipc.maxsockbuf"));

        let healthy_bsd = SystemNetTuningSnapshot {
            probed_udp_recv_buf: Some(target),
            probed_udp_send_buf: Some(target),
            is_bsd_like: true,
            ..Default::default()
        };
        assert!(evaluate_system_net_tuning(&healthy_bsd, target).is_empty());

        // 6. Recognized BBR family variants (`bbr2`, `bbr3`, `bbrplus`) with fq -> zero warnings.
        for variant in ["bbr2", "bbr3", "bbrplus", "BBRPLUS"] {
            let snap = SystemNetTuningSnapshot {
                rmem_max: Some(16 * 1024 * 1024),
                wmem_max: Some(16 * 1024 * 1024),
                tcp_congestion_control: Some(variant.to_owned()),
                tcp_available_congestion_control: Some(format!("reno cubic {variant}")),
                default_qdisc: Some("fq".to_owned()),
                ..Default::default()
            };
            assert!(
                evaluate_system_net_tuning(&snap, target).is_empty(),
                "recognized BBR variant '{variant}' with fq must emit no warnings"
            );
        }
    }

    #[test]
    fn sys_tuning_and_clamp_warn_once_detects_wmem_only_shortfall_and_accepts_fq_pie() {
        let target = 2 * 1024 * 1024;
        let wmem_only_shortfall = SystemNetTuningSnapshot {
            rmem_max: Some(4 * 1024 * 1024),
            wmem_max: Some(212_992),
            tcp_congestion_control: Some("bbrplus".to_owned()),
            tcp_available_congestion_control: Some("reno cubic bbrplus".to_owned()),
            default_qdisc: Some("fq_pie".to_owned()),
            ..Default::default()
        };
        let advisories = evaluate_system_net_tuning(&wmem_only_shortfall, target);
        assert_eq!(
            advisories.len(),
            1,
            "bbrplus + fq_pie with low wmem_max must emit only the UDP buffer ceiling warning: {advisories:?}"
        );
        assert!(advisories[0].contains("net.core.wmem_max=208 KiB"));
        assert!(advisories[0].contains("16777216"));
        assert!(advisories[0].contains("/etc/sysctl.d/99-easytier.conf"));

        let tuned_bbrplus = SystemNetTuningSnapshot {
            rmem_max: Some(16 * 1024 * 1024),
            wmem_max: Some(16 * 1024 * 1024),
            tcp_congestion_control: Some("bbrplus".to_owned()),
            tcp_available_congestion_control: Some("reno cubic bbrplus".to_owned()),
            default_qdisc: Some("fq_pie".to_owned()),
            ..Default::default()
        };
        assert!(
            evaluate_system_net_tuning(&tuned_bbrplus, target).is_empty(),
            "tuned 16 MiB buffers with bbrplus + fq_pie must emit zero warnings"
        );
    }

    #[test]
    fn sys_tuning_floor_accepts_2_to_4_mib_even_below_8_mib_while_warning_on_208_kib() {
        let floor = MIN_RECOMMENDED_UDP_SOCKET_BUFFER_SIZE;
        assert_eq!(floor, 2 * 1024 * 1024);

        // Linux host with 2 MiB / 4 MiB buffers (below 8 MiB quic-hy2 target) + BBR -> zero warnings.
        let linux_2m_4m = SystemNetTuningSnapshot {
            rmem_max: Some(2 * 1024 * 1024),
            wmem_max: Some(4 * 1024 * 1024),
            tcp_congestion_control: Some("bbr".to_owned()),
            tcp_available_congestion_control: Some("reno cubic bbr".to_owned()),
            default_qdisc: Some("fq".to_owned()),
            ..Default::default()
        };
        assert!(
            evaluate_system_net_tuning(&linux_2m_4m, floor).is_empty(),
            "2 MiB / 4 MiB Linux host must emit zero warnings"
        );

        // macOS / BSD host with 2 MiB / 4 MiB probed UDP buffers (below 8 MiB) -> zero warnings.
        for probed in [2 * 1024 * 1024, 4 * 1024 * 1024] {
            let bsd_snap = SystemNetTuningSnapshot {
                probed_udp_recv_buf: Some(probed),
                probed_udp_send_buf: Some(probed),
                is_bsd_like: true,
                ..Default::default()
            };
            assert!(
                evaluate_system_net_tuning(&bsd_snap, floor).is_empty(),
                "BSD/macOS host with {probed} byte buffer must emit zero warnings"
            );
        }

        // Untuned 208 KiB host still triggers warning against MIN_RECOMMENDED_UDP_SOCKET_BUFFER_SIZE.
        let linux_208k = SystemNetTuningSnapshot {
            rmem_max: Some(212_992),
            wmem_max: Some(212_992),
            tcp_congestion_control: Some("bbr".to_owned()),
            tcp_available_congestion_control: Some("reno cubic bbr".to_owned()),
            default_qdisc: Some("fq".to_owned()),
            ..Default::default()
        };
        let adv = evaluate_system_net_tuning(&linux_208k, floor);
        assert_eq!(adv.len(), 1);
        assert!(adv[0].contains("208 KiB"));

        // Readable sysctl >= 2 MiB yet lower probed socket buffer (e.g., container/netns cap)
        // must still emit the OS-cap advisory.
        let linux_capped_probe = SystemNetTuningSnapshot {
            rmem_max: Some(4 * 1024 * 1024),
            wmem_max: Some(4 * 1024 * 1024),
            probed_udp_recv_buf: Some(212_992),
            probed_udp_send_buf: Some(2 * 1024 * 1024),
            tcp_congestion_control: Some("bbr".to_owned()),
            tcp_available_congestion_control: Some("reno cubic bbr".to_owned()),
            default_qdisc: Some("fq".to_owned()),
            ..Default::default()
        };
        let probe_adv = evaluate_system_net_tuning(&linux_capped_probe, floor);
        assert_eq!(probe_adv.len(), 1);
        assert!(probe_adv[0].contains("OS capped UDP socket buffers below 2048 KiB"));
        assert!(probe_adv[0].contains("SO_RCVBUF=208 KiB"));
    }

    #[test]
    fn raise_fd_limit_candidates_handle_darwin_unlimited_and_capped_hard_limits() {
        // macOS launchd default: soft=256, hard=RLIM_INFINITY (None).
        let darwin_unlimited = plan_nofile_limit_candidates_with_cap(256, None, 65_536);
        assert_eq!(
            darwin_unlimited,
            vec![
                (65_536, None),
                (32_768, None),
                (16_384, None),
                (10_240, None),
                (8_192, None),
                (4_096, None),
            ]
        );

        // Hard limit capped at 10_240: strictly descending soft limits — tries raising hard cap
        // for higher tiers first (root), then preserves existing hard cap at and below 10_240.
        let capped_10k = plan_nofile_limit_candidates_with_cap(256, Some(10_240), 65_536);
        assert_eq!(
            capped_10k,
            vec![
                (65_536, Some(65_536)),
                (32_768, Some(32_768)),
                (16_384, Some(16_384)),
                (10_240, Some(10_240)),
                (8_192, Some(10_240)),
                (4_096, Some(10_240)),
            ]
        );

        // Low hard cap (1_024) must come AFTER all higher privileged tiers, never before 32_768.
        let low_hard = plan_nofile_limit_candidates_with_cap(256, Some(1_024), 65_536);
        assert_eq!(
            low_hard,
            vec![
                (65_536, Some(65_536)),
                (32_768, Some(32_768)),
                (16_384, Some(16_384)),
                (10_240, Some(10_240)),
                (8_192, Some(8_192)),
                (4_096, Some(4_096)),
                (1_024, Some(1_024)),
            ]
        );

        // Hard limit > max_target (e.g. Linux 1_048_576) must never be appended above 65_536.
        let high_hard = plan_nofile_limit_candidates_with_cap(256, Some(1_048_576), 65_536);
        assert_eq!(
            high_hard,
            vec![
                (65_536, Some(1_048_576)),
                (32_768, Some(1_048_576)),
                (16_384, Some(1_048_576)),
                (10_240, Some(1_048_576)),
                (8_192, Some(1_048_576)),
                (4_096, Some(1_048_576)),
            ]
        );

        // FreeBSD/OpenBSD (FD_SETSIZE = 1024) and NetBSD (FD_SETSIZE = 256) FakeTCP caps
        // never propose limits above the platform's FD_SETSIZE.
        let bsd_1024 = plan_nofile_limit_candidates_with_cap(256, None, 1_024);
        assert_eq!(bsd_1024, vec![(1_024, None)]);
        assert!(plan_nofile_limit_candidates_with_cap(1_024, None, 1_024).is_empty());

        let netbsd_256 = plan_nofile_limit_candidates_with_cap(128, None, 256);
        assert_eq!(netbsd_256, vec![(256, None)]);
        assert!(plan_nofile_limit_candidates_with_cap(256, None, 256).is_empty());

        #[cfg(all(
            any(target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"),
            feature = "faketcp"
        ))]
        assert_eq!(MAX_AUTO_NOFILE_SOFT_LIMIT, nix::libc::FD_SETSIZE as u64);

        // Already >= 65_536 -> no-op.
        assert!(plan_nofile_limit_candidates_with_cap(65_536, None, 65_536).is_empty());
        assert!(
            plan_nofile_limit_candidates_with_cap(1_048_576, Some(1_048_576), 65_536).is_empty()
        );

        // Idempotent smoke check on current OS: verifies soft limit never decreases.
        #[cfg(unix)]
        {
            let mut before = nix::libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(
                unsafe { nix::libc::getrlimit(nix::libc::RLIMIT_NOFILE, &mut before) },
                0
            );
            raise_fd_limit_best_effort();
            raise_fd_limit_best_effort();
            let mut after = nix::libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(
                unsafe { nix::libc::getrlimit(nix::libc::RLIMIT_NOFILE, &mut after) },
                0
            );
            assert!(rlim_to_u64(after.rlim_cur) >= rlim_to_u64(before.rlim_cur));
        }
        #[cfg(not(unix))]
        {
            raise_fd_limit_best_effort();
            raise_fd_limit_best_effort();
        }
    }
}
