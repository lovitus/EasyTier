//! Data-plane access built on top of the core gateway smoltcp stack.
//!
//! This module exposes TCP streams and UDP sockets (mainly for FFI callers that
//! send traffic through EasyTier without creating OS-level proxy listeners).
//!
//! Typical usage:
//!
//! ```ignore
//! let instance = CoreInstance::new(...);
//! instance.start().await?;
//!
//! let socket = instance.data_plane_udp_bind(local_port, timeout).await?;
//! socket.send_to(buf, peer_addr).await?;
//! ```

use std::{
    any::Any,
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use atomic_shim::AtomicU64;
use smoltcp::wire::{IpProtocol, Ipv4Packet, TcpPacket};
use tokio::{
    select,
    sync::{Mutex, mpsc},
    task::JoinSet,
};

use crate::{
    config::{PeerId, runtime::CoreRuntimeConfigStore},
    foundation::task::reap_joinset_background,
    gateway::{
        l4_mux::{
            L4MuxConnectError, L4MuxMetricsSnapshot, L4MuxPacketFilter, L4MuxRuntime,
            L4MuxRuntimeOptions, L4MuxTunSource, runtime::L4_MUX_FAST_FALLBACK_BUDGET,
        },
        proxy::{
            traits::TcpProxyStream,
            wrapped_transport::{WrappedTransportKind, WrappedTransportProxyModule},
        },
        smoltcp::{Net, UdpSocket},
    },
    packet::{PacketType, ZCPacket},
    peers::{
        PeerPacketFilter, PeerPacketFilterResult,
        peer_manager::{PeerManagerCore, PipelineRegistrationGuard},
    },
    socket::{
        SocketContext,
        tcp::{
            TcpBindOptions, TcpConnectOptions, TcpListenOptions, TcpSocketPurpose,
            VirtualTcpListener, VirtualTcpListenerFactory, VirtualTcpSocket,
            VirtualTcpSocketFactory,
        },
        udp::VirtualUdpSocketFactory,
    },
};

mod deadline;
mod error;
mod flow;
mod operation;
mod packet;
mod resource;
mod route;
mod session;
mod stack;
mod tcp;
#[cfg(test)]
mod tests;
mod udp;
mod udp_fragments;

use udp_fragments::UdpFragments;

use self::{
    deadline::{DataPlaneDeadline, DataPlaneIoDeadline},
    error::DataPlaneResult,
    flow::{FlowKey, FlowKind, FlowLease, FlowTable},
    packet::{PeerPacketRoute, tcp_flags},
    resource::{DataPlaneConsumers, DataPlaneIoGuard, DataPlaneLease},
    route::{
        DataPlaneRoutePolicy, DataPlaneTcpRoute, DataPlaneTcpRouteInput,
        DataPlaneTransportPreference,
    },
    stack::SmoltcpPlane,
};

pub(crate) use self::resource::DataPlaneConsumerLease;
use self::tcp::DataPlaneTcpStreamRoute;
pub use self::{
    error::{DataPlaneError, DataPlaneErrorKind},
    operation::{
        DataPlaneCompletionDescriptor, DataPlaneCompletionStatus, DataPlaneOperationId,
        DataPlaneOperationKind, DataPlaneOperationOutcome, DataPlaneOperationResult,
        DataPlaneResourceId,
    },
    session::{DataPlaneSession, DataPlaneSessionLimits},
    tcp::{DataPlaneTcpListener, DataPlaneTcpStream},
    udp::DataPlaneUdpSocket,
};

#[derive(Clone, Copy, Debug)]
pub(crate) struct DataPlaneTcpConnectOptions {
    policy: DataPlaneRoutePolicy,
    transport: DataPlaneTransportPreference,
    purpose: TcpSocketPurpose,
    source_hint: Option<SocketAddr>,
    deadline: DataPlaneDeadline,
}

impl DataPlaneTcpConnectOptions {
    fn public(timeout: Duration) -> Self {
        Self::public_with_timeout(Some(timeout))
    }

    fn public_with_timeout(timeout: Option<Duration>) -> Self {
        Self::public_with_deadline(DataPlaneDeadline::from_optional_timeout(timeout))
    }

    fn public_with_deadline(deadline: DataPlaneDeadline) -> Self {
        Self {
            policy: DataPlaneRoutePolicy::OverlayOnly,
            transport: DataPlaneTransportPreference::SmoltcpOnly,
            purpose: TcpSocketPurpose::DataPlane,
            source_hint: None,
            deadline,
        }
    }

    pub(crate) fn gateway(
        timeout: Duration,
        purpose: TcpSocketPurpose,
        source_hint: SocketAddr,
    ) -> Self {
        Self {
            policy: DataPlaneRoutePolicy::OverlayOrDirect,
            transport: DataPlaneTransportPreference::PreferKcp,
            purpose,
            source_hint: Some(source_hint),
            deadline: DataPlaneDeadline::from_timeout(timeout),
        }
    }
}

pub(super) struct DataPlaneUdpIo(UdpSocket);

impl DataPlaneUdpIo {
    pub async fn send_to(&self, buf: &[u8], addr: SocketAddr) -> Result<usize, std::io::Error> {
        self.0.send_to(buf, addr).await
    }

    pub async fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr), std::io::Error> {
        self.0.recv_from(buf).await
    }

    pub async fn recv_from_limited(
        &self,
        max_len: usize,
    ) -> Result<(Vec<u8>, SocketAddr, bool), std::io::Error> {
        self.0.recv_from_limited(max_len).await
    }
}

pub(super) enum FlowData {
    Tcp {
        _reservation: Arc<dyn Any + Send + Sync>,
    },
    // a data-plane routing entry that owns no resource. the entry_type in the
    // key distinguishes a listen route from an actively outbound route.
    DataPlaneRoute,
    Udp,
}

const TCP_ENTRY: FlowKind = FlowKind::Tcp;
const TCP_LISTEN_ENTRY: FlowKind = FlowKind::TcpListen;

#[allow(dead_code)]
pub(super) const DATAPLANE_PACKET_CHANNEL_CAP: usize =
    crate::gateway::smoltcp::DATAPLANE_CHANNEL_CAP;
const DATAPLANE_OVERFLOW_DATA_CAP: usize = 256;
const DATAPLANE_OVERFLOW_SYNTHETIC_FIN_CAP: usize = 1_024;
const DATAPLANE_OVERFLOW_SYNTHETIC_RST_CAP: usize = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DataPlaneOverflowClass {
    Ordinary,
    LocalSyntheticFin,
    LocalSyntheticRst,
}

struct QueuedDataPlanePacket {
    packet: ZCPacket,
    class: DataPlaneOverflowClass,
}

struct DataPlaneIngressOverflowBuf {
    queue: VecDeque<QueuedDataPlanePacket>,
    ordinary_count: usize,
    fin_count: usize,
    rst_count: usize,
    open: bool,
}

