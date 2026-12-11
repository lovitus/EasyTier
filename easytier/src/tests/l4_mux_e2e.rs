use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use easytier_core::{
    config::{
        PeerId,
        toml::{ConfigLoader as _, PortForwardConfig, TomlConfig},
    },
    process_runtime::CoreProcessRuntime,
};
use rand::rngs::OsRng;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
    task::JoinSet,
};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::{
    common::{config::NetworkIdentity, global_ctx::GlobalCtx},
    instance::composition::{NativeCoreInstance, runtime_core_host_adapters},
    proto::{
        acl::{Acl, AclV1, Action, Chain, ChainType, Protocol, Rule},
        common::SecureModeConfig,
    },
    tunnel::common::tests::wait_for_condition_named,
};

struct E2eNode {
    instance: Arc<NativeCoreInstance>,
    _packet_rx: mpsc::Receiver<Vec<u8>>,
}

impl E2eNode {
    fn peer_id(&self) -> PeerId {
        self.instance.peer_id()
    }

    fn first_quic_hy2_listener(&self) -> url::Url {
        self.instance
            .running_listeners()
            .into_iter()
            .find(|u| u.scheme() == "quic-hy2")
            .expect("node must have a running quic-hy2 listener")
    }

    async fn stop(self) {
        self.instance.stop().await;
    }
}

async fn reserve_free_tcp_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn reserve_free_udp_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn generate_secure_mode_config() -> SecureModeConfig {
    let private = StaticSecret::random_from_rng(OsRng);
    let public = PublicKey::from(&private);
    SecureModeConfig {
        enabled: true,
        local_private_key: Some(BASE64_STANDARD.encode(private.as_bytes())),
        local_public_key: Some(BASE64_STANDARD.encode(public.as_bytes())),
    }
}

fn build_no_tun_toml(
    inst_name: &str,
    network_name: &str,
    network_secret: &str,
    ipv4: &str,
    listeners: Vec<url::Url>,
    configure: impl FnOnce(&TomlConfig, &mut crate::proto::common::Flags),
) -> TomlConfig {
    let config = TomlConfig::default();
    config.set_inst_name(inst_name.to_owned());
    config.set_network_identity(NetworkIdentity::new(
        network_name.to_owned(),
        network_secret.to_owned(),
    ));
    config.set_ipv4(Some(ipv4.parse().unwrap()));
    config.set_ipv6(None);
    config.set_dhcp(false);
    config.set_listeners(listeners);
    config.set_stun_servers(Some(Vec::new()));
    config.set_stun_servers_v6(Some(Vec::new()));
    config.set_tcp_stun_servers(Some(Vec::new()));

    let mut flags = config.get_flags();
    flags.no_tun = true;
    flags.use_smoltcp = true;
    flags.enable_ipv6 = false;
    flags.bind_device = false;
    flags.disable_upnp = true;
    flags.disable_tcp_hole_punching = true;
    flags.disable_udp_hole_punching = true;
    flags.disable_sym_hole_punching = true;
    configure(&config, &mut flags);
    config.set_flags(flags);
    config
}

async fn start_no_tun_node(
    process_runtime: Arc<CoreProcessRuntime>,
    toml_config: TomlConfig,
    l4_mux_enabled: bool,
) -> E2eNode {
    let global_ctx = Arc::new(GlobalCtx::new(toml_config.clone()));
    let (packet_tx, packet_rx) = mpsc::channel(64);
    let mut adapters = runtime_core_host_adapters(global_ctx, process_runtime, Arc::new(packet_tx));
    adapters.config.l4_mux_enabled = l4_mux_enabled;
    adapters.proxy_cidr_monitor_enabled = false;

    let instance = NativeCoreInstance::from_toml(toml_config, adapters)
        .expect("E2E NativeCoreInstance should build cleanly");
    instance.start().await.unwrap();

    E2eNode {
        instance,
        _packet_rx: packet_rx,
    }
}

async fn wait_direct_quic_hy2_route(
    node: &E2eNode,
    target_peer_id: PeerId,
    expected_l4_mux_flag: Option<bool>,
) {
    wait_for_condition_named(
        || async {
            let peers = node.instance.peer_snapshots().await;
            let has_direct_hy2 = peers.into_iter().any(|peer| {
                peer.peer_id == target_peer_id
                    && peer.conns.iter().any(|conn| {
                        conn.tunnel
                            .as_ref()
                            .is_some_and(|tunnel| tunnel.tunnel_type == "quic-hy2")
                    })
            });
            let routes = node.instance.route_snapshots().await;
            let route_matches = routes.into_iter().any(|route| {
                route.peer_id == target_peer_id
                    && route.cost == 1
                    && expected_l4_mux_flag.is_none_or(|expected| {
                        route
                            .feature_flag
                            .as_ref()
                            .is_some_and(|flag| flag.l4_mux == expected)
                    })
            });
            has_direct_hy2 && route_matches
        },
        Duration::from_secs(15),
        "direct quic-hy2 peer and cost-1 route",
    )
    .await;
}

async fn spawn_tcp_echo_server() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65_536];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) => {
                            let _ = stream.shutdown().await;
                            break;
                        }
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
        }
    });
    (port, handle)
}

async fn spawn_udp_echo_server() -> (u16, tokio::task::JoinHandle<()>) {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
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

async fn socks5_read_reply(stream: &mut TcpStream) -> (u8, SocketAddr) {
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await.unwrap();
    assert_eq!(head[0], 0x05);
    let reply_code = head[1];
    let ip = match head[3] {
        0x01 => {
            let mut octets = [0u8; 4];
            stream.read_exact(&mut octets).await.unwrap();
            IpAddr::V4(Ipv4Addr::from(octets))
        }
        0x04 => {
            let mut octets = [0u8; 16];
            stream.read_exact(&mut octets).await.unwrap();
            IpAddr::V6(Ipv6Addr::from(octets))
        }
        other => panic!("unexpected SOCKS5 reply ATYP {other}"),
    };
    let mut port_buf = [0u8; 2];
    stream.read_exact(&mut port_buf).await.unwrap();
    (
        reply_code,
        SocketAddr::new(ip, u16::from_be_bytes(port_buf)),
    )
}

async fn socks5_connect(socks_addr: SocketAddr, target: SocketAddr) -> Result<TcpStream, u8> {
    let mut stream = TcpStream::connect(socks_addr).await.unwrap();
    stream.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut method = [0u8; 2];
    stream.read_exact(&mut method).await.unwrap();
    assert_eq!(method, [0x05, 0x00]);

    let IpAddr::V4(v4) = target.ip() else {
        panic!("test helper supports IPv4 targets");
    };
    let mut req = Vec::with_capacity(10);
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x01]);
    req.extend_from_slice(&v4.octets());
    req.extend_from_slice(&target.port().to_be_bytes());
    stream.write_all(&req).await.unwrap();

    let (reply_code, _) = socks5_read_reply(&mut stream).await;
    if reply_code == 0x00 {
        Ok(stream)
    } else {
        Err(reply_code)
    }
}

