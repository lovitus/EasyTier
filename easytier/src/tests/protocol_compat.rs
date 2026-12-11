use std::{sync::Arc, time::Duration};

use easytier_core::{
    config::{
        PeerId,
        toml::{ConfigLoader as _, TomlConfig},
    },
    host::packet::HostPacket,
    process_runtime::CoreProcessRuntime,
};
use smoltcp::wire::{IpAddress, IpProtocol, Ipv4Packet, UdpPacket};
use tokio::sync::mpsc;

use crate::{
    common::{config::NetworkIdentity, global_ctx::GlobalCtx},
    instance::{
        composition::{NativeCoreInstance, runtime_core_host_adapters},
        config::test_core_instance_config,
    },
    tunnel::common::tests::wait_for_condition_named,
};

struct CompatTestNode {
    instance: Arc<NativeCoreInstance>,
    packet_rx: mpsc::Receiver<Vec<u8>>,
}

impl CompatTestNode {
    fn peer_id(&self) -> PeerId {
        self.instance.peer_id()
    }

    fn ring_url(&self) -> url::Url {
        self.instance
            .running_listeners()
            .into_iter()
            .find(|u| u.scheme() == "ring")
            .expect("compat test node must have a running ring listener")
    }

    fn first_listener(&self, scheme: &str) -> url::Url {
        self.instance
            .running_listeners()
            .into_iter()
            .find(|u| u.scheme() == scheme)
            .unwrap_or_else(|| {
                panic!(
                    "expected running listener with scheme {scheme}, got {:?}",
                    self.instance.running_listeners()
                )
            })
    }

    async fn stop(self) {
        self.instance.stop().await;
    }
}