pub(super) struct DataPlaneIngressOverflow {
    buf: Arc<parking_lot::Mutex<DataPlaneIngressOverflowBuf>>,
    in_flight: Arc<AtomicUsize>,
    notify: Arc<tokio::sync::Notify>,
    drainer_started: AtomicBool,
    drainer: parking_lot::Mutex<Option<tokio_util::task::AbortOnDropHandle<()>>>,
}

impl DataPlaneIngressOverflow {
    pub(super) fn new() -> Self {
        Self {
            buf: Arc::new(parking_lot::Mutex::new(DataPlaneIngressOverflowBuf {
                queue: VecDeque::new(),
                ordinary_count: 0,
                fin_count: 0,
                rst_count: 0,
                open: true,
            })),
            in_flight: Arc::new(AtomicUsize::new(0)),
            notify: Arc::new(tokio::sync::Notify::new()),
            drainer_started: AtomicBool::new(false),
            drainer: parking_lot::Mutex::new(None),
        }
    }

    fn ensure_drainer(
        &self,
        sender: &mpsc::Sender<ZCPacket>,
        dropped_counter: &Arc<AtomicU64>,
    ) -> bool {
        if self.drainer_started.load(Ordering::Acquire) {
            return self.buf.lock().open;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let mut slot = self.drainer.lock();
        if self.drainer_started.load(Ordering::Acquire) {
            return self.buf.lock().open;
        }
        if !self.buf.lock().open {
            return false;
        }
        let sender = sender.clone();
        let dropped_counter = dropped_counter.clone();
        let buf = self.buf.clone();
        let in_flight = self.in_flight.clone();
        let notify = self.notify.clone();
        let task = tokio_util::task::AbortOnDropHandle::new(handle.spawn(async move {
            loop {
                let notified = notify.notified();
                let next = {
                    let mut g = buf.lock();
                    if let Some(item) = g.queue.pop_front() {
                        match item.class {
                            DataPlaneOverflowClass::Ordinary => {
                                g.ordinary_count = g.ordinary_count.saturating_sub(1);
                            }
                            DataPlaneOverflowClass::LocalSyntheticFin => {
                                g.fin_count = g.fin_count.saturating_sub(1);
                            }
                            DataPlaneOverflowClass::LocalSyntheticRst => {
                                g.rst_count = g.rst_count.saturating_sub(1);
                            }
                        }
                        Some(item.packet)
                    } else if !g.open {
                        break;
                    } else {
                        None
                    }
                };
                if let Some(packet) = next {
                    if sender.send(packet).await.is_err() {
                        dropped_counter.fetch_add(1, Ordering::Relaxed);
                    }
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                } else {
                    notified.await;
                }
            }
        }));
        slot.replace(task);
        self.drainer_started.store(true, Ordering::Release);
        true
    }

    fn enqueue(
        &self,
        sender: &mpsc::Sender<ZCPacket>,
        dropped_counter: &Arc<AtomicU64>,
        packet: ZCPacket,
        class: DataPlaneOverflowClass,
    ) -> bool {
        if !self.ensure_drainer(sender, dropped_counter) {
            return false;
        }
        let admitted = {
            let mut g = self.buf.lock();
            if !g.open {
                false
            } else {
                match class {
                    DataPlaneOverflowClass::LocalSyntheticRst => {
                        if g.rst_count < DATAPLANE_OVERFLOW_SYNTHETIC_RST_CAP {
                            g.rst_count += 1;
                            g.queue.push_back(QueuedDataPlanePacket { packet, class });
                            self.in_flight.fetch_add(1, Ordering::AcqRel);
                            true
                        } else {
                            false
                        }
                    }
                    DataPlaneOverflowClass::LocalSyntheticFin => {
                        if g.fin_count < DATAPLANE_OVERFLOW_SYNTHETIC_FIN_CAP {
                            g.fin_count += 1;
                            g.queue.push_back(QueuedDataPlanePacket { packet, class });
                            self.in_flight.fetch_add(1, Ordering::AcqRel);
                            true
                        } else {
                            false
                        }
                    }
                    DataPlaneOverflowClass::Ordinary => {
                        if g.ordinary_count < DATAPLANE_OVERFLOW_DATA_CAP {
                            g.ordinary_count += 1;
                            g.queue.push_back(QueuedDataPlanePacket { packet, class });
                            self.in_flight.fetch_add(1, Ordering::AcqRel);
                            true
                        } else {
                            false
                        }
                    }
                }
            }
        };
        if admitted {
            self.notify.notify_one();
        }
        admitted
    }

    fn stop(&self) {
        {
            let mut g = self.buf.lock();
            g.open = false;
            g.queue.clear();
            g.ordinary_count = 0;
            g.fin_count = 0;
            g.rst_count = 0;
        }
        self.in_flight.store(0, Ordering::Release);
        self.notify.notify_waiters();
        self.drainer.lock().take();
        self.drainer_started.store(false, Ordering::Release);
    }

    fn reopen(&self) {
        self.buf.lock().open = true;
    }
}

impl Drop for DataPlaneIngressOverflow {
    fn drop(&mut self) {
        self.stop();
    }
}

type FlowSet = Arc<FlowTable<FlowData>>;
pub(super) enum DataPlaneTcpIo {
    Smoltcp(crate::gateway::smoltcp::TcpStream),
    External(Box<dyn TcpProxyStream>),
}

impl DataPlaneTcpIo {
    fn as_mut(&mut self) -> &mut dyn TcpProxyStream {
        match self {
            Self::Smoltcp(stream) => stream,
            Self::External(stream) => &mut **stream,
        }
    }
}

pub(crate) struct DataPlaneRuntime<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    operation: Mutex<()>,
    pub(super) runtime_started: AtomicBool,
    runtime_guard: DataPlaneIoGuard,
    runtime_config: CoreRuntimeConfigStore,
    pub(super) peer_manager: Weak<PeerManagerCore>,
    pub(super) transport_proxy: Option<Weak<WrappedTransportProxyModule>>,
    pub(super) host: Arc<H>,
    pub(super) socket_context: SocketContext,

    pub(super) runtime_tasks: Arc<std::sync::Mutex<JoinSet<()>>>,
    packet_sender: mpsc::Sender<ZCPacket>,
    packet_recv: Arc<Mutex<mpsc::Receiver<ZCPacket>>>,
    ingress_overflow: DataPlaneIngressOverflow,
    ingress_dropped_packets: Arc<AtomicU64>,
    ingress_backpressure_events: AtomicU64,

    net: Arc<Mutex<Option<SmoltcpPlane>>>,
    pub(super) entries: FlowSet,
    udp_fragments: Arc<std::sync::Mutex<UdpFragments>>,
    pub(super) l4_mux: Arc<L4MuxRuntime<H>>,
    l4_mux_pipeline_guard: Mutex<Option<PipelineRegistrationGuard>>,
    l4_mux_tun_source: Mutex<Option<Arc<L4MuxTunSource<H>>>>,

