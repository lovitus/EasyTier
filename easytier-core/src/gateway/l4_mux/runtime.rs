use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

use atomic_shim::AtomicU64;
use dashmap::{DashMap, DashSet};
use easytier_proto::{acl::Protocol, common::PeerFeatureFlag};
use parking_lot::Mutex;
use quanta::Instant;
use tokio::{
    sync::{Mutex as AsyncMutex, mpsc, oneshot},
    task::{AbortHandle, JoinSet},
};

use crate::{
    config::{
        MemoryTier, PeerId,
        memory_tier::{l4_mux_initial_rx_window, l4_mux_udp_ingress_cap},
        runtime::CoreRuntimeConfigStore,
    },
    connectivity::protocol::protocol_uses_udp,
    foundation::{
        task::reap_joinset_background,
        time::{self, Duration},
    },
    gateway::proxy::cidr_table::{ProxyCidrSnapshot, ProxyCidrTable},
    host::dns::{DnsQuery, DnsResolver},
    listener::RunningListenerRegistry,
    packet::ZCPacket,
    peers::{
        PeerPacketFilter, PeerPacketFilterResult, context::PeerContextEvent,
        peer_manager::PeerManagerCore,
    },
    process_runtime::ProtectedTcpPortRegistry,
    socket::{
        SocketContext,
        tcp::{TcpBindOptions, TcpConnectOptions, VirtualTcpSocketFactory},
        udp::VirtualUdpSocketFactory,
    },
};

use super::{
    codec::{
        L4_MUX_VERSION, L4MuxCodecError, L4MuxErrorCode, L4MuxHeader, L4MuxMsgType, L4MuxRst,
        L4MuxSyn, L4MuxSynAck, L4MuxTargetAddr, L4MuxTcpFrame, L4MuxUdpFrame,
    },
    stream::{
        L4MuxStream, L4MuxStreamConfig, L4MuxStreamHandle, L4MuxStreamIdentity,
        L4MuxStreamLifecycleSink, L4MuxTransport,
    },
    udp::{
        L4_MUX_UDP_SOCKET_CHANNEL_CAP, L4MuxUdpBackend, L4MuxUdpFragReassembler, L4MuxUdpNatKey,
        L4MuxUdpNatTable, L4MuxUdpSocketHandle,
    },
};

pub const L4_MUX_MAX_TOTAL_STREAMS: usize = 4_096;
pub const L4_MUX_MAX_PER_PEER_STREAMS: usize = 2_048;
pub const L4_MUX_RESPONDER_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const L4_MUX_FAST_FALLBACK_BUDGET: Duration = Duration::from_millis(1_500);
pub const L4_MUX_FALLBACK_BACKOFF_TTL: Duration = Duration::from_secs(30);
#[allow(dead_code)]
pub const L4_MUX_UDP_INGRESS_QUEUE_CAP: usize = l4_mux_udp_ingress_cap(MemoryTier::default_const());
const L4_MUX_UNKNOWN_RST_MIN_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct L4MuxMetricsSnapshot {
    pub streams_opened: u64,
    pub active_streams: u64,
    pub streams_reset: u64,
    pub udp_tx_packets: u64,
    pub udp_rx_packets: u64,
    pub udp_rx_drops: u64,
    pub fallbacks_to_smoltcp: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum L4MuxConnectError {
    DeniedPolicy(String),
    ConnRefused(String),
    FallbackEligible { reason: String, cache_backoff: bool },
    DeadlineExceeded(String),
    Transport(String),
}

impl std::fmt::Display for L4MuxConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeniedPolicy(msg)
            | Self::ConnRefused(msg)
            | Self::FallbackEligible { reason: msg, .. }
            | Self::DeadlineExceeded(msg)
            | Self::Transport(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for L4MuxConnectError {}

pub(crate) type LocalHostIpPredicate = Arc<dyn Fn(&IpAddr) -> bool + Send + Sync>;

#[derive(Default, Clone)]
pub(crate) struct L4MuxRuntimeOptions {
    pub proxy_cidr_table: Option<Arc<ProxyCidrTable>>,
    pub protected_tcp_ports: Option<Arc<ProtectedTcpPortRegistry>>,
    pub running_listeners: Option<Arc<RunningListenerRegistry>>,
    pub is_local_host_ip: Option<LocalHostIpPredicate>,
    pub dns: Option<Arc<dyn DnsResolver>>,
}

pub(crate) fn compute_l4_mux_shard_key(
    peer_a: PeerId,
    peer_b: PeerId,
    stream_id: u32,
    epoch: u32,
) -> u32 {
    let (lo, hi) = if peer_a <= peer_b {
        (peer_a, peer_b)
    } else {
        (peer_b, peer_a)
    };
    let mut hasher = DefaultHasher::new();
    lo.hash(&mut hasher);
    hi.hash(&mut hasher);
    stream_id.hash(&mut hasher);
    epoch.hash(&mut hasher);
    let h = hasher.finish();
    (h as u32) ^ ((h >> 32) as u32)
}

pub(crate) trait L4MuxDestinationPolicy: Send + Sync + 'static {
    fn should_deny_tcp_proxy(&self, dst: SocketAddr) -> bool;
    fn should_deny_udp_proxy(&self, dst: SocketAddr) -> bool;
}

pub(crate) struct DefaultL4MuxDestinationPolicy {
    peer_manager: Weak<PeerManagerCore>,
    protected_tcp_ports: Option<Arc<ProtectedTcpPortRegistry>>,
    running_listeners: Option<Arc<RunningListenerRegistry>>,
    is_local_host_ip: Option<LocalHostIpPredicate>,
}

impl DefaultL4MuxDestinationPolicy {
    pub(crate) fn new(
        peer_manager: Weak<PeerManagerCore>,
        protected_tcp_ports: Option<Arc<ProtectedTcpPortRegistry>>,
        running_listeners: Option<Arc<RunningListenerRegistry>>,
        is_local_host_ip: Option<LocalHostIpPredicate>,
    ) -> Self {
        Self {
            peer_manager,
            protected_tcp_ports,
            running_listeners,
            is_local_host_ip,
        }
    }

    fn should_deny_proxy(&self, dst: SocketAddr, is_udp: bool) -> bool {
        let destination_is_local = dst.ip().is_loopback()
            || self
                .is_local_host_ip
                .as_ref()
                .is_some_and(|check| check(&dst.ip()))
            || self
                .peer_manager
                .upgrade()
                .is_some_and(|pm| pm.is_local_virtual_ip(&dst.ip()));
        if !destination_is_local {
            return false;
        }

        if let Some(listeners) = &self.running_listeners
            && listeners.running_listeners().iter().any(|listener| {
                listener.port() == Some(dst.port())
                    && protocol_uses_udp(listener.scheme()) == is_udp
            })
        {
            return true;
        }
        !is_udp
            && self
                .protected_tcp_ports
                .as_ref()
                .is_some_and(|ports| ports.contains(dst.port()))
    }
}

impl L4MuxDestinationPolicy for DefaultL4MuxDestinationPolicy {
    fn should_deny_tcp_proxy(&self, dst: SocketAddr) -> bool {
        self.should_deny_proxy(dst, false)
    }

    fn should_deny_udp_proxy(&self, dst: SocketAddr) -> bool {
        self.should_deny_proxy(dst, true)
    }
}

#[async_trait::async_trait]
pub(crate) trait L4MuxPeerPort: L4MuxTransport {
    fn my_peer_id(&self) -> Option<PeerId>;
    fn is_exit_node_enabled(&self) -> bool;
    fn local_ipv4(&self) -> Option<cidr::Ipv4Inet>;
    fn local_ipv6(&self) -> Option<cidr::Ipv6Inet>;
    fn is_local_virtual_ip(&self, ip: &IpAddr) -> bool;
    fn feature_flags(&self) -> Option<PeerFeatureFlag>;
    fn peer_has_reliable_direct_conn(&self, peer_id: PeerId) -> bool;
    async fn peer_supports_l4_mux(&self, peer_id: PeerId) -> bool;
    fn peer_has_live_conns(&self, peer_id: PeerId) -> bool;
    async fn get_msg_dst_peer(&self, addr: &IpAddr) -> (Vec<PeerId>, bool);
    #[allow(clippy::too_many_arguments)]
    fn check_l4_mux_acl(
        &self,
        is_in: bool,
        protocol: Protocol,
        src_ip: IpAddr,
        dst_ip: IpAddr,
        src_port: u16,
        dst_port: u16,
        src_peer_id: Option<PeerId>,
        dst_peer_id: Option<PeerId>,
    ) -> bool;
    fn subscribe_peer_events(&self) -> Option<tokio::sync::broadcast::Receiver<PeerContextEvent>>;
}

struct PeerManagerL4MuxPort {
    peer_manager: Weak<PeerManagerCore>,
}

#[async_trait::async_trait]
impl L4MuxTransport for PeerManagerL4MuxPort {
    async fn send_l4_mux_packet(
        &self,
        dst_peer_id: PeerId,
        is_exit_node: bool,
        reliable: bool,
        packet: ZCPacket,
    ) -> anyhow::Result<()> {
        let pm = self
            .peer_manager
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("peer manager is gone"))?;
        pm.send_msg_for_l4_mux(packet, dst_peer_id, is_exit_node, reliable)
            .await
            .map_err(anyhow::Error::new)
    }

    fn try_send_l4_mux_packet(
        &self,
        dst_peer_id: PeerId,
        is_exit_node: bool,
        packet: ZCPacket,
    ) -> anyhow::Result<()> {
        let pm = self
            .peer_manager
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("peer manager is gone"))?;
        pm.try_send_msg_for_l4_mux(packet, dst_peer_id, is_exit_node)
            .map_err(anyhow::Error::new)
    }
}

#[async_trait::async_trait]
impl L4MuxPeerPort for PeerManagerL4MuxPort {
    fn my_peer_id(&self) -> Option<PeerId> {
        self.peer_manager.upgrade().map(|pm| pm.my_peer_id())
    }

    fn is_exit_node_enabled(&self) -> bool {
        self.peer_manager
            .upgrade()
            .is_some_and(|pm| pm.is_exit_node_enabled())
    }

    fn local_ipv4(&self) -> Option<cidr::Ipv4Inet> {
        self.peer_manager.upgrade().and_then(|pm| pm.local_ipv4())
    }

    fn local_ipv6(&self) -> Option<cidr::Ipv6Inet> {
        self.peer_manager.upgrade().and_then(|pm| pm.local_ipv6())
    }

    fn is_local_virtual_ip(&self, ip: &IpAddr) -> bool {
        let Some(pm) = self.peer_manager.upgrade() else {
            return false;
        };
        match ip {
            IpAddr::V4(v4) => pm.local_ipv4().is_some_and(|inet| inet.address() == *v4),
            IpAddr::V6(v6) => pm.is_local_ipv6(v6),
        }
    }

    fn feature_flags(&self) -> Option<PeerFeatureFlag> {
        self.peer_manager.upgrade().map(|pm| pm.feature_flags())
    }

    fn peer_has_reliable_direct_conn(&self, peer_id: PeerId) -> bool {
        self.peer_manager
            .upgrade()
            .is_some_and(|pm| pm.peer_has_reliable_direct_conn(peer_id))
    }

    async fn peer_supports_l4_mux(&self, peer_id: PeerId) -> bool {
        let Some(pm) = self.peer_manager.upgrade() else {
            return false;
        };
        pm.peer_supports_l4_mux(peer_id).await
    }

    fn peer_has_live_conns(&self, peer_id: PeerId) -> bool {
        self.peer_manager
            .upgrade()
            .is_some_and(|pm| pm.peer_has_live_conns(peer_id))
    }

    async fn get_msg_dst_peer(&self, addr: &IpAddr) -> (Vec<PeerId>, bool) {
        let Some(pm) = self.peer_manager.upgrade() else {
            return (Vec::new(), false);
        };
        pm.get_msg_dst_peer(addr).await
    }

    fn check_l4_mux_acl(
        &self,
        is_in: bool,
        protocol: Protocol,
        src_ip: IpAddr,
        dst_ip: IpAddr,
        src_port: u16,
        dst_port: u16,
        src_peer_id: Option<PeerId>,
        dst_peer_id: Option<PeerId>,
    ) -> bool {
        let Some(pm) = self.peer_manager.upgrade() else {
            return false;
        };
        let my_ipv4 = pm.local_ipv4().map(|inet| inet.address());
        let route = pm.get_route();
        pm.acl_filter().process_l4_mux_check_with_context(
            is_in,
            protocol,
            src_ip,
            dst_ip,
            src_port,
            dst_port,
            src_peer_id,
            dst_peer_id,
            my_ipv4,
            |ip| pm.is_local_ipv6(&ip),
            route.as_ref(),
        )
    }

    fn subscribe_peer_events(&self) -> Option<tokio::sync::broadcast::Receiver<PeerContextEvent>> {
        self.peer_manager
            .upgrade()
            .and_then(|pm| pm.subscribe_peer_events())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ResponderStreamKey {
    remote_peer_id: PeerId,
    initiator_epoch: u32,
    stream_id: u32,
}

struct StreamSlotLease<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    runtime: Weak<L4MuxRuntime<H>>,
    peer_id: PeerId,
}

impl<H> Drop for StreamSlotLease<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.upgrade() {
            runtime.accounting.lock().release(self.peer_id);
        }
    }
}

struct PendingConnectEntry<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    remote_peer_id: PeerId,
    is_exit_node: bool,
    shard_key: u32,
    slot: StreamSlotLease<H>,
    tx: oneshot::Sender<Result<L4MuxStream, L4MuxErrorCode>>,
}

struct InitiatorStreamEntry<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    handle: L4MuxStreamHandle,
    _slot: StreamSlotLease<H>,
}

struct ResponderStreamEntry<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    handle: L4MuxStreamHandle,
    _slot: StreamSlotLease<H>,
    task_abort: AbortHandle,
}

#[derive(Default)]
struct StreamAccounting {
    total: usize,
    per_peer: HashMap<PeerId, usize>,
}

impl StreamAccounting {
    fn try_reserve(&mut self, peer_id: PeerId) -> bool {
        if self.total >= L4_MUX_MAX_TOTAL_STREAMS {
            return false;
        }
        let peer_count = self.per_peer.get(&peer_id).copied().unwrap_or(0);
        if peer_count >= L4_MUX_MAX_PER_PEER_STREAMS {
            return false;
        }
        self.total += 1;
        *self.per_peer.entry(peer_id).or_default() += 1;
        true
    }

    fn release(&mut self, peer_id: PeerId) {
        if self.total > 0 {
            self.total -= 1;
        }
        if let Some(count) = self.per_peer.get_mut(&peer_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.per_peer.remove(&peer_id);
            }
        }
    }

    #[cfg(test)]
    fn peer_count(&self, peer_id: PeerId) -> usize {
        self.per_peer.get(&peer_id).copied().unwrap_or(0)
    }
}

