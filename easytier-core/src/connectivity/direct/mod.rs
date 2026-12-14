use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Weak},
    time::Duration,
};

use anyhow::Context;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use quanta::Instant;
use rand::Rng;
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use url::{Host, Url};

use crate::{
    config::PeerId,
    connectivity::hole_punch::policy::{should_background_p2p_with_peer, should_try_p2p_with_peer},
    connectivity::stun::{StunInfoProvider, StunSocketMapper},
    connectivity::{
        LocalListenerUrls,
        protocol::{
            ClientProtocolUpgrader, ProtocolTransport, protocol_transport, protocol_uses_udp,
        },
        transport::{self, ConnectedTransport, TransportConnectKind, UdpSessionMode},
        transport_priority::{
            TransportPriority, UpgradeCooldownTracker, fingerprint_local_ips, is_stealth_scheme,
        },
    },
    foundation::expiring_set::ExpiringSet,
    foundation::task::{PeerTaskLauncher, PeerTaskManager},
    host::dns::DnsResolver,
    peers::{
        PeerConnectionOrigin, conn::peer_conn::PeerConnId,
        foreign_network::ForeignNetworkRpcRegistrar, peer_manager::PeerManagerCore,
        peer_rpc::PeerRpcManager,
    },
    process_runtime::ProtectedTcpPortRegistry,
    proto::{
        common::Void,
        peer_rpc::{
            DirectConnectorRpc, DirectConnectorRpcClientFactory,
            DirectConnectorRpcServer as GeneratedDirectConnectorRpcServer, GetIpListRequest,
            GetIpListResponse, SendUdpHolePunchPacketRequest,
        },
        rpc_types::{self, controller::BaseController},
    },
    socket::{
        IpVersion, SocketContext,
        tcp::{TcpBindOptions, TcpSocketPurpose},
        udp::{
            PreferredIpv6Source, UdpBindOptions, VirtualUdpSocket, VirtualUdpSocketFactory,
            send_v4_hole_punch_control_packet, send_v6_hole_punch_control_packet,
        },
    },
    tunnel::Tunnel,
};

use super::manual::{
    ManualConnectorHost, collect_bind_addrs, convert_idn_to_ascii, resolve_remote_addr,
    resolve_url_addrs,
};

mod udp;

const DIRECT_CONNECTOR_BLACKLIST_TIMEOUT: Duration = Duration::from_secs(300);
const STEALTH_PHASE_A_BLACKLIST_TIMEOUT: Duration = Duration::from_secs(60);
const INVALID_SERVICE_BLACKLIST_TIMEOUT: Duration = Duration::from_secs(3600);
const DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const DIRECT_STEALTH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DIRECT_CONNECT_FALLBACK_DELAY: Duration = Duration::from_millis(200);
pub const STEALTH_HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(400);
const DIRECT_TASK_LOOP_INTERVAL_MS: u64 = 5000;
const MAX_IPV6_HOLE_PUNCH_CONNECTOR_ADDRS: usize = 16;
const MAX_UDP_HOLE_PUNCH_CONNECTOR_ADDRS: usize = 16;

#[async_trait]
pub trait DirectConnectorHost: ManualConnectorHost {
    async fn collect_ip_addrs(&self, context: &SocketContext) -> GetIpListResponse;

    async fn collect_foreign_ip_addrs(&self, context: &SocketContext) -> GetIpListResponse {
        self.collect_ip_addrs(context).await
    }

    fn mapped_listeners(&self) -> Vec<Url>;

    fn is_local_ip(&self, ip: &IpAddr) -> bool;

    async fn preferred_ipv6_source(
        &self,
        ip: Ipv6Addr,
        context: SocketContext,
    ) -> Option<PreferredIpv6Source>;

