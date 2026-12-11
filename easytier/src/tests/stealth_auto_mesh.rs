#[cfg(feature = "quic")]
use std::io::Write as _;
use std::{net::SocketAddr, sync::Arc, time::Duration};

use bytecodec::{DecodeExt as _, EncodeExt as _};
#[cfg(feature = "quic")]
use easytier_core::instance::CoreInstanceConfig;
use easytier_core::{
    config::{
        PeerId,
        toml::{ConfigLoader as _, TomlConfig},
    },
    connectivity::transport_priority::TransportPriority,
    host::packet::HostPacket,
    packet::{
        UDP_TUNNEL_HEADER_SIZE, UdpPacketType,
        stun::{Attribute, u32_to_tid},
    },
    process_runtime::CoreProcessRuntime,
};
#[cfg(feature = "quic")]
use easytier_proto::{
    peer_rpc::{DirectConnectorRpc, DirectConnectorRpcClientFactory, GetIpListRequest},
    rpc_types::controller::BaseController,
};
#[cfg(feature = "quic")]
use quinn::Endpoint;
#[cfg(feature = "quic")]
use rcgen::generate_simple_self_signed;
use rstest::rstest;
use smoltcp::wire::{IpAddress, IpProtocol, Ipv4Packet, UdpPacket};
use stun_codec::{
    Message, MessageClass, MessageDecoder, MessageEncoder, rfc5389::methods::BINDING,
};
#[cfg(feature = "quic")]
use tempfile::NamedTempFile;
use tokio::{net::UdpSocket, sync::mpsc};