struct L4MuxMetrics {
    streams_opened: AtomicU64,
    active_streams: AtomicU64,
    streams_reset: AtomicU64,
    udp_tx_packets: Arc<AtomicU64>,
    udp_rx_packets: AtomicU64,
    udp_rx_drops: AtomicU64,
    fallbacks_to_smoltcp: AtomicU64,
}

impl L4MuxMetrics {
    fn new() -> Self {
        Self {
            streams_opened: AtomicU64::new(0),
            active_streams: AtomicU64::new(0),
            streams_reset: AtomicU64::new(0),
            udp_tx_packets: Arc::new(AtomicU64::new(0)),
            udp_rx_packets: AtomicU64::new(0),
            udp_rx_drops: AtomicU64::new(0),
            fallbacks_to_smoltcp: AtomicU64::new(0),
        }
    }

    fn snapshot(&self) -> L4MuxMetricsSnapshot {
        L4MuxMetricsSnapshot {
            streams_opened: self.streams_opened.load(Ordering::Relaxed),
            active_streams: self.active_streams.load(Ordering::Relaxed),
            streams_reset: self.streams_reset.load(Ordering::Relaxed),
            udp_tx_packets: self.udp_tx_packets.load(Ordering::Relaxed),
            udp_rx_packets: self.udp_rx_packets.load(Ordering::Relaxed),
            udp_rx_drops: self.udp_rx_drops.load(Ordering::Relaxed),
            fallbacks_to_smoltcp: self.fallbacks_to_smoltcp.load(Ordering::Relaxed),
        }
    }
}

struct QueuedUdpPacket {
    from_peer_id: PeerId,
    is_exit_node: bool,
    payload: bytes::Bytes,
}

fn generate_nonzero_epoch() -> u32 {
    loop {
        let v = rand::random::<u32>();
        if v != 0 {
            return v;
        }
    }
}

struct PendingCleanupGuard<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    runtime: Arc<L4MuxRuntime<H>>,
    dst_peer_id: PeerId,
    is_exit_node: bool,
    shard_key: u32,
    stream_id: u32,
    armed: bool,
}

impl<H> PendingCleanupGuard<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<H> Drop for PendingCleanupGuard<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    fn drop(&mut self) {
        if self.armed {
            let removed = self
                .runtime
                .pending_connects
                .remove(&self.stream_id)
                .is_some();
            if removed {
                self.runtime.emit_rst_with_reliable_fallback(
                    self.dst_peer_id,
                    self.is_exit_node,
                    self.shard_key,
                    self.stream_id,
                    false,
                    L4MuxErrorCode::NormalAbort,
                );
            }
        }
    }
}

struct RuntimeLifecycleSink<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    runtime: Weak<L4MuxRuntime<H>>,
}

impl<H> L4MuxStreamLifecycleSink for RuntimeLifecycleSink<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    fn on_stream_closed(&self, id: L4MuxStreamIdentity, was_reset: bool) {
        let Some(runtime) = self.runtime.upgrade() else {
            return;
        };
        runtime.handle_stream_closed(id, was_reset);
    }
}

pub(crate) struct L4MuxRuntime<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    instance_epoch: u32,
    runtime_config: CoreRuntimeConfigStore,
    peer_port: Arc<dyn L4MuxPeerPort>,
    host: Arc<H>,
    socket_context: SocketContext,
    cidr_table: Arc<ProxyCidrTable>,
    owns_cidr_table: bool,
    policy: Arc<dyn L4MuxDestinationPolicy>,
    dns: Option<Arc<dyn DnsResolver>>,

    next_stream_id: AtomicU32,
    next_assoc_id: AtomicU32,
    next_udp_frag_msg_id: AtomicU32,
    accounting: Mutex<StreamAccounting>,
    pending_connects: DashMap<u32, PendingConnectEntry<H>>,
    initiator_streams: DashMap<u32, InitiatorStreamEntry<H>>,
    responder_streams: DashMap<ResponderStreamKey, ResponderStreamEntry<H>>,
    responder_active_epoch: DashMap<(PeerId, u32), u32>,

    udp_sockets: DashMap<u32, mpsc::Sender<(bytes::Bytes, SocketAddr)>>,
    udp_listeners_by_port: DashMap<u16, u32>,
    udp_nat: L4MuxUdpNatTable<H>,
    udp_reassembler: L4MuxUdpFragReassembler,
    udp_ingress_tx: Mutex<Option<mpsc::Sender<QueuedUdpPacket>>>,

    peer_backoff: DashMap<PeerId, Instant>,
    confirmed_peers: DashSet<PeerId>,
    unknown_rst_limiter: DashMap<PeerId, Instant>,
    metrics: L4MuxMetrics,

    started: AtomicBool,
    stopped: AtomicBool,
    operation: AsyncMutex<()>,
    tasks: Arc<std::sync::Mutex<JoinSet<()>>>,
}

