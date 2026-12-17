use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Once},
    time::{Duration, Instant},
};

use easytier_core::{
    config::{
        PeerId,
        toml::{ConfigLoader as _, TomlConfig},
    },
    foundation::stats::MetricName,
    process_runtime::CoreProcessRuntime,
};
use rstest::rstest;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
};

use super::{
    InstanceTestExt as _, drop_insts, get_guest_veth_name, get_host_veth_name, network::TestNetwork,
};
use crate::{
    common::{
        config::{NetworkIdentity, TomlConfigLoader},
        global_ctx::GlobalCtx,
        netns::{NetNS, ROOT_NETNS_NAME},
    },
    instance::{
        composition::{NativeCoreInstance, runtime_core_host_adapters},
        test_instance::TestInstance as Instance,
    },
    tunnel::common::tests::wait_for_condition_named,
};

const BULK_TCP_BYTES: usize = 4 * 1024 * 1024;
const UDP_BURST_COUNT: usize = 600;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(45);

static NETEM_MODPROBE: Once = Once::new();
static TBF_MODPROBE: Once = Once::new();
static FQ_CODEL_MODPROBE: Once = Once::new();

fn apply_netem_qdisc(netns_name: &str, netem_args: &[&str]) {
    NETEM_MODPROBE.call_once(|| {
        let _ = std::process::Command::new("modprobe")
            .arg("sch_netem")
            .output();
    });

    let dev = format!("veth_{netns_name}_g");
    let mut args = vec![
        "netns", "exec", netns_name, "tc", "qdisc", "replace", "dev", &dev, "root", "netem",
    ];
    args.extend_from_slice(netem_args);

    let output = std::process::Command::new("ip")
        .args(&args)
        .output()
        .unwrap_or_else(|err| {
            panic!(
                "failed to execute `ip {:?}` for tc netem setup: {err}",
                args
            )
        });
    assert!(
        output.status.success(),
        "`ip {:?}` failed ({}). Ensure `iproute2` (`tc`) and `sch_netem` kernel module (`modprobe sch_netem`) are available: stdout={}, stderr={}",
        args,
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn disable_veth_gso_gro(netns_name: &str) {
    let guest_dev = get_guest_veth_name(netns_name);
    let guest_ethtool_ok = std::process::Command::new("ip")
        .args([
            "netns", "exec", netns_name, "ethtool", "-K", guest_dev, "gso", "off", "gro", "off",
        ])
        .output()
        .is_ok_and(|out| out.status.success());
    if guest_ethtool_ok {
        let _ = std::process::Command::new("ip")
            .args([
                "netns",
                "exec",
                netns_name,
                "ethtool",
                "-K",
                guest_dev,
                "tx-udp-segmentation",
                "off",
            ])
            .output();
    } else {
        let fallback = std::process::Command::new("ip")
            .args([
                "netns",
                "exec",
                netns_name,
                "ip",
                "link",
                "set",
                "dev",
                guest_dev,
                "gso_max_segs",
                "1",
            ])
            .output()
            .expect("failed to execute fallback `ip link set gso_max_segs 1` on guest veth");
        assert!(
            fallback.status.success(),
            "failed to disable GSO on guest veth {guest_dev} ({}): stdout={}, stderr={}",
            fallback.status,
            String::from_utf8_lossy(&fallback.stdout),
            String::from_utf8_lossy(&fallback.stderr)
        );
    }

    let _root_guard = NetNS::new(Some(ROOT_NETNS_NAME.to_owned())).guard();
    let host_dev = get_host_veth_name(netns_name);
    let host_ethtool_ok = std::process::Command::new("ethtool")
        .args(["-K", host_dev, "gso", "off", "gro", "off"])
        .output()
        .is_ok_and(|out| out.status.success());
    if host_ethtool_ok {
        let _ = std::process::Command::new("ethtool")
            .args(["-K", host_dev, "tx-udp-segmentation", "off"])
            .output();
    } else {
        let fallback = std::process::Command::new("ip")
            .args(["link", "set", "dev", host_dev, "gso_max_segs", "1"])
            .output()
            .expect("failed to execute fallback `ip link set gso_max_segs 1` on host veth");
        assert!(
            fallback.status.success(),
            "failed to disable GSO on host veth {host_dev} ({}): stdout={}, stderr={}",
            fallback.status,
            String::from_utf8_lossy(&fallback.stdout),
            String::from_utf8_lossy(&fallback.stderr)
        );
    }
}

fn apply_host_netem_qdisc(netns_name: &str, netem_args: &[&str]) {
    NETEM_MODPROBE.call_once(|| {
        let _ = std::process::Command::new("modprobe")
            .arg("sch_netem")
            .output();
    });
    let _root_guard = NetNS::new(Some(ROOT_NETNS_NAME.to_owned())).guard();
    let host_dev = get_host_veth_name(netns_name);
    let mut args = vec!["qdisc", "replace", "dev", host_dev, "root", "netem"];
    args.extend_from_slice(netem_args);
    let output = std::process::Command::new("tc")
        .args(&args)
        .output()
        .unwrap_or_else(|err| panic!("failed to execute `tc {:?}`: {err}", args));
    assert!(
        output.status.success(),
        "`tc {:?}` failed ({}): stdout={}, stderr={}",
        args,
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn read_host_netem_sent_and_dropped(netns_name: &str) -> (u64, u64) {
    let _root_guard = NetNS::new(Some(ROOT_NETNS_NAME.to_owned())).guard();
    let host_dev = get_host_veth_name(netns_name);
    let output = std::process::Command::new("tc")
        .args(["-s", "qdisc", "show", "dev", host_dev])
        .output()
        .expect("failed to execute `tc -s qdisc show`");
    assert!(
        output.status.success(),
        "`tc -s qdisc show` failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut sent_pkts = 0u64;
    let mut dropped_pkts = 0u64;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Sent ") {
            // Format: "Sent <bytes> bytes <pkts> pkt (dropped <dropped>, overlimits ...)"
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            if tokens.len() >= 4 && tokens[1] == "bytes" && tokens[3] == "pkt" {
                sent_pkts = tokens[2].parse().unwrap_or(0);
            }
            if let Some(after_drop) = rest.split("dropped ").nth(1) {
                let digits: String = after_drop
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                dropped_pkts = digits.parse().unwrap_or(0);
            }
            break;
        }
    }
    (sent_pkts, dropped_pkts)
}

fn setup_symmetric_150ms_two_node_netns() -> TestNetwork {
    let mut network = TestNetwork::new();
    network.create_namespace("net_a", "192.0.2.1/24", "2001:db8:1::1/64");
    network.create_namespace("net_b", "192.0.2.2/24", "2001:db8:1::2/64");
    network.create_bridge("br_a");
    network.add_to_bridge("br_a", "net_a");
    network.add_to_bridge("br_a", "net_b");

    apply_netem_qdisc(
        network.namespace("net_a"),
        &["limit", "10000", "delay", "75ms"],
    );
    apply_netem_qdisc(
        network.namespace("net_b"),
        &["limit", "10000", "delay", "75ms"],
    );
    network
}

fn apply_tbf_fq_codel_and_host_netem_qdisc(
    netns_name: &str,
    rate: &str,
    burst: &str,
    tbf_latency: &str,
    delay: &str,
) {
    TBF_MODPROBE.call_once(|| {
        let _ = std::process::Command::new("modprobe")
            .arg("sch_tbf")
            .output();
    });
    FQ_CODEL_MODPROBE.call_once(|| {
        let _ = std::process::Command::new("modprobe")
            .arg("sch_fq_codel")
            .output();
    });
    NETEM_MODPROBE.call_once(|| {
        let _ = std::process::Command::new("modprobe")
            .arg("sch_netem")
            .output();
    });

    let dev = format!("veth_{netns_name}_g");
    let tbf_args = [
        "netns",
        "exec",
        netns_name,
        "tc",
        "qdisc",
        "replace",
        "dev",
        &dev,
        "root",
        "handle",
        "1:",
        "tbf",
        "rate",
        rate,
        "burst",
        burst,
        "latency",
        tbf_latency,
    ];
    let tbf_out = std::process::Command::new("ip")
        .args(tbf_args)
        .output()
        .unwrap_or_else(|err| panic!("failed to execute `ip {:?}`: {err}", tbf_args));
    assert!(
        tbf_out.status.success(),
        "`ip {:?}` failed ({}): stdout={}, stderr={}",
        tbf_args,
        tbf_out.status,
        String::from_utf8_lossy(&tbf_out.stdout),
        String::from_utf8_lossy(&tbf_out.stderr)
    );

    let fq_args = [
        "netns", "exec", netns_name, "tc", "qdisc", "replace", "dev", &dev, "parent", "1:1",
        "handle", "10:", "fq_codel", "target", "15ms", "interval", "100ms",
    ];
    match std::process::Command::new("ip").args(fq_args).output() {
        Ok(fq_out) if fq_out.status.success() => {}
        Ok(fq_out) => {
            eprintln!(
                "warning: `ip {:?}` failed ({}), continuing with tbf fifo: stdout={}, stderr={}",
                fq_args,
                fq_out.status,
                String::from_utf8_lossy(&fq_out.stdout),
                String::from_utf8_lossy(&fq_out.stderr)
            );
        }
        Err(err) => {
            eprintln!(
                "warning: failed to execute `ip {:?}` ({err}), continuing with tbf fifo",
                fq_args
            );
        }
    }

    let _root_guard = NetNS::new(Some(ROOT_NETNS_NAME.to_owned())).guard();
    let host_dev = get_host_veth_name(netns_name);
    let netem_args = [
        "qdisc", "replace", "dev", host_dev, "root", "netem", "limit", "10000", "delay", delay,
    ];
    let netem_out = std::process::Command::new("tc")
        .args(netem_args)
        .output()
        .unwrap_or_else(|err| panic!("failed to execute `tc {:?}`: {err}", netem_args));
    assert!(
        netem_out.status.success(),
        "`tc {:?}` failed ({}): stdout={}, stderr={}",
        netem_args,
        netem_out.status,
        String::from_utf8_lossy(&netem_out.stdout),
        String::from_utf8_lossy(&netem_out.stderr)
    );
}

fn setup_20mbps_150ms_two_node_netns() -> TestNetwork {
    let mut network = TestNetwork::new();
    network.create_namespace("net_a", "192.0.2.1/24", "2001:db8:1::1/64");
    network.create_namespace("net_b", "192.0.2.2/24", "2001:db8:1::2/64");
    network.create_bridge("br_a");
    network.add_to_bridge("br_a", "net_a");
    network.add_to_bridge("br_a", "net_b");

    apply_tbf_fq_codel_and_host_netem_qdisc(
        network.namespace("net_a"),
        "20mbit",
        "64kb",
        "100ms",
        "75ms",
    );
    apply_tbf_fq_codel_and_host_netem_qdisc(
        network.namespace("net_b"),
        "20mbit",
        "64kb",
        "100ms",
        "75ms",
    );
    network
}

fn setup_symmetric_150ms_three_node_netns() -> TestNetwork {
    let mut network = TestNetwork::new();
    network.create_namespace("net_a", "192.0.2.1/24", "2001:db8:1::1/64");
    network.create_namespace("net_b", "192.0.2.2/24", "2001:db8:1::2/64");
    network.create_namespace("net_c", "192.0.2.3/24", "2001:db8:1::3/64");
    network.create_bridge("br_a");
    network.add_to_bridge("br_a", "net_a");
    network.add_to_bridge("br_a", "net_b");
    network.add_to_bridge("br_a", "net_c");

    apply_netem_qdisc(
        network.namespace("net_a"),
        &["limit", "10000", "delay", "75ms"],
    );
    apply_netem_qdisc(
        network.namespace("net_b"),
        &["limit", "10000", "delay", "75ms"],
    );
    apply_netem_qdisc(
        network.namespace("net_c"),
        &["limit", "10000", "delay", "75ms"],
    );
    network
}

fn build_netns_toml(
    inst_name: &str,
    netns: &str,
    network_name: &str,
    overlay_ipv4: &str,
    listeners: Vec<url::Url>,
    no_tun: bool,
    configure_flags: impl FnOnce(&mut crate::proto::common::Flags),
) -> TomlConfigLoader {
    let config = TomlConfigLoader::default();
    config.set_inst_name(inst_name.to_owned());
    config.set_netns(Some(netns.to_owned()));
    config.set_network_identity(NetworkIdentity::new(
        network_name.to_owned(),
        "hbdp-netns-secret".to_owned(),
    ));
    config.set_ipv4(Some(overlay_ipv4.parse().unwrap()));
    config.set_ipv6(None);
    config.set_dhcp(false);
    config.set_listeners(listeners);
    config.set_socks5_portal(None);
    config.set_stun_servers(Some(Vec::new()));
    config.set_stun_servers_v6(Some(Vec::new()));
    config.set_tcp_stun_servers(Some(Vec::new()));

    let mut flags = config.get_flags();
    flags.no_tun = no_tun;
    flags.use_smoltcp = no_tun;
    flags.enable_ipv6 = false;
    flags.bind_device = false;
    flags.disable_upnp = true;
    flags.disable_p2p = true;
    flags.disable_tcp_hole_punching = true;
    flags.disable_udp_hole_punching = true;
    flags.disable_sym_hole_punching = true;
    configure_flags(&mut flags);
    config.set_flags(flags);
    config
}

fn first_listener_of_scheme(core: &Arc<NativeCoreInstance>, scheme: &str) -> url::Url {
    core.running_listeners()
        .into_iter()
        .find(|u| u.scheme() == scheme)
        .unwrap_or_else(|| {
            panic!(
                "expected running listener for scheme {scheme}, got {:?}",
                core.running_listeners()
            )
        })
}

async fn wait_direct_scheme_and_cost1(
    core: &Arc<NativeCoreInstance>,
    target_peer_id: PeerId,
    expected_scheme: &str,
    expected_l4_mux: Option<bool>,
) {
    wait_for_condition_named(
        || async {
            let has_conn = core.peer_snapshots().await.into_iter().any(|p| {
                p.peer_id == target_peer_id
                    && p.conns.iter().any(|c| {
                        c.tunnel
                            .as_ref()
                            .is_some_and(|t| t.tunnel_type == expected_scheme)
                            && c.stats.as_ref().is_some_and(|s| s.latency_us > 0)
                    })
            });
            let has_route = core.route_snapshots().await.into_iter().any(|r| {
                r.peer_id == target_peer_id
                    && r.cost == 1
                    && expected_l4_mux.is_none_or(|expected| {
                        r.feature_flag
                            .as_ref()
                            .is_some_and(|flag| flag.l4_mux == expected)
                    })
            });
            has_conn && has_route
        },
        Duration::from_secs(20),
        &format!("direct {expected_scheme} connection and cost-1 route to {target_peer_id}"),
    )
    .await;
}

async fn wait_tun_ipv4_ready(net_ns: &NetNS, overlay_ip: IpAddr) {
    wait_for_condition_named(
        || {
            let net_ns = net_ns.clone();
            async move { net_ns.run(|| std::net::TcpListener::bind((overlay_ip, 0)).is_ok()) }
        },
        Duration::from_secs(10),
        &format!("TUN IPv4 {overlay_ip} bound in NetNS"),
    )
    .await;
}

fn metric_sum(core: &Arc<NativeCoreInstance>, name: MetricName) -> u64 {
    core.metric_snapshots()
        .into_iter()
        .filter(|m| m.name == name)
        .map(|m| m.value)
        .sum()
}

fn assert_zero_internal_drops(core: &Arc<NativeCoreInstance>, label: &str) {
    assert_eq!(
        metric_sum(core, MetricName::NicChannelDrops),
        0,
        "{label}: expected NicChannelDrops == 0"
    );
    assert_eq!(
        metric_sum(core, MetricName::MpscExpiredDrops),
        0,
        "{label}: expected MpscExpiredDrops == 0"
    );
    assert_eq!(
        metric_sum(core, MetricName::UdpSessionDrops),
        0,
        "{label}: expected UdpSessionDrops == 0"
    );
}

#[inline]
fn bulk_pattern_byte(offset: usize) -> u8 {
    ((offset.wrapping_mul(131)) ^ (offset >> 7).wrapping_mul(17) ^ 0x5a) as u8
}

async fn spawn_tcp_bulk_verify_server(
    net_ns: NetNS,
    bind_ip: IpAddr,
    expected_client_ip: Option<IpAddr>,
    expected_len: usize,
    label: &str,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let std_listener = net_ns
        .run(|| std::net::TcpListener::bind((bind_ip, 0)))
        .unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let listener = TcpListener::from_std(std_listener).unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_label = label.to_owned();

    let handle = tokio::spawn(async move {
        let (mut stream, peer_addr) = listener.accept().await.unwrap();
        if let Some(expected_ip) = expected_client_ip {
            assert_eq!(
                peer_addr.ip(),
                expected_ip,
                "{srv_label}: unexpected peer IP {peer_addr}"
            );
        }
        let mut buf = vec![0u8; 64 * 1024];
        let mut received = 0usize;
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            for (i, &b) in buf[..n].iter().enumerate() {
                let expected = bulk_pattern_byte(received + i);
                assert_eq!(
                    b,
                    expected,
                    "{srv_label}: TCP bulk corruption at offset {}",
                    received + i
                );
            }
            received += n;
        }
        assert_eq!(
            received, expected_len,
            "{srv_label}: TCP bulk length mismatch: got {received}, expected {expected_len}"
        );
        stream.write_all(b"OK").await.unwrap();
        stream.flush().await.unwrap();
        let _ = stream.shutdown().await;
    });

    (addr, handle)
}

async fn send_bulk_tcp_and_wait_ok(mut stream: TcpStream, total_bytes: usize, label: &str) {
    let mut chunk = vec![0u8; 64 * 1024];
    let mut sent = 0usize;
    while sent < total_bytes {
        let len = (total_bytes - sent).min(chunk.len());
        for (i, byte) in chunk[..len].iter_mut().enumerate() {
            *byte = bulk_pattern_byte(sent + i);
        }
        stream.write_all(&chunk[..len]).await.unwrap_or_else(|e| {
            panic!("{label}: TCP write failed at offset {sent}: {e}");
        });
        sent += len;
    }
    stream.flush().await.unwrap();
    stream.shutdown().await.unwrap();

    let mut ack = [0u8; 2];
    stream.read_exact(&mut ack).await.unwrap_or_else(|e| {
        panic!("{label}: failed reading server OK ack: {e}");
    });
    assert_eq!(&ack, b"OK", "{label}: unexpected TCP ack bytes");
}

async fn run_udp_burst_over_tun(
    net_a: &NetNS,
    src_ip: IpAddr,
    net_b: &NetNS,
    dst_ip: IpAddr,
    label: &str,
) {
    let std_srv = net_b
        .run(|| std::net::UdpSocket::bind((dst_ip, 0)))
        .unwrap();
    std_srv.set_nonblocking(true).unwrap();
    let _ = socket2::SockRef::from(&std_srv).set_recv_buffer_size(2 * 1024 * 1024);
    let srv_sock = UdpSocket::from_std(std_srv).unwrap();
    let dst_addr = srv_sock.local_addr().unwrap();

    let std_cli = net_a
        .run(|| std::net::UdpSocket::bind((src_ip, 0)))
        .unwrap();
    std_cli.set_nonblocking(true).unwrap();
    let _ = socket2::SockRef::from(&std_cli).set_send_buffer_size(2 * 1024 * 1024);
    let cli_sock = UdpSocket::from_std(std_cli).unwrap();

    let recv_label = label.to_owned();
    let recv_task = tokio::spawn(async move {
        let mut seen = vec![false; UDP_BURST_COUNT];
        let mut unique_count = 0usize;
        let mut buf = vec![0u8; 4096];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while unique_count < UDP_BURST_COUNT {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            match tokio::time::timeout(deadline - now, srv_sock.readable()).await {
                Ok(Ok(())) => loop {
                    match srv_sock.try_recv_from(&mut buf) {
                        Ok((n, peer)) => {
                            assert_eq!(
                                peer.ip(),
                                src_ip,
                                "{recv_label}: unexpected UDP src {peer}"
                            );
                            assert!(n >= 8, "{recv_label}: truncated UDP packet len={n}");
                            let seq = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
                            let expected_len =
                                u32::from_le_bytes(buf[4..8].try_into().unwrap()) as usize;
                            assert_eq!(
                                n, expected_len,
                                "{recv_label}: UDP packet boundary corruption on seq={seq}: got {n}, expected {expected_len}"
                            );
                            assert!(
                                seq < UDP_BURST_COUNT,
                                "{recv_label}: out-of-range UDP seq={seq}"
                            );
                            for (i, &b) in buf[8..n].iter().enumerate() {
                                let expected = ((seq.wrapping_mul(29) + i.wrapping_mul(13) + 0x3c)
                                    & 0xff) as u8;
                                assert_eq!(
                                    b, expected,
                                    "{recv_label}: UDP payload corruption at seq={seq}, offset={i}"
                                );
                            }
                            if !seen[seq] {
                                seen[seq] = true;
                                unique_count += 1;
                                if unique_count >= UDP_BURST_COUNT {
                                    break;
                                }
                            }
                        }
                        Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(err) => panic!("{recv_label}: UDP recv_from failed: {err}"),
                    }
                },
                Ok(Err(err)) => panic!("{recv_label}: UDP readable failed: {err}"),
                Err(_) => break,
            }
        }
        assert_eq!(
            unique_count, UDP_BURST_COUNT,
            "{recv_label}: UDP burst drop detected: received {unique_count}/{UDP_BURST_COUNT}"
        );
    });

    for seq in 0..UDP_BURST_COUNT {
        let pkt_len = 512 + (seq % 256);
        let mut pkt = vec![0u8; pkt_len];
        pkt[0..4].copy_from_slice(&(seq as u32).to_le_bytes());
        pkt[4..8].copy_from_slice(&(pkt_len as u32).to_le_bytes());
        for (i, byte) in pkt[8..].iter_mut().enumerate() {
            *byte = ((seq.wrapping_mul(29) + i.wrapping_mul(13) + 0x3c) & 0xff) as u8;
        }
        cli_sock.send_to(&pkt, dst_addr).await.unwrap_or_else(|e| {
            panic!("{label}: UDP send_to failed at seq={seq}: {e}");
        });
        if (seq + 1).is_multiple_of(32) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    recv_task.await.unwrap();
}

async fn run_high_bdp_150ms_tun_bulk_tcp_and_udp_burst(
    scheme: &str,
    hy2_profile: &str,
    stealth_mode: &str,
    transport_priority: &str,
    quic_tx_mbps: u32,
    quic_rx_mbps: u32,
) {
    crate::utils::init_crypto_provider();
    let network = setup_symmetric_150ms_two_node_netns();
    let process_runtime = CoreProcessRuntime::new();
    let label = format!("{scheme}({hy2_profile}/{stealth_mode}/tx={quic_tx_mbps})");
    let net_name = format!("hbdp-{scheme}-{hy2_profile}-{stealth_mode}-{quic_tx_mbps}");

    let configure_common = |flags: &mut crate::proto::common::Flags| {
        flags.transport_priority = transport_priority.to_owned();
        if !hy2_profile.is_empty() {
            flags.quic_hy2_profile = hy2_profile.to_owned();
        }
        if !stealth_mode.is_empty() {
            flags.stealth_mode = stealth_mode.to_owned();
        }
        flags.quic_tx_mbps = quic_tx_mbps;
        flags.quic_rx_mbps = quic_rx_mbps;
    };

    let mut node_a = Instance::new_with_process_runtime(
        build_netns_toml(
            "hbdp-a",
            network.namespace("net_a"),
            &net_name,
            "198.51.100.1/24",
            Vec::new(),
            false,
            configure_common,
        ),
        process_runtime.clone(),
    );
    let mut node_b = Instance::new_with_process_runtime(
        build_netns_toml(
            "hbdp-b",
            network.namespace("net_b"),
            &net_name,
            "198.51.100.2/24",
            vec![format!("{scheme}://192.0.2.2:0").parse().unwrap()],
            false,
            configure_common,
        ),
        process_runtime,
    );

    node_a.run().await.unwrap();
    node_b.run().await.unwrap();

    let core_a = node_a.get_core_instance();
    let core_b = node_b.get_core_instance();
    let dial_url = first_listener_of_scheme(&core_b, scheme);
    node_a.add_connector_url(dial_url);

    wait_direct_scheme_and_cost1(&core_a, node_b.peer_id(), scheme, None).await;
    wait_direct_scheme_and_cost1(&core_b, node_a.peer_id(), scheme, None).await;

    let net_a = NetNS::new(Some(network.namespace("net_a").to_owned()));
    let net_b = NetNS::new(Some(network.namespace("net_b").to_owned()));
    let ip_a: IpAddr = "198.51.100.1".parse().unwrap();
    let ip_b: IpAddr = "198.51.100.2".parse().unwrap();
    wait_tun_ipv4_ready(&net_a, ip_a).await;
    wait_tun_ipv4_ready(&net_b, ip_b).await;

    // 1. 4 MiB TCP bulk transfer across 150 ms RTT TUN datapath.
    let (srv_addr, srv_task) =
        spawn_tcp_bulk_verify_server(net_b.clone(), ip_b, Some(ip_a), BULK_TCP_BYTES, &label).await;

    tokio::time::timeout(TRANSFER_TIMEOUT, async {
        let stream = net_a
            .run_async(|| TcpStream::connect(srv_addr))
            .await
            .unwrap_or_else(|e| panic!("{label}: TCP connect to {srv_addr} failed: {e}"));
        send_bulk_tcp_and_wait_ok(stream, BULK_TCP_BYTES, &label).await;
        srv_task.await.unwrap();
    })
    .await
    .unwrap_or_else(|_| panic!("{label}: 4 MiB TCP bulk transfer over 150ms RTT timed out"));

    // 2. >512 packet (600 packets) UDP burst verifying zero silent drops and exact packet boundaries.
    run_udp_burst_over_tun(&net_a, ip_a, &net_b, ip_b, &label).await;

    let expect_wan_tun_l4_mux =
        (scheme == "quic-hy2" && hy2_profile != "hybrid-stream") || scheme == "tls-stealth";
    let metrics_a = core_a.l4_mux_metrics();
    let metrics_b = core_b.l4_mux_metrics();
    if expect_wan_tun_l4_mux {
        assert!(
            metrics_a.streams_opened >= 1 && metrics_b.streams_opened >= 1,
            "{label}: expected transparent WAN TUN L4Mux activation on 150ms link, got a={metrics_a:?}, b={metrics_b:?}"
        );
    } else {
        assert_eq!(
            metrics_a.streams_opened, 0,
            "{label}: expected L3 TUN path without transparent L4Mux, got a={metrics_a:?}"
        );
    }

    assert_zero_internal_drops(&core_a, &format!("{label} node_a"));
    assert_zero_internal_drops(&core_b, &format!("{label} node_b"));

    drop(core_a);
    drop(core_b);
    drop_insts(vec![node_a, node_b]).await;
}

#[rstest]
#[case("quic-hy2", "jitter-bbr", "h3", "auto")]
#[case("quic-hy2", "hybrid-stream", "h3", "auto")]
#[case("quic-hy2", "jitter-bbr", "salamander", "auto")]
#[case("tls-stealth", "", "", "auto")]
#[case("quic", "", "", "compatibility-first")]
#[case("tcp", "", "", "compatibility-first")]
#[case("udp", "", "", "compatibility-first")]
#[case("ws", "", "", "compatibility-first")]
#[case("wss", "", "", "compatibility-first")]
#[case("wg", "", "", "compatibility-first")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn high_bdp_150ms_tun_bulk_tcp_and_udp_burst(
    #[case] scheme: &str,
    #[case] hy2_profile: &str,
    #[case] stealth_mode: &str,
    #[case] transport_priority: &str,
) {
    run_high_bdp_150ms_tun_bulk_tcp_and_udp_burst(
        scheme,
        hy2_profile,
        stealth_mode,
        transport_priority,
        0,
        0,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn high_bdp_150ms_quic_hy2_brutal_test() {
    run_high_bdp_150ms_tun_bulk_tcp_and_udp_burst(
        "quic-hy2",
        "jitter-brutal",
        "h3",
        "auto",
        100,
        100,
    )
    .await;
}

struct NoTunCoreNode {
    instance: Arc<NativeCoreInstance>,
    _packet_rx: mpsc::Receiver<Vec<u8>>,
}

impl NoTunCoreNode {
    fn peer_id(&self) -> PeerId {
        self.instance.peer_id()
    }
}

async fn start_no_tun_core_node(
    process_runtime: Arc<CoreProcessRuntime>,
    toml_config: TomlConfig,
    l4_mux_enabled: bool,
) -> NoTunCoreNode {
    let global_ctx = Arc::new(GlobalCtx::new(toml_config.clone()));
    let (packet_tx, packet_rx) = mpsc::channel(256);
    let mut adapters = runtime_core_host_adapters(global_ctx, process_runtime, Arc::new(packet_tx));
    adapters.config.l4_mux_enabled = l4_mux_enabled;
    adapters.proxy_cidr_monitor_enabled = false;

    let instance = NativeCoreInstance::from_toml(toml_config, adapters)
        .expect("high-BDP no-tun NativeCoreInstance should build cleanly");
    instance.start().await.unwrap();
    NoTunCoreNode {
        instance,
        _packet_rx: packet_rx,
    }
}

async fn socks5_connect_in_ns(
    net_ns: &NetNS,
    socks_addr: SocketAddr,
    target: SocketAddr,
) -> Result<TcpStream, u8> {
    let mut stream = net_ns
        .run_async(|| TcpStream::connect(socks_addr))
        .await
        .unwrap();
    stream.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut method = [0u8; 2];
    stream.read_exact(&mut method).await.unwrap();
    assert_eq!(method, [0x05, 0x00]);

    let IpAddr::V4(v4) = target.ip() else {
        panic!("expected IPv4 target");
    };
    let mut req = Vec::with_capacity(10);
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x01]);
    req.extend_from_slice(&v4.octets());
    req.extend_from_slice(&target.port().to_be_bytes());
    stream.write_all(&req).await.unwrap();

    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await.unwrap();
    assert_eq!(head[0], 0x05);
    let reply_code = head[1];
    match head[3] {
        0x01 => {
            let mut octets = [0u8; 4];
            stream.read_exact(&mut octets).await.unwrap();
        }
        0x04 => {
            let mut octets = [0u8; 16];
            stream.read_exact(&mut octets).await.unwrap();
        }
        other => panic!("unexpected SOCKS5 reply ATYP {other}"),
    }
    let mut port_buf = [0u8; 2];
    stream.read_exact(&mut port_buf).await.unwrap();

    if reply_code == 0x00 {
        Ok(stream)
    } else {
        Err(reply_code)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn no_tun_l4_mux_and_smoltcp_high_bdp_150ms_rtt_and_rst_test() {
    crate::utils::init_crypto_provider();
    let network = setup_symmetric_150ms_three_node_netns();
    let process_runtime = CoreProcessRuntime::new();

    let net_a = NetNS::new(Some(network.namespace("net_a").to_owned()));
    let net_b = NetNS::new(Some(network.namespace("net_b").to_owned()));
    let net_c = NetNS::new(Some(network.namespace("net_c").to_owned()));

    let socks_port_a = net_a.run(|| {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    });
    let socks_addr_a: SocketAddr = format!("127.0.0.1:{socks_port_a}").parse().unwrap();

    let toml_a = build_netns_toml(
        "notun-a",
        network.namespace("net_a"),
        "hbdp-notun-mesh",
        "198.51.100.1/24",
        Vec::new(),
        true,
        |flags| {
            flags.transport_priority = "auto".to_owned();
        },
    );
    toml_a.set_socks5_portal(Some(format!("socks5://{socks_addr_a}").parse().unwrap()));

    let toml_b = build_netns_toml(
        "notun-b",
        network.namespace("net_b"),
        "hbdp-notun-mesh",
        "198.51.100.2/24",
        vec!["quic-hy2://192.0.2.2:0".parse().unwrap()],
        true,
        |flags| {
            flags.transport_priority = "auto".to_owned();
        },
    );

    let toml_c = build_netns_toml(
        "notun-c",
        network.namespace("net_c"),
        "hbdp-notun-mesh",
        "198.51.100.3/24",
        vec!["quic-hy2://192.0.2.3:0".parse().unwrap()],
        true,
        |flags| {
            flags.transport_priority = "auto".to_owned();
        },
    );

    let node_a = start_no_tun_core_node(process_runtime.clone(), toml_a, true).await;
    let node_b = start_no_tun_core_node(process_runtime.clone(), toml_b, true).await;
    let node_c = start_no_tun_core_node(process_runtime, toml_c, false).await;

    node_a
        .instance
        .add_connector(first_listener_of_scheme(&node_b.instance, "quic-hy2"))
        .unwrap();
    node_a
        .instance
        .add_connector(first_listener_of_scheme(&node_c.instance, "quic-hy2"))
        .unwrap();

    wait_direct_scheme_and_cost1(&node_a.instance, node_b.peer_id(), "quic-hy2", Some(true)).await;
    wait_direct_scheme_and_cost1(&node_a.instance, node_c.peer_id(), "quic-hy2", Some(false)).await;

    // 1. 4 MiB TCP transfer over L4Mux (`node_a` -> `node_b`) at 150 ms RTT.
    let (srv_b_addr, srv_b_task) = spawn_tcp_bulk_verify_server(
        net_b.clone(),
        Ipv4Addr::LOCALHOST.into(),
        None,
        BULK_TCP_BYTES,
        "L4Mux 150ms",
    )
    .await;
    let target_b: SocketAddr = format!("198.51.100.2:{}", srv_b_addr.port())
        .parse()
        .unwrap();

    tokio::time::timeout(TRANSFER_TIMEOUT, async {
        let stream = socks5_connect_in_ns(&net_a, socks_addr_a, target_b)
            .await
            .expect("SOCKS5 CONNECT via L4Mux must succeed");
        send_bulk_tcp_and_wait_ok(stream, BULK_TCP_BYTES, "L4Mux 150ms").await;
        srv_b_task.await.unwrap();
    })
    .await
    .expect("L4Mux 4 MiB transfer over 150 ms RTT timed out");

    let l4_metrics = node_a.instance.l4_mux_metrics();
    assert!(
        l4_metrics.streams_opened >= 1,
        "expected L4Mux stream opened: {l4_metrics:?}"
    );
    assert_eq!(
        l4_metrics.fallbacks_to_smoltcp, 0,
        "unexpected smoltcp fallback: {l4_metrics:?}"
    );

    // 2. 4 MiB TCP transfer over `--no-tun` `smoltcp` (`node_a` -> `node_c`, l4_mux=false) at 150 ms RTT.
    let streams_before_smoltcp = l4_metrics.streams_opened;
    let (srv_c_addr, srv_c_task) = spawn_tcp_bulk_verify_server(
        net_c.clone(),
        Ipv4Addr::LOCALHOST.into(),
        None,
        BULK_TCP_BYTES,
        "smoltcp 150ms",
    )
    .await;
    let target_c: SocketAddr = format!("198.51.100.3:{}", srv_c_addr.port())
        .parse()
        .unwrap();

    tokio::time::timeout(TRANSFER_TIMEOUT, async {
        let stream = socks5_connect_in_ns(&net_a, socks_addr_a, target_c)
            .await
            .expect("SOCKS5 CONNECT via smoltcp must succeed");
        send_bulk_tcp_and_wait_ok(stream, BULK_TCP_BYTES, "smoltcp 150ms").await;
        srv_c_task.await.unwrap();
    })
    .await
    .expect("smoltcp 4 MiB transfer over 150 ms RTT timed out");

    assert_eq!(
        node_a.instance.l4_mux_metrics().streams_opened,
        streams_before_smoltcp,
        "non-L4Mux peer C must use smoltcp rather than opening L4Mux streams"
    );

    // 3a. `L4Mux` (`node_b`) immediate ConnectionRefused (`0x05`) verification on closed port.
    let closed_b_port = net_b.run(|| {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    });
    let closed_target_b: SocketAddr = format!("198.51.100.2:{closed_b_port}").parse().unwrap();
    let started_b = Instant::now();
    let err_code = tokio::time::timeout(
        Duration::from_secs(5),
        socks5_connect_in_ns(&net_a, socks_addr_a, closed_target_b),
    )
    .await
    .expect("L4Mux closed-port connect hung instead of failing immediately with ConnectionRefused")
    .expect_err("connecting to closed L4Mux port must fail with SOCKS5 ConnectionRefused");
    assert_eq!(
        err_code,
        0x05,
        "expected SOCKS5 ConnectionRefused (0x05) from L4Mux, got {err_code:#x} in {:?}",
        started_b.elapsed()
    );

    // 3b. `smoltcp` (`node_c`) closed-port prompt termination verification (returns `0x05` or eager-SYN FIN/RST within 5s).
    let closed_c_port = net_c.run(|| {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    });
    let closed_target_c: SocketAddr = format!("198.51.100.3:{closed_c_port}").parse().unwrap();
    let started_c = Instant::now();
    let connect_res = tokio::time::timeout(
        Duration::from_secs(5),
        socks5_connect_in_ns(&net_a, socks_addr_a, closed_target_c),
    )
    .await
    .expect("smoltcp closed-port connect hung instead of failing or closing promptly");
    match connect_res {
        Err(code) => assert_eq!(
            code,
            0x05,
            "expected SOCKS5 ConnectionRefused (0x05) on smoltcp RST, got {code:#x} in {:?}",
            started_c.elapsed()
        ),
        Ok(mut stream) => {
            let mut buf = [0u8; 64];
            let read_res = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
                .await
                .expect("smoltcp eager-SYN stream hung instead of closing on closed remote port");
            match read_res {
                Ok(0) => {}
                Ok(n) => panic!(
                    "expected immediate EOF/RST on closed smoltcp port, unexpectedly read {n} bytes"
                ),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::ConnectionAborted
                    ) => {}
                Err(err) => {
                    panic!("unexpected IO error on closed smoltcp port after eager SYN: {err}")
                }
            }
        }
    }

    assert_zero_internal_drops(&node_a.instance, "no-tun node_a");
    assert_zero_internal_drops(&node_b.instance, "no-tun node_b");
    assert_zero_internal_drops(&node_c.instance, "no-tun node_c");

    node_c.instance.stop().await;
    node_b.instance.stop().await;
    node_a.instance.stop().await;
}

async fn socks5_udp_associate_in_ns(
    net_ns: &NetNS,
    socks_addr: SocketAddr,
) -> (TcpStream, SocketAddr) {
    let mut ctrl = net_ns
        .run_async(|| TcpStream::connect(socks_addr))
        .await
        .unwrap();
    ctrl.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut method = [0u8; 2];
    ctrl.read_exact(&mut method).await.unwrap();
    assert_eq!(method, [0x05, 0x00]);

    ctrl.write_all(&[0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
        .unwrap();

    let mut head = [0u8; 4];
    ctrl.read_exact(&mut head).await.unwrap();
    assert_eq!(head[0], 0x05);
    assert_eq!(head[1], 0x00, "UDP ASSOCIATE failed with reply {}", head[1]);
    let ip = match head[3] {
        0x01 => {
            let mut octets = [0u8; 4];
            ctrl.read_exact(&mut octets).await.unwrap();
            let v4 = Ipv4Addr::from(octets);
            if v4.is_unspecified() {
                socks_addr.ip()
            } else {
                IpAddr::V4(v4)
            }
        }
        0x04 => {
            let mut octets = [0u8; 16];
            ctrl.read_exact(&mut octets).await.unwrap();
            IpAddr::V6(std::net::Ipv6Addr::from(octets))
        }
        other => panic!("unexpected SOCKS5 UDP ASSOCIATE reply ATYP {other}"),
    };
    let mut port_buf = [0u8; 2];
    ctrl.read_exact(&mut port_buf).await.unwrap();
    (ctrl, SocketAddr::new(ip, u16::from_be_bytes(port_buf)))
}

fn encode_socks5_udp_frame(dst: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let IpAddr::V4(v4) = dst.ip() else {
        panic!("expected IPv4 UDP target");
    };
    let mut out = Vec::with_capacity(10 + payload.len());
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    out.extend_from_slice(&v4.octets());
    out.extend_from_slice(&dst.port().to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn decode_socks5_udp_frame(frame: &[u8]) -> (SocketAddr, &[u8]) {
    assert!(frame.len() >= 10, "short SOCKS5 UDP frame {}", frame.len());
    assert_eq!(&frame[..3], &[0x00, 0x00, 0x00]);
    assert_eq!(frame[3], 0x01, "expected IPv4 SOCKS5 UDP frame");
    let ip = Ipv4Addr::new(frame[4], frame[5], frame[6], frame[7]);
    let port = u16::from_be_bytes([frame[8], frame[9]]);
    (SocketAddr::new(IpAddr::V4(ip), port), &frame[10..])
}

async fn spawn_udp_echo_server_in_ns(net_ns: &NetNS) -> (u16, tokio::task::JoinHandle<()>) {
    let std_sock = net_ns
        .run(|| std::net::UdpSocket::bind("127.0.0.1:0"))
        .unwrap();
    std_sock.set_nonblocking(true).unwrap();
    let sock = UdpSocket::from_std(std_sock).unwrap();
    let port = sock.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let mut buf = vec![0u8; 65_536];
        loop {
            let Ok((len, peer)) = sock.recv_from(&mut buf).await else {
                break;
            };
            if sock.send_to(&buf[..len], peer).await.is_err() {
                break;
            }
        }
    });
    (port, handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn no_tun_socks5_udp_associate_150ms_rtt_test() {
    crate::utils::init_crypto_provider();
    let network = setup_symmetric_150ms_three_node_netns();
    let process_runtime = CoreProcessRuntime::new();

    let net_a = NetNS::new(Some(network.namespace("net_a").to_owned()));
    let net_b = NetNS::new(Some(network.namespace("net_b").to_owned()));
    let net_c = NetNS::new(Some(network.namespace("net_c").to_owned()));

    let socks_port_a = net_a.run(|| {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    });
    let socks_addr_a: SocketAddr = format!("127.0.0.1:{socks_port_a}").parse().unwrap();

    let toml_a = build_netns_toml(
        "notun-udp-a",
        network.namespace("net_a"),
        "hbdp-notun-udp-mesh",
        "198.51.100.1/24",
        Vec::new(),
        true,
        |flags| {
            flags.transport_priority = "auto".to_owned();
        },
    );
    toml_a.set_socks5_portal(Some(format!("socks5://{socks_addr_a}").parse().unwrap()));

    let toml_b = build_netns_toml(
        "notun-udp-b",
        network.namespace("net_b"),
        "hbdp-notun-udp-mesh",
        "198.51.100.2/24",
        vec!["quic-hy2://192.0.2.2:0".parse().unwrap()],
        true,
        |flags| {
            flags.transport_priority = "auto".to_owned();
        },
    );

    let toml_c = build_netns_toml(
        "notun-udp-c",
        network.namespace("net_c"),
        "hbdp-notun-udp-mesh",
        "198.51.100.3/24",
        vec!["quic-hy2://192.0.2.3:0".parse().unwrap()],
        true,
        |flags| {
            flags.transport_priority = "auto".to_owned();
        },
    );

    let node_a = start_no_tun_core_node(process_runtime.clone(), toml_a, true).await;
    let node_b = start_no_tun_core_node(process_runtime.clone(), toml_b, true).await;
    let node_c = start_no_tun_core_node(process_runtime, toml_c, false).await;

    node_a
        .instance
        .add_connector(first_listener_of_scheme(&node_b.instance, "quic-hy2"))
        .unwrap();
    node_a
        .instance
        .add_connector(first_listener_of_scheme(&node_c.instance, "quic-hy2"))
        .unwrap();

    wait_direct_scheme_and_cost1(&node_a.instance, node_b.peer_id(), "quic-hy2", Some(true)).await;
    wait_direct_scheme_and_cost1(&node_a.instance, node_c.peer_id(), "quic-hy2", Some(false)).await;

    let (udp_b_port, udp_b_task) = spawn_udp_echo_server_in_ns(&net_b).await;
    let (udp_c_port, udp_c_task) = spawn_udp_echo_server_in_ns(&net_c).await;

    let (ctrl, relay_addr) = socks5_udp_associate_in_ns(&net_a, socks_addr_a).await;
    let std_cli = net_a
        .run(|| std::net::UdpSocket::bind("127.0.0.1:0"))
        .unwrap();
    std_cli.set_nonblocking(true).unwrap();
    let udp_cli = UdpSocket::from_std(std_cli).unwrap();
    let mut recv_buf = vec![0u8; 65_536];

    // 1. L4Mux SOCKS5 UDP ASSOCIATE (`node_a -> node_b`) over 150 ms RTT, including fragmented 1500B payload.
    let target_b: SocketAddr = format!("198.51.100.2:{udp_b_port}").parse().unwrap();
    for (idx, size) in [(0usize, 512usize), (1usize, 1500usize)] {
        let payload: Vec<u8> = (0..size)
            .map(|i| ((i.wrapping_mul(19) + idx * 37 + 0x41) & 0xff) as u8)
            .collect();
        let req = encode_socks5_udp_frame(target_b, &payload);
        udp_cli.send_to(&req, relay_addr).await.unwrap();
        let (n, _) =
            tokio::time::timeout(Duration::from_secs(10), udp_cli.recv_from(&mut recv_buf))
                .await
                .unwrap_or_else(|_| {
                    panic!("L4Mux SOCKS5 UDP ASSOCIATE echo (size={size}) timed out")
                })
                .unwrap();
        let (from_addr, echo) = decode_socks5_udp_frame(&recv_buf[..n]);
        assert_eq!(from_addr, target_b);
        assert_eq!(echo, payload.as_slice(), "L4Mux UDP echo mismatch");
    }

    let l4_metrics_after_b = node_a.instance.l4_mux_metrics();
    assert!(
        l4_metrics_after_b.udp_tx_packets >= 2,
        "expected L4Mux UDP packets sent to node_b: {l4_metrics_after_b:?}"
    );

    // 2. smoltcp fallback SOCKS5 UDP ASSOCIATE (`node_a -> node_c`, l4_mux=false) over 150 ms RTT.
    let target_c: SocketAddr = format!("198.51.100.3:{udp_c_port}").parse().unwrap();
    for (idx, size) in [(2usize, 512usize), (3usize, 1200usize)] {
        let payload: Vec<u8> = (0..size)
            .map(|i| ((i.wrapping_mul(23) + idx * 43 + 0x61) & 0xff) as u8)
            .collect();
        let req = encode_socks5_udp_frame(target_c, &payload);
        udp_cli.send_to(&req, relay_addr).await.unwrap();
        let (n, _) =
            tokio::time::timeout(Duration::from_secs(10), udp_cli.recv_from(&mut recv_buf))
                .await
                .unwrap_or_else(|_| {
                    panic!("smoltcp SOCKS5 UDP ASSOCIATE echo (size={size}) timed out")
                })
                .unwrap();
        let (from_addr, echo) = decode_socks5_udp_frame(&recv_buf[..n]);
        assert_eq!(from_addr, target_c);
        assert_eq!(echo, payload.as_slice(), "smoltcp UDP echo mismatch");
    }

    assert_eq!(
        node_a.instance.l4_mux_metrics().udp_tx_packets,
        l4_metrics_after_b.udp_tx_packets,
        "non-L4Mux peer C must use smoltcp rather than L4MuxUdp"
    );

    drop(ctrl);
    assert_zero_internal_drops(&node_a.instance, "notun-udp node_a");
    assert_zero_internal_drops(&node_b.instance, "notun-udp node_b");
    assert_zero_internal_drops(&node_c.instance, "notun-udp node_c");

    udp_b_task.abort();
    udp_c_task.abort();
    node_c.instance.stop().await;
    node_b.instance.stop().await;
    node_a.instance.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn multi_peer_slow_peer_isolation_150ms_rtt_test() {
    crate::utils::init_crypto_provider();
    let network = setup_symmetric_150ms_three_node_netns();
    let process_runtime = CoreProcessRuntime::new();

    let configure = |flags: &mut crate::proto::common::Flags| {
        flags.transport_priority = "compatibility-first".to_owned();
    };

    let mut node_a = Instance::new_with_process_runtime(
        build_netns_toml(
            "iso-a",
            network.namespace("net_a"),
            "hbdp-iso-mesh",
            "198.51.100.1/24",
            Vec::new(),
            false,
            configure,
        ),
        process_runtime.clone(),
    );
    let mut node_b = Instance::new_with_process_runtime(
        build_netns_toml(
            "iso-b",
            network.namespace("net_b"),
            "hbdp-iso-mesh",
            "198.51.100.2/24",
            vec!["tcp://192.0.2.2:0".parse().unwrap()],
            false,
            configure,
        ),
        process_runtime.clone(),
    );
    let mut node_c = Instance::new_with_process_runtime(
        build_netns_toml(
            "iso-c",
            network.namespace("net_c"),
            "hbdp-iso-mesh",
            "198.51.100.3/24",
            vec!["tcp://192.0.2.3:0".parse().unwrap()],
            false,
            configure,
        ),
        process_runtime,
    );

    node_a.run().await.unwrap();
    node_b.run().await.unwrap();
    node_c.run().await.unwrap();

    let core_a = node_a.get_core_instance();
    let core_b = node_b.get_core_instance();
    let core_c = node_c.get_core_instance();

    node_a.add_connector_url(first_listener_of_scheme(&core_b, "tcp"));
    node_a.add_connector_url(first_listener_of_scheme(&core_c, "tcp"));

    wait_direct_scheme_and_cost1(&core_a, node_b.peer_id(), "tcp", None).await;
    wait_direct_scheme_and_cost1(&core_a, node_c.peer_id(), "tcp", None).await;
    wait_direct_scheme_and_cost1(&core_c, node_a.peer_id(), "tcp", None).await;

    let net_a = NetNS::new(Some(network.namespace("net_a").to_owned()));
    let net_b = NetNS::new(Some(network.namespace("net_b").to_owned()));
    let net_c = NetNS::new(Some(network.namespace("net_c").to_owned()));
    let ip_a: IpAddr = "198.51.100.1".parse().unwrap();
    let ip_b: IpAddr = "198.51.100.2".parse().unwrap();
    let ip_c: IpAddr = "198.51.100.3".parse().unwrap();
    wait_tun_ipv4_ready(&net_a, ip_a).await;
    wait_tun_ipv4_ready(&net_b, ip_b).await;
    wait_tun_ipv4_ready(&net_c, ip_c).await;

    // Severely blackhole Peer B at L2 so node_a's TCP socket to Peer B stalls and saturates Peer B's MpscTunnel slots.
    apply_netem_qdisc(network.namespace("net_b"), &["loss", "100%"]);

    let (srv_c_addr, srv_c_task) = spawn_tcp_bulk_verify_server(
        net_c.clone(),
        ip_c,
        Some(ip_a),
        BULK_TCP_BYTES,
        "slow-peer-iso A<->C",
    )
    .await;

    let flood_net_a = net_a.clone();
    let flood_task = tokio::spawn(async move {
        let std_sock = flood_net_a
            .run(|| std::net::UdpSocket::bind((ip_a, 0)))
            .unwrap();
        std_sock.set_nonblocking(true).unwrap();
        let sock = UdpSocket::from_std(std_sock).unwrap();
        let dst: SocketAddr = SocketAddr::new(ip_b, 19999);
        let payload = vec![0xabu8; 1024];
        for i in 0..2500usize {
            let _ = sock.send_to(&payload, dst).await;
            if (i + 1).is_multiple_of(64) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    });

    tokio::time::timeout(TRANSFER_TIMEOUT, async {
        let stream = net_a
            .run_async(|| TcpStream::connect(srv_c_addr))
            .await
            .expect("healthy A<->C TCP connect must not stall on blackholed Peer B");
        send_bulk_tcp_and_wait_ok(stream, BULK_TCP_BYTES, "slow-peer-iso A<->C").await;
        srv_c_task.await.unwrap();
    })
    .await
    .expect("healthy A<->C 4 MiB transfer stalled/starved due to blackholed Peer B");

    run_udp_burst_over_tun(&net_a, ip_a, &net_c, ip_c, "slow-peer-iso A<->C").await;

    flood_task.await.unwrap();

    assert_zero_internal_drops(&core_a, "slow-peer-iso node_a");
    assert_zero_internal_drops(&core_c, "slow-peer-iso node_c");

    drop_insts(vec![node_a, node_b, node_c]).await;
}

async fn spawn_tcp_bulk_verify_server_timed(
    net_ns: NetNS,
    bind_ip: IpAddr,
    expected_client_ip: Option<IpAddr>,
    expected_len: usize,
    label: &str,
) -> (SocketAddr, tokio::task::JoinHandle<Duration>) {
    let std_listener = net_ns
        .run(|| std::net::TcpListener::bind((bind_ip, 0)))
        .unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let listener = TcpListener::from_std(std_listener).unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_label = label.to_owned();

    let handle = tokio::spawn(async move {
        let (mut stream, peer_addr) = listener.accept().await.unwrap();
        if let Some(expected_ip) = expected_client_ip {
            assert_eq!(
                peer_addr.ip(),
                expected_ip,
                "{srv_label}: unexpected peer IP {peer_addr}"
            );
        }
        let mut buf = vec![0u8; 64 * 1024];
        let mut received = 0usize;
        let mut first_byte_at = None;
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            if first_byte_at.is_none() {
                first_byte_at = Some(Instant::now());
            }
            for (i, &b) in buf[..n].iter().enumerate() {
                let expected = bulk_pattern_byte(received + i);
                assert_eq!(
                    b,
                    expected,
                    "{srv_label}: TCP bulk corruption at offset {}",
                    received + i
                );
            }
            received += n;
        }
        let elapsed = first_byte_at
            .expect("server must receive at least one byte")
            .elapsed();
        assert_eq!(
            received, expected_len,
            "{srv_label}: TCP bulk length mismatch: got {received}, expected {expected_len}"
        );
        stream.write_all(b"OK").await.unwrap();
        stream.flush().await.unwrap();
        let _ = stream.shutdown().await;
        elapsed
    });

    (addr, handle)
}

async fn spawn_tun_udp_echo_server(
    net_ns: &NetNS,
    bind_ip: IpAddr,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let std_sock = net_ns
        .run(|| std::net::UdpSocket::bind((bind_ip, 0)))
        .unwrap();
    std_sock.set_nonblocking(true).unwrap();
    let sock = UdpSocket::from_std(std_sock).unwrap();
    let addr = sock.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let mut buf = vec![0u8; 2048];
        loop {
            let Ok((n, peer)) = sock.recv_from(&mut buf).await else {
                break;
            };
            if sock.send_to(&buf[..n], peer).await.is_err() {
                break;
            }
        }
    });
    (addr, handle)
}

async fn measure_unloaded_udp_p50_rtt(
    cli_sock: &UdpSocket,
    srv_addr: SocketAddr,
    label: &str,
) -> Duration {
    let mut send_buf = [0u8; 64];
    let mut recv_buf = [0u8; 256];
    let mut rtts = Vec::with_capacity(20);

    for seq in 0..22u32 {
        send_buf[0..4].copy_from_slice(&seq.to_le_bytes());
        let sent_at = Instant::now();
        cli_sock.send_to(&send_buf, srv_addr).await.unwrap();
        loop {
            let (n, _) =
                tokio::time::timeout(Duration::from_secs(2), cli_sock.recv_from(&mut recv_buf))
                    .await
                    .unwrap_or_else(|_| panic!("{label}: unloaded UDP probe seq={seq} timed out"))
                    .unwrap();
            if n >= 4 && u32::from_le_bytes(recv_buf[0..4].try_into().unwrap()) == seq {
                if seq >= 2 {
                    rtts.push(sent_at.elapsed());
                }
                break;
            }
        }
    }

    rtts.sort_unstable();
    rtts[rtts.len() / 2]
}

#[rstest]
#[case("quic-hy2", "jitter-bbr", "auto")]
#[case("quic-hy2", "hybrid-stream", "auto")]
#[case("tls-stealth", "", "auto")]
#[case("tcp", "", "compatibility-first")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn netns_20mbps_150ms_loaded_latency_bounded(
    #[case] scheme: &str,
    #[case] hy2_profile: &str,
    #[case] transport_priority: &str,
) {
    use std::{
        collections::HashMap,
        sync::atomic::{AtomicBool, Ordering},
    };

    crate::utils::init_crypto_provider();
    let network = setup_20mbps_150ms_two_node_netns();
    let process_runtime = CoreProcessRuntime::new();
    let profile_tag = if hy2_profile.is_empty() {
        "default"
    } else {
        hy2_profile
    };
    let label = format!("20mbps-150ms-{scheme}({profile_tag})");
    let net_name = format!("hbdp-20m-{scheme}-{profile_tag}");

    let configure_common = |flags: &mut crate::proto::common::Flags| {
        flags.transport_priority = transport_priority.to_owned();
        if !hy2_profile.is_empty() {
            flags.quic_hy2_profile = hy2_profile.to_owned();
        }
    };

    let mut node_a = Instance::new_with_process_runtime(
        build_netns_toml(
            "llat-a",
            network.namespace("net_a"),
            &net_name,
            "198.51.100.1/24",
            Vec::new(),
            false,
            configure_common,
        ),
        process_runtime.clone(),
    );
    let mut node_b = Instance::new_with_process_runtime(
        build_netns_toml(
            "llat-b",
            network.namespace("net_b"),
            &net_name,
            "198.51.100.2/24",
            vec![format!("{scheme}://192.0.2.2:0").parse().unwrap()],
            false,
            configure_common,
        ),
        process_runtime,
    );

    node_a.run().await.unwrap();
    node_b.run().await.unwrap();

    let core_a = node_a.get_core_instance();
    let core_b = node_b.get_core_instance();
    let dial_url = first_listener_of_scheme(&core_b, scheme);
    node_a.add_connector_url(dial_url);

    wait_direct_scheme_and_cost1(&core_a, node_b.peer_id(), scheme, None).await;
    wait_direct_scheme_and_cost1(&core_b, node_a.peer_id(), scheme, None).await;

    let net_a = NetNS::new(Some(network.namespace("net_a").to_owned()));
    let net_b = NetNS::new(Some(network.namespace("net_b").to_owned()));
    let ip_a: IpAddr = "198.51.100.1".parse().unwrap();
    let ip_b: IpAddr = "198.51.100.2".parse().unwrap();
    wait_tun_ipv4_ready(&net_a, ip_a).await;
    wait_tun_ipv4_ready(&net_b, ip_b).await;

    let (udp_srv_addr, udp_srv_task) = spawn_tun_udp_echo_server(&net_b, ip_b).await;
    let std_cli = net_a.run(|| std::net::UdpSocket::bind((ip_a, 0))).unwrap();
    std_cli.set_nonblocking(true).unwrap();
    let udp_cli = UdpSocket::from_std(std_cli).unwrap();

    let unloaded_p50 = measure_unloaded_udp_p50_rtt(&udp_cli, udp_srv_addr, &label).await;
    assert!(
        unloaded_p50 >= Duration::from_millis(120) && unloaded_p50 <= Duration::from_millis(250),
        "{label}: unexpected unloaded UDP p50 RTT {unloaded_p50:?}"
    );

    const LOADED_LATENCY_TCP_BYTES: usize = 12 * 1024 * 1024;
    let (tcp_srv_addr, tcp_srv_task) = spawn_tcp_bulk_verify_server_timed(
        net_b.clone(),
        ip_b,
        Some(ip_a),
        LOADED_LATENCY_TCP_BYTES,
        &label,
    )
    .await;

    let tcp_stream = tokio::time::timeout(TRANSFER_TIMEOUT, async {
        net_a
            .run_async(|| TcpStream::connect(tcp_srv_addr))
            .await
            .unwrap_or_else(|e| panic!("{label}: TCP connect to {tcp_srv_addr} failed: {e}"))
    })
    .await
    .unwrap_or_else(|_| panic!("{label}: TCP connect timed out"));

    let probe_stop = Arc::new(AtomicBool::new(false));
    let probe_stop_rx = probe_stop.clone();
    let probe_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(25));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut send_times: HashMap<u32, Instant> = HashMap::new();
        let mut loaded_rtts: Vec<Duration> = Vec::new();
        let mut send_buf = [0u8; 64];
        let mut recv_buf = [0u8; 256];
        let mut next_seq = 1000u32;
        let mut sent_count = 0usize;

        while !probe_stop_rx.load(Ordering::Acquire) {
            tokio::select! {
                _ = ticker.tick() => {
                    if probe_stop_rx.load(Ordering::Acquire) {
                        break;
                    }
                    send_buf[0..4].copy_from_slice(&next_seq.to_le_bytes());
                    let now = Instant::now();
                    if udp_cli.send_to(&send_buf, udp_srv_addr).await.is_ok() {
                        send_times.insert(next_seq, now);
                        sent_count += 1;
                        next_seq += 1;
                    }
                }
                res = udp_cli.recv_from(&mut recv_buf) => {
                    if let Ok((n, _)) = res
                        && n >= 4
                    {
                        let seq = u32::from_le_bytes(recv_buf[0..4].try_into().unwrap());
                        if let Some(sent_at) = send_times.remove(&seq) {
                            loaded_rtts.push(sent_at.elapsed());
                        }
                    }
                }
            }
        }

        let drain_deadline = Instant::now() + Duration::from_secs(2);
        while !send_times.is_empty() && Instant::now() < drain_deadline {
            let remaining = drain_deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, udp_cli.recv_from(&mut recv_buf)).await {
                Ok(Ok((n, _))) if n >= 4 => {
                    let seq = u32::from_le_bytes(recv_buf[0..4].try_into().unwrap());
                    if let Some(sent_at) = send_times.remove(&seq) {
                        loaded_rtts.push(sent_at.elapsed());
                    }
                }
                _ => break,
            }
        }

        (sent_count, loaded_rtts)
    });

    let transfer_elapsed = tokio::time::timeout(TRANSFER_TIMEOUT, async {
        send_bulk_tcp_and_wait_ok(tcp_stream, LOADED_LATENCY_TCP_BYTES, &label).await;
        tcp_srv_task.await.unwrap()
    })
    .await
    .unwrap_or_else(|_| {
        panic!("{label}: 12 MiB TCP bulk transfer under 20 Mbps / 150 ms timed out")
    });

    probe_stop.store(true, Ordering::Release);
    let (sent_probes, mut loaded_rtts) = probe_task.await.unwrap();
    udp_srv_task.abort();

    let throughput_mbps =
        (LOADED_LATENCY_TCP_BYTES as f64 * 8.0) / transfer_elapsed.as_secs_f64() / 1_000_000.0;
    assert!(
        throughput_mbps >= 14.5,
        "{label}: bulk TCP throughput {throughput_mbps:.2} Mbps < 14.5 Mbps (elapsed {transfer_elapsed:?})"
    );

    assert!(
        loaded_rtts.len() >= 20,
        "{label}: expected >= 20 loaded UDP echo samples, got {} (sent {sent_probes})",
        loaded_rtts.len()
    );
    assert!(
        loaded_rtts.len() * 100 >= sent_probes * 90,
        "{label}: excessive loaded UDP probe loss: {}/{} received",
        loaded_rtts.len(),
        sent_probes
    );

    loaded_rtts.sort_unstable();
    let p95_idx = ((loaded_rtts.len() * 95) / 100).min(loaded_rtts.len() - 1);
    let loaded_p95 = loaded_rtts[p95_idx];
    let delta = loaded_p95.saturating_sub(unloaded_p50);
    let max_delta = if scheme == "quic-hy2" {
        Duration::from_millis(75)
    } else {
        // Single-stream outer-TCP transports (`tls-stealth`, `tcp`) use tight 32 KiB
        // `TCP_NOTSENT_LOWAT` (+ 16 KiB TLS backpressure cap + sparse-flow flush preemption)
        // so high-BDP WAN `cwnd` scales freely while keeping unsent FIFO delay bounded.
        Duration::from_millis(250)
    };
    assert!(
        delta <= max_delta,
        "{label}: loaded UDP echo p95 ({loaded_p95:?}) - unloaded p50 ({unloaded_p50:?}) = {delta:?} > {max_delta:?}"
    );

    drop(core_a);
    drop(core_b);
    drop_insts(vec![node_a, node_b]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn quic_hy2_wan_lossy_tun_preserves_client_tuple_econnrefused_and_lan_stays_l3() {
    crate::utils::init_crypto_provider();

    // Part A: 150 ms RTT + ~10% round-trip loss over default `auto` quic-hy2 TUN.
    {
        let mut network = TestNetwork::new();
        network.create_namespace("net_a", "192.0.2.1/24", "2001:db8:1::1/64");
        network.create_namespace("net_b", "192.0.2.2/24", "2001:db8:1::2/64");
        network.create_bridge("br_a");
        network.add_to_bridge("br_a", "net_a");
        network.add_to_bridge("br_a", "net_b");
        apply_netem_qdisc(
            network.namespace("net_a"),
            &["limit", "10000", "delay", "75ms", "loss", "5%"],
        );
        apply_netem_qdisc(
            network.namespace("net_b"),
            &["limit", "10000", "delay", "75ms", "loss", "5%"],
        );

        let process_runtime = CoreProcessRuntime::new();
        let net_name = "hbdp-hy2-wan-lossy-tun-l4mux";
        let configure_auto = |flags: &mut crate::proto::common::Flags| {
            flags.transport_priority = "auto".to_owned();
        };

        let mut node_a = Instance::new_with_process_runtime(
            build_netns_toml(
                "wan-lossy-a",
                network.namespace("net_a"),
                net_name,
                "198.51.100.1/24",
                Vec::new(),
                false,
                configure_auto,
            ),
            process_runtime.clone(),
        );
        let mut node_b = Instance::new_with_process_runtime(
            build_netns_toml(
                "wan-lossy-b",
                network.namespace("net_b"),
                net_name,
                "198.51.100.2/24",
                vec!["quic-hy2://192.0.2.2:0".parse().unwrap()],
                false,
                configure_auto,
            ),
            process_runtime,
        );

        node_a.run().await.unwrap();
        node_b.run().await.unwrap();

        let core_a = node_a.get_core_instance();
        let core_b = node_b.get_core_instance();
        let dial_url = first_listener_of_scheme(&core_b, "quic-hy2");
        node_a.add_connector_url(dial_url);

        wait_direct_scheme_and_cost1(&core_a, node_b.peer_id(), "quic-hy2", None).await;
        wait_direct_scheme_and_cost1(&core_b, node_a.peer_id(), "quic-hy2", None).await;

        let net_a = NetNS::new(Some(network.namespace("net_a").to_owned()));
        let net_b = NetNS::new(Some(network.namespace("net_b").to_owned()));
        let ip_a: IpAddr = "198.51.100.1".parse().unwrap();
        let ip_b: IpAddr = "198.51.100.2".parse().unwrap();
        wait_tun_ipv4_ready(&net_a, ip_a).await;
        wait_tun_ipv4_ready(&net_b, ip_b).await;

        // 1. Closed port on responder MUST return real ECONNREFUSED promptly via deferred-SYN RST|ACK.
        let closed_port = {
            let tmp = net_b
                .run(|| std::net::TcpListener::bind((ip_b, 0)))
                .unwrap();
            tmp.local_addr().unwrap().port()
        };
        let closed_addr = SocketAddr::new(ip_b, closed_port);
        let refuse_started = Instant::now();
        let closed_res = tokio::time::timeout(
            Duration::from_secs(6),
            net_a.run_async(|| TcpStream::connect(closed_addr)),
        )
        .await
        .expect("closed-port connect over lossy WAN quic-hy2 must not hang");
        let closed_err = closed_res.expect_err("closed port must fail with ConnectionRefused");
        assert_eq!(
            closed_err.kind(),
            std::io::ErrorKind::ConnectionRefused,
            "expected ConnectionRefused for closed port {closed_addr}, got {closed_err:?} after {:?}",
            refuse_started.elapsed()
        );

        // 2. Open port observes exact client (VIP, port), transfers 4 MiB over ~10% loss
        //    at sustained >= 5.0 Mbps (vs broken < 2.71 Mbps baseline), and cleans up.
        const LOSSY_BULK_BYTES: usize = 4 * 1024 * 1024;
        let std_listener = net_b
            .run(|| std::net::TcpListener::bind((ip_b, 0)))
            .unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let srv_addr = std_listener.local_addr().unwrap();
        let listener = TcpListener::from_std(std_listener).unwrap();

        let (peer_addr_tx, peer_addr_rx) = tokio::sync::oneshot::channel();
        let srv_task = tokio::spawn(async move {
            let (mut stream, peer_addr) = listener.accept().await.unwrap();
            let _ = peer_addr_tx.send(peer_addr);
            let mut buf = vec![0u8; 64 * 1024];
            let mut total = 0usize;
            loop {
                let n = stream.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                for (i, &b) in buf[..n].iter().enumerate() {
                    let expected = bulk_pattern_byte(total + i);
                    assert_eq!(
                        b,
                        expected,
                        "wan-lossy-hy2: TCP bulk corruption at offset {}",
                        total + i
                    );
                }
                total += n;
            }
            assert_eq!(
                total, LOSSY_BULK_BYTES,
                "wan-lossy-hy2: unexpected byte count {total}/{LOSSY_BULK_BYTES}"
            );
            stream.write_all(b"OK").await.unwrap();
            stream.flush().await.unwrap();
            let _ = stream.shutdown().await;
            listener
        });

        let (stream, client_local_addr) = tokio::time::timeout(
            TRANSFER_TIMEOUT,
            net_a.run_async(|| async move {
                let sock = tokio::net::TcpSocket::new_v4()?;
                sock.bind(SocketAddr::new(ip_a, 0))?;
                let local = sock.local_addr()?;
                let stream = sock.connect(srv_addr).await?;
                Ok::<_, std::io::Error>((stream, local))
            }),
        )
        .await
        .expect("open-port connect over lossy WAN quic-hy2 timed out")
        .expect("open-port connect over lossy WAN quic-hy2 failed");
        let observed_peer_addr = tokio::time::timeout(Duration::from_secs(5), peer_addr_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            observed_peer_addr, client_local_addr,
            "responder getpeername() must preserve exact client VIP and source port"
        );

        let transfer_started = Instant::now();
        let listener = tokio::time::timeout(TRANSFER_TIMEOUT, async {
            send_bulk_tcp_and_wait_ok(stream, LOSSY_BULK_BYTES, "wan-lossy-hy2").await;
            srv_task.await.unwrap()
        })
        .await
        .expect("4 MiB lossy WAN quic-hy2 TUN transfer timed out");
        let wan_mbps = (LOSSY_BULK_BYTES as f64 * 8.0)
            / transfer_started.elapsed().as_secs_f64()
            / 1_000_000.0;
        assert!(
            wan_mbps >= 5.0,
            "4 MiB lossy WAN quic-hy2 TUN goodput too low: {wan_mbps:.2} Mbps < 5.0 Mbps"
        );

        let metrics_a = core_a.l4_mux_metrics();
        let metrics_b = core_b.l4_mux_metrics();
        assert!(
            metrics_a.streams_opened >= 1 && metrics_b.streams_opened >= 1,
            "expected transparent WAN TUN L4Mux on lossy 150ms link: a={metrics_a:?}, b={metrics_b:?}"
        );
        wait_for_condition_named(
            || async {
                core_a.l4_mux_metrics().active_streams == 0
                    && core_b.l4_mux_metrics().active_streams == 0
            },
            Duration::from_secs(10),
            "zero residual L4Mux active streams after close",
        )
        .await;

        // 3. Mid-transfer disconnect regression (P0 #4): abruptly dropping node_b while a
        //    server response is paused MUST deliver an explicit TCP reset (ECONNRESET) to
        //    the local client socket rather than a clean 0-byte EOF.
        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let reset_srv = tokio::spawn(async move {
            let (mut srv_stream, _) = listener.accept().await.unwrap();
            srv_stream.write_all(b"PARTIAL").await.unwrap();
            srv_stream.flush().await.unwrap();
            let _ = hold_rx.await;
            drop(srv_stream);
        });
        let mut reset_client = tokio::time::timeout(
            Duration::from_secs(10),
            net_a.run_async(|| TcpStream::connect(srv_addr)),
        )
        .await
        .expect("mid-transfer reset connect timed out")
        .expect("mid-transfer reset connect failed");
        let mut prefix = [0u8; 7];
        tokio::time::timeout(
            Duration::from_secs(10),
            reset_client.read_exact(&mut prefix),
        )
        .await
        .expect("partial payload read timed out")
        .expect("partial payload read failed");
        assert_eq!(&prefix, b"PARTIAL");

        // Tear down responder node_b while the server has NOT sent FIN; initiator must
        // abortively close the local TCP stream with RST (ECONNRESET).
        drop(core_b);
        drop_insts(vec![node_b]).await;
        let _ = hold_tx.send(());
        let _ = reset_srv.await;
        let mut tail = [0u8; 64];
        let tail_res = tokio::time::timeout(Duration::from_secs(15), reset_client.read(&mut tail))
            .await
            .expect("client read after mid-transfer peer disconnect timed out");
        let reset_err = tail_res
            .expect_err("mid-transfer peer disconnect must produce TCP reset error, not clean EOF");
        assert_eq!(
            reset_err.kind(),
            std::io::ErrorKind::ConnectionReset,
            "expected ConnectionReset after mid-transfer L4Mux teardown, got {reset_err:?}"
        );

        drop(core_a);
        drop_insts(vec![node_a]).await;
    }

    // Part B: 0 ms clean LAN over default `auto` quic-hy2 TUN MUST stay on pure L3 DATAGRAM.
    {
        let mut network = TestNetwork::new();
        network.create_namespace("net_a", "192.0.2.1/24", "2001:db8:1::1/64");
        network.create_namespace("net_b", "192.0.2.2/24", "2001:db8:1::2/64");
        network.create_bridge("br_a");
        network.add_to_bridge("br_a", "net_a");
        network.add_to_bridge("br_a", "net_b");

        let process_runtime = CoreProcessRuntime::new();
        let net_name = "hbdp-hy2-clean-lan-l3";
        let configure_auto = |flags: &mut crate::proto::common::Flags| {
            flags.transport_priority = "auto".to_owned();
        };

        let mut node_a = Instance::new_with_process_runtime(
            build_netns_toml(
                "clean-lan-a",
                network.namespace("net_a"),
                net_name,
                "198.51.100.1/24",
                Vec::new(),
                false,
                configure_auto,
            ),
            process_runtime.clone(),
        );
        let mut node_b = Instance::new_with_process_runtime(
            build_netns_toml(
                "clean-lan-b",
                network.namespace("net_b"),
                net_name,
                "198.51.100.2/24",
                vec!["quic-hy2://192.0.2.2:0".parse().unwrap()],
                false,
                configure_auto,
            ),
            process_runtime,
        );

        node_a.run().await.unwrap();
        node_b.run().await.unwrap();

        let core_a = node_a.get_core_instance();
        let core_b = node_b.get_core_instance();
        let dial_url = first_listener_of_scheme(&core_b, "quic-hy2");
        node_a.add_connector_url(dial_url);

        wait_direct_scheme_and_cost1(&core_a, node_b.peer_id(), "quic-hy2", None).await;
        wait_direct_scheme_and_cost1(&core_b, node_a.peer_id(), "quic-hy2", None).await;

        let net_a = NetNS::new(Some(network.namespace("net_a").to_owned()));
        let net_b = NetNS::new(Some(network.namespace("net_b").to_owned()));
        let ip_a: IpAddr = "198.51.100.1".parse().unwrap();
        let ip_b: IpAddr = "198.51.100.2".parse().unwrap();
        wait_tun_ipv4_ready(&net_a, ip_a).await;
        wait_tun_ipv4_ready(&net_b, ip_b).await;

        const LAN_BULK_BYTES: usize = 4 * 1024 * 1024;
        let (srv_addr, srv_task) = spawn_tcp_bulk_verify_server(
            net_b.clone(),
            ip_b,
            Some(ip_a),
            LAN_BULK_BYTES,
            "clean-lan-hy2",
        )
        .await;
        let lan_started = Instant::now();
        tokio::time::timeout(TRANSFER_TIMEOUT, async {
            let stream = net_a
                .run_async(|| TcpStream::connect(srv_addr))
                .await
                .unwrap();
            send_bulk_tcp_and_wait_ok(stream, LAN_BULK_BYTES, "clean-lan-hy2").await;
            srv_task.await.unwrap();
        })
        .await
        .expect("clean LAN quic-hy2 TUN transfer timed out");
        let lan_mbps =
            (LAN_BULK_BYTES as f64 * 8.0) / lan_started.elapsed().as_secs_f64() / 1_000_000.0;
        let min_lan_mbps = if cfg!(debug_assertions) { 50.0 } else { 220.0 };
        assert!(
            lan_mbps >= min_lan_mbps,
            "clean LAN quic-hy2 L3 goodput too low: {lan_mbps:.2} Mbps < {min_lan_mbps:.1} Mbps"
        );

        assert_eq!(
            core_a.l4_mux_metrics().streams_opened,
            0,
            "clean <1ms LAN must remain on L3 DATAGRAM fast-path"
        );
        assert_eq!(
            core_b.l4_mux_metrics().streams_opened,
            0,
            "clean <1ms LAN responder must remain on L3 DATAGRAM fast-path"
        );

        drop(core_a);
        drop(core_b);
        drop_insts(vec![node_a, node_b]).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn quic_hy2_wan_20pct_loss_bidir_and_reverse_reset() {
    crate::utils::init_crypto_provider();

    // ~180 ms RTT + ~19.9% round-trip loss (90 ms + 10.5% each direction):
    // verifies sustained bidirectional (upload + reverse -R download) WAN TUN throughput
    // AND reverse-direction mid-upload TCP RST delivery across:
    //   1) client SO_LINGER(0) reset while PeerConn survives,
    //   2) primary quic-hy2 PeerConn close while secondary tcp:// PeerConn survives,
    //   3) full initiator disconnect (remove_peer Closing linger + ResponderSocketAbortGuard).
    let mut network = TestNetwork::new();
    network.create_namespace("net_a", "192.0.2.1/24", "2001:db8:1::1/64");
    network.create_namespace("net_b", "192.0.2.2/24", "2001:db8:1::2/64");
    network.create_bridge("br_a");
    network.add_to_bridge("br_a", "net_a");
    network.add_to_bridge("br_a", "net_b");
    apply_netem_qdisc(
        network.namespace("net_a"),
        &["limit", "10000", "delay", "90ms", "loss", "10.5%"],
    );
    apply_netem_qdisc(
        network.namespace("net_b"),
        &["limit", "10000", "delay", "90ms", "loss", "10.5%"],
    );

    let process_runtime = CoreProcessRuntime::new();
    let net_name = "hbdp-hy2-wan-20pct-bidir-rst";
    let configure_auto = |flags: &mut crate::proto::common::Flags| {
        flags.transport_priority = "auto".to_owned();
    };

    let mut node_a = Instance::new_with_process_runtime(
        build_netns_toml(
            "wan-20pct-a",
            network.namespace("net_a"),
            net_name,
            "198.51.100.1/24",
            Vec::new(),
            false,
            configure_auto,
        ),
        process_runtime.clone(),
    );
    let mut node_b = Instance::new_with_process_runtime(
        build_netns_toml(
            "wan-20pct-b",
            network.namespace("net_b"),
            net_name,
            "198.51.100.2/24",
            vec![
                "quic-hy2://192.0.2.2:0".parse().unwrap(),
                "tcp://192.0.2.2:0".parse().unwrap(),
            ],
            false,
            configure_auto,
        ),
        process_runtime,
    );

    node_a.run().await.unwrap();
    node_b.run().await.unwrap();

    let core_a = node_a.get_core_instance();
    let core_b = node_b.get_core_instance();
    let hy2_url = first_listener_of_scheme(&core_b, "quic-hy2");
    let tcp_url = first_listener_of_scheme(&core_b, "tcp");
    node_a.add_connector_url(hy2_url);

    wait_direct_scheme_and_cost1(&core_a, node_b.peer_id(), "quic-hy2", None).await;
    wait_direct_scheme_and_cost1(&core_b, node_a.peer_id(), "quic-hy2", None).await;

    let net_a = NetNS::new(Some(network.namespace("net_a").to_owned()));
    let net_b = NetNS::new(Some(network.namespace("net_b").to_owned()));
    let ip_a: IpAddr = "198.51.100.1".parse().unwrap();
    let ip_b: IpAddr = "198.51.100.2".parse().unwrap();
    wait_tun_ipv4_ready(&net_a, ip_a).await;
    wait_tun_ipv4_ready(&net_b, ip_b).await;

    const BIDIR_BULK_BYTES: usize = 4 * 1024 * 1024;

    // 1. 4 MiB upload (node_a -> node_b) at ~180 ms RTT + ~20% round-trip loss.
    let (up_addr, up_srv) = spawn_tcp_bulk_verify_server(
        net_b.clone(),
        ip_b,
        Some(ip_a),
        BIDIR_BULK_BYTES,
        "wan-20pct-upload",
    )
    .await;
    let up_started = Instant::now();
    tokio::time::timeout(TRANSFER_TIMEOUT, async {
        let stream = net_a
            .run_async(|| TcpStream::connect(up_addr))
            .await
            .unwrap();
        send_bulk_tcp_and_wait_ok(stream, BIDIR_BULK_BYTES, "wan-20pct-upload").await;
        up_srv.await.unwrap();
    })
    .await
    .expect("4 MiB ~20% loss WAN quic-hy2 upload timed out");
    let up_mbps =
        (BIDIR_BULK_BYTES as f64 * 8.0) / up_started.elapsed().as_secs_f64() / 1_000_000.0;
    assert!(
        up_mbps >= 4.0,
        "4 MiB ~20% loss WAN quic-hy2 upload too low: {up_mbps:.2} Mbps < 4.0 Mbps"
    );

    // 2. 4 MiB reverse download (-R: node_b streams to client-initiated node_a socket).
    let std_dl_listener = net_b
        .run(|| std::net::TcpListener::bind((ip_b, 0)))
        .unwrap();
    std_dl_listener.set_nonblocking(true).unwrap();
    let dl_addr = std_dl_listener.local_addr().unwrap();
    let dl_listener = TcpListener::from_std(std_dl_listener).unwrap();
    let dl_srv = tokio::spawn(async move {
        let (mut srv_stream, peer_addr) = dl_listener.accept().await.unwrap();
        assert_eq!(peer_addr.ip(), ip_a);
        let mut sent = 0usize;
        let mut chunk = vec![0u8; 32 * 1024];
        while sent < BIDIR_BULK_BYTES {
            let n = (BIDIR_BULK_BYTES - sent).min(chunk.len());
            for (i, b) in chunk[..n].iter_mut().enumerate() {
                *b = bulk_pattern_byte(sent + i);
            }
            srv_stream.write_all(&chunk[..n]).await.unwrap();
            sent += n;
        }
        srv_stream.flush().await.unwrap();
        srv_stream.shutdown().await.unwrap();
        let mut ack = [0u8; 2];
        srv_stream.read_exact(&mut ack).await.unwrap();
        assert_eq!(&ack, b"OK");
        dl_listener
    });
    let dl_started = Instant::now();
    let listener = tokio::time::timeout(TRANSFER_TIMEOUT, async {
        let mut client = net_a
            .run_async(|| TcpStream::connect(dl_addr))
            .await
            .unwrap();
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0usize;
        loop {
            let n = client.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            for (i, &b) in buf[..n].iter().enumerate() {
                assert_eq!(
                    b,
                    bulk_pattern_byte(total + i),
                    "wan-20pct-download: corruption at offset {}",
                    total + i
                );
            }
            total += n;
        }
        assert_eq!(total, BIDIR_BULK_BYTES);
        client.write_all(b"OK").await.unwrap();
        client.flush().await.unwrap();
        dl_srv.await.unwrap()
    })
    .await
    .expect("4 MiB ~20% loss WAN quic-hy2 reverse download timed out");
    let dl_mbps =
        (BIDIR_BULK_BYTES as f64 * 8.0) / dl_started.elapsed().as_secs_f64() / 1_000_000.0;
    assert!(
        dl_mbps >= 4.0,
        "4 MiB ~20% loss WAN quic-hy2 reverse download too low: {dl_mbps:.2} Mbps < 4.0 Mbps"
    );
    assert!(
        core_a.l4_mux_metrics().streams_opened >= 2 && core_b.l4_mux_metrics().streams_opened >= 2,
        "expected transparent WAN L4Mux for both upload and reverse download"
    );

    // 3a. Inverse reset (P0 #1): client aborts mid-upload with SO_LINGER(0) while PeerConn stays
    //     open; responder's local service socket MUST see ConnectionReset (never clean EOF).
    let (rst1_ready_tx, rst1_ready_rx) = tokio::sync::oneshot::channel::<()>();
    let srv_rst1 = tokio::spawn(async move {
        let (mut srv_stream, _) = listener.accept().await.unwrap();
        let mut prefix = [0u8; 11];
        srv_stream.read_exact(&mut prefix).await.unwrap();
        assert_eq!(&prefix, b"PARTIAL_RST");
        let _ = rst1_ready_tx.send(());
        let mut tail = [0u8; 64];
        let res = tokio::time::timeout(Duration::from_secs(10), srv_stream.read(&mut tail))
            .await
            .expect("responder read after client SO_LINGER(0) timed out");
        let err = res.expect_err("client mid-upload RST must yield error, not clean EOF");
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::ConnectionReset,
            "expected ConnectionReset on responder after client RST, got {err:?}"
        );
        listener
    });
    let mut client_rst1 = net_a
        .run_async(|| TcpStream::connect(dl_addr))
        .await
        .unwrap();
    client_rst1.write_all(b"PARTIAL_RST").await.unwrap();
    client_rst1.flush().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), rst1_ready_rx)
        .await
        .unwrap()
        .unwrap();
    socket2::SockRef::from(&client_rst1)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(client_rst1);
    let listener = srv_rst1.await.unwrap();

    // 3b. Inverse reset with surviving secondary PeerConn (P0 #1): add standby tcp:// PeerConn,
    //     start a partial upload over primary quic-hy2, then close ONLY the quic-hy2 PeerConn on
    //     node_b while tcp:// survives. Responder application socket MUST see ConnectionReset.
    node_a.add_connector_url(tcp_url.clone());
    wait_for_condition_named(
        || async {
            core_b.peer_snapshots().await.into_iter().any(|p| {
                p.peer_id == node_a.peer_id()
                    && p.conns.iter().any(|c| {
                        c.tunnel
                            .as_ref()
                            .is_some_and(|t| t.tunnel_type == "quic-hy2")
                    })
                    && p.conns
                        .iter()
                        .any(|c| c.tunnel.as_ref().is_some_and(|t| t.tunnel_type == "tcp"))
            })
        },
        Duration::from_secs(15),
        "secondary tcp PeerConn alongside primary quic-hy2",
    )
    .await;

    let (rst2_ready_tx, rst2_ready_rx) = tokio::sync::oneshot::channel::<()>();
    let srv_rst2 = tokio::spawn(async move {
        let (mut srv_stream, _) = listener.accept().await.unwrap();
        let mut prefix = [0u8; 10];
        srv_stream.read_exact(&mut prefix).await.unwrap();
        assert_eq!(&prefix, b"PARTIAL_C2");
        let _ = rst2_ready_tx.send(());
        let mut tail = [0u8; 64];
        let res = tokio::time::timeout(Duration::from_secs(10), srv_stream.read(&mut tail))
            .await
            .expect("responder read after pinned quic-hy2 PeerConn close timed out");
        let err = res.expect_err("pinned PeerConn close mid-upload must yield error, not EOF");
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::ConnectionReset,
            "expected ConnectionReset on responder when pinned PeerConn closes while secondary PeerConn survives, got {err:?}"
        );
        listener
    });
    let mut client_rst2 = net_a
        .run_async(|| TcpStream::connect(dl_addr))
        .await
        .unwrap();
    client_rst2.write_all(b"PARTIAL_C2").await.unwrap();
    client_rst2.flush().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), rst2_ready_rx)
        .await
        .unwrap()
        .unwrap();

    let hy2_conn_id = core_b
        .peer_snapshots()
        .await
        .into_iter()
        .find(|p| p.peer_id == node_a.peer_id())
        .and_then(|p| {
            p.conns.into_iter().find_map(|c| {
                c.tunnel
                    .as_ref()
                    .is_some_and(|t| t.tunnel_type == "quic-hy2")
                    .then(|| uuid::Uuid::parse_str(&c.conn_id).ok())
                    .flatten()
            })
        })
        .expect("expected active quic-hy2 PeerConn on responder");
    core_b
        .close_peer_conn(node_a.peer_id(), &hy2_conn_id)
        .await
        .unwrap();
    let listener = srv_rst2.await.unwrap();
    drop(client_rst2);

    // Confirm secondary tcp:// PeerConn survived the pinned quic-hy2 closure.
    let tcp_conn_id = core_b
        .peer_snapshots()
        .await
        .into_iter()
        .find(|p| p.peer_id == node_a.peer_id())
        .and_then(|p| {
            p.conns.into_iter().find_map(|c| {
                c.tunnel
                    .as_ref()
                    .is_some_and(|t| t.tunnel_type == "tcp")
                    .then(|| uuid::Uuid::parse_str(&c.conn_id).ok())
                    .flatten()
            })
        })
        .expect("expected secondary tcp PeerConn to remain alive");

    // 3c. Inverse reset on full initiator disconnect (P0 #1 remove_peer Closing linger):
    //     wait for quic-hy2 to reconnect and retire the temporary secondary tcp:// PeerConn so
    //     select_conn() deterministically routes the upload over quic-hy2 L4Mux (bypassing
    //     anti-flap consecutive_pongs failback hysteresis), then drop node_a abruptly.
    wait_direct_scheme_and_cost1(&core_a, node_b.peer_id(), "quic-hy2", None).await;
    wait_direct_scheme_and_cost1(&core_b, node_a.peer_id(), "quic-hy2", None).await;
    let _ = core_a.remove_connector(&tcp_url);
    let _ = core_b.close_peer_conn(node_a.peer_id(), &tcp_conn_id).await;
    wait_for_condition_named(
        || async {
            core_a.peer_snapshots().await.into_iter().any(|p| {
                p.peer_id == node_b.peer_id()
                    && p.conns.iter().any(|c| {
                        c.tunnel
                            .as_ref()
                            .is_some_and(|t| t.tunnel_type == "quic-hy2")
                    })
                    && !p
                        .conns
                        .iter()
                        .any(|c| c.tunnel.as_ref().is_some_and(|t| t.tunnel_type == "tcp"))
            })
        },
        Duration::from_secs(10),
        "quic-hy2 sole active direct PeerConn before full initiator disconnect",
    )
    .await;

    let streams_before_3c = core_b.l4_mux_metrics().streams_opened;
    let (rst3_ready_tx, rst3_ready_rx) = tokio::sync::oneshot::channel::<()>();
    let srv_rst3 = tokio::spawn(async move {
        let (mut srv_stream, _) = listener.accept().await.unwrap();
        let mut prefix = [0u8; 12];
        srv_stream.read_exact(&mut prefix).await.unwrap();
        assert_eq!(&prefix, b"PARTIAL_DROP");
        let _ = rst3_ready_tx.send(());
        let mut tail = [0u8; 64];
        let res = tokio::time::timeout(Duration::from_secs(15), srv_stream.read(&mut tail))
            .await
            .expect("responder read after full initiator disconnect timed out");
        let err = res.expect_err("initiator disconnect mid-upload must yield error, not EOF");
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::ConnectionReset,
            "expected ConnectionReset on responder after initiator drop, got {err:?}"
        );
    });
    let mut client_rst3 = net_a
        .run_async(|| TcpStream::connect(dl_addr))
        .await
        .unwrap();
    client_rst3.write_all(b"PARTIAL_DROP").await.unwrap();
    client_rst3.flush().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), rst3_ready_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(
        core_b.l4_mux_metrics().streams_opened > streams_before_3c,
        "case 3c upload must be established on transparent WAN L4Mux before dropping node_a"
    );
    drop(core_a);
    drop_insts(vec![node_a]).await;
    srv_rst3.await.unwrap();
    drop(client_rst3);
    drop(core_b);
    drop_insts(vec![node_b]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn quic_hy2_wan_half_close_and_asymmetric_smoltcp() {
    crate::utils::init_crypto_provider();

    // 150 ms RTT WAN with asymmetric --use-smoltcp initiator (node_a) -> kernel-TUN responder
    // (node_b): verifies both P2 #9 (asymmetric smoltcp -> kernel-TUN transparent L4Mux
    // preserving client VIP) AND P1 #5 (active half-close download streaming continuously > 16.5s
    // without triggering the old destructive 15s half-close deadline).
    let mut network = TestNetwork::new();
    network.create_namespace("net_a", "192.0.2.1/24", "2001:db8:1::1/64");
    network.create_namespace("net_b", "192.0.2.2/24", "2001:db8:1::2/64");
    network.create_bridge("br_a");
    network.add_to_bridge("br_a", "net_a");
    network.add_to_bridge("br_a", "net_b");
    apply_netem_qdisc(
        network.namespace("net_a"),
        &["limit", "10000", "delay", "75ms"],
    );
    apply_netem_qdisc(
        network.namespace("net_b"),
        &["limit", "10000", "delay", "75ms"],
    );

    let process_runtime = CoreProcessRuntime::new();
    let net_name = "hbdp-hy2-halfclose-smoltcp";

    let mut node_a = Instance::new_with_process_runtime(
        build_netns_toml(
            "wan-smoltcp-a",
            network.namespace("net_a"),
            net_name,
            "198.51.100.1/24",
            Vec::new(),
            false,
            |flags| {
                flags.transport_priority = "auto".to_owned();
                flags.use_smoltcp = true;
            },
        ),
        process_runtime.clone(),
    );
    let mut node_b = Instance::new_with_process_runtime(
        build_netns_toml(
            "wan-kernel-b",
            network.namespace("net_b"),
            net_name,
            "198.51.100.2/24",
            vec!["quic-hy2://192.0.2.2:0".parse().unwrap()],
            false,
            |flags| {
                flags.transport_priority = "auto".to_owned();
                flags.use_smoltcp = false;
            },
        ),
        process_runtime,
    );

    node_a.run().await.unwrap();
    node_b.run().await.unwrap();

    let core_a = node_a.get_core_instance();
    let core_b = node_b.get_core_instance();
    let hy2_url = first_listener_of_scheme(&core_b, "quic-hy2");
    node_a.add_connector_url(hy2_url);

    wait_direct_scheme_and_cost1(&core_a, node_b.peer_id(), "quic-hy2", None).await;
    wait_direct_scheme_and_cost1(&core_b, node_a.peer_id(), "quic-hy2", None).await;

    let net_a = NetNS::new(Some(network.namespace("net_a").to_owned()));
    let net_b = NetNS::new(Some(network.namespace("net_b").to_owned()));
    let ip_a: IpAddr = "198.51.100.1".parse().unwrap();
    let ip_b: IpAddr = "198.51.100.2".parse().unwrap();
    wait_tun_ipv4_ready(&net_a, ip_a).await;
    wait_tun_ipv4_ready(&net_b, ip_b).await;

    // 1. Asymmetric --use-smoltcp initiator -> kernel-TUN responder transparent L4Mux transfer.
    const ASYM_BULK_BYTES: usize = 1024 * 1024;
    let (asym_addr, asym_srv) = spawn_tcp_bulk_verify_server(
        net_b.clone(),
        ip_b,
        Some(ip_a),
        ASYM_BULK_BYTES,
        "asym-smoltcp-to-kernel",
    )
    .await;
    tokio::time::timeout(TRANSFER_TIMEOUT, async {
        let stream = net_a
            .run_async(|| TcpStream::connect(asym_addr))
            .await
            .unwrap();
        send_bulk_tcp_and_wait_ok(stream, ASYM_BULK_BYTES, "asym-smoltcp-to-kernel").await;
        asym_srv.await.unwrap();
    })
    .await
    .expect("asymmetric --use-smoltcp -> kernel-TUN transfer timed out");
    assert!(
        core_a.l4_mux_metrics().streams_opened >= 1 && core_b.l4_mux_metrics().streams_opened >= 1,
        "asymmetric --use-smoltcp initiator -> kernel-TUN responder must complete transparent L4Mux: a={:?}, b={:?}",
        core_a.l4_mux_metrics(),
        core_b.l4_mux_metrics()
    );

    // 2. Active half-close download streaming continuously > 16.5 seconds (P1 #5):
    //    client sends request, calls shutdown(Write) (FIN), then receives 34 x 1 KiB chunks
    //    spaced 500 ms apart (~17s) to clean EOF without hitting a 15s deadline reset.
    let std_hc_listener = net_b
        .run(|| std::net::TcpListener::bind((ip_b, 0)))
        .unwrap();
    std_hc_listener.set_nonblocking(true).unwrap();
    let hc_addr = std_hc_listener.local_addr().unwrap();
    let hc_listener = TcpListener::from_std(std_hc_listener).unwrap();

    const HC_CHUNKS: usize = 34;
    const HC_CHUNK_LEN: usize = 1_024;
    let hc_srv = tokio::spawn(async move {
        let (mut srv_stream, peer_addr) = hc_listener.accept().await.unwrap();
        assert_eq!(peer_addr.ip(), ip_a);
        let mut req = Vec::new();
        srv_stream.read_to_end(&mut req).await.unwrap();
        assert_eq!(req, b"HALF_CLOSE_REQ");
        for idx in 0..HC_CHUNKS {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let chunk = vec![(idx as u8).wrapping_mul(7).wrapping_add(3); HC_CHUNK_LEN];
            srv_stream.write_all(&chunk).await.unwrap();
            srv_stream.flush().await.unwrap();
        }
        srv_stream.shutdown().await.unwrap();
        hc_listener
    });

    let hc_started = Instant::now();
    let mut hc_client = net_a
        .run_async(|| TcpStream::connect(hc_addr))
        .await
        .unwrap();
    hc_client.write_all(b"HALF_CLOSE_REQ").await.unwrap();
    hc_client.shutdown().await.unwrap();

    let mut resp = Vec::with_capacity(HC_CHUNKS * HC_CHUNK_LEN);
    tokio::time::timeout(Duration::from_secs(30), hc_client.read_to_end(&mut resp))
        .await
        .expect("active half-close download timed out")
        .expect("active half-close download must finish cleanly without 15s timeout reset");
    let hc_listener = hc_srv.await.unwrap();

    assert!(
        hc_started.elapsed() >= Duration::from_secs(16),
        "half-close download finished unexpectedly early ({:?})",
        hc_started.elapsed()
    );
    assert_eq!(resp.len(), HC_CHUNKS * HC_CHUNK_LEN);
    for idx in 0..HC_CHUNKS {
        let expected = (idx as u8).wrapping_mul(7).wrapping_add(3);
        assert!(
            resp[idx * HC_CHUNK_LEN..(idx + 1) * HC_CHUNK_LEN]
                .iter()
                .all(|&b| b == expected),
            "half-close payload mismatch in chunk {idx}"
        );
    }

    // 3a. Asymmetric --use-smoltcp client mid-upload SO_LINGER(0) reset (B2):
    //     client uploads a 32 KiB prefix, waits until responder consumes it with zero
    //     reverse traffic queued, then resets with SO_LINGER(0). smoltcp MUST NOT convert
    //     the client RST into clean FIN/EOF — responder MUST observe ConnectionReset.
    const ASYM_RST_PREFIX: usize = 32 * 1024;
    let (up_rst_ready_tx, up_rst_ready_rx) = tokio::sync::oneshot::channel::<()>();
    let up_rst_srv = tokio::spawn(async move {
        let (mut srv_stream, peer_addr) = hc_listener.accept().await.unwrap();
        assert_eq!(peer_addr.ip(), ip_a);
        let mut prefix = vec![0u8; ASYM_RST_PREFIX];
        srv_stream.read_exact(&mut prefix).await.unwrap();
        assert!(prefix.iter().all(|&b| b == 0x5a));
        let _ = up_rst_ready_tx.send(());
        let mut tail = [0u8; 64];
        let res = tokio::time::timeout(Duration::from_secs(10), srv_stream.read(&mut tail))
            .await
            .expect("responder read after --use-smoltcp client SO_LINGER(0) timed out");
        let err = res.expect_err(
            "--use-smoltcp client mid-upload RST must yield ConnectionReset on responder, not clean EOF",
        );
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::ConnectionReset,
            "expected ConnectionReset on responder after --use-smoltcp client RST, got {err:?}"
        );
        hc_listener
    });
    let mut up_rst_client = net_a
        .run_async(|| TcpStream::connect(hc_addr))
        .await
        .unwrap();
    up_rst_client
        .write_all(&vec![0x5au8; ASYM_RST_PREFIX])
        .await
        .unwrap();
    up_rst_client.flush().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), up_rst_ready_rx)
        .await
        .unwrap()
        .unwrap();
    socket2::SockRef::from(&up_rst_client)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(up_rst_client);
    let hc_listener = up_rst_srv.await.unwrap();

    // 3b. Responder mid-download SO_LINGER(0) reset -> --use-smoltcp client MUST observe
    //     ConnectionReset (never clean EOF on truncated download).
    let (dl_rst_ready_tx, dl_rst_ready_rx) = tokio::sync::oneshot::channel::<()>();
    let dl_rst_srv = tokio::spawn(async move {
        let (mut srv_stream, _) = hc_listener.accept().await.unwrap();
        srv_stream
            .write_all(&vec![0xa5u8; ASYM_RST_PREFIX])
            .await
            .unwrap();
        srv_stream.flush().await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), dl_rst_ready_rx)
            .await
            .unwrap()
            .unwrap();
        socket2::SockRef::from(&srv_stream)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(srv_stream);
    });
    let mut dl_rst_client = net_a
        .run_async(|| TcpStream::connect(hc_addr))
        .await
        .unwrap();
    let mut dl_prefix = vec![0u8; ASYM_RST_PREFIX];
    tokio::time::timeout(
        Duration::from_secs(10),
        dl_rst_client.read_exact(&mut dl_prefix),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(dl_prefix.iter().all(|&b| b == 0xa5));
    let _ = dl_rst_ready_tx.send(());
    let mut dl_tail = [0u8; 64];
    let dl_res = tokio::time::timeout(Duration::from_secs(10), dl_rst_client.read(&mut dl_tail))
        .await
        .expect("--use-smoltcp client read after responder SO_LINGER(0) timed out");
    let dl_err = dl_res.expect_err(
        "responder mid-download RST must yield ConnectionReset on --use-smoltcp client, not clean EOF",
    );
    assert_eq!(
        dl_err.kind(),
        std::io::ErrorKind::ConnectionReset,
        "expected ConnectionReset on --use-smoltcp client after responder RST, got {dl_err:?}"
    );
    dl_rst_srv.await.unwrap();

    drop(core_a);
    drop(core_b);
    drop_insts(vec![node_a, node_b]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn quic_hy2_wan_mixed_l4_mux_capability_falls_back_to_l3() {
    crate::utils::init_crypto_provider();

    // H3 mixed-capability interop: initiator has default L4Mux enabled while responder
    // has l4_mux_enabled = false (matching a feature-reduced native build without `smoltcp`).
    // Responder MUST omit PeerFeatureFlag.l4_mux and et-l4-mux-tun-v1, initiator MUST open
    // 0 L4Mux streams, and WAN TUN TCP MUST complete cleanly over L3 quic-hy2 DATAGRAM.
    let network = setup_symmetric_150ms_two_node_netns();
    let process_runtime = CoreProcessRuntime::new();
    let net_name = "hbdp-hy2-wan-mixed-l4mux-cap";

    let mut node_a = Instance::new_with_process_runtime(
        build_netns_toml(
            "wan-cap-a",
            network.namespace("net_a"),
            net_name,
            "198.51.100.1/24",
            Vec::new(),
            false,
            |flags| {
                flags.transport_priority = "auto".to_owned();
            },
        ),
        process_runtime.clone(),
    );
    let mut node_b = Instance::new_with_process_runtime_and_host_config_override(
        build_netns_toml(
            "wan-cap-b",
            network.namespace("net_b"),
            net_name,
            "198.51.100.2/24",
            vec!["quic-hy2://192.0.2.2:0".parse().unwrap()],
            false,
            |flags| {
                flags.transport_priority = "auto".to_owned();
            },
        ),
        process_runtime,
        |adapters| {
            adapters.config.l4_mux_enabled = false;
        },
    );

    node_a.run().await.unwrap();
    node_b.run().await.unwrap();

    let core_a = node_a.get_core_instance();
    let core_b = node_b.get_core_instance();
    let hy2_url = first_listener_of_scheme(&core_b, "quic-hy2");
    node_a.add_connector_url(hy2_url);

    wait_direct_scheme_and_cost1(&core_a, node_b.peer_id(), "quic-hy2", None).await;
    wait_direct_scheme_and_cost1(&core_b, node_a.peer_id(), "quic-hy2", None).await;

    // Confirm responder advertised neither PeerFeatureFlag.l4_mux nor et-l4-mux-tun-v1.
    let peer_b_snap = core_a
        .peer_snapshots()
        .await
        .into_iter()
        .find(|p| p.peer_id == node_b.peer_id())
        .expect("node_b must appear in node_a peer snapshots");
    for conn in &peer_b_snap.conns {
        assert!(
            !conn.features.iter().any(|f| f == "et-l4-mux-tun-v1"),
            "l4_mux-disabled responder must NOT advertise et-l4-mux-tun-v1: {:?}",
            conn.features
        );
    }

    let net_a = NetNS::new(Some(network.namespace("net_a").to_owned()));
    let net_b = NetNS::new(Some(network.namespace("net_b").to_owned()));
    let ip_a: IpAddr = "198.51.100.1".parse().unwrap();
    let ip_b: IpAddr = "198.51.100.2".parse().unwrap();
    wait_tun_ipv4_ready(&net_a, ip_a).await;
    wait_tun_ipv4_ready(&net_b, ip_b).await;

    const MIXED_BYTES: usize = 512 * 1024;
    let (srv_addr, srv) = spawn_tcp_bulk_verify_server(
        net_b.clone(),
        ip_b,
        Some(ip_a),
        MIXED_BYTES,
        "mixed-l4mux-l3-fallback",
    )
    .await;
    tokio::time::timeout(TRANSFER_TIMEOUT, async {
        let stream = net_a
            .run_async(|| TcpStream::connect(srv_addr))
            .await
            .unwrap();
        send_bulk_tcp_and_wait_ok(stream, MIXED_BYTES, "mixed-l4mux-l3-fallback").await;
        srv.await.unwrap();
    })
    .await
    .expect("mixed-capability WAN quic-hy2 L3 fallback transfer timed out");

    assert_eq!(
        core_a.l4_mux_metrics().streams_opened,
        0,
        "initiator must open 0 L4Mux streams toward an l4_mux-disabled responder"
    );
    assert_eq!(
        core_b.l4_mux_metrics().streams_opened,
        0,
        "l4_mux-disabled responder must accept 0 L4Mux streams"
    );

    drop(core_a);
    drop(core_b);
    drop_insts(vec![node_a, node_b]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn quic_hy2_wan_20pct_directional_loss_multi_probe_rtt_bidir() {
    crate::utils::init_crypto_provider();

    // M3 verification: true 20% directional netem loss on the active sender's forward path
    // at 180 ms RTT (90 ms one-way), sustained for >= 22 seconds per direction so each
    // sender's Hy2BbrController crosses at least TWO 10-second ProbeRTT cycles cleanly
    // in BOTH upload (net_a -> net_b) and reverse -R download (net_b -> net_a).
    let mut network = TestNetwork::new();
    network.create_namespace("net_a", "192.0.2.1/24", "2001:db8:1::1/64");
    network.create_namespace("net_b", "192.0.2.2/24", "2001:db8:1::2/64");
    network.create_bridge("br_a");
    network.add_to_bridge("br_a", "net_a");
    network.add_to_bridge("br_a", "net_b");

    let ns_a = network.namespace("net_a").to_owned();
    let ns_b = network.namespace("net_b").to_owned();
    disable_veth_gso_gro(&ns_a);
    disable_veth_gso_gro(&ns_b);
    // Traffic net_a -> net_b egresses bridge br_a on veth_<ns_b>_h (20% forward loss);
    // return ACKs net_b -> net_a egress bridge br_a on veth_<ns_a>_h (0% loss).
    apply_host_netem_qdisc(&ns_b, &["limit", "10000", "delay", "90ms", "loss", "20%"]);
    apply_host_netem_qdisc(&ns_a, &["limit", "10000", "delay", "90ms"]);

    let process_runtime = CoreProcessRuntime::new();
    let net_name = "hbdp-hy2-wan-20pct-dir-probertt";
    let configure_auto = |flags: &mut crate::proto::common::Flags| {
        flags.transport_priority = "auto".to_owned();
    };

    let mut node_a = Instance::new_with_process_runtime(
        build_netns_toml(
            "wan-20dir-a",
            &ns_a,
            net_name,
            "198.51.100.1/24",
            Vec::new(),
            false,
            configure_auto,
        ),
        process_runtime.clone(),
    );
    let mut node_b = Instance::new_with_process_runtime(
        build_netns_toml(
            "wan-20dir-b",
            &ns_b,
            net_name,
            "198.51.100.2/24",
            vec!["quic-hy2://192.0.2.2:0".parse().unwrap()],
            false,
            configure_auto,
        ),
        process_runtime,
    );

    node_a.run().await.unwrap();
    node_b.run().await.unwrap();

    let core_a = node_a.get_core_instance();
    let core_b = node_b.get_core_instance();
    let hy2_url = first_listener_of_scheme(&core_b, "quic-hy2");
    node_a.add_connector_url(hy2_url);

    wait_direct_scheme_and_cost1(&core_a, node_b.peer_id(), "quic-hy2", None).await;
    wait_direct_scheme_and_cost1(&core_b, node_a.peer_id(), "quic-hy2", None).await;

    let net_a = NetNS::new(Some(ns_a.clone()));
    let net_b = NetNS::new(Some(ns_b.clone()));
    let ip_a: IpAddr = "198.51.100.1".parse().unwrap();
    let ip_b: IpAddr = "198.51.100.2".parse().unwrap();
    wait_tun_ipv4_ready(&net_a, ip_a).await;
    wait_tun_ipv4_ready(&net_b, ip_b).await;

    const MIN_SUSTAINED_DURATION: Duration = Duration::from_secs(20);
    const MAX_WRITE_DURATION: Duration = Duration::from_secs(45);
    const PATTERN_PERIOD: usize = 32 * 1024;
    debug_assert_eq!(bulk_pattern_byte(0), bulk_pattern_byte(PATTERN_PERIOD));
    debug_assert_eq!(
        bulk_pattern_byte(12_345),
        bulk_pattern_byte(12_345 + PATTERN_PERIOD)
    );
    let pattern_chunk: Arc<Vec<u8>> =
        Arc::new((0..PATTERN_PERIOD).map(bulk_pattern_byte).collect());
    let pattern_verify_table: Arc<Vec<u8>> =
        Arc::new((0..(PATTERN_PERIOD * 3)).map(bulk_pattern_byte).collect());
    let bbr_delta =
        |before: crate::tunnel::quic_hy2::brutal::Hy2BbrProbeRttSnapshot,
         after: crate::tunnel::quic_hy2::brutal::Hy2BbrProbeRttSnapshot| {
            (
                after.entries.saturating_sub(before.entries),
                after
                    .drained_completions
                    .saturating_sub(before.drained_completions),
                after.escapes.saturating_sub(before.escapes),
            )
        };

    // Phase 1: continuous upload (node_a -> node_b) under 20% forward directional loss until
    // node_a's Hy2BbrController completes >= 2 ProbeRTT cycles.
    let std_listener = net_b
        .run(|| std::net::TcpListener::bind((ip_b, 0)))
        .unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let srv_addr = std_listener.local_addr().unwrap();
    let listener = TcpListener::from_std(std_listener).unwrap();

    let (up_sent_before, up_drop_before) = read_host_netem_sent_and_dropped(&ns_b);
    let (_, up_ack_drop_before) = read_host_netem_sent_and_dropped(&ns_a);
    let up_bbr_before =
        crate::tunnel::quic_hy2::brutal::snapshot_test_hy2_bbr_probe_rtt(net_name, false);
    let up_stage = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let up_client_sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let up_srv_recvd = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let up_srv_recvd_task = up_srv_recvd.clone();
    let up_verify_table = pattern_verify_table.clone();
    let up_srv = tokio::spawn(async move {
        let (mut srv_stream, peer_addr) = listener.accept().await.unwrap();
        assert_eq!(peer_addr.ip(), ip_a);
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0usize;
        loop {
            let n = srv_stream.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            let pat_off = total % PATTERN_PERIOD;
            if buf[..n] != up_verify_table[pat_off..pat_off + n] {
                for (i, &b) in buf[..n].iter().enumerate() {
                    assert_eq!(
                        b,
                        bulk_pattern_byte(total + i),
                        "20pct-dir-upload: payload corruption at offset {}",
                        total + i
                    );
                }
            }
            total += n;
            up_srv_recvd_task.store(total, std::sync::atomic::Ordering::Relaxed);
        }
        let mut reply = [0u8; 10];
        reply[..2].copy_from_slice(b"OK");
        reply[2..].copy_from_slice(&(total as u64).to_be_bytes());
        srv_stream.write_all(&reply).await.unwrap();
        srv_stream.flush().await.unwrap();
        (listener, total)
    });

    let up_started = Instant::now();
    let up_stage_task = up_stage.clone();
    let up_client_sent_task = up_client_sent.clone();
    let up_res = tokio::time::timeout(Duration::from_secs(85), async {
        let mut client = net_a
            .run_async(|| TcpStream::connect(srv_addr))
            .await
            .unwrap();
        up_stage_task.store(1, std::sync::atomic::Ordering::Relaxed);
        let write_started = Instant::now();
        let mut sent = 0usize;
        loop {
            client.write_all(&pattern_chunk).await.unwrap();
            sent += pattern_chunk.len();
            up_client_sent_task.store(sent, std::sync::atomic::Ordering::Relaxed);
            let cur =
                crate::tunnel::quic_hy2::brutal::snapshot_test_hy2_bbr_probe_rtt(net_name, false);
            let (_, drained_d, esc_d) = bbr_delta(up_bbr_before, cur);
            if (drained_d + esc_d >= 2 && write_started.elapsed() >= MIN_SUSTAINED_DURATION)
                || write_started.elapsed() >= MAX_WRITE_DURATION
            {
                break;
            }
        }
        up_stage_task.store(2, std::sync::atomic::Ordering::Relaxed);
        client.flush().await.unwrap();
        client.shutdown().await.unwrap();
        up_stage_task.store(3, std::sync::atomic::Ordering::Relaxed);
        let mut reply = [0u8; 10];
        client.read_exact(&mut reply).await.unwrap();
        up_stage_task.store(4, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(&reply[..2], b"OK");
        let srv_total = u64::from_be_bytes(reply[2..10].try_into().unwrap()) as usize;
        assert_eq!(srv_total, sent, "20pct-dir-upload byte count mismatch");
        let (listener, verified_total) = up_srv.await.unwrap();
        assert_eq!(verified_total, sent);
        (listener, sent)
    })
    .await;
    let (listener, up_bytes) = match up_res {
        Ok(v) => v,
        Err(elapsed) => {
            let netem_a = read_host_netem_sent_and_dropped(&ns_a);
            let netem_b = read_host_netem_sent_and_dropped(&ns_b);
            let snaps_a = core_a.peer_snapshots().await;
            let bbr_cur =
                crate::tunnel::quic_hy2::brutal::snapshot_test_hy2_bbr_probe_rtt(net_name, false);
            panic!(
                "20% directional loss WAN quic-hy2 upload timed out ({elapsed}): stage={} client_sent={} srv_recvd={} bbr_before={:?} bbr_cur={:?} a_l4={:?} b_l4={:?} netem_a={:?} netem_b={:?} snaps_a={:?}",
                up_stage.load(std::sync::atomic::Ordering::Relaxed),
                up_client_sent.load(std::sync::atomic::Ordering::Relaxed),
                up_srv_recvd.load(std::sync::atomic::Ordering::Relaxed),
                up_bbr_before,
                bbr_cur,
                core_a.l4_mux_metrics(),
                core_b.l4_mux_metrics(),
                netem_a,
                netem_b,
                snaps_a
            );
        }
    };
    let up_elapsed = up_started.elapsed();
    let up_mbps = (up_bytes as f64 * 8.0) / up_elapsed.as_secs_f64() / 1_000_000.0;
    let (up_sent_after, up_drop_after) = read_host_netem_sent_and_dropped(&ns_b);
    let (_, up_ack_drop_after) = read_host_netem_sent_and_dropped(&ns_a);
    let up_bbr_after =
        crate::tunnel::quic_hy2::brutal::snapshot_test_hy2_bbr_probe_rtt(net_name, false);
    let (up_bbr_entries, up_bbr_drained, up_bbr_escapes) = bbr_delta(up_bbr_before, up_bbr_after);
    let up_sent_delta = up_sent_after.saturating_sub(up_sent_before);
    let up_drop_delta = up_drop_after.saturating_sub(up_drop_before);
    let up_ack_drop_delta = up_ack_drop_after.saturating_sub(up_ack_drop_before);
    let up_loss_ratio = if up_sent_delta + up_drop_delta > 0 {
        up_drop_delta as f64 / (up_sent_delta + up_drop_delta) as f64
    } else {
        0.0
    };
    eprintln!(
        "quic_hy2_wan_20pct_directional_loss upload: elapsed={:.2}s bytes={} goodput={:.2} Mbps netem_sent_pkts={} netem_dropped_pkts={} observed_loss={:.1}% ack_drops={} probe_rtt=(entries={}, drained={}, escapes={})",
        up_elapsed.as_secs_f64(),
        up_bytes,
        up_mbps,
        up_sent_delta,
        up_drop_delta,
        up_loss_ratio * 100.0,
        up_ack_drop_delta,
        up_bbr_entries,
        up_bbr_drained,
        up_bbr_escapes
    );
    assert!(
        up_bbr_entries >= 2 && (up_bbr_drained + up_bbr_escapes) >= 2 && up_bbr_drained >= 1,
        "upload Hy2BbrController must complete >=2 ProbeRTT cycles with >=1 drained sample (entries={up_bbr_entries}, drained={up_bbr_drained}, escapes={up_bbr_escapes})"
    );
    assert!(
        up_drop_delta >= 500 && (0.14..=0.26).contains(&up_loss_ratio),
        "expected true ~20% forward directional loss on net_a->net_b during upload (sent={up_sent_delta}, dropped={up_drop_delta}, ratio={up_loss_ratio:.3})"
    );
    assert_eq!(
        up_ack_drop_delta, 0,
        "expected 0 return-ACK netem drops on net_b->net_a during directional upload"
    );
    assert!(
        up_mbps >= 3.0,
        "20% directional loss WAN quic-hy2 upload collapsed: {up_mbps:.2} Mbps < 3.0 Mbps"
    );

    // Phase 2: Flip 20% directional loss to net_b -> net_a (veth_<ns_a>_h) and run reverse -R
    // download until node_b's Hy2BbrController completes >= 2 ProbeRTT cycles.
    apply_host_netem_qdisc(&ns_a, &["limit", "10000", "delay", "90ms", "loss", "20%"]);
    apply_host_netem_qdisc(&ns_b, &["limit", "10000", "delay", "90ms"]);

    let (dl_sent_before, dl_drop_before) = read_host_netem_sent_and_dropped(&ns_a);
    let (_, dl_ack_drop_before) = read_host_netem_sent_and_dropped(&ns_b);
    let dl_bbr_before =
        crate::tunnel::quic_hy2::brutal::snapshot_test_hy2_bbr_probe_rtt(net_name, true);
    let dl_stage = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dl_srv_sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dl_cli_recvd = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dl_started = Instant::now();
    let dl_srv_sent_task = dl_srv_sent.clone();
    let dl_pattern_chunk = pattern_chunk.clone();
    let dl_srv = tokio::spawn(async move {
        let (mut srv_stream, peer_addr) = listener.accept().await.unwrap();
        assert_eq!(peer_addr.ip(), ip_a);
        let write_started = Instant::now();
        let mut sent = 0usize;
        loop {
            srv_stream.write_all(&dl_pattern_chunk).await.unwrap();
            sent += dl_pattern_chunk.len();
            dl_srv_sent_task.store(sent, std::sync::atomic::Ordering::Relaxed);
            let cur =
                crate::tunnel::quic_hy2::brutal::snapshot_test_hy2_bbr_probe_rtt(net_name, true);
            let (_, drained_d, esc_d) = bbr_delta(dl_bbr_before, cur);
            if (drained_d + esc_d >= 2 && write_started.elapsed() >= MIN_SUSTAINED_DURATION)
                || write_started.elapsed() >= MAX_WRITE_DURATION
            {
                break;
            }
        }
        srv_stream.flush().await.unwrap();
        srv_stream.shutdown().await.unwrap();
        let mut ack = [0u8; 10];
        srv_stream.read_exact(&mut ack).await.unwrap();
        assert_eq!(&ack[..2], b"OK");
        let cli_total = u64::from_be_bytes(ack[2..10].try_into().unwrap()) as usize;
        assert_eq!(cli_total, sent, "20pct-dir-download byte count mismatch");
        sent
    });

    let dl_stage_task = dl_stage.clone();
    let dl_cli_recvd_task = dl_cli_recvd.clone();
    let dl_res = tokio::time::timeout(Duration::from_secs(85), async {
        let mut client = net_a
            .run_async(|| TcpStream::connect(srv_addr))
            .await
            .unwrap();
        dl_stage_task.store(1, std::sync::atomic::Ordering::Relaxed);
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0usize;
        loop {
            let n = client.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            let pat_off = total % PATTERN_PERIOD;
            if buf[..n] != pattern_verify_table[pat_off..pat_off + n] {
                for (i, &b) in buf[..n].iter().enumerate() {
                    assert_eq!(
                        b,
                        bulk_pattern_byte(total + i),
                        "20pct-dir-download: payload corruption at offset {}",
                        total + i
                    );
                }
            }
            total += n;
            dl_cli_recvd_task.store(total, std::sync::atomic::Ordering::Relaxed);
        }
        dl_stage_task.store(2, std::sync::atomic::Ordering::Relaxed);
        let mut ack = [0u8; 10];
        ack[..2].copy_from_slice(b"OK");
        ack[2..].copy_from_slice(&(total as u64).to_be_bytes());
        client.write_all(&ack).await.unwrap();
        client.flush().await.unwrap();
        dl_stage_task.store(3, std::sync::atomic::Ordering::Relaxed);
        let srv_sent = dl_srv.await.unwrap();
        assert_eq!(total, srv_sent);
        total
    })
    .await;
    let dl_bytes = match dl_res {
        Ok(v) => v,
        Err(elapsed) => {
            let netem_a = read_host_netem_sent_and_dropped(&ns_a);
            let netem_b = read_host_netem_sent_and_dropped(&ns_b);
            let snaps_b = core_b.peer_snapshots().await;
            let bbr_cur =
                crate::tunnel::quic_hy2::brutal::snapshot_test_hy2_bbr_probe_rtt(net_name, true);
            panic!(
                "20% directional loss WAN quic-hy2 reverse download timed out ({elapsed}): stage={} srv_sent={} cli_recvd={} bbr_before={:?} bbr_cur={:?} a_l4={:?} b_l4={:?} netem_a={:?} netem_b={:?} snaps_b={:?}",
                dl_stage.load(std::sync::atomic::Ordering::Relaxed),
                dl_srv_sent.load(std::sync::atomic::Ordering::Relaxed),
                dl_cli_recvd.load(std::sync::atomic::Ordering::Relaxed),
                dl_bbr_before,
                bbr_cur,
                core_a.l4_mux_metrics(),
                core_b.l4_mux_metrics(),
                netem_a,
                netem_b,
                snaps_b
            );
        }
    };
    let dl_elapsed = dl_started.elapsed();
    let dl_mbps = (dl_bytes as f64 * 8.0) / dl_elapsed.as_secs_f64() / 1_000_000.0;
    let (dl_sent_after, dl_drop_after) = read_host_netem_sent_and_dropped(&ns_a);
    let (_, dl_ack_drop_after) = read_host_netem_sent_and_dropped(&ns_b);
    let dl_bbr_after =
        crate::tunnel::quic_hy2::brutal::snapshot_test_hy2_bbr_probe_rtt(net_name, true);
    let (dl_bbr_entries, dl_bbr_drained, dl_bbr_escapes) = bbr_delta(dl_bbr_before, dl_bbr_after);
    let dl_sent_delta = dl_sent_after.saturating_sub(dl_sent_before);
    let dl_drop_delta = dl_drop_after.saturating_sub(dl_drop_before);
    let dl_ack_drop_delta = dl_ack_drop_after.saturating_sub(dl_ack_drop_before);
    let dl_loss_ratio = if dl_sent_delta + dl_drop_delta > 0 {
        dl_drop_delta as f64 / (dl_sent_delta + dl_drop_delta) as f64
    } else {
        0.0
    };
    eprintln!(
        "quic_hy2_wan_20pct_directional_loss download(-R): elapsed={:.2}s bytes={} goodput={:.2} Mbps netem_sent_pkts={} netem_dropped_pkts={} observed_loss={:.1}% ack_drops={} probe_rtt=(entries={}, drained={}, escapes={})",
        dl_elapsed.as_secs_f64(),
        dl_bytes,
        dl_mbps,
        dl_sent_delta,
        dl_drop_delta,
        dl_loss_ratio * 100.0,
        dl_ack_drop_delta,
        dl_bbr_entries,
        dl_bbr_drained,
        dl_bbr_escapes
    );
    assert!(
        dl_bbr_entries >= 2 && (dl_bbr_drained + dl_bbr_escapes) >= 2 && dl_bbr_drained >= 1,
        "reverse download Hy2BbrController must complete >=2 ProbeRTT cycles with >=1 drained sample (entries={dl_bbr_entries}, drained={dl_bbr_drained}, escapes={dl_bbr_escapes})"
    );
    assert!(
        dl_drop_delta >= 500 && (0.14..=0.26).contains(&dl_loss_ratio),
        "expected true ~20% forward directional loss on net_b->net_a during reverse download (sent={dl_sent_delta}, dropped={dl_drop_delta}, ratio={dl_loss_ratio:.3})"
    );
    assert_eq!(
        dl_ack_drop_delta, 0,
        "expected 0 return-ACK netem drops on net_a->net_b during directional reverse download"
    );
    assert!(
        dl_mbps >= 3.0,
        "20% directional loss WAN quic-hy2 reverse download collapsed: {dl_mbps:.2} Mbps < 3.0 Mbps"
    );
    assert!(
        core_a.l4_mux_metrics().streams_opened >= 2 && core_b.l4_mux_metrics().streams_opened >= 2,
        "expected transparent WAN L4Mux for both sustained 20% directional loss transfers"
    );

    drop(core_a);
    drop(core_b);
    drop_insts(vec![node_a, node_b]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn quic_hy2_wan_backpressured_download_disconnect_and_responder_shutdown() {
    crate::utils::init_crypto_provider();

    // H3 verification (both kernel TUN and --use-smoltcp): saturate client receive buffers +
    // TcpProxyService copy buffer during a reverse download, then close the pinned quic-hy2
    // PeerConn while a standby tcp:// PeerConn survives. Client must observe ConnectionReset
    // (never hang or receive clean EOF).
    for use_smoltcp_init in [false, true] {
        let mut network = TestNetwork::new();
        network.create_namespace("net_a", "192.0.2.1/24", "2001:db8:1::1/64");
        network.create_namespace("net_b", "192.0.2.2/24", "2001:db8:1::2/64");
        network.create_bridge("br_a");
        network.add_to_bridge("br_a", "net_a");
        network.add_to_bridge("br_a", "net_b");
        apply_netem_qdisc(
            network.namespace("net_a"),
            &["limit", "10000", "delay", "75ms"],
        );
        apply_netem_qdisc(
            network.namespace("net_b"),
            &["limit", "10000", "delay", "75ms"],
        );

        let process_runtime = CoreProcessRuntime::new();
        let net_name = if use_smoltcp_init {
            "hbdp-hy2-bp-dl-smoltcp"
        } else {
            "hbdp-hy2-bp-dl-kernel"
        };

        let mut node_a = Instance::new_with_process_runtime(
            build_netns_toml(
                "bp-dl-a",
                network.namespace("net_a"),
                net_name,
                "198.51.100.1/24",
                Vec::new(),
                false,
                |flags| {
                    flags.transport_priority = "auto".to_owned();
                    flags.use_smoltcp = use_smoltcp_init;
                },
            ),
            process_runtime.clone(),
        );
        let mut node_b = Instance::new_with_process_runtime(
            build_netns_toml(
                "bp-dl-b",
                network.namespace("net_b"),
                net_name,
                "198.51.100.2/24",
                vec![
                    "quic-hy2://192.0.2.2:0".parse().unwrap(),
                    "tcp://192.0.2.2:0".parse().unwrap(),
                ],
                false,
                |flags| {
                    flags.transport_priority = "auto".to_owned();
                    flags.use_smoltcp = false;
                },
            ),
            process_runtime,
        );

        node_a.run().await.unwrap();
        node_b.run().await.unwrap();

        let core_a = node_a.get_core_instance();
        let core_b = node_b.get_core_instance();
        let hy2_url = first_listener_of_scheme(&core_b, "quic-hy2");
        let tcp_url = first_listener_of_scheme(&core_b, "tcp");
        node_a.add_connector_url(hy2_url);
        wait_direct_scheme_and_cost1(&core_a, node_b.peer_id(), "quic-hy2", None).await;
        wait_direct_scheme_and_cost1(&core_b, node_a.peer_id(), "quic-hy2", None).await;

        node_a.add_connector_url(tcp_url);
        wait_for_condition_named(
            || async {
                core_a.peer_snapshots().await.into_iter().any(|p| {
                    p.peer_id == node_b.peer_id()
                        && p.conns.iter().any(|c| {
                            c.tunnel
                                .as_ref()
                                .is_some_and(|t| t.tunnel_type == "quic-hy2")
                        })
                        && p.conns
                            .iter()
                            .any(|c| c.tunnel.as_ref().is_some_and(|t| t.tunnel_type == "tcp"))
                })
            },
            Duration::from_secs(15),
            "standby tcp PeerConn alongside primary quic-hy2",
        )
        .await;

        let net_a = NetNS::new(Some(network.namespace("net_a").to_owned()));
        let net_b = NetNS::new(Some(network.namespace("net_b").to_owned()));
        let ip_a: IpAddr = "198.51.100.1".parse().unwrap();
        let ip_b: IpAddr = "198.51.100.2".parse().unwrap();
        wait_tun_ipv4_ready(&net_a, ip_a).await;
        wait_tun_ipv4_ready(&net_b, ip_b).await;

        let std_listener = net_b
            .run(|| std::net::TcpListener::bind((ip_b, 0)))
            .unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let srv_addr = std_listener.local_addr().unwrap();
        let listener = TcpListener::from_std(std_listener).unwrap();

        let (saturated_tx, saturated_rx) = tokio::sync::oneshot::channel::<()>();
        let srv_task = tokio::spawn(async move {
            let (mut srv_stream, peer_addr) = listener.accept().await.unwrap();
            assert_eq!(peer_addr.ip(), ip_a);
            let chunk = vec![0x42u8; 32 * 1024];
            let mut written = 0usize;
            let mut saturated_tx = Some(saturated_tx);
            loop {
                match tokio::time::timeout(Duration::from_millis(800), srv_stream.write(&chunk))
                    .await
                {
                    Ok(Ok(0)) | Ok(Err(_)) => break,
                    Ok(Ok(n)) => {
                        written += n;
                    }
                    Err(_) => {
                        assert!(
                            written > 0,
                            "server must write buffered data before hitting backpressure stall"
                        );
                        if let Some(tx) = saturated_tx.take() {
                            let _ = tx.send(());
                        }
                        break;
                    }
                }
            }
            // Keep server socket alive until test ends so server never sends FIN.
            tokio::time::sleep(Duration::from_secs(15)).await;
            drop(srv_stream);
            listener
        });

        let mut client = net_a
            .run_async(|| async {
                let sock = tokio::net::TcpSocket::new_v4().unwrap();
                let _ = sock.set_recv_buffer_size(16 * 1024);
                sock.connect(srv_addr).await.unwrap()
            })
            .await;

        // Wait until the client's receive buffer, TcpProxyService's copy buffer, and the L4Mux
        // stream window are completely backpressured (`srv_stream.write` stalled for 800ms) while
        // client reads zero bytes.
        tokio::time::timeout(Duration::from_secs(25), saturated_rx)
            .await
            .expect("reverse download failed to hit end-to-end backpressure stall")
            .unwrap();
        assert!(
            core_a.l4_mux_metrics().streams_opened >= 1,
            "backpressured reverse download must run over transparent WAN L4Mux (use_smoltcp={use_smoltcp_init})"
        );
        let (active_before, aborts_before) =
            core_a.l4_mux_tun_proxy_active_and_aborted_flows().await;
        assert_eq!(
            active_before, 1,
            "expected 1 active L4MuxSrc proxy flow before PeerConn close (use_smoltcp={use_smoltcp_init})"
        );

        // Close ONLY the pinned quic-hy2 PeerConn while standby tcp:// remains open.
        let hy2_conn_id = core_a
            .peer_snapshots()
            .await
            .into_iter()
            .find(|p| p.peer_id == node_b.peer_id())
            .and_then(|p| {
                p.conns.into_iter().find_map(|c| {
                    if c.tunnel
                        .as_ref()
                        .is_some_and(|t| t.tunnel_type == "quic-hy2")
                    {
                        uuid::Uuid::parse_str(&c.conn_id).ok()
                    } else {
                        None
                    }
                })
            })
            .expect("expected active quic-hy2 PeerConn");
        core_a
            .close_peer_conn(node_b.peer_id(), &hy2_conn_id)
            .await
            .unwrap();

        // Prove that TcpProxyService::connect_to_nat_dst exits copy_bidirectional, arms
        // abortive teardown, drops src_stream, and closes the TcpNatEntry WHILE client is
        // STILL reading zero bytes (before any client read reopens the receive window!).
        wait_for_condition_named(
            || async {
                let (active_now, aborts_now) =
                    core_a.l4_mux_tun_proxy_active_and_aborted_flows().await;
                active_now == 0 && aborts_now > aborts_before
            },
            Duration::from_secs(5),
            "initiator proxy copy task must abort and drop src_stream while client reads zero bytes",
        )
        .await;

        let mut drain_buf = vec![0u8; 64 * 1024];
        let mut saw_reset = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(rem, client.read(&mut drain_buf)).await {
                Ok(Ok(0)) => panic!(
                    "backpressured download (use_smoltcp={use_smoltcp_init}) got clean EOF instead of ConnectionReset"
                ),
                Ok(Ok(_)) => continue,
                Ok(Err(err)) => {
                    assert_eq!(
                        err.kind(),
                        std::io::ErrorKind::ConnectionReset,
                        "expected ConnectionReset on backpressured download (use_smoltcp={use_smoltcp_init}), got {err:?}"
                    );
                    saw_reset = true;
                    break;
                }
                Err(_) => break,
            }
        }
        assert!(
            saw_reset,
            "backpressured download (use_smoltcp={use_smoltcp_init}) hung instead of propagating ConnectionReset"
        );
        drop(client);
        srv_task.abort();
        drop(core_a);
        drop(core_b);
        drop_insts(vec![node_a, node_b]).await;
    }

    // H4 verification: stop the RESPONDER instance (node_b) mid-upload while node_b's local
    // service socket in net_b is still reading. Responder shutdown MUST abort established
    // responder sockets and drain their reverse-NAT RST packets BEFORE clearing ResponderTunNatTable,
    // so the local service socket observes ConnectionReset under the original client VIP tuple.
    let mut network = TestNetwork::new();
    network.create_namespace("net_a", "192.0.2.1/24", "2001:db8:1::1/64");
    network.create_namespace("net_b", "192.0.2.2/24", "2001:db8:1::2/64");
    network.create_bridge("br_a");
    network.add_to_bridge("br_a", "net_a");
    network.add_to_bridge("br_a", "net_b");
    apply_netem_qdisc(
        network.namespace("net_a"),
        &["limit", "10000", "delay", "75ms"],
    );
    apply_netem_qdisc(
        network.namespace("net_b"),
        &["limit", "10000", "delay", "75ms"],
    );

    let process_runtime = CoreProcessRuntime::new();
    let net_name = "hbdp-hy2-resp-shutdown-rst";
    let mut node_a = Instance::new_with_process_runtime(
        build_netns_toml(
            "resp-stop-a",
            network.namespace("net_a"),
            net_name,
            "198.51.100.1/24",
            Vec::new(),
            false,
            |flags| {
                flags.transport_priority = "auto".to_owned();
            },
        ),
        process_runtime.clone(),
    );
    let mut node_b = Instance::new_with_process_runtime(
        build_netns_toml(
            "resp-stop-b",
            network.namespace("net_b"),
            net_name,
            "198.51.100.2/24",
            vec!["quic-hy2://192.0.2.2:0".parse().unwrap()],
            false,
            |flags| {
                flags.transport_priority = "auto".to_owned();
            },
        ),
        process_runtime,
    );

    node_a.run().await.unwrap();
    node_b.run().await.unwrap();

    let core_a = node_a.get_core_instance();
    let core_b = node_b.get_core_instance();
    let hy2_url = first_listener_of_scheme(&core_b, "quic-hy2");
    node_a.add_connector_url(hy2_url);
    wait_direct_scheme_and_cost1(&core_a, node_b.peer_id(), "quic-hy2", None).await;
    wait_direct_scheme_and_cost1(&core_b, node_a.peer_id(), "quic-hy2", None).await;

    let net_a = NetNS::new(Some(network.namespace("net_a").to_owned()));
    let net_b = NetNS::new(Some(network.namespace("net_b").to_owned()));
    let ip_a: IpAddr = "198.51.100.1".parse().unwrap();
    let ip_b: IpAddr = "198.51.100.2".parse().unwrap();
    wait_tun_ipv4_ready(&net_a, ip_a).await;
    wait_tun_ipv4_ready(&net_b, ip_b).await;

    let std_listener = net_b
        .run(|| std::net::TcpListener::bind((ip_b, 0)))
        .unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let srv_addr = std_listener.local_addr().unwrap();
    let listener = TcpListener::from_std(std_listener).unwrap();

    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let srv_task = tokio::spawn(async move {
        let (mut srv_stream, peer_addr) = listener.accept().await.unwrap();
        assert_eq!(peer_addr.ip(), ip_a);
        let mut prefix = [0u8; 12];
        srv_stream.read_exact(&mut prefix).await.unwrap();
        assert_eq!(&prefix, b"PARTIAL_STOP");
        let _ = ready_tx.send(());
        let mut tail = [0u8; 64];
        let res = tokio::time::timeout(Duration::from_secs(10), srv_stream.read(&mut tail))
            .await
            .expect("local service read timed out during responder instance shutdown");
        let err =
            res.expect_err("responder shutdown mid-upload must yield ConnectionReset, not EOF");
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::ConnectionReset,
            "expected ConnectionReset on responder local service during responder shutdown, got {err:?}"
        );
    });

    let mut client = net_a
        .run_async(|| TcpStream::connect(srv_addr))
        .await
        .unwrap();
    client.write_all(b"PARTIAL_STOP").await.unwrap();
    client.flush().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), ready_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(
        core_b.l4_mux_metrics().streams_opened >= 1,
        "responder shutdown test upload must run over transparent WAN L4Mux"
    );

    // Stop ONLY node_b (responder) while node_a and the local service socket stay alive.
    drop(core_b);
    drop_insts(vec![node_b]).await;
    srv_task.await.unwrap();

    drop(client);
    drop(core_a);
    drop_insts(vec![node_a]).await;
}