#[cfg(feature = "quic")]
use crate::instance::config::runtime_core_host_config;
#[cfg(feature = "quic")]
use crate::tunnel::quic_hy2::{
    QuicHy2Options, QuicHy2TunnelConnector,
    brutal::{QuicHy2Profile, build_hy2_transport_config},
    stealth_udp::StealthMode,
    tls::{
        H3_DECOY_404_BODY, H3_DECOY_404_RESPONSE, H3_SETTINGS_FRAME, H3_STREAM_TYPE_CONTROL,
        build_client_config, build_client_quic_crypto,
    },
};
use crate::{
    common::{config::NetworkIdentity, global_ctx::GlobalCtx},
    instance::{
        composition::{NativeCoreInstance, runtime_core_host_adapters},
        config::test_core_instance_config,
    },
    tunnel::{
        common::tests::wait_for_condition_named, stealth_tls::derive_auto_sni,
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

fn expected_stealth_listeners(ip: &str, port: u16) -> Vec<String> {
    let mut expected = Vec::new();
    if cfg!(feature = "quic") {
        expected.push(format!("quic-hy2://{ip}:{port}"));
    }
    if cfg!(feature = "tls-stealth") {
        expected.push(format!("tls-stealth://{ip}:{port}"));
    }
    expected
}

fn expected_stealth_fallback_listeners(ip: &str, base_port: u16) -> Vec<String> {
    let stealth_port = if base_port == 0 { 0 } else { base_port + 4 };
    let mut expected = expected_stealth_listeners(ip, stealth_port);
    expected.push(format!("tcp://{ip}:{base_port}"));
    expected.push(format!("udp://{ip}:{base_port}"));
    expected
}

async fn wait_direct_conn_of_scheme(
    node: &LoopbackCoreNode,
    target_peer_id: PeerId,
    scheme: &str,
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
                                .is_some_and(|tunnel| tunnel.tunnel_type == scheme)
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
        &format!("direct {scheme} connection and cost-1 route"),
    )
    .await;
}

#[cfg(feature = "quic")]
async fn wait_direct_quic_hy2_conn(
    node: &LoopbackCoreNode,
    target_peer_id: PeerId,
    timeout: Duration,
) {
    wait_direct_conn_of_scheme(node, target_peer_id, "quic-hy2", timeout).await;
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
    let expected_stealth = expected_stealth_listeners("0.0.0.0", 11014);
    let expected_fallback = expected_stealth_fallback_listeners("0.0.0.0", 11010);
    let auto_expanded =
        try_expand_default_listeners("0.0.0.0:11010".parse().unwrap(), &TransportPriority::auto())
            .unwrap();
    assert_eq!(auto_expanded, expected_fallback);
    assert!(
        !auto_expanded.iter().any(|u| {
            u.starts_with("ws://")
                || u.starts_with("wss://")
                || u.starts_with("wg://")
                || u.starts_with("quic://")
                || u.starts_with("faketcp://")
        }),
        "default auto (StealthFallback) must expand ONLY the 4 clean listeners: {auto_expanded:?}"
    );

    #[cfg(any(feature = "quic", feature = "tls-stealth"))]
    {
        for overflow_port in 65532..=65535 {
            assert!(
                try_expand_default_listeners(
                    SocketAddr::new("0.0.0.0".parse().unwrap(), overflow_port),
                    &TransportPriority::auto(),
                )
                .is_err(),
                "default auto port {overflow_port} + 4 overflow must error instead of silently dropping stealth"
            );
            assert!(
                try_expand_default_listeners(
                    SocketAddr::new("0.0.0.0".parse().unwrap(), overflow_port),
                    &TransportPriority::stealth_first(),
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
        assert_eq!(stealth_expanded, expected_stealth);

        let speed_expanded = try_expand_default_listeners(
            "0.0.0.0:11010".parse().unwrap(),
            &TransportPriority::speed_first(),
        )
        .unwrap();
        assert_eq!(speed_expanded, expected_stealth);
    }

    let fallback_expanded = try_expand_default_listeners(
        "0.0.0.0:11010".parse().unwrap(),
        &TransportPriority::parse("stealth-fallback").unwrap(),
    )
    .unwrap();
    assert_eq!(
        fallback_expanded, expected_fallback,
        "stealth-fallback must expand exact 4 clean listeners: {fallback_expanded:?}"
    );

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
    let expected_csv = if cfg!(feature = "quic") {
        vec![
            "quic-hy2://0.0.0.0:11014".to_owned(),
            "tcp://0.0.0.0:11010".to_owned(),
        ]
    } else {
        vec!["tcp://0.0.0.0:11010".to_owned()]
    };
    assert_eq!(csv_expanded, expected_csv);

    // 2. Start stealth-first instance with expanded stealth listeners (zero manual SNI/certs).
    let process_runtime = CoreProcessRuntime::new();
    let listeners: Vec<url::Url> = try_expand_default_listeners(
        "127.0.0.1:0".parse().unwrap(),
        &TransportPriority::stealth_first(),
    )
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
        |flags| {
            flags.transport_priority = "stealth-first".to_owned();
        },
    );
    let stealth_node = start_loopback_node(process_runtime.clone(), stealth_cfg).await;
    #[cfg(any(feature = "quic", feature = "tls-stealth"))]
    {
        let net_listeners = stealth_node.network_listeners();
        assert_eq!(
            net_listeners.len(),
            expected_stealth.len(),
            "listeners={net_listeners:?}"
        );
    }

    #[cfg(feature = "quic")]
    {
        let hy2_url = stealth_node.first_listener("quic-hy2");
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
        let wrong_conn = QuicHy2TunnelConnector::new(hy2_url, wrong_opts);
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
    }

    // 5b. Active 0xdeadbeef STUN & raw HolePunch probes receive ZERO response packets on stealth UDP listeners.
    let probe_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let stun_probe = build_deadbeef_stun_binding_request(0x4242_0001);
    let hole_punch_probe = build_raw_hole_punch_udp_packet(0x1122_3344);
    let mut recv_buf = [0u8; 2048];

    // Even if an explicit udp:// listener is configured under `stealth-first` posture,
    // UdpSessionLayer must suppress both 0xdeadbeef STUN responses and HolePunch probes, whereas
    // default `auto` (`StealthFallback`) and `compatibility-first` respond to 0xdeadbeef STUN probes.
    let stealth_udp_cfg = build_loopback_toml(
        "stealth-udp",
        "probe-udp",
        "probe-secret",
        "10.144.10.2/24",
        vec!["udp://127.0.0.1:0".parse().unwrap()],
        |flags| {
            flags.transport_priority = "stealth-first".to_owned();
        },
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

    let auto_udp_cfg = build_loopback_toml(
        "auto-udp",
        "probe-udp",
        "probe-secret",
        "10.144.10.4/24",
        vec!["udp://127.0.0.1:0".parse().unwrap()],
        |_| {},
    );
    let auto_udp_node = start_loopback_node(process_runtime.clone(), auto_udp_cfg).await;
    let auto_udp_port = auto_udp_node.first_listener("udp").port().unwrap();
    let auto_udp_addr: SocketAddr = format!("127.0.0.1:{auto_udp_port}").parse().unwrap();

    probe_sock
        .send_to(&stun_probe, auto_udp_addr)
        .await
        .unwrap();
    let (auto_len, auto_from) =
        tokio::time::timeout(Duration::from_secs(2), probe_sock.recv_from(&mut recv_buf))
            .await
            .expect("default auto (StealthFallback) UDP listener must respond to 0xdeadbeef STUN")
            .unwrap();
    assert_eq!(auto_from, auto_udp_addr);
    let mut auto_decoder = MessageDecoder::<Attribute>::new();
    let auto_decoded = auto_decoder
        .decode_from_bytes(&recv_buf[..auto_len])
        .unwrap()
        .unwrap();
    assert_eq!(auto_decoded.class(), MessageClass::SuccessResponse);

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
    auto_udp_node.stop().await;
    stealth_udp_node.stop().await;
    stealth_node.stop().await;
}

#[cfg(feature = "quic")]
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

    let expected_len = expected_stealth_fallback_listeners("127.0.0.1", 0).len();
    for node in [&inst_a, &inst_b, &inst_c] {
        let net_listeners = node.network_listeners();
        assert_eq!(
            net_listeners.len(),
            expected_len,
            "listeners={net_listeners:?}"
        );
        assert!(net_listeners.iter().any(|u| u.scheme() == "quic-hy2"));
        assert!(net_listeners.iter().any(|u| u.scheme() == "tcp"));
        assert!(net_listeners.iter().any(|u| u.scheme() == "udp"));
    }

    // Bootstrap only through hub `inst_b` (`inst_a` <-> `inst_b` via quic-hy2, `inst_c` -> `inst_b` via ring).
    // `inst_a` and `inst_c` have NO manual connector to each other and must prefer quic-hy2 over tcp/udp.
    inst_a
        .instance
        .add_connector(inst_b.first_listener("quic-hy2"))
        .unwrap();
    inst_c.instance.add_connector(inst_b.ring_url()).unwrap();

    let peer_a = inst_a.peer_id();
    let peer_c = inst_c.peer_id();
    wait_direct_quic_hy2_conn(&inst_a, peer_c, Duration::from_secs(15)).await;
    wait_direct_quic_hy2_conn(&inst_c, peer_a, Duration::from_secs(15)).await;

    // Verify DirectConnectorRpc GetIpListResponse advertises ONLY the 4 clean schemes (plus ring).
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
            .all(|u| matches!(u.scheme(), "quic-hy2" | "tls-stealth" | "tcp" | "udp")),
        "unexpected non-4-scheme advertised listeners: {advertised:?}"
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

#[cfg(feature = "quic")]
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
#[case::empty_default_allows_vanilla("", true, None)]
#[case::auto_allows_vanilla("auto", true, None)]
#[case::stealth_first_blocks_vanilla("stealth-first", false, None)]
#[case::stealth_only_alias_blocks_vanilla("stealth-only", false, None)]
#[case::stealth_fallback_allows_vanilla("stealth-fallback", true, None)]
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
        // Under `stealth-first` / `stealth-only`, DirectConnector must filter out tcp:// and udp://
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

#[cfg(all(target_os = "linux", feature = "tun", feature = "quic"))]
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
    let expected_default: Vec<url::Url> = expected_stealth_fallback_listeners("0.0.0.0", 11010)
        .into_iter()
        .map(|s| s.parse().unwrap())
        .collect();
    assert_eq!(default_listeners, expected_default);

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
            listeners.iter().all(|u| {
                (matches!(u.scheme(), "quic-hy2" | "tls-stealth") && u.port() == Some(11014))
                    || (matches!(u.scheme(), "tcp" | "udp") && u.port() == Some(11010))
            }),
            "expected only the 4 clean default auto (:11014 stealth + :11010 tcp/udp) listeners, got {listeners:?}"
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

#[cfg(feature = "quic")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ipv6_only_bare_listener_succeeds_when_ipv4_unavailable() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use easytier_core::{
        listener::{
            ExternalListenerFactory, ExternalListenerRequest, transport::AcceptedTransport,
        },
        socket::SocketListener,
    };

    use crate::{
        instance::listeners::RuntimeExternalListenerFactory, socket::tcp::RuntimeTcpSocket,
    };

    #[derive(Debug)]
    struct FailingFamilyListener {
        url: url::Url,
        attempts: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl SocketListener for FailingFamilyListener {
        type Accepted = AcceptedTransport<RuntimeTcpSocket>;

        async fn listen(&mut self) -> anyhow::Result<()> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Err(anyhow::Error::new(std::io::Error::new(
                std::io::ErrorKind::AddrNotAvailable,
                "simulated EADDRNOTAVAIL on IPv6-only host",
            )))
        }

        async fn accept(&mut self) -> anyhow::Result<Self::Accepted> {
            std::future::pending().await
        }

        fn local_url(&self) -> url::Url {
            self.url.clone()
        }
    }

    struct SimulatedIpv6OnlyExternalFactory {
        inner: RuntimeExternalListenerFactory,
        v4_attempts: Arc<AtomicUsize>,
        fail_v6_too: bool,
    }

    impl ExternalListenerFactory<AcceptedTransport<RuntimeTcpSocket>>
        for SimulatedIpv6OnlyExternalFactory
    {
        fn supports_scheme(&self, scheme: &str) -> bool {
            self.inner.supports_scheme(scheme)
        }

        fn create(
            &self,
            request: ExternalListenerRequest,
        ) -> Box<dyn SocketListener<Accepted = AcceptedTransport<RuntimeTcpSocket>>> {
            if request.url.host_str() == Some("0.0.0.0") {
                return Box::new(FailingFamilyListener {
                    url: request.url,
                    attempts: self.v4_attempts.clone(),
                });
            }
            if self.fail_v6_too {
                return Box::new(FailingFamilyListener {
                    url: request.url,
                    attempts: Arc::new(AtomicUsize::new(0)),
                });
            }
            self.inner.create(request)
        }
    }

    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();

    let stealth_expanded = try_expand_default_listeners(
        "0.0.0.0:11010".parse().unwrap(),
        &TransportPriority::stealth_first(),
    )
    .unwrap();
    assert_eq!(
        stealth_expanded,
        expected_stealth_listeners("0.0.0.0", 11014)
    );
    let expanded =
        try_expand_default_listeners("0.0.0.0:11010".parse().unwrap(), &TransportPriority::auto())
            .unwrap();
    assert_eq!(
        expanded,
        expected_stealth_fallback_listeners("0.0.0.0", 11010)
    );

    // 1. Bare wildcard listener (`quic-hy2://0.0.0.0:0` + `enable_ipv6 = true` -> `(0.0.0.0, [::])`)
    //    must succeed startup via `[::]` when `0.0.0.0` fails permanently, and must not spam retries.
    let v4_attempts = Arc::new(AtomicUsize::new(0));
    let server_toml = build_loopback_toml(
        "v6-only-bare-srv",
        "v6-only-bare-mesh",
        "v6-only-bare-secret",
        "10.144.50.1/24",
        vec!["quic-hy2://0.0.0.0:0".parse().unwrap()],
        |flags| {
            flags.enable_ipv6 = true;
        },
    );
    let server_ctx = Arc::new(GlobalCtx::new(server_toml));
    let (srv_pkt_tx, srv_pkt_rx) = mpsc::channel(64);
    let mut srv_adapters = runtime_core_host_adapters(
        server_ctx.clone(),
        process_runtime.clone(),
        Arc::new(srv_pkt_tx),
    );
    srv_adapters.proxy_cidr_monitor_enabled = false;
    srv_adapters.external_listener_factory = Some(Arc::new(SimulatedIpv6OnlyExternalFactory {
        inner: RuntimeExternalListenerFactory::new(server_ctx.clone()),
        v4_attempts: v4_attempts.clone(),
        fail_v6_too: false,
    }));

    let mut srv_core_cfg = test_core_instance_config(&server_ctx);
    srv_core_cfg.connectivity.startup_plan.gateway = false;
    srv_core_cfg.connectivity.stun.udp_servers.clear();
    srv_core_cfg.connectivity.stun.tcp_servers.clear();
    srv_core_cfg.connectivity.stun.udp_v6_servers.clear();
    srv_core_cfg.connectivity.direct.testing = true;

    let server_inst = NativeCoreInstance::new(srv_core_cfg, srv_adapters).unwrap();
    server_inst
        .start()
        .await
        .expect("co-primary [::] listener must succeed startup when 0.0.0.0 is unavailable");
    let mut server = LoopbackCoreNode {
        instance: server_inst,
        packet_rx: srv_pkt_rx,
    };

    // Wait longer than 3x `listen_retry_delay` (100ms) and verify permanent family failure did not retry.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        v4_attempts.load(Ordering::SeqCst),
        1,
        "permanent EADDRNOTAVAIL/EAFNOSUPPORT must not enter 100ms retry loop"
    );

    let net_listeners = server.network_listeners();
    assert_eq!(net_listeners.len(), 1, "listeners={net_listeners:?}");
    let bound_v6 = &net_listeners[0];
    assert_eq!(bound_v6.scheme(), "quic-hy2");
    assert_eq!(bound_v6.host_str(), Some("[::]"));
    let v6_port = bound_v6.port().unwrap();

    // Verify a client can dial `[::1]:<port>` and exchange overlay packets.
    let client = start_loopback_node(
        process_runtime.clone(),
        build_loopback_toml(
            "v6-only-bare-cli",
            "v6-only-bare-mesh",
            "v6-only-bare-secret",
            "10.144.50.2/24",
            Vec::new(),
            |flags| {
                flags.enable_ipv6 = true;
            },
        ),
    )
    .await;
    client
        .instance
        .add_connector(format!("quic-hy2://[::1]:{v6_port}").parse().unwrap())
        .unwrap();
    wait_direct_quic_hy2_conn(&client, server.peer_id(), Duration::from_secs(15)).await;
    assert_overlay_udp_exchange(
        &client,
        &mut server,
        "10.144.50.2",
        "10.144.50.1",
        b"v6-only-bare-listener-ok",
    )
    .await;

    client.stop().await;
    server.stop().await;

    // 2. When BOTH `0.0.0.0` and `[::]` fail, startup must still return an error.
    let fail_all_toml = build_loopback_toml(
        "v6-only-fail-all",
        "v6-only-bare-mesh",
        "v6-only-bare-secret",
        "10.144.50.3/24",
        vec!["quic-hy2://0.0.0.0:0".parse().unwrap()],
        |flags| {
            flags.enable_ipv6 = true;
        },
    );
    let fail_ctx = Arc::new(GlobalCtx::new(fail_all_toml));
    let (fail_pkt_tx, _fail_pkt_rx) = mpsc::channel(16);
    let mut fail_adapters =
        runtime_core_host_adapters(fail_ctx.clone(), process_runtime, Arc::new(fail_pkt_tx));
    fail_adapters.proxy_cidr_monitor_enabled = false;
    fail_adapters.external_listener_factory = Some(Arc::new(SimulatedIpv6OnlyExternalFactory {
        inner: RuntimeExternalListenerFactory::new(fail_ctx.clone()),
        v4_attempts: Arc::new(AtomicUsize::new(0)),
        fail_v6_too: true,
    }));
    let mut fail_core_cfg = test_core_instance_config(&fail_ctx);
    fail_core_cfg.connectivity.startup_plan.gateway = false;
    fail_core_cfg.connectivity.stun.udp_servers.clear();
    fail_core_cfg.connectivity.stun.tcp_servers.clear();
    fail_core_cfg.connectivity.stun.udp_v6_servers.clear();
    let fail_inst = NativeCoreInstance::new(fail_core_cfg, fail_adapters).unwrap();
    assert!(
        fail_inst.start().await.is_err(),
        "startup must fail when all wildcard group members fail"
    );
    fail_inst.stop().await;
}

#[cfg(feature = "quic")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bootstrap_snapshot_persists_while_running_and_recovers_after_seed_loss() {
    use crate::instance::host::{
        bootstrap_peers_snapshot_path, load_bootstrap_peers_snapshot,
        persist_instance_bootstrap_peers, restore_instance_bootstrap_peers,
        save_bootstrap_peers_snapshot,
    };

    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();
    let state_dir_a = tempfile::tempdir().unwrap();
    let state_dir_b = tempfile::tempdir().unwrap();

    // 1. Start Seed, NodeA (IPv4 listener), and NodeB (IPv6 [::1] listener) with salamander.
    let seed = start_loopback_node(
        process_runtime.clone(),
        build_loopback_toml(
            "dr-seed",
            "dr-recovery-mesh",
            "dr-recovery-secret",
            "10.144.51.1/24",
            vec!["quic-hy2://127.0.0.1:0".parse().unwrap()],
            |flags| {
                flags.stealth_mode = "salamander".to_owned();
            },
        ),
    )
    .await;
    let seed_url = seed.first_listener("quic-hy2");
    assert!(
        seed_url
            .query_pairs()
            .any(|(k, v)| k == "stealth" && v == "salamander"),
        "seed must advertise ?stealth=salamander: {seed_url}"
    );

    let make_a_toml = || {
        build_loopback_toml(
            "dr-node-a",
            "dr-recovery-mesh",
            "dr-recovery-secret",
            "10.144.51.2/24",
            vec!["quic-hy2://127.0.0.1:0".parse().unwrap()],
            |flags| {
                flags.enable_ipv6 = true;
                flags.stealth_mode = "salamander".to_owned();
            },
        )
    };
    let make_b_toml = || {
        build_loopback_toml(
            "dr-node-b",
            "dr-recovery-mesh",
            "dr-recovery-secret",
            "10.144.51.3/24",
            vec!["quic-hy2://[::1]:0".parse().unwrap()],
            |flags| {
                flags.enable_ipv6 = true;
                flags.stealth_mode = "salamander".to_owned();
            },
        )
    };

    let node_a = start_loopback_node(process_runtime.clone(), make_a_toml()).await;
    let mut node_b = start_loopback_node(process_runtime.clone(), make_b_toml()).await;
    let node_a_hy2 = node_a.first_listener("quic-hy2");
    let node_b_hy2 = node_b.first_listener("quic-hy2");
    assert_eq!(node_b_hy2.host_str(), Some("[::1]"));

    node_a.instance.add_connector(seed_url.clone()).unwrap();
    node_b.instance.add_connector(seed_url.clone()).unwrap();

    wait_direct_quic_hy2_conn(&node_a, node_b.peer_id(), Duration::from_secs(30)).await;
    wait_direct_quic_hy2_conn(&node_b, node_a.peer_id(), Duration::from_secs(30)).await;

    // Wait until BOTH NodeA and NodeB possess the other's dialable `?stealth=salamander` URL
    // regardless of which peer initiated the direct connection (R4-B2).
    let url_matches_endpoint = |candidate: &url::Url, target: &url::Url| -> bool {
        candidate.scheme() == target.scheme()
            && candidate.host_str() == target.host_str()
            && candidate.port() == target.port()
            && candidate
                .query_pairs()
                .any(|(k, v)| k == "stealth" && v == "salamander")
    };
    wait_for_condition_named(
        || async {
            let a_urls = node_a.instance.live_outbound_peer_urls();
            let b_urls = node_b.instance.live_outbound_peer_urls();
            a_urls.iter().any(|u| url_matches_endpoint(u, &node_b_hy2))
                && b_urls.iter().any(|u| url_matches_endpoint(u, &node_a_hy2))
        },
        Duration::from_secs(30),
        "both initiator and acceptor nodes cache dialable salamander peer URLs",
    )
    .await;

    // 2. Persist snapshots WHILE RUNNING (before any node shuts down) and verify dirty-check.
    persist_instance_bootstrap_peers(&node_a.instance, state_dir_a.path());
    persist_instance_bootstrap_peers(&node_b.instance, state_dir_b.path());

    let snap_a_path = bootstrap_peers_snapshot_path(state_dir_a.path(), "dr-node-a");
    let snap_b_path = bootstrap_peers_snapshot_path(state_dir_b.path(), "dr-node-b");
    assert!(snap_a_path.exists());
    assert!(snap_b_path.exists());

    let loaded_a = load_bootstrap_peers_snapshot(state_dir_a.path(), "dr-node-a");
    let loaded_b = load_bootstrap_peers_snapshot(state_dir_b.path(), "dr-node-b");
    assert!(
        loaded_a
            .iter()
            .any(|u| url_matches_endpoint(u, &node_b_hy2)),
        "NodeA snapshot must contain NodeB's [::1] salamander URL: {loaded_a:?}"
    );
    assert!(
        loaded_b
            .iter()
            .any(|u| url_matches_endpoint(u, &node_a_hy2)),
        "NodeB snapshot must contain NodeA's salamander URL: {loaded_b:?}"
    );
    assert!(
        save_bootstrap_peers_snapshot(
            state_dir_a.path(),
            "dr-node-a",
            &node_a.instance.live_outbound_peer_urls(),
        )
        .unwrap()
        .is_none(),
        "unchanged live URL set must skip redundant disk writes"
    );

    // 3. Stop Seed permanently, then drop NodeA and restart NodeA with `-p` pointing ONLY to dead Seed.
    seed.stop().await;
    node_a.stop().await;

    let mut node_a_restarted = start_loopback_node(process_runtime.clone(), make_a_toml()).await;
    let node_a_restarted_hy2 = node_a_restarted.first_listener("quic-hy2");
    node_a_restarted
        .instance
        .add_connector(seed_url.clone())
        .unwrap();
    let restored_a =
        restore_instance_bootstrap_peers(&node_a_restarted.instance, state_dir_a.path());
    assert!(restored_a >= 1);

    wait_direct_quic_hy2_conn(&node_a_restarted, node_b.peer_id(), Duration::from_secs(30)).await;
    assert_overlay_udp_exchange(
        &node_a_restarted,
        &mut node_b,
        "10.144.51.2",
        "10.144.51.3",
        b"dr-recover-node-a-over-v6",
    )
    .await;

    // 4. Refresh NodeB's snapshot while running, then drop & restart NodeB with `-p` pointing ONLY to dead Seed.
    wait_for_condition_named(
        || async {
            node_b
                .instance
                .live_outbound_peer_urls()
                .iter()
                .any(|u| url_matches_endpoint(u, &node_a_restarted_hy2))
        },
        Duration::from_secs(30),
        "NodeB caches restarted NodeA salamander listener URL",
    )
    .await;
    persist_instance_bootstrap_peers(&node_b.instance, state_dir_b.path());
    node_b.stop().await;

    let node_b_restarted = start_loopback_node(process_runtime, make_b_toml()).await;
    node_b_restarted.instance.add_connector(seed_url).unwrap();
    let restored_b =
        restore_instance_bootstrap_peers(&node_b_restarted.instance, state_dir_b.path());
    assert!(restored_b >= 1);

    wait_direct_quic_hy2_conn(
        &node_b_restarted,
        node_a_restarted.peer_id(),
        Duration::from_secs(30),
    )
    .await;
    assert_overlay_udp_exchange(
        &node_b_restarted,
        &mut node_a_restarted,
        "10.144.51.3",
        "10.144.51.2",
        b"dr-recover-node-b",
    )
    .await;

    node_b_restarted.stop().await;
    node_a_restarted.stop().await;
}