impl<H> L4MuxRuntime<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    #[allow(dead_code)]
    pub(crate) fn new(
        runtime_config: CoreRuntimeConfigStore,
        peer_manager: Arc<PeerManagerCore>,
        host: Arc<H>,
        socket_context: SocketContext,
    ) -> Arc<Self> {
        Self::new_with_options(
            runtime_config,
            peer_manager,
            host,
            socket_context,
            L4MuxRuntimeOptions::default(),
        )
    }

    pub(crate) fn new_with_options(
        runtime_config: CoreRuntimeConfigStore,
        peer_manager: Arc<PeerManagerCore>,
        host: Arc<H>,
        socket_context: SocketContext,
        options: L4MuxRuntimeOptions,
    ) -> Arc<Self> {
        let weak_pm = Arc::downgrade(&peer_manager);
        let peer_port: Arc<dyn L4MuxPeerPort> = Arc::new(PeerManagerL4MuxPort {
            peer_manager: weak_pm.clone(),
        });
        let policy: Arc<dyn L4MuxDestinationPolicy> = Arc::new(DefaultL4MuxDestinationPolicy::new(
            weak_pm,
            options.protected_tcp_ports,
            options.running_listeners,
            options.is_local_host_ip,
        ));
        let (cidr_table, owns_cidr_table) = match options.proxy_cidr_table {
            Some(table) => (table, false),
            None => {
                let snapshot = ProxyCidrSnapshot::from_proxy_networks(
                    &runtime_config
                        .snapshot()
                        .peer
                        .runtime
                        .core
                        .routes
                        .proxy_networks,
                );
                (Arc::new(ProxyCidrTable::from_snapshot(snapshot)), true)
            }
        };
        Self::new_with_parts(
            runtime_config,
            peer_port,
            host,
            socket_context,
            cidr_table,
            owns_cidr_table,
            policy,
            options.dns,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_parts(
        runtime_config: CoreRuntimeConfigStore,
        peer_port: Arc<dyn L4MuxPeerPort>,
        host: Arc<H>,
        socket_context: SocketContext,
        cidr_table: Arc<ProxyCidrTable>,
        owns_cidr_table: bool,
        policy: Arc<dyn L4MuxDestinationPolicy>,
        dns: Option<Arc<dyn DnsResolver>>,
    ) -> Arc<Self> {
        let metrics = L4MuxMetrics::new();
        let udp_nat = L4MuxUdpNatTable::new(
            host.clone(),
            socket_context.clone(),
            metrics.udp_tx_packets.clone(),
        );
        Arc::new(Self {
            instance_epoch: generate_nonzero_epoch(),
            runtime_config,
            peer_port,
            host,
            socket_context,
            cidr_table,
            owns_cidr_table,
            policy,
            dns,
            next_stream_id: AtomicU32::new(1),
            next_assoc_id: AtomicU32::new(1),
            next_udp_frag_msg_id: AtomicU32::new(1),
            accounting: Mutex::new(StreamAccounting::default()),
            pending_connects: DashMap::new(),
            initiator_streams: DashMap::new(),
            responder_streams: DashMap::new(),
            responder_active_epoch: DashMap::new(),
            udp_sockets: DashMap::new(),
            udp_listeners_by_port: DashMap::new(),
            udp_nat,
            udp_reassembler: L4MuxUdpFragReassembler::default(),
            udp_ingress_tx: Mutex::new(None),
            peer_backoff: DashMap::new(),
            confirmed_peers: DashSet::new(),
            unknown_rst_limiter: DashMap::new(),
            metrics,
            started: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            operation: AsyncMutex::new(()),
            tasks: Arc::new(std::sync::Mutex::new(JoinSet::new())),
        })
    }

    #[allow(dead_code)]
    pub(crate) fn instance_epoch(&self) -> u32 {
        self.instance_epoch
    }

    pub fn metrics(&self) -> L4MuxMetricsSnapshot {
        self.metrics.snapshot()
    }

    pub fn is_enabled(&self) -> bool {
        if self.stopped.load(Ordering::Acquire) {
            return false;
        }
        let cfg = self.runtime_config.snapshot();
        cfg.services.gateway.l4_mux_enabled
            && self
                .peer_port
                .feature_flags()
                .is_none_or(|flags| flags.l4_mux)
    }

    pub(crate) fn is_no_tun(&self) -> bool {
        self.runtime_config.snapshot().services.proxy.no_tun
    }

    pub(crate) fn is_peer_confirmed(&self, peer_id: PeerId) -> bool {
        self.confirmed_peers.contains(&peer_id)
    }

    pub(crate) fn is_peer_in_fallback_backoff(&self, peer_id: PeerId) -> bool {
        let Some(entry) = self.peer_backoff.get(&peer_id) else {
            return false;
        };
        if entry.value().elapsed() < L4_MUX_FALLBACK_BACKOFF_TTL {
            return true;
        }
        drop(entry);
        self.peer_backoff.remove(&peer_id);
        false
    }

    pub(crate) fn record_peer_fallback_backoff(&self, peer_id: PeerId, cache_backoff: bool) {
        self.metrics
            .fallbacks_to_smoltcp
            .fetch_add(1, Ordering::Relaxed);
        if cache_backoff {
            self.peer_backoff.insert(peer_id, Instant::now());
        }
    }

    pub(crate) fn record_fallback(&self) {
        self.metrics
            .fallbacks_to_smoltcp
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) async fn can_use_l4_mux_tcp(&self, dst_peer_id: PeerId) -> bool {
        if !self.is_enabled() {
            return false;
        }
        let Some(my_peer_id) = self.peer_port.my_peer_id() else {
            return false;
        };
        if dst_peer_id == my_peer_id || self.is_peer_in_fallback_backoff(dst_peer_id) {
            return false;
        }
        if !self.peer_port.peer_supports_l4_mux(dst_peer_id).await {
            return false;
        }
        self.peer_port.peer_has_reliable_direct_conn(dst_peer_id)
    }

    pub(crate) async fn can_use_l4_mux_udp(&self, dst_peer_id: PeerId, payload_len: usize) -> bool {
        if !self.is_enabled() || payload_len > super::codec::L4_MUX_UDP_MAX_DATAGRAM {
            return false;
        }
        let Some(my_peer_id) = self.peer_port.my_peer_id() else {
            return false;
        };
        if dst_peer_id == my_peer_id || self.is_peer_in_fallback_backoff(dst_peer_id) {
            return false;
        }
        self.peer_port.peer_supports_l4_mux(dst_peer_id).await
    }

    fn try_reserve_slot(self: &Arc<Self>, peer_id: PeerId) -> Option<StreamSlotLease<H>> {
        if !self.accounting.lock().try_reserve(peer_id) {
            return None;
        }
        Some(StreamSlotLease {
            runtime: Arc::downgrade(self),
            peer_id,
        })
    }

    pub(crate) async fn start(self: &Arc<Self>) {
        let _op = self.operation.lock().await;
        if self.started.load(Ordering::Acquire) {
            return;
        }
        self.stopped.store(false, Ordering::Release);
        self.started.store(true, Ordering::Release);

        self.tasks.lock().unwrap().spawn(reap_joinset_background(
            Arc::downgrade(&self.tasks),
            "L4Mux runtime",
        ));

        let (udp_tx, mut udp_rx) = mpsc::channel::<QueuedUdpPacket>(l4_mux_udp_ingress_cap(
            self.runtime_config.memory_tier(),
        ));
        *self.udp_ingress_tx.lock() = Some(udp_tx);
        let udp_rt = Arc::downgrade(self);
        self.tasks.lock().unwrap().spawn(async move {
            while let Some(pkt) = udp_rx.recv().await {
                let Some(rt) = udp_rt.upgrade() else {
                    break;
                };
                rt.handle_udp_packet(pkt.from_peer_id, pkt.is_exit_node, pkt.payload)
                    .await;
            }
        });

        let weak = Arc::downgrade(self);
        let mut peer_events = self.peer_port.subscribe_peer_events();
        let mut peer_cfg_changes = self.runtime_config.subscribe_peer_runtime_changes();
        self.tasks.lock().unwrap().spawn(async move {
            let mut gc_interval = time::interval(Duration::from_secs(30));
            loop {
                tokio::select! {
                    _ = gc_interval.tick() => {
                        let Some(rt) = weak.upgrade() else {
                            break;
                        };
                        rt.peer_backoff.retain(|_, ts| ts.elapsed() < L4_MUX_FALLBACK_BACKOFF_TTL);
                        rt.confirmed_peers
                            .retain(|peer_id| rt.peer_port.peer_has_live_conns(*peer_id));
                        rt.unknown_rst_limiter.retain(|_, ts| ts.elapsed() < Duration::from_secs(10));
                        rt.udp_reassembler.gc_expired();
                    }
                    changed = peer_cfg_changes.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let Some(rt) = weak.upgrade() else {
                            break;
                        };
                        if rt.owns_cidr_table {
                            let snapshot = ProxyCidrSnapshot::from_proxy_networks(
                                &rt.runtime_config.snapshot().peer.runtime.core.routes.proxy_networks,
                            );
                            rt.cidr_table.update_snapshot(snapshot);
                        }
                    }
                    evt = async {
                        match &mut peer_events {
                            Some(rx) => Some(rx.recv().await),
                            None => std::future::pending().await,
                        }
                    } => {
                        let Some(rt) = weak.upgrade() else {
                            break;
                        };
                        match evt {
                            Some(Ok(PeerContextEvent::PeerRemoved(peer_id))) => {
                                rt.on_peer_disconnected(peer_id);
                            }
                            Some(Ok(PeerContextEvent::PeerConnRemoved)) => {
                                rt.reconcile_disconnected_peers();
                            }
                            Some(Ok(_)) => {}
                            Some(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
                                rt.reconcile_disconnected_peers();
                                peer_events = rt.peer_port.subscribe_peer_events();
                            }
                            Some(Err(tokio::sync::broadcast::error::RecvError::Closed)) | None => {
                                peer_events = None;
                            }
                        }
                    }
                }
            }
        });
    }

    pub(crate) async fn stop(&self) {
        let _op = self.operation.lock().await;
        self.stopped.store(true, Ordering::Release);
        self.started.store(false, Ordering::Release);

        let pending_keys: Vec<u32> = self.pending_connects.iter().map(|e| *e.key()).collect();
        for key in pending_keys {
            if let Some((_, entry)) = self.pending_connects.remove(&key) {
                let _ = entry.tx.send(Err(L4MuxErrorCode::NormalAbort));
            }
        }
        let init_keys: Vec<u32> = self.initiator_streams.iter().map(|e| *e.key()).collect();
        for key in init_keys {
            if let Some((_, entry)) = self.initiator_streams.remove(&key) {
                entry.handle.inner.abort_from_peer_disconnect();
            }
        }
        let resp_keys: Vec<ResponderStreamKey> =
            self.responder_streams.iter().map(|e| *e.key()).collect();
        for key in resp_keys {
            if let Some((_, entry)) = self.responder_streams.remove(&key) {
                entry.task_abort.abort();
                entry.handle.inner.abort_from_peer_disconnect();
            }
        }
        self.responder_active_epoch.clear();
        self.udp_ingress_tx.lock().take();
        self.udp_nat.clear();
        self.udp_reassembler.clear();
        self.udp_sockets.clear();
        self.udp_listeners_by_port.clear();
        self.confirmed_peers.clear();
        self.metrics.active_streams.store(0, Ordering::Release);

        let mut tasks = {
            let mut guard = self.tasks.lock().unwrap();
            std::mem::replace(&mut *guard, JoinSet::new())
        };
        tasks.shutdown().await;
    }

    fn reconcile_disconnected_peers(&self) {
        let mut peers = Vec::new();
        for entry in self.initiator_streams.iter() {
            peers.push(entry.value().handle.inner.id().remote_peer_id);
        }
        for entry in self.responder_streams.iter() {
            peers.push(entry.key().remote_peer_id);
        }
        for entry in self.pending_connects.iter() {
            peers.push(entry.value().remote_peer_id);
        }
        peers.sort_unstable();
        peers.dedup();
        for peer_id in peers {
            if !self.peer_port.peer_has_live_conns(peer_id) {
                self.on_peer_disconnected(peer_id);
            }
        }
        self.confirmed_peers
            .retain(|peer_id| self.peer_port.peer_has_live_conns(*peer_id));
    }

    pub fn on_peer_disconnected(&self, peer_id: PeerId) {
        let pending_ids: Vec<u32> = self
            .pending_connects
            .iter()
            .filter(|e| e.value().remote_peer_id == peer_id)
            .map(|e| *e.key())
            .collect();
        for stream_id in pending_ids {
            if let Some((_, entry)) = self.pending_connects.remove(&stream_id) {
                let _ = entry.tx.send(Err(L4MuxErrorCode::NormalAbort));
            }
        }

        let init_ids: Vec<u32> = self
            .initiator_streams
            .iter()
            .filter(|e| e.value().handle.inner.id().remote_peer_id == peer_id)
            .map(|e| *e.key())
            .collect();
        for stream_id in init_ids {
            if let Some((_, entry)) = self.initiator_streams.remove(&stream_id) {
                self.metrics.active_streams.fetch_sub(1, Ordering::Relaxed);
                self.metrics.streams_reset.fetch_add(1, Ordering::Relaxed);
                entry.handle.inner.abort_from_peer_disconnect();
            }
        }

        let resp_keys: Vec<ResponderStreamKey> = self
            .responder_streams
            .iter()
            .filter(|e| e.key().remote_peer_id == peer_id)
            .map(|e| *e.key())
            .collect();
        for key in resp_keys {
            self.responder_active_epoch
                .remove_if(&(peer_id, key.stream_id), |_, epoch| {
                    *epoch == key.initiator_epoch
                });
            if let Some((_, entry)) = self.responder_streams.remove(&key) {
                self.metrics.active_streams.fetch_sub(1, Ordering::Relaxed);
                self.metrics.streams_reset.fetch_add(1, Ordering::Relaxed);
                entry.task_abort.abort();
                entry.handle.inner.abort_from_peer_disconnect();
            }
        }

        self.udp_nat.remove_peer(peer_id);
        self.udp_reassembler.remove_peer(peer_id);
        self.confirmed_peers.remove(&peer_id);
        self.unknown_rst_limiter.remove(&peer_id);
    }

    fn handle_stream_closed(&self, id: L4MuxStreamIdentity, was_reset: bool) {
        let removed = if id.is_initiator {
            self.initiator_streams.remove(&id.stream_id).is_some()
        } else {
            self.responder_active_epoch
                .remove_if(&(id.remote_peer_id, id.stream_id), |_, epoch| {
                    *epoch == id.initiator_epoch
                });
            self.responder_streams
                .remove(&ResponderStreamKey {
                    remote_peer_id: id.remote_peer_id,
                    initiator_epoch: id.initiator_epoch,
                    stream_id: id.stream_id,
                })
                .is_some()
        };
        if removed {
            self.metrics.active_streams.fetch_sub(1, Ordering::Relaxed);
            if was_reset {
                self.metrics.streams_reset.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn allocate_stream_id(&self) -> u32 {
        loop {
            let id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
            if id != 0
                && !self.pending_connects.contains_key(&id)
                && !self.initiator_streams.contains_key(&id)
            {
                return id;
            }
        }
    }

    fn allocate_assoc_id(&self) -> u32 {
        loop {
            let id = self.next_assoc_id.fetch_add(1, Ordering::Relaxed);
            if id != 0 && !self.udp_sockets.contains_key(&id) {
                return id;
            }
        }
    }

    fn lifecycle_sink(self: &Arc<Self>) -> Arc<dyn L4MuxStreamLifecycleSink> {
        Arc::new(RuntimeLifecycleSink {
            runtime: Arc::downgrade(self),
        })
    }

    fn transport(self: &Arc<Self>) -> Arc<dyn L4MuxTransport> {
        self.clone()
    }

    pub(crate) async fn connect_tcp(
        self: &Arc<Self>,
        dst_peer_id: PeerId,
        is_exit_node: bool,
        src_addr: SocketAddr,
        dst_addr: SocketAddr,
        total_deadline: Option<Duration>,
        allow_fast_fallback: bool,
    ) -> Result<L4MuxStream, L4MuxConnectError> {
        if !self.is_enabled() {
            return Err(L4MuxConnectError::FallbackEligible {
                reason: "L4Mux disabled locally".to_owned(),
                cache_backoff: true,
            });
        }
        let Some(my_peer_id) = self.peer_port.my_peer_id() else {
            return Err(L4MuxConnectError::Transport(
                "peer manager is no longer available".to_owned(),
            ));
        };

        if !self.peer_port.check_l4_mux_acl(
            false,
            Protocol::Tcp,
            src_addr.ip(),
            dst_addr.ip(),
            src_addr.port(),
            dst_addr.port(),
            Some(my_peer_id),
            Some(dst_peer_id),
        ) {
            return Err(L4MuxConnectError::DeniedPolicy(
                "L4Mux outbound TCP connection denied by ACL".to_owned(),
            ));
        }

        let Some(slot) = self.try_reserve_slot(dst_peer_id) else {
            return Err(L4MuxConnectError::FallbackEligible {
                reason: "L4Mux stream limit exceeded".to_owned(),
                cache_backoff: false,
            });
        };

        let stream_id = self.allocate_stream_id();
        let shard_key =
            compute_l4_mux_shard_key(my_peer_id, dst_peer_id, stream_id, self.instance_epoch);
        let tier = self.runtime_config.memory_tier();
        let syn = L4MuxTcpFrame::Syn(L4MuxSyn {
            stream_id,
            initial_rx_window: l4_mux_initial_rx_window(tier),
            initiator_epoch: self.instance_epoch,
            src_ip: src_addr.ip(),
            src_port: src_addr.port(),
            dst_addr: dst_addr.ip().into(),
            dst_port: dst_addr.port(),
        });
        let mut pkt = syn
            .encode_to_zc_packet()
            .map_err(|err| L4MuxConnectError::Transport(err.to_string()))?;
        pkt.set_l4_mux_shard_key(Some(shard_key));

        let (ack_tx, ack_rx) = oneshot::channel();
        self.pending_connects.insert(
            stream_id,
            PendingConnectEntry {
                remote_peer_id: dst_peer_id,
                is_exit_node,
                shard_key,
                slot,
                tx: ack_tx,
            },
        );
        let mut cleanup = PendingCleanupGuard {
            runtime: self.clone(),
            dst_peer_id,
            is_exit_node,
            shard_key,
            stream_id,
            armed: true,
        };

        if let Err(err) = self
            .peer_port
            .send_l4_mux_packet(dst_peer_id, is_exit_node, true, pkt)
            .await
        {
            self.pending_connects.remove(&stream_id);
            cleanup.disarm();
            if allow_fast_fallback {
                return Err(L4MuxConnectError::FallbackEligible {
                    reason: format!("L4Mux Syn send failed: {err}"),
                    cache_backoff: true,
                });
            }
            return Err(L4MuxConnectError::Transport(format!(
                "L4Mux Syn send failed: {err}"
            )));
        }

        let is_confirmed = self.confirmed_peers.contains(&dst_peer_id);
        let apply_fast_fallback = allow_fast_fallback && !is_confirmed;
        let wait_timeout = if apply_fast_fallback {
            total_deadline.map_or(L4_MUX_FAST_FALLBACK_BUDGET, |d| {
                d.min(L4_MUX_FAST_FALLBACK_BUDGET)
            })
        } else {
            total_deadline.unwrap_or(L4_MUX_RESPONDER_CONNECT_TIMEOUT)
        };

        match time::timeout(wait_timeout, ack_rx).await {
            Ok(Ok(Ok(stream))) => {
                cleanup.disarm();
                Ok(stream)
            }
            Ok(Ok(Err(code))) => {
                cleanup.disarm();
                match code {
                    L4MuxErrorCode::DeniedPolicy => Err(L4MuxConnectError::DeniedPolicy(
                        "L4Mux connection denied by remote policy or ACL".to_owned(),
                    )),
                    L4MuxErrorCode::ConnRefused => Err(L4MuxConnectError::ConnRefused(
                        "L4Mux remote target connection refused".to_owned(),
                    )),
                    L4MuxErrorCode::L4MuxDisabled | L4MuxErrorCode::UnsupportedVersion => {
                        self.confirmed_peers.remove(&dst_peer_id);
                        Err(L4MuxConnectError::FallbackEligible {
                            reason: format!("L4Mux peer rejected Syn with {code:?}"),
                            cache_backoff: true,
                        })
                    }
                    L4MuxErrorCode::StreamLimit => Err(L4MuxConnectError::FallbackEligible {
                        reason: format!("L4Mux peer rejected Syn with {code:?}"),
                        cache_backoff: false,
                    }),
                    L4MuxErrorCode::Timeout => {
                        if apply_fast_fallback
                            && total_deadline.is_none_or(|d| d > L4_MUX_FAST_FALLBACK_BUDGET)
                        {
                            Err(L4MuxConnectError::FallbackEligible {
                                reason: "L4Mux remote connect timed out".to_owned(),
                                cache_backoff: false,
                            })
                        } else {
                            Err(L4MuxConnectError::DeadlineExceeded(
                                "L4Mux remote connect timed out".to_owned(),
                            ))
                        }
                    }
                    L4MuxErrorCode::NormalAbort | L4MuxErrorCode::WindowViolation => {
                        Err(L4MuxConnectError::Transport(format!(
                            "L4Mux handshake reset with {code:?}"
                        )))
                    }
                }
            }
            Ok(Err(_)) => {
                cleanup.disarm();
                Err(L4MuxConnectError::Transport(
                    "L4Mux handshake interrupted".to_owned(),
                ))
            }
            Err(_) => {
                drop(cleanup);
                if apply_fast_fallback
                    && total_deadline.is_none_or(|d| d > L4_MUX_FAST_FALLBACK_BUDGET)
                {
                    Err(L4MuxConnectError::FallbackEligible {
                        reason: "L4Mux SynAck fast fallback budget expired".to_owned(),
                        cache_backoff: false,
                    })
                } else {
                    Err(L4MuxConnectError::DeadlineExceeded(
                        "L4Mux SynAck timed out".to_owned(),
                    ))
                }
            }
        }
    }

    pub fn bind_udp_socket(self: &Arc<Self>, local_addr: SocketAddr) -> L4MuxUdpSocketHandle {
        let assoc_id = self.allocate_assoc_id();
        let (tx, rx) = mpsc::channel(L4_MUX_UDP_SOCKET_CHANNEL_CAP);
        self.udp_sockets.insert(assoc_id, tx);
        if local_addr.port() != 0 {
            self.udp_listeners_by_port
                .insert(local_addr.port(), assoc_id);
        }
        L4MuxUdpSocketHandle::new(assoc_id, local_addr, rx, self.clone())
    }

    fn emit_rst_nonblocking(
        &self,
        dst_peer_id: PeerId,
        is_exit_node: bool,
        shard_key: u32,
        stream_id: u32,
        from_responder: bool,
        error_code: L4MuxErrorCode,
    ) {
        let frame = L4MuxTcpFrame::Rst(L4MuxRst {
            stream_id,
            from_responder,
            error_code,
        });
        if let Ok(mut pkt) = frame.encode_to_zc_packet() {
            pkt.set_l4_mux_shard_key(Some(shard_key));
            let _ = self
                .peer_port
                .try_send_l4_mux_packet(dst_peer_id, is_exit_node, pkt);
        }
    }

    fn emit_rst_with_reliable_fallback(
        &self,
        dst_peer_id: PeerId,
        is_exit_node: bool,
        shard_key: u32,
        stream_id: u32,
        from_responder: bool,
        error_code: L4MuxErrorCode,
    ) {
        let frame = L4MuxTcpFrame::Rst(L4MuxRst {
            stream_id,
            from_responder,
            error_code,
        });
        if let Ok(mut pkt) = frame.encode_to_zc_packet() {
            pkt.set_l4_mux_shard_key(Some(shard_key));
            if self
                .peer_port
                .try_send_l4_mux_packet(dst_peer_id, is_exit_node, pkt.clone())
                .is_err()
                && tokio::runtime::Handle::try_current().is_ok()
            {
                let peer_port = self.peer_port.clone();
                tokio::spawn(async move {
                    let _ = time::timeout(
                        Duration::from_secs(5),
                        peer_port.send_l4_mux_packet(dst_peer_id, is_exit_node, true, pkt),
                    )
                    .await;
                });
            }
        }
    }

    fn emit_unknown_stream_rst_rate_limited(
        &self,
        dst_peer_id: PeerId,
        is_exit_node: bool,
        stream_id: u32,
        from_responder: bool,
    ) {
        let now = Instant::now();
        let should_send = match self.unknown_rst_limiter.entry(dst_peer_id) {
            dashmap::mapref::entry::Entry::Occupied(mut slot) => {
                if now.duration_since(*slot.get()) >= L4_MUX_UNKNOWN_RST_MIN_INTERVAL {
                    *slot.get_mut() = now;
                    true
                } else {
                    false
                }
            }
            dashmap::mapref::entry::Entry::Vacant(vacant) => {
                vacant.insert(now);
                true
            }
        };
        if should_send {
            let shard_key = self.peer_port.my_peer_id().map_or(stream_id, |my| {
                compute_l4_mux_shard_key(my, dst_peer_id, stream_id, 0)
            });
            self.emit_rst_nonblocking(
                dst_peer_id,
                is_exit_node,
                shard_key,
                stream_id,
                from_responder,
                L4MuxErrorCode::NormalAbort,
            );
        }
    }

    fn resolve_destination_ip(
        &self,
        dst_ip: IpAddr,
        dst_port: u16,
    ) -> Result<(SocketAddr, bool), L4MuxErrorCode> {
        let is_local_virtual = self.peer_port.is_local_virtual_ip(&dst_ip);
        let mapped_real_ip = match dst_ip {
            IpAddr::V4(v4) => self.cidr_table.lookup_v4(v4).map(IpAddr::V4),
            IpAddr::V6(_) => None,
        };
        if let Some(real_ip) = mapped_real_ip {
            let real_is_local_virtual = self.peer_port.is_local_virtual_ip(&real_ip);
            return Ok((SocketAddr::new(real_ip, dst_port), real_is_local_virtual));
        }
        if is_local_virtual {
            return Ok((SocketAddr::new(dst_ip, dst_port), true));
        }
        if self.peer_port.is_exit_node_enabled() {
            return Ok((SocketAddr::new(dst_ip, dst_port), false));
        }
        Err(L4MuxErrorCode::DeniedPolicy)
    }

    fn rewrite_socket_dst(&self, real_dst: SocketAddr, is_local_virtual: bool) -> SocketAddr {
        if is_local_virtual && self.is_no_tun() {
            match real_dst.ip() {
                IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), real_dst.port()),
                IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), real_dst.port()),
            }
        } else {
            real_dst
        }
    }

    pub(crate) async fn handle_tcp_packet(
        self: &Arc<Self>,
        from_peer_id: PeerId,
        is_exit_node: bool,
        payload: bytes::Bytes,
    ) {
        let header = match L4MuxHeader::decode(&payload) {
            Ok(h) => h,
            Err(_) => return,
        };
        if header.version != L4_MUX_VERSION {
            if header.msg_type == L4MuxMsgType::Syn as u8 {
                let shard_key = self.peer_port.my_peer_id().map_or(header.stream_id, |my| {
                    compute_l4_mux_shard_key(my, from_peer_id, header.stream_id, 0)
                });
                self.emit_rst_nonblocking(
                    from_peer_id,
                    is_exit_node,
                    shard_key,
                    header.stream_id,
                    true,
                    L4MuxErrorCode::UnsupportedVersion,
                );
            }
            return;
        }
        if !self.is_enabled() {
            if header.msg_type == L4MuxMsgType::Syn as u8 {
                let shard_key = self.peer_port.my_peer_id().map_or(header.stream_id, |my| {
                    compute_l4_mux_shard_key(my, from_peer_id, header.stream_id, 0)
                });
                self.emit_rst_nonblocking(
                    from_peer_id,
                    is_exit_node,
                    shard_key,
                    header.stream_id,
                    true,
                    L4MuxErrorCode::L4MuxDisabled,
                );
            }
            return;
        }

        let frame = match L4MuxTcpFrame::decode_bytes(payload) {
            Ok(frame) => frame,
            Err(L4MuxCodecError::UnsupportedVersion {
                msg_type,
                stream_id,
                ..
            }) => {
                if msg_type == L4MuxMsgType::Syn as u8 {
                    let shard_key = self.peer_port.my_peer_id().map_or(stream_id, |my| {
                        compute_l4_mux_shard_key(my, from_peer_id, stream_id, 0)
                    });
                    self.emit_rst_nonblocking(
                        from_peer_id,
                        is_exit_node,
                        shard_key,
                        stream_id,
                        true,
                        L4MuxErrorCode::UnsupportedVersion,
                    );
                }
                return;
            }
            Err(_) => return,
        };

        match &frame {
            L4MuxTcpFrame::Rst(rst)
                if matches!(
                    rst.error_code,
                    L4MuxErrorCode::L4MuxDisabled | L4MuxErrorCode::UnsupportedVersion
                ) =>
            {
                self.confirmed_peers.remove(&from_peer_id);
            }
            _ => {
                if self.peer_port.peer_has_live_conns(from_peer_id) {
                    self.confirmed_peers.insert(from_peer_id);
                }
            }
        }

        match frame {
            L4MuxTcpFrame::Syn(syn) => {
                self.handle_syn(from_peer_id, is_exit_node, syn);
            }
            L4MuxTcpFrame::SynAck(syn_ack) => {
                self.handle_syn_ack(from_peer_id, syn_ack);
            }
            L4MuxTcpFrame::Data(data) => {
                let stream_id = data.stream_id;
                let from_responder = data.from_responder;
                if from_responder {
                    if let Some(entry) = self.initiator_streams.get(&stream_id)
                        && entry.value().handle.inner.id().remote_peer_id == from_peer_id
                    {
                        let inner = entry.value().handle.inner.clone();
                        drop(entry);
                        inner.handle_data(data);
                        return;
                    }
                } else if let Some(epoch) = self
                    .responder_active_epoch
                    .get(&(from_peer_id, stream_id))
                    .map(|e| *e)
                    && let Some(entry) = self.responder_streams.get(&ResponderStreamKey {
                        remote_peer_id: from_peer_id,
                        initiator_epoch: epoch,
                        stream_id,
                    })
                {
                    let inner = entry.value().handle.inner.clone();
                    drop(entry);
                    inner.handle_data(data);
                    return;
                }
                self.emit_unknown_stream_rst_rate_limited(
                    from_peer_id,
                    is_exit_node,
                    stream_id,
                    !from_responder,
                );
            }
            L4MuxTcpFrame::WindowUpdate(wu) => {
                if wu.from_responder {
                    if let Some(entry) = self.initiator_streams.get(&wu.stream_id)
                        && entry.value().handle.inner.id().remote_peer_id == from_peer_id
                    {
                        let inner = entry.value().handle.inner.clone();
                        drop(entry);
                        inner.handle_window_update(wu.window_delta);
                        return;
                    }
                } else if let Some(epoch) = self
                    .responder_active_epoch
                    .get(&(from_peer_id, wu.stream_id))
                    .map(|e| *e)
                    && let Some(entry) = self.responder_streams.get(&ResponderStreamKey {
                        remote_peer_id: from_peer_id,
                        initiator_epoch: epoch,
                        stream_id: wu.stream_id,
                    })
                {
                    let inner = entry.value().handle.inner.clone();
                    drop(entry);
                    inner.handle_window_update(wu.window_delta);
                    return;
                }
                self.emit_unknown_stream_rst_rate_limited(
                    from_peer_id,
                    is_exit_node,
                    wu.stream_id,
                    !wu.from_responder,
                );
            }
            L4MuxTcpFrame::Fin(fin) => {
                if fin.from_responder {
                    if let Some(entry) = self.initiator_streams.get(&fin.stream_id)
                        && entry.value().handle.inner.id().remote_peer_id == from_peer_id
                    {
                        let inner = entry.value().handle.inner.clone();
                        drop(entry);
                        inner.handle_fin();
                    }
                } else if let Some(epoch) = self
                    .responder_active_epoch
                    .get(&(from_peer_id, fin.stream_id))
                    .map(|e| *e)
                    && let Some(entry) = self.responder_streams.get(&ResponderStreamKey {
                        remote_peer_id: from_peer_id,
                        initiator_epoch: epoch,
                        stream_id: fin.stream_id,
                    })
                {
                    let inner = entry.value().handle.inner.clone();
                    drop(entry);
                    inner.handle_fin();
                }
                // Hard Rst-storm rule: NEVER emit Rst for unknown/stale Fin.
            }
            L4MuxTcpFrame::Rst(rst) => {
                if rst.from_responder {
                    if let Some((_, pending)) = self
                        .pending_connects
                        .remove_if(&rst.stream_id, |_, p| p.remote_peer_id == from_peer_id)
                    {
                        let _ = pending.tx.send(Err(rst.error_code));
                        return;
                    }
                    if let Some(entry) = self.initiator_streams.get(&rst.stream_id)
                        && entry.value().handle.inner.id().remote_peer_id == from_peer_id
                    {
                        let inner = entry.value().handle.inner.clone();
                        drop(entry);
                        inner.handle_rst(rst.error_code);
                    }
                } else if let Some(epoch) = self
                    .responder_active_epoch
                    .get(&(from_peer_id, rst.stream_id))
                    .map(|e| *e)
                    && let Some(entry) = self.responder_streams.get(&ResponderStreamKey {
                        remote_peer_id: from_peer_id,
                        initiator_epoch: epoch,
                        stream_id: rst.stream_id,
                    })
                {
                    let inner = entry.value().handle.inner.clone();
                    drop(entry);
                    inner.handle_rst(rst.error_code);
                }
                // Hard Rst-storm rule: NEVER emit Rst for incoming Rst.
            }
        }
    }

    fn handle_syn_ack(self: &Arc<Self>, from_peer_id: PeerId, syn_ack: L4MuxSynAck) {
        let Some(entry) = self.pending_connects.get(&syn_ack.stream_id) else {
            return;
        };
        if entry.value().remote_peer_id != from_peer_id
            || syn_ack.initiator_epoch != self.instance_epoch
        {
            // Reject stale-epoch or wrong-peer SynAck without tearing down the active attempt.
            return;
        }
        drop(entry);
        let Some((_, pending)) = self
            .pending_connects
            .remove_if(&syn_ack.stream_id, |_, p| p.remote_peer_id == from_peer_id)
        else {
            return;
        };

        let id = L4MuxStreamIdentity {
            remote_peer_id: from_peer_id,
            initiator_epoch: self.instance_epoch,
            stream_id: syn_ack.stream_id,
            is_initiator: true,
            is_exit_node: pending.is_exit_node,
            shard_key: pending.shard_key,
        };
        let (stream, handle) = L4MuxStream::new_with_config(
            id,
            syn_ack.initial_rx_window,
            self.transport(),
            self.lifecycle_sink(),
            L4MuxStreamConfig::for_tier(self.runtime_config.memory_tier()),
        );
        self.initiator_streams.insert(
            syn_ack.stream_id,
            InitiatorStreamEntry {
                handle,
                _slot: pending.slot,
            },
        );
        self.metrics.streams_opened.fetch_add(1, Ordering::Relaxed);
        self.metrics.active_streams.fetch_add(1, Ordering::Relaxed);

        if let Err(Ok(aborted_stream)) = pending.tx.send(Ok(stream)) {
            drop(aborted_stream);
        }
    }

    fn handle_syn(self: &Arc<Self>, from_peer_id: PeerId, is_exit_node: bool, syn: L4MuxSyn) {
        let my_peer_id = self.peer_port.my_peer_id().unwrap_or(0);
        let shard_key =
            compute_l4_mux_shard_key(my_peer_id, from_peer_id, syn.stream_id, syn.initiator_epoch);

        if syn.initiator_epoch == 0 {
            self.emit_rst_nonblocking(
                from_peer_id,
                is_exit_node,
                shard_key,
                syn.stream_id,
                true,
                L4MuxErrorCode::ConnRefused,
            );
            return;
        }

        let key = ResponderStreamKey {
            remote_peer_id: from_peer_id,
            initiator_epoch: syn.initiator_epoch,
            stream_id: syn.stream_id,
        };
        if self.responder_streams.contains_key(&key) {
            self.emit_rst_nonblocking(
                from_peer_id,
                is_exit_node,
                shard_key,
                syn.stream_id,
                true,
                L4MuxErrorCode::ConnRefused,
            );
            return;
        }

        enum SynTarget {
            Resolved(SocketAddr),
            Domain(String),
        }

        let syn_target = match &syn.dst_addr {
            L4MuxTargetAddr::Ipv4(v4) => {
                let pre_nat_ip = IpAddr::V4(*v4);
                let (real_dst, is_local_virtual) =
                    match self.resolve_destination_ip(pre_nat_ip, syn.dst_port) {
                        Ok(resolved) => resolved,
                        Err(code) => {
                            self.emit_rst_nonblocking(
                                from_peer_id,
                                is_exit_node,
                                shard_key,
                                syn.stream_id,
                                true,
                                code,
                            );
                            return;
                        }
                    };
                if !self.peer_port.check_l4_mux_acl(
                    true,
                    Protocol::Tcp,
                    syn.src_ip,
                    pre_nat_ip,
                    syn.src_port,
                    syn.dst_port,
                    Some(from_peer_id),
                    Some(my_peer_id),
                ) {
                    self.emit_rst_nonblocking(
                        from_peer_id,
                        is_exit_node,
                        shard_key,
                        syn.stream_id,
                        true,
                        L4MuxErrorCode::DeniedPolicy,
                    );
                    return;
                }
                if self.policy.should_deny_tcp_proxy(real_dst) {
                    self.emit_rst_nonblocking(
                        from_peer_id,
                        is_exit_node,
                        shard_key,
                        syn.stream_id,
                        true,
                        L4MuxErrorCode::DeniedPolicy,
                    );
                    return;
                }
                SynTarget::Resolved(self.rewrite_socket_dst(real_dst, is_local_virtual))
            }
            L4MuxTargetAddr::Ipv6(v6) => {
                let pre_nat_ip = IpAddr::V6(*v6);
                let (real_dst, is_local_virtual) =
                    match self.resolve_destination_ip(pre_nat_ip, syn.dst_port) {
                        Ok(resolved) => resolved,
                        Err(code) => {
                            self.emit_rst_nonblocking(
                                from_peer_id,
                                is_exit_node,
                                shard_key,
                                syn.stream_id,
                                true,
                                code,
                            );
                            return;
                        }
                    };
                if !self.peer_port.check_l4_mux_acl(
                    true,
                    Protocol::Tcp,
                    syn.src_ip,
                    pre_nat_ip,
                    syn.src_port,
                    syn.dst_port,
                    Some(from_peer_id),
                    Some(my_peer_id),
                ) {
                    self.emit_rst_nonblocking(
                        from_peer_id,
                        is_exit_node,
                        shard_key,
                        syn.stream_id,
                        true,
                        L4MuxErrorCode::DeniedPolicy,
                    );
                    return;
                }
                if self.policy.should_deny_tcp_proxy(real_dst) {
                    self.emit_rst_nonblocking(
                        from_peer_id,
                        is_exit_node,
                        shard_key,
                        syn.stream_id,
                        true,
                        L4MuxErrorCode::DeniedPolicy,
                    );
                    return;
                }
                SynTarget::Resolved(self.rewrite_socket_dst(real_dst, is_local_virtual))
            }
            L4MuxTargetAddr::Domain(domain) => {
                if !self.peer_port.is_exit_node_enabled() || self.dns.is_none() {
                    self.emit_rst_nonblocking(
                        from_peer_id,
                        is_exit_node,
                        shard_key,
                        syn.stream_id,
                        true,
                        L4MuxErrorCode::DeniedPolicy,
                    );
                    return;
                }
                SynTarget::Domain(domain.clone())
            }
        };

        // If a restarted peer reused stream_id with a newer initiator_epoch, retire the stale-epoch entry first.
        if let Some(old_epoch) = self
            .responder_active_epoch
            .get(&(from_peer_id, syn.stream_id))
            .map(|e| *e)
            && old_epoch != syn.initiator_epoch
        {
            let old_key = ResponderStreamKey {
                remote_peer_id: from_peer_id,
                initiator_epoch: old_epoch,
                stream_id: syn.stream_id,
            };
            if let Some((_, old_entry)) = self.responder_streams.remove(&old_key) {
                self.metrics.active_streams.fetch_sub(1, Ordering::Relaxed);
                old_entry.task_abort.abort();
                old_entry.handle.inner.abort_from_peer_disconnect();
            }
        }

        let Some(slot) = self.try_reserve_slot(from_peer_id) else {
            self.emit_rst_nonblocking(
                from_peer_id,
                is_exit_node,
                shard_key,
                syn.stream_id,
                true,
                L4MuxErrorCode::StreamLimit,
            );
            return;
        };

        let id = L4MuxStreamIdentity {
            remote_peer_id: from_peer_id,
            initiator_epoch: syn.initiator_epoch,
            stream_id: syn.stream_id,
            is_initiator: false,
            is_exit_node,
            shard_key,
        };
        let tier = self.runtime_config.memory_tier();
        let (mut mux_stream, handle) = L4MuxStream::new_with_config(
            id,
            syn.initial_rx_window,
            self.transport(),
            self.lifecycle_sink(),
            L4MuxStreamConfig::for_tier(tier),
        );

        let rt = self.clone();
        let task_handle = handle.inner.clone();
        let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
        let src_ip = syn.src_ip;
        let src_port = syn.src_port;
        let dst_port = syn.dst_port;
        let stream_id = syn.stream_id;
        let initiator_epoch = syn.initiator_epoch;
        let task_abort = tokio::spawn(async move {
            // Wait until responder_streams / active_streams / responder_active_epoch are populated
            // so fast failure cleanup (abort_with_rst -> handle_stream_closed) cannot run early.
            if start_rx.await.is_err() {
                return;
            }

            let socket_dst = match syn_target {
                SynTarget::Resolved(addr) => addr,
                SynTarget::Domain(domain) => {
                    let Some(dns) = &rt.dns else {
                        task_handle.abort_with_rst(L4MuxErrorCode::DeniedPolicy);
                        return;
                    };
                    let pre_nat_ip = match dns
                        .resolve(DnsQuery::new(&domain, rt.socket_context.clone()))
                        .await
                    {
                        Ok(ips) if !ips.is_empty() => ips[0],
                        _ => {
                            task_handle.abort_with_rst(L4MuxErrorCode::ConnRefused);
                            return;
                        }
                    };
                    let (real_dst, is_local_virtual) =
                        match rt.resolve_destination_ip(pre_nat_ip, dst_port) {
                            Ok(resolved) => resolved,
                            Err(code) => {
                                task_handle.abort_with_rst(code);
                                return;
                            }
                        };
                    if !rt.peer_port.check_l4_mux_acl(
                        true,
                        Protocol::Tcp,
                        src_ip,
                        pre_nat_ip,
                        src_port,
                        dst_port,
                        Some(from_peer_id),
                        Some(my_peer_id),
                    ) {
                        task_handle.abort_with_rst(L4MuxErrorCode::DeniedPolicy);
                        return;
                    }
                    if rt.policy.should_deny_tcp_proxy(real_dst) {
                        task_handle.abort_with_rst(L4MuxErrorCode::DeniedPolicy);
                        return;
                    }
                    rt.rewrite_socket_dst(real_dst, is_local_virtual)
                }
            };

            let connect_opt = TcpConnectOptions::proxy_nat(socket_dst)
                .with_bind(TcpBindOptions::default().with_context(rt.socket_context.clone()));
            let mut host_socket = match time::timeout(
                L4_MUX_RESPONDER_CONNECT_TIMEOUT,
                rt.host.connect_tcp(connect_opt),
            )
            .await
            {
                Ok(Ok(sock)) => sock,
                Ok(Err(err)) => {
                    tracing::debug!(?err, ?socket_dst, "L4Mux responder connect_tcp failed");
                    task_handle.abort_with_rst(L4MuxErrorCode::ConnRefused);
                    return;
                }
                Err(_) => {
                    tracing::debug!(?socket_dst, "L4Mux responder connect_tcp timed out");
                    task_handle.abort_with_rst(L4MuxErrorCode::Timeout);
                    return;
                }
            };

            let syn_ack = L4MuxTcpFrame::SynAck(L4MuxSynAck {
                stream_id,
                initial_rx_window: l4_mux_initial_rx_window(tier),
                initiator_epoch,
            });
            let Ok(mut pkt) = syn_ack.encode_to_zc_packet() else {
                task_handle.abort_with_rst(L4MuxErrorCode::NormalAbort);
                return;
            };
            pkt.set_l4_mux_shard_key(Some(shard_key));
            if let Err(err) = rt
                .peer_port
                .send_l4_mux_packet(from_peer_id, is_exit_node, true, pkt)
                .await
            {
                tracing::debug!(?err, "L4Mux SynAck send failed");
                task_handle.abort_with_rst(L4MuxErrorCode::NormalAbort);
                return;
            }

            let _ = tokio::io::copy_bidirectional_with_sizes(
                &mut mux_stream,
                &mut host_socket,
                65_536,
                65_536,
            )
            .await;
            drop(mux_stream);
            drop(host_socket);
        })
        .abort_handle();

        self.responder_active_epoch
            .insert((from_peer_id, syn.stream_id), syn.initiator_epoch);
        self.responder_streams.insert(
            key,
            ResponderStreamEntry {
                handle,
                _slot: slot,
                task_abort,
            },
        );
        self.metrics.streams_opened.fetch_add(1, Ordering::Relaxed);
        self.metrics.active_streams.fetch_add(1, Ordering::Relaxed);
        let _ = start_tx.send(());
    }

    pub(crate) fn enqueue_udp_packet(
        self: &Arc<Self>,
        from_peer_id: PeerId,
        is_exit_node: bool,
        payload: bytes::Bytes,
    ) {
        if !self.is_enabled() {
            return;
        }
        let sender = self.udp_ingress_tx.lock().clone();
        let Some(tx) = sender else {
            self.metrics.udp_rx_drops.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if tx
            .try_send(QueuedUdpPacket {
                from_peer_id,
                is_exit_node,
                payload,
            })
            .is_err()
        {
            self.metrics.udp_rx_drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) async fn handle_udp_packet(
        self: &Arc<Self>,
        from_peer_id: PeerId,
        is_exit_node: bool,
        payload: bytes::Bytes,
    ) {
        if !self.is_enabled() {
            return;
        }
        let Ok(frame) = L4MuxUdpFrame::decode_bytes(payload) else {
            return;
        };
        if self.peer_port.peer_has_live_conns(from_peer_id) {
            self.confirmed_peers.insert(from_peer_id);
        }
        self.metrics.udp_rx_packets.fetch_add(1, Ordering::Relaxed);
        let Some(frame) = self.udp_reassembler.push(from_peer_id, frame) else {
            return;
        };

        if frame.is_reply {
            if frame.initiator_epoch != self.instance_epoch {
                return;
            }
            if let Some(tx) = self.udp_sockets.get(&frame.assoc_id)
                && tx.try_send((frame.payload, frame.src_addr)).is_err()
            {
                self.metrics.udp_rx_drops.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }

        let my_peer_id = self.peer_port.my_peer_id();
        let is_local_virtual = self.peer_port.is_local_virtual_ip(&frame.dst_addr.ip());

        if is_local_virtual
            && let Some(assoc_id) = self
                .udp_listeners_by_port
                .get(&frame.dst_addr.port())
                .map(|entry| *entry)
            && let Some(tx) = self.udp_sockets.get(&assoc_id)
        {
            if !self.peer_port.check_l4_mux_acl(
                true,
                Protocol::Udp,
                frame.src_addr.ip(),
                frame.dst_addr.ip(),
                frame.src_addr.port(),
                frame.dst_addr.port(),
                Some(from_peer_id),
                my_peer_id,
            ) {
                return;
            }
            if tx.try_send((frame.payload, frame.src_addr)).is_err() {
                self.metrics.udp_rx_drops.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }

        let Ok((real_dst, resolved_is_local_virtual)) =
            self.resolve_destination_ip(frame.dst_addr.ip(), frame.dst_addr.port())
        else {
            return;
        };

        if !self.peer_port.check_l4_mux_acl(
            true,
            Protocol::Udp,
            frame.src_addr.ip(),
            frame.dst_addr.ip(),
            frame.src_addr.port(),
            frame.dst_addr.port(),
            Some(from_peer_id),
            my_peer_id,
        ) {
            return;
        }

        if self.policy.should_deny_udp_proxy(real_dst) {
            return;
        }

        let socket_dst = self.rewrite_socket_dst(real_dst, resolved_is_local_virtual);
        let key = L4MuxUdpNatKey {
            from_peer_id,
            initiator_epoch: frame.initiator_epoch,
            assoc_id: frame.assoc_id,
            src_port: frame.src_addr.port(),
            is_ipv6: socket_dst.is_ipv6(),
        };
        if let Err(err) = self
            .udp_nat
            .send_datagram(
                key,
                frame.src_addr.ip(),
                frame.dst_addr,
                socket_dst,
                is_exit_node,
                frame.payload,
                self.transport(),
            )
            .await
        {
            tracing::debug!(?err, ?socket_dst, "L4Mux UDP NAT send_datagram failed");
        }
    }
}

#[async_trait::async_trait]
impl<H> L4MuxTransport for L4MuxRuntime<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    async fn send_l4_mux_packet(
        &self,
        dst_peer_id: PeerId,
        is_exit_node: bool,
        reliable: bool,
        packet: ZCPacket,
    ) -> anyhow::Result<()> {
        self.peer_port
            .send_l4_mux_packet(dst_peer_id, is_exit_node, reliable, packet)
            .await
    }

    fn try_send_l4_mux_packet(
        &self,
        dst_peer_id: PeerId,
        is_exit_node: bool,
        packet: ZCPacket,
    ) -> anyhow::Result<()> {
        self.peer_port
            .try_send_l4_mux_packet(dst_peer_id, is_exit_node, packet)
    }
}

#[async_trait::async_trait]
impl<H> L4MuxUdpBackend for L4MuxRuntime<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    async fn try_send_udp(
        &self,
        assoc_id: u32,
        local_port: u16,
        buf: &[u8],
        addr: SocketAddr,
    ) -> io::Result<Option<usize>> {
        if !self.is_enabled() || buf.len() > super::codec::L4_MUX_UDP_MAX_DATAGRAM {
            return Ok(None);
        }
        let (peers, is_exit_node) = self.peer_port.get_msg_dst_peer(&addr.ip()).await;
        if peers.len() != 1 {
            return Ok(None);
        }
        let dst_peer_id = peers[0];
        if !self.can_use_l4_mux_udp(dst_peer_id, buf.len()).await {
            return Ok(None);
        }

        let src_ip = if addr.is_ipv4() {
            self.peer_port
                .local_ipv4()
                .map(|inet| IpAddr::V4(inet.address()))
                .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
        } else {
            self.peer_port
                .local_ipv6()
                .map(|inet| IpAddr::V6(inet.address()))
                .unwrap_or(IpAddr::V6(Ipv6Addr::UNSPECIFIED))
        };
        let my_peer_id = self.peer_port.my_peer_id();
        if !self.peer_port.check_l4_mux_acl(
            false,
            Protocol::Udp,
            src_ip,
            addr.ip(),
            local_port,
            addr.port(),
            my_peer_id,
            Some(dst_peer_id),
        ) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "L4Mux outbound UDP denied by ACL",
            ));
        }

        let msg_id = (self.next_udp_frag_msg_id.fetch_add(1, Ordering::Relaxed) & 0xffff) as u16;
        let packets = L4MuxUdpFrame::encode_udp_fragments(
            assoc_id,
            self.instance_epoch,
            false,
            SocketAddr::new(src_ip, local_port),
            addr,
            bytes::Bytes::copy_from_slice(buf),
            msg_id,
        )
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
        for pkt in packets {
            self.peer_port
                .send_l4_mux_packet(dst_peer_id, is_exit_node, false, pkt)
                .await
                .map_err(io::Error::other)?;
            self.metrics.udp_tx_packets.fetch_add(1, Ordering::Relaxed);
        }
        Ok(Some(buf.len()))
    }

    fn unregister_udp_socket(&self, assoc_id: u32, local_port: u16) {
        self.udp_sockets.remove(&assoc_id);
        if local_port != 0 {
            self.udp_listeners_by_port
                .remove_if(&local_port, |_, id| *id == assoc_id);
        }
    }
}

