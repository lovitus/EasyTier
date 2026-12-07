use std::{io::Write as _, net::SocketAddr, sync::Arc, time::Duration};

use bytecodec::{DecodeExt as _, EncodeExt as _};
use easytier_core::{
    config::{
        PeerId,
        toml::{ConfigLoader as _, TomlConfig},
    },
    connectivity::transport_priority::TransportPriority,
    host::packet::HostPacket,
    instance::CoreInstanceConfig,
    packet::{
        UDP_TUNNEL_HEADER_SIZE, UdpPacketType,
        stun::{Attribute, u32_to_tid},
    },
    process_runtime::CoreProcessRuntime,
};
use easytier_proto::{
    peer_rpc::{DirectConnectorRpc, DirectConnectorRpcClientFactory, GetIpListRequest},
    rpc_types::controller::BaseController,
};
use quinn::Endpoint;
use rcgen::generate_simple_self_signed;
use rstest::rstest;
use smoltcp::wire::{IpAddress, IpProtocol, Ipv4Packet, UdpPacket};
use stun_codec::{
    Message, MessageClass, MessageDecoder, MessageEncoder, rfc5389::methods::BINDING,
};
use tempfile::NamedTempFile;
use tokio::{net::UdpSocket, sync::mpsc};

use crate::{
    common::{config::NetworkIdentity, global_ctx::GlobalCtx},
    instance::{
        composition::{NativeCoreInstance, runtime_core_host_adapters},
        config::{runtime_core_host_config, test_core_instance_config},
    },
    tunnel::{
        common::tests::wait_for_condition_named,
        quic_hy2::{
            QuicHy2Options, QuicHy2TunnelConnector,
            brutal::{QuicHy2Profile, build_hy2_transport_config},
            stealth_udp::StealthMode,
            tls::{
                H3_DECOY_404_BODY, H3_DECOY_404_RESPONSE, H3_SETTINGS_FRAME,
                H3_STREAM_TYPE_CONTROL, build_client_config, build_client_quic_crypto,
                derive_auto_sni,
            },
        },
        try_expand_default_listeners,
    },
};

struct LoopbackCoreNode {
    instance: Arc<NativeCoreInstance>,
    packet_rx: mpsc::Receiver<Vec<u8>>,
}

impl LoopbackCoreNode {
    fn peer_id(&self) -> PeerId {
        self.instance.peer_id()
    }

    fn ring_url(&self) -> url::Url {
        self.instance
            .running_listeners()
            .into_iter()
            .find(|u| u.scheme() == "ring")
            .expect("core instance must have ring listener")
    }

    fn network_listeners(&self) -> Vec<url::Url> {
        self.instance
            .running_listeners()
            .into_iter()
            .filter(|u| u.scheme() != "ring")
            .collect()
    }

    fn first_listener(&self, scheme: &str) -> url::Url {
        self.network_listeners()
            .into_iter()
            .find(|u| u.scheme() == scheme)
            .unwrap_or_else(|| {
                panic!(
                    "expected running listener with scheme {scheme}, found {:?}",
                    self.network_listeners()
                )
            })
    }

    async fn stop(self) {
        self.instance.stop().await;
    }
}

fn build_loopback_toml(
    inst_name: &str,
    network_name: &str,
    network_secret: &str,
    ipv4: &str,
    listeners: Vec<url::Url>,
    configure_flags: impl FnOnce(&mut crate::proto::common::Flags),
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
    flags.no_tun = false;
    flags.use_smoltcp = false;
    flags.enable_ipv6 = false;
    flags.bind_device = false;
    flags.disable_upnp = true;
    configure_flags(&mut flags);
    config.set_flags(flags);
    config
}

async fn start_loopback_node(
    process_runtime: Arc<CoreProcessRuntime>,
    toml_config: TomlConfig,
) -> LoopbackCoreNode {
    let global_ctx = Arc::new(GlobalCtx::new(toml_config));
    let (packet_tx, packet_rx) = mpsc::channel(64);
    let mut adapters =
        runtime_core_host_adapters(global_ctx.clone(), process_runtime, Arc::new(packet_tx));
    adapters.proxy_cidr_monitor_enabled = false;

    let mut core_cfg = test_core_instance_config(&global_ctx);
    core_cfg.connectivity.startup_plan.gateway = false;
    core_cfg.connectivity.stun.udp_servers.clear();
    core_cfg.connectivity.stun.tcp_servers.clear();
    core_cfg.connectivity.stun.udp_v6_servers.clear();
    core_cfg.connectivity.direct.testing = true;

    let instance = NativeCoreInstance::new(core_cfg, adapters)
        .expect("loopback NativeCoreInstance should build cleanly");
    instance.start().await.unwrap();

    LoopbackCoreNode {
        instance,
        packet_rx,
    }
}

