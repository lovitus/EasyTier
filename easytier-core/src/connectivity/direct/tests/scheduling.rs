use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use super::super::*;
use crate::{
    config::peers::PeerRuntimeSnapshot,
    connectivity::{NoLocalListeners, manual::ManualInterfaceAddrs, stun::StunInfoCollector},
    host::{
        packet::host_packet_channel,
        testkit::{TestDns, TestHost, TestTcpSocket, TestUdpSocket},
    },
    peers::peer_manager::PortablePeerManagerConfig,
    socket::tcp::{TcpConnectOptions, VirtualTcpSocketFactory},
    tunnel::ring::create_ring_tunnel_pair,
};

const INTERFACE_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 20, 2);
const PUBLIC_IP: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 2);
const FALLBACK_IP: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 2);

#[derive(Clone, Copy)]
enum DialResult {
    Success,
    Failure,
    Pending,
}

struct DialHost {
    results: HashMap<IpAddr, DialResult>,
    port_results: Mutex<HashMap<u16, DialResult>>,
    attempts: tokio::sync::mpsc::UnboundedSender<(SocketAddr, tokio::time::Instant)>,
    active: Arc<AtomicUsize>,
    external_quic_hy2: Mutex<Option<DialResult>>,
    external_attempts: tokio::sync::mpsc::UnboundedSender<Url>,
    external_timed_attempts:
        Option<tokio::sync::mpsc::UnboundedSender<(Url, tokio::time::Instant)>>,
    external_remote: Option<Arc<PeerManagerCore>>,
}

struct ActiveDial(Arc<AtomicUsize>);

impl Drop for ActiveDial {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[async_trait]
impl VirtualTcpSocketFactory for DialHost {
    type Socket = TestTcpSocket;

    async fn connect_tcp(&self, options: TcpConnectOptions) -> anyhow::Result<Self::Socket> {
        self.active.fetch_add(1, Ordering::Relaxed);
        let _active = ActiveDial(self.active.clone());
        self.attempts
            .send((options.remote_addr, tokio::time::Instant::now()))
            .unwrap();
        let result = self
            .port_results
            .lock()
            .unwrap()
            .get(&options.remote_addr.port())
            .copied()
            .unwrap_or_else(|| self.results[&options.remote_addr.ip()]);
        match result {
            DialResult::Success => Ok(TestTcpSocket(tokio::io::duplex(1024).0)),
            DialResult::Failure => anyhow::bail!("unreachable test address"),
            DialResult::Pending => std::future::pending().await,
        }
    }
}

#[async_trait]
impl VirtualUdpSocketFactory for DialHost {
    type Socket = TestUdpSocket;

    async fn bind_udp(&self, options: UdpBindOptions) -> anyhow::Result<Arc<Self::Socket>> {
        TestHost::default().bind_udp(options).await
    }
}

#[async_trait]
impl ManualConnectorHost for DialHost {
    async fn local_addr_for_remote(
        &self,
        _remote_addr: SocketAddr,
        _context: SocketContext,
    ) -> anyhow::Result<SocketAddr> {
        Ok("192.168.10.1:0".parse().unwrap())
    }

    async fn interface_addrs(&self) -> anyhow::Result<ManualInterfaceAddrs> {
        Ok(ManualInterfaceAddrs {
            interface_ipv4s: Vec::new(),
            interface_ipv6s: Vec::new(),
            public_ipv6: None,
        })
    }

    fn supports_external_tunnel(&self, scheme: &str) -> bool {
        scheme == "quic-hy2" && self.external_quic_hy2.lock().unwrap().is_some()
    }

    async fn connect_external_tunnel(&self, url: &Url) -> anyhow::Result<Option<Box<dyn Tunnel>>> {
        let Some(mode) = *self.external_quic_hy2.lock().unwrap() else {
            return Ok(None);
        };
        if url.scheme() != "quic-hy2" {
            return Ok(None);
        }
        let _ = self.external_attempts.send(url.clone());
        if let Some(tx) = &self.external_timed_attempts {
            let _ = tx.send((url.clone(), tokio::time::Instant::now()));
        }
        match mode {
            DialResult::Success => {
                let (client, server) = create_ring_tunnel_pair();
                let (c_r, c_w) = client.split();
                let client_wrapped: Box<dyn Tunnel> =
                    Box::new(crate::tunnel::wrapper::TunnelWrapper::new(
                        c_r,
                        c_w,
                        Some(crate::proto::common::TunnelInfo {
                            tunnel_type: "quic-hy2".to_owned(),
                            local_addr: None,
                            remote_addr: Some(url.clone().into()),
                            resolved_remote_addr: None,
                        }),
                    ));
                if let Some(remote) = self.external_remote.clone() {
                    let (s_r, s_w) = server.split();
                    let server_wrapped: Box<dyn Tunnel> =
                        Box::new(crate::tunnel::wrapper::TunnelWrapper::new(
                            s_r,
                            s_w,
                            Some(crate::proto::common::TunnelInfo {
                                tunnel_type: "quic-hy2".to_owned(),
                                local_addr: None,
                                remote_addr: Some(url.clone().into()),
                                resolved_remote_addr: None,
                            }),
                        ));
                    tokio::spawn(async move {
                        let _ = remote.add_tunnel_as_server(server_wrapped).await;
                    });
                }
                Ok(Some(client_wrapped))
            }
            DialResult::Failure => anyhow::bail!("unreachable external quic-hy2"),
            DialResult::Pending => std::future::pending().await,
        }
    }
}

#[async_trait]
impl DirectConnectorHost for DialHost {
    async fn collect_ip_addrs(&self, _context: &SocketContext) -> GetIpListResponse {
        GetIpListResponse::default()
    }

    fn mapped_listeners(&self) -> Vec<Url> {
        Vec::new()
    }

    fn is_local_ip(&self, _ip: &IpAddr) -> bool {
        false
    }

    async fn preferred_ipv6_source(
        &self,
        _ip: Ipv6Addr,
        _context: SocketContext,
    ) -> Option<PreferredIpv6Source> {
        None
    }
}

struct PeerProtocol {
    remote: Arc<PeerManagerCore>,
    tasks: Mutex<JoinSet<()>>,
}

#[async_trait]
impl ClientProtocolUpgrader<TestTcpSocket> for PeerProtocol {
    fn supports_scheme(&self, scheme: &str) -> bool {
        matches!(scheme, "tcp" | "ws" | "tls-stealth")
    }