    data_plane_consumers: Arc<DataPlaneConsumers>,
    // Tracks whether the smoltcp `net` is ready for data-plane callers.
    data_plane_net_ready: tokio::sync::watch::Sender<bool>,
    pipeline_guard: Mutex<Option<PipelineRegistrationGuard>>,
}

#[async_trait::async_trait]
impl<H> PeerPacketFilter for DataPlaneRuntime<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    async fn try_process_packet_from_peer(&self, packet: ZCPacket) -> PeerPacketFilterResult {
        if self.entries.is_idle() && !packet::is_udp_fragment(&packet) {
            if tracing::enabled!(tracing::Level::TRACE)
                && let Some(hdr) = packet.peer_manager_header()
                && matches!(
                    hdr.packet_type,
                    x if x == PacketType::Data as u8
                        || x == PacketType::DataWithKcpSrcModified as u8
                        || x == PacketType::DataWithQuicSrcModified as u8
                        || x == PacketType::DataWithL4MuxSrcModified as u8
                )
            {
                if let Ok(ipv4) = Ipv4Packet::new_checked(packet.payload()) {
                    let (tcp_src_port, tcp_dst_port, tcp_flags) =
                        if ipv4.next_header() == IpProtocol::Tcp {
                            TcpPacket::new_checked(ipv4.payload())
                                .ok()
                                .map(|tcp| {
                                    (
                                        Some(tcp.src_port()),
                                        Some(tcp.dst_port()),
                                        Some(tcp_flags(&tcp)),
                                    )
                                })
                                .unwrap_or((None, None, None))
                        } else {
                            (None, None, None)
                        };
                    tracing::trace!(
                        packet_type = hdr.packet_type,
                        from_peer_id = hdr.from_peer_id.get(),
                        to_peer_id = hdr.to_peer_id.get(),
                        ipv4_src = %ipv4.src_addr(),
                        ipv4_dst = %ipv4.dst_addr(),
                        next_protocol = ?ipv4.next_header(),
                        ?tcp_src_port,
                        ?tcp_dst_port,
                        ?tcp_flags,
                        entry_count = 0,
                        "data plane fast gate passed packet from peer"
                    );
                } else {
                    tracing::trace!(
                        packet_type = hdr.packet_type,
                        from_peer_id = hdr.from_peer_id.get(),
                        to_peer_id = hdr.to_peer_id.get(),
                        entry_count = 0,
                        "data plane fast gate passed non-ipv4 packet from peer"
                    );
                }
            }
            return PeerPacketFilterResult::Pass(packet);
        }
        let route = self.entries.route_peer_packet(&packet, true);
        let (entry_key, tcp_flags) = match route {
            PeerPacketRoute::Pass => return PeerPacketFilterResult::Pass(packet),
            PeerPacketRoute::Unmatched { entry, tcp_flags } => {
                tracing::trace!(
                    entry_key = ?entry,
                    ?tcp_flags,
                    ipv4_src = %entry.dst.ip(),
                    ipv4_dst = %entry.src.ip(),
                    entry_count = self.entries.count(),
                    "data plane has no flow for packet from peer"
                );
                return PeerPacketFilterResult::Pass(packet);
            }
            PeerPacketRoute::Deliver { entry, tcp_flags } => (entry, tcp_flags),
            PeerPacketRoute::FragmentedUdp { destination } => {
                let local_ip = Self::runtime_ipv4(&self.runtime_config).map(|ip| ip.address());
                if Some(destination) != local_ip {
                    return PeerPacketFilterResult::Pass(packet);
                }
                return self.udp_fragments.lock().unwrap().process(
                    packet,
                    local_ip,
                    &self.entries,
                    &self.packet_sender,
                );
            }
        };

        tracing::trace!(
            ?entry_key,
            ?tcp_flags,
            ipv4_src = %entry_key.dst.ip(),
            ipv4_dst = %entry_key.src.ip(),
            entry_count = self.entries.count(),
            "data plane found entry for packet from peer"
        );

        let overflow_class = match crate::packet::ip::classify_local_synthetic_tcp_teardown(&packet)
        {
            Some(crate::packet::ip::LocalSyntheticTeardownKind::Rst) => {
                DataPlaneOverflowClass::LocalSyntheticRst
            }
            Some(crate::packet::ip::LocalSyntheticTeardownKind::Fin) => {
                DataPlaneOverflowClass::LocalSyntheticFin
            }
            None => DataPlaneOverflowClass::Ordinary,
        };
        if self.ingress_overflow.in_flight.load(Ordering::Acquire) > 0 {
            if !self.ingress_overflow.enqueue(
                &self.packet_sender,
                &self.ingress_dropped_packets,
                packet,
                overflow_class,
            ) {
                self.ingress_backpressure_events
                    .fetch_add(1, Ordering::Relaxed);
                self.ingress_dropped_packets.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            match self.packet_sender.try_send(packet) {
                Ok(()) => tracing::trace!(
                    ?entry_key,
                    ?tcp_flags,
                    entry_count = self.entries.count(),
                    "data plane delivered packet from peer to smoltcp"
                ),
                Err(mpsc::error::TrySendError::Full(packet)) => {
                    if overflow_class != DataPlaneOverflowClass::Ordinary {
                        if !self.ingress_overflow.enqueue(
                            &self.packet_sender,
                            &self.ingress_dropped_packets,
                            packet,
                            overflow_class,
                        ) {
                            self.ingress_backpressure_events
                                .fetch_add(1, Ordering::Relaxed);
                            self.ingress_dropped_packets.fetch_add(1, Ordering::Relaxed);
                        }
                    } else {
                        self.ingress_backpressure_events
                            .fetch_add(1, Ordering::Relaxed);
                        let dropped =
                            self.ingress_dropped_packets.fetch_add(1, Ordering::Relaxed) + 1;
                        if dropped == 1 || dropped.is_power_of_two() {
                            tracing::debug!(
                                ?entry_key,
                                ?tcp_flags,
                                dropped,
                                entry_count = self.entries.count(),
                                "data plane ingress channel full; dropped packet from peer"
                            );
                        }
                    }
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.ingress_dropped_packets.fetch_add(1, Ordering::Relaxed);
                    tracing::trace!(
                        ?entry_key,
                        ?tcp_flags,
                        entry_count = self.entries.count(),
                        "data plane failed to deliver packet from peer to smoltcp: channel closed"
                    );
                }
            }
        }

        PeerPacketFilterResult::Consumed
    }
}