    async fn preferred_foreign_ipv6_source(
        &self,
        ip: Ipv6Addr,
        context: SocketContext,
    ) -> Option<PreferredIpv6Source> {
        self.preferred_ipv6_source(ip, context).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectTransport {
    Tcp(TcpSocketPurpose),
    Udp(UdpSessionMode),
}

impl DirectTransport {
    fn from_url(url: &Url) -> anyhow::Result<Self> {
        match protocol_transport(url.scheme()) {
            Some(ProtocolTransport::Tcp) => Ok(Self::Tcp(TcpSocketPurpose::DirectConnect)),
            Some(ProtocolTransport::FakeTcp) => Ok(Self::Tcp(TcpSocketPurpose::FakeTcp)),
            Some(ProtocolTransport::Udp(mode)) => Ok(Self::Udp(mode)),
            None => anyhow::bail!("unsupported direct transport scheme: {}", url.scheme()),
        }
    }

    fn is_udp(self) -> bool {
        matches!(self, Self::Udp(_))
    }

    fn supports_interface_bind(self) -> bool {
        !matches!(self, Self::Tcp(TcpSocketPurpose::FakeTcp))
    }

    fn connect_kind(self) -> TransportConnectKind {
        match self {
            Self::Tcp(purpose) => TransportConnectKind::Tcp(purpose),
            Self::Udp(mode) => TransportConnectKind::Udp(mode),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectConnectorOptions {
    pub default_protocol: String,
    pub enable_ipv6: bool,
    pub allow_public_server: bool,
    pub bind_device: bool,
    pub allow_interface_bind: bool,
    pub tcp_bind: TcpBindOptions,
    pub udp_bind: UdpBindOptions,
    #[serde(skip)]
    pub testing: bool,
}

impl Default for DirectConnectorOptions {
    fn default() -> Self {
        Self {
            default_protocol: "tcp".to_owned(),
            enable_ipv6: true,
            allow_public_server: false,
            bind_device: false,
            allow_interface_bind: true,
            tcp_bind: TcpBindOptions::default(),
            udp_bind: UdpBindOptions::direct_connect(),
            testing: false,
        }
    }
}

impl DirectConnectorOptions {
    fn socket_context(&self, transport: DirectTransport, ip_version: IpVersion) -> SocketContext {
        let context = match transport {
            DirectTransport::Tcp(_) => self.tcp_bind.context.clone(),
            DirectTransport::Udp(_) => self.udp_bind.context.clone(),
        };
        context.with_ip_version(ip_version)
    }
}

#[derive(Debug, Hash, Eq, PartialEq, Clone)]
struct ListenerBlacklistKey(PeerId, String);

struct DirectConnectorData<H>
where
    H: DirectConnectorHost,
{
    peer_manager: Arc<PeerManagerCore>,
    host: Arc<H>,
    protected_tcp_ports: Arc<ProtectedTcpPortRegistry>,
    stun: Arc<dyn StunSocketMapper<<H as VirtualUdpSocketFactory>::Socket>>,
    running_listeners: Arc<dyn LocalListenerUrls>,
    dns: Arc<dyn DnsResolver>,
    protocol:
        Arc<dyn ClientProtocolUpgrader<<H as crate::socket::tcp::VirtualTcpSocketFactory>::Socket>>,
    options: DirectConnectorOptions,
    listener_blacklist: ExpiringSet<ListenerBlacklistKey>,
    peer_blacklist: ExpiringSet<PeerId>,
    upgrade_cooldowns: parking_lot::Mutex<UpgradeCooldownTracker>,
}

impl<H> std::fmt::Debug for DirectConnectorData<H>
where
    H: DirectConnectorHost,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectConnectorData")
            .field("peer_id", &self.peer_manager.my_peer_id())
            .field("network_name", &self.peer_manager.network_name())
            .finish()
    }
}

pub(crate) struct DirectConnectorManager<H>
where
    H: DirectConnectorHost,
{
    data: Arc<DirectConnectorData<H>>,
    client: PeerTaskManager<DirectConnectorLauncher<H>>,
}

impl<H> DirectConnectorManager<H>
where
    H: DirectConnectorHost,
{
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_running_listeners(
        peer_manager: Arc<PeerManagerCore>,
        host: Arc<H>,
        protected_tcp_ports: Arc<ProtectedTcpPortRegistry>,
        stun: Arc<dyn StunSocketMapper<<H as VirtualUdpSocketFactory>::Socket>>,
        running_listeners: Arc<dyn LocalListenerUrls>,
        dns: Arc<dyn DnsResolver>,
        protocol: Arc<
            dyn ClientProtocolUpgrader<<H as crate::socket::tcp::VirtualTcpSocketFactory>::Socket>,
        >,
        options: DirectConnectorOptions,
    ) -> Self {
        let data = Arc::new(DirectConnectorData {
            peer_manager: peer_manager.clone(),
            host,
            protected_tcp_ports,
            stun,
            running_listeners,
            dns,
            protocol,
            options,
            listener_blacklist: ExpiringSet::default(),
            peer_blacklist: ExpiringSet::default(),
            upgrade_cooldowns: parking_lot::Mutex::new(UpgradeCooldownTracker::new()),
        });
        let client = PeerTaskManager::new_with_external_signal(
            DirectConnectorLauncher(data.clone()),
            Some(peer_manager.p2p_demand_notify()),
        );
        Self { data, client }
    }

    pub fn run(&self) {
        self.run_as_server();
        self.run_as_client();
    }

    pub fn run_as_server(&self) {
        self.data
            .peer_manager
            .get_peer_rpc_mgr()
            .rpc_server()
            .registry()
            .register(
                GeneratedDirectConnectorRpcServer::new(
                    DirectConnectorRpcHandler::new_with_running_listeners_and_stun(
                        self.data.host.clone(),
                        Some(Arc::downgrade(&self.data.peer_manager)),
                        self.data.running_listeners.clone(),
                        self.data.options.udp_bind.context.clone(),
                        Some(self.data.stun.clone()),
                    )
                    .with_transport_priority(self.data.peer_manager.transport_priority_handle())
                    .with_stealth_mode(self.data.peer_manager.stealth_mode_handle()),
                ),
                self.data.peer_manager.network_name(),
            );
    }

    pub fn run_as_client(&self) {
        self.client.start();
    }

    pub async fn stop(&self) {
        self.client.stop().await;
        self.data
            .peer_manager
            .get_peer_rpc_mgr()
            .rpc_server()
            .registry()
            .unregister(
                GeneratedDirectConnectorRpcServer::new(
                    DirectConnectorRpcHandler::new_with_running_listeners_and_stun(
                        self.data.host.clone(),
                        Some(Arc::downgrade(&self.data.peer_manager)),
                        self.data.running_listeners.clone(),
                        self.data.options.udp_bind.context.clone(),
                        Some(self.data.stun.clone()),
                    )
                    .with_transport_priority(self.data.peer_manager.transport_priority_handle())
                    .with_stealth_mode(self.data.peer_manager.stealth_mode_handle()),
                ),
                self.data.peer_manager.network_name(),
            );
    }

    pub(crate) async fn local_address_observations_with_stun(
        &self,
        stun_info: &crate::proto::common::StunInfo,
    ) -> GetIpListResponse {
        collect_address_observations(
            self.data.host.as_ref(),
            Some(self.data.peer_manager.as_ref()),
            &self.data.options.udp_bind.context,
            false,
            Some(stun_info),
        )
        .await
    }
}

struct DirectConnectorLauncher<H>(Arc<DirectConnectorData<H>>)
where
    H: DirectConnectorHost;

impl<H> Clone for DirectConnectorLauncher<H>
where
    H: DirectConnectorHost,
{
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

#[async_trait]
impl<H> PeerTaskLauncher for DirectConnectorLauncher<H>
where
    H: DirectConnectorHost,
{
    type CollectPeerItem = PeerId;
    type TaskRet = ();

    async fn collect_peers_need_task(&self) -> Vec<PeerId> {
        let data = &self.0;
        data.peer_blacklist.cleanup();
        let my_peer_id = data.peer_manager.my_peer_id();
        let policy = data.peer_manager.p2p_policy_flags();
        let priority = data.peer_manager.transport_priority();
        let now = Instant::now();
        let time_now = crate::foundation::time::Instant::now();
        data.peer_manager
            .get_route()
            .list_routes()
            .await
            .into_iter()
            .filter(|route| {
                if route.peer_id == my_peer_id || data.peer_blacklist.contains(&route.peer_id) {
                    return false;
                }
                let static_allowed = should_background_p2p_with_peer(
                    route.feature_flag.as_ref(),
                    data.options.allow_public_server,
                    policy.lazy_p2p,
                    policy.disable_p2p,
                    policy.need_p2p,
                );
                let p2p_allowed = should_try_p2p_with_peer(
                    route.feature_flag.as_ref(),
                    data.options.allow_public_server,
                    policy.disable_p2p,
                    policy.need_p2p,
                );
                let dynamic_allowed =
                    p2p_allowed && data.peer_manager.has_recent_traffic(route.peer_id, now);
                if !data.peer_manager.has_directly_connected_conn(route.peer_id) {
                    return static_allowed || dynamic_allowed;
                }
                let in_holdoff = data
                    .upgrade_cooldowns
                    .lock()
                    .is_peer_in_holdoff(route.peer_id, time_now);
                let upgrade_needed = p2p_allowed
                    && !priority.ordered_ranks().is_empty()
                    && data
                        .peer_manager
                        .peer_needs_priority_upgrade(route.peer_id, &priority)
                    && data
                        .peer_manager
                        .has_recent_upgrade_traffic(route.peer_id, now)
                    && !in_holdoff;
                let cache_warm_needed = !policy.disable_p2p
                    && data.peer_manager.has_direct_local_peer(route.peer_id)
                    && !data.peer_manager.has_cached_peer_listeners(route.peer_id)
                    && !in_holdoff;
                upgrade_needed || cache_warm_needed
            })
            .map(|route| route.peer_id)
            .collect()
    }

    async fn launch_task(&self, peer_id: PeerId) -> tokio::task::JoinHandle<anyhow::Result<()>> {
        let data = self.0.clone();
        tokio::spawn(async move { data.try_direct_connect(peer_id).await })
    }

    fn loop_interval_ms(&self) -> u64 {
        DIRECT_TASK_LOOP_INTERVAL_MS
    }
}

impl<H> DirectConnectorData<H>
where
    H: DirectConnectorHost,
{
    async fn refresh_upgrade_context(&self) {
        let local_addrs =
            self.host
                .interface_addrs()
                .await
                .unwrap_or(super::manual::ManualInterfaceAddrs {
                    interface_ipv4s: Vec::new(),
                    interface_ipv6s: Vec::new(),
                    public_ipv6: None,
                });
        let mut ipv6s = local_addrs.interface_ipv6s.clone();
        ipv6s.extend(local_addrs.public_ipv6);
        let fp = fingerprint_local_ips(&local_addrs.interface_ipv4s, &ipv6s);
        let priority_spec = self.peer_manager.transport_priority_spec();
        self.upgrade_cooldowns
            .lock()
            .sync_context(&priority_spec, fp);
    }

    async fn try_direct_connect(self: Arc<Self>, dst_peer_id: PeerId) -> anyhow::Result<()> {
        if self.peer_manager.has_directly_connected_conn(dst_peer_id) {
            return self.try_upgrade_direct_connect_once(dst_peer_id).await;
        }

        let backoffs_ms = [1000, 2000, 2000, 5000, 5000, 10000, 30000, 60000];
        let mut backoff_index = 0usize;
        let mut attempt = 0usize;

        loop {
            if self.peer_blacklist.contains(&dst_peer_id) {
                anyhow::bail!("peer {dst_peer_id} is blacklisted");
            }
            if attempt > 0 {
                crate::foundation::time::sleep(Duration::from_millis(backoffs_ms[backoff_index]))
                    .await;
                backoff_index = (backoff_index + 1).min(backoffs_ms.len() - 1);
            }
            attempt += 1;

            let rpc_stub = self
                .peer_manager
                .get_peer_rpc_mgr()
                .rpc_client()
                .scoped_client::<DirectConnectorRpcClientFactory<BaseController>>(
                self.peer_manager.my_peer_id(),
                dst_peer_id,
                self.peer_manager.network_name().to_owned(),
            );
            let ip_list = match rpc_stub
                .get_ip_list(BaseController::default(), GetIpListRequest {})
                .await
            {
                Ok(ip_list) => ip_list,
                Err(error @ rpc_types::error::Error::InvalidServiceKey(_, _)) => {
                    self.peer_blacklist
                        .insert(dst_peer_id, INVALID_SERVICE_BLACKLIST_TIMEOUT);
                    return Err(error.into());
                }
                Err(error) => return Err(error.into()),
            };

            tracing::info!(?ip_list, dst_peer_id, "got direct-connect IP list");
            let result = self
                .try_direct_connect_with_ip_list(dst_peer_id, ip_list)
                .await;
            tracing::info!(?result, dst_peer_id, "direct-connect attempt returned");
            if self.peer_manager.has_directly_connected_conn(dst_peer_id) {
                return Ok(());
            }
        }
    }

    async fn try_upgrade_direct_connect_once(
        self: &Arc<Self>,
        dst_peer_id: PeerId,
    ) -> anyhow::Result<()> {
        self.refresh_upgrade_context().await;
        let priority = self.peer_manager.transport_priority();
        let current_rank = self
            .peer_manager
            .peer_best_direct_priority_rank(dst_peer_id, &priority);
        let needs_upgrade = !priority.ordered_ranks().is_empty() && current_rank > 0;
        let needs_cache_warm = !self.peer_manager.has_cached_peer_listeners(dst_peer_id);
        if !needs_upgrade && !needs_cache_warm {
            return Ok(());
        }

        let rpc_stub = self
            .peer_manager
            .get_peer_rpc_mgr()
            .rpc_client()
            .scoped_client::<DirectConnectorRpcClientFactory<BaseController>>(
            self.peer_manager.my_peer_id(),
            dst_peer_id,
            self.peer_manager.network_name().to_owned(),
        );
        let ip_list = match rpc_stub
            .get_ip_list(BaseController::default(), GetIpListRequest {})
            .await
        {
            Ok(ip_list) => ip_list,
            Err(error) => {
                if matches!(error, rpc_types::error::Error::InvalidServiceKey(_, _)) {
                    self.peer_blacklist
                        .insert(dst_peer_id, INVALID_SERVICE_BLACKLIST_TIMEOUT);
                }
                let now = crate::foundation::time::Instant::now();
                let mut cooldowns = self.upgrade_cooldowns.lock();
                cooldowns.record_failure(dst_peer_id, "__upgrade_rpc__", now);
                cooldowns.refresh_peer_holdoff_from_candidates(dst_peer_id, now);
                return Err(error.into());
            }
        };

        if !needs_upgrade {
            self.record_peer_listeners_from_ip_list(dst_peer_id, &ip_list)
                .await;
            if !self.peer_manager.has_cached_peer_listeners(dst_peer_id) {
                let now = crate::foundation::time::Instant::now();
                let mut cooldowns = self.upgrade_cooldowns.lock();
                cooldowns.record_failure(dst_peer_id, "__no_cacheable_listener__", now);
                cooldowns.refresh_peer_holdoff_from_candidates(dst_peer_id, now);
            }
            return Ok(());
        }

        self.try_upgrade_direct_connect_with_ip_list(dst_peer_id, ip_list, &priority, current_rank)
            .await
    }

    async fn record_peer_listeners_from_ip_list(
        &self,
        dst_peer_id: PeerId,
        ip_list: &GetIpListResponse,
    ) {
        let collected = self.collect_cacheable_listeners(ip_list).await;
        self.peer_manager.record_peer_listener_urls_with_loopback(
            dst_peer_id,
            collected,
            self.options.testing,
        );
    }

    async fn collect_cacheable_listeners(&self, ip_list: &GetIpListResponse) -> Vec<Url> {
        let priority = self.peer_manager.transport_priority();
        let mut collected = Vec::new();
        for raw in &ip_list.listeners {
            let listener: Url = raw.clone().into();
            if listener.scheme() == "ring" || listener.scheme() == "unix" {
                continue;
            }
            if !priority.allows_auto_dial(listener.scheme()) {
                continue;
            }
            if mapped_listener_port(&listener).is_none() {
                continue;
            }
            let parsed_host = match listener.host() {
                Some(Host::Ipv4(ip)) => Some(Ok(IpAddr::V4(ip))),
                Some(Host::Ipv6(ip)) => Some(Ok(IpAddr::V6(ip))),
                Some(Host::Domain(domain)) => Some(
                    domain
                        .trim_matches(|c| c == '[' || c == ']')
                        .parse::<IpAddr>()
                        .map_err(|_| ()),
                ),
                None => None,
            };
            let Some(parsed_host) = parsed_host else {
                continue;
            };
            if !self.options.enable_ipv6 && matches!(parsed_host, Ok(IpAddr::V6(_))) {
                continue;
            }
            match parsed_host {
                Ok(IpAddr::V4(ip)) if ip.is_unspecified() => {
                    for candidate_ip in ip_list
                        .public_ipv4
                        .iter()
                        .chain(ip_list.interface_ipv4s.iter())
                        .map(|addr| Ipv4Addr::from(addr.addr))
                    {
                        if candidate_ip.is_unspecified()
                            || candidate_ip.is_link_local()
                            || candidate_ip.is_multicast()
                            || candidate_ip.is_broadcast()
                            || (candidate_ip.is_loopback() && !self.options.testing)
                        {
                            continue;
                        }
                        let mut url = listener.clone();
                        if url.set_host(Some(&candidate_ip.to_string())).is_ok() {
                            collected.push(url);
                        }
                    }
                }
                Ok(IpAddr::V6(ip)) if ip.is_unspecified() => {
                    for candidate_ip in ip_list
                        .public_ipv6
                        .iter()
                        .chain(ip_list.interface_ipv6s.iter())
                        .map(|addr| Ipv6Addr::from(*addr))
                    {
                        if !self.options.enable_ipv6
                            || candidate_ip.is_unspecified()
                            || candidate_ip.is_unicast_link_local()
                            || candidate_ip.is_multicast()
                            || (candidate_ip.is_loopback() && !self.options.testing)
                            || self
                                .peer_manager
                                .is_easytier_managed_ipv6(&candidate_ip)
                                .await
                        {
                            continue;
                        }
                        let mut url = listener.clone();
                        if url.set_ip_host(IpAddr::V6(candidate_ip)).is_ok() {
                            collected.push(url);
                        }
                    }
                }
                Ok(IpAddr::V6(ip)) => {
                    if self.peer_manager.is_easytier_managed_ipv6(&ip).await {
                        continue;
                    }
                    collected.push(listener);
                }
                Ok(IpAddr::V4(_)) | Err(()) => {
                    collected.push(listener);
                }
            }
        }
        collected
    }

    async fn try_upgrade_direct_connect_with_ip_list(
        self: &Arc<Self>,
        dst_peer_id: PeerId,
        ip_list: GetIpListResponse,
        priority: &TransportPriority,
        current_rank: usize,
    ) -> anyhow::Result<()> {
        self.record_peer_listeners_from_ip_list(dst_peer_id, &ip_list)
            .await;
        let listeners = ip_list
            .listeners
            .clone()
            .into_iter()
            .map(Into::<Url>::into)
            .filter(|listener| listener.scheme() != "ring")
            .filter(|listener| priority.allows_auto_dial(listener.scheme()))
            .filter(|listener| {
                mapped_listener_port(listener).is_some() && listener.host().is_some()
            })
            .filter(|listener| {
                self.options.enable_ipv6 || !matches!(listener.host(), Some(Host::Ipv6(_)))
            })
            .collect::<Vec<_>>();

        let mut raw_candidates = Vec::new();
        for listener in &listeners {
            self.collect_direct_connect_candidates(&ip_list, listener, &mut raw_candidates)
                .await;
        }

        let mut ranked_higher = Vec::new();
        for candidate in raw_candidates {
            if !priority.allows_auto_dial(candidate.scheme()) {
                continue;
            }
            let rank = priority.effective_rank(candidate.scheme());
            if rank < current_rank && !ranked_higher.iter().any(|(_, url)| url == &candidate) {
                ranked_higher.push((rank, candidate));
            }
        }

        if ranked_higher.is_empty() {
            let now = crate::foundation::time::Instant::now();
            let mut cooldowns = self.upgrade_cooldowns.lock();
            cooldowns.record_failure(dst_peer_id, "__no_higher_listener__", now);
            cooldowns.refresh_peer_holdoff_from_candidates(dst_peer_id, now);
            return Ok(());
        }

        ranked_higher.sort_by_key(|(rank, _)| *rank);
        let now = crate::foundation::time::Instant::now();
        let uncooled = {
            let cooldowns = self.upgrade_cooldowns.lock();
            ranked_higher
                .into_iter()
                .filter(|(_, url)| {
                    !cooldowns.is_candidate_cooled_down(dst_peer_id, url.as_str(), now)
                })
                .collect::<Vec<_>>()
        };

        if uncooled.is_empty() {
            self.upgrade_cooldowns
                .lock()
                .refresh_peer_holdoff_from_candidates(dst_peer_id, now);
            return Ok(());
        }

        for (target_rank, url) in uncooled {
            if !self
                .peer_manager
                .peer_needs_priority_upgrade(dst_peer_id, priority)
            {
                return Ok(());
            }
            match self.connect_to_url_once(dst_peer_id, url.as_str()).await {
                Ok(()) => {
                    self.upgrade_cooldowns
                        .lock()
                        .record_success(dst_peer_id, url.as_str());
                    if self
                        .peer_manager
                        .peer_best_direct_priority_rank(dst_peer_id, priority)
                        <= target_rank
                    {
                        return Ok(());
                    }
                }
                Err(error) => {
                    let fail_now = crate::foundation::time::Instant::now();
                    let delay = self.upgrade_cooldowns.lock().record_failure(
                        dst_peer_id,
                        url.to_string(),
                        fail_now,
                    );
                    tracing::debug!(
                        ?error,
                        dst_peer_id,
                        %url,
                        ?delay,
                        "priority upgrade probe failed; entering exponential cooldown"
                    );
                }
            }
        }

        let finish_now = crate::foundation::time::Instant::now();
        self.upgrade_cooldowns
            .lock()
            .refresh_peer_holdoff_from_candidates(dst_peer_id, finish_now);
        Ok(())
    }

    async fn try_direct_connect_with_ip_list(
        self: &Arc<Self>,
        dst_peer_id: PeerId,
        ip_list: GetIpListResponse,
    ) -> anyhow::Result<()> {
        self.record_peer_listeners_from_ip_list(dst_peer_id, &ip_list)
            .await;
        let priority = self.peer_manager.transport_priority();
        let mut available_listeners = ip_list
            .listeners
            .clone()
            .into_iter()
            .map(Into::<Url>::into)
            .filter(|listener| listener.scheme() != "ring")
            .filter(|listener| priority.allows_auto_dial(listener.scheme()))
            .filter(|listener| {
                mapped_listener_port(listener).is_some() && listener.host().is_some()
            })
            .filter(|listener| {
                self.options.enable_ipv6 || !matches!(listener.host(), Some(Host::Ipv6(_)))
            })
            .collect::<Vec<_>>();

        if available_listeners.is_empty() {
            anyhow::bail!("peer {dst_peer_id} has no allowed direct listener");
        }

        self.refresh_upgrade_context().await;
        let legacy_tie = |scheme: &str| {
            if scheme == self.options.default_protocol {
                3u8
            } else if scheme == "udp" {
                2u8
            } else {
                1u8
            }
        };
        available_listeners.sort_by(|a, b| {
            let key_a = (
                priority.effective_rank(a.scheme()),
                std::cmp::Reverse(legacy_tie(a.scheme())),
                a.scheme(),
            );
            let key_b = (
                priority.effective_rank(b.scheme()),
                std::cmp::Reverse(legacy_tie(b.scheme())),
                b.scheme(),
            );
            key_a.cmp(&key_b)
        });

        let mut scheme_groups: Vec<Vec<Url>> = Vec::new();
        for listener in available_listeners {
            if let Some(last_group) = scheme_groups.last_mut()
                && last_group[0].scheme() == listener.scheme()
            {
                last_group.push(listener);
            } else {
                scheme_groups.push(vec![listener]);
            }
        }

        let interface_ipv4s: HashSet<Ipv4Addr> = ip_list
            .interface_ipv4s
            .iter()
            .copied()
            .map(Ipv4Addr::from)
            .collect();

        let stealth_group_count = scheme_groups
            .iter()
            .take_while(|group| group.first().is_some_and(|u| is_stealth_scheme(u.scheme())))
            .count();

        let mut groups_iter = scheme_groups.into_iter();
        if stealth_group_count >= 2 {
            // Phase A: Stealth-internal Happy-Eyeballs staggered racing across contiguous
            // leading stealth groups (e.g. quic-hy2 <-> tls-stealth). Never dial unmasked
            // groups (rank >= stealth_group_count) before Phase A exhausts.
            let stealth_groups: Vec<Vec<Url>> =
                (&mut groups_iter).take(stealth_group_count).collect();
            let mut tasks = JoinSet::new();
            let mut stealth_iter = stealth_groups.into_iter();
            if let Some(first_group) = stealth_iter.next() {
                self.spawn_scheme_group_tasks(
                    dst_peer_id,
                    first_group,
                    &ip_list,
                    &interface_ipv4s,
                    true,
                    &mut tasks,
                )
                .await;
            }

            for next_group in stealth_iter {
                if self.peer_manager.has_directly_connected_conn(dst_peer_id) {
                    tasks.abort_all();
                    return Ok(());
                }
                if !tasks.is_empty() {
                    let stagger_sleep =
                        crate::foundation::time::sleep(STEALTH_HAPPY_EYEBALLS_DELAY);
                    tokio::pin!(stagger_sleep);
                    while !tasks.is_empty() {
                        tokio::select! {
                            res = tasks.join_next() => {
                                if res.is_none() {
                                    break;
                                }
                                if self.peer_manager.has_directly_connected_conn(dst_peer_id) {
                                    tasks.abort_all();
                                    return Ok(());
                                }
                            }
                            _ = &mut stagger_sleep => {
                                break;
                            }
                        }
                    }
                }
                if self.peer_manager.has_directly_connected_conn(dst_peer_id) {
                    tasks.abort_all();
                    return Ok(());
                }
                self.spawn_scheme_group_tasks(
                    dst_peer_id,
                    next_group,
                    &ip_list,
                    &interface_ipv4s,
                    true,
                    &mut tasks,
                )
                .await;
            }

            while let Some(_res) = tasks.join_next().await {
                if self.peer_manager.has_directly_connected_conn(dst_peer_id) {
                    tasks.abort_all();
                    return Ok(());
                }
            }
            if self.peer_manager.has_directly_connected_conn(dst_peer_id) {
                return Ok(());
            }
        }

        // Phase B (or single-stealth / compatibility sequential dialing): run remaining
        // scheme groups in priority order.
        for group in groups_iter {
            if self.peer_manager.has_directly_connected_conn(dst_peer_id) {
                return Ok(());
            }
            let mut tasks = JoinSet::new();
            self.spawn_scheme_group_tasks(
                dst_peer_id,
                group,
                &ip_list,
                &interface_ipv4s,
                false,
                &mut tasks,
            )
            .await;
            let _ = tasks.join_all().await;
            if self.peer_manager.has_directly_connected_conn(dst_peer_id) {
                return Ok(());
            }
        }
        Ok(())
    }

    async fn spawn_scheme_group_tasks(
        self: &Arc<Self>,
        dst_peer_id: PeerId,
        group: Vec<Url>,
        ip_list: &GetIpListResponse,
        interface_ipv4s: &HashSet<Ipv4Addr>,
        single_attempt: bool,
        tasks: &mut JoinSet<anyhow::Result<()>>,
    ) {
        let mut candidates = Vec::new();
        let mut domain_listeners = Vec::new();
        for listener in group {
            if matches!(listener.host(), Some(Host::Domain(host)) if host.parse::<IpAddr>().is_err())
            {
                domain_listeners.push(listener);
                continue;
            }
            self.collect_direct_connect_candidates(ip_list, &listener, &mut candidates)
                .await;
        }
        self.listener_blacklist.cleanup();
        let prefer_interface = candidates.iter().any(|url| {
            is_interface_candidate(url, interface_ipv4s)
                && !self
                    .listener_blacklist
                    .contains(&ListenerBlacklistKey(dst_peer_id, url.to_string()))
        });
        let fallback_at = prefer_interface
            .then(|| crate::foundation::time::Instant::now() + DIRECT_CONNECT_FALLBACK_DELAY);
        self.spawn_direct_connect_tasks(
            dst_peer_id,
            candidates,
            interface_ipv4s,
            fallback_at,
            single_attempt,
            tasks,
        );
        if single_attempt {
            // In Phase A Happy-Eyeballs racing, slow DNS must not delay the
            // 400ms stagger timer for the next stealth scheme group.
            for listener in domain_listeners {
                let data = self.clone();
                let ip_list = ip_list.clone();
                let interface_ipv4s = interface_ipv4s.clone();
                tasks.spawn(async move {
                    if data.peer_manager.has_directly_connected_conn(dst_peer_id) {
                        return Ok(());
                    }
                    let mut candidates = Vec::new();
                    data.collect_direct_connect_candidates(&ip_list, &listener, &mut candidates)
                        .await;
                    let mut sub_tasks = JoinSet::new();
                    data.spawn_direct_connect_tasks(
                        dst_peer_id,
                        candidates,
                        &interface_ipv4s,
                        fallback_at,
                        true,
                        &mut sub_tasks,
                    );
                    let mut last_err = None;
                    while let Some(res) = sub_tasks.join_next().await {
                        if data.peer_manager.has_directly_connected_conn(dst_peer_id) {
                            sub_tasks.abort_all();
                            return Ok(());
                        }
                        if let Ok(Err(err)) = res {
                            last_err = Some(err);
                        }
                    }
                    match last_err {
                        Some(err) => Err(err),
                        None => Ok(()),
                    }
                });
            }
        } else {
            // Slow DNS must not hold numeric candidates outside the window.
            // Domains are fallback candidates because their eventual dial can
            // resolve to a different address than this observation.
            for listener in domain_listeners {
                if self.peer_manager.has_directly_connected_conn(dst_peer_id) {
                    break;
                }
                let mut candidates = Vec::new();
                self.collect_direct_connect_candidates(ip_list, &listener, &mut candidates)
                    .await;
                self.spawn_direct_connect_tasks(
                    dst_peer_id,
                    candidates,
                    interface_ipv4s,
                    fallback_at,
                    false,
                    tasks,
                );
            }
        }
    }

    fn spawn_direct_connect_tasks(
        self: &Arc<Self>,
        dst_peer_id: PeerId,
        candidates: Vec<Url>,
        interface_ipv4s: &HashSet<Ipv4Addr>,
        fallback_at: Option<crate::foundation::time::Instant>,
        single_attempt: bool,
        tasks: &mut JoinSet<anyhow::Result<()>>,
    ) {
        for url in candidates {
            let delay_until =
                fallback_at.filter(|_| !is_interface_candidate(&url, interface_ipv4s));
            let data = self.clone();
            tasks.spawn(async move {
                if let Some(deadline) = delay_until {
                    crate::foundation::time::sleep_until(deadline).await;
                }
                // The existing URL guard skips dialing if another candidate
                // authenticated during the interface candidate's head start.
                if single_attempt {
                    data.try_connect_to_url_once(dst_peer_id, url.to_string())
                        .await
                } else {
                    data.try_connect_to_url(dst_peer_id, url.to_string()).await
                }
            });
        }
    }

    async fn collect_direct_connect_candidates(
        self: &Arc<Self>,
        ip_list: &GetIpListResponse,
        listener: &Url,
        candidates: &mut Vec<Url>,
    ) {
        let Ok(normalized_listener) = convert_idn_to_ascii(listener.clone()) else {
            tracing::error!(?listener, "failed to convert direct listener IDN to ASCII");
            return;
        };
        let Ok(Ok(addrs)) = crate::foundation::time::timeout(
            DIRECT_CONNECT_TIMEOUT,
            resolve_mapped_listener_addrs(
                &normalized_listener,
                self.options.tcp_bind.context.clone(),
                self.dns.as_ref(),
            ),
        )
        .await
        else {
            tracing::error!(?listener, "failed to resolve direct listener");
            return;
        };
        let mut base_url = normalized_listener;
        let scheme_norm =
            crate::connectivity::transport_priority::normalize_tunnel_scheme(base_url.scheme());
        let uses_tls_sni = scheme_norm.eq_ignore_ascii_case("quic-hy2")
            || scheme_norm.eq_ignore_ascii_case("tls-stealth")
            || scheme_norm.eq_ignore_ascii_case("quic")
            || scheme_norm.eq_ignore_ascii_case("wss");
        if uses_tls_sni
            && let Some(domain) = base_url
                .domain()
                .filter(|host| is_usable_sni_domain(host))
                .map(str::to_owned)
            && !base_url
                .query_pairs()
                .any(|(k, _)| k.eq_ignore_ascii_case("sni"))
        {
            base_url.query_pairs_mut().append_pair("sni", &domain);
        }

        let is_udp = protocol_uses_udp(listener.scheme())
            || matches!(listener.scheme(), "wg" | "quic" | "quic-hy2");
        let local_listeners = self.running_listeners.local_listener_urls();
        let port_has_local_listener = |port: u16| {
            local_listeners.iter().any(|local| {
                local.port() == Some(port) && protocol_uses_udp(local.scheme()) == is_udp
            })
        };
        let should_deny_target = |target: &SocketAddr| {
            let port_is_protected = port_has_local_listener(target.port())
                || (!is_udp && self.protected_tcp_ports.contains(target.port()));
            port_is_protected && self.host.is_local_ip(&target.ip())
        };

        let mut deduped_addrs = Vec::with_capacity(addrs.len());
        for addr in addrs {
            if !deduped_addrs.contains(&addr) {
                deduped_addrs.push(addr);
            }
        }

        let mut push_unique = |url: Url| {
            if !candidates.contains(&url) {
                candidates.push(url);
            }
        };

        for listener_host in deduped_addrs {
            match listener_host {
                SocketAddr::V4(socket_addr) if socket_addr.ip().is_unspecified() => {
                    for ip in ip_list
                        .interface_ipv4s
                        .iter()
                        .chain(ip_list.public_ipv4.iter())
                    {
                        let target =
                            SocketAddr::new(IpAddr::V4(ip.addr.into()), socket_addr.port());
                        if should_deny_target(&target) {
                            continue;
                        }
                        let mut url = base_url.clone();
                        if url.set_ip_host(target.ip()).is_ok() {
                            if url.port() != Some(socket_addr.port()) {
                                let _ = url.set_port(Some(socket_addr.port()));
                            }
                            push_unique(url);
                        }
                    }
                }
                SocketAddr::V4(socket_addr)
                    if (!socket_addr.ip().is_loopback() || self.options.testing)
                        && !should_deny_target(&SocketAddr::V4(socket_addr)) =>
                {
                    let mut url = base_url.clone();
                    if url.set_ip_host(IpAddr::V4(*socket_addr.ip())).is_ok() {
                        if url.port() != Some(socket_addr.port()) {
                            let _ = url.set_port(Some(socket_addr.port()));
                        }
                        push_unique(url);
                    }
                }
                SocketAddr::V6(_) if !self.options.enable_ipv6 => {}
                SocketAddr::V6(socket_addr) if socket_addr.ip().is_unspecified() => {
                    let mut ipv6_candidates = HashSet::new();
                    for ip in ip_list
                        .interface_ipv6s
                        .iter()
                        .chain(ip_list.public_ipv6.iter())
                        .map(|ip| Ipv6Addr::from(*ip))
                    {
                        if self.is_usable_public_ipv6(&ip).await {
                            ipv6_candidates.insert(ip);
                        }
                    }
                    for ip in ipv6_candidates {
                        let target = SocketAddr::new(IpAddr::V6(ip), socket_addr.port());
                        if should_deny_target(&target) {
                            continue;
                        }
                        let mut url = base_url.clone();
                        if url.set_ip_host(target.ip()).is_ok() {
                            if url.port() != Some(socket_addr.port()) {
                                let _ = url.set_port(Some(socket_addr.port()));
                            }
                            push_unique(url);
                        }
                    }
                }
                SocketAddr::V6(socket_addr)
                    if self
                        .peer_manager
                        .is_easytier_managed_ipv6(socket_addr.ip())
                        .await =>
                {
                    tracing::debug!(?listener, "skip managed IPv6 direct target");
                }
                SocketAddr::V6(socket_addr)
                    if (!socket_addr.ip().is_loopback() || self.options.testing)
                        && !should_deny_target(&SocketAddr::V6(socket_addr)) =>
                {
                    let mut url = base_url.clone();
                    if url.set_ip_host(IpAddr::V6(*socket_addr.ip())).is_ok() {
                        if url.port() != Some(socket_addr.port()) {
                            let _ = url.set_port(Some(socket_addr.port()));
                        }
                        push_unique(url);
                    }
                }
                _ => {}
            }
        }
    }

    async fn try_connect_to_url_once(
        self: Arc<Self>,
        dst_peer_id: PeerId,
        url: String,
    ) -> anyhow::Result<()> {
        if self.peer_manager.has_directly_connected_conn(dst_peer_id) {
            return Ok(());
        }
        self.listener_blacklist.cleanup();
        let key = ListenerBlacklistKey(dst_peer_id, url.clone());
        if self.listener_blacklist.contains(&key) {
            anyhow::bail!("direct listener URL is blacklisted");
        }
        let result = self.connect_to_url_once(dst_peer_id, &url).await;
        if result.is_err() && !self.peer_manager.has_directly_connected_conn(dst_peer_id) {
            let is_stealth = Url::parse(&url)
                .ok()
                .is_some_and(|parsed| is_stealth_scheme(parsed.scheme()));
            if is_stealth {
                self.listener_blacklist
                    .insert(key, STEALTH_PHASE_A_BLACKLIST_TIMEOUT);
            }
        }
        result
    }

    async fn try_connect_to_url(
        self: Arc<Self>,
        dst_peer_id: PeerId,
        url: String,
    ) -> anyhow::Result<()> {
        self.listener_blacklist.cleanup();
        let key = ListenerBlacklistKey(dst_peer_id, url.clone());
        if self.listener_blacklist.contains(&key) {
            anyhow::bail!("direct listener URL is blacklisted");
        }

        let backoffs_ms = [1000i64, 2000, 4000];
        for attempt in 0..=backoffs_ms.len() {
            if self.peer_manager.has_directly_connected_conn(dst_peer_id) {
                return Ok(());
            }
            let result = self.connect_to_url_once(dst_peer_id, &url).await;
            if result.is_ok() || self.peer_manager.has_directly_connected_conn(dst_peer_id) {
                return Ok(());
            }
            if attempt == backoffs_ms.len() {
                self.listener_blacklist
                    .insert(key, DIRECT_CONNECTOR_BLACKLIST_TIMEOUT);
                return result;
            }

            let base = backoffs_ms[attempt];
            let delta = base >> 1;
            let delay_ms = {
                let mut rng = rand::thread_rng();
                base + rng.gen_range(-delta..delta)
            };
            crate::foundation::time::sleep(Duration::from_millis(delay_ms as u64)).await;
        }
        unreachable!("direct URL retry loop must return")
    }

    async fn connect_to_url_once(&self, dst_peer_id: PeerId, raw_url: &str) -> anyhow::Result<()> {
        let url = Url::parse(raw_url)?;
        let priority = self.peer_manager.transport_priority();
        let (peer_id, conn_id) = if url.scheme() == "udp" && priority.allows_udp_hole_punch() {
            match url.host() {
                Some(Host::Ipv6(_)) => self.connect_public_ipv6(dst_peer_id, &url).await?,
                Some(Host::Ipv4(ip)) if is_public_ipv4(ip) => {
                    match self.connect_public_ipv4(dst_peer_id, &url).await {
                        Ok(result) => result,
                        Err(error) => {
                            tracing::debug!(?error, %url, "public IPv4 UDP punch failed; fallback");
                            self.connect_ordinary(dst_peer_id, url.clone()).await?
                        }
                    }
                }
                _ => self.connect_ordinary(dst_peer_id, url.clone()).await?,
            }
        } else {
            self.connect_ordinary(dst_peer_id, url.clone()).await?
        };

        if peer_id != dst_peer_id && !self.options.testing {
            self.peer_manager.close_peer_conn(peer_id, &conn_id).await?;
            anyhow::bail!("direct peer mismatch for {url}: expected {dst_peer_id}, got {peer_id}");
        }
        Ok(())
    }

    fn connect_timeout_for_url(&self, url: &Url) -> Duration {
        if is_stealth_scheme(url.scheme()) {
            DIRECT_STEALTH_CONNECT_TIMEOUT
        } else {
            DIRECT_CONNECT_TIMEOUT
        }
    }

    async fn connect_ordinary(
        &self,
        dst_peer_id: PeerId,
        url: Url,
    ) -> anyhow::Result<(PeerId, PeerConnId)> {
        let connect_timeout = self.connect_timeout_for_url(&url);
        if self.host.supports_external_tunnel(url.scheme()) {
            let normalized = convert_idn_to_ascii(url.clone())?;
            let default_port = mapped_listener_port(&normalized)
                .ok_or_else(|| anyhow::anyhow!("listener has no port: {url}"))?;
            return crate::foundation::time::timeout(connect_timeout, async {
                let remote_addr = resolve_remote_addr(
                    self.peer_manager.as_ref(),
                    self.host.as_ref(),
                    self.dns.as_ref(),
                    &normalized,
                    default_port,
                    self.options
                        .udp_bind
                        .context
                        .clone()
                        .with_ip_version(IpVersion::Both),
                )
                .await?;
                let mut resolved_url = normalized;
                if let Some(domain) = resolved_url
                    .domain()
                    .filter(|host| is_usable_sni_domain(host))
                    .map(str::to_owned)
                    && !resolved_url
                        .query_pairs()
                        .any(|(k, _)| k.eq_ignore_ascii_case("sni"))
                {
                    resolved_url.query_pairs_mut().append_pair("sni", &domain);
                }
                resolved_url
                    .set_ip_host(remote_addr.ip())
                    .map_err(|_| anyhow::anyhow!("failed to set resolved IP host on {url}"))?;
                resolved_url
                    .set_port(Some(remote_addr.port()))
                    .map_err(|_| anyhow::anyhow!("failed to set resolved port on {url}"))?;
                let tunnel = self
                    .host
                    .connect_external_tunnel(&resolved_url)
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!("host did not provide external tunnel for {resolved_url}")
                    })?;
                self.admit(tunnel, dst_peer_id).await
            })
            .await?;
        }

        let transport = DirectTransport::from_url(&url)?;
        let mut normalized = convert_idn_to_ascii(url.clone())?;
        let default_port = mapped_listener_port(&normalized)
            .ok_or_else(|| anyhow::anyhow!("listener has no port: {url}"))?;
        crate::foundation::time::timeout(connect_timeout, async {
            let remote_addr = resolve_remote_addr(
                self.peer_manager.as_ref(),
                self.host.as_ref(),
                self.dns.as_ref(),
                &normalized,
                default_port,
                self.options.socket_context(transport, IpVersion::Both),
            )
            .await?;
            if let Some(domain) = normalized
                .domain()
                .filter(|host| is_usable_sni_domain(host))
                .map(str::to_owned)
                && !normalized
                    .query_pairs()
                    .any(|(k, _)| k.eq_ignore_ascii_case("sni"))
            {
                normalized.query_pairs_mut().append_pair("sni", &domain);
            }
            let bind_addrs = if self.options.bind_device
                && self.options.allow_interface_bind
                && transport.supports_interface_bind()
            {
                collect_bind_addrs(
                    self.peer_manager.as_ref(),
                    self.host.as_ref(),
                    transport.is_udp(),
                    remote_addr,
                )
                .await?
            } else {
                Vec::new()
            };
            let tunnel = transport::connect_and_upgrade(
                self.host.clone(),
                self.protocol.as_ref(),
                transport.connect_kind(),
                remote_addr,
                bind_addrs,
                self.options.tcp_bind.clone(),
                self.options.udp_bind.clone(),
                normalized,
            )
            .await?;
            self.admit(tunnel, dst_peer_id).await
        })
        .await?
    }

    async fn connect_public_ipv4(
        &self,
        dst_peer_id: PeerId,
        url: &Url,
    ) -> anyhow::Result<(PeerId, PeerConnId)> {
        let socket = self
            .host
            .bind_udp(
                UdpBindOptions::direct_connect()
                    .with_context(
                        self.options
                            .udp_bind
                            .context
                            .clone()
                            .with_ip_version(IpVersion::V4),
                    )
                    .with_local_addr(Some("0.0.0.0:0".parse().unwrap())),
            )
            .await?;
        let connector_addr = self
            .stun
            .get_udp_port_mapping_with_socket(socket.clone())
            .await?;
        let _ = self
            .remote_send_udp_hole_punch_packet(dst_peer_id, vec![connector_addr], None, url)
            .await;
        let remote_addr = resolve_literal_url(url, IpVersion::V4)?;
        let connected = udp::connect_with_socket(self.host.clone(), socket, remote_addr).await?;
        let tunnel = self
            .protocol
            .upgrade_client(ConnectedTransport::Udp(connected), url.clone())
            .await?;
        self.admit(tunnel, dst_peer_id).await
    }

    async fn connect_public_ipv6(
        &self,
        dst_peer_id: PeerId,
        url: &Url,
    ) -> anyhow::Result<(PeerId, PeerConnId)> {
        let default_port = mapped_listener_port(url)
            .ok_or_else(|| anyhow::anyhow!("listener has no port: {url}"))?;
        let remote_addr = resolve_remote_addr(
            self.peer_manager.as_ref(),
            self.host.as_ref(),
            self.dns.as_ref(),
            url,
            default_port,
            self.options
                .udp_bind
                .context
                .clone()
                .with_ip_version(IpVersion::V6),
        )
        .await?;
        let socket = self
            .host
            .bind_udp(
                UdpBindOptions::direct_connect()
                    .with_context(
                        self.options
                            .udp_bind
                            .context
                            .clone()
                            .with_ip_version(IpVersion::V6),
                    )
                    .with_local_addr(Some("[::]:0".parse().unwrap())),
            )
            .await?;
        let connector_ips = self.collect_ipv6_hole_punch_candidates().await?;
        if !connector_ips.is_empty() {
            let port = socket.local_addr()?.port();
            let connector_addrs = connector_ips
                .into_iter()
                .map(|ip| SocketAddr::new(IpAddr::V6(ip), port))
                .collect();
            let preferred_src = match url.host() {
                Some(Host::Ipv6(ip)) => Some(ip),
                _ => None,
            };
            let _ = self
                .remote_send_udp_hole_punch_packet(dst_peer_id, connector_addrs, preferred_src, url)
                .await;
        }
        let connected = udp::connect_with_socket(self.host.clone(), socket, remote_addr).await?;
        let tunnel = self
            .protocol
            .upgrade_client(ConnectedTransport::Udp(connected), url.clone())
            .await?;
        self.admit(tunnel, dst_peer_id).await
    }

    async fn collect_ipv6_hole_punch_candidates(&self) -> anyhow::Result<Vec<Ipv6Addr>> {
        let mut candidates = Vec::new();
        for ip in self
            .stun
            .get_stun_info()
            .public_ip
            .into_iter()
            .filter_map(|ip| ip.parse().ok())
        {
            if let IpAddr::V6(ip) = ip {
                self.push_ipv6_candidate(&mut candidates, ip).await;
            }
        }
        let interface_addrs = self.host.interface_addrs().await?;
        for ip in interface_addrs
            .interface_ipv6s
            .into_iter()
            .chain(interface_addrs.public_ipv6)
        {
            self.push_ipv6_candidate(&mut candidates, ip).await;
        }
        Ok(candidates)
    }

    async fn push_ipv6_candidate(&self, candidates: &mut Vec<Ipv6Addr>, ip: Ipv6Addr) {
        if candidates.len() < MAX_IPV6_HOLE_PUNCH_CONNECTOR_ADDRS
            && self.is_usable_public_ipv6(&ip).await
            && !candidates.contains(&ip)
        {
            candidates.push(ip);
        }
    }

    async fn is_usable_public_ipv6(&self, ip: &Ipv6Addr) -> bool {
        !self.peer_manager.is_easytier_managed_ipv6(ip).await
            && (self.options.testing
                || (!ip.is_loopback()
                    && !ip.is_unspecified()
                    && !ip.is_unique_local()
                    && !ip.is_unicast_link_local()
                    && !ip.is_multicast()))
    }

    async fn remote_send_udp_hole_punch_packet(
        &self,
        dst_peer_id: PeerId,
        connector_addrs: Vec<SocketAddr>,
        preferred_src_ipv6: Option<Ipv6Addr>,
        remote_url: &Url,
    ) -> anyhow::Result<()> {
        if remote_url.scheme() != "udp" {
            anyhow::bail!("UDP punch request requires a UDP listener: {remote_url}");
        }
        let listener_port = mapped_listener_port(remote_url)
            .ok_or_else(|| anyhow::anyhow!("listener has no port: {remote_url}"))?;
        let rpc_stub = self
            .peer_manager
            .get_peer_rpc_mgr()
            .rpc_client()
            .scoped_client::<DirectConnectorRpcClientFactory<BaseController>>(
            self.peer_manager.my_peer_id(),
            dst_peer_id,
            self.peer_manager.network_name().to_owned(),
        );
        rpc_stub
            .send_udp_hole_punch_packet(
                BaseController::default(),
                SendUdpHolePunchPacketRequest {
                    connector_addr: connector_addrs.first().copied().map(Into::into),
                    listener_port: listener_port as u32,
                    preferred_src_ipv6: preferred_src_ipv6.map(Into::into),
                    connector_addrs: connector_addrs.into_iter().map(Into::into).collect(),
                },
            )
            .await
            .with_context(|| format!("send UDP punch request to peer {dst_peer_id}"))?;
        Ok(())
    }

    async fn admit(
        &self,
        tunnel: Box<dyn Tunnel>,
        dst_peer_id: PeerId,
    ) -> anyhow::Result<(PeerId, PeerConnId)> {
        self.peer_manager
            .add_client_tunnel_with_peer_id_hint(
                tunnel,
                PeerConnectionOrigin::Direct,
                Some(dst_peer_id),
            )
            .await
            .map_err(Into::into)
    }
}

pub(crate) struct DirectConnectorRpcHandler<H>
where
    H: DirectConnectorHost,
{
    host: Arc<H>,
    peer_manager: Option<Weak<PeerManagerCore>>,
    running_listeners: Arc<dyn LocalListenerUrls>,
    socket_context: SocketContext,
    foreign_network: bool,
    stun: Option<Arc<dyn StunInfoProvider>>,
    transport_priority: Option<Arc<ArcSwap<TransportPriority>>>,
    stealth_mode: Option<Arc<ArcSwap<String>>>,
}

impl<H> Clone for DirectConnectorRpcHandler<H>
where
    H: DirectConnectorHost,
{
    fn clone(&self) -> Self {
        Self {
            host: self.host.clone(),
            peer_manager: self.peer_manager.clone(),
            running_listeners: self.running_listeners.clone(),
            socket_context: self.socket_context.clone(),
            foreign_network: self.foreign_network,
            stun: self.stun.clone(),
            transport_priority: self.transport_priority.clone(),
            stealth_mode: self.stealth_mode.clone(),
        }
    }
}

impl<H> DirectConnectorRpcHandler<H>
where
    H: DirectConnectorHost,
{
    pub fn new_for_foreign_network_with_stun(
        host: Arc<H>,
        running_listeners: Arc<dyn LocalListenerUrls>,
        socket_context: SocketContext,
        stun: Option<Arc<dyn StunInfoProvider>>,
    ) -> Self {
        Self {
            host,
            peer_manager: None,
            running_listeners,
            socket_context,
            foreign_network: true,
            stun,
            transport_priority: None,
            stealth_mode: None,
        }
    }

    fn new_with_running_listeners_and_stun(
        host: Arc<H>,
        peer_manager: Option<Weak<PeerManagerCore>>,
        running_listeners: Arc<dyn LocalListenerUrls>,
        socket_context: SocketContext,
        stun: Option<Arc<dyn StunInfoProvider>>,
    ) -> Self {
        Self {
            host,
            peer_manager,
            running_listeners,
            socket_context,
            foreign_network: false,
            stun,
            transport_priority: None,
            stealth_mode: None,
        }
    }

    pub fn with_transport_priority(
        mut self,
        transport_priority: Arc<ArcSwap<TransportPriority>>,
    ) -> Self {
        self.transport_priority = Some(transport_priority);
        self
    }

    pub fn with_stealth_mode(mut self, stealth_mode: Arc<ArcSwap<String>>) -> Self {
        self.stealth_mode = Some(stealth_mode);
        self
    }

    fn allows_passive_udp_hole_punch(&self) -> bool {
        if let Some(priority) = self.transport_priority.as_ref() {
            return priority.load().allows_passive_udp_hole_punch();
        }
        if let Some(pm) = self.peer_manager.as_ref().and_then(Weak::upgrade) {
            return pm.transport_priority().allows_passive_udp_hole_punch();
        }
        TransportPriority::auto().allows_passive_udp_hole_punch()
    }

    fn resolved_stealth_mode(&self, peer_manager: Option<&PeerManagerCore>) -> String {
        if let Some(stealth_mode) = self.stealth_mode.as_ref() {
            return stealth_mode.load().as_ref().clone();
        }
        if let Some(pm) = peer_manager {
            return pm.flags().stealth_mode;
        }
        String::new()
    }
}

fn apply_listener_stealth_query(mut url: Url, stealth_mode: &str) -> Url {
    if url.scheme().eq_ignore_ascii_case("quic-hy2")
        && stealth_mode.trim().eq_ignore_ascii_case("salamander")
        && !url
            .query_pairs()
            .any(|(key, _)| key.eq_ignore_ascii_case("stealth"))
    {
        url.query_pairs_mut().append_pair("stealth", "salamander");
    }
    url
}

async fn collect_address_observations<H>(
    host: &H,
    peer_manager: Option<&PeerManagerCore>,
    socket_context: &SocketContext,
    foreign_network: bool,
    stun_info: Option<&crate::proto::common::StunInfo>,
) -> GetIpListResponse
where
    H: DirectConnectorHost,
{
    let mut response = if foreign_network {
        host.collect_foreign_ip_addrs(socket_context).await
    } else {
        host.collect_ip_addrs(socket_context).await
    };
    if let Some(stun_info) = stun_info {
        for public_ip in &stun_info.public_ip {
            match public_ip.parse::<IpAddr>() {
                Ok(IpAddr::V4(ip)) => response.public_ipv4 = Some(ip.into()),
                Ok(IpAddr::V6(ip)) => response.public_ipv6 = Some(ip.into()),
                Err(_) => {}
            }
        }
    }
    if let Some(peer_manager) = peer_manager.filter(|_| !foreign_network) {
        let mut interface_ipv6s = Vec::with_capacity(response.interface_ipv6s.len());
        for ip in response.interface_ipv6s {
            if !peer_manager
                .is_easytier_managed_ipv6(&Ipv6Addr::from(ip))
                .await
            {
                interface_ipv6s.push(ip);
            }
        }
        response.interface_ipv6s = interface_ipv6s;
        if let Some(ip) = response.public_ipv6.map(Ipv6Addr::from)
            && peer_manager.is_easytier_managed_ipv6(&ip).await
        {
            response.public_ipv6 = None;
        }
    }
    response
}

pub(crate) struct ForeignDirectConnectorRpcRegistrar<H>
where
    H: DirectConnectorHost,
{
    host: Arc<H>,
    stun: Arc<dyn StunInfoProvider>,
    running_listeners: Arc<dyn LocalListenerUrls>,
    transport_priority: Option<Arc<ArcSwap<TransportPriority>>>,
    stealth_mode: Option<Arc<ArcSwap<String>>>,
}

impl<H> ForeignDirectConnectorRpcRegistrar<H>
where
    H: DirectConnectorHost,
{
    pub fn new_with_posture(
        host: Arc<H>,
        stun: Arc<dyn StunInfoProvider>,
        running_listeners: Arc<dyn LocalListenerUrls>,
        transport_priority: Arc<ArcSwap<TransportPriority>>,
        stealth_mode: Arc<ArcSwap<String>>,
    ) -> Self {
        Self {
            host,
            stun,
            running_listeners,
            transport_priority: Some(transport_priority),
            stealth_mode: Some(stealth_mode),
        }
    }
}

impl<H> ForeignNetworkRpcRegistrar for ForeignDirectConnectorRpcRegistrar<H>
where
    H: DirectConnectorHost,
{
    fn register_peer_rpc_services(
        &self,
        peer_rpc: &Arc<PeerRpcManager>,
        network_name: &str,
        socket_context: SocketContext,
    ) {
        let mut handler = DirectConnectorRpcHandler::new_for_foreign_network_with_stun(
            self.host.clone(),
            self.running_listeners.clone(),
            socket_context,
            Some(self.stun.clone()),
        );
        if let Some(priority) = self.transport_priority.as_ref() {
            handler = handler.with_transport_priority(priority.clone());
        }
        if let Some(stealth_mode) = self.stealth_mode.as_ref() {
            handler = handler.with_stealth_mode(stealth_mode.clone());
        }
        peer_rpc.rpc_server().registry().register(
            GeneratedDirectConnectorRpcServer::new(handler),
            network_name,
        );
    }
}

#[async_trait]
impl<H> DirectConnectorRpc for DirectConnectorRpcHandler<H>
where
    H: DirectConnectorHost,
{
    type Controller = BaseController;

    async fn get_ip_list(
        &self,
        _: BaseController,
        _: GetIpListRequest,
    ) -> rpc_types::error::Result<GetIpListResponse> {
        let peer_manager = self.peer_manager.as_ref().and_then(Weak::upgrade);
        let mut response = collect_address_observations(
            self.host.as_ref(),
            peer_manager.as_deref(),
            &self.socket_context,
            self.foreign_network,
            self.stun
                .as_deref()
                .map(StunInfoProvider::get_stun_info)
                .as_ref(),
        )
        .await;
        let stealth_mode = self.resolved_stealth_mode(peer_manager.as_deref());
        response.listeners = self
            .host
            .mapped_listeners()
            .into_iter()
            .chain(self.running_listeners.local_listener_urls())
            .map(|url| apply_listener_stealth_query(url, &stealth_mode))
            .map(Into::into)
            .collect();
        Ok(response)
    }

    async fn send_udp_hole_punch_packet(
        &self,
        _: BaseController,
        request: SendUdpHolePunchPacketRequest,
    ) -> rpc_types::error::Result<Void> {
        if !self.allows_passive_udp_hole_punch() {
            tracing::debug!("suppressing send_udp_hole_punch_packet under stealth-first posture");
            return Ok(Void::default());
        }
        let (listener_port, connector_addrs, preferred_src_ipv6) =
            connector_addrs_from_request(request)?;
        let peer_manager = self.peer_manager.as_ref().and_then(Weak::upgrade);
        let preferred_source = match preferred_src_ipv6.map(Ipv6Addr::from) {
            Some(ip) => {
                if self.foreign_network {
                    self.host
                        .preferred_foreign_ipv6_source(ip, self.socket_context.clone())
                        .await
                } else if let Some(peer_manager) = peer_manager.as_deref()
                    && peer_manager.is_easytier_managed_ipv6(&ip).await
                {
                    None
                } else {
                    self.host
                        .preferred_ipv6_source(ip, self.socket_context.clone())
                        .await
                }
            }
            None => None,
        };

        for _ in 0..3 {
            for connector_addr in &connector_addrs {
                let result = match connector_addr {
                    SocketAddr::V4(addr) => {
                        send_v4_hole_punch_control_packet(
                            self.host.as_ref(),
                            self.socket_context.clone(),
                            listener_port,
                            *addr,
                        )
                        .await
                    }
                    SocketAddr::V6(addr) => {
                        send_v6_hole_punch_control_packet(
                            self.host.as_ref(),
                            self.socket_context.clone(),
                            listener_port,
                            *addr,
                            preferred_source,
                        )
                        .await
                    }
                };
                if let Err(error) = result {
                    tracing::debug!(?error, ?connector_addr, "send UDP punch packet failed");
                }
            }
            crate::foundation::time::sleep(Duration::from_millis(30)).await;
        }
        Ok(Void::default())
    }
}

fn connector_addrs_from_request(
    request: SendUdpHolePunchPacketRequest,
) -> rpc_types::error::Result<(u16, Vec<SocketAddr>, Option<crate::proto::common::Ipv6Addr>)> {
    let listener_port = u16::try_from(request.listener_port)
        .map_err(|_| anyhow::anyhow!("listener_port out of range: {}", request.listener_port))?;
    let mut connector_addrs = request
        .connector_addrs
        .into_iter()
        .map(SocketAddr::from)
        .collect::<Vec<_>>();
    if connector_addrs.is_empty() {
        connector_addrs.push(
            request
                .connector_addr
                .ok_or_else(|| anyhow::anyhow!("connector_addr is required"))?
                .into(),
        );
    }
    let mut deduped = Vec::with_capacity(connector_addrs.len());
    for addr in connector_addrs {
        if !deduped.contains(&addr) {
            deduped.push(addr);
        }
        if deduped.len() >= MAX_UDP_HOLE_PUNCH_CONNECTOR_ADDRS {
            break;
        }
    }
    Ok((listener_port, deduped, request.preferred_src_ipv6))
}

fn mapped_listener_port(url: &Url) -> Option<u16> {
    url.port()
        .or_else(|| crate::connectivity::protocol::protocol_default_port(url.scheme()))
}

async fn resolve_mapped_listener_addrs(
    listener: &Url,
    context: SocketContext,
    dns: &dyn DnsResolver,
) -> anyhow::Result<Vec<SocketAddr>> {
    let port = mapped_listener_port(listener)
        .ok_or_else(|| anyhow::anyhow!("listener has no default port: {listener}"))?;
    resolve_url_addrs(
        listener,
        port,
        context.with_ip_version(IpVersion::Both),
        dns,
    )
    .await
}

fn resolve_literal_url(url: &Url, ip_version: IpVersion) -> anyhow::Result<SocketAddr> {
    let port =
        mapped_listener_port(url).ok_or_else(|| anyhow::anyhow!("listener has no port: {url}"))?;
    match (url.host(), ip_version) {
        (Some(Host::Ipv4(ip)), IpVersion::V4 | IpVersion::Both) => {
            Ok(SocketAddr::new(IpAddr::V4(ip), port))
        }
        (Some(Host::Ipv6(ip)), IpVersion::V6 | IpVersion::Both) => {
            Ok(SocketAddr::new(IpAddr::V6(ip), port))
        }
        _ => anyhow::bail!("URL host does not match {ip_version:?}: {url}"),
    }
}

fn is_usable_sni_domain(domain: &str) -> bool {
    let trimmed = domain.trim().trim_end_matches('.');
    let bytes = trimmed.as_bytes();
    !(trimmed.is_empty()
        || trimmed.parse::<IpAddr>().is_ok()
        || trimmed.eq_ignore_ascii_case("localhost")
        || (bytes.len() >= 6 && bytes[bytes.len() - 6..].eq_ignore_ascii_case(b".local")))
}

fn is_interface_candidate(url: &Url, interface_ipv4s: &HashSet<Ipv4Addr>) -> bool {
    // Non-special schemes such as tcp can expose an IPv4 literal as a domain.
    url.host_str()
        .and_then(|host| host.parse::<Ipv4Addr>().ok())
        .is_some_and(|ip| interface_ipv4s.contains(&ip))
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_broadcast()
        && !ip.is_unspecified()
}

#[cfg(test)]
mod tests {
    mod scheduling;

    use std::sync::atomic::Ordering;

    use super::*;
    use crate::{
        config::{IpPrefix, peers::PeerRuntimeSnapshot},
        connectivity::NoLocalListeners,
        host::{
            packet::host_packet_channel,
            testkit::{TestDns, TestHost, TestTcpSocket, TestUdpSocket},
        },
        peers::peer_manager::PortablePeerManagerConfig,
        proto::common::StunInfo,
    };

    struct UnusedStunAndProtocol;

    #[async_trait]
    impl StunInfoProvider for UnusedStunAndProtocol {
        fn get_stun_info(&self) -> StunInfo {
            StunInfo::default()
        }

        async fn get_udp_port_mapping(&self, _local_port: u16) -> anyhow::Result<SocketAddr> {
            anyhow::bail!("unused")
        }

        async fn get_tcp_port_mapping(&self, _local_port: u16) -> anyhow::Result<SocketAddr> {
            anyhow::bail!("unused")
        }

        fn update_stun_info(&self) {}
    }

    #[async_trait]
    impl StunSocketMapper<TestUdpSocket> for UnusedStunAndProtocol {
        async fn get_udp_port_mapping_with_socket(
            &self,
            _socket: Arc<TestUdpSocket>,
        ) -> anyhow::Result<SocketAddr> {
            anyhow::bail!("unused")
        }
    }

    #[async_trait]
    impl ClientProtocolUpgrader<TestTcpSocket> for UnusedStunAndProtocol {
        fn supports_scheme(&self, _scheme: &str) -> bool {
            true
        }

        async fn upgrade_client(
            &self,
            _connected: ConnectedTransport<TestTcpSocket>,
            _requested_url: Url,
        ) -> anyhow::Result<Box<dyn Tunnel>> {
            anyhow::bail!("unused")
        }
    }

    impl<H> DirectConnectorRpcHandler<H>
    where
        H: DirectConnectorHost,
    {
        pub(crate) fn new_with_stun(
            host: Arc<H>,
            socket_context: SocketContext,
            stun: Option<Arc<dyn StunInfoProvider>>,
        ) -> Self {
            let running_listeners = Arc::new(NoLocalListeners);
            Self {
                host,
                peer_manager: None,
                running_listeners,
                socket_context,
                foreign_network: false,
                stun,
                transport_priority: None,
                stealth_mode: None,
            }
        }
    }

    #[test]
    fn faketcp_uses_specialized_tcp_socket_without_interface_binding() {
        let transport =
            DirectTransport::from_url(&"faketcp://127.0.0.1:11013".parse().unwrap()).unwrap();

        assert_eq!(transport, DirectTransport::Tcp(TcpSocketPurpose::FakeTcp));
        assert!(!transport.supports_interface_bind());
        assert!(!transport.is_udp());
    }

    #[test]
    fn connector_address_request_deduplicates_and_caps() {
        let mut request = SendUdpHolePunchPacketRequest {
            listener_port: 11010,
            ..Default::default()
        };
        for port in 1..=20 {
            request
                .connector_addrs
                .push(SocketAddr::from(([127, 0, 0, 1], port)).into());
        }
        request
            .connector_addrs
            .push(SocketAddr::from(([127, 0, 0, 1], 1)).into());

        let (_, addrs, _) = connector_addrs_from_request(request).unwrap();
        assert_eq!(addrs.len(), MAX_UDP_HOLE_PUNCH_CONNECTOR_ADDRS);
        assert_eq!(addrs[0], SocketAddr::from(([127, 0, 0, 1], 1)));
    }

    #[tokio::test]
    async fn public_ipv6_udp_refuses_easytier_managed_local_source() {
        // TestHost reports [::1] as the local source for every IPv6 remote.
        let mut runtime = PeerRuntimeSnapshot::default().runtime;
        runtime.core.routes.ipv6 = Some(IpPrefix::new("::1".parse().unwrap(), 128).unwrap());
        let (packet_tx, _packet_rx) = host_packet_channel();
        let peer_manager = Arc::new(
            PeerManagerCore::new_portable_for_test(
                PortablePeerManagerConfig::new(runtime),
                packet_tx,
            )
            .unwrap(),
        );
        let host = Arc::new(TestHost::default());
        let unused = Arc::new(UnusedStunAndProtocol);
        let data = DirectConnectorData {
            peer_manager,
            host: host.clone(),
            protected_tcp_ports: Arc::default(),
            stun: unused.clone(),
            running_listeners: Arc::new(NoLocalListeners),
            dns: Arc::new(TestDns),
            protocol: unused,
            options: DirectConnectorOptions::default(),
            listener_blacklist: ExpiringSet::default(),
            peer_blacklist: ExpiringSet::default(),
            upgrade_cooldowns: parking_lot::Mutex::new(UpgradeCooldownTracker::new()),
        };

        let error = data
            .connect_public_ipv6(2, &"udp://[2001:db8::2]:11010".parse().unwrap())
            .await
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("refusing overlay-backed underlay connection"),
            "{error:#}"
        );
        assert_eq!(host.udp_binds.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn expiring_set_removes_expired_entries() {
        let set = ExpiringSet::default();
        set.insert(7u32, Duration::ZERO);
        assert!(!set.contains(&7));
    }

    #[tokio::test]
    async fn connect_ordinary_preserves_case_insensitive_sni_and_uses_punycode_domain() {
        use std::sync::Mutex as StdMutex;

        use crate::connectivity::manual::{ManualConnectorHost, ManualInterfaceAddrs};
        use crate::host::dns::{DnsQuery, DnsResolver};
        use crate::socket::tcp::VirtualTcpSocketFactory;

        struct FixedDns;

        #[async_trait]
        impl DnsResolver for FixedDns {
            async fn resolve(&self, _query: DnsQuery) -> anyhow::Result<Vec<IpAddr>> {
                Ok(vec!["198.51.100.5".parse().unwrap()])
            }
        }

        struct CaptureExternalHost {
            urls: StdMutex<Vec<Url>>,
        }

        #[async_trait]
        impl VirtualUdpSocketFactory for CaptureExternalHost {
            type Socket = TestUdpSocket;

            async fn bind_udp(&self, options: UdpBindOptions) -> anyhow::Result<Arc<Self::Socket>> {
                TestHost::default().bind_udp(options).await
            }
        }

        #[async_trait]
        impl VirtualTcpSocketFactory for CaptureExternalHost {
            type Socket = TestTcpSocket;

            async fn connect_tcp(
                &self,
                options: crate::socket::tcp::TcpConnectOptions,
            ) -> anyhow::Result<Self::Socket> {
                TestHost::default().connect_tcp(options).await
            }
        }

        #[async_trait]
        impl ManualConnectorHost for CaptureExternalHost {
            async fn local_addr_for_remote(
                &self,
                _remote_addr: SocketAddr,
                _context: SocketContext,
            ) -> anyhow::Result<SocketAddr> {
                Ok("127.0.0.1:0".parse().unwrap())
            }

            async fn interface_addrs(&self) -> anyhow::Result<ManualInterfaceAddrs> {
                Ok(ManualInterfaceAddrs {
                    interface_ipv4s: Vec::new(),
                    interface_ipv6s: Vec::new(),
                    public_ipv6: None,
                })
            }

            fn supports_external_tunnel(&self, scheme: &str) -> bool {
                scheme == "quic-hy2"
            }

            async fn connect_external_tunnel(
                &self,
                url: &Url,
            ) -> anyhow::Result<Option<Box<dyn Tunnel>>> {
                self.urls.lock().unwrap().push(url.clone());
                anyhow::bail!("captured external url")
            }
        }

        #[async_trait]
        impl DirectConnectorHost for CaptureExternalHost {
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

        let (packet_tx, _packet_rx) = host_packet_channel();
        let peer_manager = Arc::new(
            PeerManagerCore::new_portable_for_test(
                PortablePeerManagerConfig::new(PeerRuntimeSnapshot::default().runtime),
                packet_tx,
            )
            .unwrap(),
        );
        let host = Arc::new(CaptureExternalHost {
            urls: StdMutex::new(Vec::new()),
        });
        let unused = Arc::new(UnusedStunAndProtocol);
        let data = DirectConnectorData {
            peer_manager,
            host: host.clone(),
            protected_tcp_ports: Arc::default(),
            stun: unused.clone(),
            running_listeners: Arc::new(NoLocalListeners),
            dns: Arc::new(FixedDns),
            protocol: unused,
            options: DirectConnectorOptions::default(),
            listener_blacklist: ExpiringSet::default(),
            peer_blacklist: ExpiringSet::default(),
            upgrade_cooldowns: parking_lot::Mutex::new(UpgradeCooldownTracker::new()),
        };

        // Explicit uppercase ?SNI= must not be duplicated with another ?sni=.
        let _ = data
            .connect_ordinary(
                2,
                "quic-hy2://edge.example.com:11014?SNI=custom.example"
                    .parse()
                    .unwrap(),
            )
            .await;

        // IDN host without ?sni= should populate punycode ASCII domain as ?sni=.
        let _ = data
            .connect_ordinary(2, "quic-hy2://bücher.example:11014".parse().unwrap())
            .await;

        let captured = host.urls.lock().unwrap().clone();
        assert_eq!(captured.len(), 2);
        assert_eq!(
            captured[0].as_str(),
            "quic-hy2://198.51.100.5:11014?SNI=custom.example"
        );
        assert_eq!(
            captured[1].as_str(),
            "quic-hy2://198.51.100.5:11014?sni=xn--bcher-kva.example"
        );
    }

    #[tokio::test]
    async fn connect_ordinary_seam_a_injects_sni_and_uses_punycode_domain() {
        use std::sync::Mutex as StdMutex;

        use crate::connectivity::manual::{ManualConnectorHost, ManualInterfaceAddrs};
        use crate::host::dns::{DnsQuery, DnsResolver};
        use crate::socket::tcp::{TcpConnectOptions, VirtualTcpSocketFactory};

        struct FixedDns;

        #[async_trait]
        impl DnsResolver for FixedDns {
            async fn resolve(&self, _query: DnsQuery) -> anyhow::Result<Vec<IpAddr>> {
                Ok(vec!["198.51.100.5".parse().unwrap()])
            }
        }

        struct CaptureSeamAHost;

        #[async_trait]
        impl VirtualTcpSocketFactory for CaptureSeamAHost {
            type Socket = TestTcpSocket;

            async fn connect_tcp(
                &self,
                _options: TcpConnectOptions,
            ) -> anyhow::Result<Self::Socket> {
                Ok(TestTcpSocket(tokio::io::duplex(64).0))
            }
        }

        #[async_trait]
        impl VirtualUdpSocketFactory for CaptureSeamAHost {
            type Socket = TestUdpSocket;

            async fn bind_udp(&self, options: UdpBindOptions) -> anyhow::Result<Arc<Self::Socket>> {
                TestHost::default().bind_udp(options).await
            }
        }

        #[async_trait]
        impl ManualConnectorHost for CaptureSeamAHost {
            async fn local_addr_for_remote(
                &self,
                _remote_addr: SocketAddr,
                _context: SocketContext,
            ) -> anyhow::Result<SocketAddr> {
                Ok("127.0.0.1:0".parse().unwrap())
            }

            async fn interface_addrs(&self) -> anyhow::Result<ManualInterfaceAddrs> {
                Ok(ManualInterfaceAddrs {
                    interface_ipv4s: Vec::new(),
                    interface_ipv6s: Vec::new(),
                    public_ipv6: None,
                })
            }
        }

        #[async_trait]
        impl DirectConnectorHost for CaptureSeamAHost {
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

        struct CaptureSeamAProtocol {
            urls: StdMutex<Vec<Url>>,
        }

        #[async_trait]
        impl ClientProtocolUpgrader<TestTcpSocket> for CaptureSeamAProtocol {
            fn supports_scheme(&self, scheme: &str) -> bool {
                scheme == "tls-stealth"
            }

            async fn upgrade_client(
                &self,
                _connected: ConnectedTransport<TestTcpSocket>,
                requested_url: Url,
            ) -> anyhow::Result<Box<dyn Tunnel>> {
                self.urls.lock().unwrap().push(requested_url);
                anyhow::bail!("captured seam-a url")
            }
        }

        let (packet_tx, _packet_rx) = host_packet_channel();
        let peer_manager = Arc::new(
            PeerManagerCore::new_portable_for_test(
                PortablePeerManagerConfig::new(PeerRuntimeSnapshot::default().runtime),
                packet_tx,
            )
            .unwrap(),
        );
        let protocol = Arc::new(CaptureSeamAProtocol {
            urls: StdMutex::new(Vec::new()),
        });
        let unused = Arc::new(UnusedStunAndProtocol);
        let data = DirectConnectorData {
            peer_manager,
            host: Arc::new(CaptureSeamAHost),
            protected_tcp_ports: Arc::default(),
            stun: unused,
            running_listeners: Arc::new(NoLocalListeners),
            dns: Arc::new(FixedDns),
            protocol: protocol.clone(),
            options: DirectConnectorOptions::default(),
            listener_blacklist: ExpiringSet::default(),
            peer_blacklist: ExpiringSet::default(),
            upgrade_cooldowns: parking_lot::Mutex::new(UpgradeCooldownTracker::new()),
        };

        let _ = data
            .connect_ordinary(
                2,
                "tls-stealth://edge.example.com:11014?SNI=custom.example"
                    .parse()
                    .unwrap(),
            )
            .await;

        let _ = data
            .connect_ordinary(2, "tls-stealth://bücher.example:11014".parse().unwrap())
            .await;

        let _ = data
            .connect_ordinary(2, "tls-stealth://localhost:11014".parse().unwrap())
            .await;

        let _ = data
            .connect_ordinary(2, "tls-stealth://printer.LOCAL:11014".parse().unwrap())
            .await;

        let captured = protocol.urls.lock().unwrap().clone();
        assert_eq!(captured.len(), 4);
        assert_eq!(
            captured[0].as_str(),
            "tls-stealth://edge.example.com:11014?SNI=custom.example"
        );
        assert_eq!(
            captured[1].as_str(),
            "tls-stealth://xn--bcher-kva.example:11014?sni=xn--bcher-kva.example"
        );
        assert_eq!(captured[2].as_str(), "tls-stealth://localhost:11014");
        assert_eq!(captured[3].as_str(), "tls-stealth://printer.local:11014");
    }

    #[tokio::test]
    async fn direct_connector_caches_expanded_listeners_and_schedules_one_shot_warm_for_rank0() {
        use crate::{
            peers::PeerConnectionOrigin,
            tunnel::{ring::create_ring_tunnel_pair, wrapper::TunnelWrapper},
        };

        let mut runtime = PeerRuntimeSnapshot::default().runtime;
        runtime.core.peer_policy.encryption_required = false;
        let mut cfg = PortablePeerManagerConfig::new(runtime);
        cfg.snapshot.flags.transport_priority = "stealth-first".to_owned();
        let (packet_tx, _packet_rx) = host_packet_channel();
        let local_pm =
            Arc::new(PeerManagerCore::new_portable_for_test(cfg.clone(), packet_tx).unwrap());
        local_pm.run().await.unwrap();

        let (r_tx, _r_rx) = host_packet_channel();
        let remote_pm = Arc::new(PeerManagerCore::new_portable_for_test(cfg, r_tx).unwrap());
        remote_pm.run().await.unwrap();

        let (c_ring, s_ring) = create_ring_tunnel_pair();
        let (c_r, c_w) = c_ring.split();
        let (s_r, s_w) = s_ring.split();
        let c_tun: Box<dyn Tunnel> = Box::new(TunnelWrapper::new(
            c_r,
            c_w,
            Some(crate::proto::common::TunnelInfo {
                tunnel_type: "quic-hy2".to_owned(),
                local_addr: None,
                remote_addr: Some(
                    "quic-hy2://198.51.100.50:11014?stealth=salamander"
                        .parse::<Url>()
                        .unwrap()
                        .into(),
                ),
                resolved_remote_addr: None,
            }),
        ));
        let s_tun: Box<dyn Tunnel> = Box::new(TunnelWrapper::new(
            s_r,
            s_w,
            Some(crate::proto::common::TunnelInfo {
                tunnel_type: "quic-hy2".to_owned(),
                local_addr: None,
                remote_addr: Some(
                    "quic-hy2://198.51.100.99:55555"
                        .parse::<Url>()
                        .unwrap()
                        .into(),
                ),
                resolved_remote_addr: None,
            }),
        ));
        let (c_res, s_res) = tokio::join!(
            remote_pm.add_client_tunnel(c_tun),
            local_pm.add_tunnel_as_server_with_origin(s_tun, PeerConnectionOrigin::Listener),
        );
        c_res.unwrap();
        let (remote_peer_id, _) = s_res.unwrap();

        // Wait until OSPF route converges so collect_peers_need_task sees remote_peer_id.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if local_pm
                    .get_route()
                    .list_routes()
                    .await
                    .iter()
                    .any(|r| r.peer_id == remote_peer_id)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("route must include directly connected peer");

        let host = Arc::new(TestHost::default());
        let unused = Arc::new(UnusedStunAndProtocol);
        let data = Arc::new(DirectConnectorData {
            peer_manager: local_pm.clone(),
            host,
            protected_tcp_ports: Arc::default(),
            stun: unused.clone(),
            running_listeners: Arc::new(NoLocalListeners),
            dns: Arc::new(TestDns),
            protocol: unused,
            options: DirectConnectorOptions::default(),
            listener_blacklist: ExpiringSet::default(),
            peer_blacklist: ExpiringSet::default(),
            upgrade_cooldowns: parking_lot::Mutex::new(UpgradeCooldownTracker::new()),
        });
        let launcher = DirectConnectorLauncher(data.clone());
        let priority = local_pm.transport_priority();
        assert_eq!(
            local_pm.peer_best_direct_priority_rank(remote_peer_id, &priority),
            0
        );
        assert!(
            launcher
                .collect_peers_need_task()
                .await
                .contains(&remote_peer_id)
        );

        // Recording GetIpListResponse expands 0.0.0.0 / [::] and stops further cache-warm scheduling.
        let response = GetIpListResponse {
            public_ipv4: Some(Ipv4Addr::new(203, 0, 113, 30).into()),
            interface_ipv4s: vec![Ipv4Addr::new(192, 0, 2, 30).into()],
            public_ipv6: Some("2001:db8::30".parse::<Ipv6Addr>().unwrap().into()),
            listeners: vec![
                Url::parse("quic-hy2://0.0.0.0:11014?stealth=salamander")
                    .unwrap()
                    .into(),
                Url::parse("quic-hy2://[::]:11014?stealth=salamander")
                    .unwrap()
                    .into(),
                Url::parse("tcp://0.0.0.0:11010").unwrap().into(),
                Url::parse("ring://00000000-0000-0000-0000-000000000001")
                    .unwrap()
                    .into(),
            ],
            ..Default::default()
        };
        data.record_peer_listeners_from_ip_list(remote_peer_id, &response)
            .await;

        assert!(local_pm.has_cached_peer_listeners(remote_peer_id));
        assert!(
            !launcher
                .collect_peers_need_task()
                .await
                .contains(&remote_peer_id)
        );
        assert_eq!(
            local_pm.live_outbound_peer_urls(),
            vec![
                "quic-hy2://203.0.113.30:11014?stealth=salamander"
                    .parse()
                    .unwrap(),
                "quic-hy2://192.0.2.30:11014?stealth=salamander"
                    .parse()
                    .unwrap(),
                "quic-hy2://[2001:db8::30]:11014?stealth=salamander"
                    .parse()
                    .unwrap(),
            ]
        );

        local_pm.clear_resources().await;
        remote_pm.clear_resources().await;
    }

    #[tokio::test]
    async fn direct_classified_udp_races_upgrade_past_unreachable_bind_addr() {
        use crate::{
            connectivity::manual::{ManualConnectorHost, ManualInterfaceAddrs},
            proto::common::TunnelInfo,
            socket::{
                tcp::{TcpConnectOptions, VirtualTcpSocketFactory},
                udp::UdpSessionSocket as _,
            },
            tunnel::{ring::create_ring_tunnel_pair, wrapper::TunnelWrapper},
        };

        struct RaceDirectHost;

        #[async_trait]
        impl VirtualTcpSocketFactory for RaceDirectHost {
            type Socket = TestTcpSocket;

            async fn connect_tcp(
                &self,
                _options: TcpConnectOptions,
            ) -> anyhow::Result<Self::Socket> {
                anyhow::bail!("unexpected tcp connect in classified UDP test")
            }
        }

        #[async_trait]
        impl VirtualUdpSocketFactory for RaceDirectHost {
            type Socket = TestUdpSocket;

            async fn bind_udp(&self, options: UdpBindOptions) -> anyhow::Result<Arc<Self::Socket>> {
                let local_addr = options
                    .local_addr
                    .unwrap_or_else(|| "0.0.0.0:0".parse().unwrap());
                let ip = local_addr.ip();
                if ip == IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20)) {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                let port = if local_addr.port() == 0 {
                    40000
                } else {
                    local_addr.port()
                };
                Ok(Arc::new(TestUdpSocket(SocketAddr::new(ip, port))))
            }
        }

        #[async_trait]
        impl ManualConnectorHost for RaceDirectHost {
            async fn local_addr_for_remote(
                &self,
                remote_addr: SocketAddr,
                _context: SocketContext,
            ) -> anyhow::Result<SocketAddr> {
                Ok(remote_addr)
            }

            async fn interface_addrs(&self) -> anyhow::Result<ManualInterfaceAddrs> {
                Ok(ManualInterfaceAddrs {
                    interface_ipv4s: vec![
                        Ipv4Addr::new(192, 0, 2, 10),
                        Ipv4Addr::new(192, 0, 2, 20),
                    ],
                    interface_ipv6s: Vec::new(),
                    public_ipv6: None,
                })
            }
        }

        #[async_trait]
        impl DirectConnectorHost for RaceDirectHost {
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

        struct RaceDirectProtocol {
            remote_pm: Arc<PeerManagerCore>,
        }

        #[async_trait]
        impl ClientProtocolUpgrader<TestTcpSocket> for RaceDirectProtocol {
            fn supports_scheme(&self, scheme: &str) -> bool {
                matches!(scheme, "quic" | "wg")
            }

            async fn upgrade_client(
                &self,
                connected: ConnectedTransport<TestTcpSocket>,
                requested_url: Url,
            ) -> anyhow::Result<Box<dyn Tunnel>> {
                let ConnectedTransport::Udp(udp) = connected else {
                    anyhow::bail!("expected UDP transport");
                };
                let local_addr = udp.session().local_addr()?;
                if local_addr.ip() == IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)) {
                    std::future::pending::<anyhow::Result<Box<dyn Tunnel>>>().await
                } else if local_addr.ip() == IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20)) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    let (c_ring, s_ring) = create_ring_tunnel_pair();
                    let (c_r, c_w) = c_ring.split();
                    let (s_r, s_w) = s_ring.split();
                    let scheme = requested_url.scheme().to_owned();
                    let local_url: Url = format!("{scheme}://{local_addr}").parse().unwrap();
                    let c_tun: Box<dyn Tunnel> = Box::new(TunnelWrapper::new(
                        c_r,
                        c_w,
                        Some(TunnelInfo {
                            tunnel_type: scheme.clone(),
                            local_addr: Some(local_url.clone().into()),
                            remote_addr: Some(requested_url.clone().into()),
                            resolved_remote_addr: Some(requested_url.clone().into()),
                        }),
                    ));
                    let s_tun: Box<dyn Tunnel> = Box::new(TunnelWrapper::new(
                        s_r,
                        s_w,
                        Some(TunnelInfo {
                            tunnel_type: scheme,
                            local_addr: Some(requested_url.into()),
                            remote_addr: Some(local_url.clone().into()),
                            resolved_remote_addr: Some(local_url.into()),
                        }),
                    ));
                    let remote_pm = self.remote_pm.clone();
                    tokio::spawn(async move {
                        let _ = remote_pm.add_tunnel_as_server(s_tun).await;
                    });
                    Ok(c_tun)
                } else {
                    anyhow::bail!("unexpected bind addr {local_addr}")
                }
            }
        }

        let mut runtime = PeerRuntimeSnapshot::default().runtime;
        runtime.core.peer_policy.encryption_required = false;
        let cfg = PortablePeerManagerConfig::new(runtime);
        let (l_tx, _l_rx) = host_packet_channel();
        let local_pm = Arc::new(PeerManagerCore::new_portable_for_test(cfg.clone(), l_tx).unwrap());
        local_pm.run().await.unwrap();
        let (r_tx, _r_rx) = host_packet_channel();
        let remote_pm = Arc::new(PeerManagerCore::new_portable_for_test(cfg, r_tx).unwrap());
        remote_pm.run().await.unwrap();

        let data = DirectConnectorData {
            peer_manager: local_pm.clone(),
            host: Arc::new(RaceDirectHost),
            protected_tcp_ports: Arc::default(),
            stun: Arc::new(UnusedStunAndProtocol),
            running_listeners: Arc::new(NoLocalListeners),
            dns: Arc::new(TestDns),
            protocol: Arc::new(RaceDirectProtocol {
                remote_pm: remote_pm.clone(),
            }),
            options: DirectConnectorOptions {
                bind_device: true,
                allow_interface_bind: true,
                ..DirectConnectorOptions::default()
            },
            listener_blacklist: ExpiringSet::default(),
            peer_blacklist: ExpiringSet::default(),
            upgrade_cooldowns: parking_lot::Mutex::new(UpgradeCooldownTracker::new()),
        };

        let remote_peer_id = remote_pm.my_peer_id();
        for trial in 0..20usize {
            let url: Url = if trial % 2 == 0 {
                "quic://198.51.100.1:11012"
            } else {
                "wg://198.51.100.1:11011"
            }
            .parse()
            .unwrap();
            let (peer_id, conn_id) = data
                .connect_ordinary(remote_peer_id, url.clone())
                .await
                .unwrap_or_else(|err| panic!("direct trial {trial} ({url}) failed: {err:#}"));
            assert_eq!(peer_id, remote_peer_id);
            let _ = data.peer_manager.close_peer_conn(peer_id, &conn_id).await;
            let _ = remote_pm
                .get_peer_map()
                .close_peer(local_pm.my_peer_id())
                .await;
        }

        local_pm.clear_resources().await;
        remote_pm.clear_resources().await;
    }