/// Wrapper implementing [`PeerPacketFilter`] for `Arc<L4MuxRuntime<H>>` so
/// incoming `L4MuxTcp` and `L4MuxUdp` packets can be handled asynchronously.
pub(crate) struct L4MuxPacketFilter<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    runtime: Arc<L4MuxRuntime<H>>,
}

impl<H> L4MuxPacketFilter<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    pub(crate) fn new(runtime: Arc<L4MuxRuntime<H>>) -> Self {
        Self { runtime }
    }
}

#[async_trait::async_trait]
impl<H> PeerPacketFilter for L4MuxPacketFilter<H>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory + 'static,
{
    async fn try_process_packet_from_peer(&self, packet: ZCPacket) -> PeerPacketFilterResult {
        let Some(hdr) = packet.peer_manager_header() else {
            return PeerPacketFilterResult::Pass(packet);
        };
        let packet_type = hdr.packet_type;
        if packet_type != crate::packet::PacketType::L4MuxTcp as u8
            && packet_type != crate::packet::PacketType::L4MuxUdp as u8
        {
            return PeerPacketFilterResult::Pass(packet);
        }
        let from_peer_id = hdr.from_peer_id.get();
        let is_exit_node = hdr.is_exit_node();
        let payload = packet.payload_bytes().freeze();
        if packet_type == crate::packet::PacketType::L4MuxTcp as u8 {
            self.runtime
                .handle_tcp_packet(from_peer_id, is_exit_node, payload)
                .await;
        } else {
            self.runtime
                .enqueue_udp_packet(from_peer_id, is_exit_node, payload);
        }
        PeerPacketFilterResult::Consumed
    }
}