impl<H> DataPlaneRuntime<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(
        runtime_config: CoreRuntimeConfigStore,
        peer_manager: Arc<PeerManagerCore>,
        transport_proxy: Option<&Arc<WrappedTransportProxyModule>>,
        host: Arc<H>,
        socket_context: SocketContext,
    ) -> Arc<Self> {
        Self::new_with_l4_mux_options(
            runtime_config,
            peer_manager,
            transport_proxy,
            host,
            socket_context,
            L4MuxRuntimeOptions::default(),
        )
    }

    pub(crate) fn new_with_l4_mux_options(
        runtime_config: CoreRuntimeConfigStore,
        peer_manager: Arc<PeerManagerCore>,
        transport_proxy: Option<&Arc<WrappedTransportProxyModule>>,
        host: Arc<H>,
        socket_context: SocketContext,
        l4_mux_options: L4MuxRuntimeOptions,
    ) -> Arc<Self> {
        let (packet_sender, packet_recv) = mpsc::channel(DATAPLANE_PACKET_CHANNEL_CAP);
        let l4_mux = L4MuxRuntime::new_with_options(
            runtime_config.clone(),
            peer_manager.clone(),
            host.clone(),
            socket_context.clone(),
            l4_mux_options,
        );
        Arc::new(Self {
            operation: Mutex::new(()),
            runtime_started: AtomicBool::new(false),
            runtime_guard: DataPlaneIoGuard::new(),
            runtime_config,
            peer_manager: Arc::downgrade(&peer_manager),
            transport_proxy: transport_proxy.map(Arc::downgrade),
            host,
            socket_context,

            runtime_tasks: Arc::new(std::sync::Mutex::new(JoinSet::new())),
            packet_recv: Arc::new(Mutex::new(packet_recv)),
            packet_sender,
            ingress_overflow: DataPlaneIngressOverflow::new(),
            ingress_dropped_packets: Arc::new(AtomicU64::new(0)),
            ingress_backpressure_events: AtomicU64::new(0),

            net: Arc::new(Mutex::new(None)),
            entries: Arc::new(FlowTable::default()),
            udp_fragments: Arc::new(std::sync::Mutex::new(UdpFragments::default())),
            l4_mux,
            l4_mux_pipeline_guard: Mutex::new(None),
            l4_mux_tun_source: Mutex::new(None),

            data_plane_consumers: Arc::new(DataPlaneConsumers::new()),
            data_plane_net_ready: tokio::sync::watch::channel(false).0,
            pipeline_guard: Mutex::new(None),
        })
    }

    pub fn ingress_dropped_packets(&self) -> u64 {
        self.ingress_dropped_packets.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn ingress_backpressure_events(&self) -> u64 {
        self.ingress_backpressure_events.load(Ordering::Relaxed)
    }

    pub fn l4_mux_metrics(&self) -> L4MuxMetricsSnapshot {
        self.l4_mux.metrics()
    }

    pub async fn l4_mux_tun_proxy_active_and_aborted_flows(&self) -> (usize, u64) {
        let Some(source) = self.l4_mux_tun_source.lock().await.clone() else {
            return (0, 0);
        };
        source.active_connected_and_aborted_flows()
    }

    fn runtime_ipv4(runtime_config: &CoreRuntimeConfigStore) -> Option<cidr::Ipv4Inet> {
        let prefix = runtime_config
            .snapshot()
            .peer
            .runtime
            .core
            .routes
            .ipv4
            .clone()?;
        let IpAddr::V4(address) = prefix.address else {
            return None;
        };
        cidr::Ipv4Inet::new(address, prefix.prefix_len).ok()
    }

    fn runtime_ipv6(runtime_config: &CoreRuntimeConfigStore) -> Option<cidr::Ipv6Inet> {
        let prefix = runtime_config
            .snapshot()
            .peer
            .runtime
            .core
            .routes
            .ipv6
            .clone()?;
        let IpAddr::V6(address) = prefix.address else {
            return None;
        };
        cidr::Ipv6Inet::new(address, prefix.prefix_len).ok()
    }

    pub(crate) fn is_local_virtual_ip(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => {
                Self::runtime_ipv4(&self.runtime_config).is_some_and(|inet| inet.address() == v4)
            }
            IpAddr::V6(v6) => {
                Self::runtime_ipv6(&self.runtime_config).is_some_and(|inet| inet.address() == v6)
            }
        }
    }

    pub(crate) async fn has_overlay_udp_route(&self, dst_ip: IpAddr) -> bool {
        if self.runtime_guard.is_closed() {
            return false;
        }
        if self.is_local_virtual_ip(dst_ip) {
            return true;
        }
        let Some(peer_manager) = self.peer_manager.upgrade() else {
            return false;
        };
        !peer_manager.get_msg_dst_peer(&dst_ip).await.0.is_empty()
    }

    async fn run_net_update_task(self: &Arc<Self>) {
        let net = self.net.clone();
        let runtime_config = self.runtime_config.clone();
        let peer_manager = self.peer_manager.clone();
        let packet_recv = self.packet_recv.clone();
        let entries = self.entries.clone();
        let udp_fragments = self.udp_fragments.clone();
        let data_plane_consumers = self.data_plane_consumers.clone();
        let data_plane_net_ready = self.data_plane_net_ready.clone();
        self.runtime_tasks.lock().unwrap().spawn(async move {
            let mut prev_ipv4 = None;
            let mut fragment_gc = tokio::time::interval(Duration::from_secs(1));
            let mut peer_changes = runtime_config.subscribe_peer_runtime_changes();
            loop {
                // Run housekeeping regardless of which select branch woke us.
                let cur_ipv4 = Self::runtime_ipv4(&runtime_config);
                {
                    let mut fragments = udp_fragments.lock().unwrap();
                    fragments.set_local_ip(cur_ipv4.map(|ip| ip.address()));
                    fragments.remove_expired();
                }
                let data_plane_active = data_plane_consumers.has_consumers();

                if !data_plane_active {
                    let old_net = {
                        let mut net_guard = net.lock().await;
                        // New leases and the zero-consumer teardown decision
                        // are serialized while this net slot is held. A bind
                        // can retain this generation or wait for its
                        // replacement, but cannot receive a stale generation.
                        if data_plane_consumers.has_consumers() {
                            continue;
                        }
                        net_guard.take()
                    };
                    if let Some(old_net) = &old_net {
                        old_net.close(DataPlaneErrorKind::HandleClosed);
                    }
                    let had_net = old_net.is_some();
                    prev_ipv4 = None;
                    let cleared = entries.clear();
                    tracing::trace!(
                        had_net,
                        data_plane_active,
                        removed_entries = cleared.removed,
                        entry_count = cleared.count.current,
                        entries_len = entries.len(),
                        "data plane waiting for consumers"
                    );
                    let _ = data_plane_net_ready.send_replace(false);
                    select! {
                        _ = peer_changes.changed() => {}
                        _ = fragment_gc.tick() => {}
                        _ = data_plane_consumers.changed() => {}
                    }
                    continue;
                }

                if prev_ipv4 != cur_ipv4 {
                    let old_ipv4 = prev_ipv4;
                    prev_ipv4 = cur_ipv4;

                    tracing::trace!(
                        ?old_ipv4,
                        ?cur_ipv4,
                        old_entry_count = entries.count(),
                        old_entries_len = entries.len(),
                        "data plane resetting flows for ipv4 change"
                    );
                    let _ = data_plane_net_ready.send_replace(false);
                    let old_net = net.lock().await.take();
                    if let Some(old_net) = old_net {
                        old_net.close(DataPlaneErrorKind::NetworkChanged);
                    }
                    let cleared = entries.clear();
                    tracing::trace!(
                        ?old_ipv4,
                        ?cur_ipv4,
                        removed_entries = cleared.removed,
                        new_entry_count = cleared.count.current,
                        new_entries_len = entries.len(),
                        "data plane reset flows complete"
                    );

                    if let Some(cur_ipv4) = cur_ipv4 {
                        net.lock().await.replace(SmoltcpPlane::new_with_low_memory(
                            cur_ipv4,
                            peer_manager.clone(),
                            packet_recv.clone(),
                            runtime_config.low_memory_smoltcp(),
                        ));
                        tracing::trace!(
                            ?cur_ipv4,
                            entry_count = entries.count(),
                            entries_len = entries.len(),
                            "data plane installed smoltcp net"
                        );
                        // Wake any data-plane callers waiting in
                        // `wait_data_plane_net` for the smoltcp net to appear.
                        let _ = data_plane_net_ready.send_replace(true);
                    } else {
                        tracing::trace!(
                            entry_count = entries.count(),
                            entries_len = entries.len(),
                            "data plane removed smoltcp net"
                        );
                    }
                }

                select! {
                    _ = peer_changes.changed() => {}
                    _ = fragment_gc.tick() => {}
                    _ = data_plane_consumers.changed() => {}
                }
            }
        });
    }

    async fn start_runtime_inner(self: &Arc<Self>) -> anyhow::Result<()> {
        let Some(peer_manager) = self.peer_manager.upgrade() else {
            return Err(anyhow::anyhow!("peer manager is gone"));
        };
        self.ingress_overflow.reopen();
        self.l4_mux.start().await;
        let l4_mux_guard = peer_manager
            .add_managed_packet_process_pipeline(Box::new(L4MuxPacketFilter::new(
                self.l4_mux.clone(),
            )))
            .await;
        self.l4_mux_pipeline_guard
            .lock()
            .await
            .replace(l4_mux_guard);
        if !self.runtime_config.snapshot().services.proxy.no_tun && self.l4_mux.is_enabled() {
            let tun_source = L4MuxTunSource::new(
                peer_manager.clone(),
                self.runtime_config.clone(),
                self.l4_mux.clone(),
                self.host.clone(),
                self.socket_context.clone(),
            );
            match tun_source.start().await {
                Ok(()) => {
                    self.l4_mux_tun_source.lock().await.replace(tun_source);
                }
                Err(err) => {
                    tracing::debug!(
                        ?err,
                        "L4Mux transparent TUN source unavailable on this host; retaining L3 datapath"
                    );
                }
            }
        }
        let guard = peer_manager
            .add_managed_packet_process_pipeline(Box::new(self.clone()))
            .await;
        self.pipeline_guard.lock().await.replace(guard);

        self.runtime_tasks
            .lock()
            .unwrap()
            .spawn(reap_joinset_background(
                Arc::downgrade(&self.runtime_tasks),
                "data plane runtime",
            ));
        self.run_net_update_task().await;

        tracing::trace!("data plane peer packet pipeline registered");
        Ok(())
    }

    pub(crate) async fn start_runtime(self: &Arc<Self>) -> anyhow::Result<()> {
        let _operation = self.operation.lock().await;
        if self.runtime_started.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Err(error) = self.start_runtime_inner().await {
            self.stop_runtime_inner().await;
            return Err(error);
        }
        self.runtime_started.store(true, Ordering::Release);
        Ok(())
    }

    async fn shutdown_tasks(tasks: &Arc<std::sync::Mutex<JoinSet<()>>>) {
        let mut tasks = {
            let mut guard = tasks.lock().unwrap();
            std::mem::replace(&mut *guard, JoinSet::new())
        };
        tasks.shutdown().await;
    }

    async fn stop_runtime_inner(&self) {
        self.runtime_started.store(false, Ordering::Release);
        self.runtime_guard
            .close(DataPlaneErrorKind::InstanceStopped);
        if let Some(tun_source) = self.l4_mux_tun_source.lock().await.take() {
            tun_source.stop().await;
        }
        if let Some(guard) = self.l4_mux_pipeline_guard.lock().await.take() {
            guard.close();
        }
        if let Some(guard) = self.pipeline_guard.lock().await.take() {
            guard.close();
        }
        if let Some(net) = self.net.lock().await.take() {
            net.close(DataPlaneErrorKind::InstanceStopped);
        }
        self.ingress_overflow.stop();
        self.l4_mux.stop().await;
        let _ = self.data_plane_net_ready.send_replace(false);
        self.entries.clear();
        Self::shutdown_tasks(&self.runtime_tasks).await;
        *self.udp_fragments.lock().unwrap() = UdpFragments::default();
    }

    pub(crate) async fn stop_runtime(&self) {
        let _operation = self.operation.lock().await;
        self.stop_runtime_inner().await;
    }
}