#[cfg(feature = "quic")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bootstrap_snapshot_restore_respects_stealth_first_filter() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::net::TcpListener;

    use crate::instance::host::{
        bootstrap_peers_snapshot_path, restore_instance_bootstrap_peers,
        save_bootstrap_peers_snapshot,
    };

    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();
    let state_dir = tempfile::tempdir().unwrap();

    let tcp_sink = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp_port = tcp_sink.local_addr().unwrap().port();
    let tcp_dial_attempts = Arc::new(AtomicUsize::new(0));
    let tcp_attempts_clone = tcp_dial_attempts.clone();
    let tcp_accept_task = tokio::spawn(async move {
        loop {
            let Ok((_stream, _)) = tcp_sink.accept().await else {
                break;
            };
            tcp_attempts_clone.fetch_add(1, Ordering::SeqCst);
        }
    });

    let mut node_b = start_loopback_node(
        process_runtime.clone(),
        build_loopback_toml(
            "filter-target-b",
            "dr-filter-mesh",
            "dr-filter-secret",
            "10.144.52.2/24",
            vec!["quic-hy2://127.0.0.1:0".parse().unwrap()],
            |flags| {
                flags.stealth_mode = "salamander".to_owned();
            },
        ),
    )
    .await;
    let hy2_url = node_b.first_listener("quic-hy2");
    assert!(
        hy2_url
            .query_pairs()
            .any(|(k, v)| k == "stealth" && v == "salamander")
    );

    let tcp_url: url::Url = format!("tcp://127.0.0.1:{tcp_port}").parse().unwrap();
    let seeded = vec![tcp_url, hy2_url];
    let snapshot_path = save_bootstrap_peers_snapshot(state_dir.path(), "restore-stealth", &seeded)
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot_path,
        bootstrap_peers_snapshot_path(state_dir.path(), "restore-stealth")
    );
    let raw_before = std::fs::read_to_string(&snapshot_path).unwrap();

    // Start NodeA under explicit StealthFirst (`stealth-first`) with no manual `-p` connectors.
    let node_a = start_loopback_node(
        process_runtime,
        build_loopback_toml(
            "restore-stealth",
            "dr-filter-mesh",
            "dr-filter-secret",
            "10.144.52.1/24",
            Vec::new(),
            |flags| {
                flags.transport_priority = "stealth-first".to_owned();
                flags.stealth_mode = "salamander".to_owned();
            },
        ),
    )
    .await;
    restore_instance_bootstrap_peers(&node_a.instance, state_dir.path());

    wait_direct_quic_hy2_conn(&node_a, node_b.peer_id(), Duration::from_secs(15)).await;
    assert_overlay_udp_exchange(
        &node_a,
        &mut node_b,
        "10.144.52.1",
        "10.144.52.2",
        b"stealth-restore-filtered-ok",
    )
    .await;

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        tcp_dial_attempts.load(Ordering::SeqCst),
        0,
        "StealthFirst restore must NOT dial persisted tcp:// entries"
    );
    assert_eq!(
        std::fs::read_to_string(&snapshot_path).unwrap(),
        raw_before,
        "restore filter must preserve on-disk snapshot JSON unmodified"
    );

    tcp_accept_task.abort();
    node_b.stop().await;
    node_a.stop().await;
}