fn build_udp_ipv4_packet(src_ip: &str, dst_ip: &str, payload: &[u8]) -> Vec<u8> {
    let src_ip: std::net::Ipv4Addr = src_ip.parse().unwrap();
    let dst_ip: std::net::Ipv4Addr = dst_ip.parse().unwrap();
    let udp_len = 8 + payload.len();
    let total_len = 20 + udp_len;
    let mut pkt = vec![0u8; total_len];
    {
        let mut ipv4 = Ipv4Packet::new_unchecked(&mut pkt);
        ipv4.set_version(4);
        ipv4.set_header_len(20);
        ipv4.set_total_len(total_len as u16);
        ipv4.set_hop_limit(64);
        ipv4.set_next_header(IpProtocol::Udp);
        ipv4.set_src_addr(src_ip);
        ipv4.set_dst_addr(dst_ip);
    }
    {
        let mut udp = UdpPacket::new_unchecked(&mut pkt[20..]);
        udp.set_src_port(41000);
        udp.set_dst_port(41001);
        udp.set_len(udp_len as u16);
        udp.payload_mut().copy_from_slice(payload);
        udp.fill_checksum(&IpAddress::Ipv4(src_ip), &IpAddress::Ipv4(dst_ip));
    }
    Ipv4Packet::new_unchecked(&mut pkt).fill_checksum();
    pkt
}

async fn assert_overlay_udp_exchange(
    sender: &LoopbackCoreNode,
    receiver: &mut LoopbackCoreNode,
    src_ip: &str,
    dst_ip: &str,
    tag: &[u8],
) {
    let ip_packet = build_udp_ipv4_packet(src_ip, dst_ip, tag);
    let received = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            sender
                .instance
                .packet_plane()
                .send_ip_packet(HostPacket::copy_from_payload(&ip_packet))
                .await
                .unwrap();
            match tokio::time::timeout(Duration::from_millis(100), receiver.packet_rx.recv()).await
            {
                Ok(Some(packet)) => {
                    if packet == ip_packet {
                        break packet;
                    }
                }
                Ok(None) => panic!("overlay packet receiver closed unexpectedly"),
                Err(_) => {}
            }
        }
    })
    .await
    .expect("timed out waiting for overlay packet delivery");
    assert_eq!(received, ip_packet);
}

async fn wait_direct_quic_hy2_conn(
    node: &LoopbackCoreNode,
    target_peer_id: PeerId,
    timeout: Duration,
) {
    wait_for_condition_named(
        || async {
            let has_direct_conn = node
                .instance
                .peer_snapshots()
                .await
                .into_iter()
                .any(|peer| {
                    peer.peer_id == target_peer_id
                        && peer.conns.iter().any(|conn| {
                            conn.tunnel
                                .as_ref()
                                .is_some_and(|tunnel| tunnel.tunnel_type == "quic-hy2")
                        })
                });
            let has_cost_1 = node
                .instance
                .route_snapshots()
                .await
                .into_iter()
                .any(|route| route.peer_id == target_peer_id && route.cost == 1);
            has_direct_conn && has_cost_1
        },
        timeout,
        "direct quic-hy2 connection and cost-1 route",
    )
    .await;
}

fn build_deadbeef_stun_binding_request(tid_num: u32) -> Vec<u8> {
    let msg = Message::<Attribute>::new(MessageClass::Request, BINDING, u32_to_tid(tid_num));
    let mut encoder = MessageEncoder::new();
    encoder.encode_into_bytes(msg).unwrap()
}