fn build_compat_toml(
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
    flags.no_tun = false;
    flags.use_smoltcp = false;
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

async fn start_compat_node(
    process_runtime: Arc<CoreProcessRuntime>,
    toml_config: TomlConfig,
) -> CompatTestNode {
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
        .expect("compat NativeCoreInstance should build cleanly");
    instance.start().await.unwrap();

    CompatTestNode {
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
        udp.set_src_port(42000);
        udp.set_dst_port(42001);
        udp.set_len(udp_len as u16);
        udp.payload_mut().copy_from_slice(payload);
        udp.fill_checksum(&IpAddress::Ipv4(src_ip), &IpAddress::Ipv4(dst_ip));
    }
    Ipv4Packet::new_unchecked(&mut pkt).fill_checksum();
    pkt
}

async fn assert_overlay_udp_roundtrip(
    sender: &CompatTestNode,
    receiver: &mut CompatTestNode,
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

async fn wait_direct_scheme_conn(
    node: &CompatTestNode,
    target_peer_id: PeerId,
    expected_scheme: &str,
    timeout: Duration,
) {
    wait_for_condition_named(
        || async {
            let has_conn = node
                .instance
                .peer_snapshots()
                .await
                .into_iter()
                .any(|peer| {
                    peer.peer_id == target_peer_id
                        && peer.conns.iter().any(|conn| {
                            conn.tunnel
                                .as_ref()
                                .is_some_and(|tunnel| tunnel.tunnel_type == expected_scheme)
                        })
                });
            let has_cost_1 = node
                .instance
                .route_snapshots()
                .await
                .into_iter()
                .any(|route| route.peer_id == target_peer_id && route.cost == 1);
            has_conn && has_cost_1
        },
        timeout,
        &format!("direct {expected_scheme} connection and cost-1 route"),
    )
    .await;
}

async fn run_scheme_roundtrip_smoke(
    scheme: &str,
    listener_url: Option<&str>,
    transport_priority: &str,
) {
    let process_runtime = CoreProcessRuntime::new();
    let listeners = listener_url
        .map(|raw| vec![raw.parse().unwrap()])
        .unwrap_or_default();
    let net_name = format!("compat-smoke-{scheme}");

    let mut server = start_compat_node(
        process_runtime.clone(),
        build_compat_toml(
            &format!("smoke-srv-{scheme}"),
            &net_name,
            "compat-smoke-secret",
            "10.144.60.1/24",
            listeners,
            |_, flags| {
                flags.transport_priority = transport_priority.to_owned();
                flags.disable_p2p = true;
            },
        ),
    )
    .await;

    let mut client = start_compat_node(
        process_runtime,
        build_compat_toml(
            &format!("smoke-cli-{scheme}"),
            &net_name,
            "compat-smoke-secret",
            "10.144.60.2/24",
            Vec::new(),
            |_, flags| {
                flags.transport_priority = transport_priority.to_owned();
                flags.disable_p2p = true;
            },
        ),
    )
    .await;

    let dial_url = if scheme == "ring" {
        server.ring_url()
    } else {
        server.first_listener(scheme)
    };
    client.instance.add_connector(dial_url).unwrap();

    wait_direct_scheme_conn(&client, server.peer_id(), scheme, Duration::from_secs(15)).await;
    wait_direct_scheme_conn(&server, client.peer_id(), scheme, Duration::from_secs(15)).await;

    assert_overlay_udp_roundtrip(
        &client,
        &mut server,
        "10.144.60.2",
        "10.144.60.1",
        format!("smoke-{scheme}-c2s").as_bytes(),
    )
    .await;
    assert_overlay_udp_roundtrip(
        &server,
        &mut client,
        "10.144.60.1",
        "10.144.60.2",
        format!("smoke-{scheme}-s2c").as_bytes(),
    )
    .await;

    client.stop().await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_upstream_schemes_smoke() {
    crate::utils::init_crypto_provider();

    run_scheme_roundtrip_smoke("tcp", Some("tcp://127.0.0.1:0"), "compatibility-first").await;
    run_scheme_roundtrip_smoke("udp", Some("udp://127.0.0.1:0"), "compatibility-first").await;
    run_scheme_roundtrip_smoke("ring", None, "compatibility-first").await;

    #[cfg(feature = "websocket")]
    {
        run_scheme_roundtrip_smoke("ws", Some("ws://127.0.0.1:0"), "compatibility-first").await;
        run_scheme_roundtrip_smoke("wss", Some("wss://127.0.0.1:0"), "compatibility-first").await;
    }

    #[cfg(feature = "wireguard")]
    run_scheme_roundtrip_smoke("wg", Some("wg://127.0.0.1:0"), "compatibility-first").await;

    #[cfg(feature = "quic")]
    {
        run_scheme_roundtrip_smoke("quic", Some("quic://127.0.0.1:0"), "compatibility-first").await;
        run_scheme_roundtrip_smoke("quic-hy2", Some("quic-hy2://127.0.0.1:0"), "auto").await;
    }

    #[cfg(feature = "tls-stealth")]
    {
        run_scheme_roundtrip_smoke("tls-stealth", Some("tls-stealth://127.0.0.1:0"), "auto").await;
        run_scheme_roundtrip_smoke(
            "tls-stealth",
            Some("tls-stealth://127.0.0.1:0"),
            "stealth-first",
        )
        .await;
    }
}

#[cfg(all(target_os = "linux", feature = "faketcp", feature = "quic"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn faketcp_ipv6_and_netns_listener_test() {
    use super::network::TestNetwork;
    use crate::common::netns::NetNS;

    if std::env::var_os("EASYTIER_LINUX_BPF_INTEGRATION").is_none() {
        eprintln!(
            "faketcp_ipv6_and_netns_listener_test: skipped (EASYTIER_LINUX_BPF_INTEGRATION not set)"
        );
        return;
    }
    assert_eq!(
        unsafe { nix::libc::geteuid() },
        0,
        "faketcp_ipv6_and_netns_listener_test: EASYTIER_LINUX_BPF_INTEGRATION requires root"
    );

    crate::utils::init_crypto_provider();

    let mut network = TestNetwork::new();
    network.create_namespace("ftcp_a", "10.1.2.1/24", "fd12::1/64");
    network.create_namespace("ftcp_b", "10.1.2.2/24", "fd12::2/64");
    network.create_bridge("br_ftcp");
    network.add_to_bridge("br_ftcp", "ftcp_a");
    network.add_to_bridge("br_ftcp", "ftcp_b");

    // Wait for kernel IPv6 DAD on veth interfaces so bind("[fd12::2]:0") never hits EADDRNOTAVAIL.
    for (ns, ip) in [("ftcp_a", "fd12::1"), ("ftcp_b", "fd12::2")] {
        let netns = NetNS::new(Some(network.namespace(ns).to_owned()));
        let addr: std::net::IpAddr = ip.parse().unwrap();
        wait_for_condition_named(
            || {
                let netns = netns.clone();
                async move { netns.run(|| std::net::TcpListener::bind((addr, 0)).is_ok()) }
            },
            Duration::from_secs(5),
            &format!("IPv6 DAD completion for {ip} in {ns}"),
        )
        .await;
    }

    let process_runtime = CoreProcessRuntime::new();

    // 1. IPv4 faketcp:// across isolated Linux NetNS (catches host-NetNS server stack leaks).
    {
        let mut server = start_compat_node(
            process_runtime.clone(),
            build_compat_toml(
                "ftcp-v4-srv",
                "faketcp-netns-v4",
                "faketcp-secret",
                "10.144.61.1/24",
                vec!["faketcp://10.1.2.2:0".parse().unwrap()],
                |cfg, flags| {
                    cfg.set_netns(Some(network.namespace("ftcp_b").to_owned()));
                    flags.transport_priority = "compatibility-first".to_owned();
                    flags.disable_p2p = true;
                },
            ),
        )
        .await;

        let mut client = start_compat_node(
            process_runtime.clone(),
            build_compat_toml(
                "ftcp-v4-cli",
                "faketcp-netns-v4",
                "faketcp-secret",
                "10.144.61.2/24",
                Vec::new(),
                |cfg, flags| {
                    cfg.set_netns(Some(network.namespace("ftcp_a").to_owned()));
                    flags.transport_priority = "compatibility-first".to_owned();
                    flags.disable_p2p = true;
                },
            ),
        )
        .await;

        let dial_url = server.first_listener("faketcp");
        client.instance.add_connector(dial_url).unwrap();

        wait_direct_scheme_conn(
            &client,
            server.peer_id(),
            "faketcp_linux_bpf",
            Duration::from_secs(15),
        )
        .await;
        wait_direct_scheme_conn(
            &server,
            client.peer_id(),
            "faketcp_linux_bpf",
            Duration::from_secs(15),
        )
        .await;

        assert_overlay_udp_roundtrip(
            &client,
            &mut server,
            "10.144.61.2",
            "10.144.61.1",
            b"faketcp-v4-netns-c2s",
        )
        .await;
        assert_overlay_udp_roundtrip(
            &server,
            &mut client,
            "10.144.61.1",
            "10.144.61.2",
            b"faketcp-v4-netns-s2c",
        )
        .await;

        client.stop().await;
        server.stop().await;
    }

    // 2. IPv6 faketcp:// across isolated Linux NetNS.
    {
        let mut server = start_compat_node(
            process_runtime.clone(),
            build_compat_toml(
                "ftcp-v6-srv",
                "faketcp-netns-v6",
                "faketcp-secret",
                "10.144.62.1/24",
                vec!["faketcp://[fd12::2]:0".parse().unwrap()],
                |cfg, flags| {
                    cfg.set_netns(Some(network.namespace("ftcp_b").to_owned()));
                    flags.enable_ipv6 = true;
                    flags.transport_priority = "compatibility-first".to_owned();
                    flags.disable_p2p = true;
                },
            ),
        )
        .await;

        let mut client = start_compat_node(
            process_runtime,
            build_compat_toml(
                "ftcp-v6-cli",
                "faketcp-netns-v6",
                "faketcp-secret",
                "10.144.62.2/24",
                Vec::new(),
                |cfg, flags| {
                    cfg.set_netns(Some(network.namespace("ftcp_a").to_owned()));
                    flags.enable_ipv6 = true;
                    flags.transport_priority = "compatibility-first".to_owned();
                    flags.disable_p2p = true;
                },
            ),
        )
        .await;

        let dial_url = server.first_listener("faketcp");
        client.instance.add_connector(dial_url).unwrap();

        wait_direct_scheme_conn(
            &client,
            server.peer_id(),
            "faketcp_linux_bpf",
            Duration::from_secs(15),
        )
        .await;
        wait_direct_scheme_conn(
            &server,
            client.peer_id(),
            "faketcp_linux_bpf",
            Duration::from_secs(15),
        )
        .await;

        assert_overlay_udp_roundtrip(
            &client,
            &mut server,
            "10.144.62.2",
            "10.144.62.1",
            b"faketcp-v6-netns-c2s",
        )
        .await;
        assert_overlay_udp_roundtrip(
            &server,
            &mut client,
            "10.144.62.1",
            "10.144.62.2",
            b"faketcp-v6-netns-s2c",
        )
        .await;

        client.stop().await;
        server.stop().await;
    }
}

#[cfg(all(feature = "quic", feature = "endpoint-discovery"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn srv_and_txt_discovery_respects_transport_priority() {
    use std::{collections::HashMap, net::IpAddr, sync::Mutex};

    use async_trait::async_trait;
    use easytier_core::{
        connectivity::stun::StunDnsRuntime,
        host::dns::{DnsQuery, DnsRecordResolver, DnsResolver, DnsSrvRecord},
        instance::CoreHostAdapters,
    };

    use crate::{
        common::stun::MockStunInfoCollector,
        instance::{
            config::runtime_core_host_config, host::native_instance_host,
            listeners::RuntimeExternalListenerFactory,
        },
        proto::common::NatType,
        tunnel::protocol::{runtime_client_protocol_upgrader, runtime_server_protocol_upgrader},
    };

    #[derive(Default)]
    struct MockDiscoveryDns {
        txt: Mutex<HashMap<String, String>>,
        srv: Mutex<HashMap<String, Vec<DnsSrvRecord>>>,
        queried_srv: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl DnsResolver for MockDiscoveryDns {
        async fn resolve(&self, query: DnsQuery) -> anyhow::Result<Vec<IpAddr>> {
            if let Ok(ip) = query.host.parse::<IpAddr>() {
                return Ok(vec![ip]);
            }
            anyhow::bail!("unexpected A/AAAA lookup in discovery test: {}", query.host)
        }
    }

    #[async_trait]
    impl DnsRecordResolver for MockDiscoveryDns {
        async fn resolve_txt(&self, query: DnsQuery) -> anyhow::Result<String> {
            self.txt
                .lock()
                .unwrap()
                .get(&query.host)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing TXT record for {}", query.host))
        }

        async fn resolve_srv(&self, query: DnsQuery) -> anyhow::Result<Vec<DnsSrvRecord>> {
            self.queried_srv.lock().unwrap().push(query.host.clone());
            self.srv
                .lock()
                .unwrap()
                .get(&query.host)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing SRV record for {}", query.host))
        }
    }

    async fn start_node_with_dns(
        process_runtime: Arc<CoreProcessRuntime>,
        toml_config: TomlConfig,
        dns: Arc<dyn StunDnsRuntime>,
    ) -> CompatTestNode {
        let global_ctx = Arc::new(GlobalCtx::new(toml_config));
        let (packet_tx, packet_rx) = mpsc::channel(64);
        let host = native_instance_host(global_ctx.clone());
        let mut adapters = CoreHostAdapters::new(host, dns, Arc::new(packet_tx), process_runtime);
        adapters.replace_stun_provider(Arc::new(MockStunInfoCollector {
            udp_nat_type: NatType::Unknown,
        }));
        adapters.config = runtime_core_host_config();
        adapters.events = global_ctx.clone();
        adapters.protocol = Some(runtime_client_protocol_upgrader(global_ctx.clone()));
        adapters.external_listener_factory = Some(Arc::new(RuntimeExternalListenerFactory::new(
            global_ctx.clone(),
        )));
        adapters.server_protocol = Some(runtime_server_protocol_upgrader(global_ctx.clone()));
        adapters.proxy_cidr_monitor_enabled = false;

        let mut core_cfg = test_core_instance_config(&global_ctx);
        core_cfg.connectivity.startup_plan.gateway = false;
        core_cfg.connectivity.stun.udp_servers.clear();
        core_cfg.connectivity.stun.tcp_servers.clear();
        core_cfg.connectivity.stun.udp_v6_servers.clear();
        core_cfg.connectivity.direct.testing = true;

        let instance = NativeCoreInstance::new(core_cfg, adapters)
            .expect("discovery NativeCoreInstance should build cleanly");
        instance.start().await.unwrap();

        CompatTestNode {
            instance,
            packet_rx,
        }
    }

    crate::utils::init_crypto_provider();
    let process_runtime = CoreProcessRuntime::new();

    // Start a multi-protocol server exposing tcp://127.0.0.1, quic-hy2://[::1], and tls-stealth://127.0.0.1.
    let mut srv_listeners = vec![
        "tcp://127.0.0.1:0".parse().unwrap(),
        "quic-hy2://[::1]:0".parse().unwrap(),
    ];
    #[cfg(feature = "tls-stealth")]
    srv_listeners.push("tls-stealth://127.0.0.1:0".parse().unwrap());

    let mut server = start_compat_node(
        process_runtime.clone(),
        build_compat_toml(
            "disc-srv",
            "disc-mesh",
            "disc-secret",
            "10.144.63.1/24",
            srv_listeners,
            |_, flags| {
                flags.enable_ipv6 = true;
                flags.transport_priority = "compatibility-first".to_owned();
                flags.disable_p2p = true;
            },
        ),
    )
    .await;

    let tcp_url = server.first_listener("tcp");
    let hy2_url = server.first_listener("quic-hy2");
    #[cfg(feature = "tls-stealth")]
    let tls_stealth_url = server.first_listener("tls-stealth");
    let tcp_port = tcp_url.port().unwrap();
    let hy2_port = hy2_url.port().unwrap();
    #[cfg(feature = "tls-stealth")]
    let tls_stealth_port = tls_stealth_url.port().unwrap();

    let dns = Arc::new(MockDiscoveryDns::default());

    // 1. TXT under StealthFirst: even with 10 tcp:// entries and 1 quic-hy2:// entry,
    // priority-tier ranking selects quic-hy2:// 100% deterministically.
    let mut txt_entries = vec![tcp_url.to_string(); 10];
    txt_entries.push(hy2_url.to_string());
    dns.txt
        .lock()
        .unwrap()
        .insert("txt-stealth.example".to_owned(), txt_entries.join(" "));

    for trial in 0..3 {
        let client = start_node_with_dns(
            process_runtime.clone(),
            build_compat_toml(
                &format!("disc-txt-stealth-{trial}"),
                "disc-mesh",
                "disc-secret",
                "10.144.63.2/24",
                Vec::new(),
                |_, flags| {
                    flags.enable_ipv6 = true;
                    flags.transport_priority = "auto".to_owned();
                    flags.disable_p2p = true;
                },
            ),
            dns.clone(),
        )
        .await;

        client
            .instance
            .add_connector("txt://txt-stealth.example".parse().unwrap())
            .unwrap();
        wait_direct_scheme_conn(
            &client,
            server.peer_id(),
            "txt-quic-hy2",
            Duration::from_secs(15),
        )
        .await;
        assert_overlay_udp_roundtrip(
            &client,
            &mut server,
            "10.144.63.2",
            "10.144.63.1",
            format!("txt-stealth-{trial}").as_bytes(),
        )
        .await;
        client.stop().await;
    }

    // 2. SRV under StealthFirst + bare IPv6 target bracketing:
    // `_easytier._quic-hy2.srv-stealth.example` returns bare `::1` (and lower SRV priority weight
    // than `_tcp`), so StealthFirst must bracket `[::1]` and pick `quic-hy2://[::1]:<port>`.
    {
        let mut srv = dns.srv.lock().unwrap();
        srv.insert(
            "_easytier._tcp.srv-stealth.example".to_owned(),
            vec![DnsSrvRecord {
                priority: 100,
                weight: 1,
                port: tcp_port,
                target: "127.0.0.1".to_owned(),
            }],
        );
        srv.insert(
            "_easytier._quic-hy2.srv-stealth.example".to_owned(),
            vec![DnsSrvRecord {
                priority: 1,
                weight: 1,
                port: hy2_port,
                target: "::1".to_owned(),
            }],
        );
        // 3. SRV fallback: when only `_tcp` exists, StealthFirst still connects via `tcp://`
        // rather than blindly rejecting operator-published SRV endpoints.
        srv.insert(
            "_easytier._tcp.srv-tcp-only.example".to_owned(),
            vec![DnsSrvRecord {
                priority: 10,
                weight: 1,
                port: tcp_port,
                target: "127.0.0.1".to_owned(),
            }],
        );
    }

    let srv_client = start_node_with_dns(
        process_runtime.clone(),
        build_compat_toml(
            "disc-srv-stealth",
            "disc-mesh",
            "disc-secret",
            "10.144.63.3/24",
            Vec::new(),
            |_, flags| {
                flags.enable_ipv6 = true;
                flags.transport_priority = "auto".to_owned();
                flags.disable_p2p = true;
            },
        ),
        dns.clone(),
    )
    .await;
    srv_client
        .instance
        .add_connector("srv://srv-stealth.example".parse().unwrap())
        .unwrap();
    wait_direct_scheme_conn(
        &srv_client,
        server.peer_id(),
        "srv-quic-hy2",
        Duration::from_secs(15),
    )
    .await;
    assert!(
        dns.queried_srv
            .lock()
            .unwrap()
            .iter()
            .any(|q| q == "_easytier._quic-hy2.srv-stealth.example"),
        "SRV discovery must query _easytier._quic-hy2.*"
    );
    assert_overlay_udp_roundtrip(
        &srv_client,
        &mut server,
        "10.144.63.3",
        "10.144.63.1",
        b"srv-stealth-v6",
    )
    .await;
    srv_client.stop().await;

    let srv_fallback_client = start_node_with_dns(
        process_runtime.clone(),
        build_compat_toml(
            "disc-srv-fallback",
            "disc-mesh",
            "disc-secret",
            "10.144.63.4/24",
            Vec::new(),
            |_, flags| {
                flags.enable_ipv6 = true;
                flags.transport_priority = "auto".to_owned();
                flags.disable_p2p = true;
            },
        ),
        dns.clone(),
    )
    .await;
    srv_fallback_client
        .instance
        .add_connector("srv://srv-tcp-only.example".parse().unwrap())
        .unwrap();
    wait_direct_scheme_conn(
        &srv_fallback_client,
        server.peer_id(),
        "srv-tcp",
        Duration::from_secs(15),
    )
    .await;
    assert_overlay_udp_roundtrip(
        &srv_fallback_client,
        &mut server,
        "10.144.63.4",
        "10.144.63.1",
        b"srv-tcp-fallback",
    )
    .await;
    srv_fallback_client.stop().await;

    // 4. TXT under CompatibilityFirst ranks `tcp` ahead of `quic-hy2`.
    let mut compat_txt_entries = vec![hy2_url.to_string(); 10];
    compat_txt_entries.push(tcp_url.to_string());
    dns.txt.lock().unwrap().insert(
        "txt-compat.example".to_owned(),
        compat_txt_entries.join(" "),
    );
    for trial in 0..3 {
        let compat_client = start_node_with_dns(
            process_runtime.clone(),
            build_compat_toml(
                &format!("disc-txt-compat-{trial}"),
                "disc-mesh",
                "disc-secret",
                "10.144.63.5/24",
                Vec::new(),
                |_, flags| {
                    flags.enable_ipv6 = true;
                    flags.transport_priority = "compatibility-first".to_owned();
                    flags.disable_p2p = true;
                },
            ),
            dns.clone(),
        )
        .await;
        compat_client
            .instance
            .add_connector("txt://txt-compat.example".parse().unwrap())
            .unwrap();
        wait_direct_scheme_conn(
            &compat_client,
            server.peer_id(),
            "txt-tcp",
            Duration::from_secs(15),
        )
        .await;
        compat_client.stop().await;
    }

    #[cfg(feature = "tls-stealth")]
    {
        // 5. TXT & SRV with `tls-stealth` vs `tcp` (when `quic-hy2` is absent): default `auto`
        //    ranks `tls-stealth` ahead of 10 `tcp` records and queries `_easytier._tls-stealth.*`.
        let mut tls_txt_entries = vec![tcp_url.to_string(); 10];
        tls_txt_entries.push(tls_stealth_url.to_string());
        dns.txt.lock().unwrap().insert(
            "txt-tls-stealth.example".to_owned(),
            tls_txt_entries.join(" "),
        );
        dns.srv.lock().unwrap().insert(
            "_easytier._tcp.srv-tls-stealth.example".to_owned(),
            vec![DnsSrvRecord {
                priority: 1,
                weight: 10,
                port: tcp_port,
                target: "127.0.0.1".to_owned(),
            }],
        );
        dns.srv.lock().unwrap().insert(
            "_easytier._tls-stealth.srv-tls-stealth.example".to_owned(),
            vec![DnsSrvRecord {
                priority: 50,
                weight: 1,
                port: tls_stealth_port,
                target: "127.0.0.1".to_owned(),
            }],
        );

        let tls_txt_client = start_node_with_dns(
            process_runtime.clone(),
            build_compat_toml(
                "disc-txt-tls-stealth",
                "disc-mesh",
                "disc-secret",
                "10.144.63.6/24",
                Vec::new(),
                |_, flags| {
                    flags.transport_priority = "auto".to_owned();
                    flags.disable_p2p = true;
                },
            ),
            dns.clone(),
        )
        .await;
        tls_txt_client
            .instance
            .add_connector("txt://txt-tls-stealth.example".parse().unwrap())
            .unwrap();
        wait_direct_scheme_conn(
            &tls_txt_client,
            server.peer_id(),
            "txt-tls-stealth",
            Duration::from_secs(15),
        )
        .await;
        tls_txt_client.stop().await;

        let tls_srv_client = start_node_with_dns(
            process_runtime,
            build_compat_toml(
                "disc-srv-tls-stealth",
                "disc-mesh",
                "disc-secret",
                "10.144.63.7/24",
                Vec::new(),
                |_, flags| {
                    flags.transport_priority = "auto".to_owned();
                    flags.disable_p2p = true;
                },
            ),
            dns.clone(),
        )
        .await;
        tls_srv_client
            .instance
            .add_connector("srv://srv-tls-stealth.example".parse().unwrap())
            .unwrap();
        wait_direct_scheme_conn(
            &tls_srv_client,
            server.peer_id(),
            "srv-tls-stealth",
            Duration::from_secs(15),
        )
        .await;
        assert!(
            dns.queried_srv
                .lock()
                .unwrap()
                .iter()
                .any(|q| q == "_easytier._tls-stealth.srv-tls-stealth.example"),
            "SRV discovery must query _easytier._tls-stealth.*"
        );
        tls_srv_client.stop().await;
    }

    server.stop().await;
}