impl<H> DataPlaneRuntime<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    async fn tcp_route_input(
        &self,
        dst_addr: SocketAddr,
        options: DataPlaneTcpConnectOptions,
    ) -> DataPlaneResult<(DataPlaneTcpRouteInput, bool)> {
        self.runtime_guard.ensure_open()?;
        let local_virtual_destination = self.is_local_virtual_ip(dst_addr.ip());
        let local_endpoint = dst_addr.is_ipv4()
            && local_virtual_destination
            && self.entries.contains_key(&FlowKey {
                src: dst_addr,
                dst: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                kind: TCP_LISTEN_ENTRY,
            });

        let peer_manager = self.peer_manager.upgrade().ok_or_else(|| {
            DataPlaneError::new(
                DataPlaneErrorKind::InstanceStopped,
                "peer manager is no longer available",
            )
        })?;
        let (dst_peers, is_exit_node) = if local_virtual_destination {
            (Vec::new(), false)
        } else {
            options
                .deadline
                .run(async {
                    Ok::<_, DataPlaneError>(peer_manager.get_msg_dst_peer(&dst_addr.ip()).await)
                })
                .await?
        };
        let overlay_destination = local_virtual_destination || !dst_peers.is_empty();

        let prefer_wrapped = options.transport == DataPlaneTransportPreference::PreferKcp;
        let transport_proxy = self.transport_proxy.as_ref().and_then(Weak::upgrade);
        let kcp_ready = if prefer_wrapped && overlay_destination && dst_addr.is_ipv4() {
            match &transport_proxy {
                Some(proxy) => {
                    options
                        .deadline
                        .run(async {
                            Ok::<_, DataPlaneError>(
                                proxy.source_connect_ready(WrappedTransportKind::Kcp).await,
                            )
                        })
                        .await?
                }
                None => false,
            }
        } else {
            false
        };
        let kcp_allowed = if prefer_wrapped && kcp_ready {
            options
                .deadline
                .run(async {
                    Ok::<_, DataPlaneError>(
                        peer_manager.check_allow_kcp_to_dst(&dst_addr.ip()).await,
                    )
                })
                .await?
        } else {
            false
        };
        let quic_ready = if prefer_wrapped
            && overlay_destination
            && dst_addr.is_ipv4()
            && !(kcp_ready && kcp_allowed)
        {
            match &transport_proxy {
                Some(proxy) => {
                    options
                        .deadline
                        .run(async {
                            Ok::<_, DataPlaneError>(
                                proxy.source_connect_ready(WrappedTransportKind::Quic).await,
                            )
                        })
                        .await?
                }
                None => false,
            }
        } else {
            false
        };
        let quic_allowed = if prefer_wrapped && quic_ready {
            options
                .deadline
                .run(async {
                    Ok::<_, DataPlaneError>(
                        peer_manager.check_allow_quic_to_dst(&dst_addr.ip()).await,
                    )
                })
                .await?
        } else {
            false
        };

        let l4_mux_target_peer = if prefer_wrapped
            && !local_endpoint
            && !local_virtual_destination
            && dst_peers.len() == 1
            && !(kcp_ready && kcp_allowed)
            && !(quic_ready && quic_allowed)
            && self.l4_mux.can_use_l4_mux_tcp(dst_peers[0]).await
        {
            Some(dst_peers[0])
        } else {
            None
        };

        Ok((
            DataPlaneTcpRouteInput {
                policy: options.policy,
                transport: options.transport,
                local_endpoint,
                local_virtual_destination,
                overlay_destination,
                smoltcp_ready: self.net.lock().await.is_some(),
                l4_mux_target_peer,
                kcp_ready,
                kcp_allowed,
                quic_ready,
                quic_allowed,
            },
            is_exit_node,
        ))
    }

    async fn connect_smoltcp_tcp(
        &self,
        dst_addr: SocketAddr,
        deadline: DataPlaneDeadline,
        data_plane_ref: DataPlaneLease,
    ) -> DataPlaneResult<DataPlaneTcpStream> {
        let (ipv4_addr, smoltcp_net, generation) = self.wait_data_plane_net(deadline).await?;
        let listen_options = TcpListenOptions::port_lease("0.0.0.0:0".parse().unwrap());
        let reservation = generation
            .while_open(
                deadline.run(
                    self.host.bind_tcp(
                        listen_options.clone().with_bind(
                            listen_options
                                .bind
                                .with_context(self.socket_context.clone()),
                        ),
                    ),
                ),
            )
            .await?;
        let local_port = reservation
            .local_addr()
            .map_err(DataPlaneError::from)?
            .port();
        let local_addr = SocketAddr::new(IpAddr::V4(ipv4_addr.address()), local_port);
        let (flow, _) = FlowLease::register(
            self.entries.clone(),
            FlowKey {
                src: local_addr,
                dst: dst_addr,
                kind: TCP_ENTRY,
            },
            FlowData::Tcp {
                _reservation: reservation,
            },
        );
        let stream = generation
            .while_open(deadline.run(smoltcp_net.tcp_connect(dst_addr, local_port)))
            .await?;
        generation.ensure_open()?;

        Ok(DataPlaneTcpStream::new(
            DataPlaneTcpIo::Smoltcp(stream),
            local_addr,
            Some(data_plane_ref),
            DataPlaneTcpStreamRoute::Outbound { _flow: flow },
            generation,
        ))
    }

    async fn connect_host_tcp(
        &self,
        dst_addr: SocketAddr,
        options: DataPlaneTcpConnectOptions,
    ) -> DataPlaneResult<DataPlaneTcpStream> {
        let connect_options = TcpConnectOptions::direct_connect(dst_addr)
            .with_purpose(options.purpose)
            .with_bind(TcpBindOptions::default().with_context(self.socket_context.clone()));
        let socket = self
            .runtime_guard
            .while_open(options.deadline.run(self.host.connect_tcp(connect_options)))
            .await?;
        let local_addr = socket.local_addr().map_err(DataPlaneError::from)?;
        Ok(DataPlaneTcpStream::new(
            DataPlaneTcpIo::External(Box::new(socket)),
            local_addr,
            None,
            DataPlaneTcpStreamRoute::External,
            self.runtime_guard.clone(),
        ))
    }

    async fn connect_wrapped_tcp(
        &self,
        kind: WrappedTransportKind,
        dst_addr: SocketAddr,
        options: DataPlaneTcpConnectOptions,
    ) -> DataPlaneResult<DataPlaneTcpStream> {
        let kind_name = match kind {
            WrappedTransportKind::Kcp => "KCP",
            WrappedTransportKind::Quic => "QUIC",
        };
        let source_addr = options.source_hint.ok_or_else(|| {
            DataPlaneError::new(
                DataPlaneErrorKind::PathNotReady,
                format!("{kind_name} gateway route requires a logical source address"),
            )
        })?;
        let transport_proxy = self
            .transport_proxy
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or_else(|| {
                DataPlaneError::new(
                    DataPlaneErrorKind::PathNotReady,
                    format!("{kind_name} source transport is not ready"),
                )
            })?;
        let stream = self
            .runtime_guard
            .while_open(options.deadline.run(transport_proxy.connect_source(
                kind,
                source_addr,
                dst_addr,
            )))
            .await?;
        Ok(DataPlaneTcpStream::new(
            DataPlaneTcpIo::External(stream),
            source_addr,
            None,
            DataPlaneTcpStreamRoute::External,
            self.runtime_guard.clone(),
        ))
    }

    async fn connect_l4_mux_tcp(
        &self,
        target_peer_id: PeerId,
        is_exit_node: bool,
        dst_addr: SocketAddr,
        options: DataPlaneTcpConnectOptions,
        data_plane_ref: Option<DataPlaneLease>,
    ) -> DataPlaneResult<DataPlaneTcpStream> {
        self.runtime_guard.ensure_open()?;
        let remaining = options.deadline.remaining()?;
        let allow_fast_fallback = !self.l4_mux.is_peer_confirmed(target_peer_id)
            && remaining.is_none_or(|d| d > L4_MUX_FAST_FALLBACK_BUDGET);
        let src_ip = if dst_addr.is_ipv6() {
            Self::runtime_ipv6(&self.runtime_config)
                .map(|inet| IpAddr::V6(inet.address()))
                .unwrap_or(IpAddr::V6(Ipv6Addr::UNSPECIFIED))
        } else {
            Self::runtime_ipv4(&self.runtime_config)
                .map(|inet| IpAddr::V4(inet.address()))
                .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
        };
        let src_port = options.source_hint.map(|s| s.port()).unwrap_or(0);
        let src_addr = SocketAddr::new(src_ip, src_port);

        let l4_result = self
            .runtime_guard
            .while_open(async {
                Ok::<_, DataPlaneError>(
                    self.l4_mux
                        .connect_tcp(
                            target_peer_id,
                            is_exit_node,
                            src_addr,
                            dst_addr,
                            remaining,
                            allow_fast_fallback,
                        )
                        .await,
                )
            })
            .await?;

        match l4_result {
            Ok(stream) => {
                let abort_on_drop = Arc::new(AtomicBool::new(false));
                let reset_waiter = stream.reset_waiter();
                let post_fin_drain = (
                    stream.lifecycle_closed_waiter(),
                    self.l4_mux.post_fin_drain_idle_timeout(),
                );
                let stream = stream.with_abort_on_drop(abort_on_drop.clone());
                Ok(DataPlaneTcpStream::new(
                    DataPlaneTcpIo::External(Box::new(stream)),
                    src_addr,
                    None,
                    DataPlaneTcpStreamRoute::External,
                    self.runtime_guard.clone(),
                )
                .with_l4_mux_lifecycle(abort_on_drop, reset_waiter, post_fin_drain))
            }
            Err(L4MuxConnectError::DeniedPolicy(msg)) => {
                Err(DataPlaneError::new(DataPlaneErrorKind::Cancelled, msg))
            }
            Err(L4MuxConnectError::ConnRefused(msg)) => Err(DataPlaneError::new(
                DataPlaneErrorKind::ConnectionRefused,
                msg,
            )),
            Err(L4MuxConnectError::DeadlineExceeded(_)) => Err(DataPlaneError::deadline_exceeded()),
            Err(L4MuxConnectError::Transport(msg)) => {
                Err(DataPlaneError::new(DataPlaneErrorKind::Io, msg))
            }
            Err(L4MuxConnectError::FallbackEligible {
                reason,
                cache_backoff,
            }) => {
                if dst_addr.is_ipv6() {
                    self.l4_mux
                        .record_peer_fallback_backoff(target_peer_id, cache_backoff);
                    return Err(DataPlaneError::new(
                        DataPlaneErrorKind::AddressFamilyUnsupported,
                        format!(
                            "IPv6 data-plane TCP requires an L4Mux-capable direct peer ({reason})"
                        ),
                    ));
                }
                tracing::debug!(
                    target_peer_id,
                    ?dst_addr,
                    %reason,
                    cache_backoff,
                    "L4Mux TCP connect eligible for fast fallback to smoltcp"
                );
                let data_plane_ref = match data_plane_ref {
                    Some(lease) => lease,
                    None => match self.acquire_data_plane_ref() {
                        Ok(lease) => lease,
                        Err(err) => {
                            self.l4_mux.record_fallback();
                            return Err(err);
                        }
                    },
                };
                match self
                    .connect_smoltcp_tcp(dst_addr, options.deadline, data_plane_ref)
                    .await
                {
                    Ok(stream) => {
                        self.l4_mux
                            .record_peer_fallback_backoff(target_peer_id, cache_backoff);
                        Ok(stream)
                    }
                    Err(smol_err) => {
                        self.l4_mux.record_fallback();
                        Err(smol_err)
                    }
                }
            }
        }
    }

    pub(crate) async fn connect_tcp(
        &self,
        dst_addr: SocketAddr,
        options: DataPlaneTcpConnectOptions,
    ) -> DataPlaneResult<DataPlaneTcpStream> {
        let (mut route_input, is_exit_node) = self.tcp_route_input(dst_addr, options).await?;
        let route = match route_input.select() {
            Ok(route) => route,
            Err(error) if error.kind() == DataPlaneErrorKind::PathNotReady => {
                if dst_addr.is_ipv6() {
                    return Err(DataPlaneError::new(
                        DataPlaneErrorKind::AddressFamilyUnsupported,
                        "IPv6 data-plane TCP requires a local virtual IP or L4Mux-capable direct peer",
                    ));
                }
                let data_plane_ref = self.acquire_data_plane_ref()?;
                let _ = self.wait_data_plane_net(options.deadline).await?;
                route_input.smoltcp_ready = true;
                let route = route_input.select()?;
                return self
                    .connect_selected_tcp(
                        dst_addr,
                        options,
                        route,
                        is_exit_node,
                        Some(data_plane_ref),
                    )
                    .await;
            }
            Err(error) => return Err(error),
        };
        self.connect_selected_tcp(dst_addr, options, route, is_exit_node, None)
            .await
    }

    async fn connect_selected_tcp(
        &self,
        dst_addr: SocketAddr,
        options: DataPlaneTcpConnectOptions,
        route: DataPlaneTcpRoute,
        is_exit_node: bool,
        data_plane_ref: Option<DataPlaneLease>,
    ) -> DataPlaneResult<DataPlaneTcpStream> {
        tracing::debug!(?dst_addr, ?route, "selected data-plane TCP route");
        match route {
            DataPlaneTcpRoute::LocalEndpoint | DataPlaneTcpRoute::Smoltcp => {
                let data_plane_ref = match data_plane_ref {
                    Some(lease) => lease,
                    None => self.acquire_data_plane_ref()?,
                };
                self.connect_smoltcp_tcp(dst_addr, options.deadline, data_plane_ref)
                    .await
            }
            DataPlaneTcpRoute::LocalHost => {
                let localhost = if dst_addr.is_ipv6() {
                    IpAddr::V6(Ipv6Addr::LOCALHOST)
                } else {
                    IpAddr::V4(Ipv4Addr::LOCALHOST)
                };
                self.connect_host_tcp(SocketAddr::new(localhost, dst_addr.port()), options)
                    .await
            }
            DataPlaneTcpRoute::L4Mux { target_peer_id } => {
                self.connect_l4_mux_tcp(
                    target_peer_id,
                    is_exit_node,
                    dst_addr,
                    options,
                    data_plane_ref,
                )
                .await
            }
            DataPlaneTcpRoute::Kcp => {
                self.connect_wrapped_tcp(WrappedTransportKind::Kcp, dst_addr, options)
                    .await
            }
            DataPlaneTcpRoute::Quic => {
                self.connect_wrapped_tcp(WrappedTransportKind::Quic, dst_addr, options)
                    .await
            }
            DataPlaneTcpRoute::Direct => self.connect_host_tcp(dst_addr, options).await,
        }
    }

    fn acquire_data_plane_ref(&self) -> DataPlaneResult<DataPlaneLease> {
        if !self.runtime_started.load(Ordering::Acquire) || self.runtime_guard.is_closed() {
            return Err(DataPlaneError::new(
                DataPlaneErrorKind::InstanceStopped,
                "data-plane runtime is not running",
            ));
        }
        let lease = DataPlaneLease::acquire(self.data_plane_consumers.clone());
        if !self.runtime_started.load(Ordering::Acquire) || self.runtime_guard.is_closed() {
            drop(lease);
            return Err(DataPlaneError::new(
                DataPlaneErrorKind::InstanceStopped,
                "data-plane runtime stopped while acquiring a resource",
            ));
        }
        Ok(lease)
    }

    pub(crate) fn acquire_consumer_lease(&self) -> DataPlaneResult<DataPlaneConsumerLease> {
        self.acquire_data_plane_ref()
            .map(DataPlaneConsumerLease::new)
    }

    async fn wait_data_plane_net(
        &self,
        deadline: DataPlaneDeadline,
    ) -> DataPlaneResult<(cidr::Ipv4Inet, Arc<Net>, DataPlaneIoGuard)> {
        let mut ready = self.data_plane_net_ready.subscribe();
        loop {
            if let Some(net) = self
                .net
                .lock()
                .await
                .as_ref()
                .map(|plane| (plane.ipv4_addr, plane.net.clone(), plane.lease()))
            {
                net.2.ensure_open()?;
                return Ok(net);
            }

            tokio::select! {
                _ = self.runtime_guard.closed() => {
                    return Err(DataPlaneError::new(
                        DataPlaneErrorKind::InstanceStopped,
                        "data-plane runtime stopped while waiting for the stack",
                    ));
                }
                result = deadline.run(async {
                    ready
                        .wait_for(|ready| *ready)
                        .await
                        .map(|_| ())
                        .map_err(|_| DataPlaneError::new(
                            DataPlaneErrorKind::InstanceStopped,
                            "data-plane readiness channel closed",
                        ))
                }) => {
                    result?;
                }
            }
        }
    }

    pub async fn data_plane_tcp_connect(
        &self,
        dst_addr: SocketAddr,
        timeout: Duration,
    ) -> DataPlaneResult<DataPlaneTcpStream> {
        self.connect_tcp(dst_addr, DataPlaneTcpConnectOptions::public(timeout))
            .await
    }

    pub async fn data_plane_tcp_bind(
        &self,
        local_port: u16,
        timeout: Duration,
    ) -> DataPlaneResult<DataPlaneTcpListener> {
        self.data_plane_tcp_bind_with_deadline(local_port, DataPlaneDeadline::from_timeout(timeout))
            .await
    }

    async fn data_plane_tcp_bind_with_deadline(
        &self,
        local_port: u16,
        deadline: DataPlaneDeadline,
    ) -> DataPlaneResult<DataPlaneTcpListener> {
        let data_plane_ref = self.acquire_data_plane_ref()?;
        let (ipv4_addr, smoltcp_net, generation) = self.wait_data_plane_net(deadline).await?;
        let bind_addr = SocketAddr::new(IpAddr::V4(ipv4_addr.address()), local_port);
        let listener = generation
            .while_open(deadline.run(smoltcp_net.tcp_bind(bind_addr)))
            .await?;
        generation.ensure_open()?;
        let local_addr = listener.local_addr().map_err(DataPlaneError::from)?;
        let listen_route = FlowLease::try_register(
            self.entries.clone(),
            FlowKey {
                src: local_addr,
                dst: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                kind: TCP_LISTEN_ENTRY,
            },
            FlowData::DataPlaneRoute,
        )
        .ok_or_else(|| {
            DataPlaneError::new(
                DataPlaneErrorKind::AddressInUse,
                "data-plane TCP listener already exists",
            )
        })?;

        Ok(DataPlaneTcpListener {
            listener,
            local_addr,
            flows: self.entries.clone(),
            _listen_flow: listen_route,
            data_plane_lease: data_plane_ref,
            generation,
        })
    }

    pub async fn data_plane_udp_bind(
        &self,
        local_port: u16,
        timeout: Duration,
    ) -> DataPlaneResult<DataPlaneUdpSocket> {
        self.data_plane_udp_bind_with_deadline(local_port, DataPlaneDeadline::from_timeout(timeout))
            .await
    }

    async fn data_plane_udp_bind_with_deadline(
        &self,
        local_port: u16,
        deadline: DataPlaneDeadline,
    ) -> DataPlaneResult<DataPlaneUdpSocket> {
        let data_plane_ref = self.acquire_data_plane_ref()?;
        if Self::runtime_ipv4(&self.runtime_config).is_none()
            && let Some(ipv6_inet) = Self::runtime_ipv6(&self.runtime_config)
        {
            let generation = self.runtime_guard.clone();
            let try_register = |port| {
                let local_addr = SocketAddr::new(ipv6_inet.address().into(), port);
                FlowLease::try_register(
                    self.entries.clone(),
                    FlowKey::udp_bind(local_addr),
                    FlowData::Udp,
                )
                .map(|flow| (local_addr, flow))
            };
            let (local_addr, bind_flow) = if local_port != 0 {
                generation.ensure_open()?;
                deadline.remaining()?;
                try_register(local_port).ok_or_else(|| {
                    DataPlaneError::new(
                        DataPlaneErrorKind::AddressInUse,
                        format!("data-plane UDP port {local_port} is already bound"),
                    )
                })?
            } else {
                let mut binding = None;
                for port in self.entries.ephemeral_ports() {
                    generation.ensure_open()?;
                    deadline.remaining()?;
                    binding = try_register(port);
                    if binding.is_some() {
                        break;
                    }
                }
                binding.ok_or_else(|| {
                    DataPlaneError::new(
                        DataPlaneErrorKind::ResourceLimit,
                        "no free data-plane UDP ports",
                    )
                })?
            };
            let l4_mux = Some(self.l4_mux.bind_udp_socket(local_addr));
            return Ok(DataPlaneUdpSocket {
                socket: None,
                l4_mux,
                _bind_flow: bind_flow,
                local_addr,
                _data_plane_lease: data_plane_ref,
                generation,
            });
        }

        let (ipv4_addr, smoltcp_net, generation) = self.wait_data_plane_net(deadline).await?;

        // The bound endpoint is also the port lease. Reserve it before creating
        // the smoltcp socket, which does not check other sockets for duplicates.
        let try_register = |port| {
            let local_addr = SocketAddr::new(ipv4_addr.address().into(), port);
            FlowLease::try_register(
                self.entries.clone(),
                FlowKey::udp_bind(local_addr),
                FlowData::Udp,
            )
            .map(|flow| (local_addr, flow))
        };
        let (bind_addr, bind_flow) = if local_port != 0 {
            generation.ensure_open()?;
            deadline.remaining()?;
            try_register(local_port).ok_or_else(|| {
                DataPlaneError::new(
                    DataPlaneErrorKind::AddressInUse,
                    format!("data-plane UDP port {local_port} is already bound"),
                )
            })?
        } else {
            let mut binding = None;
            for port in smoltcp_net.ephemeral_ports() {
                generation.ensure_open()?;
                deadline.remaining()?;
                binding = try_register(port);
                if binding.is_some() {
                    break;
                }
            }
            binding.ok_or_else(|| {
                DataPlaneError::new(
                    DataPlaneErrorKind::ResourceLimit,
                    "no free data-plane UDP ports",
                )
            })?
        };
        let smol = generation
            .while_open(deadline.run(smoltcp_net.udp_bind(bind_addr)))
            .await?;
        generation.ensure_open()?;
        let local_addr = smol.local_addr().map_err(DataPlaneError::from)?;
        let socket = Some(Arc::new(DataPlaneUdpIo(smol)));
        let l4_mux = Some(self.l4_mux.bind_udp_socket(local_addr));

        Ok(DataPlaneUdpSocket {
            socket,
            l4_mux,
            _bind_flow: bind_flow,
            local_addr,
            _data_plane_lease: data_plane_ref,
            generation,
        })
    }
}
