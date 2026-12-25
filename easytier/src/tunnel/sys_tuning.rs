use std::sync::{
    Once,
    atomic::{AtomicBool, Ordering},
};

use crate::tunnel::common::MIN_RECOMMENDED_UDP_SOCKET_BUFFER_SIZE;

static WARN_SUBOPTIMAL_SYS_NET_ONCE: Once = Once::new();
static WARNED_UDP_BUF_CEILING_ONCE: AtomicBool = AtomicBool::new(false);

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
        let advisories =
            evaluate_system_net_tuning(&snap, MIN_RECOMMENDED_UDP_SOCKET_BUFFER_SIZE);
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
}