#[cfg(feature = "tls-stealth")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dual_node_tls_stealth_only_mesh_with_1x_aead_and_http_decoys() {
    use rustls::pki_types::ServerName;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio_rustls::TlsConnector;

    use crate::tunnel::{
        stealth_tls::build_tls13_client_config,
        tls_stealth::{ALPN_H2, ALPN_HTTP11, AUTH_MAGIC, DECOY_404_BODY},
    };

    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();

    let mut node_a = start_loopback_node(
        process_runtime.clone(),
        build_loopback_toml(
            "tls-stealth-a",
            "tls-stealth-mesh",
            "tls-stealth-secret",
            "10.144.61.1/24",
            vec!["tls-stealth://127.0.0.1:0".parse().unwrap()],
            |flags| {
                flags.transport_priority = "tls-stealth".to_owned();
            },
        ),
    )
    .await;

    let mut node_b = start_loopback_node(
        process_runtime,
        build_loopback_toml(
            "tls-stealth-b",
            "tls-stealth-mesh",
            "tls-stealth-secret",
            "10.144.61.2/24",
            vec!["tls-stealth://127.0.0.1:0".parse().unwrap()],
            |flags| {
                flags.transport_priority = "tls-stealth".to_owned();
            },
        ),
    )
    .await;

    let tls_url = node_b.first_listener("tls-stealth");
    let tls_addr: SocketAddr = format!("127.0.0.1:{}", tls_url.port().unwrap())
        .parse()
        .unwrap();

    node_a.instance.add_connector(tls_url).unwrap();
    wait_direct_conn_of_scheme(
        &node_a,
        node_b.peer_id(),
        "tls-stealth",
        Duration::from_secs(15),
    )
    .await;
    wait_direct_conn_of_scheme(
        &node_b,
        node_a.peer_id(),
        "tls-stealth",
        Duration::from_secs(15),
    )
    .await;

    // Verify 1x AEAD (`et-tls-auth-v1`) is negotiated on both peers for tls-stealth.
    for (node, peer_id, label) in [
        (&node_a, node_b.peer_id(), "node_a"),
        (&node_b, node_a.peer_id(), "node_b"),
    ] {
        let snaps = node.instance.peer_snapshots().await;
        let snap = snaps
            .iter()
            .find(|p| p.peer_id == peer_id)
            .expect("peer snapshot missing");
        assert!(
            snap.conns.iter().any(|conn| {
                conn.tunnel
                    .as_ref()
                    .is_some_and(|t| t.tunnel_type == "tls-stealth")
                    && conn.features.iter().any(|f| f == "et-tls-auth-v1")
            }),
            "{label} must negotiate et-tls-auth-v1 on tls-stealth: {:?}",
            snap.conns
        );
    }

    assert_overlay_udp_exchange(
        &node_a,
        &mut node_b,
        "10.144.61.1",
        "10.144.61.2",
        b"tls-stealth-a-to-b",
    )
    .await;
    assert_overlay_udp_exchange(
        &node_b,
        &mut node_a,
        "10.144.61.2",
        "10.144.61.1",
        b"tls-stealth-b-to-a",
    )
    .await;

    let sni = ServerName::try_from(derive_auto_sni("tls-stealth-mesh", None)).unwrap();

    // Live HTTP/1.1 active probe against node_b's tls-stealth listener.
    {
        let tcp = tokio::net::TcpStream::connect(tls_addr).await.unwrap();
        let connector = TlsConnector::from(Arc::new(
            build_tls13_client_config(vec![ALPN_HTTP11.to_vec()]).unwrap(),
        ));
        let mut tls = connector.connect(sni.clone(), tcp).await.unwrap();
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(ALPN_HTTP11));
        tls.write_all(b"GET / HTTP/1.1\r\nHost: edge.example.com\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        tls.flush().await.unwrap();

        let mut resp = Vec::new();
        tls.read_to_end(&mut resp).await.unwrap();
        assert!(resp.starts_with(b"HTTP/1.1 404 Not Found\r\n"));
        assert!(
            resp.windows(6).any(|w| w.eq_ignore_ascii_case(b"date: ")),
            "HTTP/1.1 decoy must include RFC 9110 Date header: {:?}",
            String::from_utf8_lossy(&resp)
        );
        assert!(resp.ends_with(DECOY_404_BODY));
        assert!(
            !resp.windows(4).any(|w| {
                w == AUTH_MAGIC
                    || w == b"ETQ1"
                    || w == 0xd1e1_a5e1u32.to_be_bytes()
                    || w == 0xd1e1_a5e1u32.to_le_bytes()
            }),
            "HTTP/1.1 decoy leaked EasyTier bytes"
        );
    }

    // Live HTTP/2 active probe against node_b's tls-stealth listener.
    {
        let tcp = tokio::net::TcpStream::connect(tls_addr).await.unwrap();
        let connector = TlsConnector::from(Arc::new(
            build_tls13_client_config(vec![ALPN_H2.to_vec()]).unwrap(),
        ));
        let mut tls = connector.connect(sni, tcp).await.unwrap();
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(ALPN_H2));

        let mut probe = Vec::from(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".as_slice());
        // Empty SETTINGS frame
        probe.extend_from_slice(&[0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00]);
        // HEADERS frame on stream 1 (`:method: GET`, `:path: /`, `:scheme: https`)
        probe.extend_from_slice(&[
            0x00, 0x00, 0x03, 0x01, 0x05, 0x00, 0x00, 0x00, 0x01, 0x82, 0x84, 0x87,
        ]);
        tls.write_all(&probe).await.unwrap();
        tls.flush().await.unwrap();

        let mut resp = Vec::new();
        tls.read_to_end(&mut resp).await.unwrap();
        assert!(
            !resp.windows(4).any(|w| {
                w == AUTH_MAGIC
                    || w == b"ETQ1"
                    || w == 0xd1e1_a5e1u32.to_be_bytes()
                    || w == 0xd1e1_a5e1u32.to_le_bytes()
            }),
            "HTTP/2 decoy leaked EasyTier bytes"
        );

        let mut cursor = 0usize;
        let mut saw_settings_ack = false;
        let mut saw_headers_404 = false;
        let mut saw_data_404 = false;
        let mut saw_goaway = false;
        while cursor + 9 <= resp.len() {
            let h = &resp[cursor..cursor + 9];
            let len = ((h[0] as usize) << 16) | ((h[1] as usize) << 8) | (h[2] as usize);
            let ftype = h[3];
            let flags = h[4];
            let sid = u32::from_be_bytes([h[5] & 0x7f, h[6], h[7], h[8]]);
            cursor += 9;
            assert!(cursor + len <= resp.len());
            let payload = &resp[cursor..cursor + len];
            cursor += len;
            match ftype {
                0x04 if (flags & 0x01) == 0x01 => saw_settings_ack = true,
                0x01 if sid == 1 && payload.first() == Some(&0x8d) => saw_headers_404 = true,
                0x00 if sid == 1 && payload == DECOY_404_BODY => saw_data_404 = true,
                0x07 if sid == 0 && payload.len() == 8 => saw_goaway = true,
                _ => {}
            }
        }
        assert_eq!(cursor, resp.len());
        assert!(saw_settings_ack && saw_headers_404 && saw_data_404 && saw_goaway);
    }

    node_b.stop().await;
    node_a.stop().await;
}

