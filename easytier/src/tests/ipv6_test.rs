use crate::{
    common::config::{ConfigLoader, TomlConfigLoader},
    common::global_ctx::tests::get_mock_global_ctx,
};

#[tokio::test]
async fn test_ipv6_config_support() {
    let config = TomlConfigLoader::default();

    // Test IPv6 configuration setting and getting
    let ipv6_cidr = "fd00::1/64".parse().unwrap();
    config.set_ipv6(Some(ipv6_cidr));

    assert_eq!(config.get_ipv6(), Some(ipv6_cidr));
}

#[tokio::test]
async fn test_global_ctx_ipv6() {
    let global_ctx = get_mock_global_ctx();

    // Test setting and getting IPv6 from global context
    let ipv6_cidr = "fd00::1/64".parse().unwrap();
    global_ctx.set_ipv6(Some(ipv6_cidr));

    assert_eq!(global_ctx.get_ipv6(), Some(ipv6_cidr));
}

#[tokio::test]
async fn native_peer_config_normalizes_ipv6_route() {
    let global_ctx = get_mock_global_ctx();

    // Set IPv6 address in global context
    let ipv6_cidr = "fd00::1/64".parse().unwrap();
    global_ctx.set_ipv6(Some(ipv6_cidr));

    let config = crate::instance::config::test_core_instance_config(&global_ctx).peer;
    let ipv6 = config.snapshot.runtime.core.routes.ipv6.unwrap();

    assert_eq!(ipv6.address, std::net::IpAddr::V6(ipv6_cidr.address()));
    assert_eq!(ipv6.prefix_len, ipv6_cidr.network_length());
}

