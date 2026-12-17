use std::{
    collections::{HashSet, VecDeque},
    future::Future,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex, Weak,
        atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use atomic_shim::AtomicU64;
use cidr::Ipv4Inet;
use dashmap::{DashMap, mapref::entry::Entry};
use parking_lot::Mutex;
use quanta::Instant;
use smoltcp::wire::{
    IPV4_HEADER_LEN, IpAddress, IpProtocol, Ipv4Packet, TCP_HEADER_LEN, TcpPacket,
};
use tokio::{sync::Notify, task::AbortHandle};
use tokio_util::task::AbortOnDropHandle;

use crate::{
    config::{
        IpPrefix, PeerId,
        runtime::{CoreInstanceRuntimeConfig, CoreRuntimeConfigStore},
    },
    foundation::time::Duration,
    gateway::proxy::{
        cidr_table::{ProxyCidrSnapshot, ProxyCidrTable},
        tcp_proxy_engine::{TcpProxyEngine, TcpProxyMode, TcpProxyNicContext},
        tcp_proxy_service::TcpProxyService,
        traits::{
            ProxyRuntimeInfo, ProxyRuntimeSnapshot, TcpProxyConnectContext,
            TcpProxyDestinationConnector, TcpProxyRuntime,
        },
    },
    host::packet::HostPacket,
    packet::{PacketType, ZCPacket},
    peers::{
        NicPacketFilter,
        peer_manager::{PeerManagerCore, PipelineRegistrationGuard, ResponderTunNatFilter},
    },
    socket::{
        SocketContext,
        tcp::{VirtualTcpListenerFactory, VirtualTcpSocketFactory},
        udp::VirtualUdpSocketFactory,
    },
};

#[cfg(test)]
use super::runtime::L4_MUX_POST_FIN_DRAIN_IDLE_TIMEOUT;
use super::{
    runtime::{L4MuxConnectError, L4MuxPeerPort, L4MuxRuntime},
    stream::L4MuxStream,
};

const RESPONDER_NAT_PORT_START: u16 = 10_000;
const RESPONDER_NAT_PORT_END: u16 = 60_999;
const RESPONDER_NAT_CONNECTING_TTL: Duration = Duration::from_secs(15);
const RESPONDER_NAT_CLOSING_LINGER: Duration = Duration::from_secs(10);
const RESPONDER_NAT_MAX_ENTRIES: usize = 4_096;

const PENDING_SYN_MAX_ENTRIES: usize = 1_024;
const PENDING_SYN_TTL: Duration = Duration::from_secs(15);
const REJECTED_SYN_MAX_ENTRIES: usize = 1_024;
const REJECTED_SYN_TTL: Duration = Duration::from_secs(4);
const L3_PASSTHROUGH_MAX_ENTRIES: usize = 2_048;
const L3_PASSTHROUGH_TTL: Duration = Duration::from_secs(30);

const NIC_DELIVERY_DATA_CAP: usize = 256;
const NIC_DELIVERY_REVERSE_ACK_CAP: usize = 1_024;
const NIC_DELIVERY_FIN_CAP: usize = RESPONDER_NAT_MAX_ENTRIES;
const NIC_DELIVERY_KEYED_RST_CAP: usize = RESPONDER_NAT_MAX_ENTRIES * 2;
const NIC_DELIVERY_UNKEYED_RST_CAP: usize = 1_024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NicPacketClass {
    Data,
    ReverseAck,
    Fin,
    KeyedForwardRst { generation: u64 },
    UnkeyedRst,
}

type DeliveryReceipt = (Arc<AtomicBool>, Arc<Notify>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NicDeliveryOutcome {
    Delivered,
    Queued,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TeardownDrainResult {
    Complete,
    Rejected { failed_rsts: usize },
    TimedOut { pending_rsts: usize },
}

#[derive(Clone)]
enum NicDeliverySink {
    PeerPort(Arc<dyn L4MuxPeerPort>),
    PeerManager(Weak<PeerManagerCore>),
}

impl NicDeliverySink {
    fn try_send(
        &self,
        packet: ZCPacket,
    ) -> Result<(), tokio::sync::mpsc::error::TrySendError<ZCPacket>> {
        match self {
            Self::PeerPort(port) => port.try_send_to_nic(packet),
            Self::PeerManager(pm) => {
                let Some(pm) = pm.upgrade() else {
                    return Err(tokio::sync::mpsc::error::TrySendError::Closed(packet));
                };
                pm.get_nic_channel()
                    .try_send(HostPacket::from_core_packet(packet))
                    .map_err(|err| match err {
                        tokio::sync::mpsc::error::TrySendError::Full(pkt) => {
                            tokio::sync::mpsc::error::TrySendError::Full(pkt.into_core_packet())
                        }
                        tokio::sync::mpsc::error::TrySendError::Closed(pkt) => {
                            tokio::sync::mpsc::error::TrySendError::Closed(pkt.into_core_packet())
                        }
                    })
            }
        }
    }

    async fn send(&self, packet: ZCPacket) -> bool {
        match self {
            Self::PeerPort(port) => port.send_to_nic(packet).await,
            Self::PeerManager(pm) => {
                let Some(pm) = pm.upgrade() else {
                    return false;
                };
                pm.get_nic_channel()
                    .send(HostPacket::from_core_packet(packet))
                    .await
                    .is_ok()
            }
        }
    }
}

struct QueuedNicPacket {
    packet: ZCPacket,
    class: NicPacketClass,
    receipt: Option<DeliveryReceipt>,
}

struct NicDeliveryBuffer {
    queue: VecDeque<QueuedNicPacket>,
    data_count: usize,
    reverse_ack_count: usize,
    fin_count: usize,
    unkeyed_rst_count: usize,
    keyed_rst_generations: HashSet<u64>,
    open: bool,
}

/// Bounded non-blocking NIC delivery queue with a dedicated asynchronous drainer,
/// strict FIFO ordering across all packet classes, bounded `FIN` capacity isolated
/// from resets, and per-NAT-generation forward `RST` reservation (`keyed_rst_generations`)
/// so every responder NAT entry is guaranteed one forward-leg reset slot regardless of
/// data saturation, bidirectional FIN traffic, or FIN retransmissions.
struct BoundedNicDeliveryQueue {
    sink: NicDeliverySink,
    buf: Arc<Mutex<NicDeliveryBuffer>>,
    in_flight: Arc<AtomicUsize>,
    drops: Arc<AtomicU64>,
    sink_closed: Arc<AtomicBool>,
    work_notify: Arc<Notify>,
    drain_notify: Arc<Notify>,
    drainer_started: AtomicBool,
    drainer: Mutex<Option<AbortOnDropHandle<()>>>,
}

impl BoundedNicDeliveryQueue {
    fn new(sink: NicDeliverySink) -> Self {
        let queue = Self {
            sink,
            buf: Arc::new(Mutex::new(NicDeliveryBuffer {
                queue: VecDeque::new(),
                data_count: 0,
                reverse_ack_count: 0,
                fin_count: 0,
                unkeyed_rst_count: 0,
                keyed_rst_generations: HashSet::new(),
                open: true,
            })),
            in_flight: Arc::new(AtomicUsize::new(0)),
            drops: Arc::new(AtomicU64::new(0)),
            sink_closed: Arc::new(AtomicBool::new(false)),
            work_notify: Arc::new(Notify::new()),
            drain_notify: Arc::new(Notify::new()),
            drainer_started: AtomicBool::new(false),
            drainer: Mutex::new(None),
        };
        let _ = queue.ensure_drainer();
        queue
    }

    fn ensure_drainer(&self) -> bool {
        if self.drainer_started.load(Ordering::Acquire) {
            return self.buf.lock().open;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let mut drainer_slot = self.drainer.lock();
        if self.drainer_started.load(Ordering::Acquire) {
            return self.buf.lock().open;
        }
        if !self.buf.lock().open {
            return false;
        }
        let sink = self.sink.clone();
        let buf = self.buf.clone();
        let in_flight = self.in_flight.clone();
        let drops = self.drops.clone();
        let sink_closed = self.sink_closed.clone();
        let work_notify = self.work_notify.clone();
        let drain_notify = self.drain_notify.clone();
        let task = AbortOnDropHandle::new(handle.spawn(async move {
            loop {
                let notified = work_notify.notified();
                let next = {
                    let mut g = buf.lock();
                    if let Some(item) = g.queue.pop_front() {
                        match item.class {
                            NicPacketClass::Data => {
                                g.data_count = g.data_count.saturating_sub(1);
                            }
                            NicPacketClass::ReverseAck => {
                                g.reverse_ack_count = g.reverse_ack_count.saturating_sub(1);
                            }
                            NicPacketClass::Fin => {
                                g.fin_count = g.fin_count.saturating_sub(1);
                            }
                            NicPacketClass::KeyedForwardRst { generation } => {
                                g.keyed_rst_generations.remove(&generation);
                            }
                            NicPacketClass::UnkeyedRst => {
                                g.unkeyed_rst_count = g.unkeyed_rst_count.saturating_sub(1);
                            }
                        }
                        Some(item)
                    } else if !g.open {
                        break;
                    } else {
                        None
                    }
                };
                if let Some(item) = next {
                    let delivered = sink.send(item.packet).await;
                    if delivered {
                        if let Some((flag, notify)) = item.receipt {
                            flag.store(true, Ordering::Release);
                            notify.notify_waiters();
                        }
                    } else {
                        sink_closed.store(true, Ordering::Release);
                        drops.fetch_add(1, Ordering::Relaxed);
                        if let Some((_, notify)) = item.receipt {
                            notify.notify_waiters();
                        }
                    }
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                    drain_notify.notify_waiters();
                } else {
                    notified.await;
                }
            }
        }));
        drainer_slot.replace(task);
        self.drainer_started.store(true, Ordering::Release);
        true
    }

    fn deliver(&self, packet: ZCPacket, class: NicPacketClass) -> bool {
        matches!(
            self.deliver_with_receipt(packet, class, None),
            NicDeliveryOutcome::Delivered | NicDeliveryOutcome::Queued
        )
    }

    fn deliver_with_receipt(
        &self,
        packet: ZCPacket,
        class: NicPacketClass,
        receipt: Option<DeliveryReceipt>,
    ) -> NicDeliveryOutcome {
        let packet = if self.in_flight.load(Ordering::Acquire) == 0 {
            match self.sink.try_send(packet) {
                Ok(()) => {
                    if let Some((flag, notify)) = receipt {
                        flag.store(true, Ordering::Release);
                        notify.notify_waiters();
                    }
                    return NicDeliveryOutcome::Delivered;
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(pkt)) => pkt,
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    self.sink_closed.store(true, Ordering::Release);
                    self.drops.fetch_add(1, Ordering::Relaxed);
                    if let Some((_, notify)) = receipt {
                        notify.notify_waiters();
                    }
                    return NicDeliveryOutcome::Rejected;
                }
            }
        } else {
            packet
        };

        if !self.ensure_drainer() {
            self.drops.fetch_add(1, Ordering::Relaxed);
            if let Some((_, notify)) = receipt {
                notify.notify_waiters();
            }
            return NicDeliveryOutcome::Rejected;
        }

        let outcome = {
            let mut g = self.buf.lock();
            if !g.open {
                if let Some((_, notify)) = receipt {
                    notify.notify_waiters();
                }
                NicDeliveryOutcome::Rejected
            } else {
                match class {
                    NicPacketClass::KeyedForwardRst { generation } => {
                        if g.keyed_rst_generations.contains(&generation) {
                            // One forward RST for this NAT generation is already queued with its receipt.
                            NicDeliveryOutcome::Queued
                        } else if g.keyed_rst_generations.len() < NIC_DELIVERY_KEYED_RST_CAP {
                            g.keyed_rst_generations.insert(generation);
                            g.queue.push_back(QueuedNicPacket {
                                packet,
                                class,
                                receipt,
                            });
                            self.in_flight.fetch_add(1, Ordering::AcqRel);
                            NicDeliveryOutcome::Queued
                        } else {
                            if let Some((_, notify)) = receipt {
                                notify.notify_waiters();
                            }
                            NicDeliveryOutcome::Rejected
                        }
                    }
                    NicPacketClass::UnkeyedRst => {
                        if g.unkeyed_rst_count < NIC_DELIVERY_UNKEYED_RST_CAP {
                            g.unkeyed_rst_count += 1;
                            g.queue.push_back(QueuedNicPacket {
                                packet,
                                class,
                                receipt,
                            });
                            self.in_flight.fetch_add(1, Ordering::AcqRel);
                            NicDeliveryOutcome::Queued
                        } else {
                            if let Some((_, notify)) = receipt {
                                notify.notify_waiters();
                            }
                            NicDeliveryOutcome::Rejected
                        }
                    }
                    NicPacketClass::Fin => {
                        if g.fin_count < NIC_DELIVERY_FIN_CAP {
                            g.fin_count += 1;
                            g.queue.push_back(QueuedNicPacket {
                                packet,
                                class,
                                receipt,
                            });
                            self.in_flight.fetch_add(1, Ordering::AcqRel);
                            NicDeliveryOutcome::Queued
                        } else {
                            if let Some((_, notify)) = receipt {
                                notify.notify_waiters();
                            }
                            NicDeliveryOutcome::Rejected
                        }
                    }
                    NicPacketClass::ReverseAck => {
                        if g.reverse_ack_count < NIC_DELIVERY_REVERSE_ACK_CAP {
                            g.reverse_ack_count += 1;
                            g.queue.push_back(QueuedNicPacket {
                                packet,
                                class,
                                receipt,
                            });
                            self.in_flight.fetch_add(1, Ordering::AcqRel);
                            NicDeliveryOutcome::Queued
                        } else {
                            if let Some((_, notify)) = receipt {
                                notify.notify_waiters();
                            }
                            NicDeliveryOutcome::Rejected
                        }
                    }
                    NicPacketClass::Data => {
                        if g.data_count < NIC_DELIVERY_DATA_CAP {
                            g.data_count += 1;
                            g.queue.push_back(QueuedNicPacket {
                                packet,
                                class,
                                receipt,
                            });
                            self.in_flight.fetch_add(1, Ordering::AcqRel);
                            NicDeliveryOutcome::Queued
                        } else {
                            if let Some((_, notify)) = receipt {
                                notify.notify_waiters();
                            }
                            NicDeliveryOutcome::Rejected
                        }
                    }
                }
            }
        };
        if outcome == NicDeliveryOutcome::Queued {
            self.work_notify.notify_one();
        } else {
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
        outcome
    }

    fn is_empty(&self) -> bool {
        self.in_flight.load(Ordering::Acquire) == 0
    }

    fn is_sink_closed(&self) -> bool {
        self.sink_closed.load(Ordering::Acquire)
    }

    fn stop(&self) {
        {
            let mut g = self.buf.lock();
            g.open = false;
            g.queue.clear();
            g.data_count = 0;
            g.reverse_ack_count = 0;
            g.fin_count = 0;
            g.unkeyed_rst_count = 0;
            g.keyed_rst_generations.clear();
        }
        self.in_flight.store(0, Ordering::Release);
        self.work_notify.notify_waiters();
        self.drain_notify.notify_waiters();
        self.drainer.lock().take();
    }

    #[cfg(test)]
    fn drop_count(&self) -> u64 {
        self.drops.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct OriginalFlowKey {
    client: SocketAddrV4,
    local_service: SocketAddrV4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FakeSlotKey {
    local_ip: Ipv4Addr,
    fake_dst: SocketAddrV4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FullSyntheticKey {
    local_ip: Ipv4Addr,
    kernel_port: u16,
    fake_dst: SocketAddrV4,
}

#[derive(Debug, Clone, Copy)]
enum NatEntryLifecycle {
    Reserved,
    Active {
        kernel_port: u16,
    },
    Closing {
        kernel_port: u16,
        expires_at: Instant,
    },
}

struct ResponderNatEntry {
    id: u64,
    remote_peer_id: PeerId,
    local_ip: Ipv4Addr,
    client: SocketAddrV4,
    local_service: SocketAddrV4,
    fake_dst: SocketAddrV4,
    syn_seen: AtomicBool,
    expect_forward_rst: AtomicBool,
    forward_rst_seen: AtomicBool,
    reverse_rst_delivered: Arc<AtomicBool>,
    rst_delivered: Arc<AtomicBool>,
    rst_rejected: AtomicBool,
    created_at: Instant,
    lifecycle: Mutex<NatEntryLifecycle>,
}

impl ResponderNatEntry {
    fn is_expired_lifecycle(&self, lifecycle: NatEntryLifecycle, now: Instant) -> bool {
        match lifecycle {
            NatEntryLifecycle::Reserved => {
                now.saturating_duration_since(self.created_at) > RESPONDER_NAT_CONNECTING_TTL
            }
            NatEntryLifecycle::Active { .. } => {
                !self.syn_seen.load(Ordering::Acquire)
                    && now.saturating_duration_since(self.created_at) > RESPONDER_NAT_CONNECTING_TTL
            }
            NatEntryLifecycle::Closing { expires_at, .. } => now >= expires_at,
        }
    }

    fn is_expired(&self, now: Instant) -> bool {
        let lifecycle = *self.lifecycle.lock();
        self.is_expired_lifecycle(lifecycle, now)
    }

    fn is_active(&self, now: Instant) -> bool {
        let lifecycle = *self.lifecycle.lock();
        match lifecycle {
            NatEntryLifecycle::Reserved | NatEntryLifecycle::Active { .. } => {
                !self.is_expired_lifecycle(lifecycle, now)
            }
            NatEntryLifecycle::Closing { .. } => false,
        }
    }

    fn kernel_port(&self) -> u16 {
        match *self.lifecycle.lock() {
            NatEntryLifecycle::Reserved => 0,
            NatEntryLifecycle::Active { kernel_port }
            | NatEntryLifecycle::Closing { kernel_port, .. } => kernel_port,
        }
    }
}

pub(crate) struct ResponderNatLease {
    table: Weak<ResponderTunNatTable>,
    entry_id: u64,
    slot_key: FakeSlotKey,
    fake_dst: SocketAddrV4,
}

impl ResponderNatLease {
    pub(crate) fn fake_dst_addr(&self) -> SocketAddr {
        SocketAddr::V4(self.fake_dst)
    }

    /// Bind the pre-connected local ephemeral port to this reserved NAT entry
    /// **before** the host socket emits its first TCP `SYN`.
    pub(crate) fn activate_bound_port(&self, kernel_port: u16) -> bool {
        let Some(table) = self.table.upgrade() else {
            return false;
        };
        table.activate_bound_port(self.slot_key, self.entry_id, kernel_port)
    }

    /// Marks that an abortive close (`SO_LINGER(0)`) has been armed for this
    /// reverse-NAT lease, so responder shutdown must wait for the resulting
    /// forward-leg TCP `RST` to cross host NIC egress.
    pub(crate) fn mark_expect_forward_rst(&self) {
        let Some(table) = self.table.upgrade() else {
            return;
        };
        table.mark_expect_forward_rst(self.slot_key, self.entry_id);
    }
}

impl Drop for ResponderNatLease {
    fn drop(&mut self) {
        if let Some(table) = self.table.upgrade() {
            table.mark_closing(self.slot_key, self.entry_id);
        }
    }
}

/// Responder-side reverse-TUN-NAT table preserving the remote client's exact
/// `(client_vip, client_port)` on local services (`getpeername()`) for
/// `tun_origin` L4Mux streams.
pub(crate) struct ResponderTunNatTable {
    nic_delivery: BoundedNicDeliveryQueue,
    admission_closed: AtomicBool,
    teardown_notify: Arc<Notify>,
    next_entry_id: AtomicU64,
    next_slot_port: AtomicU16,
    by_slot: DashMap<FakeSlotKey, Arc<ResponderNatEntry>>,
    by_full_tuple: DashMap<FullSyntheticKey, Arc<ResponderNatEntry>>,
    by_original: DashMap<OriginalFlowKey, Arc<ResponderNatEntry>>,
}

impl ResponderTunNatTable {
    pub(crate) fn new(peer_port: Arc<dyn L4MuxPeerPort>) -> Arc<Self> {
        Arc::new(Self {
            nic_delivery: BoundedNicDeliveryQueue::new(NicDeliverySink::PeerPort(peer_port)),
            admission_closed: AtomicBool::new(false),
            teardown_notify: Arc::new(Notify::new()),
            next_entry_id: AtomicU64::new(1),
            next_slot_port: AtomicU16::new(RESPONDER_NAT_PORT_START),
            by_slot: DashMap::new(),
            by_full_tuple: DashMap::new(),
            by_original: DashMap::new(),
        })
    }

    pub(crate) fn open_admission(&self) {
        self.admission_closed.store(false, Ordering::Release);
    }

    pub(crate) fn close_admission(&self) {
        self.admission_closed.store(true, Ordering::Release);
    }

    fn teardown_counts(&self) -> (usize, usize) {
        let sink_closed = self.nic_delivery.is_sink_closed();
        let mut pending_rsts = 0usize;
        let mut failed_rsts = 0usize;
        for item in self.by_full_tuple.iter() {
            let e = item.value();
            let actual_forward_rst = e.forward_rst_seen.load(Ordering::Acquire);
            let predicted_forward_rst = e.expect_forward_rst.load(Ordering::Acquire)
                && !e.reverse_rst_delivered.load(Ordering::Acquire);
            if !e.syn_seen.load(Ordering::Acquire)
                || !(actual_forward_rst || predicted_forward_rst)
                || e.rst_delivered.load(Ordering::Acquire)
            {
                continue;
            }
            if e.rst_rejected.load(Ordering::Acquire) || sink_closed {
                failed_rsts += 1;
            } else {
                pending_rsts += 1;
            }
        }
        (pending_rsts, failed_rsts)
    }

    fn mark_expect_forward_rst(&self, slot_key: FakeSlotKey, entry_id: u64) {
        if let Some(entry) = self.by_slot.get(&slot_key).map(|r| r.value().clone())
            && entry.id == entry_id
        {
            entry.expect_forward_rst.store(true, Ordering::Release);
            self.teardown_notify.notify_waiters();
        }
    }

    pub(crate) async fn drain_teardown(&self, max_wait: Duration) -> TeardownDrainResult {
        let _ = crate::foundation::time::timeout(max_wait, async {
            loop {
                let teardown_fut = self.teardown_notify.notified();
                let drain_fut = self.nic_delivery.drain_notify.notified();
                let (pending_rsts, _) = self.teardown_counts();
                if pending_rsts == 0 && self.nic_delivery.is_empty() {
                    return;
                }
                tokio::select! {
                    () = teardown_fut => {}
                    () = drain_fut => {}
                }
            }
        })
        .await;

        let (pending_rsts, failed_rsts) = self.teardown_counts();
        if pending_rsts == 0 && self.nic_delivery.is_empty() {
            if failed_rsts == 0 {
                TeardownDrainResult::Complete
            } else {
                TeardownDrainResult::Rejected { failed_rsts }
            }
        } else {
            TeardownDrainResult::TimedOut {
                pending_rsts: pending_rsts.max(usize::from(!self.nic_delivery.is_empty())),
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn has_active_original(
        &self,
        client: SocketAddrV4,
        local_service: SocketAddrV4,
    ) -> bool {
        let now = Instant::now();
        self.by_original
            .get(&OriginalFlowKey {
                client,
                local_service,
            })
            .is_some_and(|e| e.is_active(now))
    }

    fn remove_entry_indices(&self, entry: &ResponderNatEntry) {
        let slot_key = FakeSlotKey {
            local_ip: entry.local_ip,
            fake_dst: entry.fake_dst,
        };
        self.by_slot
            .remove_if(&slot_key, |_, current| current.id == entry.id);
        let kernel_port = entry.kernel_port();
        if kernel_port != 0 {
            self.by_full_tuple.remove_if(
                &FullSyntheticKey {
                    local_ip: entry.local_ip,
                    kernel_port,
                    fake_dst: entry.fake_dst,
                },
                |_, current| current.id == entry.id,
            );
        }
        self.by_original.remove_if(
            &OriginalFlowKey {
                client: entry.client,
                local_service: entry.local_service,
            },
            |_, current| current.id == entry.id,
        );
    }

    pub(crate) fn reserve(
        self: &Arc<Self>,
        remote_peer_id: PeerId,
        local_ip: Ipv4Addr,
        client: SocketAddrV4,
        local_service: SocketAddrV4,
        fake_dst_ip: Ipv4Addr,
    ) -> Option<ResponderNatLease> {
        if self.admission_closed.load(Ordering::Acquire) {
            return None;
        }
        let now = Instant::now();
        if self.by_slot.len() >= RESPONDER_NAT_MAX_ENTRIES {
            self.gc_expired();
            if self.by_slot.len() >= RESPONDER_NAT_MAX_ENTRIES {
                return None;
            }
        }

        let original_key = OriginalFlowKey {
            client,
            local_service,
        };
        if let Some(existing) = self.by_original.get(&original_key)
            && existing.is_active(now)
        {
            return None;
        }

        let port_span = usize::from(RESPONDER_NAT_PORT_END - RESPONDER_NAT_PORT_START + 1);
        let entry_id = self.next_entry_id.fetch_add(1, Ordering::Relaxed);
        let mut allocated: Option<(FakeSlotKey, Arc<ResponderNatEntry>)> = None;

        for _ in 0..port_span {
            let port = self
                .next_slot_port
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                    Some(if cur >= RESPONDER_NAT_PORT_END {
                        RESPONDER_NAT_PORT_START
                    } else {
                        cur + 1
                    })
                })
                .expect("slot port counter update cannot fail");
            let fake_dst = SocketAddrV4::new(fake_dst_ip, port);
            let slot_key = FakeSlotKey { local_ip, fake_dst };
            match self.by_slot.entry(slot_key) {
                Entry::Vacant(vacant) => {
                    let entry = Arc::new(ResponderNatEntry {
                        id: entry_id,
                        remote_peer_id,
                        local_ip,
                        client,
                        local_service,
                        fake_dst,
                        syn_seen: AtomicBool::new(false),
                        expect_forward_rst: AtomicBool::new(false),
                        forward_rst_seen: AtomicBool::new(false),
                        reverse_rst_delivered: Arc::new(AtomicBool::new(false)),
                        rst_delivered: Arc::new(AtomicBool::new(false)),
                        rst_rejected: AtomicBool::new(false),
                        created_at: now,
                        lifecycle: Mutex::new(NatEntryLifecycle::Reserved),
                    });
                    vacant.insert(entry.clone());
                    allocated = Some((slot_key, entry));
                    break;
                }
                Entry::Occupied(mut occupied) => {
                    if occupied.get().is_expired(now) {
                        let old = occupied.get().clone();
                        let entry = Arc::new(ResponderNatEntry {
                            id: entry_id,
                            remote_peer_id,
                            local_ip,
                            client,
                            local_service,
                            fake_dst,
                            syn_seen: AtomicBool::new(false),
                            expect_forward_rst: AtomicBool::new(false),
                            forward_rst_seen: AtomicBool::new(false),
                            reverse_rst_delivered: Arc::new(AtomicBool::new(false)),
                            rst_delivered: Arc::new(AtomicBool::new(false)),
                            rst_rejected: AtomicBool::new(false),
                            created_at: now,
                            lifecycle: Mutex::new(NatEntryLifecycle::Reserved),
                        });
                        occupied.insert(entry.clone());
                        drop(occupied);
                        let old_kport = old.kernel_port();
                        if old_kport != 0 {
                            self.by_full_tuple.remove_if(
                                &FullSyntheticKey {
                                    local_ip: old.local_ip,
                                    kernel_port: old_kport,
                                    fake_dst: old.fake_dst,
                                },
                                |_, current| current.id == old.id,
                            );
                        }
                        self.by_original.remove_if(
                            &OriginalFlowKey {
                                client: old.client,
                                local_service: old.local_service,
                            },
                            |_, current| current.id == old.id,
                        );
                        allocated = Some((slot_key, entry));
                        break;
                    }
                }
            }
        }

        let (slot_key, entry) = allocated?;
        match self.by_original.entry(original_key) {
            Entry::Vacant(vacant) => {
                vacant.insert(entry.clone());
            }
            Entry::Occupied(mut occupied) => {
                if occupied.get().is_active(now) {
                    drop(occupied);
                    self.by_slot
                        .remove_if(&slot_key, |_, current| current.id == entry_id);
                    return None;
                }
                occupied.insert(entry.clone());
            }
        }

        Some(ResponderNatLease {
            table: Arc::downgrade(self),
            entry_id,
            slot_key,
            fake_dst: entry.fake_dst,
        })
    }

    fn activate_bound_port(&self, slot_key: FakeSlotKey, entry_id: u64, kernel_port: u16) -> bool {
        if kernel_port == 0 {
            return false;
        }
        let Some(entry) = self.by_slot.get(&slot_key).map(|r| r.value().clone()) else {
            return false;
        };
        if entry.id != entry_id {
            return false;
        }
        let now = Instant::now();
        {
            let mut lc = entry.lifecycle.lock();
            if !matches!(*lc, NatEntryLifecycle::Reserved) || entry.is_expired_lifecycle(*lc, now) {
                return false;
            }
            *lc = NatEntryLifecycle::Active { kernel_port };
        }
        let full_key = FullSyntheticKey {
            local_ip: entry.local_ip,
            kernel_port,
            fake_dst: entry.fake_dst,
        };
        self.by_full_tuple.insert(full_key, entry);
        true
    }

    fn mark_closing(&self, slot_key: FakeSlotKey, entry_id: u64) {
        let Some(entry) = self.by_slot.get(&slot_key).map(|r| r.value().clone()) else {
            return;
        };
        if entry.id != entry_id {
            return;
        }
        let remove_immediately = {
            let mut lc = entry.lifecycle.lock();
            match *lc {
                NatEntryLifecycle::Reserved => {
                    *lc = NatEntryLifecycle::Closing {
                        kernel_port: 0,
                        expires_at: Instant::now(),
                    };
                    true
                }
                NatEntryLifecycle::Active { kernel_port } => {
                    *lc = NatEntryLifecycle::Closing {
                        kernel_port,
                        expires_at: Instant::now() + RESPONDER_NAT_CLOSING_LINGER,
                    };
                    !entry.syn_seen.load(Ordering::Acquire)
                }
                NatEntryLifecycle::Closing { .. } => false,
            }
        };
        if remove_immediately {
            self.remove_entry_indices(&entry);
        }
    }

    pub(crate) fn gc_expired(&self) {
        let now = Instant::now();
        let expired: Vec<Arc<ResponderNatEntry>> = self
            .by_slot
            .iter()
            .filter_map(|item| {
                let entry = item.value();
                entry.is_expired(now).then(|| entry.clone())
            })
            .collect();
        for entry in expired {
            self.remove_entry_indices(&entry);
        }
        self.by_full_tuple.retain(|_, entry| !entry.is_expired(now));
    }

    pub(crate) fn remove_peer(&self, peer_id: PeerId) {
        let to_close: Vec<Arc<ResponderNatEntry>> = self
            .by_slot
            .iter()
            .filter_map(|item| {
                let entry = item.value();
                (entry.remote_peer_id == peer_id).then(|| entry.clone())
            })
            .collect();
        for entry in to_close {
            // Transition active entries into Closing linger instead of wiping indices
            // immediately so the synthetic socket's abortive RST still translates to the
            // local service.
            self.mark_closing(
                FakeSlotKey {
                    local_ip: entry.local_ip,
                    fake_dst: entry.fake_dst,
                },
                entry.id,
            );
        }
    }

    pub(crate) fn clear(&self) {
        self.nic_delivery.stop();
        self.by_slot.clear();
        self.by_full_tuple.clear();
        self.by_original.clear();
    }

    #[allow(clippy::too_many_arguments)]
    fn rewrite_and_deliver_to_nic(
        &self,
        mut packet: ZCPacket,
        new_src_ip: Ipv4Addr,
        new_src_port: u16,
        new_dst_ip: Ipv4Addr,
        new_dst_port: u16,
        class: NicPacketClass,
        receipt: Option<DeliveryReceipt>,
    ) -> NicDeliveryOutcome {
        if let Some(hdr) = packet.mut_peer_manager_header() {
            hdr.packet_type = PacketType::Data as u8;
            hdr.set_no_proxy(true);
            hdr.set_not_send_to_tun(false);
        }
        {
            let Ok(mut ip) = Ipv4Packet::new_checked(packet.mut_payload()) else {
                return NicDeliveryOutcome::Rejected;
            };
            ip.set_src_addr(new_src_ip);
            ip.set_dst_addr(new_dst_ip);
            {
                let Ok(mut tcp) = TcpPacket::new_checked(ip.payload_mut()) else {
                    return NicDeliveryOutcome::Rejected;
                };
                tcp.set_src_port(new_src_port);
                tcp.set_dst_port(new_dst_port);
                tcp.fill_checksum(&IpAddress::Ipv4(new_src_ip), &IpAddress::Ipv4(new_dst_ip));
            }
            ip.fill_checksum();
        }
        self.nic_delivery
            .deliver_with_receipt(packet, class, receipt)
    }
}

impl ResponderTunNatFilter for ResponderTunNatTable {
    fn on_inbound_l3_data_packet(&self, packet: &ZCPacket) {
        if self.by_original.is_empty() {
            return;
        }
        let Ok(ip) = Ipv4Packet::new_checked(packet.payload()) else {
            return;
        };
        if ip.version() != 4
            || ip.next_header() != IpProtocol::Tcp
            || ip.more_frags()
            || ip.frag_offset() != 0
        {
            return;
        }
        let Ok(tcp) = TcpPacket::new_checked(ip.payload()) else {
            return;
        };
        let is_bare_syn = tcp.syn() && !tcp.ack() && !tcp.rst() && !tcp.fin();
        if !is_bare_syn {
            return;
        }
        // Evict closing/expired reverse-direction ownership so a replacement L3
        // connection reusing the same 4-tuple within the 10s linger window is
        // never intercepted, while preserving `by_full_tuple` for old teardown.
        let original_key = OriginalFlowKey {
            client: SocketAddrV4::new(ip.src_addr(), tcp.src_port()),
            local_service: SocketAddrV4::new(ip.dst_addr(), tcp.dst_port()),
        };
        let now = Instant::now();
        self.by_original
            .remove_if(&original_key, |_, entry| !entry.is_active(now));
    }

    fn try_rewrite_nic_packet(&self, packet: ZCPacket) -> Option<ZCPacket> {
        if self.by_full_tuple.is_empty() && self.by_original.is_empty() {
            return Some(packet);
        }

        let (src_ip, dst_ip, src_port, dst_port, is_bare_syn, is_rst, is_fin, is_pure_ack) = {
            let Ok(ip) = Ipv4Packet::new_checked(packet.payload()) else {
                return Some(packet);
            };
            if ip.version() != 4
                || ip.next_header() != IpProtocol::Tcp
                || ip.more_frags()
                || ip.frag_offset() != 0
            {
                return Some(packet);
            }
            let Ok(tcp) = TcpPacket::new_checked(ip.payload()) else {
                return Some(packet);
            };
            let is_bare_syn = tcp.syn() && !tcp.ack() && !tcp.rst() && !tcp.fin();
            let is_rst = tcp.rst();
            let is_fin = tcp.fin();
            let is_pure_ack =
                tcp.ack() && !is_bare_syn && !is_rst && !is_fin && tcp.payload().is_empty();
            (
                ip.src_addr(),
                ip.dst_addr(),
                tcp.src_port(),
                tcp.dst_port(),
                is_bare_syn,
                is_rst,
                is_fin,
                is_pure_ack,
            )
        };

        let now = Instant::now();

        // Leg 1 (Forward): responder's pre-bound local synthetic socket
        // `(local_ip:k_port -> fake_dst:slot)` rewritten to the authorized client tuple
        // `(client_vip:src_port -> local_ip:dst_port)`. Only pre-activated exact 4-tuples
        // match; initial packet on an active entry must be the expected bare SYN, and
        // closing entries never activate newly.
        let full_key = FullSyntheticKey {
            local_ip: src_ip,
            kernel_port: src_port,
            fake_dst: SocketAddrV4::new(dst_ip, dst_port),
        };
        if let Some(entry_ref) = self.by_full_tuple.get(&full_key) {
            let entry = entry_ref.value().clone();
            drop(entry_ref);
            let lifecycle = *entry.lifecycle.lock();
            if !entry.is_expired_lifecycle(lifecycle, now) {
                let allow_forward = match lifecycle {
                    NatEntryLifecycle::Active { kernel_port } if kernel_port == src_port => {
                        if entry.syn_seen.load(Ordering::Acquire) {
                            true
                        } else if is_bare_syn {
                            entry.syn_seen.store(true, Ordering::Release);
                            true
                        } else {
                            false
                        }
                    }
                    NatEntryLifecycle::Closing {
                        kernel_port,
                        expires_at,
                    } if kernel_port == src_port
                        && now < expires_at
                        && entry.syn_seen.load(Ordering::Acquire) =>
                    {
                        true
                    }
                    _ => false,
                };
                if allow_forward {
                    if is_rst {
                        entry.forward_rst_seen.store(true, Ordering::Release);
                    }
                    let class = if is_rst {
                        NicPacketClass::KeyedForwardRst {
                            generation: entry.id,
                        }
                    } else if is_fin {
                        NicPacketClass::Fin
                    } else {
                        NicPacketClass::Data
                    };
                    let receipt =
                        is_rst.then(|| (entry.rst_delivered.clone(), self.teardown_notify.clone()));
                    let outcome = self.rewrite_and_deliver_to_nic(
                        packet,
                        *entry.client.ip(),
                        entry.client.port(),
                        *entry.local_service.ip(),
                        entry.local_service.port(),
                        class,
                        receipt,
                    );
                    if is_rst {
                        match outcome {
                            NicDeliveryOutcome::Delivered | NicDeliveryOutcome::Queued => {
                                entry.rst_rejected.store(false, Ordering::Release);
                            }
                            NicDeliveryOutcome::Rejected => {
                                entry.rst_rejected.store(true, Ordering::Release);
                            }
                        }
                        self.teardown_notify.notify_waiters();
                    }
                    return None;
                }
            }
        }

        // Leg 2 (Reverse): local service reply (local_ip:dst_port -> client_vip:src_port)
        // rewritten back to the synthetic socket (fake_dst:slot -> local_ip:k_port).
        if !is_bare_syn {
            let original_key = OriginalFlowKey {
                client: SocketAddrV4::new(dst_ip, dst_port),
                local_service: SocketAddrV4::new(src_ip, src_port),
            };
            if let Some(entry_ref) = self.by_original.get(&original_key) {
                let entry = entry_ref.value().clone();
                drop(entry_ref);
                let lifecycle = *entry.lifecycle.lock();
                if !entry.is_expired_lifecycle(lifecycle, now)
                    && entry.syn_seen.load(Ordering::Acquire)
                {
                    let k_port = match lifecycle {
                        NatEntryLifecycle::Active { kernel_port }
                        | NatEntryLifecycle::Closing { kernel_port, .. } => kernel_port,
                        NatEntryLifecycle::Reserved => 0,
                    };
                    if k_port != 0 {
                        let class = if is_rst {
                            NicPacketClass::UnkeyedRst
                        } else if is_fin {
                            NicPacketClass::Fin
                        } else if is_pure_ack {
                            NicPacketClass::ReverseAck
                        } else {
                            NicPacketClass::Data
                        };
                        let receipt = is_rst.then(|| {
                            (
                                entry.reverse_rst_delivered.clone(),
                                self.teardown_notify.clone(),
                            )
                        });
                        let _ = self.rewrite_and_deliver_to_nic(
                            packet,
                            *entry.fake_dst.ip(),
                            entry.fake_dst.port(),
                            entry.local_ip,
                            k_port,
                            class,
                            receipt,
                        );
                        return None;
                    }
                }
            }
        }

        Some(packet)
    }
}

fn ipv4_inet_from_prefix(prefix: &IpPrefix) -> Option<Ipv4Inet> {
    let IpAddr::V4(address) = prefix.address else {
        return None;
    };
    Ipv4Inet::new(address, prefix.prefix_len).ok()
}

fn smoltcp_proxy_inet() -> Ipv4Inet {
    Ipv4Inet::new(Ipv4Addr::new(192, 88, 99, 254), 24)
        .expect("smoltcp proxy address must be a valid IPv4 interface")
}

fn build_tun_proxy_snapshot(
    config: &CoreInstanceRuntimeConfig,
    smoltcp_enabled: bool,
) -> ProxyRuntimeSnapshot {
    let virtual_inet = config
        .peer
        .runtime
        .core
        .routes
        .ipv4
        .as_ref()
        .and_then(ipv4_inet_from_prefix);
    ProxyRuntimeSnapshot {
        local_inet: smoltcp_enabled.then(smoltcp_proxy_inet).or(virtual_inet),
        virtual_ipv4: virtual_inet.map(|inet| inet.address()),
        no_tun: config.services.proxy.no_tun,
        enable_exit_node: config.services.proxy.enable_exit_node,
        smoltcp_enabled,
        latency_first: config.peer.flags.latency_first && !config.peer.flags.p2p_only,
    }
}

struct L4MuxTunProxyRuntime {
    peer_manager: Arc<PeerManagerCore>,
    runtime_config: CoreRuntimeConfigStore,
    pending_syns: Arc<DashMap<DeferredSynFlowKey, PendingSynEntry>>,
    smoltcp_latched: AtomicBool,
    smoltcp_enabled: AtomicBool,
}

impl L4MuxTunProxyRuntime {
    fn new(
        peer_manager: Arc<PeerManagerCore>,
        runtime_config: CoreRuntimeConfigStore,
        pending_syns: Arc<DashMap<DeferredSynFlowKey, PendingSynEntry>>,
    ) -> Self {
        Self {
            peer_manager,
            runtime_config,
            pending_syns,
            smoltcp_latched: AtomicBool::new(false),
            smoltcp_enabled: AtomicBool::new(false),
        }
    }

    fn latch_smoltcp(&self) {
        self.smoltcp_enabled.store(
            self.runtime_config.snapshot().services.proxy.force_smoltcp,
            Ordering::Release,
        );
        self.smoltcp_latched.store(true, Ordering::Release);
    }

    fn reset_smoltcp_latch(&self) {
        self.smoltcp_latched.store(false, Ordering::Release);
        self.smoltcp_enabled.store(false, Ordering::Release);
    }
}

impl ProxyRuntimeInfo for L4MuxTunProxyRuntime {
    fn proxy_runtime_snapshot(&self) -> ProxyRuntimeSnapshot {
        let cfg = self.runtime_config.snapshot();
        let smoltcp_enabled = if self.smoltcp_latched.load(Ordering::Acquire) {
            self.smoltcp_enabled.load(Ordering::Acquire)
        } else {
            cfg.services.proxy.force_smoltcp
        };
        build_tun_proxy_snapshot(cfg.as_ref(), smoltcp_enabled)
    }

    fn is_ip_local_virtual_ip(&self, ip: &IpAddr) -> bool {
        self.peer_manager.is_local_virtual_ip(ip)
    }

    fn low_memory_smoltcp(&self) -> bool {
        self.runtime_config.low_memory_smoltcp()
    }
}

impl TcpProxyRuntime for L4MuxTunProxyRuntime {
    fn should_deny_tcp_proxy(&self, _dst: SocketAddr) -> bool {
        false
    }

    fn record_tcp_proxy_connect(&self, _ctx: TcpProxyConnectContext, _socket_dst: SocketAddr) {}

    fn validate_l4_mux_syn_release(
        &self,
        src: SocketAddr,
        dst: SocketAddr,
        admission_generation: u64,
    ) -> bool {
        if admission_generation == 0 {
            return false;
        }
        let (SocketAddr::V4(src_v4), SocketAddr::V4(dst_v4)) = (src, dst) else {
            return false;
        };
        let flow_key = DeferredSynFlowKey {
            src: src_v4,
            dst: dst_v4,
        };
        self.pending_syns.get(&flow_key).is_some_and(|p| {
            p.generation == admission_generation
                && matches!(p.phase, PendingSynPhase::Releasing { stream: Some(_) })
        })
    }

    fn with_valid_l4_mux_syn_release(
        &self,
        src: SocketAddr,
        dst: SocketAddr,
        admission_generation: u64,
        f: &mut dyn FnMut() -> crate::gateway::proxy::tcp_proxy_engine::TcpProxyPacketAction,
    ) -> Option<crate::gateway::proxy::tcp_proxy_engine::TcpProxyPacketAction> {
        if admission_generation == 0 {
            return None;
        }
        let (SocketAddr::V4(src_v4), SocketAddr::V4(dst_v4)) = (src, dst) else {
            return None;
        };
        let flow_key = DeferredSynFlowKey {
            src: src_v4,
            dst: dst_v4,
        };
        let guard = self.pending_syns.get(&flow_key)?;
        if guard.generation != admission_generation
            || !matches!(guard.phase, PendingSynPhase::Releasing { stream: Some(_) })
        {
            return None;
        }
        Some(f())
    }
}

struct ReadyStreamConnector {
    pending_syns: Arc<DashMap<DeferredSynFlowKey, PendingSynEntry>>,
    engine: StdMutex<Option<Weak<TcpProxyEngine>>>,
    post_fin_drain_idle_timeout: Duration,
}

impl ReadyStreamConnector {
    #[cfg(test)]
    fn new(pending_syns: Arc<DashMap<DeferredSynFlowKey, PendingSynEntry>>) -> Self {
        Self::with_post_fin_drain_timeout(pending_syns, L4_MUX_POST_FIN_DRAIN_IDLE_TIMEOUT)
    }

    fn with_post_fin_drain_timeout(
        pending_syns: Arc<DashMap<DeferredSynFlowKey, PendingSynEntry>>,
        post_fin_drain_idle_timeout: Duration,
    ) -> Self {
        Self {
            pending_syns,
            engine: StdMutex::new(None),
            post_fin_drain_idle_timeout,
        }
    }

    fn set_engine(&self, engine: Weak<TcpProxyEngine>) {
        *self.engine.lock().unwrap() = Some(engine);
    }
}

#[async_trait]
impl TcpProxyDestinationConnector for ReadyStreamConnector {
    type DstStream = L4MuxStream;

    async fn connect(&self, src: SocketAddr, dst: SocketAddr) -> anyhow::Result<Self::DstStream> {
        anyhow::bail!(
            "ReadyStreamConnector requires connect_with_context with admission_generation for {src} -> {dst}"
        )
    }

    async fn connect_with_context(
        &self,
        ctx: TcpProxyConnectContext,
        _socket_dst: SocketAddr,
        abort_on_drop: Arc<AtomicBool>,
    ) -> anyhow::Result<Self::DstStream> {
        if ctx.admission_generation == 0 {
            anyhow::bail!(
                "missing L4Mux TUN admission generation for {} -> {}",
                ctx.src,
                ctx.real_dst
            );
        }
        let (SocketAddr::V4(src_v4), SocketAddr::V4(dst_v4)) = (ctx.src, ctx.real_dst) else {
            anyhow::bail!(
                "non-IPv4 L4Mux TUN stream for {} -> {}",
                ctx.src,
                ctx.real_dst
            );
        };
        let flow_key = DeferredSynFlowKey {
            src: src_v4,
            dst: dst_v4,
        };
        let engine_opt = self.engine.lock().unwrap().clone();
        match self.pending_syns.entry(flow_key) {
            Entry::Occupied(occ)
                if occ.get().generation == ctx.admission_generation
                    && matches!(
                        occ.get().phase,
                        PendingSynPhase::Releasing { stream: Some(_) }
                    ) =>
            {
                if let Some(engine_weak) = engine_opt {
                    let claimed = engine_weak.upgrade().is_some_and(|engine| {
                        engine.mark_generation_claimed(
                            ctx.src,
                            ctx.mapped_dst,
                            ctx.admission_generation,
                        )
                    });
                    if !claimed {
                        let entry = occ.remove();
                        entry.task_abort.abort();
                        anyhow::bail!(
                            "L4Mux TUN engine entry for {} -> {} (generation={}) was retired before stream claim",
                            ctx.src,
                            ctx.real_dst,
                            ctx.admission_generation
                        );
                    }
                }
                let mut entry = occ.remove();
                match &mut entry.phase {
                    PendingSynPhase::Releasing { stream } => stream
                        .take()
                        .map(|s| s.with_abort_on_drop(abort_on_drop))
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "L4Mux TUN stream already claimed for {} -> {}",
                                ctx.src,
                                ctx.real_dst
                            )
                        }),
                    PendingSynPhase::Dialing { .. } | PendingSynPhase::Passthrough => {
                        anyhow::bail!(
                            "L4Mux TUN stream not in Releasing phase for {} -> {}",
                            ctx.src,
                            ctx.real_dst
                        )
                    }
                }
            }
            _ => anyhow::bail!(
                "no matching pre-established L4Mux TUN stream for {} -> {} (generation={})",
                ctx.src,
                ctx.real_dst,
                ctx.admission_generation
            ),
        }
    }

    fn reset_signal(
        &self,
        stream: &Self::DstStream,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        stream.reset_waiter()
    }

    fn post_fin_drain_signal(
        &self,
        stream: &Self::DstStream,
    ) -> Option<(Pin<Box<dyn Future<Output = ()> + Send + 'static>>, Duration)> {
        Some((
            stream.lifecycle_closed_waiter(),
            self.post_fin_drain_idle_timeout,
        ))
    }

    fn proxy_mode(&self) -> TcpProxyMode {
        TcpProxyMode::L4MuxSrc
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct DeferredSynFlowKey {
    src: SocketAddrV4,
    dst: SocketAddrV4,
}

enum PendingSynPhase {
    Dialing { held_syn: ZCPacket },
    Releasing { stream: Option<L4MuxStream> },
    Passthrough,
}

struct PendingSynEntry {
    generation: u64,
    initial_syn_seq: u32,
    phase: PendingSynPhase,
    created_at: Instant,
    task_abort: AbortHandle,
}

type L4MuxTunTcpService<H> = TcpProxyService<L4MuxTunProxyRuntime, H, ReadyStreamConnector>;

/// Builds a standards-compliant RFC 9293 IPv4/TCP `RST|ACK` acknowledging an
/// inbound `SYN` when the remote L4Mux responder rejects the connection with
/// `ConnRefused` or `DeniedPolicy`.
pub(crate) fn build_syn_rst_ack_packet(
    remote_server: SocketAddrV4,
    local_client: SocketAddrV4,
    syn_seq: u32,
    my_peer_id: PeerId,
) -> ZCPacket {
    let mut raw = [0u8; IPV4_HEADER_LEN + TCP_HEADER_LEN];
    {
        let mut ip = Ipv4Packet::new_unchecked(&mut raw[..]);
        ip.set_version(4);
        ip.set_header_len(IPV4_HEADER_LEN as u8);
        ip.set_total_len((IPV4_HEADER_LEN + TCP_HEADER_LEN) as u16);
        ip.set_hop_limit(64);
        ip.set_next_header(IpProtocol::Tcp);
        ip.set_src_addr(*remote_server.ip());
        ip.set_dst_addr(*local_client.ip());
        {
            let mut tcp = TcpPacket::new_unchecked(ip.payload_mut());
            tcp.set_src_port(remote_server.port());
            tcp.set_dst_port(local_client.port());
            tcp.set_seq_number(smoltcp::wire::TcpSeqNumber(0));
            tcp.set_ack_number(smoltcp::wire::TcpSeqNumber(syn_seq.wrapping_add(1) as i32));
            tcp.set_header_len(TCP_HEADER_LEN as u8);
            tcp.set_rst(true);
            tcp.set_ack(true);
            tcp.set_window_len(0);
            tcp.fill_checksum(
                &IpAddress::Ipv4(*remote_server.ip()),
                &IpAddress::Ipv4(*local_client.ip()),
            );
        }
        ip.fill_checksum();
    }
    let mut pkt = ZCPacket::new_with_payload(&raw);
    pkt.fill_peer_manager_hdr(my_peer_id, my_peer_id, PacketType::Data as u8);
    if let Some(hdr) = pkt.mut_peer_manager_header() {
        hdr.set_no_proxy(true);
        hdr.set_not_send_to_tun(false);
    }
    pkt
}

enum LazyServiceInitState {
    Stopped,
    Idle,
    Starting {
        done_rx: tokio::sync::watch::Receiver<Option<Result<(), String>>>,
        abort_handle: AbortHandle,
    },
    Ready,
}

/// Initiator-side transparent WAN TUN TCP proxy backed by `L4MuxRuntime` and
/// `TcpProxyService(TcpProxyMode::L4MuxSrc)` using a non-blocking deferred-SYN
/// state machine so closed remote ports still produce true `ECONNREFUSED`.
pub(crate) struct L4MuxTunSource<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory + 'static,
{
    peer_manager: Arc<PeerManagerCore>,
    l4_mux: Arc<L4MuxRuntime<H>>,
    host: Arc<H>,
    socket_context: SocketContext,
    proxy_runtime: Arc<L4MuxTunProxyRuntime>,
    nic_delivery: BoundedNicDeliveryQueue,
    lifecycle_lock: tokio::sync::Mutex<()>,
    service_init: StdMutex<LazyServiceInitState>,
    service_started: AtomicBool,
    init_epoch: AtomicU64,
    service: StdMutex<Option<Arc<L4MuxTunTcpService<H>>>>,
    nic_guard: StdMutex<Option<PipelineRegistrationGuard>>,
    pending_syns: Arc<DashMap<DeferredSynFlowKey, PendingSynEntry>>,
    rejected_syns: Arc<DashMap<DeferredSynFlowKey, (u32, Instant)>>,
    next_generation: AtomicU64,
    l3_passthrough_flows: Arc<DashMap<DeferredSynFlowKey, Instant>>,
    gc_task: StdMutex<Option<AbortOnDropHandle<()>>>,
}

impl<H> L4MuxTunSource<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory + 'static,
{
    pub(crate) fn new(
        peer_manager: Arc<PeerManagerCore>,
        runtime_config: CoreRuntimeConfigStore,
        l4_mux: Arc<L4MuxRuntime<H>>,
        host: Arc<H>,
        socket_context: SocketContext,
    ) -> Arc<Self> {
        let pending_syns = Arc::new(DashMap::new());
        let proxy_runtime = Arc::new(L4MuxTunProxyRuntime::new(
            peer_manager.clone(),
            runtime_config,
            pending_syns.clone(),
        ));
        let nic_delivery = BoundedNicDeliveryQueue::new(NicDeliverySink::PeerManager(
            Arc::downgrade(&peer_manager),
        ));
        Arc::new(Self {
            peer_manager,
            l4_mux,
            host,
            socket_context,
            proxy_runtime,
            nic_delivery,
            lifecycle_lock: tokio::sync::Mutex::new(()),
            service_init: StdMutex::new(LazyServiceInitState::Stopped),
            service_started: AtomicBool::new(false),
            init_epoch: AtomicU64::new(0),
            service: StdMutex::new(None),
            nic_guard: StdMutex::new(None),
            pending_syns,
            rejected_syns: Arc::new(DashMap::new()),
            next_generation: AtomicU64::new(1),
            l3_passthrough_flows: Arc::new(DashMap::new()),
            gc_task: StdMutex::new(None),
        })
    }

    pub(crate) async fn start(self: &Arc<Self>) -> anyhow::Result<()> {
        let _lifecycle_guard = self.lifecycle_lock.lock().await;
        if self.service.lock().unwrap().is_some() {
            return Ok(());
        }
        {
            let mut state = self.service_init.lock().unwrap();
            self.init_epoch.fetch_add(1, Ordering::AcqRel);
            self.service_started.store(false, Ordering::Release);
            self.proxy_runtime.reset_smoltcp_latch();
            *state = LazyServiceInitState::Idle;
        }
        self.nic_delivery.ensure_drainer();
        let connector = Arc::new(ReadyStreamConnector::with_post_fin_drain_timeout(
            self.pending_syns.clone(),
            self.l4_mux.post_fin_drain_idle_timeout(),
        ));
        let cidr_table = Arc::new(ProxyCidrTable::from_snapshot(ProxyCidrSnapshot::default()));
        let service = TcpProxyService::new_with_socket_context(
            self.peer_manager.clone(),
            self.proxy_runtime.clone(),
            self.host.clone(),
            connector.clone(),
            cidr_table,
            self.socket_context.clone(),
        );
        connector.set_engine(Arc::downgrade(&service.engine()));
        self.service.lock().unwrap().replace(service.clone());
        service.register_peer_pipeline().await;
        let guard = self
            .peer_manager
            .add_managed_nic_packet_process_pipeline(Box::new(L4MuxTunSourceNicFilter {
                source: Arc::downgrade(self),
            }))
            .await;
        self.nic_guard.lock().unwrap().replace(guard);

        let weak = Arc::downgrade(self);
        let gc = AbortOnDropHandle::new(tokio::spawn(async move {
            let mut interval = crate::foundation::time::interval(Duration::from_secs(10));
            interval.tick().await;
            loop {
                interval.tick().await;
                let Some(source) = weak.upgrade() else {
                    break;
                };
                source.gc_expired();
            }
        }));
        self.gc_task.lock().unwrap().replace(gc);
        Ok(())
    }

    pub(crate) async fn ensure_service_started(self: &Arc<Self>) -> anyhow::Result<()> {
        if self.service_started.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut done_rx = {
            let mut state = self.service_init.lock().unwrap();
            match &*state {
                LazyServiceInitState::Ready => return Ok(()),
                LazyServiceInitState::Stopped => {
                    anyhow::bail!("L4MuxTunSource is stopped");
                }
                LazyServiceInitState::Starting { done_rx, .. } => done_rx.clone(),
                LazyServiceInitState::Idle => {
                    let Some(service) = self.service.lock().unwrap().clone() else {
                        anyhow::bail!("L4MuxTunSource service is not initialized");
                    };
                    let epoch = self.init_epoch.load(Ordering::Acquire);
                    let (done_tx, done_rx) =
                        tokio::sync::watch::channel::<Option<Result<(), String>>>(None);
                    let source_weak = Arc::downgrade(self);
                    let join_handle = tokio::spawn(async move {
                        let Some(source) = source_weak.upgrade() else {
                            let _ = done_tx.send(Some(Err("L4MuxTunSource dropped".to_string())));
                            return;
                        };
                        if source.init_epoch.load(Ordering::Acquire) != epoch {
                            let _ = done_tx.send(Some(Err("L4MuxTunSource stopped".to_string())));
                            return;
                        }
                        source.proxy_runtime.latch_smoltcp();
                        let mut final_res = service.start(false).await.map_err(|e| e.to_string());
                        let mut stop_stale_service = false;
                        {
                            let mut st = source.service_init.lock().unwrap();
                            if source.init_epoch.load(Ordering::Acquire) != epoch
                                || matches!(*st, LazyServiceInitState::Stopped)
                            {
                                source.proxy_runtime.reset_smoltcp_latch();
                                stop_stale_service = final_res.is_ok();
                                final_res =
                                    Err("L4MuxTunSource stopped during startup".to_string());
                            } else {
                                match &final_res {
                                    Ok(()) => {
                                        source.service_started.store(true, Ordering::Release);
                                        *st = LazyServiceInitState::Ready;
                                    }
                                    Err(_) => {
                                        source.proxy_runtime.reset_smoltcp_latch();
                                        *st = LazyServiceInitState::Idle;
                                    }
                                }
                            }
                        }
                        if stop_stale_service {
                            service.stop();
                        }
                        let _ = done_tx.send(Some(final_res));
                    });
                    *state = LazyServiceInitState::Starting {
                        done_rx: done_rx.clone(),
                        abort_handle: join_handle.abort_handle(),
                    };
                    done_rx
                }
            }
        };
        loop {
            if let Some(res) = done_rx.borrow().clone() {
                return res.map_err(anyhow::Error::msg);
            }
            if done_rx.changed().await.is_err() {
                if self.service_started.load(Ordering::Acquire) {
                    return Ok(());
                }
                anyhow::bail!("L4MuxTunSource startup cancelled");
            }
        }
    }

    pub(crate) fn active_connected_and_aborted_flows(&self) -> (usize, u64) {
        let Some(service) = self.service.lock().unwrap().clone() else {
            return (0, 0);
        };
        service.engine().active_connected_and_aborted_counts()
    }

    pub(crate) async fn stop(&self) {
        {
            let mut state = self.service_init.lock().unwrap();
            self.init_epoch.fetch_add(1, Ordering::AcqRel);
            self.service_started.store(false, Ordering::Release);
            self.proxy_runtime.reset_smoltcp_latch();
            let prev = std::mem::replace(&mut *state, LazyServiceInitState::Stopped);
            if let LazyServiceInitState::Starting { abort_handle, .. } = prev {
                abort_handle.abort();
            }
        }
        if let Some(guard) = self.nic_guard.lock().unwrap().take() {
            guard.close();
        }
        self.gc_task.lock().unwrap().take();
        self.nic_delivery.stop();
        let _lifecycle_guard = self.lifecycle_lock.lock().await;
        {
            let mut state = self.service_init.lock().unwrap();
            self.service_started.store(false, Ordering::Release);
            self.proxy_runtime.reset_smoltcp_latch();
            let prev = std::mem::replace(&mut *state, LazyServiceInitState::Stopped);
            if let LazyServiceInitState::Starting { abort_handle, .. } = prev {
                abort_handle.abort();
            }
        }
        let service = self.service.lock().unwrap().take();
        let pending_keys: Vec<DeferredSynFlowKey> =
            self.pending_syns.iter().map(|e| *e.key()).collect();
        for key in pending_keys {
            if let Entry::Occupied(occ) = self.pending_syns.entry(key) {
                let generation = occ.get().generation;
                if let Some(service) = &service {
                    service.engine().abort_unclaimed_flow(
                        SocketAddr::V4(key.src),
                        SocketAddr::V4(key.dst),
                        generation,
                    );
                }
                let entry = occ.remove();
                entry.task_abort.abort();
            }
        }
        self.rejected_syns.clear();
        self.l3_passthrough_flows.clear();
        if let Some(service) = service {
            service.stop_and_wait().await;
        }
    }

    fn evict_expired_pending_syns(&self, candidates: Vec<(DeferredSynFlowKey, u64)>, now: Instant) {
        let engine = self
            .service
            .lock()
            .unwrap()
            .as_ref()
            .map(|service| service.engine().clone());
        for (key, generation) in candidates {
            if let Entry::Occupied(occ) = self.pending_syns.entry(key) {
                let current = occ.get();
                if current.generation == generation
                    && !matches!(current.phase, PendingSynPhase::Passthrough)
                    && now.saturating_duration_since(current.created_at) > PENDING_SYN_TTL
                {
                    if let Some(engine) = &engine {
                        engine.abort_unclaimed_flow(
                            SocketAddr::V4(key.src),
                            SocketAddr::V4(key.dst),
                            generation,
                        );
                    }
                    let entry = occ.remove();
                    entry.task_abort.abort();
                }
            }
        }
    }

    fn gc_expired(&self) {
        let now = Instant::now();
        let expired_syns: Vec<(DeferredSynFlowKey, u64)> = self
            .pending_syns
            .iter()
            .filter_map(|e| {
                (!matches!(e.value().phase, PendingSynPhase::Passthrough)
                    && now.saturating_duration_since(e.value().created_at) > PENDING_SYN_TTL)
                    .then_some((*e.key(), e.value().generation))
            })
            .collect();
        self.evict_expired_pending_syns(expired_syns, Instant::now());
        self.rejected_syns
            .retain(|_, (_, ts)| now.saturating_duration_since(*ts) <= REJECTED_SYN_TTL);
        self.l3_passthrough_flows
            .retain(|_, ts| now.saturating_duration_since(*ts) <= L3_PASSTHROUGH_TTL);
    }

    fn record_rejected_syn(&self, key: DeferredSynFlowKey, syn_seq: u32) {
        let now = Instant::now();
        if self.rejected_syns.len() >= REJECTED_SYN_MAX_ENTRIES {
            self.rejected_syns
                .retain(|_, (_, ts)| now.saturating_duration_since(*ts) <= REJECTED_SYN_TTL);
        }
        if self.rejected_syns.len() >= REJECTED_SYN_MAX_ENTRIES
            && let Some(oldest_key) = self
                .rejected_syns
                .iter()
                .min_by_key(|entry| entry.value().1)
                .map(|entry| *entry.key())
        {
            self.rejected_syns.remove(&oldest_key);
        }
        self.rejected_syns.insert(key, (syn_seq, now));
    }

    fn matches_rejected_syn(&self, key: &DeferredSynFlowKey, syn_seq: u32) -> bool {
        let Some(entry) = self.rejected_syns.get(key) else {
            return false;
        };
        let (cached_seq, ts) = *entry;
        drop(entry);
        let now = Instant::now();
        if now.saturating_duration_since(ts) > REJECTED_SYN_TTL {
            self.rejected_syns
                .remove_if(key, |_, &(seq, t)| seq == cached_seq && t == ts);
            return false;
        }
        if cached_seq == syn_seq {
            return true;
        }
        // New ISN supersedes prior rejection on the same 4-tuple.
        self.rejected_syns
            .remove_if(key, |_, &(seq, t)| seq == cached_seq && t == ts);
        false
    }

    fn record_l3_passthrough(&self, key: DeferredSynFlowKey) {
        let now = Instant::now();
        if self.l3_passthrough_flows.len() >= L3_PASSTHROUGH_MAX_ENTRIES {
            self.l3_passthrough_flows
                .retain(|_, ts| now.saturating_duration_since(*ts) <= L3_PASSTHROUGH_TTL);
        }
        if self.l3_passthrough_flows.len() >= L3_PASSTHROUGH_MAX_ENTRIES
            && let Some(oldest_key) = self
                .l3_passthrough_flows
                .iter()
                .min_by_key(|entry| *entry.value())
                .map(|entry| *entry.key())
        {
            self.l3_passthrough_flows.remove(&oldest_key);
        }
        self.l3_passthrough_flows.insert(key, now);
    }

    fn is_l3_passthrough(&self, key: &DeferredSynFlowKey) -> bool {
        let Some(ts) = self.l3_passthrough_flows.get(key) else {
            return false;
        };
        let now = Instant::now();
        if now.saturating_duration_since(*ts) <= L3_PASSTHROUGH_TTL {
            return true;
        }
        drop(ts);
        self.l3_passthrough_flows.remove(key);
        false
    }

    fn try_restore_synthetic_listener_reply_pre_acl(&self, packet: &mut ZCPacket) -> bool {
        if !self.service_started.load(Ordering::Acquire) {
            return false;
        }
        let Some(service) = self.service.lock().unwrap().clone() else {
            return false;
        };
        let snapshot = self.proxy_runtime.proxy_runtime_snapshot();
        let engine = service.engine();
        engine.try_process_packet_from_nic(
            packet,
            TcpProxyNicContext {
                local_inet: snapshot.local_inet,
                local_port: engine.local_port(),
                my_peer_id: self.peer_manager.my_peer_id(),
            },
        )
    }

    fn try_process_nic_packet(self: &Arc<Self>, mut packet: ZCPacket) -> Option<ZCPacket> {
        let Some(service) = self.service.lock().unwrap().clone() else {
            return Some(packet);
        };
        let snapshot = self.proxy_runtime.proxy_runtime_snapshot();
        let engine = service.engine();

        // 1. Existing local NAT listener responses (src_port == local_port) pass back to local stack.
        if self.service_started.load(Ordering::Acquire)
            && engine.try_process_packet_from_nic(
                &mut packet,
                TcpProxyNicContext {
                    local_inet: snapshot.local_inet,
                    local_port: engine.local_port(),
                    my_peer_id: self.peer_manager.my_peer_id(),
                },
            )
        {
            return Some(packet);
        }

        // One-shot L3 fallback bypass: reinjected SYNs never re-enter interception even if
        // the bounded passthrough table churned concurrently.
        if packet.take_skip_tun_l4_mux_once() {
            return Some(packet);
        }

        let Some(hdr) = packet.peer_manager_header() else {
            return Some(packet);
        };
        if hdr.packet_type != PacketType::Data as u8 || hdr.is_no_proxy() {
            return Some(packet);
        }

        let (src_ip, dst_ip, src_port, dst_port, is_syn_no_ack, is_bare_syn, is_rst, syn_seq) = {
            let Ok(ip) = Ipv4Packet::new_checked(packet.payload()) else {
                return Some(packet);
            };
            if ip.version() != 4
                || ip.next_header() != IpProtocol::Tcp
                || ip.more_frags()
                || ip.frag_offset() != 0
            {
                return Some(packet);
            }
            let Ok(tcp) = TcpPacket::new_checked(ip.payload()) else {
                return Some(packet);
            };
            let is_syn_no_ack = tcp.syn() && !tcp.ack() && !tcp.rst() && !tcp.fin();
            (
                ip.src_addr(),
                ip.dst_addr(),
                tcp.src_port(),
                tcp.dst_port(),
                is_syn_no_ack,
                is_syn_no_ack && tcp.payload().is_empty(),
                tcp.rst(),
                tcp.seq_number().0 as u32,
            )
        };

        let src_v4 = SocketAddrV4::new(src_ip, src_port);
        let dst_v4 = SocketAddrV4::new(dst_ip, dst_port);
        let src_sock = SocketAddr::V4(src_v4);
        let dst_sock = SocketAddr::V4(dst_v4);
        let flow_key = DeferredSynFlowKey {
            src: src_v4,
            dst: dst_v4,
        };

        // Data-bearing SYNs (TCP Fast Open) stay on L3 so RST|ACK sequence accounting
        // never diverges from RFC 9293 SEG.LEN.
        if is_syn_no_ack && !is_bare_syn {
            engine.retire_closed_flow(src_sock, dst_sock);
            self.record_l3_passthrough(flow_key);
            return Some(packet);
        }

        // Admitted replacement L3 passthrough flows take precedence over stale
        // closing/closed TcpProxyEngine entries retained for teardown linger.
        if !is_bare_syn && self.is_l3_passthrough(&flow_key) {
            return Some(packet);
        }

        let my_peer_id = self.peer_manager.my_peer_id();

        // 2. In-flight deferred SYN ownership runs BEFORE TcpProxyEngine lookup under a single
        //    atomic `pending_syns.entry(flow_key)` shard write lock so client RST cancellation,
        //    different-ISN replacement, and ReadyStreamConnector stream claim are strictly
        //    mutually exclusive with zero TOCTOU window.
        match self.pending_syns.entry(flow_key) {
            Entry::Occupied(mut occ) => {
                if matches!(occ.get().phase, PendingSynPhase::Passthrough) {
                    drop(occ);
                    return Some(packet);
                }
                if is_rst {
                    let generation = occ.get().generation;
                    engine.abort_unclaimed_flow(src_sock, dst_sock, generation);
                    let entry = occ.remove();
                    entry.task_abort.abort();
                    drop(entry);
                    return None;
                }
                if is_bare_syn {
                    if syn_seq == occ.get().initial_syn_seq {
                        match &mut occ.get_mut().phase {
                            PendingSynPhase::Dialing { held_syn } => {
                                *held_syn = packet;
                                return None;
                            }
                            PendingSynPhase::Releasing { .. } => {
                                let generation = occ.get().generation;
                                drop(occ);
                                if engine.has_flow_for_generation(src_sock, dst_sock, generation) {
                                    packet.set_l4_mux_tun_generation(std::num::NonZeroU64::new(
                                        generation,
                                    ));
                                    if let Some(hdr) = packet.mut_peer_manager_header() {
                                        hdr.to_peer_id = my_peer_id.into();
                                        hdr.mark_l4_mux_src_modified();
                                    }
                                    return Some(packet);
                                }
                                return None;
                            }
                            PendingSynPhase::Passthrough => {
                                drop(occ);
                                return Some(packet);
                            }
                        }
                    }
                    // A new bare SYN with a different ISN supersedes the stale attempt and
                    // retires any unclaimed SynReceived/ConnectingDst engine entry from that
                    // generation while holding the pending_syns shard write lock.
                    let generation = occ.get().generation;
                    engine.abort_unclaimed_flow(src_sock, dst_sock, generation);
                    engine.retire_closed_flow(src_sock, dst_sock);
                    let entry = occ.remove();
                    entry.task_abort.abort();
                    drop(entry);
                    // Fall through to fresh admission for the replacement SYN.
                } else {
                    let is_releasing = matches!(occ.get().phase, PendingSynPhase::Releasing { .. });
                    let generation = occ.get().generation;
                    drop(occ);
                    if is_releasing
                        && engine.has_flow_for_generation(src_sock, dst_sock, generation)
                    {
                        packet.set_l4_mux_tun_generation(std::num::NonZeroU64::new(generation));
                        if let Some(hdr) = packet.mut_peer_manager_header() {
                            hdr.to_peer_id = my_peer_id.into();
                            hdr.mark_l4_mux_src_modified();
                        }
                        return Some(packet);
                    }
                    return None;
                }
            }
            Entry::Vacant(_) => {}
        }

        // 3. Established L4MuxTunSource flows forward straight to local TcpProxyService(L4MuxSrc).
        //    Retire any orphaned non-zero-generation unclaimed entry whose pending_syns owner
        //    was already removed/expired before checking engine ownership, and retrieve flow
        //    ownership + admission_generation together so delayed packets from an older generation
        //    can never affect a replacement generation on the same 4-tuple.
        engine.retire_stale_unclaimed_flow(src_sock, dst_sock, None);
        let established_generation = if is_bare_syn {
            engine.active_tcp_proxy_flow_generation(src_sock, dst_sock)
        } else {
            engine.tcp_proxy_flow_generation(src_sock, dst_sock)
        };
        if let Some(generation) = established_generation {
            packet.set_l4_mux_tun_generation(std::num::NonZeroU64::new(generation));
            if let Some(hdr) = packet.mut_peer_manager_header() {
                hdr.to_peer_id = my_peer_id.into();
                hdr.mark_l4_mux_src_modified();
            }
            return Some(packet);
        }

        // 3b. Suppress duplicate remote dials for retransmits of a recently rejected SYN.
        if is_bare_syn && self.matches_rejected_syn(&flow_key, syn_seq) {
            let rst = build_syn_rst_ack_packet(dst_v4, src_v4, syn_seq, my_peer_id);
            let _ = self.nic_delivery.deliver(rst, NicPacketClass::UnkeyedRst);
            return None;
        }

        // 4. Only new bare SYNs not cached as L3 passthrough are candidates for transparent L4Mux.
        if !is_bare_syn {
            return Some(packet);
        }
        if self.is_l3_passthrough(&flow_key) {
            engine.retire_closed_flow(src_sock, dst_sock);
            return Some(packet);
        }

        // Preserve explicit KCP/QUIC proxy flags and no-tun mode.
        let flags = self.peer_manager.flags();
        if snapshot.no_tun
            || !self.l4_mux.is_enabled()
            || flags.enable_kcp_proxy
            || flags.enable_quic_proxy
        {
            engine.retire_closed_flow(src_sock, dst_sock);
            return Some(packet);
        }

        // Both kernel TUN and --use-smoltcp only offload locally originated flows whose
        // source IP matches this node's virtual IPv4 so forwarded subnet traffic is untouched.
        if src_port == 0
            || dst_port == 0
            || Some(src_ip) != snapshot.virtual_ipv4
            || Some(dst_ip) == snapshot.virtual_ipv4
            || dst_ip.is_multicast()
            || dst_ip.is_broadcast()
        {
            engine.retire_closed_flow(src_sock, dst_sock);
            return Some(packet);
        }

        if !snapshot.smoltcp_enabled {
            let Some(local_inet) = snapshot.local_inet else {
                engine.retire_closed_flow(src_sock, dst_sock);
                return Some(packet);
            };
            if !TcpProxyEngine::supports_kernel_nat_local_inet(&local_inet)
                || TcpProxyEngine::select_fake_local_ipv4(&local_inet, |ip| {
                    self.peer_manager.has_known_peer_ipv4(ip)
                })
                .is_none()
            {
                engine.retire_closed_flow(src_sock, dst_sock);
                self.record_l3_passthrough(flow_key);
                return Some(packet);
            }
        }

        let Some(dst_peer_id) = self.peer_manager.lookup_direct_peer_id_by_ipv4(dst_ip) else {
            engine.retire_closed_flow(src_sock, dst_sock);
            self.record_l3_passthrough(flow_key);
            return Some(packet);
        };
        if dst_peer_id == my_peer_id {
            engine.retire_closed_flow(src_sock, dst_sock);
            return Some(packet);
        }

        let Some(pinned_conn_id) = self.peer_manager.active_tun_l4_mux_eligibility(dst_peer_id)
        else {
            engine.retire_closed_flow(src_sock, dst_sock);
            self.record_l3_passthrough(flow_key);
            return Some(packet);
        };

        if self.pending_syns.len() >= PENDING_SYN_MAX_ENTRIES {
            engine.retire_closed_flow(src_sock, dst_sock);
            self.record_l3_passthrough(flow_key);
            return Some(packet);
        }

        self.l3_passthrough_flows.remove(&flow_key);

        let start_tx = match self.pending_syns.entry(flow_key) {
            Entry::Vacant(vacant) => {
                let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
                let source = self.clone();
                let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
                let task_abort = tokio::spawn(async move {
                    if start_rx.await.is_err() {
                        return;
                    }
                    let connect_res = match source.ensure_service_started().await {
                        Ok(()) => {
                            source
                                .l4_mux
                                .connect_tcp_tun(dst_peer_id, pinned_conn_id, src_v4, dst_v4)
                                .await
                        }
                        Err(err) => Err(L4MuxConnectError::FallbackEligible {
                            reason: err.to_string(),
                            cache_backoff: false,
                        }),
                    };

                    match connect_res {
                        Ok(mux_stream) => {
                            let held_syn = {
                                let Some(mut pending) = source.pending_syns.get_mut(&flow_key)
                                else {
                                    drop(mux_stream);
                                    return;
                                };
                                if pending.generation != generation
                                    || !matches!(pending.phase, PendingSynPhase::Dialing { .. })
                                {
                                    drop(mux_stream);
                                    return;
                                }
                                let prev = std::mem::replace(
                                    &mut pending.phase,
                                    PendingSynPhase::Releasing {
                                        stream: Some(mux_stream),
                                    },
                                );
                                pending.created_at = Instant::now();
                                match prev {
                                    PendingSynPhase::Dialing { held_syn } => held_syn,
                                    PendingSynPhase::Releasing { .. }
                                    | PendingSynPhase::Passthrough => unreachable!(),
                                }
                            };
                            let mut held_syn = held_syn;
                            held_syn
                                .set_l4_mux_tun_generation(std::num::NonZeroU64::new(generation));
                            held_syn.fill_peer_manager_hdr(
                                my_peer_id,
                                my_peer_id,
                                PacketType::DataWithL4MuxSrcModified as u8,
                            );
                            if let Err(err) = source
                                .peer_manager
                                .local_packet_sender()
                                .send(held_syn)
                                .await
                            {
                                tracing::debug!(
                                    ?err,
                                    ?flow_key,
                                    "failed to release deferred L4Mux SYN"
                                );
                                source
                                    .pending_syns
                                    .remove_if(&flow_key, |_, p| p.generation == generation);
                                if let Some(service) = source.service.lock().unwrap().clone() {
                                    service
                                        .engine()
                                        .abort_unclaimed_flow(src_sock, dst_sock, generation);
                                }
                            }
                        }
                        Err(
                            L4MuxConnectError::ConnRefused(_)
                            | L4MuxConnectError::DeniedPolicy(_)
                            | L4MuxConnectError::Transport(_)
                            | L4MuxConnectError::DeadlineExceeded(_),
                        ) => {
                            // Reject explicitly (or on post-SYN transport/deadline error where the
                            // responder may have already dialed) instead of replaying SYN onto L3
                            // and risking competing duplicate connections to the same service.
                            let initial_syn_seq =
                                source.pending_syns.get(&flow_key).and_then(|p| {
                                    (p.generation == generation).then_some(p.initial_syn_seq)
                                });
                            if let Some(initial_syn_seq) = initial_syn_seq {
                                source.record_rejected_syn(flow_key, initial_syn_seq);
                                if source
                                    .pending_syns
                                    .remove_if(&flow_key, |_, p| p.generation == generation)
                                    .is_some()
                                {
                                    let rst = build_syn_rst_ack_packet(
                                        dst_v4,
                                        src_v4,
                                        initial_syn_seq,
                                        my_peer_id,
                                    );
                                    let _ = source
                                        .nic_delivery
                                        .deliver(rst, NicPacketClass::UnkeyedRst);
                                } else {
                                    source.rejected_syns.remove_if(&flow_key, |_, (seq, _)| {
                                        *seq == initial_syn_seq
                                    });
                                }
                            }
                        }
                        Err(L4MuxConnectError::FallbackEligible { .. }) => {
                            // Only failures guaranteed to precede remote service dial replay onto L3.
                            // Transition to terminal `Passthrough` phase BEFORE publishing
                            // `record_l3_passthrough` so concurrent SYN retransmits pass straight
                            // to L3 and can never reserve a competing L4Mux dial on the same tuple.
                            let held_syn = {
                                source.pending_syns.get_mut(&flow_key).and_then(|mut p| {
                                    if p.generation != generation
                                        || !matches!(p.phase, PendingSynPhase::Dialing { .. })
                                    {
                                        return None;
                                    }
                                    let prev = std::mem::replace(
                                        &mut p.phase,
                                        PendingSynPhase::Passthrough,
                                    );
                                    p.created_at = Instant::now();
                                    match prev {
                                        PendingSynPhase::Dialing { held_syn } => Some(held_syn),
                                        PendingSynPhase::Releasing { .. }
                                        | PendingSynPhase::Passthrough => None,
                                    }
                                })
                            };
                            if let Some(mut held_syn) = held_syn {
                                if let Some(service) = source.service.lock().unwrap().clone() {
                                    service.engine().retire_closed_flow(src_sock, dst_sock);
                                }
                                source.record_l3_passthrough(flow_key);
                                source.pending_syns.remove_if(&flow_key, |_, p| {
                                    p.generation == generation
                                        && matches!(p.phase, PendingSynPhase::Passthrough)
                                });
                                held_syn.fill_peer_manager_hdr(
                                    my_peer_id,
                                    0,
                                    PacketType::Data as u8,
                                );
                                held_syn.set_skip_tun_l4_mux_once(true);
                                if let Err(err) = source
                                    .peer_manager
                                    .send_msg_by_ip(held_syn, IpAddr::V4(dst_ip), false)
                                    .await
                                {
                                    tracing::debug!(
                                        ?err,
                                        ?flow_key,
                                        "failed to re-inject deferred L4Mux SYN onto L3"
                                    );
                                }
                            }
                        }
                    }
                })
                .abort_handle();

                vacant.insert(PendingSynEntry {
                    generation,
                    initial_syn_seq: syn_seq,
                    phase: PendingSynPhase::Dialing { held_syn: packet },
                    created_at: Instant::now(),
                    task_abort,
                });
                start_tx
            }
            Entry::Occupied(_) => {
                return None;
            }
        };
        let _ = start_tx.send(());
        None
    }
}

struct L4MuxTunSourceNicFilter<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory + 'static,
{
    source: Weak<L4MuxTunSource<H>>,
}

#[async_trait]
impl<H> NicPacketFilter for L4MuxTunSourceNicFilter<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory + 'static,
{
    fn try_restore_synthetic_listener_reply_pre_acl(&self, data: &mut ZCPacket) -> bool {
        self.source
            .upgrade()
            .is_some_and(|source| source.try_restore_synthetic_listener_reply_pre_acl(data))
    }

    async fn try_process_packet_from_nic(&self, packet: ZCPacket) -> Option<ZCPacket> {
        let Some(source) = self.source.upgrade() else {
            return Some(packet);
        };
        source.try_process_nic_packet(packet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        peers::{conn::peer_conn::PeerConnId, context::PeerContextEvent},
        proto::common::PeerFeatureFlag,
    };
    use easytier_proto::acl::Protocol;
    use tokio::sync::mpsc;

    struct DummyNicPeerPort {
        nic_tx: mpsc::UnboundedSender<ZCPacket>,
    }

    #[async_trait]
    impl super::super::stream::L4MuxTransport for DummyNicPeerPort {
        async fn send_l4_mux_packet(
            &self,
            _dst_peer_id: PeerId,
            _is_exit_node: bool,
            _reliable: bool,
            packet: ZCPacket,
        ) -> anyhow::Result<()> {
            let _ = self.nic_tx.send(packet);
            Ok(())
        }

        fn try_send_l4_mux_packet(
            &self,
            _dst_peer_id: PeerId,
            _is_exit_node: bool,
            packet: ZCPacket,
        ) -> anyhow::Result<()> {
            let _ = self.nic_tx.send(packet);
            Ok(())
        }
    }

    #[async_trait]
    impl L4MuxPeerPort for DummyNicPeerPort {
        fn my_peer_id(&self) -> Option<PeerId> {
            Some(2)
        }
        fn is_exit_node_enabled(&self) -> bool {
            false
        }
        fn local_ipv4(&self) -> Option<Ipv4Inet> {
            Some("198.51.100.2/24".parse().unwrap())
        }
        fn local_ipv6(&self) -> Option<cidr::Ipv6Inet> {
            None
        }
        fn is_local_virtual_ip(&self, ip: &IpAddr) -> bool {
            *ip == IpAddr::V4(Ipv4Addr::new(198, 51, 100, 2))
        }
        fn feature_flags(&self) -> Option<PeerFeatureFlag> {
            None
        }
        fn peer_has_reliable_direct_conn(&self, _peer_id: PeerId) -> bool {
            true
        }
        async fn peer_supports_l4_mux(&self, _peer_id: PeerId) -> bool {
            true
        }
        fn peer_has_live_conns(&self, _peer_id: PeerId) -> bool {
            true
        }
        fn peer_has_open_conn(&self, _peer_id: PeerId, _conn_id: PeerConnId) -> bool {
            true
        }
        async fn get_msg_dst_peer(&self, _addr: &IpAddr) -> (Vec<PeerId>, bool) {
            (Vec::new(), false)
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
        fn try_send_to_nic(
            &self,
            packet: ZCPacket,
        ) -> Result<(), tokio::sync::mpsc::error::TrySendError<ZCPacket>> {
            self.nic_tx
                .send(packet)
                .map_err(|err| tokio::sync::mpsc::error::TrySendError::Closed(err.0))
        }
        async fn send_to_nic(&self, packet: ZCPacket) -> bool {
            self.nic_tx.send(packet).is_ok()
        }
    }

    struct BoundedNicPeerPort {
        nic_tx: mpsc::Sender<ZCPacket>,
    }

    #[async_trait]
    impl super::super::stream::L4MuxTransport for BoundedNicPeerPort {
        async fn send_l4_mux_packet(
            &self,
            _dst_peer_id: PeerId,
            _is_exit_node: bool,
            _reliable: bool,
            _packet: ZCPacket,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn try_send_l4_mux_packet(
            &self,
            _dst_peer_id: PeerId,
            _is_exit_node: bool,
            _packet: ZCPacket,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[async_trait]
    impl L4MuxPeerPort for BoundedNicPeerPort {
        fn my_peer_id(&self) -> Option<PeerId> {
            Some(2)
        }
        fn is_exit_node_enabled(&self) -> bool {
            false
        }
        fn local_ipv4(&self) -> Option<Ipv4Inet> {
            Some("198.51.100.2/24".parse().unwrap())
        }
        fn local_ipv6(&self) -> Option<cidr::Ipv6Inet> {
            None
        }
        fn is_local_virtual_ip(&self, ip: &IpAddr) -> bool {
            *ip == IpAddr::V4(Ipv4Addr::new(198, 51, 100, 2))
        }
        fn feature_flags(&self) -> Option<PeerFeatureFlag> {
            None
        }
        fn peer_has_reliable_direct_conn(&self, _peer_id: PeerId) -> bool {
            true
        }
        async fn peer_supports_l4_mux(&self, _peer_id: PeerId) -> bool {
            true
        }
        fn peer_has_live_conns(&self, _peer_id: PeerId) -> bool {
            true
        }
        fn peer_has_open_conn(&self, _peer_id: PeerId, _conn_id: PeerConnId) -> bool {
            true
        }
        async fn get_msg_dst_peer(&self, _addr: &IpAddr) -> (Vec<PeerId>, bool) {
            (Vec::new(), false)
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
        fn try_send_to_nic(
            &self,
            packet: ZCPacket,
        ) -> Result<(), tokio::sync::mpsc::error::TrySendError<ZCPacket>> {
            self.nic_tx.try_send(packet)
        }
        async fn send_to_nic(&self, packet: ZCPacket) -> bool {
            self.nic_tx.send(packet).await.is_ok()
        }
    }

    fn make_tcp_pkt_flags_with_payload(
        src: SocketAddrV4,
        dst: SocketAddrV4,
        syn: bool,
        ack: bool,
        rst: bool,
        fin: bool,
        payload: &[u8],
    ) -> ZCPacket {
        let total_len = IPV4_HEADER_LEN + TCP_HEADER_LEN + payload.len();
        let mut raw = vec![0u8; total_len];
        {
            let mut ip = Ipv4Packet::new_unchecked(&mut raw[..]);
            ip.set_version(4);
            ip.set_header_len(IPV4_HEADER_LEN as u8);
            ip.set_total_len(total_len as u16);
            ip.set_hop_limit(64);
            ip.set_next_header(IpProtocol::Tcp);
            ip.set_src_addr(*src.ip());
            ip.set_dst_addr(*dst.ip());
            {
                let mut tcp = TcpPacket::new_unchecked(ip.payload_mut());
                tcp.set_src_port(src.port());
                tcp.set_dst_port(dst.port());
                tcp.set_header_len(TCP_HEADER_LEN as u8);
                tcp.set_syn(syn);
                tcp.set_ack(ack);
                tcp.set_rst(rst);
                tcp.set_fin(fin);
                tcp.payload_mut().copy_from_slice(payload);
                tcp.fill_checksum(&IpAddress::Ipv4(*src.ip()), &IpAddress::Ipv4(*dst.ip()));
            }
            ip.fill_checksum();
        }
        let mut pkt = ZCPacket::new_with_payload(&raw);
        pkt.fill_peer_manager_hdr(2, 0, PacketType::Data as u8);
        pkt
    }

    fn make_tcp_pkt_flags(
        src: SocketAddrV4,
        dst: SocketAddrV4,
        syn: bool,
        ack: bool,
        rst: bool,
        fin: bool,
    ) -> ZCPacket {
        make_tcp_pkt_flags_with_payload(src, dst, syn, ack, rst, fin, &[])
    }

    fn make_tcp_pkt(src: SocketAddrV4, dst: SocketAddrV4, syn: bool, ack: bool) -> ZCPacket {
        let mut raw = [0u8; IPV4_HEADER_LEN + TCP_HEADER_LEN];
        {
            let mut ip = Ipv4Packet::new_unchecked(&mut raw[..]);
            ip.set_version(4);
            ip.set_header_len(IPV4_HEADER_LEN as u8);
            ip.set_total_len((IPV4_HEADER_LEN + TCP_HEADER_LEN) as u16);
            ip.set_hop_limit(64);
            ip.set_next_header(IpProtocol::Tcp);
            ip.set_src_addr(*src.ip());
            ip.set_dst_addr(*dst.ip());
            {
                let mut tcp = TcpPacket::new_unchecked(ip.payload_mut());
                tcp.set_src_port(src.port());
                tcp.set_dst_port(dst.port());
                tcp.set_header_len(TCP_HEADER_LEN as u8);
                tcp.set_syn(syn);
                tcp.set_ack(ack);
                tcp.fill_checksum(&IpAddress::Ipv4(*src.ip()), &IpAddress::Ipv4(*dst.ip()));
            }
            ip.fill_checksum();
        }
        let mut pkt = ZCPacket::new_with_payload(&raw);
        pkt.fill_peer_manager_hdr(2, 0, PacketType::Data as u8);
        pkt
    }

    #[test]
    fn responder_tun_nat_rewrites_forward_and_reverse_legs_preserving_client_vip() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let table = ResponderTunNatTable::new(Arc::new(DummyNicPeerPort { nic_tx: tx }));
        let local_ip: Ipv4Addr = "198.51.100.2".parse().unwrap();
        let client: SocketAddrV4 = "198.51.100.1:54321".parse().unwrap();
        let service: SocketAddrV4 = "198.51.100.2:1111".parse().unwrap();
        let fake_ip: Ipv4Addr = "198.51.100.254".parse().unwrap();

        let lease = table
            .reserve(10, local_ip, client, service, fake_ip)
            .expect("reserve lease");
        let SocketAddr::V4(fake_dst) = lease.fake_dst_addr() else {
            unreachable!();
        };

        // Duplicate active reservation for same 4-tuple must fail cleanly.
        assert!(
            table
                .reserve(10, local_ip, client, service, fake_ip)
                .is_none()
        );

        // Before pre-connect local port activation, wire packets MUST pass untouched (never
        // hijacked by an unrelated local socket targeting the same synthetic destination).
        let premature_syn = make_tcp_pkt(SocketAddrV4::new(local_ip, 49152), fake_dst, true, false);
        assert!(table.try_rewrite_nic_packet(premature_syn).is_some());
        assert!(rx.try_recv().is_err());

        // Pre-bind activation registers the exact 4-tuple (local_ip, 49152, fake_dst).
        assert!(lease.activate_bound_port(49152));
        assert!(!lease.activate_bound_port(49153));

        // Different source port (49153) or non-SYN before initial bare SYN MUST pass untouched.
        let wrong_port_syn =
            make_tcp_pkt(SocketAddrV4::new(local_ip, 49153), fake_dst, true, false);
        assert!(table.try_rewrite_nic_packet(wrong_port_syn).is_some());
        let pre_syn_ack = make_tcp_pkt(SocketAddrV4::new(local_ip, 49152), fake_dst, false, true);
        assert!(table.try_rewrite_nic_packet(pre_syn_ack).is_some());

        // Forward leg: kernel synthetic socket -> fake_dst becomes client -> service.
        let synthetic_syn = make_tcp_pkt(SocketAddrV4::new(local_ip, 49152), fake_dst, true, false);
        assert!(table.try_rewrite_nic_packet(synthetic_syn).is_none());
        let delivered_syn = rx.try_recv().expect("rewritten forward SYN");
        let ip = Ipv4Packet::new_checked(delivered_syn.payload()).unwrap();
        let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
        assert_eq!(ip.src_addr(), *client.ip());
        assert_eq!(ip.dst_addr(), *service.ip());
        assert_eq!(tcp.src_port(), client.port());
        assert_eq!(tcp.dst_port(), service.port());
        assert!(ip.verify_checksum());
        assert!(tcp.verify_checksum(
            &IpAddress::Ipv4(ip.src_addr()),
            &IpAddress::Ipv4(ip.dst_addr())
        ));

        // Reverse leg: local service SYN|ACK -> client becomes fake_dst -> local_ip:49152.
        let server_syn_ack = make_tcp_pkt(service, client, true, true);
        assert!(table.try_rewrite_nic_packet(server_syn_ack).is_none());
        let delivered_reply = rx.try_recv().expect("rewritten reverse SYN|ACK");
        let ip = Ipv4Packet::new_checked(delivered_reply.payload()).unwrap();
        let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
        assert_eq!(ip.src_addr(), *fake_dst.ip());
        assert_eq!(ip.dst_addr(), local_ip);
        assert_eq!(tcp.src_port(), fake_dst.port());
        assert_eq!(tcp.dst_port(), 49152);
        assert!(ip.verify_checksum());
        assert!(tcp.verify_checksum(
            &IpAddress::Ipv4(ip.src_addr()),
            &IpAddress::Ipv4(ip.dst_addr())
        ));

        // Unrelated outbound packet passes untouched.
        let unrelated = make_tcp_pkt(
            SocketAddrV4::new(local_ip, 40000),
            "198.51.100.9:80".parse().unwrap(),
            true,
            false,
        );
        assert!(table.try_rewrite_nic_packet(unrelated).is_some());

        // Dropping the lease moves entry to Closing linger while allowing immediate 4-tuple reuse.
        drop(lease);
        let replacement = table
            .reserve(10, local_ip, client, service, fake_ip)
            .expect("replacement lease allowed during closing linger");
        assert_ne!(replacement.fake_dst_addr(), SocketAddr::V4(fake_dst));

        // Dropping an unactivated lease cleans it up immediately and never activates on closing.
        let SocketAddr::V4(repl_fake) = replacement.fake_dst_addr() else {
            unreachable!();
        };
        drop(replacement);
        let stale_syn = make_tcp_pkt(SocketAddrV4::new(local_ip, 49160), repl_fake, true, false);
        assert!(table.try_rewrite_nic_packet(stale_syn).is_some());
    }

    #[test]
    fn zc_packet_skip_tun_l4_mux_once_survives_hdr_fill_and_clears_on_take() {
        let mut pkt = make_tcp_pkt(
            "198.51.100.1:45000".parse().unwrap(),
            "198.51.100.2:443".parse().unwrap(),
            true,
            false,
        );
        pkt.set_skip_tun_l4_mux_once(true);
        pkt.fill_peer_manager_hdr(1, 0, PacketType::Data as u8);
        assert!(pkt.take_skip_tun_l4_mux_once());
        assert!(!pkt.take_skip_tun_l4_mux_once());
    }

    #[test]
    fn syn_rst_ack_builder_produces_valid_rfc9293_reset() {
        let server: SocketAddrV4 = "198.51.100.2:19999".parse().unwrap();
        let client: SocketAddrV4 = "198.51.100.1:51234".parse().unwrap();
        let pkt = build_syn_rst_ack_packet(server, client, 0x1234_5678, 1);
        let ip = Ipv4Packet::new_checked(pkt.payload()).unwrap();
        let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
        assert_eq!(ip.src_addr(), *server.ip());
        assert_eq!(ip.dst_addr(), *client.ip());
        assert_eq!(tcp.src_port(), server.port());
        assert_eq!(tcp.dst_port(), client.port());
        assert_eq!(tcp.seq_number().0, 0);
        assert_eq!(tcp.ack_number().0 as u32, 0x1234_5679);
        assert!(tcp.rst());
        assert!(tcp.ack());
        assert!(ip.verify_checksum());
        assert!(tcp.verify_checksum(
            &IpAddress::Ipv4(ip.src_addr()),
            &IpAddress::Ipv4(ip.dst_addr())
        ));
    }

    #[test]
    fn responder_tun_nat_remove_peer_retains_closing_linger_and_l3_syn_evicts_original() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let table = ResponderTunNatTable::new(Arc::new(DummyNicPeerPort { nic_tx: tx }));
        let local_ip: Ipv4Addr = "198.51.100.2".parse().unwrap();
        let client: SocketAddrV4 = "198.51.100.1:54321".parse().unwrap();
        let service: SocketAddrV4 = "198.51.100.2:1111".parse().unwrap();
        let fake_ip: Ipv4Addr = "198.51.100.254".parse().unwrap();

        let lease = table
            .reserve(10, local_ip, client, service, fake_ip)
            .expect("reserve lease");
        let SocketAddr::V4(fake_dst) = lease.fake_dst_addr() else {
            unreachable!();
        };
        assert!(lease.activate_bound_port(49152));

        // Initial SYN activates syn_seen.
        let syn = make_tcp_pkt(SocketAddrV4::new(local_ip, 49152), fake_dst, true, false);
        assert!(table.try_rewrite_nic_packet(syn).is_none());
        let _ = rx.try_recv().expect("rewritten forward SYN");

        // Peer disconnect transitions active entries to Closing linger rather than wiping
        // reverse-NAT indices immediately, so the synthetic socket's abortive RST translates.
        table.remove_peer(10);
        let synthetic_rst = make_tcp_pkt_flags(
            SocketAddrV4::new(local_ip, 49152),
            fake_dst,
            false,
            false,
            true,
            false,
        );
        assert!(table.try_rewrite_nic_packet(synthetic_rst).is_none());
        let delivered_rst = rx
            .try_recv()
            .expect("synthetic RST must still translate after remove_peer");
        let ip = Ipv4Packet::new_checked(delivered_rst.payload()).unwrap();
        let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
        assert_eq!(ip.src_addr(), *client.ip());
        assert_eq!(ip.dst_addr(), *service.ip());
        assert_eq!(tcp.src_port(), client.port());
        assert_eq!(tcp.dst_port(), service.port());
        assert!(tcp.rst());

        // Replacement inbound L3 bare SYN reusing the same 4-tuple evicts the Closing
        // reverse-direction mapping so the local service's SYN|ACK passes through on L3,
        // while keeping by_full_tuple intact for any remaining old synthetic teardown.
        let l3_replacement_syn = make_tcp_pkt(client, service, true, false);
        table.on_inbound_l3_data_packet(&l3_replacement_syn);

        let replacement_syn_ack = make_tcp_pkt(service, client, true, true);
        assert!(
            table.try_rewrite_nic_packet(replacement_syn_ack).is_some(),
            "replacement L3 service reply must not be hijacked by closing NAT entry"
        );
        let late_synthetic_rst = make_tcp_pkt_flags(
            SocketAddrV4::new(local_ip, 49152),
            fake_dst,
            false,
            false,
            true,
            false,
        );
        assert!(table.try_rewrite_nic_packet(late_synthetic_rst).is_none());
        let _ = rx
            .try_recv()
            .expect("old synthetic full-tuple teardown stays intact");
        drop(lease);
    }

    #[tokio::test]
    async fn responder_tun_nat_bounded_nic_queue_preserves_teardown_under_saturation() {
        let (tx, mut rx) = mpsc::channel(1);
        let port = Arc::new(BoundedNicPeerPort { nic_tx: tx });
        let table = ResponderTunNatTable::new(port);
        let local_ip: Ipv4Addr = "198.51.100.2".parse().unwrap();
        let service: SocketAddrV4 = "198.51.100.2:1111".parse().unwrap();
        let fake_ip: Ipv4Addr = "198.51.100.254".parse().unwrap();

        // Reserve and activate 128 established responder NAT entries (exceeding the legacy
        // 64-slot teardown reserve) and drain their SYNs so syn_seen=true on all 128 entries.
        const SIMULTANEOUS_TEARDOWNS: usize = 128;
        let mut leases = Vec::with_capacity(SIMULTANEOUS_TEARDOWNS);
        let mut endpoints = Vec::with_capacity(SIMULTANEOUS_TEARDOWNS);
        for i in 0..SIMULTANEOUS_TEARDOWNS {
            let client = SocketAddrV4::new("198.51.100.1".parse().unwrap(), 55_000 + i as u16);
            let kport = 49_200 + i as u16;
            let lease = table
                .reserve(10, local_ip, client, service, fake_ip)
                .expect("reserve lease");
            let SocketAddr::V4(fake_dst) = lease.fake_dst_addr() else {
                unreachable!();
            };
            assert!(lease.activate_bound_port(kport));
            let syn = make_tcp_pkt(SocketAddrV4::new(local_ip, kport), fake_dst, true, false);
            assert!(table.try_rewrite_nic_packet(syn).is_none());
            let _ = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("initial SYN must drain")
                .expect("NIC receiver open");
            leases.push(lease);
            endpoints.push((kport, fake_dst));
        }

        // Fill the 1-slot NIC channel + entire 256-slot data queue + 16 excess data packets
        // while NIC receiver remains completely unread.
        let (kport0, fake_dst0) = endpoints[0];
        let fill_one = make_tcp_pkt(SocketAddrV4::new(local_ip, kport0), fake_dst0, false, true);
        assert!(table.try_rewrite_nic_packet(fill_one).is_none());
        for _ in 0..(NIC_DELIVERY_DATA_CAP + 16) {
            let ack = make_tcp_pkt(SocketAddrV4::new(local_ip, kport0), fake_dst0, false, true);
            assert!(table.try_rewrite_nic_packet(ack).is_none());
        }
        let drops_after_data = table.nic_delivery.drop_count();
        assert!(
            drops_after_data >= 16,
            "excess data packets above DATA_CAP must be counted in drops"
        );

        // Reverse-leg pure TCP ACK (e.g. window-opening update from local service to synthetic
        // host socket) MUST use the dedicated ReverseAck reserve rather than being tail-dropped
        // when forward NIC_DELIVERY_DATA_CAP is saturated.
        let client0 = SocketAddrV4::new("198.51.100.1".parse().unwrap(), 55_000);
        let rev_pure_ack = make_tcp_pkt(service, client0, false, true);
        assert!(table.try_rewrite_nic_packet(rev_pure_ack).is_none());
        assert_eq!(
            table.nic_delivery.drop_count(),
            drops_after_data,
            "reverse-leg pure TCP ACK must not be dropped when forward data queue is saturated"
        );

        // Flood bidirectional FIN traffic (including payload-bearing FINs) and FIN
        // retransmissions exceeding NIC_DELIVERY_FIN_CAP while NIC egress remains completely
        // unread. FIN saturation MUST NOT consume a single keyed forward-RST slot!
        let mut payload_fin_sent_clients = HashSet::new();
        for (i, &(kport, fake_dst)) in endpoints.iter().enumerate() {
            let client = SocketAddrV4::new("198.51.100.1".parse().unwrap(), 55_000 + i as u16);
            // Forward payload-bearing FIN on every entry.
            let fwd_fin = make_tcp_pkt_flags_with_payload(
                SocketAddrV4::new(local_ip, kport),
                fake_dst,
                false,
                true,
                false,
                true,
                b"tail",
            );
            assert!(table.try_rewrite_nic_packet(fwd_fin).is_none());
            payload_fin_sent_clients.insert(client.port());
            // Reverse service-side FIN on every entry.
            let rev_fin = make_tcp_pkt_flags(service, client, false, true, false, true);
            assert!(table.try_rewrite_nic_packet(rev_fin).is_none());
        }
        // Saturate the remaining NIC_DELIVERY_FIN_CAP + 64 excess FIN retransmissions.
        let remaining_fin_flood = (NIC_DELIVERY_FIN_CAP - SIMULTANEOUS_TEARDOWNS * 2) + 64;
        for _ in 0..remaining_fin_flood {
            let client0 = SocketAddrV4::new("198.51.100.1".parse().unwrap(), 55_000);
            let rev_fin_retx = make_tcp_pkt_flags(service, client0, false, true, false, true);
            assert!(table.try_rewrite_nic_packet(rev_fin_retx).is_none());
        }
        let drops_after_fin_flood = table.nic_delivery.drop_count();
        assert!(
            drops_after_fin_flood >= drops_after_data + 64,
            "excess FIN retransmissions above NIC_DELIVERY_FIN_CAP must drop independently of RST reserve"
        );

        // Emit 128 simultaneous forward-leg teardown RSTs (plus a duplicate RST per entry)
        // while NIC egress, all 256 data slots, AND all 4,096 FIN slots are completely full.
        for &(kport, fake_dst) in &endpoints {
            for _ in 0..2 {
                let rst = make_tcp_pkt_flags(
                    SocketAddrV4::new(local_ip, kport),
                    fake_dst,
                    false,
                    false,
                    true,
                    false,
                );
                assert!(table.try_rewrite_nic_packet(rst).is_none());
            }
        }
        assert_eq!(
            table.nic_delivery.drop_count(),
            drops_after_fin_flood,
            "128 simultaneous keyed forward RSTs (and duplicate retries) must be admitted without any drop even after FIN saturation"
        );

        // Before the NIC receiver drains, drain_teardown MUST report TimedOut (NOT Complete!).
        assert_eq!(
            table.drain_teardown(Duration::from_millis(20)).await,
            TeardownDrainResult::TimedOut {
                pending_rsts: SIMULTANEOUS_TEARDOWNS,
            },
            "queued-but-undelivered RSTs must never be recorded as drained"
        );

        // Drain the NIC receiver and verify strict FIFO ordering: every entry's payload-bearing
        // forward FIN arrives BEFORE its forward RST, and ALL 128 forward RSTs cross the boundary.
        let expected_total =
            1 + NIC_DELIVERY_DATA_CAP + 1 + NIC_DELIVERY_FIN_CAP + SIMULTANEOUS_TEARDOWNS;
        let mut received = 0usize;
        let mut rst_count = 0usize;
        let mut reverse_ack_seen = false;
        let mut payload_fin_seen = HashSet::new();
        let mut rst_seen_before_fin = false;
        while received < expected_total {
            let pkt = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("NIC receiver timed out before draining all queued packets")
                .expect("NIC channel closed unexpectedly");
            received += 1;
            let ip = Ipv4Packet::new_checked(pkt.payload()).unwrap();
            let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
            if ip.src_addr() == *fake_dst0.ip()
                && tcp.src_port() == fake_dst0.port()
                && ip.dst_addr() == local_ip
                && tcp.dst_port() == kport0
                && tcp.ack()
                && !tcp.fin()
                && !tcp.rst()
                && tcp.payload().is_empty()
            {
                reverse_ack_seen = true;
            }
            if ip.dst_addr() == *service.ip() && tcp.dst_port() == service.port() {
                if tcp.fin() && tcp.payload() == b"tail" {
                    payload_fin_seen.insert(tcp.src_port());
                }
                if tcp.rst() {
                    if !payload_fin_seen.contains(&tcp.src_port()) {
                        rst_seen_before_fin = true;
                    }
                    rst_count += 1;
                }
            }
        }
        assert!(
            reverse_ack_seen,
            "reverse-leg pure TCP ACK admitted under forward data saturation must drain intact"
        );
        assert_eq!(payload_fin_seen, payload_fin_sent_clients);
        assert!(
            !rst_seen_before_fin,
            "strict FIFO ordering violated: RST overtook preceding payload-bearing FIN"
        );
        assert_eq!(rst_count, SIMULTANEOUS_TEARDOWNS);
        assert_eq!(
            table.drain_teardown(Duration::from_secs(1)).await,
            TeardownDrainResult::Complete,
            "drain_teardown must report Complete once all 128 RSTs cross host NIC egress"
        );

        // Verify closed-sink rejection is explicitly distinguished from Complete/TimedOut.
        let client_rej = SocketAddrV4::new("198.51.100.1".parse().unwrap(), 56_000);
        let lease_rej = table
            .reserve(10, local_ip, client_rej, service, fake_ip)
            .expect("reserve rejection lease");
        let SocketAddr::V4(fake_dst_rej) = lease_rej.fake_dst_addr() else {
            unreachable!();
        };
        assert!(lease_rej.activate_bound_port(50_000));
        let syn_rej = make_tcp_pkt(
            SocketAddrV4::new(local_ip, 50_000),
            fake_dst_rej,
            true,
            false,
        );
        assert!(table.try_rewrite_nic_packet(syn_rej).is_none());
        let _ = rx.recv().await.unwrap();
        drop(rx);
        let rst_rej = make_tcp_pkt_flags(
            SocketAddrV4::new(local_ip, 50_000),
            fake_dst_rej,
            false,
            false,
            true,
            false,
        );
        assert!(table.try_rewrite_nic_packet(rst_rej).is_none());
        assert_eq!(
            table.drain_teardown(Duration::from_millis(50)).await,
            TeardownDrainResult::Rejected { failed_rsts: 1 },
            "closed NIC sink must report Rejected instead of Complete"
        );
        drop(lease_rej);
        drop(leases);
    }

    #[tokio::test]
    async fn responder_tun_nat_drain_teardown_ignores_graceful_and_refused_while_awaiting_aborted()
    {
        let (tx, mut rx) = mpsc::channel(1);
        let port = Arc::new(BoundedNicPeerPort { nic_tx: tx.clone() });
        let table = ResponderTunNatTable::new(port);
        let local_ip: Ipv4Addr = "198.51.100.2".parse().unwrap();
        let service: SocketAddrV4 = "198.51.100.2:1111".parse().unwrap();
        let fake_ip: Ipv4Addr = "198.51.100.254".parse().unwrap();

        // 1. Graceful entry: SYN + forward/reverse FINs drained, then lease dropped without
        //    mark_expect_forward_rst() (lingering in Closing for 10s).
        let client_graceful: SocketAddrV4 = "198.51.100.1:57001".parse().unwrap();
        let lease_graceful = table
            .reserve(10, local_ip, client_graceful, service, fake_ip)
            .unwrap();
        let SocketAddr::V4(fake_graceful) = lease_graceful.fake_dst_addr() else {
            unreachable!();
        };
        assert!(lease_graceful.activate_bound_port(51_001));
        assert!(
            table
                .try_rewrite_nic_packet(make_tcp_pkt(
                    SocketAddrV4::new(local_ip, 51_001),
                    fake_graceful,
                    true,
                    false,
                ))
                .is_none()
        );
        let _ = rx.recv().await.unwrap();
        assert!(
            table
                .try_rewrite_nic_packet(make_tcp_pkt_flags(
                    SocketAddrV4::new(local_ip, 51_001),
                    fake_graceful,
                    false,
                    true,
                    false,
                    true,
                ))
                .is_none()
        );
        let _ = rx.recv().await.unwrap();
        drop(lease_graceful);

        // 2. Refused entry: SYN + reverse-leg RST from local service drained, then lease dropped
        //    without mark_expect_forward_rst().
        let client_refused: SocketAddrV4 = "198.51.100.1:57002".parse().unwrap();
        let lease_refused = table
            .reserve(10, local_ip, client_refused, service, fake_ip)
            .unwrap();
        let SocketAddr::V4(fake_refused) = lease_refused.fake_dst_addr() else {
            unreachable!();
        };
        assert!(lease_refused.activate_bound_port(51_002));
        assert!(
            table
                .try_rewrite_nic_packet(make_tcp_pkt(
                    SocketAddrV4::new(local_ip, 51_002),
                    fake_refused,
                    true,
                    false,
                ))
                .is_none()
        );
        let _ = rx.recv().await.unwrap();
        assert!(
            table
                .try_rewrite_nic_packet(make_tcp_pkt_flags(
                    service,
                    client_refused,
                    false,
                    true,
                    true,
                    false,
                ))
                .is_none()
        );
        let _ = rx.recv().await.unwrap();
        drop(lease_refused);

        // 2b. Established service-originated RST (e.g. local service closes with SO_LINGER(0)):
        //     reverse-leg RST reaches the synthetic socket and terminates copy_bidirectional,
        //     causing ResponderSocketAbortGuard::drop (armed) to call mark_expect_forward_rst().
        //     Because reverse_rst_delivered is already true, drain_teardown MUST NOT wait for a
        //     predicted forward RST that the already-reset synthetic socket may never emit.
        let client_service_rst: SocketAddrV4 = "198.51.100.1:57004".parse().unwrap();
        let lease_service_rst = table
            .reserve(10, local_ip, client_service_rst, service, fake_ip)
            .unwrap();
        let SocketAddr::V4(fake_service_rst) = lease_service_rst.fake_dst_addr() else {
            unreachable!();
        };
        assert!(lease_service_rst.activate_bound_port(51_004));
        assert!(
            table
                .try_rewrite_nic_packet(make_tcp_pkt(
                    SocketAddrV4::new(local_ip, 51_004),
                    fake_service_rst,
                    true,
                    false,
                ))
                .is_none()
        );
        let _ = rx.recv().await.unwrap();
        assert!(
            table
                .try_rewrite_nic_packet(make_tcp_pkt(service, client_service_rst, true, true))
                .is_none()
        );
        let _ = rx.recv().await.unwrap();
        assert!(
            table
                .try_rewrite_nic_packet(make_tcp_pkt_flags(
                    service,
                    client_service_rst,
                    false,
                    true,
                    true,
                    false,
                ))
                .is_none()
        );
        let _ = rx.recv().await.unwrap();
        lease_service_rst.mark_expect_forward_rst();
        drop(lease_service_rst);

        // With ONLY graceful, refused, and established service-reset Closing entries present and
        // queue empty, drain_teardown MUST return Complete immediately without waiting out max_wait!
        let start = Instant::now();
        assert_eq!(
            table.drain_teardown(Duration::from_millis(250)).await,
            TeardownDrainResult::Complete,
            "graceful, refused, and service-originated RST entries must not count as pending forward RSTs"
        );
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "drain_teardown must return promptly instead of stalling for max_wait"
        );

        // However, if an actual forward-leg RST IS observed and queued on that service-reset entry
        // while the host NIC channel is saturated, drain_teardown MUST still track it until delivered!
        tx.send(ZCPacket::new_with_payload(b"service-rst-filler"))
            .await
            .unwrap();
        assert!(
            table
                .try_rewrite_nic_packet(make_tcp_pkt_flags(
                    SocketAddrV4::new(local_ip, 51_004),
                    fake_service_rst,
                    false,
                    false,
                    true,
                    false,
                ))
                .is_none()
        );
        assert_eq!(
            table.drain_teardown(Duration::from_millis(25)).await,
            TeardownDrainResult::TimedOut { pending_rsts: 1 },
            "an actually observed forward RST must still be tracked even after reverse RST delivery"
        );
        let _filler = rx.recv().await.unwrap();
        let actual_fwd_rst = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            TcpPacket::new_checked(
                Ipv4Packet::new_checked(actual_fwd_rst.payload())
                    .unwrap()
                    .payload()
            )
            .unwrap()
            .rst()
        );
        assert_eq!(
            table.drain_teardown(Duration::from_millis(250)).await,
            TeardownDrainResult::Complete
        );

        // 3. Add an aborted entry alongside the lingering graceful + refused entries:
        //    mark_expect_forward_rst() arms the obligation even before the RST packet arrives.
        let client_aborted: SocketAddrV4 = "198.51.100.1:57003".parse().unwrap();
        let lease_aborted = table
            .reserve(10, local_ip, client_aborted, service, fake_ip)
            .unwrap();
        let SocketAddr::V4(fake_aborted) = lease_aborted.fake_dst_addr() else {
            unreachable!();
        };
        assert!(lease_aborted.activate_bound_port(51_003));
        assert!(
            table
                .try_rewrite_nic_packet(make_tcp_pkt(
                    SocketAddrV4::new(local_ip, 51_003),
                    fake_aborted,
                    true,
                    false,
                ))
                .is_none()
        );
        let _ = rx.recv().await.unwrap();
        lease_aborted.mark_expect_forward_rst();
        drop(lease_aborted);

        assert_eq!(
            table.drain_teardown(Duration::from_millis(25)).await,
            TeardownDrainResult::TimedOut { pending_rsts: 1 },
            "only the aborted entry must count as a pending forward RST"
        );

        // Deliver the aborted entry's forward RST across host NIC egress -> Complete immediately.
        assert!(
            table
                .try_rewrite_nic_packet(make_tcp_pkt_flags(
                    SocketAddrV4::new(local_ip, 51_003),
                    fake_aborted,
                    false,
                    false,
                    true,
                    false,
                ))
                .is_none()
        );
        let delivered = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let ip = Ipv4Packet::new_checked(delivered.payload()).unwrap();
        let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
        assert!(tcp.rst());
        assert_eq!(
            table.drain_teardown(Duration::from_millis(250)).await,
            TeardownDrainResult::Complete
        );
    }

    async fn build_test_tun_source(
        local_ip: Ipv4Addr,
    ) -> (
        Arc<L4MuxTunSource<crate::host::testkit::TestHost>>,
        mpsc::Receiver<HostPacket>,
    ) {
        use crate::config::peers::{HostRoutingPolicy, PeerRuntimeConfig, PeerRuntimeSnapshot};
        use crate::config::runtime::CoreRuntimeConfig;
        use crate::config::{CoreConfig, NetworkIdentity, NodeConfig};
        use crate::peers::peer_manager::PortablePeerManagerConfig;
        use crate::proto::common::StunInfo;

        let (nic_tx, nic_rx) = mpsc::channel(64);
        let mut core_cfg = CoreConfig {
            node: NodeConfig {
                peer_id: Some(11),
                network_name: "tun-proxy-unit".to_owned(),
                ..Default::default()
            },
            ..Default::default()
        };
        core_cfg.routes.ipv4 = Some(IpPrefix {
            address: IpAddr::V4(local_ip),
            prefix_len: 24,
        });
        let peer_cfg = PeerRuntimeConfig {
            core: core_cfg,
            network_identity: NetworkIdentity {
                network_name: "tun-proxy-unit".to_owned(),
                network_secret: Some("secret".to_owned()),
                network_secret_digest: None,
            },
            stun_info: StunInfo::default(),
            feature_flags: PeerFeatureFlag {
                l4_mux: true,
                ..Default::default()
            },
            secure_mode: None,
            host_routing: HostRoutingPolicy::default(),
        };
        let peer_snapshot = Arc::new(PeerRuntimeSnapshot::new(
            peer_cfg.clone(),
            crate::proto::common::Flags::default(),
        ));
        let mut runtime_cfg = CoreRuntimeConfig::default();
        runtime_cfg.proxy.force_smoltcp = true;
        let store = CoreRuntimeConfigStore::new(runtime_cfg, peer_snapshot);
        let pm = Arc::new(
            PeerManagerCore::new_portable_for_test(
                PortablePeerManagerConfig::new(peer_cfg),
                nic_tx,
            )
            .unwrap(),
        );
        let host = Arc::new(crate::host::testkit::TestHost::default());
        let l4_mux = L4MuxRuntime::new_with_options(
            store.clone(),
            pm.clone(),
            host.clone(),
            SocketContext::default(),
            super::super::runtime::L4MuxRuntimeOptions::default(),
        );
        let source = L4MuxTunSource::new(pm, store, l4_mux, host, SocketContext::default());
        source.start().await.unwrap();
        source.ensure_service_started().await.unwrap();
        (source, nic_rx)
    }

    fn make_dummy_l4_mux_stream(
        stream_id: u32,
    ) -> (L4MuxStream, mpsc::UnboundedReceiver<ZCPacket>) {
        use super::super::stream::{
            L4MuxStreamConfig, L4MuxStreamIdentity, L4MuxStreamLifecycleSink,
        };

        struct NoopLifecycle;
        impl L4MuxStreamLifecycleSink for NoopLifecycle {
            fn on_stream_closed(&self, _id: L4MuxStreamIdentity, _was_reset: bool) {}
        }

        let (tx, rx) = mpsc::unbounded_channel();
        let transport = Arc::new(DummyNicPeerPort { nic_tx: tx });
        let id = L4MuxStreamIdentity {
            remote_peer_id: 22,
            initiator_epoch: 1,
            stream_id,
            is_initiator: true,
            is_exit_node: false,
            shard_key: 1,
            pinned_conn_id: None,
        };
        let (stream, _handle) = L4MuxStream::new_with_config(
            id,
            65_536,
            transport,
            Arc::new(NoopLifecycle),
            L4MuxStreamConfig::for_tun(),
        );
        (stream, rx)
    }

    fn make_tcp_syn_with_seq(src: SocketAddrV4, dst: SocketAddrV4, seq: u32) -> ZCPacket {
        let mut raw = [0u8; IPV4_HEADER_LEN + TCP_HEADER_LEN];
        {
            let mut ip = Ipv4Packet::new_unchecked(&mut raw[..]);
            ip.set_version(4);
            ip.set_header_len(IPV4_HEADER_LEN as u8);
            ip.set_total_len((IPV4_HEADER_LEN + TCP_HEADER_LEN) as u16);
            ip.set_hop_limit(64);
            ip.set_next_header(IpProtocol::Tcp);
            ip.set_src_addr(*src.ip());
            ip.set_dst_addr(*dst.ip());
            {
                let mut tcp = TcpPacket::new_unchecked(ip.payload_mut());
                tcp.set_src_port(src.port());
                tcp.set_dst_port(dst.port());
                tcp.set_seq_number(smoltcp::wire::TcpSeqNumber(seq as i32));
                tcp.set_header_len(TCP_HEADER_LEN as u8);
                tcp.set_syn(true);
                tcp.fill_checksum(&IpAddress::Ipv4(*src.ip()), &IpAddress::Ipv4(*dst.ip()));
            }
            ip.fill_checksum();
        }
        let mut pkt = ZCPacket::new_with_payload(&raw);
        pkt.fill_peer_manager_hdr(11, 22, PacketType::Data as u8);
        pkt
    }

    #[tokio::test]
    async fn releasing_syn_received_replacement_isn_retires_engine_and_isolates_stream_by_generation()
     {
        use crate::gateway::proxy::tcp_proxy_engine::{TcpProxyPacketAction, TcpProxyPeerContext};

        let local_ip = Ipv4Addr::new(198, 51, 100, 1);
        let (source, _nic_rx) = build_test_tun_source(local_ip).await;
        let service = source.service.lock().unwrap().clone().unwrap();
        let engine = service.engine().clone();

        let src_v4 = SocketAddrV4::new(local_ip, 44_100);
        let dst_v4 = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 2), 8080);
        let src_sock = SocketAddr::V4(src_v4);
        let dst_sock = SocketAddr::V4(dst_v4);
        let flow_key = DeferredSynFlowKey {
            src: src_v4,
            dst: dst_v4,
        };

        let (stream_g1, _rx_g1) = make_dummy_l4_mux_stream(101);
        let task_g1 = tokio::spawn(std::future::pending::<()>()).abort_handle();
        source.pending_syns.insert(
            flow_key,
            PendingSynEntry {
                generation: 1,
                initial_syn_seq: 1_000,
                phase: PendingSynPhase::Releasing {
                    stream: Some(stream_g1),
                },
                created_at: Instant::now(),
                task_abort: task_g1,
            },
        );
        assert!(
            source
                .proxy_runtime
                .validate_l4_mux_syn_release(src_sock, dst_sock, 1)
        );

        // Simulate G1's released held_syn creating a SynReceived entry in TcpProxyEngine.
        let mut syn_g1 = make_tcp_syn_with_seq(src_v4, dst_v4, 1_000);
        syn_g1.set_l4_mux_tun_generation(std::num::NonZeroU64::new(1));
        syn_g1.fill_peer_manager_hdr(11, 11, PacketType::DataWithL4MuxSrcModified as u8);
        let snapshot = source.proxy_runtime.proxy_runtime_snapshot();
        let action = engine.try_handle_peer_packet(
            TcpProxyMode::L4MuxSrc,
            &mut syn_g1,
            TcpProxyPeerContext {
                local_inet: snapshot.local_inet,
                virtual_ipv4: snapshot.virtual_ipv4,
                fake_local_ipv4: None,
                local_port: engine.local_port(),
                enable_exit_node: false,
                no_tun: false,
                smoltcp_enabled: true,
            },
        );
        assert_eq!(action, TcpProxyPacketAction::Handled { new_syn: true });
        assert!(engine.has_flow_for_generation(src_sock, dst_sock, 1));

        // Now a replacement bare SYN with a DIFFERENT ISN arrives before G1 completes 3WHS.
        // Step A (pending_syns) must run BEFORE Step B (engine.flow_map) and retire BOTH
        // G1's pending entry AND G1's SynReceived engine entry.
        let syn_g2 = make_tcp_syn_with_seq(src_v4, dst_v4, 2_000);
        let out = source.try_process_nic_packet(syn_g2);
        // No direct remote peer exists in this unit test so G2 falls back to L3 passthrough,
        // confirming G1's SynReceived entry did NOT hijack G2 into L4MuxSrc!
        assert!(
            out.is_some(),
            "replacement-ISN SYN must bypass stale G1 SynReceived entry"
        );
        assert!(
            !engine.has_flow_for_generation(src_sock, dst_sock, 1),
            "G1 SynReceived engine entry must be retired on replacement ISN"
        );
        assert!(
            !source
                .proxy_runtime
                .validate_l4_mux_syn_release(src_sock, dst_sock, 1),
            "stale G1 must fail SYN release validation after replacement"
        );

        // Place G2 in Releasing and prove a stale G1 accept CANNOT steal G2's stream.
        let (stream_g2, _rx_g2) = make_dummy_l4_mux_stream(202);
        let task_g2 = tokio::spawn(std::future::pending::<()>()).abort_handle();
        source.pending_syns.insert(
            flow_key,
            PendingSynEntry {
                generation: 2,
                initial_syn_seq: 2_000,
                phase: PendingSynPhase::Releasing {
                    stream: Some(stream_g2),
                },
                created_at: Instant::now(),
                task_abort: task_g2,
            },
        );
        let connector = ReadyStreamConnector::new(source.pending_syns.clone());
        let stale_ctx = TcpProxyConnectContext {
            src: src_sock,
            real_dst: dst_sock,
            mapped_dst: dst_sock,
            admission_generation: 1,
        };
        assert!(
            connector
                .connect_with_context(stale_ctx, dst_sock, Arc::new(AtomicBool::new(false)))
                .await
                .is_err(),
            "stale G1 accept must NOT claim G2's stream"
        );
        assert!(
            source.pending_syns.contains_key(&flow_key),
            "failed stale G1 claim must leave G2 intact"
        );

        let valid_ctx = TcpProxyConnectContext {
            admission_generation: 2,
            ..stale_ctx
        };
        let claimed = connector
            .connect_with_context(valid_ctx, dst_sock, Arc::new(AtomicBool::new(false)))
            .await
            .expect("matching G2 accept must claim G2's stream");
        assert_eq!(claimed.stream_id(), 202);
        source.stop().await;
    }

    #[tokio::test]
    async fn fallback_eligible_passthrough_phase_blocks_competing_retransmit_dial() {
        let local_ip = Ipv4Addr::new(198, 51, 100, 1);
        let (source, _nic_rx) = build_test_tun_source(local_ip).await;
        let src_v4 = SocketAddrV4::new(local_ip, 44_200);
        let dst_v4 = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 2), 8080);
        let flow_key = DeferredSynFlowKey {
            src: src_v4,
            dst: dst_v4,
        };
        let task = tokio::spawn(std::future::pending::<()>()).abort_handle();
        source.pending_syns.insert(
            flow_key,
            PendingSynEntry {
                generation: 7,
                initial_syn_seq: 3_000,
                phase: PendingSynPhase::Passthrough,
                created_at: Instant::now() - Duration::from_secs(60),
                task_abort: task,
            },
        );

        // GC must not evict an in-progress Passthrough reservation.
        source.gc_expired();
        assert!(source.pending_syns.contains_key(&flow_key));

        // Concurrent retransmitted SYN during Passthrough must pass straight to L3 (Some)
        // without opening a competing L4Mux dial or removing the reservation.
        let retx_syn = make_tcp_syn_with_seq(src_v4, dst_v4, 3_000);
        let passthrough_pkt = source.try_process_nic_packet(retx_syn);
        assert!(
            passthrough_pkt.is_some(),
            "retransmitted SYN during Passthrough phase must pass directly to L3"
        );
        assert_eq!(
            source.pending_syns.get(&flow_key).unwrap().generation,
            7,
            "Passthrough phase must block competing admission on the same 4-tuple"
        );
        source.stop().await;
    }

    #[tokio::test]
    async fn gc_expired_preserves_entry_whose_timestamp_refreshed_on_releasing_transition() {
        use crate::gateway::proxy::tcp_proxy_engine::TcpProxyPeerContext;

        let local_ip = Ipv4Addr::new(198, 51, 100, 1);
        let (source, _nic_rx) = build_test_tun_source(local_ip).await;
        let service = source.service.lock().unwrap().clone().unwrap();
        let engine = service.engine().clone();
        let src_v4 = SocketAddrV4::new(local_ip, 44_300);
        let dst_v4 = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 2), 8080);
        let src_sock = SocketAddr::V4(src_v4);
        let dst_sock = SocketAddr::V4(dst_v4);
        let flow_key = DeferredSynFlowKey {
            src: src_v4,
            dst: dst_v4,
        };

        // Case 1: Entry was scanned as expired while Dialing, then transitioned Dialing -> Releasing
        // refreshing `created_at = Instant::now()` before `remove_if` runs.
        let (stream_fresh, _rx1) = make_dummy_l4_mux_stream(301);
        let task1 = tokio::spawn(std::future::pending::<()>()).abort_handle();
        source.pending_syns.insert(
            flow_key,
            PendingSynEntry {
                generation: 9,
                initial_syn_seq: 4_000,
                phase: PendingSynPhase::Releasing {
                    stream: Some(stream_fresh),
                },
                created_at: Instant::now(),
                task_abort: task1,
            },
        );
        source.evict_expired_pending_syns(vec![(flow_key, 9)], Instant::now());
        assert!(
            source.pending_syns.contains_key(&flow_key),
            "remove_if must recheck created_at and preserve a newly refreshed Releasing entry"
        );

        // Case 2: Actually expired Releasing entry IS evicted AND its engine SynReceived entry is aborted.
        let mut syn_pkt = make_tcp_syn_with_seq(src_v4, dst_v4, 4_000);
        syn_pkt.set_l4_mux_tun_generation(std::num::NonZeroU64::new(9));
        syn_pkt.fill_peer_manager_hdr(11, 11, PacketType::DataWithL4MuxSrcModified as u8);
        let snapshot = source.proxy_runtime.proxy_runtime_snapshot();
        engine.try_handle_peer_packet(
            TcpProxyMode::L4MuxSrc,
            &mut syn_pkt,
            TcpProxyPeerContext {
                local_inet: snapshot.local_inet,
                virtual_ipv4: snapshot.virtual_ipv4,
                fake_local_ipv4: None,
                local_port: engine.local_port(),
                enable_exit_node: false,
                no_tun: false,
                smoltcp_enabled: true,
            },
        );
        assert!(engine.has_flow_for_generation(src_sock, dst_sock, 9));
        source.pending_syns.get_mut(&flow_key).unwrap().created_at =
            Instant::now() - PENDING_SYN_TTL - Duration::from_secs(1);
        source.gc_expired();
        assert!(!source.pending_syns.contains_key(&flow_key));
        assert!(
            !engine.has_flow_for_generation(src_sock, dst_sock, 9),
            "expiring Releasing entry must also abort its SynReceived engine entry"
        );
        source.stop().await;
    }

    fn make_tcp_rst_packet(src: SocketAddrV4, dst: SocketAddrV4, seq: u32) -> ZCPacket {
        let mut raw = [0u8; IPV4_HEADER_LEN + TCP_HEADER_LEN];
        {
            let mut ip = Ipv4Packet::new_unchecked(&mut raw[..]);
            ip.set_version(4);
            ip.set_header_len(IPV4_HEADER_LEN as u8);
            ip.set_total_len((IPV4_HEADER_LEN + TCP_HEADER_LEN) as u16);
            ip.set_hop_limit(64);
            ip.set_next_header(IpProtocol::Tcp);
            ip.set_src_addr(*src.ip());
            ip.set_dst_addr(*dst.ip());
            {
                let mut tcp = TcpPacket::new_unchecked(ip.payload_mut());
                tcp.set_src_port(src.port());
                tcp.set_dst_port(dst.port());
                tcp.set_seq_number(smoltcp::wire::TcpSeqNumber(seq as i32));
                tcp.set_header_len(TCP_HEADER_LEN as u8);
                tcp.set_rst(true);
                tcp.fill_checksum(&IpAddress::Ipv4(*src.ip()), &IpAddress::Ipv4(*dst.ip()));
            }
            ip.fill_checksum();
        }
        let mut pkt = ZCPacket::new_with_payload(&raw);
        pkt.fill_peer_manager_hdr(11, 22, PacketType::Data as u8);
        pkt
    }

    #[tokio::test]
    async fn concurrent_accept_and_client_rst_never_drops_rst_across_releasing_handoff() {
        use crate::gateway::proxy::tcp_proxy_engine::{TcpProxyPacketAction, TcpProxyPeerContext};

        let local_ip = Ipv4Addr::new(198, 51, 100, 1);
        let (source, _nic_rx) = build_test_tun_source(local_ip).await;
        let service = source.service.lock().unwrap().clone().unwrap();
        let engine = service.engine().clone();
        let snapshot = source.proxy_runtime.proxy_runtime_snapshot();

        let connector = ReadyStreamConnector::new(source.pending_syns.clone());
        connector.set_engine(Arc::downgrade(&engine));

        // Subcase A (RST arrives AFTER ReadyStreamConnector claims G1):
        // RST must NOT be swallowed; it must fall through to established_flow and be
        // marked for TcpProxyService(L4MuxSrc).
        let src_a = SocketAddrV4::new(local_ip, 45_100);
        let dst_a = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 2), 8080);
        let flow_a = DeferredSynFlowKey {
            src: src_a,
            dst: dst_a,
        };
        let (stream_a, _rx_a) = make_dummy_l4_mux_stream(401);
        let task_a = tokio::spawn(std::future::pending::<()>()).abort_handle();
        source.pending_syns.insert(
            flow_a,
            PendingSynEntry {
                generation: 11,
                initial_syn_seq: 10_000,
                phase: PendingSynPhase::Releasing {
                    stream: Some(stream_a),
                },
                created_at: Instant::now(),
                task_abort: task_a,
            },
        );
        let mut syn_a = make_tcp_syn_with_seq(src_a, dst_a, 10_000);
        syn_a.set_l4_mux_tun_generation(std::num::NonZeroU64::new(11));
        syn_a.fill_peer_manager_hdr(11, 11, PacketType::DataWithL4MuxSrcModified as u8);
        assert_eq!(
            engine.try_handle_peer_packet(
                TcpProxyMode::L4MuxSrc,
                &mut syn_a,
                TcpProxyPeerContext {
                    local_inet: snapshot.local_inet,
                    virtual_ipv4: snapshot.virtual_ipv4,
                    fake_local_ipv4: None,
                    local_port: engine.local_port(),
                    enable_exit_node: false,
                    no_tun: false,
                    smoltcp_enabled: true,
                },
            ),
            TcpProxyPacketAction::Handled { new_syn: true }
        );
        let translated_src_a = {
            let ip = Ipv4Packet::new_checked(syn_a.payload()).unwrap();
            let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
            SocketAddr::V4(SocketAddrV4::new(ip.src_addr(), tcp.src_port()))
        };
        let accepted_a = engine
            .accept_connection(translated_src_a, snapshot.local_inet)
            .expect("accept_connection must transition G1 to ConnectingDst");
        let claimed_a = connector
            .connect_with_context(
                TcpProxyConnectContext {
                    src: accepted_a.src(),
                    real_dst: accepted_a.real_dst(),
                    mapped_dst: accepted_a.mapped_dst(),
                    admission_generation: accepted_a.admission_generation(),
                },
                accepted_a.real_dst(),
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .expect("connector must claim G1 stream");
        assert_eq!(claimed_a.stream_id(), 401);

        let rst_a = make_tcp_rst_packet(src_a, dst_a, 10_001);
        let forwarded_rst = source.try_process_nic_packet(rst_a).expect(
            "client RST arriving after connector claim must be forwarded to TcpProxyService",
        );
        assert_eq!(
            forwarded_rst.peer_manager_header().unwrap().packet_type,
            PacketType::DataWithL4MuxSrcModified as u8,
            "forwarded RST must route into L4MuxSrc TcpProxyService"
        );
        drop(claimed_a);

        // Subcase B (RST arrives BEFORE ReadyStreamConnector claims G2 while engine is ConnectingDst):
        // RST atomically removes pending_syns (dropping unclaimed L4MuxStream -> emitting L4Mux Rst),
        // aborts unclaimed ConnectingDst ownership, and causes subsequent connector claim to fail.
        let src_b = SocketAddrV4::new(local_ip, 45_101);
        let dst_b = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 2), 8080);
        let flow_b = DeferredSynFlowKey {
            src: src_b,
            dst: dst_b,
        };
        let (stream_b, mut rx_b) = make_dummy_l4_mux_stream(402);
        let task_b = tokio::spawn(std::future::pending::<()>()).abort_handle();
        source.pending_syns.insert(
            flow_b,
            PendingSynEntry {
                generation: 12,
                initial_syn_seq: 20_000,
                phase: PendingSynPhase::Releasing {
                    stream: Some(stream_b),
                },
                created_at: Instant::now(),
                task_abort: task_b,
            },
        );
        let mut syn_b = make_tcp_syn_with_seq(src_b, dst_b, 20_000);
        syn_b.set_l4_mux_tun_generation(std::num::NonZeroU64::new(12));
        syn_b.fill_peer_manager_hdr(11, 11, PacketType::DataWithL4MuxSrcModified as u8);
        assert_eq!(
            engine.try_handle_peer_packet(
                TcpProxyMode::L4MuxSrc,
                &mut syn_b,
                TcpProxyPeerContext {
                    local_inet: snapshot.local_inet,
                    virtual_ipv4: snapshot.virtual_ipv4,
                    fake_local_ipv4: None,
                    local_port: engine.local_port(),
                    enable_exit_node: false,
                    no_tun: false,
                    smoltcp_enabled: true,
                },
            ),
            TcpProxyPacketAction::Handled { new_syn: true }
        );
        let translated_src_b = {
            let ip = Ipv4Packet::new_checked(syn_b.payload()).unwrap();
            let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
            SocketAddr::V4(SocketAddrV4::new(ip.src_addr(), tcp.src_port()))
        };
        let accepted_b = engine
            .accept_connection(translated_src_b, snapshot.local_inet)
            .expect("accept_connection must transition G2 to ConnectingDst");

        let rst_b = make_tcp_rst_packet(src_b, dst_b, 20_001);
        assert!(
            source.try_process_nic_packet(rst_b).is_none(),
            "client RST winning the shard lock before claim consumes packet and cancels G2"
        );
        assert!(
            !engine.is_tcp_proxy_flow(SocketAddr::V4(src_b), SocketAddr::V4(dst_b)),
            "unclaimed ConnectingDst flow_map entry must be retired on client RST"
        );
        let emitted = tokio::time::timeout(Duration::from_secs(1), rx_b.recv())
            .await
            .expect("dropping unclaimed L4MuxStream must emit L4Mux Rst")
            .expect("expected L4Mux Rst packet");
        assert!(
            matches!(
                super::super::codec::L4MuxTcpFrame::decode_slice(emitted.payload()),
                Ok(super::super::codec::L4MuxTcpFrame::Rst(_))
            ),
            "cancelled unclaimed stream must emit L4Mux Rst"
        );
        assert!(
            connector
                .connect_with_context(
                    TcpProxyConnectContext {
                        src: accepted_b.src(),
                        real_dst: accepted_b.real_dst(),
                        mapped_dst: accepted_b.mapped_dst(),
                        admission_generation: accepted_b.admission_generation(),
                    },
                    accepted_b.real_dst(),
                    Arc::new(AtomicBool::new(false)),
                )
                .await
                .is_err(),
            "subsequent connector claim for cancelled G2 must fail"
        );
        source.stop().await;
    }

    #[tokio::test]
    async fn connecting_dst_before_stream_claim_is_retired_by_different_isn_replacement() {
        use crate::gateway::proxy::tcp_proxy_engine::{TcpProxyPacketAction, TcpProxyPeerContext};

        let local_ip = Ipv4Addr::new(198, 51, 100, 1);
        let (source, _nic_rx) = build_test_tun_source(local_ip).await;
        let service = source.service.lock().unwrap().clone().unwrap();
        let engine = service.engine().clone();
        let snapshot = source.proxy_runtime.proxy_runtime_snapshot();

        let src_v4 = SocketAddrV4::new(local_ip, 45_200);
        let dst_v4 = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 2), 8080);
        let src_sock = SocketAddr::V4(src_v4);
        let dst_sock = SocketAddr::V4(dst_v4);
        let flow_key = DeferredSynFlowKey {
            src: src_v4,
            dst: dst_v4,
        };

        let (stream_g1, _rx_g1) = make_dummy_l4_mux_stream(501);
        let task_g1 = tokio::spawn(std::future::pending::<()>()).abort_handle();
        source.pending_syns.insert(
            flow_key,
            PendingSynEntry {
                generation: 21,
                initial_syn_seq: 30_000,
                phase: PendingSynPhase::Releasing {
                    stream: Some(stream_g1),
                },
                created_at: Instant::now(),
                task_abort: task_g1,
            },
        );
        let mut syn_g1 = make_tcp_syn_with_seq(src_v4, dst_v4, 30_000);
        syn_g1.set_l4_mux_tun_generation(std::num::NonZeroU64::new(21));
        syn_g1.fill_peer_manager_hdr(11, 11, PacketType::DataWithL4MuxSrcModified as u8);
        assert_eq!(
            engine.try_handle_peer_packet(
                TcpProxyMode::L4MuxSrc,
                &mut syn_g1,
                TcpProxyPeerContext {
                    local_inet: snapshot.local_inet,
                    virtual_ipv4: snapshot.virtual_ipv4,
                    fake_local_ipv4: None,
                    local_port: engine.local_port(),
                    enable_exit_node: false,
                    no_tun: false,
                    smoltcp_enabled: true,
                },
            ),
            TcpProxyPacketAction::Handled { new_syn: true }
        );
        let translated_src_g1 = {
            let ip = Ipv4Packet::new_checked(syn_g1.payload()).unwrap();
            let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
            SocketAddr::V4(SocketAddrV4::new(ip.src_addr(), tcp.src_port()))
        };
        let accepted_g1 = engine
            .accept_connection(translated_src_g1, snapshot.local_inet)
            .expect("G1 accept_connection must advance state to ConnectingDst");

        // Replacement bare SYN with different ISN arrives while G1 is in ConnectingDst
        // (accepted by synthetic listener, but not yet claimed by ReadyStreamConnector).
        let syn_g2 = make_tcp_syn_with_seq(src_v4, dst_v4, 40_000);
        let out = source
            .try_process_nic_packet(syn_g2)
            .expect("replacement-ISN SYN must NOT be hijacked by unclaimed G1 ConnectingDst entry");
        assert_eq!(
            out.peer_manager_header().unwrap().packet_type,
            PacketType::Data as u8,
            "replacement SYN should proceed cleanly through fresh admission instead of G1 L4MuxSrc"
        );
        assert!(
            !engine.is_active_tcp_proxy_flow(src_sock, dst_sock),
            "unclaimed G1 ConnectingDst entry must be retired from flow_map"
        );

        // Verify G1's translated_src_map reverse mapping is STILL preserved for teardown packets
        // emitted when G1's src_stream aborts after connector claim fails.
        let mut teardown_reply = make_tcp_rst_packet(
            SocketAddrV4::new(snapshot.local_inet.unwrap().address(), engine.local_port()),
            match translated_src_g1 {
                SocketAddr::V4(v4) => v4,
                SocketAddr::V6(_) => unreachable!(),
            },
            1,
        );
        assert!(
            engine.try_process_packet_from_nic(
                &mut teardown_reply,
                TcpProxyNicContext {
                    local_inet: snapshot.local_inet,
                    local_port: engine.local_port(),
                    my_peer_id: 11,
                },
            ),
            "ConnectingDst translated_src_map must remain intact for G1 teardown reverse-translation"
        );

        // G1's delayed connector claim must fail cleanly.
        let connector = ReadyStreamConnector::new(source.pending_syns.clone());
        connector.set_engine(Arc::downgrade(&engine));
        assert!(
            connector
                .connect_with_context(
                    TcpProxyConnectContext {
                        src: accepted_g1.src(),
                        real_dst: accepted_g1.real_dst(),
                        mapped_dst: accepted_g1.mapped_dst(),
                        admission_generation: accepted_g1.admission_generation(),
                    },
                    accepted_g1.real_dst(),
                    Arc::new(AtomicBool::new(false)),
                )
                .await
                .is_err(),
            "retired ConnectingDst G1 connector claim must fail"
        );
        source.stop().await;
    }

    #[tokio::test]
    async fn syn_release_serialized_with_cancellation_and_rejects_older_generation() {
        use crate::gateway::proxy::tcp_proxy_engine::{TcpProxyPacketAction, TcpProxyPeerContext};

        let local_ip = Ipv4Addr::new(198, 51, 100, 1);
        let (source, _nic_rx) = build_test_tun_source(local_ip).await;
        let service = source.service.lock().unwrap().clone().unwrap();
        let engine = service.engine().clone();
        let snapshot = source.proxy_runtime.proxy_runtime_snapshot();

        let src_v4 = SocketAddrV4::new(local_ip, 47_100);
        let dst_v4 = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 2), 8080);
        let src_sock = SocketAddr::V4(src_v4);
        let dst_sock = SocketAddr::V4(dst_v4);
        let flow_key = DeferredSynFlowKey {
            src: src_v4,
            dst: dst_v4,
        };

        // 1. Serialize SYN release validation + engine insertion under the same pending_syns
        //    shard guard: while with_valid_l4_mux_syn_release is executing its closure, a
        //    concurrent client RST blocks on pending_syns.entry(flow_key) until insertion
        //    finishes and then atomically retires BOTH pending_syns and engine.flow_map.
        let (stream_g1, _rx_g1) = make_dummy_l4_mux_stream(601);
        let task_g1 = tokio::spawn(std::future::pending::<()>()).abort_handle();
        source.pending_syns.insert(
            flow_key,
            PendingSynEntry {
                generation: 31,
                initial_syn_seq: 40_000,
                phase: PendingSynPhase::Releasing {
                    stream: Some(stream_g1),
                },
                created_at: Instant::now(),
                task_abort: task_g1,
            },
        );
        let mut syn_g1 = make_tcp_syn_with_seq(src_v4, dst_v4, 40_000);
        syn_g1.set_l4_mux_tun_generation(std::num::NonZeroU64::new(31));
        syn_g1.fill_peer_manager_hdr(11, 11, PacketType::DataWithL4MuxSrcModified as u8);

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (proceed_tx, proceed_rx) = std::sync::mpsc::channel::<()>();
        let proxy_runtime = source.proxy_runtime.clone();
        let engine_clone = engine.clone();
        let release_thread = std::thread::spawn(move || {
            let mut entered_tx = Some(entered_tx);
            proxy_runtime.with_valid_l4_mux_syn_release(src_sock, dst_sock, 31, &mut || {
                if let Some(tx) = entered_tx.take() {
                    let _ = tx.send(());
                }
                let _ = proceed_rx.recv();
                engine_clone.try_handle_peer_packet(
                    TcpProxyMode::L4MuxSrc,
                    &mut syn_g1,
                    TcpProxyPeerContext {
                        local_inet: snapshot.local_inet,
                        virtual_ipv4: snapshot.virtual_ipv4,
                        fake_local_ipv4: None,
                        local_port: engine_clone.local_port(),
                        enable_exit_node: false,
                        no_tun: false,
                        smoltcp_enabled: true,
                    },
                )
            })
        });

        entered_rx.await.unwrap();
        let source_rst = source.clone();
        let rst_task = tokio::task::spawn_blocking(move || {
            let rst = make_tcp_rst_packet(src_v4, dst_v4, 40_001);
            source_rst.try_process_nic_packet(rst)
        });
        // Give the blocking RST thread time to contend on pending_syns.entry(flow_key) while
        // the release thread still holds the shard read guard.
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(!rst_task.is_finished());
        proceed_tx.send(()).unwrap();

        let release_action = release_thread.join().unwrap();
        assert_eq!(
            release_action,
            Some(TcpProxyPacketAction::Handled { new_syn: true })
        );
        assert!(rst_task.await.unwrap().is_none());
        assert!(
            !source.pending_syns.contains_key(&flow_key),
            "client RST must remove pending_syns entry"
        );
        assert!(
            !engine.has_flow_for_generation(src_sock, dst_sock, 31),
            "client RST serialized after release insertion must retire G1 from TcpProxyEngine"
        );

        // 2. Late G1 release after cancellation/supersession by G2 (generation=32) MUST be
        //    rejected both by with_valid_l4_mux_syn_release AND monotonically by TcpProxyEngine.
        let (stream_g2, _rx_g2) = make_dummy_l4_mux_stream(602);
        let task_g2 = tokio::spawn(std::future::pending::<()>()).abort_handle();
        source.pending_syns.insert(
            flow_key,
            PendingSynEntry {
                generation: 32,
                initial_syn_seq: 50_000,
                phase: PendingSynPhase::Releasing {
                    stream: Some(stream_g2),
                },
                created_at: Instant::now(),
                task_abort: task_g2,
            },
        );
        let mut syn_g2 = make_tcp_syn_with_seq(src_v4, dst_v4, 50_000);
        syn_g2.set_l4_mux_tun_generation(std::num::NonZeroU64::new(32));
        syn_g2.fill_peer_manager_hdr(11, 11, PacketType::DataWithL4MuxSrcModified as u8);
        assert_eq!(
            source
                .proxy_runtime
                .with_valid_l4_mux_syn_release(src_sock, dst_sock, 32, &mut || {
                    engine.try_handle_peer_packet(
                        TcpProxyMode::L4MuxSrc,
                        &mut syn_g2,
                        TcpProxyPeerContext {
                            local_inet: snapshot.local_inet,
                            virtual_ipv4: snapshot.virtual_ipv4,
                            fake_local_ipv4: None,
                            local_port: engine.local_port(),
                            enable_exit_node: false,
                            no_tun: false,
                            smoltcp_enabled: true,
                        },
                    )
                }),
            Some(TcpProxyPacketAction::Handled { new_syn: true })
        );

        let mut stale_syn_g1 = make_tcp_syn_with_seq(src_v4, dst_v4, 40_000);
        stale_syn_g1.set_l4_mux_tun_generation(std::num::NonZeroU64::new(31));
        stale_syn_g1.fill_peer_manager_hdr(11, 11, PacketType::DataWithL4MuxSrcModified as u8);
        assert_eq!(
            source
                .proxy_runtime
                .with_valid_l4_mux_syn_release(src_sock, dst_sock, 31, &mut || {
                    unreachable!("obsolete G1 must never execute engine insertion")
                }),
            None
        );
        assert_eq!(
            engine.try_handle_peer_packet(
                TcpProxyMode::L4MuxSrc,
                &mut stale_syn_g1,
                TcpProxyPeerContext {
                    local_inet: snapshot.local_inet,
                    virtual_ipv4: snapshot.virtual_ipv4,
                    fake_local_ipv4: None,
                    local_port: engine.local_port(),
                    enable_exit_node: false,
                    no_tun: false,
                    smoltcp_enabled: true,
                },
            ),
            TcpProxyPacketAction::Drop,
            "TcpProxyEngine must monotonically reject older generation 31 against newer generation 32"
        );
        assert!(engine.has_flow_for_generation(src_sock, dst_sock, 32));
        source.stop().await;
    }

    #[tokio::test]
    async fn delayed_established_flow_rst_from_older_generation_cannot_abort_replacement_generation()
     {
        use crate::gateway::proxy::tcp_proxy_engine::{
            TcpNatEntryState, TcpProxyPacketAction, TcpProxyPeerContext,
        };

        let local_ip = Ipv4Addr::new(198, 51, 100, 1);
        let (source, _nic_rx) = build_test_tun_source(local_ip).await;
        let service = source.service.lock().unwrap().clone().unwrap();
        let engine = service.engine().clone();
        let snapshot = source.proxy_runtime.proxy_runtime_snapshot();

        let my_peer_id = source.peer_manager.my_peer_id();
        let src_v4 = SocketAddrV4::new(local_ip, 47_200);
        let dst_v4 = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 2), 8080);
        let src_sock = SocketAddr::V4(src_v4);
        let dst_sock = SocketAddr::V4(dst_v4);
        let peer_ctx = TcpProxyPeerContext {
            local_inet: snapshot.local_inet,
            virtual_ipv4: snapshot.virtual_ipv4,
            fake_local_ipv4: None,
            local_port: engine.local_port(),
            enable_exit_node: false,
            no_tun: false,
            smoltcp_enabled: true,
        };

        // 1. Establish generation 101 on (src_v4, dst_v4).
        let mut syn_g1 = make_tcp_syn_with_seq(src_v4, dst_v4, 60_000);
        syn_g1.set_l4_mux_tun_generation(std::num::NonZeroU64::new(101));
        syn_g1.fill_peer_manager_hdr(
            my_peer_id,
            my_peer_id,
            PacketType::DataWithL4MuxSrcModified as u8,
        );
        assert_eq!(
            engine.try_handle_peer_packet(TcpProxyMode::L4MuxSrc, &mut syn_g1, peer_ctx),
            TcpProxyPacketAction::Handled { new_syn: true }
        );
        let translated_g1 = {
            let ip = Ipv4Packet::new_checked(syn_g1.payload()).unwrap();
            let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
            SocketAddr::V4(SocketAddrV4::new(ip.src_addr(), tcp.src_port()))
        };
        let entry_g1 = engine
            .accept_connection(translated_g1, snapshot.local_inet)
            .unwrap();
        entry_g1.set_state(TcpNatEntryState::Connected);

        // 2. Client emits an established-flow RST under generation 101; hold the internally
        //    rewritten DataWithL4MuxSrcModified packet before delivering it to TcpProxyEngine.
        let mut raw_rst_g1 = make_tcp_rst_packet(src_v4, dst_v4, 60_050);
        raw_rst_g1.fill_peer_manager_hdr(my_peer_id, 22, PacketType::Data as u8);
        let delayed_rst_g1 = source
            .try_process_nic_packet(raw_rst_g1)
            .expect("established G1 RST must be marked for L4MuxSrc");
        let delayed_hdr = delayed_rst_g1.peer_manager_header().unwrap();
        assert_eq!(
            delayed_hdr.packet_type,
            PacketType::DataWithL4MuxSrcModified as u8
        );
        assert_eq!(delayed_hdr.from_peer_id.get(), my_peer_id);
        assert_eq!(delayed_hdr.to_peer_id.get(), my_peer_id);
        assert_eq!(
            delayed_rst_g1.l4_mux_tun_generation(),
            Some(101),
            "established-flow modified packet MUST be stamped with generation 101"
        );

        // 3. Retire generation 101 and establish replacement generation 102 on the same 4-tuple.
        entry_g1.set_state(TcpNatEntryState::Closed);
        engine.remove_entry(entry_g1.id());

        let mut syn_g2 = make_tcp_syn_with_seq(src_v4, dst_v4, 70_000);
        syn_g2.set_l4_mux_tun_generation(std::num::NonZeroU64::new(102));
        syn_g2.fill_peer_manager_hdr(
            my_peer_id,
            my_peer_id,
            PacketType::DataWithL4MuxSrcModified as u8,
        );
        assert_eq!(
            engine.try_handle_peer_packet(TcpProxyMode::L4MuxSrc, &mut syn_g2, peer_ctx),
            TcpProxyPacketAction::Handled { new_syn: true }
        );
        let translated_g2 = {
            let ip = Ipv4Packet::new_checked(syn_g2.payload()).unwrap();
            let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
            SocketAddr::V4(SocketAddrV4::new(ip.src_addr(), tcp.src_port()))
        };
        let entry_g2 = engine
            .accept_connection(translated_g2, snapshot.local_inet)
            .unwrap();
        entry_g2.set_state(TcpNatEntryState::Connected);

        // 4. Release the delayed generation-101 RST against generation 102 -> MUST Drop without
        //    rewriting or signalling generation 102's client_rst_aborted!
        let mut delayed_rst_g1 = delayed_rst_g1;
        assert_eq!(
            engine.try_handle_peer_packet(TcpProxyMode::L4MuxSrc, &mut delayed_rst_g1, peer_ctx),
            TcpProxyPacketAction::Drop,
            "delayed generation-101 RST must be dropped instead of aborting generation 102"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(25), entry_g2.wait_client_rst())
                .await
                .is_err(),
            "generation-102 wait_client_rst must NOT fire on delayed generation-101 RST"
        );
        assert_eq!(entry_g2.state(), TcpNatEntryState::Connected);
        assert!(engine.has_flow_for_generation(src_sock, dst_sock, 102));

        // 5. A genuine generation-102 RST still aborts generation 102 immediately.
        let mut raw_rst_g2 = make_tcp_rst_packet(src_v4, dst_v4, 70_010);
        raw_rst_g2.fill_peer_manager_hdr(my_peer_id, 22, PacketType::Data as u8);
        let mut genuine_rst_g2 = source
            .try_process_nic_packet(raw_rst_g2)
            .expect("established G2 RST must be marked for L4MuxSrc");
        assert_eq!(genuine_rst_g2.l4_mux_tun_generation(), Some(102));
        assert_eq!(
            engine.try_handle_peer_packet(TcpProxyMode::L4MuxSrc, &mut genuine_rst_g2, peer_ctx),
            TcpProxyPacketAction::Handled { new_syn: false }
        );
        tokio::time::timeout(Duration::from_millis(100), entry_g2.wait_client_rst())
            .await
            .expect("matching generation-102 RST must signal wait_client_rst immediately");

        source.stop().await;
    }

    #[tokio::test]
    async fn lazy_listener_init_survives_first_syn_cancellation_isn_replacement_and_cancels_on_stop()
     {
        use crate::config::peers::{HostRoutingPolicy, PeerRuntimeConfig, PeerRuntimeSnapshot};
        use crate::config::runtime::CoreRuntimeConfig;
        use crate::config::{CoreConfig, NetworkIdentity, NodeConfig};
        use crate::gateway::l4_mux::L4MuxPacketFilter;
        use crate::peers::PeerConnectionOrigin;
        use crate::peers::peer_manager::PortablePeerManagerConfig;
        use crate::proto::common::{StunInfo, TunnelInfo};
        use crate::socket::{
            tcp::{TcpConnectOptions, TcpListenOptions},
            udp::UdpBindOptions,
        };
        use crate::tunnel::{Tunnel, ring::create_ring_tunnel_pair, wrapper::TunnelWrapper};
        use futures::StreamExt;

        struct ResponderPreBindHost {
            inner: crate::host::testkit::TestHost,
        }

        #[async_trait]
        impl VirtualTcpSocketFactory for ResponderPreBindHost {
            type Socket = crate::host::testkit::TestTcpSocket;

            fn supports_pre_connect_local_bind(&self) -> bool {
                true
            }

            async fn connect_tcp(
                &self,
                options: TcpConnectOptions,
            ) -> anyhow::Result<Self::Socket> {
                self.inner.connect_tcp(options).await
            }

            async fn connect_tcp_with_local_callback(
                &self,
                options: TcpConnectOptions,
                on_bound: Box<dyn FnOnce(SocketAddr) -> bool + Send>,
            ) -> anyhow::Result<Self::Socket> {
                let bind_ip = options
                    .bind
                    .local_addr
                    .map(|a| a.ip())
                    .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
                let bound = SocketAddr::new(bind_ip, 50_100);
                if !on_bound(bound) {
                    anyhow::bail!("pre-connect callback rejected {bound}");
                }
                self.inner.connect_tcp(options).await
            }
        }

        #[async_trait]
        impl VirtualTcpListenerFactory for ResponderPreBindHost {
            type Listener = crate::host::testkit::TestTcpListener;

            async fn bind_tcp(
                &self,
                options: TcpListenOptions,
            ) -> anyhow::Result<Arc<Self::Listener>> {
                self.inner.bind_tcp(options).await
            }
        }

        #[async_trait]
        impl VirtualUdpSocketFactory for ResponderPreBindHost {
            type Socket = crate::host::testkit::TestUdpSocket;

            async fn bind_udp(&self, options: UdpBindOptions) -> anyhow::Result<Arc<Self::Socket>> {
                self.inner.bind_udp(options).await
            }
        }

        fn build_peer_node<H>(
            peer_id: PeerId,
            ip: Ipv4Addr,
            host: Arc<H>,
        ) -> (
            Arc<PeerManagerCore>,
            CoreRuntimeConfigStore,
            Arc<L4MuxRuntime<H>>,
            mpsc::Receiver<HostPacket>,
        )
        where
            H: VirtualTcpSocketFactory
                + VirtualTcpListenerFactory
                + VirtualUdpSocketFactory
                + 'static,
        {
            let (nic_tx, nic_rx) = mpsc::channel(64);
            let mut core_cfg = CoreConfig {
                node: NodeConfig {
                    peer_id: Some(peer_id),
                    network_name: "lazy-init-unit".to_owned(),
                    ..Default::default()
                },
                ..Default::default()
            };
            core_cfg.routes.ipv4 = Some(IpPrefix {
                address: IpAddr::V4(ip),
                prefix_len: 24,
            });
            let peer_cfg = PeerRuntimeConfig {
                core: core_cfg,
                network_identity: NetworkIdentity {
                    network_name: "lazy-init-unit".to_owned(),
                    network_secret: Some("secret".to_owned()),
                    network_secret_digest: None,
                },
                stun_info: StunInfo::default(),
                feature_flags: PeerFeatureFlag {
                    l4_mux: true,
                    ..Default::default()
                },
                secure_mode: None,
                host_routing: HostRoutingPolicy::default(),
            };
            let peer_snapshot = Arc::new(PeerRuntimeSnapshot::new(
                peer_cfg.clone(),
                crate::proto::common::Flags::default(),
            ));
            let runtime_cfg = CoreRuntimeConfig::default();
            let store = CoreRuntimeConfigStore::new(runtime_cfg, peer_snapshot);
            let pm = Arc::new(
                PeerManagerCore::new_portable_for_test(
                    PortablePeerManagerConfig::new(peer_cfg),
                    nic_tx,
                )
                .unwrap(),
            );
            let l4_mux = L4MuxRuntime::new_with_options(
                store.clone(),
                pm.clone(),
                host,
                SocketContext::default(),
                super::super::runtime::L4MuxRuntimeOptions::default(),
            );
            (pm, store, l4_mux, nic_rx)
        }

        let init_ip = Ipv4Addr::new(198, 51, 100, 1);
        let resp_ip = Ipv4Addr::new(198, 51, 100, 2);

        let bind_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let init_host = Arc::new(crate::host::testkit::TestHost {
            tcp_bind_gate: Some(bind_gate.clone()),
            ..Default::default()
        });
        let (nat_tx, mut nat_rx) = mpsc::unbounded_channel();
        let resp_host = Arc::new(ResponderPreBindHost {
            inner: crate::host::testkit::TestHost {
                proxy_nat_connections: Some(nat_tx),
                ..Default::default()
            },
        });

        let (init_pm, init_store, init_l4_mux, _init_nic_rx) =
            build_peer_node(11, init_ip, init_host.clone());
        let init_id = init_pm.my_peer_id();
        let (resp_pm, _resp_store, resp_l4_mux, _resp_nic_rx) = loop {
            let node = build_peer_node(22, resp_ip, resp_host.clone());
            if node.0.my_peer_id() != init_id {
                break node;
            }
        };
        let resp_id = resp_pm.my_peer_id();
        init_pm.set_supports_pre_connect_local_bind(true);
        resp_pm.set_supports_pre_connect_local_bind(true);

        let (run_a, run_b) = tokio::join!(init_pm.run(), resp_pm.run());
        run_a.unwrap();
        run_b.unwrap();
        init_l4_mux.start().await;
        resp_l4_mux.start().await;
        let _init_l4_guard = init_pm
            .add_managed_packet_process_pipeline(Box::new(L4MuxPacketFilter::new(
                init_l4_mux.clone(),
            )))
            .await;
        let _resp_l4_guard = resp_pm
            .add_managed_packet_process_pipeline(Box::new(L4MuxPacketFilter::new(
                resp_l4_mux.clone(),
            )))
            .await;

        let source = L4MuxTunSource::new(
            init_pm.clone(),
            init_store,
            init_l4_mux.clone(),
            init_host.clone(),
            SocketContext::default(),
        );
        source.start().await.unwrap();
        assert_eq!(init_host.tcp_binds.load(Ordering::Acquire), 0);
        assert_eq!(init_host.active_tcp_listeners.load(Ordering::Acquire), 0);
        assert!(!source.service_started.load(Ordering::Acquire));

        let (c_raw, s_raw) = create_ring_tunnel_pair();
        let (c_r, c_w) = c_raw.split();
        let (s_r, s_w) = s_raw.split();
        let delayed_c_r = c_r.then(|pkt| async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            pkt
        });
        let c_tun: Box<dyn Tunnel> = Box::new(TunnelWrapper::new(
            delayed_c_r,
            c_w,
            Some(TunnelInfo {
                tunnel_type: "quic-hy2".to_owned(),
                local_addr: None,
                remote_addr: Some(
                    "quic-hy2://203.0.113.2:11014"
                        .parse::<url::Url>()
                        .unwrap()
                        .into(),
                ),
                resolved_remote_addr: None,
            }),
        ));
        let s_tun: Box<dyn Tunnel> = Box::new(TunnelWrapper::new(
            s_r,
            s_w,
            Some(TunnelInfo {
                tunnel_type: "quic-hy2".to_owned(),
                local_addr: None,
                remote_addr: Some(
                    "quic-hy2://203.0.113.1:51014"
                        .parse::<url::Url>()
                        .unwrap()
                        .into(),
                ),
                resolved_remote_addr: None,
            }),
        ));
        let (c_res, s_res) = tokio::join!(
            init_pm.add_client_tunnel(c_tun),
            resp_pm.add_tunnel_as_server_with_origin(s_tun, PeerConnectionOrigin::Listener),
        );
        c_res.unwrap();
        s_res.unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if init_pm.lookup_direct_peer_id_by_ipv4(resp_ip) == Some(resp_id)
                    && init_pm.active_tun_l4_mux_eligibility(resp_id).is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("direct quic-hy2 WAN route and L4Mux eligibility must converge");

        let src_v4 = SocketAddrV4::new(init_ip, 48_100);
        let dst_v4 = SocketAddrV4::new(resp_ip, 8080);
        let flow_key = DeferredSynFlowKey {
            src: src_v4,
            dst: dst_v4,
        };

        // 1. First intercepted SYN starts source-owned bind_tcp and blocks on bind_gate.
        let mut syn1 = make_tcp_syn_with_seq(src_v4, dst_v4, 10_000);
        syn1.fill_peer_manager_hdr(init_id, resp_id, PacketType::Data as u8);
        assert!(source.try_process_nic_packet(syn1).is_none());

        tokio::time::timeout(Duration::from_secs(2), async {
            while init_host.tcp_binds.load(Ordering::Acquire) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("first eligible SYN must initiate lazy bind_tcp");
        assert_eq!(init_host.active_tcp_listeners.load(Ordering::Acquire), 0);
        assert!(!source.service_started.load(Ordering::Acquire));

        // 2. Client RST cancels SYN #1 while bind_tcp is suspended; source-owned startup must
        //    remain alive instead of leaving TcpProxyService half-started with port 0.
        let mut rst1 = make_tcp_rst_packet(src_v4, dst_v4, 10_001);
        rst1.fill_peer_manager_hdr(init_id, resp_id, PacketType::Data as u8);
        assert!(source.try_process_nic_packet(rst1).is_none());
        assert!(!source.pending_syns.contains_key(&flow_key));

        // 3. SYN #2 arrives and is immediately superseded by different-ISN SYN #3 while bind_tcp
        //    is still suspended -> single-flight bind count remains 1.
        let mut syn2 = make_tcp_syn_with_seq(src_v4, dst_v4, 20_000);
        syn2.fill_peer_manager_hdr(init_id, resp_id, PacketType::Data as u8);
        assert!(source.try_process_nic_packet(syn2).is_none());
        let gen2 = source.pending_syns.get(&flow_key).unwrap().generation;

        let mut syn3 = make_tcp_syn_with_seq(src_v4, dst_v4, 30_000);
        syn3.fill_peer_manager_hdr(init_id, resp_id, PacketType::Data as u8);
        assert!(source.try_process_nic_packet(syn3).is_none());
        let gen3 = source.pending_syns.get(&flow_key).unwrap().generation;
        assert!(gen3 > gen2);
        assert_eq!(init_host.tcp_binds.load(Ordering::Acquire), 1);

        // 4. Release bind_gate: initialization completes Ready with non-zero local_port,
        //    and SYN #3 completes its remote L4Mux dial cleanly.
        bind_gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !source.service_started.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("lazy listener initialization must transition to Ready");
        let service = source.service.lock().unwrap().clone().unwrap();
        assert_eq!(init_host.tcp_binds.load(Ordering::Acquire), 1);
        assert_eq!(init_host.active_tcp_listeners.load(Ordering::Acquire), 1);
        assert_ne!(service.engine().local_port(), 0);

        let (connected_addr, _peer_duplex) =
            tokio::time::timeout(Duration::from_secs(2), nat_rx.recv())
                .await
                .expect("SYN #3 must complete remote L4Mux dial after lazy init finishes")
                .unwrap();
        assert_eq!(
            connected_addr.ip(),
            IpAddr::V4(Ipv4Addr::new(198, 51, 100, 254))
        );
        assert_ne!(connected_addr.port(), 0);

        source.stop().await;
        init_l4_mux.stop().await;
        resp_l4_mux.stop().await;

        // 5. Shutdown while bind_tcp is permanently pending MUST cancel startup promptly
        //    without deadlocking and roll back TcpProxyService lifecycle cleanly.
        let never_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let hang_host = Arc::new(crate::host::testkit::TestHost {
            tcp_bind_gate: Some(never_gate),
            ..Default::default()
        });
        let (hang_pm, hang_store, hang_l4_mux, _hang_nic_rx) =
            build_peer_node(33, Ipv4Addr::new(198, 51, 100, 3), hang_host.clone());
        let hang_source = L4MuxTunSource::new(
            hang_pm,
            hang_store,
            hang_l4_mux,
            hang_host.clone(),
            SocketContext::default(),
        );
        hang_source.start().await.unwrap();
        let hang_service = hang_source.service.lock().unwrap().clone().unwrap();

        let hang_source_task = hang_source.clone();
        let init_waiter =
            tokio::spawn(async move { hang_source_task.ensure_service_started().await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while hang_host.tcp_binds.load(Ordering::Acquire) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("second source must enter pending bind_tcp");

        tokio::time::timeout(Duration::from_millis(300), hang_source.stop())
            .await
            .expect("stop() must cancel pending bind_tcp immediately without deadlocking");
        assert!(init_waiter.await.unwrap().is_err());
        assert!(!hang_service.is_started());
        assert_eq!(hang_host.active_tcp_listeners.load(Ordering::Acquire), 0);
    }
}