#[cfg(all(feature = "tls-stealth", feature = "smoltcp"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dual_node_tls_stealth_l4_mux_port_forward_chunked_transfer() {
    use easytier_core::config::toml::PortForwardConfig;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpListener,
    };

    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();

    let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo_listener.local_addr().unwrap().port();
    let echo_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = echo_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 || stream.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let pf_probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pf_port = pf_probe.local_addr().unwrap().port();
    drop(pf_probe);

    let make_no_tun_node = |name: &str,
                            ipv4: &str,
                            listeners: Vec<url::Url>,
                            port_forwards: Vec<PortForwardConfig>| {
        let cfg = build_loopback_toml(
            name,
            "tls-stealth-l4mux-mesh",
            "tls-stealth-l4mux-secret",
            ipv4,
            listeners,
            |flags| {
                flags.no_tun = true;
                flags.use_smoltcp = true;
                flags.transport_priority = "tls-stealth".to_owned();
            },
        );
        cfg.set_port_forwards(port_forwards);
        cfg
    };

    let start_l4_node = |cfg: TomlConfig| {
        let process_runtime = process_runtime.clone();
        async move {
            let global_ctx = Arc::new(GlobalCtx::new(cfg.clone()));
            let (packet_tx, _packet_rx) = mpsc::channel(64);
            let mut adapters =
                runtime_core_host_adapters(global_ctx, process_runtime, Arc::new(packet_tx));
            adapters.config.l4_mux_enabled = true;
            adapters.proxy_cidr_monitor_enabled = false;
            let instance = NativeCoreInstance::from_toml(cfg, adapters).unwrap();
            instance.start().await.unwrap();
            instance
        }
    };

    let node_a = start_l4_node(make_no_tun_node(
        "tls-l4-a",
        "198.18.70.1/24",
        Vec::new(),
        vec![PortForwardConfig {
            bind_addr: format!("127.0.0.1:{pf_port}").parse().unwrap(),
            dst_addr: format!("198.18.70.2:{echo_port}").parse().unwrap(),
            proto: "tcp".to_owned(),
        }],
    ))
    .await;
    let node_b = start_l4_node(make_no_tun_node(
        "tls-l4-b",
        "198.18.70.2/24",
        vec!["tls-stealth://127.0.0.1:0".parse().unwrap()],
        Vec::new(),
    ))
    .await;

    let tls_b = node_b
        .running_listeners()
        .into_iter()
        .find(|u| u.scheme() == "tls-stealth")
        .unwrap();
    node_a.add_connector(tls_b).unwrap();

    let peer_b = node_b.peer_id();
    wait_for_condition_named(
        || async {
            let direct_tls = node_a.peer_snapshots().await.into_iter().any(|p| {
                p.peer_id == peer_b
                    && p.conns.iter().any(|c| {
                        c.tunnel
                            .as_ref()
                            .is_some_and(|t| t.tunnel_type == "tls-stealth")
                    })
            });
            let l4_route = node_a.route_snapshots().await.into_iter().any(|r| {
                r.peer_id == peer_b
                    && r.cost == 1
                    && r.feature_flag.as_ref().is_some_and(|f| f.l4_mux)
            });
            direct_tls && l4_route
        },
        Duration::from_secs(15),
        "tls-stealth L4Mux route",
    )
    .await;

    // Transfer 40 KiB (> 2 * L4_MUX_MAX_DATA_CHUNK = 16_256B) to exercise single-record chunking.
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", pf_port))
        .await
        .unwrap();
    let payload: Vec<u8> = (0..40_960usize).map(|i| (i % 251) as u8).collect();
    stream.write_all(&payload).await.unwrap();
    let mut echoed = vec![0u8; payload.len()];
    stream.read_exact(&mut echoed).await.unwrap();
    assert_eq!(echoed, payload);
    assert!(node_a.l4_mux_metrics().streams_opened >= 1);

    drop(stream);
    echo_task.abort();
    node_b.stop().await;
    node_a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stealth_fallback_posture_listeners_and_zero_hazard_warning() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct WarnCounter(Arc<AtomicUsize>);
    impl tracing::Subscriber for WarnCounter {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::WARN {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    crate::utils::init_crypto_provider();
    let fallback_priority = TransportPriority::parse("stealth-fallback").unwrap();
    let port_expanded =
        try_expand_default_listeners("127.0.0.1:21010".parse().unwrap(), &fallback_priority)
            .unwrap();
    assert_eq!(
        port_expanded,
        expected_stealth_fallback_listeners("127.0.0.1", 21010),
        "stealth-fallback must expand exact 4 clean listeners: {port_expanded:?}"
    );

    let warns = Arc::new(AtomicUsize::new(0));
    let dispatch = tracing::Dispatch::new(WarnCounter(warns.clone()));
    let mut flags = crate::proto::common::Flags {
        transport_priority: "stealth-fallback".to_owned(),
        ..Default::default()
    };
    let parsed_urls: Vec<url::Url> = port_expanded.iter().map(|s| s.parse().unwrap()).collect();
    for quiet_priority in ["stealth-fallback", "auto", ""] {
        flags.transport_priority = quiet_priority.to_owned();
        tracing::dispatcher::with_default(&dispatch, || {
            easytier_core::config::warn_stealth_posture_hazards(
                &flags,
                &parsed_urls,
                Some("secret"),
            );
        });
        assert_eq!(
            warns.load(Ordering::Relaxed),
            0,
            "priority '{quiet_priority}' must emit zero hazard warnings for :11010/:21010 listeners"
        );
    }
    flags.transport_priority = "stealth-first".to_owned();
    tracing::dispatcher::with_default(&dispatch, || {
        easytier_core::config::warn_stealth_posture_hazards(&flags, &parsed_urls, Some("secret"));
    });
    assert!(
        warns.load(Ordering::Relaxed) >= 1,
        "stealth-first must warn on unmasked :21010 listeners"
    );

    let process_runtime = CoreProcessRuntime::new();
    let live_listeners: Vec<url::Url> =
        try_expand_default_listeners("127.0.0.1:0".parse().unwrap(), &fallback_priority)
            .unwrap()
            .into_iter()
            .map(|s| s.parse().unwrap())
            .collect();
    let node = start_loopback_node(
        process_runtime,
        build_loopback_toml(
            "fallback-node",
            "fallback-mesh",
            "fallback-secret",
            "10.144.62.1/24",
            live_listeners,
            |flags| {
                flags.transport_priority = "stealth-fallback".to_owned();
            },
        ),
    )
    .await;

    let running = node.network_listeners();
    assert!(running.iter().any(|u| u.scheme() == "tcp"));
    assert!(running.iter().any(|u| u.scheme() == "udp"));
    #[cfg(feature = "quic")]
    assert!(running.iter().any(|u| u.scheme() == "quic-hy2"));
    #[cfg(feature = "tls-stealth")]
    assert!(running.iter().any(|u| u.scheme() == "tls-stealth"));

    node.stop().await;
}

#[cfg(all(feature = "quic", feature = "tls-stealth"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn happy_eyeballs_connects_tls_stealth_when_quic_hy2_udp_blackholed_e2e() {
    use async_trait::async_trait;
    use easytier_core::{
        listener::{
            ExternalListenerFactory, ExternalListenerRequest, transport::AcceptedTransport,
        },
        socket::SocketListener,
    };

    use crate::{
        instance::listeners::RuntimeExternalListenerFactory, socket::tcp::RuntimeTcpSocket,
    };

    #[derive(Debug)]
    struct BlackholeUdpListener {
        url: url::Url,
        socket: Option<UdpSocket>,
    }

    #[async_trait]
    impl SocketListener for BlackholeUdpListener {
        type Accepted = AcceptedTransport<RuntimeTcpSocket>;

        async fn listen(&mut self) -> anyhow::Result<()> {
            let sock = UdpSocket::bind("127.0.0.1:0").await?;
            let port = sock.local_addr()?.port();
            self.url.set_port(Some(port)).ok();
            self.socket = Some(sock);
            Ok(())
        }

        async fn accept(&mut self) -> anyhow::Result<Self::Accepted> {
            std::future::pending().await
        }

        fn local_url(&self) -> url::Url {
            self.url.clone()
        }
    }

    struct BlackholeQuicHy2Factory {
        inner: RuntimeExternalListenerFactory,
    }

    impl ExternalListenerFactory<AcceptedTransport<RuntimeTcpSocket>> for BlackholeQuicHy2Factory {
        fn supports_scheme(&self, scheme: &str) -> bool {
            self.inner.supports_scheme(scheme)
        }

        fn create(
            &self,
            request: ExternalListenerRequest,
        ) -> Box<dyn SocketListener<Accepted = AcceptedTransport<RuntimeTcpSocket>>> {
            if request.url.scheme() == "quic-hy2" {
                return Box::new(BlackholeUdpListener {
                    url: request.url,
                    socket: None,
                });
            }
            self.inner.create(request)
        }
    }

    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();

    for priority in ["stealth-first", "auto", "stealth-fallback"] {
        let hub = start_loopback_node(
            process_runtime.clone(),
            build_loopback_toml(
                "he-hub",
                "he-mesh",
                "he-secret",
                "10.144.63.1/24",
                Vec::new(),
                |flags| {
                    flags.transport_priority = priority.to_owned();
                },
            ),
        )
        .await;

        let mut target_listeners = vec![
            "quic-hy2://127.0.0.1:0".parse().unwrap(),
            "tls-stealth://127.0.0.1:0".parse().unwrap(),
        ];
        if priority != "stealth-first" {
            target_listeners.push("tcp://127.0.0.1:0".parse().unwrap());
        }

        let target_toml = build_loopback_toml(
            "he-target",
            "he-mesh",
            "he-secret",
            "10.144.63.2/24",
            target_listeners,
            |flags| {
                flags.transport_priority = priority.to_owned();
            },
        );
        let target_ctx = Arc::new(GlobalCtx::new(target_toml));
        let (target_pkt_tx, target_pkt_rx) = mpsc::channel(64);
        let mut target_adapters = runtime_core_host_adapters(
            target_ctx.clone(),
            process_runtime.clone(),
            Arc::new(target_pkt_tx),
        );
        target_adapters.proxy_cidr_monitor_enabled = false;
        target_adapters.external_listener_factory = Some(Arc::new(BlackholeQuicHy2Factory {
            inner: RuntimeExternalListenerFactory::new(target_ctx.clone()),
        }));
        let mut target_core_cfg = test_core_instance_config(&target_ctx);
        target_core_cfg.connectivity.startup_plan.gateway = false;
        target_core_cfg.connectivity.stun.udp_servers.clear();
        target_core_cfg.connectivity.stun.tcp_servers.clear();
        target_core_cfg.connectivity.stun.udp_v6_servers.clear();
        target_core_cfg.connectivity.direct.testing = true;
        let target_inst = NativeCoreInstance::new(target_core_cfg, target_adapters).unwrap();
        target_inst.start().await.unwrap();
        let mut target = LoopbackCoreNode {
            instance: target_inst,
            packet_rx: target_pkt_rx,
        };

        let client = start_loopback_node(
            process_runtime.clone(),
            build_loopback_toml(
                "he-client",
                "he-mesh",
                "he-secret",
                "10.144.63.3/24",
                Vec::new(),
                |flags| {
                    flags.transport_priority = priority.to_owned();
                },
            ),
        )
        .await;

        target.instance.add_connector(hub.ring_url()).unwrap();
        client.instance.add_connector(hub.ring_url()).unwrap();

        wait_direct_conn_of_scheme(
            &client,
            target.peer_id(),
            "tls-stealth",
            Duration::from_secs(15),
        )
        .await;

        // Even under stealth-fallback, Happy-Eyeballs connects tls-stealth without falling back to tcp://.
        let target_snap = client
            .instance
            .peer_snapshots()
            .await
            .into_iter()
            .find(|p| p.peer_id == target.peer_id())
            .unwrap();
        assert!(
            target_snap.conns.iter().any(|c| {
                c.tunnel
                    .as_ref()
                    .is_some_and(|t| t.tunnel_type == "tls-stealth")
            }),
            "priority '{priority}' must connect via tls-stealth: {:?}",
            target_snap.conns
        );
        if priority == "stealth-first" {
            assert!(
                target_snap.conns.iter().all(|c| {
                    c.tunnel
                        .as_ref()
                        .is_some_and(|t| t.tunnel_type == "tls-stealth")
                }),
                "priority 'stealth-first' must only connect via tls-stealth: {:?}",
                target_snap.conns
            );
        } else {
            assert!(
                !target_snap
                    .conns
                    .iter()
                    .any(|c| c.tunnel.as_ref().is_some_and(|t| t.tunnel_type == "tcp")),
                "priority '{priority}' must NOT fall back to tcp:// when tls-stealth succeeds: {:?}",
                target_snap.conns
            );
        }

        assert_overlay_udp_exchange(
            &client,
            &mut target,
            "10.144.63.3",
            "10.144.63.2",
            b"happy-eyeballs-udp-blackhole-ok",
        )
        .await;

        client.stop().await;
        target.stop().await;
        hub.stop().await;
    }
}