fn build_raw_hole_punch_udp_packet(conn_id: u32) -> Vec<u8> {
    const BODY_LEN: u16 = 16;
    let mut packet = vec![0u8; UDP_TUNNEL_HEADER_SIZE + BODY_LEN as usize];
    packet[0..4].copy_from_slice(&conn_id.to_le_bytes());
    packet[4] = UdpPacketType::HolePunch as u8;
    packet[5] = 0;
    packet[6..8].copy_from_slice(&BODY_LEN.to_le_bytes());
    packet[UDP_TUNNEL_HEADER_SIZE..].fill(0x5a);
    packet
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_11010_expands_only_quic_hy2_and_stealth_resists_active_probes() {
    crate::utils::init_crypto_provider();

    // 1. Bare 11010 expansion checks across all presets and ordered CSV.
    let auto_expanded =
        try_expand_default_listeners("0.0.0.0:11010".parse().unwrap(), &TransportPriority::auto())
            .unwrap();
    assert_eq!(auto_expanded, vec!["quic-hy2://0.0.0.0:11014"]);

    for overflow_port in 65532..=65535 {
        assert!(
            try_expand_default_listeners(
                SocketAddr::new("0.0.0.0".parse().unwrap(), overflow_port),
                &TransportPriority::auto(),
            )
            .is_err(),
            "stealth-first port {overflow_port} + 4 overflow must error instead of falling back to tcp/udp"
        );
    }

    let stealth_expanded = try_expand_default_listeners(
        "0.0.0.0:11010".parse().unwrap(),
        &TransportPriority::stealth_first(),
    )
    .unwrap();
    assert_eq!(stealth_expanded, vec!["quic-hy2://0.0.0.0:11014"]);

    let speed_expanded = try_expand_default_listeners(
        "0.0.0.0:11010".parse().unwrap(),
        &TransportPriority::speed_first(),
    )
    .unwrap();
    assert_eq!(speed_expanded, vec!["quic-hy2://0.0.0.0:11014"]);

    let compat_expanded = try_expand_default_listeners(
        "0.0.0.0:11010".parse().unwrap(),
        &TransportPriority::compatibility_first(),
    )
    .unwrap();
    assert!(
        compat_expanded.contains(&"tcp://0.0.0.0:11010".to_owned())
            && compat_expanded.contains(&"udp://0.0.0.0:11010".to_owned()),
        "compatibility-first must restore vanilla listeners: {compat_expanded:?}"
    );

    let csv_expanded = try_expand_default_listeners(
        "0.0.0.0:11010".parse().unwrap(),
        &TransportPriority::parse("quic-hy2,tcp").unwrap(),
    )
    .unwrap();
    assert_eq!(
        csv_expanded,
        vec![
            "quic-hy2://0.0.0.0:11014".to_owned(),
            "tcp://0.0.0.0:11010".to_owned(),
        ]
    );

    // 2. Start stealth-first instance with expanded quic-hy2 listener (zero manual SNI/certs).
    let process_runtime = CoreProcessRuntime::new();
    let listeners: Vec<url::Url> =
        try_expand_default_listeners("127.0.0.1:0".parse().unwrap(), &TransportPriority::auto())
            .unwrap()
            .into_iter()
            .map(|s| s.parse().unwrap())
            .collect();
    let stealth_cfg = build_loopback_toml(
        "stealth-server",
        "probe-mesh",
        "probe-secret",
        "10.144.10.1/24",
        listeners,
        |_| {},
    );
    let stealth_node = start_loopback_node(process_runtime.clone(), stealth_cfg).await;
    let net_listeners = stealth_node.network_listeners();
    assert_eq!(net_listeners.len(), 1, "listeners={net_listeners:?}");
    let hy2_url = net_listeners[0].clone();
    assert_eq!(hy2_url.scheme(), "quic-hy2");
    let hy2_addr: SocketAddr = format!("127.0.0.1:{}", hy2_url.port().unwrap())
        .parse()
        .unwrap();

    // 3. Unauthorized HTTP/3 GET probe receives compliant HTTP/3 404 decoy and zero EasyTier/ETQ1 bytes.
    let client_crypto = build_client_quic_crypto().unwrap();
    let transport =
        build_hy2_transport_config(false, None, StealthMode::H3, QuicHy2Profile::Baseline);
    let client_cfg = build_client_config(client_crypto, transport);
    let mut prober_ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    prober_ep.set_default_client_config(client_cfg);

    let prober_conn = prober_ep
        .connect(hy2_addr, &derive_auto_sni("probe-mesh", None))
        .unwrap()
        .await
        .unwrap();
    let mut uni_ctrl = prober_conn.accept_uni().await.unwrap();
    let mut ctrl_hdr = [0u8; 1 + H3_SETTINGS_FRAME.len()];
    uni_ctrl.read_exact(&mut ctrl_hdr).await.unwrap();
    assert_eq!(ctrl_hdr[0], H3_STREAM_TYPE_CONTROL);
    assert_eq!(&ctrl_hdr[1..], &H3_SETTINGS_FRAME);

    let (mut probe_send, mut probe_recv) = prober_conn.open_bi().await.unwrap();
    probe_send
        .write_all(&[0x01, 0x04, 0x00, 0x00, 0xd1, 0xc1])
        .await
        .unwrap();
    probe_send.finish().unwrap();

    let decoy_bytes = probe_recv.read_to_end(4096).await.unwrap();
    assert_eq!(decoy_bytes.as_slice(), &H3_DECOY_404_RESPONSE);
    assert!(decoy_bytes.ends_with(H3_DECOY_404_BODY));
    assert!(
        !decoy_bytes
            .windows(4)
            .any(|w| w == 0xd1e1a5e1u32.to_be_bytes()
                || w == 0xd1e1a5e1u32.to_le_bytes()
                || w == b"ETQ1"),
        "decoy response must contain zero EasyTier MAGIC or ETQ1 bytes"
    );
    prober_ep.close(0u32.into(), b"done");

    // 4. Wrong-secret QuicHy2TunnelConnector fails and creates zero peer connections.
    let mut wrong_opts = QuicHy2Options::new("probe-mesh", "wrong-secret");
    wrong_opts.bind_device = false;
    let wrong_conn = QuicHy2TunnelConnector::new(hy2_url.clone(), wrong_opts);
    assert!(wrong_conn.connect_tunnel().await.is_err());
    assert!(stealth_node.instance.connected_peers().await.is_empty());

    // 5. Active 0xdeadbeef STUN & raw HolePunch probes receive ZERO response packets on stealth listeners.
    let probe_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let stun_probe = build_deadbeef_stun_binding_request(0x4242_0001);
    let hole_punch_probe = build_raw_hole_punch_udp_packet(0x1122_3344);
    let mut recv_buf = [0u8; 2048];

    probe_sock.send_to(&stun_probe, hy2_addr).await.unwrap();
    probe_sock
        .send_to(&hole_punch_probe, hy2_addr)
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(250),
            probe_sock.recv_from(&mut recv_buf)
        )
        .await
        .is_err(),
        "quic-hy2 listener must emit zero bytes to 0xdeadbeef STUN or HolePunch probes"
    );

    // Even if an explicit udp:// listener is configured under default `auto` (StealthFirst) posture,
    // UdpSessionLayer must suppress both 0xdeadbeef STUN responses and HolePunch probes, whereas
    // `compatibility-first` responds to 0xdeadbeef STUN probes.
    let stealth_udp_cfg = build_loopback_toml(
        "stealth-udp",
        "probe-udp",
        "probe-secret",
        "10.144.10.2/24",
        vec!["udp://127.0.0.1:0".parse().unwrap()],
        |_| {},
    );
    let stealth_udp_node = start_loopback_node(process_runtime.clone(), stealth_udp_cfg).await;
    let stealth_udp_port = stealth_udp_node.first_listener("udp").port().unwrap();
    let stealth_udp_addr: SocketAddr = format!("127.0.0.1:{stealth_udp_port}").parse().unwrap();

    probe_sock
        .send_to(&stun_probe, stealth_udp_addr)
        .await
        .unwrap();
    probe_sock
        .send_to(&hole_punch_probe, stealth_udp_addr)
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(250),
            probe_sock.recv_from(&mut recv_buf)
        )
        .await
        .is_err(),
        "stealth-first UDP listener must suppress 0xdeadbeef STUN and HolePunch responses"
    );

    let compat_udp_cfg = build_loopback_toml(
        "compat-udp",
        "probe-udp",
        "probe-secret",
        "10.144.10.3/24",
        vec!["udp://127.0.0.1:0".parse().unwrap()],
        |flags| {
            flags.transport_priority = "compatibility-first".to_owned();
        },
    );
    let compat_udp_node = start_loopback_node(process_runtime, compat_udp_cfg).await;
    let compat_udp_port = compat_udp_node.first_listener("udp").port().unwrap();
    let compat_udp_addr: SocketAddr = format!("127.0.0.1:{compat_udp_port}").parse().unwrap();

    probe_sock
        .send_to(&stun_probe, compat_udp_addr)
        .await
        .unwrap();
    let (len, from) =
        tokio::time::timeout(Duration::from_secs(2), probe_sock.recv_from(&mut recv_buf))
            .await
            .expect("compatibility-first UDP listener must respond to 0xdeadbeef STUN")
            .unwrap();
    assert_eq!(from, compat_udp_addr);
    let mut decoder = MessageDecoder::<Attribute>::new();
    let decoded = decoder
        .decode_from_bytes(&recv_buf[..len])
        .unwrap()
        .unwrap();
    assert_eq!(decoded.class(), MessageClass::SuccessResponse);

    compat_udp_node.stop().await;
    stealth_udp_node.stop().await;
    stealth_node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_node_auto_quic_hy2_mesh_forms_direct_p2p_without_manual_sni_or_certs() {
    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();

    let make_listeners = || -> Vec<url::Url> {
        try_expand_default_listeners("127.0.0.1:0".parse().unwrap(), &TransportPriority::auto())
            .unwrap()
            .into_iter()
            .map(|s| s.parse().unwrap())
            .collect()
    };

    let mut inst_a = start_loopback_node(
        process_runtime.clone(),
        build_loopback_toml(
            "auto-a",
            "auto-mesh-v4",
            "auto-secret-v4",
            "10.144.20.1/24",
            make_listeners(),
            |_| {},
        ),
    )
    .await;
    let inst_b = start_loopback_node(
        process_runtime.clone(),
        build_loopback_toml(
            "auto-b",
            "auto-mesh-v4",
            "auto-secret-v4",
            "10.144.20.2/24",
            make_listeners(),
            |_| {},
        ),
    )
    .await;
    let mut inst_c = start_loopback_node(
        process_runtime,
        build_loopback_toml(
            "auto-c",
            "auto-mesh-v4",
            "auto-secret-v4",
            "10.144.20.3/24",
            make_listeners(),
            |_| {},
        ),
    )
    .await;

    for node in [&inst_a, &inst_b, &inst_c] {
        let net_listeners = node.network_listeners();
        assert_eq!(net_listeners.len(), 1, "listeners={net_listeners:?}");
        assert_eq!(net_listeners[0].scheme(), "quic-hy2");
    }

    // Bootstrap only through hub `inst_b` (`inst_a` <-> `inst_b` via quic-hy2, `inst_c` -> `inst_b` via ring).
    // `inst_a` and `inst_c` have NO manual connector to each other and must auto-mesh via quic-hy2.
    inst_a
        .instance
        .add_connector(inst_b.first_listener("quic-hy2"))
        .unwrap();
    inst_c.instance.add_connector(inst_b.ring_url()).unwrap();

    let peer_a = inst_a.peer_id();
    let peer_c = inst_c.peer_id();
    wait_direct_quic_hy2_conn(&inst_a, peer_c, Duration::from_secs(15)).await;
    wait_direct_quic_hy2_conn(&inst_c, peer_a, Duration::from_secs(15)).await;

    // Verify DirectConnectorRpc GetIpListResponse advertises only quic-hy2 (plus ring).
    let rpc = inst_c
        .instance
        .peer_manager()
        .get_peer_rpc_mgr()
        .rpc_client()
        .scoped_client::<DirectConnectorRpcClientFactory<BaseController>>(
            peer_c,
            peer_a,
            "auto-mesh-v4".to_owned(),
        );
    let ip_list = rpc
        .get_ip_list(BaseController::default(), GetIpListRequest {})
        .await
        .unwrap();
    let advertised: Vec<url::Url> = ip_list.listeners.into_iter().map(Into::into).collect();
    assert!(
        advertised
            .iter()
            .filter(|u| u.scheme() != "ring")
            .all(|u| u.scheme() == "quic-hy2"),
        "unexpected non-quic-hy2 advertised listeners: {advertised:?}"
    );

    assert_overlay_udp_exchange(
        &inst_a,
        &mut inst_c,
        "10.144.20.1",
        "10.144.20.3",
        b"auto-mesh-a-to-c",
    )
    .await;
    assert_overlay_udp_exchange(
        &inst_c,
        &mut inst_a,
        "10.144.20.3",
        "10.144.20.1",
        b"auto-mesh-c-to-a",
    )
    .await;

    inst_c.stop().await;
    inst_b.stop().await;
    inst_a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_sni_pem_override_and_salamander_advertisement_end_to_end() {
    crate::utils::init_crypto_provider();

    let certified =
        generate_simple_self_signed(vec!["edge.example.org".to_owned()]).expect("generate cert");
    let mut cert_file = NamedTempFile::new().unwrap();
    cert_file
        .write_all(certified.cert.pem().as_bytes())
        .unwrap();
    let mut key_file = NamedTempFile::new().unwrap();
    key_file
        .write_all(certified.signing_key.serialize_pem().as_bytes())
        .unwrap();

    // Verify half-configured PEM cert/key fails startup config normalization cleanly.
    let partial_cfg = build_loopback_toml(
        "partial-cert",
        "mixed-mesh",
        "mixed-secret",
        "10.144.30.99/24",
        vec!["quic-hy2://127.0.0.1:0".parse().unwrap()],
        |flags| {
            flags.stealth_cert_path = cert_file.path().display().to_string();
        },
    );
    assert!(
        CoreInstanceConfig::from_toml_with_host(&partial_cfg, &runtime_core_host_config()).is_err(),
        "half-configured stealth_cert_path without stealth_key_path must fail config validation"
    );

    let process_runtime = CoreProcessRuntime::new();
    let cert_path_str = cert_file.path().display().to_string();
    let key_path_str = key_file.path().display().to_string();

    // Node A uses explicit --stealth-sni, PEM cert/key override, and --stealth-mode salamander.
    let mut inst_a = start_loopback_node(
        process_runtime.clone(),
        build_loopback_toml(
            "mixed-a",
            "mixed-mesh",
            "mixed-secret",
            "10.144.30.1/24",
            vec!["quic-hy2://127.0.0.1:0".parse().unwrap()],
            |flags| {
                flags.stealth_sni = "edge.example.org".to_owned();
                flags.stealth_cert_path = cert_path_str;
                flags.stealth_key_path = key_path_str;
                flags.stealth_mode = "salamander".to_owned();
            },
        ),
    )
    .await;

    // Hub Node B and Peer Node C use default auto-SNI and default stealth_mode ("h3").
    let inst_b = start_loopback_node(
        process_runtime.clone(),
        build_loopback_toml(
            "mixed-b",
            "mixed-mesh",
            "mixed-secret",
            "10.144.30.2/24",
            vec!["quic-hy2://127.0.0.1:0".parse().unwrap()],
            |_| {},
        ),
    )
    .await;
    let mut inst_c = start_loopback_node(
        process_runtime,
        build_loopback_toml(
            "mixed-c",
            "mixed-mesh",
            "mixed-secret",
            "10.144.30.3/24",
            vec!["quic-hy2://127.0.0.1:0".parse().unwrap()],
            |_| {},
        ),
    )
    .await;

    let a_hy2_url = inst_a.first_listener("quic-hy2");
    assert!(
        a_hy2_url
            .query_pairs()
            .any(|(k, v)| k == "stealth" && v == "salamander"),
        "flag-enabled salamander listener must advertise ?stealth=salamander: {a_hy2_url}"
    );
    assert!(
        !a_hy2_url.as_str().contains("mixed-secret"),
        "advertised URL must never embed raw secret: {a_hy2_url}"
    );

    inst_a.instance.add_connector(inst_b.ring_url()).unwrap();
    inst_c.instance.add_connector(inst_b.ring_url()).unwrap();

    let peer_a = inst_a.peer_id();
    let peer_c = inst_c.peer_id();
    wait_direct_quic_hy2_conn(&inst_c, peer_a, Duration::from_secs(15)).await;
    wait_direct_quic_hy2_conn(&inst_a, peer_c, Duration::from_secs(15)).await;

    assert_overlay_udp_exchange(
        &inst_c,
        &mut inst_a,
        "10.144.30.3",
        "10.144.30.1",
        b"mixed-sni-salamander-c-to-a",
    )
    .await;
    assert_overlay_udp_exchange(
        &inst_a,
        &mut inst_c,
        "10.144.30.1",
        "10.144.30.3",
        b"mixed-sni-salamander-a-to-c",
    )
    .await;

    inst_c.stop().await;
    inst_b.stop().await;
    inst_a.stop().await;
}

#[rstest]
#[case::auto_blocks_vanilla("auto", false, None)]
#[case::stealth_first_blocks_vanilla("stealth-first", false, None)]
#[case::speed_first_allows_vanilla("speed-first", true, None)]
#[case::compat_first_allows_vanilla("compatibility-first", true, None)]
#[case::csv_quic_hy2_tcp_allows_only_tcp("quic-hy2,tcp", true, Some("tcp"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transport_priority_presets_and_csv_filter_direct_connector_e2e(
    #[case] client_priority: &str,
    #[case] expect_direct_p2p: bool,
    #[case] expected_direct_scheme: Option<&str>,
) {
    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();

    // Target advertises UDP and TCP listeners (no quic-hy2).
    let target = start_loopback_node(
        process_runtime.clone(),
        build_loopback_toml(
            "prio-target",
            "prio-mesh",
            "prio-secret",
            "10.144.40.1/24",
            vec![
                "udp://127.0.0.1:0".parse().unwrap(),
                "tcp://127.0.0.1:0".parse().unwrap(),
            ],
            |flags| {
                flags.transport_priority = "compatibility-first".to_owned();
            },
        ),
    )
    .await;

    let hub = start_loopback_node(
        process_runtime.clone(),
        build_loopback_toml(
            "prio-hub",
            "prio-mesh",
            "prio-secret",
            "10.144.40.2/24",
            Vec::new(),
            |flags| {
                flags.transport_priority = "compatibility-first".to_owned();
            },
        ),
    )
    .await;

    let client = start_loopback_node(
        process_runtime,
        build_loopback_toml(
            "prio-client",
            "prio-mesh",
            "prio-secret",
            "10.144.40.3/24",
            Vec::new(),
            |flags| {
                flags.transport_priority = client_priority.to_owned();
            },
        ),
    )
    .await;

    target.instance.add_connector(hub.ring_url()).unwrap();
    client.instance.add_connector(hub.ring_url()).unwrap();

    let target_peer = target.peer_id();
    let client_peer = client.peer_id();

    // Wait for OSPF route convergence via hub first.
    wait_for_condition_named(
        || async {
            client
                .instance
                .route_snapshots()
                .await
                .iter()
                .any(|r| r.peer_id == target_peer)
        },
        Duration::from_secs(10),
        "client route to target via hub",
    )
    .await;

    if expect_direct_p2p {
        wait_for_condition_named(
            || async {
                let connected = client
                    .instance
                    .connected_peers()
                    .await
                    .contains(&target_peer);
                let direct_cost = client
                    .instance
                    .route_snapshots()
                    .await
                    .iter()
                    .any(|r| r.peer_id == target_peer && r.cost == 1);
                connected && direct_cost
            },
            Duration::from_secs(15),
            "DirectConnector direct connection under permissive priority",
        )
        .await;

        if let Some(scheme) = expected_direct_scheme {
            let peers = client.instance.peer_snapshots().await;
            let target_snap = peers
                .iter()
                .find(|p| p.peer_id == target_peer)
                .expect("target peer snapshot missing");
            assert!(
                target_snap.conns.iter().all(|conn| {
                    conn.tunnel
                        .as_ref()
                        .is_some_and(|t| t.tunnel_type == scheme)
                }),
                "priority '{client_priority}' must dial only '{scheme}', got {:?}",
                target_snap.conns
            );
        }
    } else {
        // Under `auto` / `stealth-first`, DirectConnector must filter out tcp:// and udp://
        // and stay cleanly relayed through hub (cost == 2).
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(
            !client
                .instance
                .connected_peers()
                .await
                .contains(&target_peer),
            "priority '{client_priority}' must NOT auto-dial unmasked tcp/udp listeners"
        );
        assert!(
            !target
                .instance
                .connected_peers()
                .await
                .contains(&client_peer),
            "target must not have direct connection from '{client_priority}' client"
        );
        let route_cost = client
            .instance
            .route_snapshots()
            .await
            .into_iter()
            .find(|r| r.peer_id == target_peer)
            .map(|r| r.cost);
        assert_eq!(route_cost, Some(2));
    }

    client.stop().await;
    hub.stop().await;
    target.stop().await;
}