    async fn upgrade_client(
        &self,
        _connected: ConnectedTransport<TestTcpSocket>,
        requested_url: Url,
    ) -> anyhow::Result<Box<dyn Tunnel>> {
        let (client, server) = create_ring_tunnel_pair();
        let scheme = requested_url.scheme().to_owned();
        let (c_r, c_w) = client.split();
        let (s_r, s_w) = server.split();
        let client_wrapped: Box<dyn Tunnel> = Box::new(crate::tunnel::wrapper::TunnelWrapper::new(
            c_r,
            c_w,
            Some(crate::proto::common::TunnelInfo {
                tunnel_type: scheme.clone(),
                local_addr: None,
                remote_addr: Some(requested_url.clone().into()),
                resolved_remote_addr: None,
            }),
        ));
        let server_wrapped: Box<dyn Tunnel> = Box::new(crate::tunnel::wrapper::TunnelWrapper::new(
            s_r,
            s_w,
            Some(crate::proto::common::TunnelInfo {
                tunnel_type: scheme,
                local_addr: None,
                remote_addr: Some(requested_url.into()),
                resolved_remote_addr: None,
            }),
        ));
        let remote = self.remote.clone();
        self.tasks.lock().unwrap().spawn(async move {
            remote.add_tunnel_as_server(server_wrapped).await.unwrap();
        });
        Ok(client_wrapped)
    }
}

fn peer_manager_with_priority_and_default_protocol(
    transport_priority: &str,
    stealth_mode: &str,
    default_protocol: &str,
) -> Arc<PeerManagerCore> {
    let mut runtime = PeerRuntimeSnapshot::default().runtime;
    runtime.core.peer_policy.encryption_required = false;
    let mut cfg = PortablePeerManagerConfig::new(runtime);
    cfg.snapshot.flags.transport_priority = transport_priority.to_owned();
    cfg.snapshot.flags.stealth_mode = stealth_mode.to_owned();
    cfg.snapshot.flags.default_protocol = default_protocol.to_owned();
    let (sender, _receiver) = host_packet_channel();
    Arc::new(PeerManagerCore::new_portable_for_test(cfg, sender).unwrap())
}

fn peer_manager_with_priority(
    transport_priority: &str,
    stealth_mode: &str,
) -> Arc<PeerManagerCore> {
    peer_manager_with_priority_and_default_protocol(transport_priority, stealth_mode, "")
}

fn peer_manager() -> Arc<PeerManagerCore> {
    peer_manager_with_priority("compatibility-first", "")
}

type Attempts = tokio::sync::mpsc::UnboundedReceiver<(SocketAddr, tokio::time::Instant)>;

fn connector(
    interface_result: DialResult,
    public_result: DialResult,
) -> (
    Arc<DirectConnectorData<DialHost>>,
    Arc<PeerProtocol>,
    Attempts,
) {
    connector_with_default_protocol(interface_result, public_result, "")
}

fn connector_with_default_protocol(
    interface_result: DialResult,
    public_result: DialResult,
    default_protocol: &str,
) -> (
    Arc<DirectConnectorData<DialHost>>,
    Arc<PeerProtocol>,
    Attempts,
) {
    let (attempts, receiver) = tokio::sync::mpsc::unbounded_channel();
    let (external_attempts, _external_rx) = tokio::sync::mpsc::unbounded_channel();
    let protocol = Arc::new(PeerProtocol {
        remote: peer_manager(),
        tasks: Mutex::new(JoinSet::new()),
    });
    let host = Arc::new(DialHost {
        results: [
            (INTERFACE_IP.into(), interface_result),
            (PUBLIC_IP.into(), public_result),
            (FALLBACK_IP.into(), DialResult::Success),
        ]
        .into_iter()
        .collect(),
        port_results: Mutex::new(HashMap::new()),
        attempts,
        active: Arc::new(AtomicUsize::new(0)),
        external_quic_hy2: Mutex::new(None),
        external_attempts,
        external_timed_attempts: None,
        external_remote: Some(protocol.remote.clone()),
    });
    let dns = Arc::new(TestDns);
    let stun = Arc::new(StunInfoCollector::new(
        host.clone(),
        dns.clone(),
        SocketContext::default(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ));
    let data = Arc::new(DirectConnectorData {
        peer_manager: peer_manager_with_priority_and_default_protocol(
            "compatibility-first",
            "",
            default_protocol,
        ),
        host,
        protected_tcp_ports: Arc::new(ProtectedTcpPortRegistry::default()),
        stun,
        running_listeners: Arc::new(NoLocalListeners),
        dns,
        protocol: protocol.clone(),
        options: DirectConnectorOptions::default(),
        listener_blacklist: ExpiringSet::default(),
        peer_blacklist: ExpiringSet::default(),
        upgrade_cooldowns: parking_lot::Mutex::new(UpgradeCooldownTracker::new()),
    });
    (data, protocol, receiver)
}

fn ip_list() -> GetIpListResponse {
    GetIpListResponse {
        interface_ipv4s: vec![INTERFACE_IP.into()],
        public_ipv4: Some(PUBLIC_IP.into()),
        listeners: vec![Url::parse("tcp://0.0.0.0:11010").unwrap().into()],
        ..Default::default()
    }
}

fn start(
    data: Arc<DirectConnectorData<DialHost>>,
    peer_id: PeerId,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        data.try_direct_connect_with_ip_list(peer_id, ip_list())
            .await
    })
}

async fn stop(data: &DirectConnectorData<DialHost>, protocol: &PeerProtocol) {
    data.peer_manager.clear_resources().await;
    protocol.remote.clear_resources().await;
}