#[cfg(feature = "quic")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quic_hy2_dual_stack_hostname_dial_succeeds_on_ipv6_only() {
    use std::{
        net::{IpAddr, Ipv6Addr, SocketAddr},
        sync::Arc,
        time::Duration,
    };

    use async_trait::async_trait;
    use easytier_core::{
        config::toml::{ConfigLoader as _, TomlConfig},
        connectivity::stun::StunDnsRuntime,
        host::dns::{DnsQuery, DnsRecordResolver, DnsResolver, DnsSrvRecord},
        instance::CoreHostAdapters,
        process_runtime::CoreProcessRuntime,
        socket::SocketListener as _,
    };
    use tokio::sync::mpsc;

    use crate::{
        common::{config::NetworkIdentity, global_ctx::GlobalCtx, stun::MockStunInfoCollector},
        instance::{
            composition::{NativeCoreInstance, runtime_core_host_adapters},
            config::{runtime_core_host_config, test_core_instance_config},
            host::native_instance_host,
            listeners::RuntimeExternalListenerFactory,
        },
        proto::common::NatType,
        tunnel::{
            common::tests::wait_for_condition_named,
            protocol::{runtime_client_protocol_upgrader, runtime_server_protocol_upgrader},
            quic_hy2::{QuicHy2Options, QuicHy2TunnelConnector, QuicHy2TunnelListener},
        },
    };

    crate::utils::init_crypto_provider();

    // 1. QuicHy2TunnelConnector dialing a dual-stack hostname (`localhost` resolving to both
    //    127.0.0.1 and ::1) against an IPv6-only `[::1]` listener must succeed deterministically
    //    on every attempt rather than failing ~50% of the time on a random single-addr pick.
    let localhost_addrs: Vec<SocketAddr> = tokio::net::lookup_host(("localhost", 0))
        .await
        .map(|iter| iter.collect())
        .unwrap_or_default();
    let localhost_has_dual_stack = localhost_addrs.iter().any(SocketAddr::is_ipv4)
        && localhost_addrs.iter().any(SocketAddr::is_ipv6);

    if localhost_has_dual_stack {
        const ATTEMPTS: usize = 8;

        let mut server_opts = QuicHy2Options::new("dual-stack-hy2", "dual-stack-secret");
        server_opts.bind_device = false;
        server_opts.enable_ipv6 = true;
        let mut listener =
            QuicHy2TunnelListener::new("quic-hy2://[::1]:0".parse().unwrap(), server_opts);
        listener.listen().await.unwrap();
        let port = listener.local_url().port().unwrap();

        let accept_task = tokio::spawn(async move {
            let mut accepted = Vec::with_capacity(ATTEMPTS);
            for _ in 0..ATTEMPTS {
                accepted.push(listener.accept().await.unwrap());
            }
            accepted
        });

        let dial_url: url::Url = format!("quic-hy2://localhost:{port}").parse().unwrap();
        tokio::time::timeout(Duration::from_secs(90), async {
            for attempt in 0..ATTEMPTS {
                let mut client_opts = QuicHy2Options::new("dual-stack-hy2", "dual-stack-secret");
                client_opts.bind_device = false;
                client_opts.enable_ipv6 = true;
                let connector = QuicHy2TunnelConnector::new(dial_url.clone(), client_opts);
                let tunnel = connector.connect_tunnel().await.unwrap_or_else(|err| {
                    panic!("attempt {attempt} dialing {dial_url} over IPv6-only listener failed: {err:?}")
                });
                let resolved: url::Url = tunnel
                    .info()
                    .unwrap()
                    .resolved_remote_addr
                    .unwrap()
                    .into();
                assert_eq!(resolved.host_str(), Some("[::1]"));
                assert_eq!(resolved.port(), Some(port));
            }
        })
        .await
        .expect("timed out waiting for dual-stack quic-hy2 hostname dials");

        let _accepted = accept_task.await.unwrap();
    }

    // 2. ManualConnectorManager dialing a dual-stack hostname with unreachable RFC 5737 IPv4
    //    `192.0.2.99` + reachable `[::1]` must fall through cleanly to `[::1]`.
    struct DualStackMockDns;

    #[async_trait]
    impl DnsResolver for DualStackMockDns {
        async fn resolve(&self, query: DnsQuery) -> anyhow::Result<Vec<IpAddr>> {
            if query.host == "dual-stack.example" {
                return Ok(vec![
                    "192.0.2.99".parse().unwrap(),
                    IpAddr::V6(Ipv6Addr::LOCALHOST),
                ]);
            }
            if let Ok(ip) = query.host.parse::<IpAddr>() {
                return Ok(vec![ip]);
            }
            anyhow::bail!("unexpected DNS resolve query: {}", query.host)
        }
    }

    #[async_trait]
    impl DnsRecordResolver for DualStackMockDns {
        async fn resolve_txt(&self, _query: DnsQuery) -> anyhow::Result<String> {
            anyhow::bail!("no TXT record")
        }

        async fn resolve_srv(&self, _query: DnsQuery) -> anyhow::Result<Vec<DnsSrvRecord>> {
            anyhow::bail!("no SRV record")
        }
    }

    impl StunDnsRuntime for DualStackMockDns {}

    let process_runtime = CoreProcessRuntime::new();
    let make_toml = |name: &str, ipv4: &str, listeners: Vec<url::Url>| {
        let cfg = TomlConfig::default();
        cfg.set_inst_name(name.to_owned());
        cfg.set_network_identity(NetworkIdentity::new(
            "dual-stack-manual-mesh".to_owned(),
            "dual-stack-manual-secret".to_owned(),
        ));
        cfg.set_ipv4(Some(ipv4.parse().unwrap()));
        cfg.set_ipv6(None);
        cfg.set_dhcp(false);
        cfg.set_listeners(listeners);
        cfg.set_stun_servers(Some(Vec::new()));
        cfg.set_stun_servers_v6(Some(Vec::new()));
        cfg.set_tcp_stun_servers(Some(Vec::new()));
        let mut flags = cfg.get_flags();
        flags.no_tun = false;
        flags.use_smoltcp = false;
        flags.enable_ipv6 = true;
        flags.bind_device = false;
        flags.disable_upnp = true;
        flags.disable_p2p = true;
        flags.transport_priority = "compatibility-first".to_owned();
        cfg.set_flags(flags);
        cfg
    };

    let srv_toml = make_toml(
        "dual-srv",
        "10.144.64.1/24",
        vec!["tcp://[::1]:0".parse().unwrap()],
    );
    let srv_ctx = Arc::new(GlobalCtx::new(srv_toml));
    let (srv_pkt_tx, _srv_pkt_rx) = mpsc::channel(16);
    let mut srv_adapters = runtime_core_host_adapters(
        srv_ctx.clone(),
        process_runtime.clone(),
        Arc::new(srv_pkt_tx),
    );
    srv_adapters.proxy_cidr_monitor_enabled = false;
    let mut srv_core_cfg = test_core_instance_config(&srv_ctx);
    srv_core_cfg.connectivity.startup_plan.gateway = false;
    srv_core_cfg.connectivity.stun.udp_servers.clear();
    srv_core_cfg.connectivity.stun.tcp_servers.clear();
    srv_core_cfg.connectivity.stun.udp_v6_servers.clear();
    let server = NativeCoreInstance::new(srv_core_cfg, srv_adapters).unwrap();
    server.start().await.unwrap();
    let tcp_port = server
        .running_listeners()
        .into_iter()
        .find(|u| u.scheme() == "tcp")
        .unwrap()
        .port()
        .unwrap();

    let cli_toml = make_toml("dual-cli", "10.144.64.2/24", Vec::new());
    let cli_ctx = Arc::new(GlobalCtx::new(cli_toml));
    let (cli_pkt_tx, _cli_pkt_rx) = mpsc::channel(16);
    let mut cli_adapters = CoreHostAdapters::new(
        native_instance_host(cli_ctx.clone()),
        Arc::new(DualStackMockDns),
        Arc::new(cli_pkt_tx),
        process_runtime,
    );
    cli_adapters.replace_stun_provider(Arc::new(MockStunInfoCollector {
        udp_nat_type: NatType::Unknown,
    }));
    cli_adapters.config = runtime_core_host_config();
    cli_adapters.events = cli_ctx.clone();
    cli_adapters.protocol = Some(runtime_client_protocol_upgrader(cli_ctx.clone()));
    cli_adapters.external_listener_factory = Some(Arc::new(RuntimeExternalListenerFactory::new(
        cli_ctx.clone(),
    )));
    cli_adapters.server_protocol = Some(runtime_server_protocol_upgrader(cli_ctx.clone()));
    cli_adapters.proxy_cidr_monitor_enabled = false;

    let mut cli_core_cfg = test_core_instance_config(&cli_ctx);
    cli_core_cfg.connectivity.startup_plan.gateway = false;
    cli_core_cfg.connectivity.stun.udp_servers.clear();
    cli_core_cfg.connectivity.stun.tcp_servers.clear();
    cli_core_cfg.connectivity.stun.udp_v6_servers.clear();
    let client = NativeCoreInstance::new(cli_core_cfg, cli_adapters).unwrap();
    client.start().await.unwrap();

    client
        .add_connector(
            format!("tcp://dual-stack.example:{tcp_port}")
                .parse()
                .unwrap(),
        )
        .unwrap();

    let server_peer = server.peer_id();
    wait_for_condition_named(
        || async {
            client
                .peer_snapshots()
                .await
                .into_iter()
                .any(|p| p.peer_id == server_peer && !p.conns.is_empty())
        },
        Duration::from_secs(15),
        "dual-stack hostname dial over [::1] after RFC 5737 192.0.2.99 timeout",
    )
    .await;

    client.stop().await;
    server.stop().await;
}