#[cfg(all(feature = "quic", feature = "tls-stealth"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_auto_falls_back_to_11010_when_both_11014_udp_and_tcp_blackholed_e2e() {
    use async_trait::async_trait;
    use easytier_core::{
        connectivity::protocol::{
            ServerProtocolAdmission, ServerProtocolUpgrade, ServerProtocolUpgrader,
        },
        listener::{
            ExternalListenerFactory, ExternalListenerRequest, transport::AcceptedTransport,
        },
        socket::{SocketListener, udp::UdpSession},
    };

    use crate::{
        instance::listeners::RuntimeExternalListenerFactory, socket::tcp::RuntimeTcpSocket,
        tunnel::protocol::runtime_server_protocol_upgrader,
    };

    #[derive(Debug)]
    struct BlackholeUdpListener {
        url: url::Url,
        socket: Option<UdpSocket>,
    }

    #[async_trait]
    impl SocketListener for BlackholeUdpListener {
        type Accepted = AcceptedTransport<RuntimeTcpSocket>;

        async fn listen(&mut self) -> anyhow::Result<()> {
            let sock = UdpSocket::bind("127.0.0.1:0").await?;
            let port = sock.local_addr()?.port();
            self.url.set_port(Some(port)).ok();
            self.socket = Some(sock);
            Ok(())
        }

        async fn accept(&mut self) -> anyhow::Result<Self::Accepted> {
            std::future::pending().await
        }

        fn local_url(&self) -> url::Url {
            self.url.clone()
        }
    }

    struct BlackholeQuicHy2Factory {
        inner: RuntimeExternalListenerFactory,
    }

    impl ExternalListenerFactory<AcceptedTransport<RuntimeTcpSocket>> for BlackholeQuicHy2Factory {
        fn supports_scheme(&self, scheme: &str) -> bool {
            self.inner.supports_scheme(scheme)
        }

        fn create(
            &self,
            request: ExternalListenerRequest,
        ) -> Box<dyn SocketListener<Accepted = AcceptedTransport<RuntimeTcpSocket>>> {
            if request.url.scheme() == "quic-hy2" {
                return Box::new(BlackholeUdpListener {
                    url: request.url,
                    socket: None,
                });
            }
            self.inner.create(request)
        }
    }

    struct BlackholeTlsStealthServerUpgrader {
        inner: Arc<dyn ServerProtocolUpgrader<RuntimeTcpSocket>>,
    }

    #[async_trait]
    impl ServerProtocolUpgrader<RuntimeTcpSocket> for BlackholeTlsStealthServerUpgrader {
        fn supports_scheme(&self, scheme: &str) -> bool {
            self.inner.supports_scheme(scheme)
        }

        fn max_pending_tcp_upgrades(&self, scheme: &str) -> Option<std::num::NonZeroUsize> {
            self.inner.max_pending_tcp_upgrades(scheme)
        }

        async fn upgrade_tcp(
            &self,
            socket: RuntimeTcpSocket,
            local_url: url::Url,
        ) -> anyhow::Result<ServerProtocolUpgrade> {
            if local_url.scheme() == "tls-stealth" {
                let _hold_blackhole = socket;
                tokio::time::sleep(Duration::from_secs(30)).await;
                anyhow::bail!("simulated stateful-firewall DPI blackhole on :11014 tls-stealth")
            }
            self.inner.upgrade_tcp(socket, local_url).await
        }

        async fn upgrade_udp(
            &self,
            session: UdpSession,
            local_url: url::Url,
            admission: Option<ServerProtocolAdmission>,
        ) -> anyhow::Result<ServerProtocolUpgrade> {
            self.inner.upgrade_udp(session, local_url, admission).await
        }

        async fn upgrade_byte_stream(
            &self,
            socket: RuntimeTcpSocket,
            local_url: url::Url,
            remote_url: Option<url::Url>,
        ) -> anyhow::Result<ServerProtocolUpgrade> {
            self.inner
                .upgrade_byte_stream(socket, local_url, remote_url)
                .await
        }
    }

    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();

    let hub = start_loopback_node(
        process_runtime.clone(),
        build_loopback_toml(
            "bh-both-hub",
            "bh-both-mesh",
            "bh-both-secret",
            "10.144.64.1/24",
            Vec::new(),
            |_| {},
        ),
    )
    .await;

    let target_listeners: Vec<url::Url> =
        try_expand_default_listeners("127.0.0.1:0".parse().unwrap(), &TransportPriority::auto())
            .unwrap()
            .into_iter()
            .map(|s| s.parse().unwrap())
            .collect();
    assert_eq!(target_listeners.len(), 4);

    let target_toml = build_loopback_toml(
        "bh-both-target",
        "bh-both-mesh",
        "bh-both-secret",
        "10.144.64.2/24",
        target_listeners,
        |_| {},
    );
    let target_ctx = Arc::new(GlobalCtx::new(target_toml));
    let (target_pkt_tx, target_pkt_rx) = mpsc::channel(64);
    let mut target_adapters = runtime_core_host_adapters(
        target_ctx.clone(),
        process_runtime.clone(),
        Arc::new(target_pkt_tx),
    );
    target_adapters.proxy_cidr_monitor_enabled = false;
    target_adapters.external_listener_factory = Some(Arc::new(BlackholeQuicHy2Factory {
        inner: RuntimeExternalListenerFactory::new(target_ctx.clone()),
    }));
    target_adapters.server_protocol = Some(Arc::new(BlackholeTlsStealthServerUpgrader {
        inner: runtime_server_protocol_upgrader(target_ctx.clone()),
    }));
    let mut target_core_cfg = test_core_instance_config(&target_ctx);
    target_core_cfg.connectivity.startup_plan.gateway = false;
    target_core_cfg.connectivity.stun.udp_servers.clear();
    target_core_cfg.connectivity.stun.tcp_servers.clear();
    target_core_cfg.connectivity.stun.udp_v6_servers.clear();
    target_core_cfg.connectivity.direct.testing = true;
    let target_inst = NativeCoreInstance::new(target_core_cfg, target_adapters).unwrap();
    target_inst.start().await.unwrap();
    let mut target = LoopbackCoreNode {
        instance: target_inst,
        packet_rx: target_pkt_rx,
    };

    // 1. Default omitted `--transport-priority` (`""` = `auto` = `StealthFallback`) tries `:11014`
    //    `quic-hy2` + `tls-stealth` first, hits the dual blackhole, and automatically falls back
    //    to `:11010` (`tcp` / `udp`) for direct cost-1 connectivity.
    let auto_client = start_loopback_node(
        process_runtime.clone(),
        build_loopback_toml(
            "bh-both-auto-client",
            "bh-both-mesh",
            "bh-both-secret",
            "10.144.64.3/24",
            Vec::new(),
            |_| {},
        ),
    )
    .await;

    // 2. Explicit `--transport-priority stealth-first` refuses unmasked `:11010` fallback and stays relayed.
    let stealth_first_client = start_loopback_node(
        process_runtime,
        build_loopback_toml(
            "bh-both-strict-client",
            "bh-both-mesh",
            "bh-both-secret",
            "10.144.64.4/24",
            Vec::new(),
            |flags| {
                flags.transport_priority = "stealth-first".to_owned();
            },
        ),
    )
    .await;

    let target_peer = target.peer_id();
    target.instance.add_connector(hub.ring_url()).unwrap();
    auto_client.instance.add_connector(hub.ring_url()).unwrap();
    stealth_first_client
        .instance
        .add_connector(hub.ring_url())
        .unwrap();

    wait_for_condition_named(
        || async {
            let direct_fallback_conn = auto_client
                .instance
                .peer_snapshots()
                .await
                .into_iter()
                .any(|p| {
                    p.peer_id == target_peer
                        && p.conns.iter().any(|c| {
                            c.tunnel
                                .as_ref()
                                .is_some_and(|t| matches!(t.tunnel_type.as_str(), "tcp" | "udp"))
                        })
                });
            let cost_1 = auto_client
                .instance
                .route_snapshots()
                .await
                .into_iter()
                .any(|r| r.peer_id == target_peer && r.cost == 1);
            direct_fallback_conn && cost_1
        },
        Duration::from_secs(20),
        "default auto client falls back to :11010 tcp/udp when both :11014 UDP and TCP are blackholed",
    )
    .await;

    assert_overlay_udp_exchange(
        &auto_client,
        &mut target,
        "10.144.64.3",
        "10.144.64.2",
        b"dual-11014-blackhole-fallback-11010-ok",
    )
    .await;

    assert!(
        !stealth_first_client
            .instance
            .connected_peers()
            .await
            .contains(&target_peer),
        "stealth-first client must never fall back to unmasked :11010 tcp/udp"
    );
    let strict_cost = stealth_first_client
        .instance
        .route_snapshots()
        .await
        .into_iter()
        .find(|r| r.peer_id == target_peer)
        .map(|r| r.cost);
    assert_eq!(strict_cost, Some(2));

    stealth_first_client.stop().await;
    auto_client.stop().await;
    target.stop().await;
    hub.stop().await;
}