#[cfg(all(target_os = "linux", feature = "tun"))]
#[tokio::test]
#[serial_test::serial]
async fn linux_three_node_auto_quic_hy2_mesh_with_overlay_ping() {
    use super::{InstanceTestExt as _, drop_insts, network::TestNetwork, ping_test};
    use crate::{
        common::{
            config::{ConfigLoader as _, TomlConfigLoader},
            netns::{NetNS, ROOT_NETNS_NAME},
        },
        instance::test_instance::TestInstance as Instance,
    };

    async fn ping6_in_ns(from_netns: &str, target_ip: &str) -> bool {
        let _g = NetNS::new(Some(ROOT_NETNS_NAME.to_owned())).guard();
        tokio::process::Command::new("ip")
            .args([
                "netns", "exec", from_netns, "ping6", "-c", "1", "-W", "1", target_ip,
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .map(|status| status.code() == Some(0))
            .unwrap_or(false)
    }

    crate::utils::init_crypto_provider();
    let mut network = TestNetwork::new();
    network.create_namespace("net_a", "10.1.1.1/24", "fd11::1/64");
    network.create_namespace("net_b", "10.1.1.2/24", "fd11::2/64");
    network.create_namespace("net_e", "10.1.1.3/24", "fd11::3/64");
    network.create_bridge("br_a");
    network.add_to_bridge("br_a", "net_a");
    network.add_to_bridge("br_a", "net_b");
    network.add_to_bridge("br_a", "net_e");

    let process_runtime = CoreProcessRuntime::new();
    let default_listeners: Vec<url::Url> =
        try_expand_default_listeners("0.0.0.0:11010".parse().unwrap(), &TransportPriority::auto())
            .unwrap()
            .into_iter()
            .map(|s| s.parse().unwrap())
            .collect();
    assert_eq!(
        default_listeners,
        vec!["quic-hy2://0.0.0.0:11014".parse::<url::Url>().unwrap()]
    );

    let make_cfg = |name: &str, ns: &str, ipv4: &str, ipv6: &str| {
        let cfg = TomlConfigLoader::default();
        cfg.set_inst_name(name.to_owned());
        cfg.set_netns(Some(ns.to_owned()));
        cfg.set_network_identity(NetworkIdentity::new(
            "linux-stealth-mesh".to_owned(),
            "linux-stealth-secret".to_owned(),
        ));
        cfg.set_ipv4(Some(ipv4.parse().unwrap()));
        cfg.set_ipv6(Some(ipv6.parse().unwrap()));
        cfg.set_listeners(default_listeners.clone());
        cfg.set_stun_servers(Some(Vec::new()));
        cfg.set_stun_servers_v6(Some(Vec::new()));
        cfg.set_tcp_stun_servers(Some(Vec::new()));
        let mut flags = cfg.get_flags();
        flags.disable_upnp = true;
        cfg.set_flags(flags);
        cfg
    };

    let mut inst_a = Instance::new_with_process_runtime(
        make_cfg(
            "inst_a",
            network.namespace("net_a"),
            "10.144.144.1",
            "fd00::1/64",
        ),
        process_runtime.clone(),
    );
    let mut inst_b = Instance::new_with_process_runtime(
        make_cfg(
            "inst_b",
            network.namespace("net_b"),
            "10.144.144.2",
            "fd00::2/64",
        ),
        process_runtime.clone(),
    );
    let mut inst_c = Instance::new_with_process_runtime(
        make_cfg(
            "inst_c",
            network.namespace("net_e"),
            "10.144.144.3",
            "fd00::3/64",
        ),
        process_runtime,
    );

    inst_a.run().await.unwrap();
    inst_b.run().await.unwrap();
    inst_c.run().await.unwrap();

    for inst in [&inst_a, &inst_b, &inst_c] {
        let listeners: Vec<url::Url> = inst
            .get_core_instance()
            .running_listeners()
            .into_iter()
            .filter(|u| u.scheme() != "ring")
            .collect();
        assert!(
            listeners
                .iter()
                .all(|u| u.scheme() == "quic-hy2" && u.port() == Some(11014)),
            "expected only quic-hy2:11014 listener, got {listeners:?}"
        );
    }

    inst_a.add_connector_url("quic-hy2://10.1.1.2:11014".parse().unwrap());
    inst_c.add_connector_url(inst_b.ring_listener_url());

    let peer_a = inst_a.peer_id();
    let peer_c = inst_c.peer_id();
    wait_for_condition_named(
        || async {
            let core_a = inst_a.get_core_instance();
            let direct_conn = core_a.peer_snapshots().await.into_iter().any(|p| {
                p.peer_id == peer_c
                    && p.conns.iter().any(|c| {
                        c.tunnel
                            .as_ref()
                            .is_some_and(|t| t.tunnel_type == "quic-hy2")
                    })
            });
            let direct_route = core_a
                .route_snapshots()
                .await
                .into_iter()
                .any(|r| r.peer_id == peer_c && r.cost == 1);
            let reverse_direct = inst_c
                .get_core_instance()
                .route_snapshots()
                .await
                .into_iter()
                .any(|r| r.peer_id == peer_a && r.cost == 1);
            direct_conn && direct_route && reverse_direct
        },
        Duration::from_secs(15),
        "Linux netns 3-node auto quic-hy2 direct mesh",
    )
    .await;

    wait_for_condition_named(
        || async { ping_test(network.namespace("net_a"), "10.144.144.3", None).await },
        Duration::from_secs(10),
        "IPv4 overlay ping over auto quic-hy2",
    )
    .await;
    wait_for_condition_named(
        || async { ping6_in_ns(network.namespace("net_e"), "fd00::1").await },
        Duration::from_secs(10),
        "IPv6 overlay ping over auto quic-hy2",
    )
    .await;

    drop_insts(vec![inst_a, inst_b, inst_c]).await;
}