    #[tokio::test(start_paused = true)]
    async fn direct_connect_ordinary_honors_10s_stealth_timeout_and_3s_ordinary_timeout() {
        use crate::{
            connectivity::manual::{ManualConnectorHost, ManualInterfaceAddrs},
            socket::tcp::{TcpConnectOptions, VirtualTcpSocketFactory},
        };

        struct SlowDialHost;

        #[async_trait]
        impl VirtualUdpSocketFactory for SlowDialHost {
            type Socket = TestUdpSocket;

            async fn bind_udp(&self, options: UdpBindOptions) -> anyhow::Result<Arc<Self::Socket>> {
                TestHost::default().bind_udp(options).await
            }
        }

        #[async_trait]
        impl VirtualTcpSocketFactory for SlowDialHost {
            type Socket = TestTcpSocket;

            async fn connect_tcp(
                &self,
                _options: TcpConnectOptions,
            ) -> anyhow::Result<Self::Socket> {
                tokio::time::sleep(Duration::from_secs(4)).await;
                Ok(TestTcpSocket(tokio::io::duplex(64).0))
            }
        }

        #[async_trait]
        impl ManualConnectorHost for SlowDialHost {
            async fn local_addr_for_remote(
                &self,
                remote_addr: SocketAddr,
                _context: SocketContext,
            ) -> anyhow::Result<SocketAddr> {
                Ok(remote_addr)
            }

            async fn interface_addrs(&self) -> anyhow::Result<ManualInterfaceAddrs> {
                Ok(ManualInterfaceAddrs {
                    interface_ipv4s: Vec::new(),
                    interface_ipv6s: Vec::new(),
                    public_ipv6: None,
                })
            }

            fn supports_external_tunnel(&self, scheme: &str) -> bool {
                scheme == "quic-hy2"
            }

            async fn connect_external_tunnel(
                &self,
                _url: &Url,
            ) -> anyhow::Result<Option<Box<dyn Tunnel>>> {
                tokio::time::sleep(Duration::from_secs(4)).await;
                anyhow::bail!("reached_external_hy2")
            }
        }

        #[async_trait]
        impl DirectConnectorHost for SlowDialHost {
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

        struct SlowTlsProtocol;

        #[async_trait]
        impl ClientProtocolUpgrader<TestTcpSocket> for SlowTlsProtocol {
            fn supports_scheme(&self, scheme: &str) -> bool {
                matches!(scheme, "tcp" | "tls-stealth")
            }

            async fn upgrade_client(
                &self,
                _connected: ConnectedTransport<TestTcpSocket>,
                _requested_url: Url,
            ) -> anyhow::Result<Box<dyn Tunnel>> {
                anyhow::bail!("reached_upgrade")
            }
        }

        let (packet_tx, _packet_rx) = host_packet_channel();
        let peer_manager = Arc::new(
            PeerManagerCore::new_portable_for_test(
                PortablePeerManagerConfig::new(PeerRuntimeSnapshot::default().runtime),
                packet_tx,
            )
            .unwrap(),
        );
        let data = DirectConnectorData {
            peer_manager,
            host: Arc::new(SlowDialHost),
            protected_tcp_ports: Arc::default(),
            stun: Arc::new(UnusedStunAndProtocol),
            running_listeners: Arc::new(NoLocalListeners),
            dns: Arc::new(TestDns),
            protocol: Arc::new(SlowTlsProtocol),
            options: DirectConnectorOptions::default(),
            listener_blacklist: ExpiringSet::default(),
            peer_blacklist: ExpiringSet::default(),
            upgrade_cooldowns: parking_lot::Mutex::new(UpgradeCooldownTracker::new()),
        };

        assert_eq!(
            data.connect_timeout_for_url(&"quic-hy2://198.51.100.1:11014".parse().unwrap()),
            Duration::from_secs(10)
        );
        assert_eq!(
            data.connect_timeout_for_url(&"tls-stealth://198.51.100.1:11014".parse().unwrap()),
            Duration::from_secs(10)
        );
        assert_eq!(
            data.connect_timeout_for_url(&"tcp://198.51.100.1:11010".parse().unwrap()),
            Duration::from_secs(3)
        );

        // 4s tls-stealth dial must survive past 3s and reach upgrade_client ("reached_upgrade").
        let tls_err = data
            .connect_ordinary(2, "tls-stealth://198.51.100.1:11014".parse().unwrap())
            .await
            .unwrap_err();
        assert!(
            tls_err.to_string().contains("reached_upgrade"),
            "4s tls-stealth dial must not time out at 3s: {tls_err:#}"
        );

        // 4s quic-hy2 external dial must survive past 3s too.
        let hy2_err = data
            .connect_ordinary(2, "quic-hy2://198.51.100.1:11014".parse().unwrap())
            .await
            .unwrap_err();
        assert!(
            hy2_err.to_string().contains("reached_external_hy2"),
            "4s quic-hy2 dial must not time out at 3s: {hy2_err:#}"
        );

        // 4s tcp dial must still time out at 3s.
        let tcp_err = data
            .connect_ordinary(2, "tcp://198.51.100.1:11010".parse().unwrap())
            .await
            .unwrap_err();
        assert!(
            !tcp_err.to_string().contains("reached_upgrade"),
            "4s tcp dial must still time out at 3s: {tcp_err:#}"
        );
    }
}
