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

use super::{InstanceTestExt as _, drop_insts, get_host_veth_name, network::TestNetwork};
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

    assert_zero_internal_drops(&core_a, &format!("{label} node_a"));
    assert_zero_internal_drops(&core_b, &format!("{label} node_b"));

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
        // Single-stream outer-TCP transports (`tls-stealth`, `tcp`) use standard 128 KiB
        // `TCP_NOTSENT_LOWAT` (+ 64 KiB TLS flush batch) so high-BDP WAN `cwnd` scales freely
        // while keeping unsent `sk_write_queue` FIFO delay bounded (~120-160 ms at 20 Mbps).
        Duration::from_millis(250)
    };
    assert!(
        delta <= max_delta,
        "{label}: loaded UDP echo p95 ({loaded_p95:?}) - unloaded p50 ({unloaded_p50:?}) = {delta:?} > {max_delta:?}"
    );

    drop_insts(vec![node_a, node_b]).await;
}