#[tokio::test(start_paused = true)]
async fn interface_authentication_stops_deferred_dialing() {
    for expected in [INTERFACE_IP, PUBLIC_IP] {
        for wildcard_listener in [true, false] {
            let (data, protocol, mut attempts) =
                connector(DialResult::Success, DialResult::Success);
            let peer_id = protocol.remote.my_peer_id();
            let mut list = ip_list();
            list.interface_ipv4s = vec![expected.into()];
            list.public_ipv4 = Some(
                if expected == INTERFACE_IP {
                    PUBLIC_IP
                } else {
                    INTERFACE_IP
                }
                .into(),
            );
            if !wildcard_listener {
                list.listeners = [INTERFACE_IP, PUBLIC_IP]
                    .into_iter()
                    .map(|ip| Url::parse(&format!("tcp://{ip}:11010")).unwrap().into())
                    .collect();
            }
            data.try_direct_connect_with_ip_list(peer_id, list)
                .await
                .unwrap();

            assert!(data.peer_manager.has_directly_connected_conn(peer_id));
            assert_eq!(attempts.try_recv().unwrap().0.ip(), IpAddr::V4(expected));
            assert!(attempts.try_recv().is_err());
            stop(&data, &protocol).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn cancelling_the_attempt_cancels_deferred_and_active_dials() {
    let (data, protocol, mut attempts) = connector(DialResult::Pending, DialResult::Pending);
    let task = start(data.clone(), protocol.remote.my_peer_id());
    assert_eq!(
        attempts.recv().await.unwrap().0.ip(),
        IpAddr::V4(INTERFACE_IP)
    );
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::advance(DIRECT_CONNECT_FALLBACK_DELAY).await;
    tokio::task::yield_now().await;
    assert!(attempts.try_recv().is_err());
    assert_eq!(data.host.active.load(Ordering::Relaxed), 0);
    stop(&data, &protocol).await;
}

#[tokio::test(start_paused = true)]
async fn slow_dns_does_not_hold_numeric_dials_or_their_fallback() {
    #[derive(Default)]
    struct PendingDns {
        queries: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl DnsResolver for PendingDns {
        async fn resolve(&self, query: crate::host::dns::DnsQuery) -> anyhow::Result<Vec<IpAddr>> {
            self.queries.lock().unwrap().push(query.host);
            std::future::pending().await
        }
    }

    for advertise_interface in [true, false] {
        for wildcard_listener in [true, false] {
            let (mut data, protocol, mut attempts) =
                connector(DialResult::Pending, DialResult::Pending);
            let dns = Arc::new(PendingDns::default());
            Arc::get_mut(&mut data).unwrap().dns = dns.clone();
            let mut list = ip_list();
            if !wildcard_listener {
                list.listeners = [INTERFACE_IP, PUBLIC_IP]
                    .into_iter()
                    .map(|ip| Url::parse(&format!("tcp://{ip}:11010")).unwrap().into())
                    .collect();
            }
            if !advertise_interface {
                list.interface_ipv4s.clear();
                if wildcard_listener {
                    list.listeners.push(
                        Url::parse(&format!("tcp://{INTERFACE_IP}:11010"))
                            .unwrap()
                            .into(),
                    );
                }
            }
            list.listeners
                .push(Url::parse("tcp://pending.example:11010").unwrap().into());
            let peer_id = protocol.remote.my_peer_id();
            let started = tokio::time::Instant::now();
            let attempt_data = data.clone();
            let task = tokio::spawn(async move {
                attempt_data
                    .try_direct_connect_with_ip_list(peer_id, list)
                    .await
            });
            let (first, at) = tokio::time::timeout(Duration::from_millis(100), attempts.recv())
                .await
                .expect("literal listener must not wait for unrelated DNS")
                .unwrap();
            assert_eq!(at, started);
            let first = (first.ip(), at);
            let (second, at) = tokio::time::timeout(Duration::from_secs(1), attempts.recv())
                .await
                .expect("numeric fallback must not wait for DNS")
                .unwrap();
            let expected_delay = if advertise_interface {
                DIRECT_CONNECT_FALLBACK_DELAY
            } else {
                Duration::ZERO
            };
            let observed = [first, (second.ip(), at)];
            assert!(observed.contains(&(IpAddr::V4(INTERFACE_IP), started)));
            assert!(observed.contains(&(IpAddr::V4(PUBLIC_IP), started + expected_delay)));
            assert_eq!(dns.queries.lock().unwrap().as_slice(), ["pending.example"]);
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            stop(&data, &protocol).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn failed_or_pending_interface_dial_does_not_hold_back_fallback() {
    for interface_result in [DialResult::Failure, DialResult::Pending] {
        let (data, protocol, mut attempts) = connector(interface_result, DialResult::Success);
        let started = tokio::time::Instant::now();
        let task = start(data.clone(), protocol.remote.my_peer_id());
        assert_eq!(
            attempts.recv().await.unwrap().0.ip(),
            IpAddr::V4(INTERFACE_IP)
        );
        let (fallback, at) = attempts.recv().await.unwrap();
        assert_eq!(fallback.ip(), IpAddr::V4(PUBLIC_IP));
        assert_eq!(at - started, DIRECT_CONNECT_FALLBACK_DELAY);
        task.await.unwrap().unwrap();
        assert!(
            data.peer_manager
                .has_directly_connected_conn(protocol.remote.my_peer_id())
        );
        stop(&data, &protocol).await;
    }
}

#[tokio::test(start_paused = true)]
async fn interface_candidates_start_concurrently_before_fallback() {
    let (data, protocol, mut attempts) = connector(DialResult::Pending, DialResult::Pending);
    let mut list = ip_list();
    list.interface_ipv4s.push(PUBLIC_IP.into());
    list.public_ipv4 = Some(FALLBACK_IP.into());
    let peer_id = protocol.remote.my_peer_id();
    let attempt_data = data.clone();
    let started = tokio::time::Instant::now();
    let task = tokio::spawn(async move {
        attempt_data
            .try_direct_connect_with_ip_list(peer_id, list)
            .await
    });
    let first = attempts.recv().await.unwrap();
    let second = attempts.recv().await.unwrap();
    assert_ne!(first.0.ip(), second.0.ip());
    assert_eq!(first.1, started);
    assert_eq!(second.1, started);
    let (fallback, at) = attempts.recv().await.unwrap();
    assert_eq!(fallback.ip(), IpAddr::V4(FALLBACK_IP));
    assert_eq!(at - started, DIRECT_CONNECT_FALLBACK_DELAY);
    task.await.unwrap().unwrap();
    stop(&data, &protocol).await;
}

#[tokio::test(start_paused = true)]
async fn no_interface_candidate_keeps_concurrent_dialing() {
    for advertise_interface in [true, false] {
        let (data, protocol, mut attempts) = connector(DialResult::Pending, DialResult::Pending);
        let mut list = ip_list();
        list.listeners = if advertise_interface {
            // An explicit listener must not expand to other interface addresses.
            [11010, 11011]
                .into_iter()
                .map(|port| {
                    Url::parse(&format!("tcp://{PUBLIC_IP}:{port}"))
                        .unwrap()
                        .into()
                })
                .collect()
        } else {
            list.interface_ipv4s.clear();
            [INTERFACE_IP, PUBLIC_IP]
                .into_iter()
                .map(|ip| Url::parse(&format!("tcp://{ip}:11010")).unwrap().into())
                .collect()
        };
        let started = tokio::time::Instant::now();
        let peer_id = protocol.remote.my_peer_id();
        let attempt_data = data.clone();
        let task = tokio::spawn(async move {
            attempt_data
                .try_direct_connect_with_ip_list(peer_id, list)
                .await
        });
        let first = attempts.recv().await.unwrap();
        let second = attempts.recv().await.unwrap();
        assert_ne!(first.0, second.0);
        if advertise_interface {
            assert_eq!(first.0.ip(), IpAddr::V4(PUBLIC_IP));
            assert_eq!(second.0.ip(), IpAddr::V4(PUBLIC_IP));
        }
        assert_eq!(first.1, started);
        assert_eq!(second.1, started);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::task::yield_now().await;
        assert_eq!(data.host.active.load(Ordering::Relaxed), 0);
        stop(&data, &protocol).await;
    }
}

#[tokio::test(start_paused = true)]
async fn blacklisted_interface_candidate_does_not_delay_fallback() {
    let (data, protocol, mut attempts) = connector(DialResult::Pending, DialResult::Success);
    data.listener_blacklist.insert(
        ListenerBlacklistKey(
            protocol.remote.my_peer_id(),
            format!("tcp://{INTERFACE_IP}:11010"),
        ),
        DIRECT_CONNECTOR_BLACKLIST_TIMEOUT,
    );
    let started = tokio::time::Instant::now();
    start(data.clone(), protocol.remote.my_peer_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        attempts.try_recv().unwrap(),
        (SocketAddr::new(PUBLIC_IP.into(), 11010), started)
    );
    assert!(attempts.try_recv().is_err());
    stop(&data, &protocol).await;
}

#[tokio::test(start_paused = true)]
async fn existing_or_new_ordinary_connection_prevents_fallback() {
    for connect_before_attempt in [true, false] {
        let (data, protocol, mut attempts) = connector(DialResult::Pending, DialResult::Pending);
        let peer_id = protocol.remote.my_peer_id();
        let task = if connect_before_attempt {
            None
        } else {
            let task = start(data.clone(), peer_id);
            assert_eq!(
                attempts.recv().await.unwrap().0.ip(),
                IpAddr::V4(INTERFACE_IP)
            );
            Some(task)
        };
        let (client, server) = create_ring_tunnel_pair();
        let (client_result, server_result) = tokio::join!(
            data.peer_manager.add_client_tunnel(client),
            protocol.remote.add_tunnel_as_server(server),
        );
        client_result.unwrap();
        server_result.unwrap();
        assert!(data.peer_manager.has_directly_connected_conn(peer_id));
        if let Some(task) = task {
            tokio::time::advance(DIRECT_CONNECT_FALLBACK_DELAY).await;
            tokio::task::yield_now().await;
            assert!(attempts.try_recv().is_err());
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            tokio::task::yield_now().await;
            assert_eq!(data.host.active.load(Ordering::Relaxed), 0);
        } else {
            start(data.clone(), peer_id).await.unwrap().unwrap();
            assert!(attempts.try_recv().is_err());
        }
        stop(&data, &protocol).await;
    }
}

#[tokio::test(start_paused = true)]
async fn interface_priority_stays_within_the_default_protocol_group() {
    for default_protocol in ["tcp", "ws"] {
        let (mut data, protocol, mut attempts) = connector_with_default_protocol(
            DialResult::Success,
            DialResult::Success,
            default_protocol,
        );
        Arc::get_mut(&mut data).unwrap().options.default_protocol = default_protocol.to_owned();
        let mut list = ip_list();
        list.listeners = [
            format!("tcp://{PUBLIC_IP}:11010"),
            "ws://0.0.0.0:11011".to_owned(),
        ]
        .into_iter()
        .map(|url| Url::parse(&url).unwrap().into())
        .collect();
        data.try_direct_connect_with_ip_list(protocol.remote.my_peer_id(), list)
            .await
            .unwrap();
        let expected = if default_protocol == "tcp" {
            PUBLIC_IP
        } else {
            INTERFACE_IP
        };
        assert_eq!(attempts.try_recv().unwrap().0.ip(), IpAddr::V4(expected));
        assert!(attempts.try_recv().is_err());
        stop(&data, &protocol).await;
    }
}

#[tokio::test(start_paused = true)]
async fn external_tunnel_dialing_and_cooldown_guarded_priority_upgrade() {
    let (tcp_attempts, _tcp_rx) = tokio::sync::mpsc::unbounded_channel();
    let (external_attempts, mut external_rx) = tokio::sync::mpsc::unbounded_channel();
    let protocol = Arc::new(PeerProtocol {
        remote: peer_manager(),
        tasks: Mutex::new(JoinSet::new()),
    });
    let host = Arc::new(DialHost {
        results: [
            (INTERFACE_IP.into(), DialResult::Success),
            (PUBLIC_IP.into(), DialResult::Success),
            (FALLBACK_IP.into(), DialResult::Success),
        ]
        .into_iter()
        .collect(),
        port_results: Mutex::new(HashMap::new()),
        attempts: tcp_attempts,
        active: Arc::new(AtomicUsize::new(0)),
        external_quic_hy2: Mutex::new(Some(DialResult::Failure)),
        external_attempts,
        external_timed_attempts: None,
        external_remote: Some(protocol.remote.clone()),
    });
    let dns = Arc::new(TestDns);
    let stun = Arc::new(StunInfoCollector::new(
        host.clone(),
        dns.clone(),
        SocketContext::default(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ));
    let data = Arc::new(DirectConnectorData {
        peer_manager: peer_manager(),
        host: host.clone(),
        protected_tcp_ports: Arc::new(ProtectedTcpPortRegistry::default()),
        stun,
        running_listeners: Arc::new(NoLocalListeners),
        dns,
        protocol: protocol.clone(),
        options: DirectConnectorOptions::default(),
        listener_blacklist: ExpiringSet::default(),
        peer_blacklist: ExpiringSet::default(),
        upgrade_cooldowns: parking_lot::Mutex::new(UpgradeCooldownTracker::new()),
    });

    let peer_id = protocol.remote.my_peer_id();
    let priority = TransportPriority::parse("quic-hy2,tcp").unwrap();

    // Seed an existing lower-priority WAN TCP direct connection.
    {
        let (c_ring, s_ring) = create_ring_tunnel_pair();
        let tcp_url: Url = format!("tcp://{PUBLIC_IP}:11010").parse().unwrap();
        let (c_r, c_w) = c_ring.split();
        let c_tcp: Box<dyn Tunnel> = Box::new(crate::tunnel::wrapper::TunnelWrapper::new(
            c_r,
            c_w,
            Some(crate::proto::common::TunnelInfo {
                tunnel_type: "tcp".to_owned(),
                local_addr: None,
                remote_addr: Some(tcp_url.clone().into()),
                resolved_remote_addr: None,
            }),
        ));
        let (s_r, s_w) = s_ring.split();
        let s_tcp: Box<dyn Tunnel> = Box::new(crate::tunnel::wrapper::TunnelWrapper::new(
            s_r,
            s_w,
            Some(crate::proto::common::TunnelInfo {
                tunnel_type: "tcp".to_owned(),
                local_addr: None,
                remote_addr: Some(tcp_url.into()),
                resolved_remote_addr: None,
            }),
        ));
        let (c_res, s_res) = tokio::join!(
            data.admit(c_tcp, peer_id),
            protocol.remote.add_tunnel_as_server(s_tcp),
        );
        c_res.unwrap();
        s_res.unwrap();
    }

    assert!(
        data.peer_manager
            .peer_needs_priority_upgrade(peer_id, &priority)
    );
    // Idle peer has zero recent upgrade traffic -> scheduler will not probe!
    assert!(
        !data
            .peer_manager
            .has_recent_upgrade_traffic(peer_id, Instant::now())
    );

    let mut remote_list = GetIpListResponse {
        public_ipv4: Some(PUBLIC_IP.into()),
        listeners: vec![
            Url::parse("quic-hy2://0.0.0.0:11014").unwrap().into(),
            Url::parse("tcp://0.0.0.0:11010").unwrap().into(),
        ],
        ..Default::default()
    };

    // Active upgrade attempt fails -> dials quic-hy2 once and enters 60s exponential cooldown.
    let current_rank = data
        .peer_manager
        .peer_best_direct_priority_rank(peer_id, &priority);
    assert_eq!(current_rank, 1);
    data.try_upgrade_direct_connect_with_ip_list(
        peer_id,
        remote_list.clone(),
        &priority,
        current_rank,
    )
    .await
    .unwrap();
    assert_eq!(
        external_rx.try_recv().unwrap(),
        Url::parse(&format!("quic-hy2://{PUBLIC_IP}:11014")).unwrap()
    );
    assert!(external_rx.try_recv().is_err());

    // Immediate retry within 60s cooldown window generates ZERO probes (anti-storm!).
    data.try_upgrade_direct_connect_with_ip_list(
        peer_id,
        remote_list.clone(),
        &priority,
        current_rank,
    )
    .await
    .unwrap();
    assert!(external_rx.try_recv().is_err());

    // Advance past 60s initial cooldown and allow external quic-hy2 to succeed -> upgrades to rank 0!
    tokio::time::advance(Duration::from_secs(61)).await;
    *host.external_quic_hy2.lock().unwrap() = Some(DialResult::Success);
    remote_list.listeners = vec![
        Url::parse("quic-hy2://0.0.0.0:11014?stealth=salamander")
            .unwrap()
            .into(),
        Url::parse("tcp://0.0.0.0:11010").unwrap().into(),
    ];
    // Note: query string changed or previous URL expired after 61s; test exact previous URL first:
    remote_list.listeners[0] = Url::parse("quic-hy2://0.0.0.0:11014").unwrap().into();
    data.try_upgrade_direct_connect_with_ip_list(peer_id, remote_list, &priority, current_rank)
        .await
        .unwrap();
    assert_eq!(
        external_rx.try_recv().unwrap(),
        Url::parse(&format!("quic-hy2://{PUBLIC_IP}:11014")).unwrap()
    );
    assert!(
        !data
            .peer_manager
            .peer_needs_priority_upgrade(peer_id, &priority)
    );
    assert_eq!(
        data.peer_manager
            .peer_best_direct_priority_rank(peer_id, &priority),
        0
    );

    stop(&data, &protocol).await;
}

#[tokio::test]
async fn stealth_first_filters_unmasked_direct_schemes_and_suppresses_hole_punch_rpc() {
    let (tcp_attempts, mut tcp_rx) = tokio::sync::mpsc::unbounded_channel();
    let (external_attempts, mut external_rx) = tokio::sync::mpsc::unbounded_channel();
    let remote_pm = peer_manager_with_priority("stealth-first", "salamander");
    let protocol = Arc::new(PeerProtocol {
        remote: remote_pm.clone(),
        tasks: Mutex::new(JoinSet::new()),
    });
    let host = Arc::new(DialHost {
        results: [(PUBLIC_IP.into(), DialResult::Success)]
            .into_iter()
            .collect(),
        port_results: Mutex::new(HashMap::new()),
        attempts: tcp_attempts,
        active: Arc::new(AtomicUsize::new(0)),
        external_quic_hy2: Mutex::new(Some(DialResult::Failure)),
        external_attempts,
        external_timed_attempts: None,
        external_remote: Some(protocol.remote.clone()),
    });
    let dns = Arc::new(TestDns);
    let stun = Arc::new(StunInfoCollector::new(
        host.clone(),
        dns.clone(),
        SocketContext::default(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ));
    let local_pm = peer_manager_with_priority("stealth-first", "salamander");
    let data = Arc::new(DirectConnectorData {
        peer_manager: local_pm.clone(),
        host: host.clone(),
        protected_tcp_ports: Arc::new(ProtectedTcpPortRegistry::default()),
        stun: stun.clone(),
        running_listeners: Arc::new(NoLocalListeners),
        dns,
        protocol: protocol.clone(),
        options: DirectConnectorOptions::default(),
        listener_blacklist: ExpiringSet::default(),
        peer_blacklist: ExpiringSet::default(),
        upgrade_cooldowns: parking_lot::Mutex::new(UpgradeCooldownTracker::new()),
    });

    // Advertising only unmasked tcp/udp/quic under stealth-first yields zero dial attempts.
    let unmasked_only = GetIpListResponse {
        public_ipv4: Some(PUBLIC_IP.into()),
        listeners: vec![
            Url::parse("tcp://0.0.0.0:11010").unwrap().into(),
            Url::parse("udp://0.0.0.0:11010").unwrap().into(),
            Url::parse("quic://0.0.0.0:11012").unwrap().into(),
        ],
        ..Default::default()
    };
    let err = data
        .try_direct_connect_with_ip_list(protocol.remote.my_peer_id(), unmasked_only)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no allowed direct listener"));
    assert!(tcp_rx.try_recv().is_err());
    assert!(external_rx.try_recv().is_err());

    // RPC handler suppresses send_udp_hole_punch_packet under stealth-first and appends ?stealth=salamander.
    #[derive(Debug)]
    struct StaticListeners(Vec<Url>);
    impl LocalListenerUrls for StaticListeners {
        fn local_listener_urls(&self) -> Vec<Url> {
            self.0.clone()
        }
    }

    let test_host = Arc::new(TestHost::default());
    let rpc = DirectConnectorRpcHandler::new_with_running_listeners_and_stun(
        test_host.clone(),
        Some(Arc::downgrade(&local_pm)),
        Arc::new(StaticListeners(vec![
            Url::parse("quic-hy2://203.0.113.10:11014").unwrap(),
        ])),
        SocketContext::default(),
        Some(stun),
    )
    .with_transport_priority(local_pm.transport_priority_handle())
    .with_stealth_mode(local_pm.stealth_mode_handle());

    let listed = rpc
        .get_ip_list(BaseController::default(), GetIpListRequest {})
        .await
        .unwrap();
    let advertised = listed
        .listeners
        .into_iter()
        .map(Url::from)
        .collect::<Vec<_>>();
    assert_eq!(
        advertised,
        vec![Url::parse("quic-hy2://203.0.113.10:11014?stealth=salamander").unwrap()]
    );
    assert_eq!(
        apply_listener_stealth_query(
            Url::parse("quic-hy2://203.0.113.10:11014").unwrap(),
            "salamander",
        )
        .as_str(),
        "quic-hy2://203.0.113.10:11014?stealth=salamander"
    );

    rpc.send_udp_hole_punch_packet(
        BaseController::default(),
        SendUdpHolePunchPacketRequest {
            connector_addr: Some(SocketAddr::from((PUBLIC_IP, 40000)).into()),
            listener_port: 11010,
            preferred_src_ipv6: None,
            connector_addrs: vec![SocketAddr::from((PUBLIC_IP, 40000)).into()],
        },
    )
    .await
    .unwrap();
    assert_eq!(test_host.udp_binds.load(Ordering::Relaxed), 0);

    stop(&data, &protocol).await;
}

type StealthRaceHarness = (
    Arc<DirectConnectorData<DialHost>>,
    Arc<PeerProtocol>,
    Attempts,
    tokio::sync::mpsc::UnboundedReceiver<(Url, tokio::time::Instant)>,
);

fn stealth_race_connector(
    transport_priority: &str,
    quic_hy2_result: DialResult,
    port_results: HashMap<u16, DialResult>,
) -> StealthRaceHarness {
    let (tcp_attempts, tcp_rx) = tokio::sync::mpsc::unbounded_channel();
    let (external_attempts, _ext_rx) = tokio::sync::mpsc::unbounded_channel();
    let (external_timed_attempts, ext_timed_rx) = tokio::sync::mpsc::unbounded_channel();
    let remote_pm = peer_manager_with_priority(transport_priority, "");
    let protocol = Arc::new(PeerProtocol {
        remote: remote_pm.clone(),
        tasks: Mutex::new(JoinSet::new()),
    });
    let host = Arc::new(DialHost {
        results: [(PUBLIC_IP.into(), DialResult::Success)]
            .into_iter()
            .collect(),
        port_results: Mutex::new(port_results),
        attempts: tcp_attempts,
        active: Arc::new(AtomicUsize::new(0)),
        external_quic_hy2: Mutex::new(Some(quic_hy2_result)),
        external_attempts,
        external_timed_attempts: Some(external_timed_attempts),
        external_remote: Some(protocol.remote.clone()),
    });
    let dns = Arc::new(TestDns);
    let stun = Arc::new(StunInfoCollector::new(
        host.clone(),
        dns.clone(),
        SocketContext::default(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ));
    let data = Arc::new(DirectConnectorData {
        peer_manager: peer_manager_with_priority(transport_priority, ""),
        host,
        protected_tcp_ports: Arc::new(ProtectedTcpPortRegistry::default()),
        stun,
        running_listeners: Arc::new(NoLocalListeners),
        dns,
        protocol: protocol.clone(),
        options: DirectConnectorOptions::default(),
        listener_blacklist: ExpiringSet::default(),
        peer_blacklist: ExpiringSet::default(),
        upgrade_cooldowns: parking_lot::Mutex::new(UpgradeCooldownTracker::new()),
    });
    (data, protocol, tcp_rx, ext_timed_rx)
}

#[tokio::test(start_paused = true)]
async fn stealth_happy_eyeballs_starts_tls_stealth_after_400ms_when_quic_hy2_stalls() {
    let (data, protocol, mut tcp_rx, mut ext_rx) = stealth_race_connector(
        "auto",
        DialResult::Pending,
        [(11014, DialResult::Success)].into_iter().collect(),
    );
    let peer_id = protocol.remote.my_peer_id();
    let list = GetIpListResponse {
        public_ipv4: Some(PUBLIC_IP.into()),
        listeners: vec![
            Url::parse("quic-hy2://0.0.0.0:11014").unwrap().into(),
            Url::parse("tls-stealth://0.0.0.0:11014").unwrap().into(),
        ],
        ..Default::default()
    };

    let started = tokio::time::Instant::now();
    data.try_direct_connect_with_ip_list(peer_id, list)
        .await
        .unwrap();
    let total_elapsed = tokio::time::Instant::now() - started;

    let (hy2_url, hy2_at) = ext_rx.try_recv().unwrap();
    assert_eq!(hy2_url.scheme(), "quic-hy2");
    assert_eq!(hy2_at, started);
    assert!(ext_rx.try_recv().is_err());

    let (tls_addr, tls_at) = tcp_rx.try_recv().unwrap();
    assert_eq!(tls_addr, SocketAddr::new(PUBLIC_IP.into(), 11014));
    let stagger_delay = tls_at - started;
    assert_eq!(stagger_delay, STEALTH_HAPPY_EYEBALLS_DELAY);
    assert!(
        (Duration::from_millis(350)..=Duration::from_millis(550)).contains(&stagger_delay),
        "Happy-Eyeballs delay {stagger_delay:?} outside [350ms, 550ms]"
    );
    assert!(
        total_elapsed < Duration::from_secs(1),
        "tls-stealth must connect without waiting for QUIC timeout: {total_elapsed:?}"
    );
    assert!(tcp_rx.try_recv().is_err());
    assert!(data.peer_manager.has_directly_connected_conn(peer_id));

    tokio::task::yield_now().await;
    assert_eq!(data.host.active.load(Ordering::Relaxed), 0);
    stop(&data, &protocol).await;
}

#[tokio::test(start_paused = true)]
async fn stealth_happy_eyeballs_starts_tls_stealth_immediately_when_quic_hy2_fails() {
    let (data, protocol, mut tcp_rx, mut ext_rx) = stealth_race_connector(
        "auto",
        DialResult::Failure,
        [(11014, DialResult::Success)].into_iter().collect(),
    );
    let peer_id = protocol.remote.my_peer_id();
    let list = GetIpListResponse {
        public_ipv4: Some(PUBLIC_IP.into()),
        listeners: vec![
            Url::parse("quic-hy2://0.0.0.0:11014").unwrap().into(),
            Url::parse("tls-stealth://0.0.0.0:11014").unwrap().into(),
        ],
        ..Default::default()
    };

    let started = tokio::time::Instant::now();
    data.try_direct_connect_with_ip_list(peer_id, list)
        .await
        .unwrap();

    let (hy2_url, hy2_at) = ext_rx.try_recv().unwrap();
    assert_eq!(hy2_url.scheme(), "quic-hy2");
    assert_eq!(hy2_at, started);

    let (tls_addr, tls_at) = tcp_rx.try_recv().unwrap();
    assert_eq!(tls_addr, SocketAddr::new(PUBLIC_IP.into(), 11014));
    assert!(
        tls_at - started < Duration::from_millis(50),
        "immediate quic-hy2 failure must launch tls-stealth without 400ms sleep: {:?}",
        tls_at - started
    );
    assert!(data.peer_manager.has_directly_connected_conn(peer_id));

    stop(&data, &protocol).await;
}

#[tokio::test(start_paused = true)]
async fn stealth_fallback_never_dials_tcp_before_both_quic_hy2_and_tls_stealth_exhaust() {
    let (data, protocol, mut tcp_rx, mut ext_rx) = stealth_race_connector(
        "stealth-fallback",
        DialResult::Pending,
        [(11014, DialResult::Pending), (11010, DialResult::Success)]
            .into_iter()
            .collect(),
    );
    let peer_id = protocol.remote.my_peer_id();
    let list = GetIpListResponse {
        public_ipv4: Some(PUBLIC_IP.into()),
        listeners: vec![
            Url::parse("quic-hy2://0.0.0.0:11014").unwrap().into(),
            Url::parse("tls-stealth://0.0.0.0:11014").unwrap().into(),
            Url::parse("tcp://0.0.0.0:11010").unwrap().into(),
        ],
        ..Default::default()
    };

    let started = tokio::time::Instant::now();
    let attempt_data = data.clone();
    let task = tokio::spawn(async move {
        attempt_data
            .try_direct_connect_with_ip_list(peer_id, list)
            .await
    });

    // t = 0: quic-hy2 starts; neither tls-stealth nor tcp has been dialed yet.
    let (hy2_url, hy2_at) = ext_rx.recv().await.unwrap();
    assert_eq!(hy2_url.scheme(), "quic-hy2");
    assert_eq!(hy2_at, started);
    assert!(tcp_rx.try_recv().is_err());

    // t = 400ms: tls-stealth starts racing; tcp (rank >= 2) must still NOT be dialed!
    let (tls_addr, tls_at) = tcp_rx.recv().await.unwrap();
    assert_eq!(tls_addr, SocketAddr::new(PUBLIC_IP.into(), 11014));
    assert_eq!(tls_at - started, STEALTH_HAPPY_EYEBALLS_DELAY);
    assert!(tcp_rx.try_recv().is_err());

    // Advance past quic-hy2's 10s DIRECT_STEALTH_CONNECT_TIMEOUT (t = 10_100ms) while
    // tls-stealth is still in flight until t = 10_400ms -> tcp:// MUST NOT dial until BOTH
    // stealth schemes finish!
    tokio::time::advance(Duration::from_millis(9_700)).await;
    tokio::task::yield_now().await;
    assert!(
        tcp_rx.try_recv().is_err(),
        "tcp:// must NOT be dialed while tls-stealth is still running"
    );
    assert!(!task.is_finished());

    // Once tls-stealth also times out at t = 10_400ms, Phase B dials tcp://11010 and connects.
    let (tcp_addr, tcp_at) = tcp_rx.recv().await.unwrap();
    assert_eq!(tcp_addr, SocketAddr::new(PUBLIC_IP.into(), 11010));
    assert_eq!(
        tcp_at - started,
        STEALTH_HAPPY_EYEBALLS_DELAY + DIRECT_STEALTH_CONNECT_TIMEOUT
    );
    task.await.unwrap().unwrap();
    assert!(data.peer_manager.has_directly_connected_conn(peer_id));

    stop(&data, &protocol).await;
}

#[tokio::test(start_paused = true)]
async fn stealth_phase_a_failure_blacklists_dead_stealth_candidates_for_60s_without_restalling() {
    let (data, protocol, mut tcp_rx, mut ext_rx) = stealth_race_connector(
        "auto",
        DialResult::Pending,
        [(11014, DialResult::Pending), (11010, DialResult::Success)]
            .into_iter()
            .collect(),
    );
    let peer_id = protocol.remote.my_peer_id();
    let list = GetIpListResponse {
        public_ipv4: Some(PUBLIC_IP.into()),
        listeners: vec![
            Url::parse("quic-hy2://0.0.0.0:11014").unwrap().into(),
            Url::parse("tls-stealth://0.0.0.0:11014").unwrap().into(),
            Url::parse("tcp://0.0.0.0:11010").unwrap().into(),
        ],
        ..Default::default()
    };

    // 1. First dial stalls 10.4s across dead Phase-A :11014 UDP+TCP before falling back to :11010.
    let first_started = tokio::time::Instant::now();
    data.try_direct_connect_with_ip_list(peer_id, list.clone())
        .await
        .unwrap();
    assert_eq!(
        tokio::time::Instant::now() - first_started,
        STEALTH_HAPPY_EYEBALLS_DELAY + DIRECT_STEALTH_CONNECT_TIMEOUT
    );
    assert_eq!(ext_rx.try_recv().unwrap().0.scheme(), "quic-hy2");
    assert_eq!(
        tcp_rx.try_recv().unwrap().0,
        SocketAddr::new(PUBLIC_IP.into(), 11014)
    );
    assert_eq!(
        tcp_rx.try_recv().unwrap().0,
        SocketAddr::new(PUBLIC_IP.into(), 11010)
    );
    assert!(data.peer_manager.has_directly_connected_conn(peer_id));

    // Disconnect and redial 10s later (inside 60s Phase-A cooldown): must skip dead :11014
    // candidates immediately with 0ms stall and connect :11010 directly!
    let _ = data.peer_manager.get_peer_map().close_peer(peer_id).await;
    let _ = protocol
        .remote
        .get_peer_map()
        .close_peer(data.peer_manager.my_peer_id())
        .await;
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::task::yield_now().await;

    let second_started = tokio::time::Instant::now();
    data.try_direct_connect_with_ip_list(peer_id, list.clone())
        .await
        .unwrap();
    let second_elapsed = tokio::time::Instant::now() - second_started;
    assert!(
        second_elapsed < Duration::from_millis(50),
        "redial within 60s Phase-A cooldown must not re-stall 3.4s: {second_elapsed:?}"
    );
    assert!(
        ext_rx.try_recv().is_err(),
        "blacklisted quic-hy2 must be skipped during 60s cooldown"
    );
    assert_eq!(
        tcp_rx.try_recv().unwrap().0,
        SocketAddr::new(PUBLIC_IP.into(), 11010)
    );
    assert!(tcp_rx.try_recv().is_err());

    // Disconnect, advance past 60s cooldown, and allow quic-hy2 to succeed -> Phase A probes again!
    let _ = data.peer_manager.get_peer_map().close_peer(peer_id).await;
    let _ = protocol
        .remote
        .get_peer_map()
        .close_peer(data.peer_manager.my_peer_id())
        .await;
    *data.host.external_quic_hy2.lock().unwrap() = Some(DialResult::Success);
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::task::yield_now().await;

    data.try_direct_connect_with_ip_list(peer_id, list)
        .await
        .unwrap();
    assert_eq!(ext_rx.try_recv().unwrap().0.scheme(), "quic-hy2");
    assert!(tcp_rx.try_recv().is_err());
    assert!(data.peer_manager.has_directly_connected_conn(peer_id));

    stop(&data, &protocol).await;
}

#[tokio::test(start_paused = true)]
async fn multi_address_dns_listener_dials_all_resolved_ips_and_bounds_hanging_dns() {
    struct MultiRecordDns;

    #[async_trait]
    impl DnsResolver for MultiRecordDns {
        async fn resolve(&self, query: crate::host::dns::DnsQuery) -> anyhow::Result<Vec<IpAddr>> {
            match query.host.as_str() {
                "multi.example" => Ok(vec![IpAddr::V4(PUBLIC_IP), IpAddr::V4(FALLBACK_IP)]),
                "hanging.example" => std::future::pending().await,
                other => anyhow::bail!("unexpected host {other}"),
            }
        }
    }

    // PUBLIC_IP fails, FALLBACK_IP succeeds: multi-record DNS must dial BOTH IPs instead of
    // dropping one via addrs.pop() or resolving only addrs[0] in connect_ordinary.
    let (mut data, protocol, mut attempts) = connector(DialResult::Failure, DialResult::Failure);
    Arc::get_mut(&mut data).unwrap().dns = Arc::new(MultiRecordDns);
    let peer_id = protocol.remote.my_peer_id();

    let multi_list = GetIpListResponse {
        listeners: vec![
            Url::parse("tls-stealth://multi.example:11014")
                .unwrap()
                .into(),
        ],
        ..Default::default()
    };
    data.try_direct_connect_with_ip_list(peer_id, multi_list)
        .await
        .unwrap();
    assert!(data.peer_manager.has_directly_connected_conn(peer_id));

    let mut dialed_ips = Vec::new();
    while let Ok((addr, _)) = attempts.try_recv() {
        dialed_ips.push(addr.ip());
    }
    assert!(
        dialed_ips.contains(&IpAddr::V4(PUBLIC_IP))
            && dialed_ips.contains(&IpAddr::V4(FALLBACK_IP)),
        "expected both multi-A DNS records to be dialed, got {dialed_ips:?}"
    );

    // Hanging DNS lookup must terminate cleanly within DIRECT_CONNECT_TIMEOUT (3s).
    let _ = data.peer_manager.get_peer_map().close_peer(peer_id).await;
    let _ = protocol
        .remote
        .get_peer_map()
        .close_peer(data.peer_manager.my_peer_id())
        .await;
    let started = tokio::time::Instant::now();
    let hanging_list = GetIpListResponse {
        listeners: vec![Url::parse("tcp://hanging.example:11010").unwrap().into()],
        ..Default::default()
    };
    data.try_direct_connect_with_ip_list(peer_id, hanging_list)
        .await
        .unwrap();
    assert_eq!(
        tokio::time::Instant::now() - started,
        DIRECT_CONNECT_TIMEOUT
    );
    assert!(!data.peer_manager.has_directly_connected_conn(peer_id));

    stop(&data, &protocol).await;
}

#[tokio::test(start_paused = true)]
async fn partial_priority_upgrade_to_rank1_preserves_holdoff_while_rank0_is_cooled_down() {
    let (data, protocol, mut tcp_rx, mut ext_rx) = stealth_race_connector(
        "auto",
        DialResult::Failure,
        [(11014, DialResult::Success), (11010, DialResult::Success)]
            .into_iter()
            .collect(),
    );
    let peer_id = protocol.remote.my_peer_id();
    let priority = data.peer_manager.transport_priority();

    // Seed an existing rank-2 TCP direct connection.
    {
        let (c_ring, s_ring) = create_ring_tunnel_pair();
        let tcp_url: Url = format!("tcp://{PUBLIC_IP}:11010").parse().unwrap();
        let (c_r, c_w) = c_ring.split();
        let c_tcp: Box<dyn Tunnel> = Box::new(crate::tunnel::wrapper::TunnelWrapper::new(
            c_r,
            c_w,
            Some(crate::proto::common::TunnelInfo {
                tunnel_type: "tcp".to_owned(),
                local_addr: None,
                remote_addr: Some(tcp_url.clone().into()),
                resolved_remote_addr: None,
            }),
        ));
        let (s_r, s_w) = s_ring.split();
        let s_tcp: Box<dyn Tunnel> = Box::new(crate::tunnel::wrapper::TunnelWrapper::new(
            s_r,
            s_w,
            Some(crate::proto::common::TunnelInfo {
                tunnel_type: "tcp".to_owned(),
                local_addr: None,
                remote_addr: Some(tcp_url.into()),
                resolved_remote_addr: None,
            }),
        ));
        let (c_res, s_res) = tokio::join!(
            data.admit(c_tcp, peer_id),
            protocol.remote.add_tunnel_as_server(s_tcp),
        );
        c_res.unwrap();
        s_res.unwrap();
    }

    assert_eq!(
        data.peer_manager
            .peer_best_direct_priority_rank(peer_id, &priority),
        2
    );

    let remote_list = GetIpListResponse {
        public_ipv4: Some(PUBLIC_IP.into()),
        listeners: vec![
            Url::parse("quic-hy2://0.0.0.0:11014").unwrap().into(),
            Url::parse("tls-stealth://0.0.0.0:11014").unwrap().into(),
            Url::parse("tcp://0.0.0.0:11010").unwrap().into(),
        ],
        ..Default::default()
    };

    // Upgrade attempt: rank 0 (quic-hy2) fails -> 60s cooldown; rank 1 (tls-stealth) succeeds!
    data.refresh_upgrade_context().await;
    data.try_upgrade_direct_connect_with_ip_list(peer_id, remote_list, &priority, 2)
        .await
        .unwrap();
    assert_eq!(ext_rx.try_recv().unwrap().0.scheme(), "quic-hy2");
    assert_eq!(
        tcp_rx.try_recv().unwrap().0,
        SocketAddr::new(PUBLIC_IP.into(), 11014)
    );
    assert_eq!(
        data.peer_manager
            .peer_best_direct_priority_rank(peer_id, &priority),
        1
    );

    // At t + 5s, peer MUST remain in upgrade holdoff until rank 0's 60s cooldown expires!
    let check_at_5s = crate::foundation::time::Instant::now() + Duration::from_secs(5);
    assert!(
        data.upgrade_cooldowns
            .lock()
            .is_peer_in_holdoff(peer_id, check_at_5s),
        "rank 2 -> 1 partial upgrade must preserve peer holdoff so no wasted 5s get_ip_list RPC fires"
    );

    stop(&data, &protocol).await;
}