async fn socks5_udp_associate(socks_addr: SocketAddr) -> (TcpStream, SocketAddr) {
    let mut ctrl = TcpStream::connect(socks_addr).await.unwrap();
    ctrl.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut method = [0u8; 2];
    ctrl.read_exact(&mut method).await.unwrap();
    assert_eq!(method, [0x05, 0x00]);

    ctrl.write_all(&[0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
        .unwrap();
    let (reply_code, relay_addr) = socks5_read_reply(&mut ctrl).await;
    assert_eq!(reply_code, 0x00, "UDP ASSOCIATE failed with {reply_code}");
    (ctrl, relay_addr)
}

fn encode_socks5_udp_packet(dst: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let IpAddr::V4(v4) = dst.ip() else {
        panic!("test helper supports IPv4 targets");
    };
    let mut out = Vec::with_capacity(10 + payload.len());
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    out.extend_from_slice(&v4.octets());
    out.extend_from_slice(&dst.port().to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn decode_socks5_udp_packet(frame: &[u8]) -> (SocketAddr, &[u8]) {
    assert!(frame.len() >= 10);
    assert_eq!(&frame[..3], &[0x00, 0x00, 0x00]);
    match frame[3] {
        0x01 => {
            let ip = Ipv4Addr::new(frame[4], frame[5], frame[6], frame[7]);
            let port = u16::from_be_bytes([frame[8], frame[9]]);
            (SocketAddr::new(IpAddr::V4(ip), port), &frame[10..])
        }
        0x04 => {
            assert!(frame.len() >= 22);
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&frame[4..20]);
            let port = u16::from_be_bytes([frame[20], frame[21]]);
            (
                SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port),
                &frame[22..],
            )
        }
        other => panic!("unexpected SOCKS5 UDP ATYP {other}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_e2e_l4_mux_socks5_tcp_and_udp() {
    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();
    let socks_port = reserve_free_tcp_port().await;
    let socks_addr: SocketAddr = format!("127.0.0.1:{socks_port}").parse().unwrap();

    let (tcp_echo_port, tcp_echo_task) = spawn_tcp_echo_server().await;
    let (udp_echo_port, udp_echo_task) = spawn_udp_echo_server().await;

    let node_a = start_no_tun_node(
        process_runtime.clone(),
        build_no_tun_toml(
            "l4-socks-a",
            "l4-mux-socks5-mesh",
            "l4-mux-secret",
            "198.18.10.1/24",
            Vec::new(),
            |cfg, _| {
                cfg.set_socks5_portal(Some(format!("socks5://{socks_addr}").parse().unwrap()));
            },
        ),
        true,
    )
    .await;

    let node_b = start_no_tun_node(
        process_runtime,
        build_no_tun_toml(
            "l4-socks-b",
            "l4-mux-socks5-mesh",
            "l4-mux-secret",
            "198.18.10.2/24",
            vec!["quic-hy2://127.0.0.1:0".parse().unwrap()],
            |_, _| {},
        ),
        true,
    )
    .await;

    node_a
        .instance
        .add_connector(node_b.first_quic_hy2_listener())
        .unwrap();

    wait_direct_quic_hy2_route(&node_a, node_b.peer_id(), Some(true)).await;
    wait_direct_quic_hy2_route(&node_b, node_a.peer_id(), Some(true)).await;

    // 1. Multi-stream SOCKS5 CONNECT over default quic-hy2 (JitterBbr) via L4MuxTcp.
    let target_tcp: SocketAddr = format!("198.18.10.2:{tcp_echo_port}").parse().unwrap();
    let mut tcp_tasks = JoinSet::new();
    for stream_idx in 0..4usize {
        tcp_tasks.spawn(async move {
            let mut stream = socks5_connect(socks_addr, target_tcp)
                .await
                .expect("SOCKS5 CONNECT should succeed via L4Mux");
            let payload: Vec<u8> = (0..(128 * 1024))
                .map(|i| ((i + stream_idx * 17) & 0xff) as u8)
                .collect();
            stream.write_all(&payload).await.unwrap();
            stream.flush().await.unwrap();
            stream.shutdown().await.unwrap();

            let mut received = Vec::with_capacity(payload.len());
            stream.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, payload);
        });
    }
    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(res) = tcp_tasks.join_next().await {
            res.unwrap();
        }
    })
    .await
    .expect("multi-stream SOCKS5 CONNECT via L4Mux timed out");

    // 2. SOCKS5 UDP ASSOCIATE: both 512B and 1500B payloads stay on L4MuxUdp (1500B fragmented <= 1380B).
    let (ctrl, udp_relay_addr) = socks5_udp_associate(socks_addr).await;
    let udp_client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let target_udp: SocketAddr = format!("198.18.10.2:{udp_echo_port}").parse().unwrap();

    let small_payload = vec![0x42u8; 512];
    let small_req = encode_socks5_udp_packet(target_udp, &small_payload);
    udp_client
        .send_to(&small_req, udp_relay_addr)
        .await
        .unwrap();
    let mut recv_buf = vec![0u8; 65_536];
    let (n, _) = tokio::time::timeout(Duration::from_secs(10), udp_client.recv_from(&mut recv_buf))
        .await
        .expect("SOCKS5 L4Mux UDP echo timed out")
        .unwrap();
    let (from_addr, small_echo) = decode_socks5_udp_packet(&recv_buf[..n]);
    assert_eq!(from_addr, target_udp);
    assert_eq!(small_echo, small_payload.as_slice());

    let large_payload = vec![0x7au8; 1500];
    let large_req = encode_socks5_udp_packet(target_udp, &large_payload);
    udp_client
        .send_to(&large_req, udp_relay_addr)
        .await
        .unwrap();
    let (n, _) = tokio::time::timeout(Duration::from_secs(10), udp_client.recv_from(&mut recv_buf))
        .await
        .expect("SOCKS5 fragmented L4Mux UDP echo timed out")
        .unwrap();
    let (from_addr, large_echo) = decode_socks5_udp_packet(&recv_buf[..n]);
    assert_eq!(from_addr, target_udp);
    assert_eq!(large_echo, large_payload.as_slice());

    drop(ctrl);

    wait_for_condition_named(
        || async {
            node_a.instance.l4_mux_metrics().active_streams == 0
                && node_b.instance.l4_mux_metrics().active_streams == 0
        },
        Duration::from_secs(10),
        "all L4Mux active streams reclaimed",
    )
    .await;

    let metrics_a = node_a.instance.l4_mux_metrics();
    let metrics_b = node_b.instance.l4_mux_metrics();
    assert!(metrics_a.streams_opened >= 4, "{metrics_a:?}");
    assert!(metrics_b.streams_opened >= 4, "{metrics_b:?}");
    assert!(metrics_a.udp_tx_packets >= 3, "{metrics_a:?}");
    assert!(metrics_b.udp_rx_packets >= 3, "{metrics_b:?}");
    assert_eq!(metrics_a.active_streams, 0);
    assert_eq!(metrics_b.active_streams, 0);

    tcp_echo_task.abort();
    udp_echo_task.abort();
    node_b.stop().await;
    node_a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_e2e_l4_mux_port_forward_and_fallback_to_smoltcp() {
    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();

    let (tcp_echo_port, tcp_echo_task) = spawn_tcp_echo_server().await;
    let (udp_echo_port, udp_echo_task) = spawn_udp_echo_server().await;
    let (blocked_port, blocked_task) = spawn_tcp_echo_server().await;

    let pf_tcp_port = reserve_free_tcp_port().await;
    let pf_udp_port = reserve_free_udp_port().await;
    let socks_a_port = reserve_free_tcp_port().await;
    let socks_a_addr: SocketAddr = format!("127.0.0.1:{socks_a_port}").parse().unwrap();

    // Node B has an inbound ACL dropping `blocked_port`.
    let acl_b = Acl {
        acl_v1: Some(AclV1 {
            chains: vec![Chain {
                name: "drop-blocked-port".to_owned(),
                chain_type: ChainType::Inbound as i32,
                default_action: Action::Allow as i32,
                enabled: true,
                rules: vec![Rule {
                    name: "drop-tcp".to_owned(),
                    priority: 10,
                    action: Action::Drop as i32,
                    protocol: Protocol::Tcp as i32,
                    ports: vec![blocked_port.to_string()],
                    enabled: true,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }),
    };

    let node_a = start_no_tun_node(
        process_runtime.clone(),
        build_no_tun_toml(
            "l4-pf-a",
            "l4-mux-pf-mesh",
            "l4-mux-pf-secret",
            "198.18.20.1/24",
            Vec::new(),
            |cfg, _| {
                cfg.set_socks5_portal(Some(format!("socks5://{socks_a_addr}").parse().unwrap()));
                cfg.set_port_forwards(vec![
                    PortForwardConfig {
                        bind_addr: format!("127.0.0.1:{pf_tcp_port}").parse().unwrap(),
                        dst_addr: format!("198.18.20.2:{tcp_echo_port}").parse().unwrap(),
                        proto: "tcp".to_owned(),
                    },
                    PortForwardConfig {
                        bind_addr: format!("127.0.0.1:{pf_udp_port}").parse().unwrap(),
                        dst_addr: format!("198.18.20.2:{udp_echo_port}").parse().unwrap(),
                        proto: "udp".to_owned(),
                    },
                ]);
            },
        ),
        true,
    )
    .await;

    // Node B's TOML config (kept for runtime config update test).
    let toml_b = build_no_tun_toml(
        "l4-pf-b",
        "l4-mux-pf-mesh",
        "l4-mux-pf-secret",
        "198.18.20.2/24",
        vec!["quic-hy2://127.0.0.1:0".parse().unwrap()],
        |cfg, _| {
            cfg.set_acl(Some(acl_b));
        },
    );
    let node_b = start_no_tun_node(process_runtime.clone(), toml_b.clone(), true).await;

    // Node C advertises `feature_flags.l4_mux = false` (simulating an un-upgraded peer).
    let node_c = start_no_tun_node(
        process_runtime,
        build_no_tun_toml(
            "l4-pf-c",
            "l4-mux-pf-mesh",
            "l4-mux-pf-secret",
            "198.18.20.3/24",
            vec!["quic-hy2://127.0.0.1:0".parse().unwrap()],
            |_, _| {},
        ),
        false,
    )
    .await;

    node_a
        .instance
        .add_connector(node_b.first_quic_hy2_listener())
        .unwrap();
    node_a
        .instance
        .add_connector(node_c.first_quic_hy2_listener())
        .unwrap();

    wait_direct_quic_hy2_route(&node_a, node_b.peer_id(), Some(true)).await;
    wait_direct_quic_hy2_route(&node_a, node_c.peer_id(), Some(false)).await;

    // 1. PortForward TCP + UDP via L4Mux to Node B.
    let mut tcp_client = TcpStream::connect(format!("127.0.0.1:{pf_tcp_port}"))
        .await
        .unwrap();
    let tcp_payload = vec![0x33u8; 64 * 1024];
    tcp_client.write_all(&tcp_payload).await.unwrap();
    tcp_client.flush().await.unwrap();
    tcp_client.shutdown().await.unwrap();
    let mut tcp_echo = Vec::with_capacity(tcp_payload.len());
    tcp_client.read_to_end(&mut tcp_echo).await.unwrap();
    assert_eq!(tcp_echo, tcp_payload);

    let udp_client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let pf_udp_addr: SocketAddr = format!("127.0.0.1:{pf_udp_port}").parse().unwrap();
    udp_client
        .send_to(b"pf-l4-mux-udp", pf_udp_addr)
        .await
        .unwrap();
    let mut ubuf = [0u8; 256];
    let (ulen, _) = tokio::time::timeout(Duration::from_secs(10), udp_client.recv_from(&mut ubuf))
        .await
        .expect("PortForward L4Mux UDP timed out")
        .unwrap();
    assert_eq!(&ubuf[..ulen], b"pf-l4-mux-udp");

    let after_l4_metrics = node_a.instance.l4_mux_metrics();
    assert!(after_l4_metrics.streams_opened >= 1);
    assert!(after_l4_metrics.udp_tx_packets >= 1);

    // 2. DeniedPolicy MUST NOT fall back to smoltcp.
    let blocked_target: SocketAddr = format!("198.18.20.2:{blocked_port}").parse().unwrap();
    let err_code = socks5_connect(socks_a_addr, blocked_target)
        .await
        .expect_err("ACL-blocked port must be rejected without smoltcp fallback");
    assert_eq!(err_code, 0x02, "expected SOCKS5 ConnectionNotAllowed");
    assert_eq!(
        node_a.instance.l4_mux_metrics().fallbacks_to_smoltcp,
        0,
        "DeniedPolicy must never trigger fallback to smoltcp"
    );

    // 3. Peer C with `feature_flags.l4_mux = false`: seamless Track A smoltcp fallback (TCP + UDP).
    let before_c_opened = node_a.instance.l4_mux_metrics().streams_opened;
    let before_c_udp = node_a.instance.l4_mux_metrics().udp_tx_packets;
    let mut c_tcp = socks5_connect(
        socks_a_addr,
        format!("198.18.20.3:{tcp_echo_port}").parse().unwrap(),
    )
    .await
    .expect("TCP via Track A smoltcp to non-L4Mux peer must succeed");
    c_tcp.write_all(b"track-a-tcp-fallback").await.unwrap();
    c_tcp.shutdown().await.unwrap();
    let mut c_reply = Vec::new();
    c_tcp.read_to_end(&mut c_reply).await.unwrap();
    assert_eq!(c_reply, b"track-a-tcp-fallback");

    let (ctrl_c, relay_c) = socks5_udp_associate(socks_a_addr).await;
    let udp_c_client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let dst_c_udp: SocketAddr = format!("198.18.20.3:{udp_echo_port}").parse().unwrap();
    udp_c_client
        .send_to(
            &encode_socks5_udp_packet(dst_c_udp, b"track-a-udp-fallback"),
            relay_c,
        )
        .await
        .unwrap();
    let mut c_ubuf = [0u8; 2048];
    let (cn, _) =
        tokio::time::timeout(Duration::from_secs(10), udp_c_client.recv_from(&mut c_ubuf))
            .await
            .expect("UDP via Track A smoltcp to non-L4Mux peer timed out")
            .unwrap();
    assert_eq!(
        decode_socks5_udp_packet(&c_ubuf[..cn]).1,
        b"track-a-udp-fallback"
    );
    drop(ctrl_c);

    assert_eq!(
        node_a.instance.l4_mux_metrics().streams_opened,
        before_c_opened,
        "non-L4Mux peer C must use smoltcp without opening L4Mux TCP streams"
    );
    assert_eq!(
        node_a.instance.l4_mux_metrics().udp_tx_packets,
        before_c_udp,
        "non-L4Mux peer C must use smoltcp without sending L4Mux UDP packets"
    );

    // Also verify runtime `L4MuxDisabled` Rst triggers immediate smoltcp fallback and backoff.
    let mut host_b = crate::instance::config::runtime_core_host_config();
    host_b.l4_mux_enabled = false;
    let normalized_b =
        easytier_core::instance::CoreInstanceConfig::from_toml_with_host(&toml_b, &host_b).unwrap();
    let mut cfg_b = easytier_core::config::runtime::CoreInstanceRuntimeConfig {
        services: normalized_b.connectivity.runtime,
        peer: Arc::new(normalized_b.peer.snapshot),
    };
    // Keep advertised feature_flag.l4_mux = true so node_a optimistically sends Syn and receives Rst(L4MuxDisabled).
    Arc::make_mut(&mut cfg_b.peer).runtime.feature_flags.l4_mux = true;
    node_b.instance.update_runtime_config(cfg_b).await.unwrap();

    let mut b_fallback_tcp = socks5_connect(
        socks_a_addr,
        format!("198.18.20.2:{tcp_echo_port}").parse().unwrap(),
    )
    .await
    .expect("L4MuxDisabled Rst must fall back cleanly to smoltcp");
    b_fallback_tcp
        .write_all(b"l4-mux-disabled-fallback")
        .await
        .unwrap();
    b_fallback_tcp.shutdown().await.unwrap();
    let mut b_fallback_reply = Vec::new();
    b_fallback_tcp
        .read_to_end(&mut b_fallback_reply)
        .await
        .unwrap();
    assert_eq!(b_fallback_reply, b"l4-mux-disabled-fallback");

    let final_metrics_a = node_a.instance.l4_mux_metrics();
    assert!(
        final_metrics_a.fallbacks_to_smoltcp >= 1,
        "expected fallback counter increment after L4MuxDisabled: {final_metrics_a:?}"
    );

    wait_for_condition_named(
        || async {
            node_a.instance.l4_mux_metrics().active_streams == 0
                && node_b.instance.l4_mux_metrics().active_streams == 0
        },
        Duration::from_secs(10),
        "all L4Mux active streams reclaimed after fallback",
    )
    .await;

    blocked_task.abort();
    tcp_echo_task.abort();
    udp_echo_task.abort();
    node_c.stop().await;
    node_b.stop().await;
    node_a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_e2e_l4_mux_secure_mode_and_aead_skip() {
    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();

    let (tcp_echo_port, tcp_echo_task) = spawn_tcp_echo_server().await;
    let (udp_echo_port, udp_echo_task) = spawn_udp_echo_server().await;

    // Part A: 2-node 1-hop stealth (`quic-hy2` and `tls-stealth`, `et-tls-auth-v1`) WITHOUT Noise --secure-mode.
    let mut stealth_schemes = vec!["quic-hy2"];
    if cfg!(feature = "tls-stealth") {
        stealth_schemes.push("tls-stealth");
    }
    let mut buf = [0u8; 2048];
    for scheme in stealth_schemes {
        let socks_plain_port = reserve_free_tcp_port().await;
        let socks_plain_addr: SocketAddr = format!("127.0.0.1:{socks_plain_port}").parse().unwrap();
        let net_name = format!("l4-mux-aead-skip-{scheme}");

        let plain_a = start_no_tun_node(
            process_runtime.clone(),
            build_no_tun_toml(
                &format!("plain-a-{scheme}"),
                &net_name,
                "aead-skip-secret",
                "198.18.30.1/24",
                Vec::new(),
                |cfg, _| {
                    cfg.set_socks5_portal(Some(
                        format!("socks5://{socks_plain_addr}").parse().unwrap(),
                    ));
                },
            ),
            true,
        )
        .await;
        let plain_b = start_no_tun_node(
            process_runtime.clone(),
            build_no_tun_toml(
                &format!("plain-b-{scheme}"),
                &net_name,
                "aead-skip-secret",
                "198.18.30.2/24",
                vec![format!("{scheme}://127.0.0.1:0").parse().unwrap()],
                |_, _| {},
            ),
            true,
        )
        .await;

        let plain_b_url = plain_b
            .instance
            .running_listeners()
            .into_iter()
            .find(|u| u.scheme() == scheme)
            .unwrap();
        plain_a.instance.add_connector(plain_b_url).unwrap();
        let target_peer_id = plain_b.peer_id();
        wait_for_condition_named(
            || async {
                let has_direct = plain_a
                    .instance
                    .peer_snapshots()
                    .await
                    .into_iter()
                    .any(|p| {
                        p.peer_id == target_peer_id
                            && p.conns.iter().any(|c| {
                                c.tunnel.as_ref().is_some_and(|t| t.tunnel_type == scheme)
                                    && c.features.iter().any(|f| f == "et-tls-auth-v1")
                            })
                    });
                let has_route = plain_a
                    .instance
                    .route_snapshots()
                    .await
                    .into_iter()
                    .any(|r| {
                        r.peer_id == target_peer_id
                            && r.cost == 1
                            && r.feature_flag.as_ref().is_some_and(|f| f.l4_mux)
                    });
                has_direct && has_route
            },
            Duration::from_secs(15),
            &format!("direct {scheme} et-tls-auth-v1 L4Mux route"),
        )
        .await;

        let mut plain_tcp = socks5_connect(
            socks_plain_addr,
            format!("198.18.30.2:{tcp_echo_port}").parse().unwrap(),
        )
        .await
        .unwrap();
        plain_tcp.write_all(b"aead-skip-1hop-tcp").await.unwrap();
        plain_tcp.shutdown().await.unwrap();
        let mut plain_reply = Vec::new();
        plain_tcp.read_to_end(&mut plain_reply).await.unwrap();
        assert_eq!(plain_reply, b"aead-skip-1hop-tcp");

        let (ctrl_p, relay_p) = socks5_udp_associate(socks_plain_addr).await;
        let udp_p = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let dst_plain_udp: SocketAddr = format!("198.18.30.2:{udp_echo_port}").parse().unwrap();
        udp_p
            .send_to(
                &encode_socks5_udp_packet(dst_plain_udp, b"aead-skip-1hop-udp"),
                relay_p,
            )
            .await
            .unwrap();
        let (n, _) = tokio::time::timeout(Duration::from_secs(10), udp_p.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(decode_socks5_udp_packet(&buf[..n]).1, b"aead-skip-1hop-udp");
        drop(ctrl_p);

        assert!(plain_a.instance.l4_mux_metrics().streams_opened >= 1);
        assert!(plain_a.instance.l4_mux_metrics().udp_tx_packets >= 1);
        plain_b.stop().await;
        plain_a.stop().await;
    }

    // Part B: 3-node mesh WITH Noise --secure-mode:
    //   sec_a (no listeners) -> sec_b (hub, quic-hy2) <- sec_c (no listeners)
    //   1-hop sec_a <-> sec_b uses AEAD skip + NetworkSecretConfirmed.
    //   2-hop sec_a <-> sec_b <-> sec_c (forward_counter > 1) stays Noise-encrypted end-to-end.
    let socks_sec_port = reserve_free_tcp_port().await;
    let socks_sec_addr: SocketAddr = format!("127.0.0.1:{socks_sec_port}").parse().unwrap();

    let sec_a = start_no_tun_node(
        process_runtime.clone(),
        build_no_tun_toml(
            "sec-a",
            "l4-mux-secure-mesh",
            "secure-mesh-secret",
            "198.18.40.1/24",
            Vec::new(),
            |cfg, flags| {
                flags.disable_p2p = true;
                cfg.set_secure_mode(Some(generate_secure_mode_config()));
                cfg.set_socks5_portal(Some(format!("socks5://{socks_sec_addr}").parse().unwrap()));
            },
        ),
        true,
    )
    .await;
    let sec_b = start_no_tun_node(
        process_runtime.clone(),
        build_no_tun_toml(
            "sec-b",
            "l4-mux-secure-mesh",
            "secure-mesh-secret",
            "198.18.40.2/24",
            vec!["quic-hy2://127.0.0.1:0".parse().unwrap()],
            |cfg, _| {
                cfg.set_secure_mode(Some(generate_secure_mode_config()));
            },
        ),
        true,
    )
    .await;
    let sec_c = start_no_tun_node(
        process_runtime,
        build_no_tun_toml(
            "sec-c",
            "l4-mux-secure-mesh",
            "secure-mesh-secret",
            "198.18.40.3/24",
            Vec::new(),
            |cfg, flags| {
                flags.disable_p2p = true;
                cfg.set_secure_mode(Some(generate_secure_mode_config()));
            },
        ),
        true,
    )
    .await;

    let hub_url = sec_b.first_quic_hy2_listener();
    sec_a.instance.add_connector(hub_url.clone()).unwrap();
    sec_c.instance.add_connector(hub_url).unwrap();

    wait_direct_quic_hy2_route(&sec_a, sec_b.peer_id(), Some(true)).await;
    let sec_c_peer = sec_c.peer_id();
    let sec_b_peer = sec_b.peer_id();
    wait_for_condition_named(
        || async {
            sec_a
                .instance
                .route_snapshots()
                .await
                .into_iter()
                .any(|route| {
                    route.peer_id == sec_c_peer
                        && route.next_hop_peer_id == sec_b_peer
                        && route.cost > 1
                })
        },
        Duration::from_secs(15),
        "2-hop relayed route from sec_a to sec_c via sec_b",
    )
    .await;
    assert!(
        !sec_a.instance.connected_peers().await.contains(&sec_c_peer),
        "sec_a must not have a direct connection to sec_c"
    );

    // 1-hop L4Mux TCP + UDP with --secure-mode.
    let mut sec_1hop_tcp = socks5_connect(
        socks_sec_addr,
        format!("198.18.40.2:{tcp_echo_port}").parse().unwrap(),
    )
    .await
    .unwrap();
    sec_1hop_tcp.write_all(b"secure-1hop-tcp").await.unwrap();
    sec_1hop_tcp.shutdown().await.unwrap();
    let mut r1 = Vec::new();
    sec_1hop_tcp.read_to_end(&mut r1).await.unwrap();
    assert_eq!(r1, b"secure-1hop-tcp");

    // 2-hop relayed TCP (smoltcp over Noise relay) + 2-hop relayed L4MuxUdp (forward_counter > 1).
    let mut sec_2hop_tcp = socks5_connect(
        socks_sec_addr,
        format!("198.18.40.3:{tcp_echo_port}").parse().unwrap(),
    )
    .await
    .unwrap();
    sec_2hop_tcp.write_all(b"secure-2hop-tcp").await.unwrap();
    sec_2hop_tcp.shutdown().await.unwrap();
    let mut r2 = Vec::new();
    sec_2hop_tcp.read_to_end(&mut r2).await.unwrap();
    assert_eq!(r2, b"secure-2hop-tcp");

    let (ctrl_s, relay_s) = socks5_udp_associate(socks_sec_addr).await;
    let udp_s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    for dst_ip in ["198.18.40.2", "198.18.40.3"] {
        let dst: SocketAddr = format!("{dst_ip}:{udp_echo_port}").parse().unwrap();
        let msg = format!("secure-udp-{dst_ip}");
        udp_s
            .send_to(&encode_socks5_udp_packet(dst, msg.as_bytes()), relay_s)
            .await
            .unwrap();
        let (n, _) = tokio::time::timeout(Duration::from_secs(10), udp_s.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(decode_socks5_udp_packet(&buf[..n]).1, msg.as_bytes());
    }
    drop(ctrl_s);

    wait_for_condition_named(
        || async {
            sec_a.instance.l4_mux_metrics().active_streams == 0
                && sec_b.instance.l4_mux_metrics().active_streams == 0
        },
        Duration::from_secs(10),
        "all secure-mode L4Mux streams reclaimed",
    )
    .await;

    let sec_a_metrics = sec_a.instance.l4_mux_metrics();
    let sec_c_metrics = sec_c.instance.l4_mux_metrics();
    assert!(sec_a_metrics.streams_opened >= 1, "{sec_a_metrics:?}");
    assert!(sec_a_metrics.udp_tx_packets >= 2, "{sec_a_metrics:?}");
    assert!(sec_c_metrics.udp_rx_packets >= 1, "{sec_c_metrics:?}");

    tcp_echo_task.abort();
    udp_echo_task.abort();
    sec_c.stop().await;
    sec_b.stop().await;
    sec_a.stop().await;
}

async fn reserve_free_ipv6_tcp_port() -> u16 {
    TcpListener::bind("[::1]:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn reserve_free_ipv6_udp_port() -> u16 {
    UdpSocket::bind("[::1]:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn spawn_ipv6_tcp_echo_server() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("[::1]:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65_536];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) => {
                            let _ = stream.shutdown().await;
                            break;
                        }
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
        }
    });
    (port, handle)
}

async fn spawn_ipv6_udp_echo_server() -> (u16, tokio::task::JoinHandle<()>) {
    let sock = UdpSocket::bind("[::1]:0").await.unwrap();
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

async fn socks5_connect_v6(
    socks_addr: SocketAddr,
    target: SocketAddr,
) -> Result<(TcpStream, SocketAddr), u8> {
    let mut stream = TcpStream::connect(socks_addr).await.unwrap();
    stream.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut method = [0u8; 2];
    stream.read_exact(&mut method).await.unwrap();
    assert_eq!(method, [0x05, 0x00]);

    let IpAddr::V6(v6) = target.ip() else {
        panic!("socks5_connect_v6 expects IPv6 target");
    };
    let mut req = Vec::with_capacity(22);
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x04]);
    req.extend_from_slice(&v6.octets());
    req.extend_from_slice(&target.port().to_be_bytes());
    stream.write_all(&req).await.unwrap();

    let (reply_code, bind_addr) = socks5_read_reply(&mut stream).await;
    if reply_code == 0x00 {
        Ok((stream, bind_addr))
    } else {
        Err(reply_code)
    }
}

async fn socks5_udp_associate_v6(socks_addr: SocketAddr) -> (TcpStream, SocketAddr) {
    let mut ctrl = TcpStream::connect(socks_addr).await.unwrap();
    ctrl.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut method = [0u8; 2];
    ctrl.read_exact(&mut method).await.unwrap();
    assert_eq!(method, [0x05, 0x00]);

    let mut req = Vec::with_capacity(22);
    req.extend_from_slice(&[0x05, 0x03, 0x00, 0x04]);
    req.extend_from_slice(&Ipv6Addr::UNSPECIFIED.octets());
    req.extend_from_slice(&0u16.to_be_bytes());
    ctrl.write_all(&req).await.unwrap();

    let (reply_code, relay_addr) = socks5_read_reply(&mut ctrl).await;
    assert_eq!(
        reply_code, 0x00,
        "IPv6 UDP ASSOCIATE failed with {reply_code}"
    );
    (ctrl, relay_addr)
}

fn encode_socks5_udp_packet_v6(dst: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let IpAddr::V6(v6) = dst.ip() else {
        panic!("encode_socks5_udp_packet_v6 expects IPv6 target");
    };
    let mut out = Vec::with_capacity(22 + payload.len());
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x04]);
    out.extend_from_slice(&v6.octets());
    out.extend_from_slice(&dst.port().to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn build_ipv6_only_no_tun_toml(
    inst_name: &str,
    network_name: &str,
    network_secret: &str,
    ipv6: &str,
    listeners: Vec<url::Url>,
    configure: impl FnOnce(&TomlConfig, &mut crate::proto::common::Flags),
) -> TomlConfig {
    let config = TomlConfig::default();
    config.set_inst_name(inst_name.to_owned());
    config.set_network_identity(NetworkIdentity::new(
        network_name.to_owned(),
        network_secret.to_owned(),
    ));
    config.set_ipv4(None);
    config.set_ipv6(Some(ipv6.parse().unwrap()));
    config.set_dhcp(false);
    config.set_listeners(listeners);
    config.set_stun_servers(Some(Vec::new()));
    config.set_stun_servers_v6(Some(Vec::new()));
    config.set_tcp_stun_servers(Some(Vec::new()));

    let mut flags = config.get_flags();
    flags.no_tun = true;
    flags.use_smoltcp = true;
    flags.enable_ipv6 = true;
    flags.bind_device = false;
    flags.disable_upnp = true;
    flags.disable_tcp_hole_punching = true;
    flags.disable_udp_hole_punching = true;
    flags.disable_sym_hole_punching = true;
    configure(&config, &mut flags);
    config.set_flags(flags);
    config
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn l4_mux_ipv6_no_tun_socks5_and_port_forward() {
    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();

    let socks_port = reserve_free_ipv6_tcp_port().await;
    let socks_addr: SocketAddr = format!("[::1]:{socks_port}").parse().unwrap();
    let pf_tcp_port = reserve_free_ipv6_tcp_port().await;
    let pf_udp_port = reserve_free_ipv6_udp_port().await;

    let (tcp_echo_port, tcp_echo_task) = spawn_ipv6_tcp_echo_server().await;
    let (udp_echo_port, udp_echo_task) = spawn_ipv6_udp_echo_server().await;

    let node_a = start_no_tun_node(
        process_runtime.clone(),
        build_ipv6_only_no_tun_toml(
            "l4-v6-a",
            "l4-mux-v6-mesh",
            "l4-mux-v6-secret",
            "fd00::1/64",
            Vec::new(),
            |cfg, _| {
                cfg.set_socks5_portal(Some(format!("socks5://{socks_addr}").parse().unwrap()));
                cfg.set_port_forwards(vec![
                    PortForwardConfig {
                        bind_addr: format!("[::1]:{pf_tcp_port}").parse().unwrap(),
                        dst_addr: format!("[fd00::2]:{tcp_echo_port}").parse().unwrap(),
                        proto: "tcp".to_owned(),
                    },
                    PortForwardConfig {
                        bind_addr: format!("[::1]:{pf_udp_port}").parse().unwrap(),
                        dst_addr: format!("[fd00::2]:{udp_echo_port}").parse().unwrap(),
                        proto: "udp".to_owned(),
                    },
                ]);
            },
        ),
        true,
    )
    .await;

    let node_b = start_no_tun_node(
        process_runtime,
        build_ipv6_only_no_tun_toml(
            "l4-v6-b",
            "l4-mux-v6-mesh",
            "l4-mux-v6-secret",
            "fd00::2/64",
            vec!["quic-hy2://[::1]:0".parse().unwrap()],
            |_, _| {},
        ),
        true,
    )
    .await;

    node_a
        .instance
        .add_connector(node_b.first_quic_hy2_listener())
        .unwrap();

    wait_direct_quic_hy2_route(&node_a, node_b.peer_id(), Some(true)).await;
    wait_direct_quic_hy2_route(&node_b, node_a.peer_id(), Some(true)).await;

    // 1. Multi-stream IPv6 SOCKS5 CONNECT (ATYP=0x04) over L4MuxTcp with zero IPv4 assigned.
    let target_tcp: SocketAddr = format!("[fd00::2]:{tcp_echo_port}").parse().unwrap();
    let mut tcp_tasks = JoinSet::new();
    for stream_idx in 0..4usize {
        tcp_tasks.spawn(async move {
            let (mut stream, bind_addr) = socks5_connect_v6(socks_addr, target_tcp)
                .await
                .expect("IPv6 SOCKS5 CONNECT must succeed via L4Mux");
            assert!(
                bind_addr.is_ipv6(),
                "IPv6 SOCKS5 CONNECT reply BND.ADDR must be IPv6, got {bind_addr}"
            );
            let payload: Vec<u8> = (0..(64 * 1024))
                .map(|i| ((i + stream_idx * 23) & 0xff) as u8)
                .collect();
            stream.write_all(&payload).await.unwrap();
            stream.flush().await.unwrap();
            stream.shutdown().await.unwrap();

            let mut received = Vec::with_capacity(payload.len());
            stream.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, payload);
        });
    }
    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(res) = tcp_tasks.join_next().await {
            res.unwrap();
        }
    })
    .await
    .expect("IPv6 SOCKS5 CONNECT via L4Mux timed out");

    // 2. IPv6 SOCKS5 UDP ASSOCIATE (ATYP=0x04) over standalone L4MuxUdp (512B + 1500B fragmented).
    let (ctrl, udp_relay_addr) = socks5_udp_associate_v6(socks_addr).await;
    assert!(
        udp_relay_addr.is_ipv6(),
        "IPv6 UDP ASSOCIATE relay address must be IPv6, got {udp_relay_addr}"
    );
    let udp_client = UdpSocket::bind("[::1]:0").await.unwrap();
    let target_udp: SocketAddr = format!("[fd00::2]:{udp_echo_port}").parse().unwrap();

    let mut recv_buf = vec![0u8; 65_536];
    for (fill, size) in [(0x42u8, 512usize), (0x7au8, 1500usize)] {
        let payload = vec![fill; size];
        let req = encode_socks5_udp_packet_v6(target_udp, &payload);
        udp_client.send_to(&req, udp_relay_addr).await.unwrap();
        let (n, _) =
            tokio::time::timeout(Duration::from_secs(10), udp_client.recv_from(&mut recv_buf))
                .await
                .expect("IPv6 SOCKS5 L4Mux UDP echo timed out")
                .unwrap();
        let (from_addr, echo) = decode_socks5_udp_packet(&recv_buf[..n]);
        assert_eq!(from_addr, target_udp);
        assert_eq!(echo, payload.as_slice());
    }
    drop(ctrl);

    // 3. IPv6 PortForward TCP + UDP over L4Mux with zero IPv4 assigned.
    let mut pf_tcp = TcpStream::connect(format!("[::1]:{pf_tcp_port}"))
        .await
        .unwrap();
    let pf_tcp_payload = vec![0x55u8; 64 * 1024];
    pf_tcp.write_all(&pf_tcp_payload).await.unwrap();
    pf_tcp.flush().await.unwrap();
    pf_tcp.shutdown().await.unwrap();
    let mut pf_tcp_echo = Vec::with_capacity(pf_tcp_payload.len());
    pf_tcp.read_to_end(&mut pf_tcp_echo).await.unwrap();
    assert_eq!(pf_tcp_echo, pf_tcp_payload);

    let pf_udp_client = UdpSocket::bind("[::1]:0").await.unwrap();
    let pf_udp_addr: SocketAddr = format!("[::1]:{pf_udp_port}").parse().unwrap();
    pf_udp_client
        .send_to(b"pf-ipv6-l4-mux-udp", pf_udp_addr)
        .await
        .unwrap();
    let mut pf_ubuf = [0u8; 256];
    let (ulen, _) = tokio::time::timeout(
        Duration::from_secs(10),
        pf_udp_client.recv_from(&mut pf_ubuf),
    )
    .await
    .expect("IPv6 PortForward L4Mux UDP timed out")
    .unwrap();
    assert_eq!(&pf_ubuf[..ulen], b"pf-ipv6-l4-mux-udp");

    wait_for_condition_named(
        || async {
            node_a.instance.l4_mux_metrics().active_streams == 0
                && node_b.instance.l4_mux_metrics().active_streams == 0
        },
        Duration::from_secs(10),
        "all IPv6 L4Mux active streams reclaimed",
    )
    .await;

    let metrics_a = node_a.instance.l4_mux_metrics();
    let metrics_b = node_b.instance.l4_mux_metrics();
    assert!(metrics_a.streams_opened >= 5, "{metrics_a:?}");
    assert!(metrics_b.streams_opened >= 5, "{metrics_b:?}");
    assert!(metrics_a.udp_tx_packets >= 3, "{metrics_a:?}");
    assert!(metrics_b.udp_rx_packets >= 3, "{metrics_b:?}");
    assert_eq!(metrics_a.fallbacks_to_smoltcp, 0);
    assert_eq!(metrics_a.active_streams, 0);
    assert_eq!(metrics_b.active_streams, 0);

    tcp_echo_task.abort();
    udp_echo_task.abort();
    node_b.stop().await;
    node_a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn l4_mux_socks5_transfer_succeeds_over_tcp_ws_quic_and_quic_hy2() {
    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();
    let (tcp_echo_port, tcp_echo_task) = spawn_tcp_echo_server().await;

    let mut schemes = vec!["tcp", "quic", "quic-hy2"];
    if cfg!(feature = "tls-stealth") {
        schemes.push("tls-stealth");
    }
    if cfg!(feature = "websocket") {
        schemes.extend(["ws", "wss"]);
    }

    for scheme in schemes {
        let socks_port = reserve_free_tcp_port().await;
        let socks_addr: SocketAddr = format!("127.0.0.1:{socks_port}").parse().unwrap();
        let priority = if matches!(scheme, "quic-hy2" | "tls-stealth") {
            "auto"
        } else {
            "compatibility-first"
        };
        let net_name = format!("l4-mux-scheme-{scheme}");

        let node_a = start_no_tun_node(
            process_runtime.clone(),
            build_no_tun_toml(
                &format!("l4-scheme-a-{scheme}"),
                &net_name,
                "l4-mux-scheme-secret",
                "198.18.50.1/24",
                Vec::new(),
                |cfg, flags| {
                    flags.disable_p2p = true;
                    flags.transport_priority = priority.to_owned();
                    cfg.set_socks5_portal(Some(format!("socks5://{socks_addr}").parse().unwrap()));
                },
            ),
            true,
        )
        .await;

        let node_b = start_no_tun_node(
            process_runtime.clone(),
            build_no_tun_toml(
                &format!("l4-scheme-b-{scheme}"),
                &net_name,
                "l4-mux-scheme-secret",
                "198.18.50.2/24",
                vec![format!("{scheme}://127.0.0.1:0").parse().unwrap()],
                |_, flags| {
                    flags.disable_p2p = true;
                    flags.transport_priority = priority.to_owned();
                },
            ),
            true,
        )
        .await;

        let dial_url = node_b
            .instance
            .running_listeners()
            .into_iter()
            .find(|u| u.scheme() == scheme)
            .unwrap_or_else(|| panic!("node_b missing {scheme} listener"));
        node_a.instance.add_connector(dial_url).unwrap();

        let peer_b = node_b.peer_id();
        let peer_a = node_a.peer_id();
        for (node, target_peer) in [(&node_a, peer_b), (&node_b, peer_a)] {
            wait_for_condition_named(
                || async {
                    let has_direct_conn =
                        node.instance.peer_snapshots().await.into_iter().any(|p| {
                            p.peer_id == target_peer
                                && p.conns.iter().any(|c| {
                                    c.tunnel.as_ref().is_some_and(|t| t.tunnel_type == scheme)
                                })
                        });
                    let has_l4_mux_route =
                        node.instance.route_snapshots().await.into_iter().any(|r| {
                            r.peer_id == target_peer
                                && r.cost == 1
                                && r.feature_flag.as_ref().is_some_and(|f| f.l4_mux)
                        });
                    has_direct_conn && has_l4_mux_route
                },
                Duration::from_secs(15),
                &format!("direct {scheme} connection with l4_mux route"),
            )
            .await;
        }

        let target_tcp: SocketAddr = format!("198.18.50.2:{tcp_echo_port}").parse().unwrap();
        let payload: Vec<u8> = (0..(96 * 1024))
            .map(|i| ((i * 31 + 7) & 0xff) as u8)
            .collect();
        let received = tokio::time::timeout(Duration::from_secs(15), async {
            let mut stream = socks5_connect(socks_addr, target_tcp)
                .await
                .unwrap_or_else(|code| panic!("SOCKS5 CONNECT failed over {scheme}: {code}"));
            stream.write_all(&payload).await.unwrap();
            stream.flush().await.unwrap();
            stream.shutdown().await.unwrap();

            let mut received = Vec::with_capacity(payload.len());
            stream.read_to_end(&mut received).await.unwrap();
            received
        })
        .await
        .unwrap_or_else(|_| {
            panic!("SOCKS5 bidirectional >=64 KiB transfer timed out over {scheme}")
        });

        assert_eq!(received, payload, "SOCKS5 echo mismatch over {scheme}");

        wait_for_condition_named(
            || async {
                node_a.instance.l4_mux_metrics().active_streams == 0
                    && node_b.instance.l4_mux_metrics().active_streams == 0
            },
            Duration::from_secs(10),
            &format!("all L4Mux streams reclaimed over {scheme}"),
        )
        .await;

        let metrics_a = node_a.instance.l4_mux_metrics();
        assert!(
            metrics_a.streams_opened >= 1,
            "expected L4Mux stream opened over {scheme}: {metrics_a:?}"
        );
        assert_eq!(
            metrics_a.fallbacks_to_smoltcp, 0,
            "unexpected smoltcp fallback over {scheme}: {metrics_a:?}"
        );

        node_b.stop().await;
        node_a.stop().await;
    }

    tcp_echo_task.abort();
}