#[cfg(test)]
mod tests {
    use super::super::codec::L4MuxFin;
    use super::*;
    use crate::{
        config::peers::PeerRuntimeSnapshot,
        config::runtime::CoreRuntimeConfig,
        gateway::proxy::cidr_table::ProxyCidrRule,
        peers::acl::filter::AclFilter,
        peers::route::DisabledRoute,
        socket::{
            tcp::{TcpConnectOptions, VirtualTcpSocket},
            udp::{UdpBindOptions, VirtualUdpSocket},
        },
    };
    use bytes::Bytes;
    use easytier_proto::acl::{Acl, AclV1, Action, Chain, ChainType, Rule};
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct MockTcpSocket(tokio::io::DuplexStream);

    impl tokio::io::AsyncRead for MockTcpSocket {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::pin::Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
        }
    }

    impl tokio::io::AsyncWrite for MockTcpSocket {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            std::pin::Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::pin::Pin::new(&mut self.get_mut().0).poll_flush(cx)
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::pin::Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
        }
    }

    impl VirtualTcpSocket for MockTcpSocket {
        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok("127.0.0.1:40000".parse().unwrap())
        }

        fn peer_addr(&self) -> io::Result<SocketAddr> {
            Ok("127.0.0.1:80".parse().unwrap())
        }
    }

    struct MockUdpSocket;

    #[async_trait::async_trait]
    impl VirtualUdpSocket for MockUdpSocket {
        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok("127.0.0.1:40000".parse().unwrap())
        }

        async fn send_to(&self, data: &[u8], _addr: SocketAddr) -> io::Result<usize> {
            Ok(data.len())
        }

        async fn recv_from(&self, _buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
            std::future::pending().await
        }
    }

    struct RecordingHost {
        tcp_connect_calls: AtomicUsize,
        last_tcp_dst: Mutex<Option<SocketAddr>>,
        open_peers: Mutex<Vec<tokio::io::DuplexStream>>,
    }

    impl RecordingHost {
        fn new() -> Self {
            Self {
                tcp_connect_calls: AtomicUsize::new(0),
                last_tcp_dst: Mutex::new(None),
                open_peers: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl VirtualTcpSocketFactory for RecordingHost {
        type Socket = MockTcpSocket;

        async fn connect_tcp(&self, options: TcpConnectOptions) -> anyhow::Result<Self::Socket> {
            self.tcp_connect_calls.fetch_add(1, Ordering::AcqRel);
            *self.last_tcp_dst.lock() = Some(options.remote_addr);
            let (sock, peer) = tokio::io::duplex(4096);
            self.open_peers.lock().push(peer);
            Ok(MockTcpSocket(sock))
        }
    }

    #[async_trait::async_trait]
    impl VirtualUdpSocketFactory for RecordingHost {
        type Socket = MockUdpSocket;

        async fn bind_udp(&self, _options: UdpBindOptions) -> anyhow::Result<Arc<Self::Socket>> {
            Ok(Arc::new(MockUdpSocket))
        }
    }

    struct MockPeerPort {
        my_id: PeerId,
        local_v4: Ipv4Addr,
        exit_node: AtomicBool,
        acl: Arc<AclFilter>,
        tx: mpsc::UnboundedSender<(PeerId, bool, bool, ZCPacket)>,
        live_peers: Mutex<Vec<PeerId>>,
    }

    #[async_trait::async_trait]
    impl L4MuxTransport for MockPeerPort {
        async fn send_l4_mux_packet(
            &self,
            dst_peer_id: PeerId,
            is_exit_node: bool,
            reliable: bool,
            packet: ZCPacket,
        ) -> anyhow::Result<()> {
            self.tx
                .send((dst_peer_id, is_exit_node, reliable, packet))
                .map_err(|_| anyhow::anyhow!("closed"))
        }

        fn try_send_l4_mux_packet(
            &self,
            dst_peer_id: PeerId,
            is_exit_node: bool,
            packet: ZCPacket,
        ) -> anyhow::Result<()> {
            self.tx
                .send((dst_peer_id, is_exit_node, false, packet))
                .map_err(|_| anyhow::anyhow!("closed"))
        }
    }

    #[async_trait::async_trait]
    impl L4MuxPeerPort for MockPeerPort {
        fn my_peer_id(&self) -> Option<PeerId> {
            Some(self.my_id)
        }

        fn is_exit_node_enabled(&self) -> bool {
            self.exit_node.load(Ordering::Acquire)
        }

        fn local_ipv4(&self) -> Option<cidr::Ipv4Inet> {
            cidr::Ipv4Inet::new(self.local_v4, 24).ok()
        }

        fn local_ipv6(&self) -> Option<cidr::Ipv6Inet> {
            None
        }

        fn is_local_virtual_ip(&self, ip: &IpAddr) -> bool {
            *ip == IpAddr::V4(self.local_v4)
        }

        fn feature_flags(&self) -> Option<PeerFeatureFlag> {
            Some(PeerFeatureFlag {
                l4_mux: true,
                ..Default::default()
            })
        }

        fn peer_has_reliable_direct_conn(&self, peer_id: PeerId) -> bool {
            self.live_peers.lock().contains(&peer_id)
        }

        async fn peer_supports_l4_mux(&self, peer_id: PeerId) -> bool {
            self.live_peers.lock().contains(&peer_id)
        }

        fn peer_has_live_conns(&self, peer_id: PeerId) -> bool {
            self.live_peers.lock().contains(&peer_id)
        }

        async fn get_msg_dst_peer(&self, _addr: &IpAddr) -> (Vec<PeerId>, bool) {
            (Vec::new(), false)
        }

        fn check_l4_mux_acl(
            &self,
            is_in: bool,
            protocol: Protocol,
            src_ip: IpAddr,
            dst_ip: IpAddr,
            src_port: u16,
            dst_port: u16,
            _src_peer_id: Option<PeerId>,
            _dst_peer_id: Option<PeerId>,
        ) -> bool {
            self.acl.process_l4_mux_check(
                is_in,
                protocol,
                src_ip,
                dst_ip,
                src_port,
                dst_port,
                &DisabledRoute,
            )
        }

        fn subscribe_peer_events(
            &self,
        ) -> Option<tokio::sync::broadcast::Receiver<PeerContextEvent>> {
            None
        }
    }

    struct DenyPortPolicy(u16);

    impl L4MuxDestinationPolicy for DenyPortPolicy {
        fn should_deny_tcp_proxy(&self, dst: SocketAddr) -> bool {
            dst.port() == self.0
        }

        fn should_deny_udp_proxy(&self, dst: SocketAddr) -> bool {
            dst.port() == self.0
        }
    }

    type TestRuntimeParts = (
        Arc<L4MuxRuntime<RecordingHost>>,
        Arc<RecordingHost>,
        Arc<MockPeerPort>,
        mpsc::UnboundedReceiver<(PeerId, bool, bool, ZCPacket)>,
    );

    fn make_runtime(
        my_id: PeerId,
        local_v4: Ipv4Addr,
        exit_node: bool,
        no_tun: bool,
        acl: Arc<AclFilter>,
        denied_port: u16,
    ) -> TestRuntimeParts {
        let mut services = CoreRuntimeConfig::default();
        services.proxy.no_tun = no_tun;
        services.proxy.enable_exit_node = exit_node;
        let runtime_config =
            CoreRuntimeConfigStore::new(services, Arc::new(PeerRuntimeSnapshot::default()));
        let (tx, rx) = mpsc::unbounded_channel();
        let peer_port = Arc::new(MockPeerPort {
            my_id,
            local_v4,
            exit_node: AtomicBool::new(exit_node),
            acl,
            tx,
            live_peers: Mutex::new(vec![2]),
        });
        let host = Arc::new(RecordingHost::new());
        let cidr_table = Arc::new(ProxyCidrTable::from_snapshot(ProxyCidrSnapshot {
            rules: vec![ProxyCidrRule {
                cidr: "203.0.113.0/24".parse().unwrap(),
                mapped_cidr: None,
            }],
        }));
        let rt = L4MuxRuntime::new_with_parts(
            runtime_config,
            peer_port.clone(),
            host.clone(),
            SocketContext::default(),
            cidr_table,
            false,
            Arc::new(DenyPortPolicy(denied_port)),
            None,
        );
        (rt, host, peer_port, rx)
    }

    #[tokio::test]
    async fn test_l4_mux_peer_disconnect_reclaims_all_streams() {
        let acl = Arc::new(AclFilter::new());
        let (rt, _host, peer_port, mut wire_rx) =
            make_runtime(1, Ipv4Addr::new(10, 144, 144, 1), false, true, acl, 11010);

        let rt_wire = rt.clone();
        let responder_task = tokio::spawn(async move {
            while let Some((_dst, _exit, _reliable, pkt)) = wire_rx.recv().await {
                if let Ok(L4MuxTcpFrame::Syn(syn)) = L4MuxTcpFrame::decode_slice(pkt.payload()) {
                    let ack = L4MuxTcpFrame::SynAck(L4MuxSynAck {
                        stream_id: syn.stream_id,
                        initial_rx_window: 0, // force writer to block on tx_credit == 0
                        initiator_epoch: syn.initiator_epoch,
                    })
                    .encode_to_bytes()
                    .unwrap();
                    rt_wire.handle_tcp_packet(2, false, ack).await;
                }
            }
        });

        let mut streams = Vec::with_capacity(500);
        for i in 0..500u16 {
            let stream = rt
                .connect_tcp(
                    2,
                    false,
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 144, 144, 1)), 30000 + i),
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 144, 144, 2)), 8080),
                    Some(Duration::from_secs(5)),
                    false,
                )
                .await
                .unwrap();
            streams.push(stream);
        }
        assert_eq!(rt.metrics().active_streams, 500);

        let mut tasks = JoinSet::new();
        for mut stream in streams {
            tasks.spawn(async move {
                let write_res = stream.write_all(b"blocked-at-zero-credit").await;
                let mut buf = [0u8; 8];
                let read_res = stream.read(&mut buf).await;
                assert!(write_res.is_err());
                assert!(read_res.is_err());
            });
        }
        tokio::task::yield_now().await;

        peer_port.live_peers.lock().clear();
        let start = Instant::now();
        rt.on_peer_disconnected(2);

        time::timeout(Duration::from_millis(500), async {
            while let Some(res) = tasks.join_next().await {
                res.unwrap();
            }
        })
        .await
        .expect("all 500 blocked streams must resolve promptly on peer disconnect");

        assert!(start.elapsed() < Duration::from_millis(500));
        assert_eq!(rt.metrics().active_streams, 0);
        assert_eq!(rt.accounting.lock().peer_count(2), 0);
        responder_task.abort();
    }

    #[tokio::test]
    async fn test_l4_mux_acl_exit_node_and_forgery_rejection() {
        let acl = Arc::new(AclFilter::new());
        acl.reload_rules(Some(&Acl {
            acl_v1: Some(AclV1 {
                chains: vec![Chain {
                    name: "drop-port-9999".to_owned(),
                    chain_type: ChainType::Inbound as i32,
                    default_action: Action::Allow as i32,
                    enabled: true,
                    rules: vec![Rule {
                        name: "block-9999".to_owned(),
                        priority: 10,
                        action: Action::Drop as i32,
                        protocol: Protocol::Tcp as i32,
                        ports: vec!["9999".to_owned()],
                        enabled: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }),
        }));

        let (rt, host, _peer_port, mut wire_rx) =
            make_runtime(1, Ipv4Addr::new(10, 144, 144, 2), false, true, acl, 11010);

        // 1. External destination when enable_exit_node == false -> DeniedPolicy, 0 host sockets
        let syn_exit = L4MuxTcpFrame::Syn(L4MuxSyn {
            stream_id: 1,
            initial_rx_window: 65536,
            initiator_epoch: 11,
            src_ip: IpAddr::V4(Ipv4Addr::new(10, 144, 144, 1)),
            src_port: 40001,
            dst_addr: L4MuxTargetAddr::Ipv4(Ipv4Addr::new(198, 51, 100, 99)),
            dst_port: 80,
        })
        .encode_to_bytes()
        .unwrap();
        rt.handle_tcp_packet(2, true, syn_exit).await;
        let (_, _, _, rst1) = wire_rx.recv().await.unwrap();
        assert_eq!(
            L4MuxTcpFrame::decode_slice(rst1.payload()).unwrap(),
            L4MuxTcpFrame::Rst(L4MuxRst {
                stream_id: 1,
                from_responder: true,
                error_code: L4MuxErrorCode::DeniedPolicy,
            })
        );
        assert_eq!(host.tcp_connect_calls.load(Ordering::Acquire), 0);

        // 2. ACL blocked port 9999 on local virtual IP -> DeniedPolicy, 0 host sockets
        let syn_acl = L4MuxTcpFrame::Syn(L4MuxSyn {
            stream_id: 2,
            initial_rx_window: 65536,
            initiator_epoch: 11,
            src_ip: IpAddr::V4(Ipv4Addr::new(10, 144, 144, 1)),
            src_port: 40002,
            dst_addr: L4MuxTargetAddr::Ipv4(Ipv4Addr::new(10, 144, 144, 2)),
            dst_port: 9999,
        })
        .encode_to_bytes()
        .unwrap();
        rt.handle_tcp_packet(2, false, syn_acl).await;
        let (_, _, _, rst2) = wire_rx.recv().await.unwrap();
        assert_eq!(
            L4MuxTcpFrame::decode_slice(rst2.payload()).unwrap(),
            L4MuxTcpFrame::Rst(L4MuxRst {
                stream_id: 2,
                from_responder: true,
                error_code: L4MuxErrorCode::DeniedPolicy,
            })
        );
        assert_eq!(host.tcp_connect_calls.load(Ordering::Acquire), 0);

        // 3. Proxy loop port 11010 -> DeniedPolicy, 0 host sockets
        let syn_loop = L4MuxTcpFrame::Syn(L4MuxSyn {
            stream_id: 3,
            initial_rx_window: 65536,
            initiator_epoch: 11,
            src_ip: IpAddr::V4(Ipv4Addr::new(10, 144, 144, 1)),
            src_port: 40003,
            dst_addr: L4MuxTargetAddr::Ipv4(Ipv4Addr::new(10, 144, 144, 2)),
            dst_port: 11010,
        })
        .encode_to_bytes()
        .unwrap();
        rt.handle_tcp_packet(2, false, syn_loop).await;
        let (_, _, _, rst3) = wire_rx.recv().await.unwrap();
        assert_eq!(
            L4MuxTcpFrame::decode_slice(rst3.payload()).unwrap(),
            L4MuxTcpFrame::Rst(L4MuxRst {
                stream_id: 3,
                from_responder: true,
                error_code: L4MuxErrorCode::DeniedPolicy,
            })
        );
        assert_eq!(host.tcp_connect_calls.load(Ordering::Acquire), 0);

        // 4. Allowed local virtual IP with no_tun == true rewrites to 127.0.0.1
        let syn_ok = L4MuxTcpFrame::Syn(L4MuxSyn {
            stream_id: 4,
            initial_rx_window: 65536,
            initiator_epoch: 11,
            src_ip: IpAddr::V4(Ipv4Addr::new(10, 144, 144, 1)),
            src_port: 40004,
            dst_addr: L4MuxTargetAddr::Ipv4(Ipv4Addr::new(10, 144, 144, 2)),
            dst_port: 8080,
        })
        .encode_to_bytes()
        .unwrap();
        rt.handle_tcp_packet(2, false, syn_ok).await;
        let (_, _, _, ack_pkt) = wire_rx.recv().await.unwrap();
        assert!(matches!(
            L4MuxTcpFrame::decode_slice(ack_pkt.payload()).unwrap(),
            L4MuxTcpFrame::SynAck(_)
        ));
        assert_eq!(
            *host.last_tcp_dst.lock(),
            Some("127.0.0.1:8080".parse().unwrap())
        );

        // 5. Duplicate Syn for active (peer=2, epoch=11, stream_id=4) -> ConnRefused
        let syn_dup = L4MuxTcpFrame::Syn(L4MuxSyn {
            stream_id: 4,
            initial_rx_window: 65536,
            initiator_epoch: 11,
            src_ip: IpAddr::V4(Ipv4Addr::new(10, 144, 144, 1)),
            src_port: 40004,
            dst_addr: L4MuxTargetAddr::Ipv4(Ipv4Addr::new(10, 144, 144, 2)),
            dst_port: 8080,
        })
        .encode_to_bytes()
        .unwrap();
        rt.handle_tcp_packet(2, false, syn_dup).await;
        let (_, _, _, rst_dup) = wire_rx.recv().await.unwrap();
        assert_eq!(
            L4MuxTcpFrame::decode_slice(rst_dup.payload()).unwrap(),
            L4MuxTcpFrame::Rst(L4MuxRst {
                stream_id: 4,
                from_responder: true,
                error_code: L4MuxErrorCode::ConnRefused,
            })
        );

        // 6. Proxy CIDR destination 203.0.113.50:8080 allowed without exit_node and without loopback rewrite
        let syn_cidr = L4MuxTcpFrame::Syn(L4MuxSyn {
            stream_id: 5,
            initial_rx_window: 65536,
            initiator_epoch: 11,
            src_ip: IpAddr::V4(Ipv4Addr::new(10, 144, 144, 1)),
            src_port: 40005,
            dst_addr: L4MuxTargetAddr::Ipv4(Ipv4Addr::new(203, 0, 113, 50)),
            dst_port: 8080,
        })
        .encode_to_bytes()
        .unwrap();
        rt.handle_tcp_packet(2, false, syn_cidr).await;
        let (_, _, _, ack_cidr) = wire_rx.recv().await.unwrap();
        assert!(matches!(
            L4MuxTcpFrame::decode_slice(ack_cidr.payload()).unwrap(),
            L4MuxTcpFrame::SynAck(_)
        ));
        assert_eq!(
            *host.last_tcp_dst.lock(),
            Some("203.0.113.50:8080".parse().unwrap())
        );

        // 7. Unknown Data emits Rst, unknown Fin/Rst never emits Rst
        let unknown_fin = L4MuxTcpFrame::Fin(L4MuxFin {
            stream_id: 999,
            from_responder: false,
        })
        .encode_to_bytes()
        .unwrap();
        rt.handle_tcp_packet(2, false, unknown_fin).await;
        assert!(wire_rx.try_recv().is_err());

        let unknown_rst = L4MuxTcpFrame::Rst(L4MuxRst {
            stream_id: 999,
            from_responder: false,
            error_code: L4MuxErrorCode::NormalAbort,
        })
        .encode_to_bytes()
        .unwrap();
        rt.handle_tcp_packet(2, false, unknown_rst).await;
        assert!(wire_rx.try_recv().is_err());

        rt.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_l4_mux_fast_conn_refused_handle_syn_zero_leak() {
        struct RefusingHost;

        #[async_trait::async_trait]
        impl VirtualTcpSocketFactory for RefusingHost {
            type Socket = MockTcpSocket;

            async fn connect_tcp(
                &self,
                _options: TcpConnectOptions,
            ) -> anyhow::Result<Self::Socket> {
                Err(io::Error::new(io::ErrorKind::ConnectionRefused, "refused").into())
            }
        }

        #[async_trait::async_trait]
        impl VirtualUdpSocketFactory for RefusingHost {
            type Socket = MockUdpSocket;

            async fn bind_udp(
                &self,
                _options: UdpBindOptions,
            ) -> anyhow::Result<Arc<Self::Socket>> {
                Ok(Arc::new(MockUdpSocket))
            }
        }

        let services = CoreRuntimeConfig::default();
        let runtime_config =
            CoreRuntimeConfigStore::new(services, Arc::new(PeerRuntimeSnapshot::default()));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let peer_port = Arc::new(MockPeerPort {
            my_id: 1,
            local_v4: Ipv4Addr::new(10, 144, 144, 2),
            exit_node: AtomicBool::new(false),
            acl: Arc::new(AclFilter::new()),
            tx,
            live_peers: Mutex::new(vec![2]),
        });
        let host = Arc::new(RefusingHost);
        let rt = L4MuxRuntime::new_with_parts(
            runtime_config,
            peer_port,
            host,
            SocketContext::default(),
            Arc::new(ProxyCidrTable::new()),
            false,
            Arc::new(DenyPortPolicy(0)),
            None,
        );

        for stream_id in 1..=100u32 {
            let syn = L4MuxTcpFrame::Syn(L4MuxSyn {
                stream_id,
                initial_rx_window: 65_536,
                initiator_epoch: 55,
                src_ip: IpAddr::V4(Ipv4Addr::new(10, 144, 144, 1)),
                src_port: 40_000 + stream_id as u16,
                dst_addr: L4MuxTargetAddr::Ipv4(Ipv4Addr::new(10, 144, 144, 2)),
                dst_port: 9000,
            })
            .encode_to_bytes()
            .unwrap();
            rt.handle_tcp_packet(2, false, syn).await;
        }

        for _ in 0..100 {
            let (_, _, _, pkt) = time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                L4MuxTcpFrame::decode_slice(pkt.payload()).unwrap(),
                L4MuxTcpFrame::Rst(L4MuxRst {
                    error_code: L4MuxErrorCode::ConnRefused,
                    ..
                })
            ));
        }

        time::timeout(Duration::from_secs(2), async {
            loop {
                if rt.metrics().active_streams == 0
                    && rt.responder_streams.is_empty()
                    && rt.responder_active_epoch.is_empty()
                    && rt.accounting.lock().total == 0
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fast ConnRefused must leave zero leaked responder streams or slot accounting");
    }

    #[tokio::test]
    async fn test_l4_mux_pre_nat_proxy_cidrs_acl_and_udp_offload() {
        use tokio::sync::Notify;

        struct BlockingUdpHost {
            bind_gate: Arc<Notify>,
            tcp_connects: AtomicUsize,
            last_tcp_dst: Mutex<Option<SocketAddr>>,
        }

        #[async_trait::async_trait]
        impl VirtualTcpSocketFactory for BlockingUdpHost {
            type Socket = MockTcpSocket;

            async fn connect_tcp(
                &self,
                options: TcpConnectOptions,
            ) -> anyhow::Result<Self::Socket> {
                self.tcp_connects.fetch_add(1, Ordering::AcqRel);
                *self.last_tcp_dst.lock() = Some(options.remote_addr);
                let (s, _) = tokio::io::duplex(1024);
                Ok(MockTcpSocket(s))
            }
        }

        #[async_trait::async_trait]
        impl VirtualUdpSocketFactory for BlockingUdpHost {
            type Socket = MockUdpSocket;

            async fn bind_udp(
                &self,
                _options: UdpBindOptions,
            ) -> anyhow::Result<Arc<Self::Socket>> {
                self.bind_gate.notified().await;
                Ok(Arc::new(MockUdpSocket))
            }
        }

        let acl = Arc::new(AclFilter::new());
        // Drop pre-NAT mapped IP 198.51.100.42 while allowing post-NAT real subnet 192.0.2.0/24.
        acl.reload_rules(Some(&Acl {
            acl_v1: Some(AclV1 {
                chains: vec![Chain {
                    name: "drop-mapped-ip".to_owned(),
                    chain_type: ChainType::Inbound as i32,
                    default_action: Action::Allow as i32,
                    enabled: true,
                    rules: vec![Rule {
                        name: "block-pre-nat-198-51-100-42".to_owned(),
                        priority: 10,
                        action: Action::Drop as i32,
                        protocol: Protocol::Tcp as i32,
                        destination_ips: vec!["198.51.100.42/32".to_owned()],
                        enabled: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }),
        }));

        let runtime_config = CoreRuntimeConfigStore::new(
            CoreRuntimeConfig::default(),
            Arc::new(PeerRuntimeSnapshot::default()),
        );
        let (tx, mut wire_rx) = mpsc::unbounded_channel();
        let peer_port = Arc::new(MockPeerPort {
            my_id: 1,
            local_v4: Ipv4Addr::new(10, 144, 144, 2),
            exit_node: AtomicBool::new(false),
            acl,
            tx,
            live_peers: Mutex::new(vec![2]),
        });
        let gate = Arc::new(Notify::new());
        let host = Arc::new(BlockingUdpHost {
            bind_gate: gate.clone(),
            tcp_connects: AtomicUsize::new(0),
            last_tcp_dst: Mutex::new(None),
        });
        let cidr_table = Arc::new(ProxyCidrTable::from_snapshot(ProxyCidrSnapshot {
            rules: vec![ProxyCidrRule {
                cidr: "192.0.2.0/24".parse().unwrap(),
                mapped_cidr: Some("198.51.100.0/24".parse().unwrap()),
            }],
        }));
        let rt = L4MuxRuntime::new_with_parts(
            runtime_config,
            peer_port,
            host.clone(),
            SocketContext::default(),
            cidr_table,
            false,
            Arc::new(DenyPortPolicy(0)),
            None,
        );
        rt.start().await;

        // 1. Pre-NAT ACL denies 198.51.100.42 even though post-NAT 192.0.2.42 is allowed.
        let syn_blocked = L4MuxTcpFrame::Syn(L4MuxSyn {
            stream_id: 1,
            initial_rx_window: 65_536,
            initiator_epoch: 12,
            src_ip: IpAddr::V4(Ipv4Addr::new(10, 144, 144, 1)),
            src_port: 40_001,
            dst_addr: L4MuxTargetAddr::Ipv4(Ipv4Addr::new(198, 51, 100, 42)),
            dst_port: 80,
        })
        .encode_to_bytes()
        .unwrap();
        rt.handle_tcp_packet(2, false, syn_blocked).await;
        let (_, _, _, rst) = wire_rx.recv().await.unwrap();
        assert_eq!(
            L4MuxTcpFrame::decode_slice(rst.payload()).unwrap(),
            L4MuxTcpFrame::Rst(L4MuxRst {
                stream_id: 1,
                from_responder: true,
                error_code: L4MuxErrorCode::DeniedPolicy,
            })
        );
        assert_eq!(host.tcp_connects.load(Ordering::Acquire), 0);

        // 2. Unblocked mapped IP 198.51.100.43 passes pre-NAT ACL and connects to 192.0.2.43.
        let syn_allowed = L4MuxTcpFrame::Syn(L4MuxSyn {
            stream_id: 2,
            initial_rx_window: 65_536,
            initiator_epoch: 12,
            src_ip: IpAddr::V4(Ipv4Addr::new(10, 144, 144, 1)),
            src_port: 40_002,
            dst_addr: L4MuxTargetAddr::Ipv4(Ipv4Addr::new(198, 51, 100, 43)),
            dst_port: 80,
        })
        .encode_to_bytes()
        .unwrap();
        rt.handle_tcp_packet(2, false, syn_allowed).await;
        let (_, _, _, ack) = wire_rx.recv().await.unwrap();
        assert!(matches!(
            L4MuxTcpFrame::decode_slice(ack.payload()).unwrap(),
            L4MuxTcpFrame::SynAck(_)
        ));
        assert_eq!(
            *host.last_tcp_dst.lock(),
            Some("192.0.2.43:80".parse().unwrap())
        );

        // 3. UDP filter offloads without blocking even while bind_udp is stalled, and drops cleanly on full.
        let filter = L4MuxPacketFilter::new(rt.clone());
        let udp_frame = L4MuxUdpFrame {
            assoc_id: 1,
            initiator_epoch: 12,
            is_reply: false,
            src_addr: "10.144.144.1:50000".parse().unwrap(),
            dst_addr: "198.51.100.43:53".parse().unwrap(),
            frag: None,
            payload: Bytes::from_static(b"q"),
        };
        for _ in 0..(L4_MUX_UDP_INGRESS_QUEUE_CAP + 5) {
            let mut pkt = udp_frame.encode_to_zc_packet().unwrap();
            pkt.fill_peer_manager_hdr(2, 1, crate::packet::PacketType::L4MuxUdp as u8);
            let res = time::timeout(
                Duration::from_millis(50),
                filter.try_process_packet_from_peer(pkt),
            )
            .await
            .expect("L4MuxUdp filter must never block PeerPacketRouter");
            assert!(matches!(res, PeerPacketFilterResult::Consumed));
            tokio::task::yield_now().await;
        }
        assert!(rt.metrics().udp_rx_drops >= 1);

        gate.notify_waiters();
        rt.stop().await;
    }

    #[tokio::test]
    async fn test_l4_mux_udp_fragmented_end_to_end_1900b_and_4096b() {
        struct RoutedUdpPeerPort {
            my_id: PeerId,
            local_v4: Ipv4Addr,
            local_v6: Option<Ipv6Addr>,
            dst_ip: IpAddr,
            dst_peer: PeerId,
            tx: mpsc::UnboundedSender<(PeerId, bool, bool, ZCPacket)>,
        }

        #[async_trait::async_trait]
        impl L4MuxTransport for RoutedUdpPeerPort {
            async fn send_l4_mux_packet(
                &self,
                dst_peer_id: PeerId,
                is_exit_node: bool,
                reliable: bool,
                packet: ZCPacket,
            ) -> anyhow::Result<()> {
                self.tx
                    .send((dst_peer_id, is_exit_node, reliable, packet))
                    .map_err(|_| anyhow::anyhow!("closed"))
            }

            fn try_send_l4_mux_packet(
                &self,
                dst_peer_id: PeerId,
                is_exit_node: bool,
                packet: ZCPacket,
            ) -> anyhow::Result<()> {
                self.tx
                    .send((dst_peer_id, is_exit_node, false, packet))
                    .map_err(|_| anyhow::anyhow!("closed"))
            }
        }

        #[async_trait::async_trait]
        impl L4MuxPeerPort for RoutedUdpPeerPort {
            fn my_peer_id(&self) -> Option<PeerId> {
                Some(self.my_id)
            }
            fn is_exit_node_enabled(&self) -> bool {
                false
            }
            fn local_ipv4(&self) -> Option<cidr::Ipv4Inet> {
                cidr::Ipv4Inet::new(self.local_v4, 24).ok()
            }
            fn local_ipv6(&self) -> Option<cidr::Ipv6Inet> {
                self.local_v6
                    .and_then(|v6| cidr::Ipv6Inet::new(v6, 64).ok())
            }
            fn is_local_virtual_ip(&self, ip: &IpAddr) -> bool {
                *ip == IpAddr::V4(self.local_v4)
                    || self.local_v6.is_some_and(|v6| *ip == IpAddr::V6(v6))
            }
            fn feature_flags(&self) -> Option<PeerFeatureFlag> {
                Some(PeerFeatureFlag {
                    l4_mux: true,
                    ..Default::default()
                })
            }
            fn peer_has_reliable_direct_conn(&self, _peer_id: PeerId) -> bool {
                true
            }
            async fn peer_supports_l4_mux(&self, peer_id: PeerId) -> bool {
                peer_id == self.dst_peer
            }
            fn peer_has_live_conns(&self, peer_id: PeerId) -> bool {
                peer_id == self.dst_peer
            }
            async fn get_msg_dst_peer(&self, addr: &IpAddr) -> (Vec<PeerId>, bool) {
                if *addr == self.dst_ip {
                    (vec![self.dst_peer], false)
                } else {
                    (Vec::new(), false)
                }
            }
            fn check_l4_mux_acl(
                &self,
                _is_in: bool,
                _protocol: Protocol,
                _src_ip: IpAddr,
                _dst_ip: IpAddr,
                _src_port: u16,
                _dst_port: u16,
                _src_peer_id: Option<PeerId>,
                _dst_peer_id: Option<PeerId>,
            ) -> bool {
                true
            }
            fn subscribe_peer_events(
                &self,
            ) -> Option<tokio::sync::broadcast::Receiver<PeerContextEvent>> {
                None
            }
        }

        let services = CoreRuntimeConfig::default();
        let cfg = CoreRuntimeConfigStore::new(services, Arc::new(PeerRuntimeSnapshot::default()));
        let host_a = Arc::new(RecordingHost::new());
        let host_b = Arc::new(RecordingHost::new());
        let (tx_a, mut rx_a) = mpsc::unbounded_channel();
        let (tx_b, _rx_b) = mpsc::unbounded_channel();

        let port_a: Arc<dyn L4MuxPeerPort> = Arc::new(RoutedUdpPeerPort {
            my_id: 1,
            local_v4: Ipv4Addr::new(10, 144, 144, 1),
            local_v6: Some("fd00::1".parse().unwrap()),
            dst_ip: IpAddr::V4(Ipv4Addr::new(10, 144, 144, 2)),
            dst_peer: 2,
            tx: tx_a,
        });
        let port_b: Arc<dyn L4MuxPeerPort> = Arc::new(RoutedUdpPeerPort {
            my_id: 2,
            local_v4: Ipv4Addr::new(10, 144, 144, 2),
            local_v6: Some("fd00::2".parse().unwrap()),
            dst_ip: IpAddr::V4(Ipv4Addr::new(10, 144, 144, 1)),
            dst_peer: 1,
            tx: tx_b,
        });

        let rt_a = L4MuxRuntime::new_with_parts(
            cfg.clone(),
            port_a,
            host_a,
            SocketContext::default(),
            Arc::new(ProxyCidrTable::default()),
            false,
            Arc::new(DenyPortPolicy(0)),
            None,
        );
        let rt_b = L4MuxRuntime::new_with_parts(
            cfg,
            port_b,
            host_b,
            SocketContext::default(),
            Arc::new(ProxyCidrTable::default()),
            false,
            Arc::new(DenyPortPolicy(0)),
            None,
        );

        let sock_a = rt_a.bind_udp_socket("10.144.144.1:38153".parse().unwrap());
        let sock_b = rt_b.bind_udp_socket("10.144.144.2:7000".parse().unwrap());

        for size in [1_900usize, 4_096usize] {
            let payload: Vec<u8> = (0..size).map(|i| (i % 253) as u8).collect();
            let sent = sock_a
                .try_send_to(&payload, "10.144.144.2:7000".parse().unwrap())
                .await
                .unwrap();
            assert_eq!(sent, Some(size));

            let mut wire_pkts = Vec::new();
            while let Ok((_, _, reliable, pkt)) = rx_a.try_recv() {
                assert!(!reliable);
                assert!(pkt.payload().len() <= 1_380);
                wire_pkts.push(pkt);
            }
            assert!(wire_pkts.len() >= 2);

            // Feed fragments in reverse order to rt_b.
            for pkt in wire_pkts.into_iter().rev() {
                rt_b.handle_udp_packet(1, false, pkt.payload_bytes().freeze())
                    .await;
            }
            let (recv_bytes, from_addr) = sock_b.recv().await.unwrap();
            assert_eq!(from_addr, "10.144.144.1:38153".parse().unwrap());
            assert_eq!(recv_bytes.as_ref(), payload.as_slice());

            // Also verify oversized reply fragmentation back to sock_a.
            let reply_pkts = L4MuxUdpFrame::encode_udp_fragments(
                sock_a.assoc_id(),
                rt_a.instance_epoch(),
                true,
                "10.144.144.2:7000".parse().unwrap(),
                "10.144.144.1:38153".parse().unwrap(),
                Bytes::from(payload.clone()),
                (size as u16).wrapping_add(1),
            )
            .unwrap();
            for pkt in reply_pkts.into_iter().rev() {
                rt_a.handle_udp_packet(2, false, pkt.payload_bytes().freeze())
                    .await;
            }
            let (reply_bytes, reply_from) = sock_a.recv().await.unwrap();
            assert_eq!(reply_from, "10.144.144.2:7000".parse().unwrap());
            assert_eq!(reply_bytes.as_ref(), payload.as_slice());
        }

        // Verify IPv6 try_send_udp uses local_ipv6() instead of ::.
        let (tx_v6_a, mut rx_v6_a) = mpsc::unbounded_channel();
        let (tx_v6_b, _rx_v6_b) = mpsc::unbounded_channel();
        let port_v6_a: Arc<dyn L4MuxPeerPort> = Arc::new(RoutedUdpPeerPort {
            my_id: 1,
            local_v4: Ipv4Addr::new(10, 144, 144, 1),
            local_v6: Some("fd00::1".parse().unwrap()),
            dst_ip: "fd00::2".parse().unwrap(),
            dst_peer: 2,
            tx: tx_v6_a,
        });
        let port_v6_b: Arc<dyn L4MuxPeerPort> = Arc::new(RoutedUdpPeerPort {
            my_id: 2,
            local_v4: Ipv4Addr::new(10, 144, 144, 2),
            local_v6: Some("fd00::2".parse().unwrap()),
            dst_ip: "fd00::1".parse().unwrap(),
            dst_peer: 1,
            tx: tx_v6_b,
        });
        let cfg_v6 = CoreRuntimeConfigStore::new(
            CoreRuntimeConfig::default(),
            Arc::new(PeerRuntimeSnapshot::default()),
        );
        let rt_v6_a = L4MuxRuntime::new_with_parts(
            cfg_v6.clone(),
            port_v6_a,
            Arc::new(RecordingHost::new()),
            SocketContext::default(),
            Arc::new(ProxyCidrTable::default()),
            false,
            Arc::new(DenyPortPolicy(0)),
            None,
        );
        let rt_v6_b = L4MuxRuntime::new_with_parts(
            cfg_v6,
            port_v6_b,
            Arc::new(RecordingHost::new()),
            SocketContext::default(),
            Arc::new(ProxyCidrTable::default()),
            false,
            Arc::new(DenyPortPolicy(0)),
            None,
        );
        let sock_v6_a = rt_v6_a.bind_udp_socket("[fd00::1]:49152".parse().unwrap());
        let sock_v6_b = rt_v6_b.bind_udp_socket("[fd00::2]:7001".parse().unwrap());
        assert_eq!(
            sock_v6_a
                .try_send_to(b"hello-v6", "[fd00::2]:7001".parse().unwrap())
                .await
                .unwrap(),
            Some(8)
        );
        let (_, _, _, pkt_v6) = rx_v6_a.try_recv().unwrap();
        rt_v6_b
            .handle_udp_packet(1, false, pkt_v6.payload_bytes().freeze())
            .await;
        let (recv_v6, from_v6) = sock_v6_b.recv().await.unwrap();
        assert_eq!(recv_v6.as_ref(), b"hello-v6");
        assert_eq!(from_v6, "[fd00::1]:49152".parse().unwrap());
    }

    #[tokio::test]
    async fn test_l4_mux_confirmed_peer_skips_fast_fallback_and_timeout_does_not_poison_backoff() {
        let (rt, _host, peer_port, mut wire_rx) = make_runtime(
            1,
            Ipv4Addr::new(10, 144, 144, 1),
            false,
            false,
            Arc::new(AclFilter::default()),
            0,
        );
        let src: SocketAddr = "10.144.144.1:50001".parse().unwrap();
        let dst: SocketAddr = "198.51.100.10:80".parse().unwrap();

        // 1. Unconfirmed peer with allow_fast_fallback=true times out at 1500ms WITHOUT poisoning backoff.
        let Err(unconfirmed_err) = rt.connect_tcp(2, false, src, dst, None, true).await else {
            panic!("unconfirmed peer must fall back after fast fallback budget");
        };
        assert!(matches!(
            unconfirmed_err,
            L4MuxConnectError::FallbackEligible {
                cache_backoff: false,
                ..
            }
        ));
        assert!(!rt.is_peer_in_fallback_backoff(2));

        // Drain Syn + Rst(NormalAbort).
        while wire_rx.try_recv().is_ok() {}

        // 2. Confirm peer 2 via valid inbound L4MuxTcp frame, then verify connect_tcp waits past 1500ms.
        let confirm_fin = L4MuxTcpFrame::Fin(L4MuxFin {
            stream_id: 9_999,
            from_responder: true,
        })
        .encode_to_bytes()
        .unwrap();
        rt.handle_tcp_packet(2, false, confirm_fin).await;
        assert!(rt.confirmed_peers.contains(&2));

        let rt_spawn = rt.clone();
        let mut connect_handle =
            tokio::spawn(async move { rt_spawn.connect_tcp(2, false, src, dst, None, true).await });
        let (_, _, _, syn_pkt) = wire_rx.recv().await.unwrap();
        let L4MuxTcpFrame::Syn(syn) = L4MuxTcpFrame::decode_slice(syn_pkt.payload()).unwrap()
        else {
            panic!("expected Syn");
        };

        // Must still be waiting at 1,650ms (> 1,500ms fast fallback budget).
        time::sleep(Duration::from_millis(1_650)).await;
        assert!(
            time::timeout(Duration::from_millis(20), &mut connect_handle)
                .await
                .is_err(),
            "confirmed peer must NOT truncate SynAck wait at 1,500ms"
        );

        let syn_ack = L4MuxTcpFrame::SynAck(L4MuxSynAck {
            stream_id: syn.stream_id,
            initial_rx_window: 65_536,
            initiator_epoch: syn.initiator_epoch,
        })
        .encode_to_bytes()
        .unwrap();
        rt.handle_tcp_packet(2, false, syn_ack).await;
        let stream = connect_handle
            .await
            .unwrap()
            .expect("SynAck must complete connect");
        drop(stream);

        // Drain Rst(NormalAbort) from stream drop.
        let _ = wire_rx.recv().await;

        // 3. StreamLimit does NOT poison backoff and keeps confirmation; L4MuxDisabled clears confirmation.
        let rt_spawn = rt.clone();
        let limit_handle =
            tokio::spawn(async move { rt_spawn.connect_tcp(2, false, src, dst, None, true).await });
        let (_, _, _, syn_pkt2) = wire_rx.recv().await.unwrap();
        let L4MuxTcpFrame::Syn(syn2) = L4MuxTcpFrame::decode_slice(syn_pkt2.payload()).unwrap()
        else {
            panic!("expected Syn");
        };
        let rst_limit = L4MuxTcpFrame::Rst(L4MuxRst {
            stream_id: syn2.stream_id,
            from_responder: true,
            error_code: L4MuxErrorCode::StreamLimit,
        })
        .encode_to_bytes()
        .unwrap();
        rt.handle_tcp_packet(2, false, rst_limit).await;
        let Err(limit_err) = limit_handle.await.unwrap() else {
            panic!("StreamLimit must return error");
        };
        assert!(matches!(
            limit_err,
            L4MuxConnectError::FallbackEligible {
                cache_backoff: false,
                ..
            }
        ));
        assert!(rt.confirmed_peers.contains(&2));

        let rt_spawn = rt.clone();
        let disabled_handle =
            tokio::spawn(async move { rt_spawn.connect_tcp(2, false, src, dst, None, true).await });
        let (_, _, _, syn_pkt3) = wire_rx.recv().await.unwrap();
        let L4MuxTcpFrame::Syn(syn3) = L4MuxTcpFrame::decode_slice(syn_pkt3.payload()).unwrap()
        else {
            panic!("expected Syn");
        };
        let rst_disabled = L4MuxTcpFrame::Rst(L4MuxRst {
            stream_id: syn3.stream_id,
            from_responder: true,
            error_code: L4MuxErrorCode::L4MuxDisabled,
        })
        .encode_to_bytes()
        .unwrap();
        rt.handle_tcp_packet(2, false, rst_disabled).await;
        let Err(disabled_err) = disabled_handle.await.unwrap() else {
            panic!("L4MuxDisabled must return error");
        };
        assert!(matches!(
            disabled_err,
            L4MuxConnectError::FallbackEligible {
                cache_backoff: true,
                ..
            }
        ));
        assert!(!rt.confirmed_peers.contains(&2));

        // 4. L4MuxUdp re-confirms peer, and reconcile_disconnected_peers clears when conns drop.
        let udp_pkt = L4MuxUdpFrame {
            assoc_id: 7,
            initiator_epoch: 1,
            is_reply: true,
            src_addr: "198.51.100.10:53".parse().unwrap(),
            dst_addr: "10.144.144.1:50001".parse().unwrap(),
            frag: None,
            payload: Bytes::from_static(b"ok"),
        }
        .encode_to_bytes()
        .unwrap();
        rt.handle_udp_packet(2, false, udp_pkt).await;
        assert!(rt.confirmed_peers.contains(&2));

        peer_port.live_peers.lock().clear();
        rt.reconcile_disconnected_peers();
        assert!(!rt.confirmed_peers.contains(&2));
    }
}