#[cfg(feature = "tls-stealth")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_stealth_fallback_addr_splices_unauthenticated_http_and_authenticates_1x_aead_e2e() {
    use rustls::pki_types::ServerName;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpListener,
    };
    use tokio_rustls::TlsConnector;

    use crate::tunnel::{
        stealth_tls::build_tls13_client_config,
        tls_stealth::{ALPN_H2, ALPN_HTTP11, AUTH_MAGIC},
    };

    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();

    let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    let origin_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = origin_listener.accept().await {
            tokio::spawn(async move {
                let mut req = [0u8; 1024];
                let n = stream.read(&mut req).await.unwrap_or(0);
                if n > 0 && req[..n].starts_with(b"GET /origin-check ") {
                    let body = b"real-fallback-origin-200-ok";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                    let _ = stream.shutdown().await;
                }
            });
        }
    });

    let node_a = start_loopback_node(
        process_runtime.clone(),
        build_loopback_toml(
            "fallback-e2e-a",
            "fallback-e2e-mesh",
            "fallback-e2e-secret",
            "10.144.65.1/24",
            Vec::new(),
            |flags| {
                flags.transport_priority = "tls-stealth".to_owned();
            },
        ),
    )
    .await;

    let mut node_b = start_loopback_node(
        process_runtime,
        build_loopback_toml(
            "fallback-e2e-b",
            "fallback-e2e-mesh",
            "fallback-e2e-secret",
            "10.144.65.2/24",
            vec!["tls-stealth://127.0.0.1:0".parse().unwrap()],
            |flags| {
                flags.transport_priority = "tls-stealth".to_owned();
                flags.stealth_fallback_addr = origin_addr.to_string();
            },
        ),
    )
    .await;

    let tls_url = node_b.first_listener("tls-stealth");
    let tls_addr: SocketAddr = format!("127.0.0.1:{}", tls_url.port().unwrap())
        .parse()
        .unwrap();

    // 1. Authenticated EasyTier peer connects on the shared port with 1x AEAD (`et-tls-auth-v1`).
    node_a.instance.add_connector(tls_url).unwrap();
    wait_direct_conn_of_scheme(
        &node_a,
        node_b.peer_id(),
        "tls-stealth",
        Duration::from_secs(15),
    )
    .await;
    let snaps = node_a.instance.peer_snapshots().await;
    let b_snap = snaps
        .iter()
        .find(|p| p.peer_id == node_b.peer_id())
        .expect("peer_b snapshot");
    assert!(
        b_snap
            .conns
            .iter()
            .any(|c| c.features.iter().any(|f| f == "et-tls-auth-v1")),
        "tls-stealth with --stealth-fallback-addr must preserve 1x AEAD et-tls-auth-v1"
    );
    assert_overlay_udp_exchange(
        &node_a,
        &mut node_b,
        "10.144.65.1",
        "10.144.65.2",
        b"fallback-addr-mesh-overlay-ok",
    )
    .await;

    // 2. Unauthenticated browser/scanner offering [h2, http/1.1] on the exact same port is
    //    transparently spliced to the real local HTTP backend and gets 200 OK.
    let sni = ServerName::try_from(derive_auto_sni("fallback-e2e-mesh", None)).unwrap();
    let tcp = tokio::net::TcpStream::connect(tls_addr).await.unwrap();
    let connector = TlsConnector::from(Arc::new(
        build_tls13_client_config(vec![ALPN_H2.to_vec(), ALPN_HTTP11.to_vec()]).unwrap(),
    ));
    let mut tls = connector.connect(sni, tcp).await.unwrap();
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(ALPN_HTTP11));
    tls.write_all(
        b"GET /origin-check HTTP/1.1\r\nHost: www.example.com\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    tls.flush().await.unwrap();

    let mut resp = Vec::new();
    tls.read_to_end(&mut resp).await.unwrap();
    assert!(
        resp.starts_with(b"HTTP/1.1 200 OK\r\n"),
        "expected transparent 200 OK from fallback origin, got {:?}",
        String::from_utf8_lossy(&resp)
    );
    assert!(resp.ends_with(b"real-fallback-origin-200-ok"));
    assert!(
        !resp.windows(4).any(|w| {
            w == AUTH_MAGIC
                || w == b"ETQ1"
                || w == 0xd1e1_a5e1u32.to_be_bytes()
                || w == 0xd1e1_a5e1u32.to_le_bytes()
        }),
        "fallback splice leaked EasyTier bytes"
    );

    origin_task.abort();
    node_b.stop().await;
    node_a.stop().await;
}
