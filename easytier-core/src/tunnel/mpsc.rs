use std::{
    collections::VecDeque,
    num::NonZeroU32,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures::SinkExt;
use tokio::{
    sync::{
        Notify, OwnedSemaphorePermit, Semaphore,
        mpsc::{Receiver, Sender, channel, error::TrySendError},
    },
    task::JoinHandle,
};
use zerocopy::FromBytes;

use crate::{
    foundation::{
        stats::CounterHandle,
        time::{Instant, timeout},
    },
    packet::{
        ForeignNetworkPacketHeader, PEER_MANAGER_HEADER_SIZE, PacketType, ZCPacket,
        flow::derive_aqm_flow_hash,
    },
    peers::traffic_metrics::{TrafficKind, traffic_kind},
    proto::common::TunnelInfo,
    tunnel::{DatagramBypassSink, Tunnel, TunnelError, ZCPacketSink, ZCPacketStream},
};

pub(crate) const ORDINARY_QUEUE_CAPACITY: usize = 64;
pub(crate) const NETWORK_QUEUE_SLOTS: usize = 2048;

#[cfg(test)]
const MAX_PEER_NETWORK_SLOTS: usize = NETWORK_QUEUE_SLOTS / 2;

pub const L4MUX_DATA_MAX_SLOTS: usize = 128;
pub const L4MUX_CTRL_SLOTS: usize = 128;
const FQ_CODEL_L3_BUCKETS: usize = 2048;
const FQ_CODEL_L4MUX_BUCKETS: usize = 512;
pub const MAX_FLUSH_PACKETS: usize = 32;
pub const MAX_FLUSH_BYTES: usize = 64 * 1024;
const L4MUX_MSG_TYPE_DATA: u8 = 0x03;
const L4MUX_MSG_TYPE_FIN: u8 = 0x05;

const QUANTUM_BYTES: i32 = 2048;
const MIN_DEFICIT_BYTES: i32 = -16_384;
const CODEL_TARGET: Duration = Duration::from_millis(20);
const MAX_CODEL_TARGET: Duration = Duration::from_millis(30);
// Protects high-BDP startup before PeerConnPinger records baseline_rtt_us;
// once measured, codel_interval() adapts down to 100..650 ms.
const DEFAULT_CODEL_INTERVAL: Duration = Duration::from_millis(600);
const MIN_CODEL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_CODEL_INTERVAL: Duration = Duration::from_millis(650);

#[derive(Clone)]
pub(crate) struct MpscTunnelConfig {
    pub aqm_enabled: bool,
    pub l4_mux_data_slots: usize,
    pub expired_drops: Option<CounterHandle>,
}

impl std::fmt::Debug for MpscTunnelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MpscTunnelConfig")
            .field("aqm_enabled", &self.aqm_enabled)
            .field("l4_mux_data_slots", &self.l4_mux_data_slots)
            .field("expired_drops", &self.expired_drops.is_some())
            .finish()
    }
}

impl Default for MpscTunnelConfig {
    fn default() -> Self {
        Self {
            aqm_enabled: false,
            l4_mux_data_slots: L4MUX_DATA_MAX_SLOTS,
            expired_drops: None,
        }
    }
}

struct TrackedSlotPermit {
    _permit: OwnedSemaphorePermit,
    used: Arc<AtomicUsize>,
}

impl Drop for TrackedSlotPermit {
    fn drop(&mut self) {
        self.used.fetch_sub(1, Ordering::Relaxed);
    }
}

enum SlotPermit {
    Permit(#[allow(dead_code)] OwnedSemaphorePermit),
    TrackedNetwork(#[allow(dead_code)] TrackedSlotPermit),
}

struct SlotLease {
    _slot: Option<SlotPermit>,
    _l4_mux_data_slot: Option<OwnedSemaphorePermit>,
}

struct QueuedCountGuard {
    counter: Arc<AtomicUsize>,
    count: usize,
}

impl QueuedCountGuard {
    fn new(counter: Arc<AtomicUsize>, count: usize) -> Self {
        if count > 0 {
            counter.fetch_add(count, Ordering::Relaxed);
        }
        Self { counter, count }
    }

    fn take_one(&mut self) -> Self {
        debug_assert!(self.count > 0);
        self.count = self.count.saturating_sub(1);
        Self {
            counter: self.counter.clone(),
            count: 1,
        }
    }
}

impl Drop for QueuedCountGuard {
    fn drop(&mut self) {
        if self.count > 0 {
            self.counter.fetch_sub(self.count, Ordering::Relaxed);
        }
    }
}

struct QueuedPacket {
    packet: ZCPacket,
    slot_lease: Option<Arc<SlotLease>>,
    queued_guard: QueuedCountGuard,
    enqueued_at: Option<Instant>,
}

struct ScheduledPacket {
    packet: ZCPacket,
    _slot_lease: Option<Arc<SlotLease>>,
    _queued_guard: QueuedCountGuard,
    enqueued_at: Option<Instant>,
}

pub(crate) fn is_heartbeat(packet: &ZCPacket) -> bool {
    packet.peer_manager_header().is_some_and(|header| {
        header.packet_type == PacketType::Ping as u8 || header.packet_type == PacketType::Pong as u8
    })
}

fn is_l4_mux_tcp_data(packet: &ZCPacket) -> bool {
    let Some(header) = packet.peer_manager_header() else {
        return false;
    };
    if header.packet_type == PacketType::L4MuxTcp as u8 {
        return packet.l4_mux_is_data()
            || header.is_encrypted()
            || packet.payload().get(1).copied() == Some(L4MUX_MSG_TYPE_DATA);
    }
    if header.packet_type == PacketType::ForeignNetworkPacket as u8
        && !header.is_encrypted()
        && !header.is_compressed()
        && let Some((inner_hdr, _)) = packet.foreign_network_inner_packet_info()
    {
        return inner_hdr.packet_type == PacketType::L4MuxTcp as u8
            && (packet.l4_mux_is_data()
                || inner_hdr.is_encrypted()
                || foreign_inner_l4_mux_is_data(packet));
    }
    false
}

fn is_l4_mux_tcp_control(packet: &ZCPacket) -> bool {
    let Some(header) = packet.peer_manager_header() else {
        return false;
    };
    if header.packet_type == PacketType::L4MuxTcp as u8 {
        return !header.is_encrypted() && !is_l4_mux_tcp_data(packet);
    }
    if header.packet_type == PacketType::ForeignNetworkPacket as u8
        && !header.is_encrypted()
        && !header.is_compressed()
        && let Some((inner_hdr, _)) = packet.foreign_network_inner_packet_info()
    {
        return inner_hdr.packet_type == PacketType::L4MuxTcp as u8
            && !inner_hdr.is_encrypted()
            && !packet.l4_mux_is_data()
            && !foreign_inner_l4_mux_is_data(packet);
    }
    false
}

fn foreign_inner_l4_mux_msg_type(packet: &ZCPacket) -> Option<u8> {
    let payload = packet.payload();
    let fhdr = ForeignNetworkPacketHeader::ref_from_prefix(payload)?;
    let inner = payload.get(fhdr.get_header_len()..)?;
    inner.get(PEER_MANAGER_HEADER_SIZE + 1).copied()
}

fn foreign_inner_l4_mux_is_data(packet: &ZCPacket) -> bool {
    foreign_inner_l4_mux_msg_type(packet) == Some(L4MUX_MSG_TYPE_DATA)
}

fn is_l4_mux_tcp_fin(packet: &ZCPacket) -> bool {
    let Some(header) = packet.peer_manager_header() else {
        return false;
    };
    if header.packet_type == PacketType::L4MuxTcp as u8 {
        return !header.is_encrypted()
            && packet.payload().get(1).copied() == Some(L4MUX_MSG_TYPE_FIN);
    }
    if header.packet_type == PacketType::ForeignNetworkPacket as u8
        && !header.is_encrypted()
        && !header.is_compressed()
        && let Some((inner_hdr, _)) = packet.foreign_network_inner_packet_info()
    {
        return inner_hdr.packet_type == PacketType::L4MuxTcp as u8
            && !inner_hdr.is_encrypted()
            && foreign_inner_l4_mux_msg_type(packet) == Some(L4MUX_MSG_TYPE_FIN);
    }
    false
}

pub(crate) fn is_unencrypted_aqm_droppable(packet: &ZCPacket) -> bool {
    let Some(header) = packet.peer_manager_header() else {
        return false;
    };
    if header.is_encrypted() || header.packet_type == PacketType::L4MuxTcp as u8 {
        return false;
    }
    if header.packet_type == PacketType::ForeignNetworkPacket as u8 {
        return !header.is_compressed()
            && packet
                .foreign_network_inner_packet_info()
                .is_some_and(|(inner_hdr, _)| {
                    inner_hdr.packet_type != PacketType::L4MuxTcp as u8
                        && traffic_kind(inner_hdr.packet_type) == TrafficKind::Data
                });
    }
    traffic_kind(header.packet_type) == TrafficKind::Data
}

fn can_expire(packet: &ZCPacket) -> bool {
    let Some(header) = packet.peer_manager_header() else {
        return false;
    };
    if header.packet_type == PacketType::L4MuxTcp as u8 {
        return false;
    }
    if header.packet_type == PacketType::ForeignNetworkPacket as u8 {
        return packet.is_aqm_droppable()
            || (!header.is_encrypted()
                && !header.is_compressed()
                && packet
                    .foreign_network_inner_packet_info()
                    .is_some_and(|(inner_hdr, _)| {
                        inner_hdr.packet_type != PacketType::L4MuxTcp as u8
                            && traffic_kind(inner_hdr.packet_type) == TrafficKind::Data
                    }));
    }
    packet.is_aqm_droppable() || traffic_kind(header.packet_type) == TrafficKind::Data
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListState {
    Idle,
    New,
    Old,
}

struct FlowBucket {
    queue: VecDeque<ScheduledPacket>,
    deficit_bytes: i32,
    list_state: ListState,
    aqm_droppable: bool,
    first_above_time: Option<Instant>,
    drop_next: Option<Instant>,
    dropping: bool,
    count: u32,
    last_count: u32,
}

impl FlowBucket {
    fn new(aqm_droppable: bool) -> Self {
        Self {
            queue: VecDeque::new(),
            deficit_bytes: 0,
            list_state: ListState::Idle,
            aqm_droppable,
            first_above_time: None,
            drop_next: None,
            dropping: false,
            count: 0,
            last_count: 0,
        }
    }

    fn clear(&mut self) {
        self.queue.clear();
        self.deficit_bytes = 0;
        self.list_state = ListState::Idle;
        self.first_above_time = None;
        self.drop_next = None;
        self.dropping = false;
        self.count = 0;
        self.last_count = 0;
    }
}

enum QueueClass {
    Control,
    L3(NonZeroU32),
    L4Mux(NonZeroU32),
}

fn classify_packet(packet: &ZCPacket) -> QueueClass {
    let Some(hdr) = packet.peer_manager_header() else {
        return QueueClass::Control;
    };
    let hash_or_one =
        || derive_aqm_flow_hash(packet).unwrap_or_else(|| NonZeroU32::new(1).unwrap());

    if hdr.packet_type == PacketType::ForeignNetworkPacket as u8 {
        if can_expire(packet) {
            return QueueClass::L3(hash_or_one());
        }
        if !hdr.is_encrypted()
            && !hdr.is_compressed()
            && let Some((inner_hdr, _)) = packet.foreign_network_inner_packet_info()
        {
            if inner_hdr.packet_type == PacketType::L4MuxTcp as u8
                && (packet.l4_mux_is_data()
                    || inner_hdr.is_encrypted()
                    || matches!(
                        foreign_inner_l4_mux_msg_type(packet),
                        Some(L4MUX_MSG_TYPE_DATA | L4MUX_MSG_TYPE_FIN)
                    ))
            {
                return QueueClass::L4Mux(hash_or_one());
            }
            return QueueClass::Control;
        }
        if hdr.is_encrypted()
            || hdr.is_compressed()
            || packet.flow_key().is_some()
            || packet.flow_hash().is_some()
            || packet.l4_mux_is_data()
        {
            return QueueClass::L4Mux(hash_or_one());
        }
        return QueueClass::Control;
    }

    if hdr.packet_type == PacketType::L4MuxTcp as u8 {
        if is_l4_mux_tcp_data(packet) || is_l4_mux_tcp_fin(packet) || hdr.is_encrypted() {
            return QueueClass::L4Mux(hash_or_one());
        }
        return QueueClass::Control;
    }

    if traffic_kind(hdr.packet_type) == TrafficKind::Control {
        return QueueClass::Control;
    }

    QueueClass::L3(hash_or_one())
}

fn control_law(t: Instant, interval: Duration, count: u32) -> Instant {
    let denom = f64::from(count.max(1)).sqrt();
    let step_ns = (interval.as_nanos() as f64 / denom).round() as u64;
    t + Duration::from_nanos(step_ns.max(1))
}

fn eval_ok_to_drop(
    b: &mut FlowBucket,
    pkt: &ScheduledPacket,
    now: Instant,
    target: Duration,
    interval: Duration,
) -> bool {
    let Some(enqueued_at) = pkt.enqueued_at else {
        b.first_above_time = None;
        return false;
    };
    if !b.aqm_droppable || b.queue.is_empty() {
        b.first_above_time = None;
        return false;
    }
    let sojourn = now.saturating_duration_since(enqueued_at);
    if sojourn < target {
        b.first_above_time = None;
        return false;
    }
    match b.first_above_time {
        None => {
            b.first_above_time = Some(now);
            false
        }
        Some(first) => now >= first + interval,
    }
}

fn codel_dequeue_bucket(
    b: &mut FlowBucket,
    now: Instant,
    target: Duration,
    interval: Duration,
    expired_drops: Option<&CounterHandle>,
) -> Option<ScheduledPacket> {
    let mut pkt = b.queue.pop_front()?;
    let mut ok_to_drop = eval_ok_to_drop(b, &pkt, now, target, interval);
    if b.dropping {
        if !ok_to_drop {
            b.dropping = false;
        } else {
            while b.dropping {
                let Some(drop_at) = b.drop_next else {
                    break;
                };
                if now < drop_at {
                    break;
                }
                drop(pkt);
                if let Some(counter) = expired_drops {
                    counter.inc();
                }
                b.count = b.count.saturating_add(1);
                let Some(next_pkt) = b.queue.pop_front() else {
                    b.dropping = false;
                    return None;
                };
                pkt = next_pkt;
                ok_to_drop = eval_ok_to_drop(b, &pkt, now, target, interval);
                if !ok_to_drop {
                    b.dropping = false;
                } else {
                    b.drop_next = Some(control_law(drop_at, interval, b.count));
                }
            }
        }
    } else if ok_to_drop {
        drop(pkt);
        if let Some(counter) = expired_drops {
            counter.inc();
        }
        let Some(next_pkt) = b.queue.pop_front() else {
            b.dropping = false;
            return None;
        };
        pkt = next_pkt;
        let ok_next = eval_ok_to_drop(b, &pkt, now, target, interval);
        b.dropping = ok_next;
        let delta = b.count.saturating_sub(b.last_count);
        b.count = if delta > 1
            && b.drop_next
                .is_some_and(|dn| now.saturating_duration_since(dn) < interval * 16)
        {
            delta
        } else {
            1
        };
        b.drop_next = Some(control_law(now, interval, b.count));
        b.last_count = b.count;
    }
    Some(pkt)
}

struct FqCodelScheduler {
    control_queue: VecDeque<ScheduledPacket>,
    buckets: Vec<FlowBucket>,
    l3_buckets: usize,
    l4mux_buckets: usize,
    new_flows: VecDeque<usize>,
    old_flows: VecDeque<usize>,
    paused_buckets: Vec<(usize, bool)>,
    baseline_rtt_us: Arc<AtomicU32>,
}

impl FqCodelScheduler {
    fn new(baseline_rtt_us: Arc<AtomicU32>) -> Self {
        let l3_buckets = FQ_CODEL_L3_BUCKETS;
        let l4mux_buckets = FQ_CODEL_L4MUX_BUCKETS;
        let mut buckets = Vec::with_capacity(l3_buckets + l4mux_buckets);
        for _ in 0..l3_buckets {
            buckets.push(FlowBucket::new(true));
        }
        for _ in 0..l4mux_buckets {
            buckets.push(FlowBucket::new(false));
        }
        Self {
            control_queue: VecDeque::new(),
            buckets,
            l3_buckets,
            l4mux_buckets,
            new_flows: VecDeque::new(),
            old_flows: VecDeque::new(),
            paused_buckets: Vec::new(),
            baseline_rtt_us,
        }
    }

    fn codel_target(&self) -> Duration {
        let rtt_us = self.baseline_rtt_us.load(Ordering::Relaxed);
        if rtt_us == 0 {
            CODEL_TARGET
        } else {
            Duration::from_micros(u64::from(rtt_us) / 6).clamp(CODEL_TARGET, MAX_CODEL_TARGET)
        }
    }

    fn codel_interval(&self) -> Duration {
        let rtt_us = self.baseline_rtt_us.load(Ordering::Relaxed);
        if rtt_us == 0 {
            DEFAULT_CODEL_INTERVAL
        } else {
            let scaled_us = if rtt_us <= 100_000 {
                u64::from(rtt_us).saturating_mul(2)
            } else {
                u64::from(rtt_us).saturating_mul(4)
            };
            Duration::from_micros(scaled_us).clamp(MIN_CODEL_INTERVAL, MAX_CODEL_INTERVAL)
        }
    }

    fn enqueue(&mut self, scheduled: ScheduledPacket) {
        let idx = match classify_packet(&scheduled.packet) {
            QueueClass::Control => {
                self.control_queue.push_back(scheduled);
                return;
            }
            QueueClass::L3(hash) => (hash.get() as usize) % self.l3_buckets,
            QueueClass::L4Mux(hash) => {
                self.l3_buckets + ((hash.get() as usize) % self.l4mux_buckets)
            }
        };
        let b = &mut self.buckets[idx];
        b.queue.push_back(scheduled);
        if b.list_state == ListState::Idle {
            b.deficit_bytes = QUANTUM_BYTES;
            b.list_state = ListState::New;
            self.new_flows.push_back(idx);
        }
    }

    fn pop_active_bucket(&mut self) -> Option<(usize, bool)> {
        loop {
            let (idx, from_new) = if let Some(idx) = self.new_flows.pop_front() {
                (idx, true)
            } else if let Some(idx) = self.old_flows.pop_front() {
                (idx, false)
            } else {
                return None;
            };
            let b = &mut self.buckets[idx];
            if b.queue.is_empty() {
                if from_new && !self.old_flows.is_empty() {
                    b.deficit_bytes = QUANTUM_BYTES;
                    b.list_state = ListState::Old;
                    self.old_flows.push_back(idx);
                } else {
                    b.list_state = ListState::Idle;
                }
                continue;
            }
            if b.deficit_bytes <= 0 {
                b.deficit_bytes += QUANTUM_BYTES;
                b.list_state = ListState::Old;
                self.old_flows.push_back(idx);
                continue;
            }
            return Some((idx, from_new));
        }
    }

    fn peek_next_len_and_bulk(&mut self) -> Option<(usize, bool)> {
        if let Some(ctrl) = self.control_queue.front() {
            return Some((ctrl.packet.buf_len(), false));
        }
        let (idx, from_new) = self.pop_active_bucket()?;
        let len = self.buckets[idx].queue.front().map(|s| s.packet.buf_len());
        let is_bulk = idx >= self.l3_buckets;
        if from_new {
            self.new_flows.push_front(idx);
        } else {
            self.old_flows.push_front(idx);
        }
        len.map(|l| (l, is_bulk))
    }

    fn dequeue(&mut self, now: Instant, expired_drops: Option<&CounterHandle>) -> Option<ZCPacket> {
        if let Some(ctrl) = self.control_queue.pop_front() {
            return Some(ctrl.packet);
        }
        let target = self.codel_target();
        let interval = self.codel_interval();
        loop {
            let (idx, from_new) = self.pop_active_bucket()?;
            let b = &mut self.buckets[idx];
            let pkt_opt = if b.aqm_droppable {
                codel_dequeue_bucket(b, now, target, interval, expired_drops)
            } else {
                b.queue.pop_front()
            };
            let Some(scheduled) = pkt_opt else {
                if from_new && !self.old_flows.is_empty() {
                    b.deficit_bytes = QUANTUM_BYTES;
                    b.list_state = ListState::Old;
                    self.old_flows.push_back(idx);
                } else {
                    b.list_state = ListState::Idle;
                }
                continue;
            };
            let pkt_bytes = scheduled.packet.buf_len().min(i32::MAX as usize) as i32;
            b.deficit_bytes = (b.deficit_bytes - pkt_bytes).max(MIN_DEFICIT_BYTES);
            if b.queue.is_empty() {
                if from_new && !self.old_flows.is_empty() {
                    b.deficit_bytes = QUANTUM_BYTES;
                    b.list_state = ListState::Old;
                    self.old_flows.push_back(idx);
                } else {
                    b.list_state = ListState::Idle;
                }
            } else if from_new {
                self.new_flows.push_front(idx);
            } else {
                self.old_flows.push_front(idx);
            }
            return Some(scheduled.packet);
        }
    }

    fn has_bypass(&self, can_bypass: &(dyn Fn(&ZCPacket) -> bool + Send + Sync)) -> bool {
        if self.control_queue.iter().any(|s| can_bypass(&s.packet)) {
            return true;
        }
        self.new_flows
            .iter()
            .chain(self.old_flows.iter())
            .any(|&idx| {
                self.buckets[idx]
                    .queue
                    .front()
                    .is_some_and(|s| can_bypass(&s.packet))
            })
    }

    fn restore_paused_buckets(&mut self) {
        while let Some((idx, from_new)) = self.paused_buckets.pop() {
            if from_new {
                self.new_flows.push_front(idx);
            } else {
                self.old_flows.push_front(idx);
            }
        }
    }

    fn dequeue_bypass(
        &mut self,
        now: Instant,
        expired_drops: Option<&CounterHandle>,
        can_bypass: &(dyn Fn(&ZCPacket) -> bool + Send + Sync),
    ) -> Option<ZCPacket> {
        if let Some(pos) = self
            .control_queue
            .iter()
            .position(|s| can_bypass(&s.packet))
        {
            return self.control_queue.remove(pos).map(|s| s.packet);
        }
        let target = self.codel_target();
        let interval = self.codel_interval();
        self.paused_buckets.clear();
        loop {
            let Some((idx, from_new)) = self.pop_active_bucket() else {
                self.restore_paused_buckets();
                return None;
            };
            let front_can_bypass = self.buckets[idx]
                .queue
                .front()
                .is_some_and(|s| can_bypass(&s.packet));
            if !front_can_bypass {
                self.paused_buckets.push((idx, from_new));
                continue;
            }
            let b = &mut self.buckets[idx];
            let pkt_opt = if b.aqm_droppable {
                codel_dequeue_bucket(b, now, target, interval, expired_drops)
            } else {
                b.queue.pop_front()
            };
            let Some(scheduled) = pkt_opt else {
                let has_old = !self.old_flows.is_empty()
                    || self.paused_buckets.iter().any(|(_, fn_flag)| !*fn_flag);
                if from_new && has_old {
                    b.deficit_bytes = QUANTUM_BYTES;
                    b.list_state = ListState::Old;
                    self.old_flows.push_back(idx);
                } else {
                    b.list_state = ListState::Idle;
                }
                continue;
            };
            if !can_bypass(&scheduled.packet) {
                b.queue.push_front(scheduled);
                self.paused_buckets.push((idx, from_new));
                continue;
            }
            let pkt_bytes = scheduled.packet.buf_len().min(i32::MAX as usize) as i32;
            b.deficit_bytes = (b.deficit_bytes - pkt_bytes).max(MIN_DEFICIT_BYTES);
            if b.queue.is_empty() {
                let has_old = !self.old_flows.is_empty()
                    || self.paused_buckets.iter().any(|(_, fn_flag)| !*fn_flag);
                if from_new && has_old {
                    b.deficit_bytes = QUANTUM_BYTES;
                    b.list_state = ListState::Old;
                    self.old_flows.push_back(idx);
                } else {
                    b.list_state = ListState::Idle;
                }
            } else if from_new {
                self.new_flows.push_front(idx);
            } else {
                self.old_flows.push_front(idx);
            }
            self.restore_paused_buckets();
            return Some(scheduled.packet);
        }
    }

    fn clear(&mut self) {
        self.control_queue.clear();
        self.paused_buckets.clear();
        for idx in self.new_flows.drain(..).chain(self.old_flows.drain(..)) {
            self.buckets[idx].clear();
        }
    }
}

#[derive(Clone)]
pub struct MpscTunnelSender {
    sender: Sender<QueuedPacket>,
    heartbeat: Option<Sender<QueuedPacket>>,
    base_slots: Option<Arc<Semaphore>>,
    network_slots: Option<Arc<Semaphore>>,
    network_slots_used: Option<Arc<AtomicUsize>>,
    l4_mux_data_slots: Option<Arc<Semaphore>>,
    l4_mux_ctrl_slots: Option<Arc<Semaphore>>,
    baseline_rtt_us: Option<Arc<AtomicU32>>,
    queued_items: Arc<AtomicUsize>,
    ordinary_capacity: usize,
    max_peer_network_slots: usize,
    sent_count: Arc<AtomicUsize>,
    aqm_enabled: bool,
}

impl MpscTunnelSender {
    pub(crate) fn set_network_slots(&mut self, slots: Arc<Semaphore>) {
        self.network_slots = Some(slots);
    }

    pub(crate) fn set_baseline_rtt_us(&self, rtt_us: u32) {
        if let Some(baseline_rtt_us) = &self.baseline_rtt_us {
            baseline_rtt_us.store(rtt_us, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    pub(crate) fn queued_items_count(&self) -> usize {
        self.queued_items.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn network_slots_used_count(&self) -> usize {
        self.network_slots_used
            .as_ref()
            .map_or(0, |used| used.load(Ordering::Relaxed))
    }

    fn try_claim_peer_network_budget(used: &AtomicUsize, max_slots: usize) -> bool {
        let mut cur = used.load(Ordering::Relaxed);
        loop {
            if cur >= max_slots {
                return false;
            }
            match used.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    fn try_acquire_network_slot(&self) -> Option<SlotPermit> {
        let network_slots = self.network_slots.as_ref()?;
        let used = self.network_slots_used.as_ref()?;
        if !Self::try_claim_peer_network_budget(used, self.max_peer_network_slots) {
            return None;
        }
        match network_slots.clone().try_acquire_owned() {
            Ok(permit) => Some(SlotPermit::TrackedNetwork(TrackedSlotPermit {
                _permit: permit,
                used: used.clone(),
            })),
            Err(_) => {
                used.fetch_sub(1, Ordering::Relaxed);
                None
            }
        }
    }

    fn prepare(
        &self,
        packet: ZCPacket,
    ) -> Result<(&Sender<QueuedPacket>, QueuedPacket), TunnelError> {
        if let Some(heartbeat) = &self.heartbeat
            && is_heartbeat(&packet)
        {
            return Ok((
                heartbeat,
                QueuedPacket {
                    packet,
                    slot_lease: None,
                    queued_guard: QueuedCountGuard::new(self.queued_items.clone(), 0),
                    enqueued_at: None,
                },
            ));
        }
        if self.sender.is_closed() {
            return Err(TunnelError::Shutdown);
        }
        let is_connection = self.heartbeat.is_some();
        let item_count = if is_connection { packet.batch_len() } else { 1 };
        if is_l4_mux_tcp_control(&packet)
            && let Some(ctrl_slots) = &self.l4_mux_ctrl_slots
        {
            let ctrl_slot = ctrl_slots
                .clone()
                .try_acquire_owned()
                .map_err(|_| TunnelError::BufferFull)?;
            let lease = Arc::new(SlotLease {
                _slot: Some(SlotPermit::Permit(ctrl_slot)),
                _l4_mux_data_slot: None,
            });
            return Ok((
                &self.sender,
                QueuedPacket {
                    packet,
                    slot_lease: Some(lease),
                    queued_guard: QueuedCountGuard::new(self.queued_items.clone(), item_count),
                    enqueued_at: None,
                },
            ));
        }
        let l4_mux_data_slot = if is_l4_mux_tcp_data(&packet)
            && let Some(l4_mux_slots) = &self.l4_mux_data_slots
        {
            Some(
                l4_mux_slots
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| TunnelError::BufferFull)?,
            )
        } else {
            None
        };
        let slot = if let Some(base_slots) = &self.base_slots {
            Some(
                base_slots
                    .clone()
                    .try_acquire_owned()
                    .ok()
                    .map(SlotPermit::Permit)
                    .or_else(|| self.try_acquire_network_slot())
                    .ok_or(TunnelError::BufferFull)?,
            )
        } else {
            None
        };
        let enqueued_at =
            (self.aqm_enabled && slot.is_some() && can_expire(&packet)).then(Instant::now);
        let slot_lease = if slot.is_some() || l4_mux_data_slot.is_some() {
            Some(Arc::new(SlotLease {
                _slot: slot,
                _l4_mux_data_slot: l4_mux_data_slot,
            }))
        } else {
            None
        };
        Ok((
            &self.sender,
            QueuedPacket {
                packet,
                slot_lease,
                queued_guard: QueuedCountGuard::new(self.queued_items.clone(), item_count),
                enqueued_at,
            },
        ))
    }

    async fn acquire_slot(&self) -> Option<SlotPermit> {
        let base_slots = self.base_slots.as_ref()?;
        if let Ok(permit) = base_slots.clone().try_acquire_owned() {
            return Some(SlotPermit::Permit(permit));
        }
        if let Some(permit) = self.try_acquire_network_slot() {
            return Some(permit);
        }
        if let Some(network_slots) = &self.network_slots
            && let Some(used) = &self.network_slots_used
            && used.load(Ordering::Relaxed) < self.max_peer_network_slots
        {
            tokio::select! {
                permit = base_slots.clone().acquire_owned() => permit.ok().map(SlotPermit::Permit),
                permit = network_slots.clone().acquire_owned() => {
                    let permit = permit.ok()?;
                    if Self::try_claim_peer_network_budget(used, self.max_peer_network_slots) {
                        Some(SlotPermit::TrackedNetwork(TrackedSlotPermit {
                            _permit: permit,
                            used: used.clone(),
                        }))
                    } else {
                        drop(permit);
                        base_slots.clone().acquire_owned().await.ok().map(SlotPermit::Permit)
                    }
                }
            }
        } else {
            base_slots
                .clone()
                .acquire_owned()
                .await
                .ok()
                .map(SlotPermit::Permit)
        }
    }

    pub async fn send_reliable(
        &self,
        item: ZCPacket,
        wait_timeout: Duration,
    ) -> Result<(), TunnelError> {
        if let Some(heartbeat) = &self.heartbeat
            && is_heartbeat(&item)
        {
            let queued = QueuedPacket {
                packet: item,
                slot_lease: None,
                queued_guard: QueuedCountGuard::new(self.queued_items.clone(), 0),
                enqueued_at: None,
            };
            return match heartbeat.try_send(queued) {
                Ok(()) => Ok(()),
                Err(TrySendError::Full(queued)) => heartbeat
                    .send(queued)
                    .await
                    .map_err(|_| TunnelError::Shutdown),
                Err(TrySendError::Closed(_)) => Err(TunnelError::Shutdown),
            };
        }

        if self.sender.is_closed() {
            return Err(TunnelError::Shutdown);
        }

        let is_connection = self.heartbeat.is_some();
        let item_count = if is_connection { item.batch_len() } else { 1 };
        let send_fut = async {
            let (slot, l4_mux_data_slot, enqueued_at) = if is_l4_mux_tcp_control(&item)
                && let Some(ctrl_slots) = &self.l4_mux_ctrl_slots
            {
                let ctrl_slot = match ctrl_slots.clone().try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => ctrl_slots
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|_| TunnelError::Shutdown)?,
                };
                (Some(SlotPermit::Permit(ctrl_slot)), None, None)
            } else {
                let l4_mux_data_slot = if is_l4_mux_tcp_data(&item)
                    && let Some(l4_mux_slots) = &self.l4_mux_data_slots
                {
                    let permit = match l4_mux_slots.clone().try_acquire_owned() {
                        Ok(permit) => permit,
                        Err(_) => l4_mux_slots
                            .clone()
                            .acquire_owned()
                            .await
                            .map_err(|_| TunnelError::Shutdown)?,
                    };
                    Some(permit)
                } else {
                    None
                };

                let slot = if self.base_slots.is_some() {
                    Some(self.acquire_slot().await.ok_or(TunnelError::Shutdown)?)
                } else {
                    None
                };

                let enqueued_at =
                    (self.aqm_enabled && slot.is_some() && can_expire(&item)).then(Instant::now);
                (slot, l4_mux_data_slot, enqueued_at)
            };

            let slot_lease = if slot.is_some() || l4_mux_data_slot.is_some() {
                Some(Arc::new(SlotLease {
                    _slot: slot,
                    _l4_mux_data_slot: l4_mux_data_slot,
                }))
            } else {
                None
            };
            let queued = QueuedPacket {
                packet: item,
                slot_lease,
                queued_guard: QueuedCountGuard::new(self.queued_items.clone(), item_count),
                enqueued_at,
            };

            match self.sender.try_send(queued) {
                Ok(()) => Ok(()),
                Err(TrySendError::Full(queued)) => self
                    .sender
                    .send(queued)
                    .await
                    .map_err(|_| TunnelError::Shutdown),
                Err(TrySendError::Closed(_)) => Err(TunnelError::Shutdown),
            }
        };

        tokio::select! {
            biased;
            _ = self.sender.closed() => Err(TunnelError::Shutdown),
            res = timeout(wait_timeout, send_fut) => match res {
                Ok(inner) => inner,
                Err(elapsed) => Err(TunnelError::Timeout(elapsed)),
            },
        }
    }

    pub async fn send(&self, item: ZCPacket) -> Result<(), TunnelError> {
        let (sender, item) = self.prepare(item)?;
        match sender.try_send(item) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(item)) => {
                sender.send(item).await.map_err(|_| TunnelError::Shutdown)
            }
            Err(TrySendError::Closed(_)) => Err(TunnelError::Shutdown),
        }
    }

    pub fn try_send(&self, item: ZCPacket) -> Result<(), TunnelError> {
        let (sender, item) = self.prepare(item)?;
        sender.try_send(item).map_err(|e| match e {
            TrySendError::Full(_) => TunnelError::BufferFull,
            TrySendError::Closed(_) => TunnelError::Shutdown,
        })
    }

    pub(crate) fn should_yield_after_send(&self) -> bool {
        let occupied = self.queued_items.load(Ordering::Relaxed);
        if occupied < self.ordinary_capacity {
            return false;
        }
        let sent_count = self
            .sent_count
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        (sent_count & 0xf) == 0
    }
}

/// Only connection writers expand batches. Internal RPC rings keep one entry
/// per RPC. Ordinary fragments stay FIFO within each flow bucket.
pub(crate) struct MpscTunnelReceiver {
    receiver: Receiver<QueuedPacket>,
    heartbeat: Option<Receiver<QueuedPacket>>,
    expired_drops: Option<CounterHandle>,
    peeked_heartbeat: Option<ZCPacket>,
    non_conn_pending: Option<ZCPacket>,
    scheduler: Option<FqCodelScheduler>,
    receiver_closed: bool,
    heartbeat_closed: bool,
}

impl MpscTunnelReceiver {
    pub(crate) fn channel(connection: bool) -> (MpscTunnelSender, Self) {
        Self::channel_with_options(connection, connection, None)
    }

    pub(crate) fn channel_with_options(
        connection: bool,
        aqm_enabled: bool,
        expired_drops: Option<CounterHandle>,
    ) -> (MpscTunnelSender, Self) {
        Self::channel_with_config(
            connection,
            MpscTunnelConfig {
                aqm_enabled,
                expired_drops,
                ..MpscTunnelConfig::default()
            },
        )
    }

    pub(crate) fn channel_with_config(
        connection: bool,
        config: MpscTunnelConfig,
    ) -> (MpscTunnelSender, Self) {
        let ordinary_capacity = ORDINARY_QUEUE_CAPACITY;
        let max_peer_network_slots = NETWORK_QUEUE_SLOTS / 2;
        let l4_mux_data_slots = config.l4_mux_data_slots.max(1);
        let (sender, receiver) = channel(if connection {
            ordinary_capacity + max_peer_network_slots + L4MUX_CTRL_SLOTS
        } else {
            ordinary_capacity
        });
        let (heartbeat_tx, heartbeat_rx) = if connection {
            let (tx, rx) = channel(8);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let baseline_rtt_us = connection.then(|| Arc::new(AtomicU32::new(0)));
        let aqm_enabled = connection && config.aqm_enabled;
        let queued_items = Arc::new(AtomicUsize::new(0));
        let scheduler = baseline_rtt_us
            .as_ref()
            .map(|rtt| FqCodelScheduler::new(rtt.clone()));
        (
            MpscTunnelSender {
                sender,
                heartbeat: heartbeat_tx,
                base_slots: connection.then(|| Arc::new(Semaphore::new(ordinary_capacity))),
                network_slots: None,
                network_slots_used: connection.then(|| Arc::new(AtomicUsize::new(0))),
                l4_mux_data_slots: connection.then(|| Arc::new(Semaphore::new(l4_mux_data_slots))),
                l4_mux_ctrl_slots: connection.then(|| Arc::new(Semaphore::new(L4MUX_CTRL_SLOTS))),
                baseline_rtt_us,
                queued_items,
                ordinary_capacity,
                max_peer_network_slots,
                sent_count: Arc::new(AtomicUsize::new(0)),
                aqm_enabled,
            },
            Self {
                receiver,
                heartbeat: heartbeat_rx,
                expired_drops: config.expired_drops,
                peeked_heartbeat: None,
                non_conn_pending: None,
                scheduler,
                receiver_closed: false,
                heartbeat_closed: !connection,
            },
        )
    }

    fn enqueue_into_scheduler(scheduler: &mut FqCodelScheduler, queued: QueuedPacket) {
        let QueuedPacket {
            mut packet,
            slot_lease,
            mut queued_guard,
            enqueued_at,
        } = queued;
        let rest = packet.take_batch();
        let first_guard = queued_guard.take_one();
        scheduler.enqueue(ScheduledPacket {
            packet,
            _slot_lease: slot_lease.clone(),
            _queued_guard: first_guard,
            enqueued_at,
        });
        for sub_packet in rest {
            let sub_guard = queued_guard.take_one();
            scheduler.enqueue(ScheduledPacket {
                packet: sub_packet,
                _slot_lease: slot_lease.clone(),
                _queued_guard: sub_guard,
                enqueued_at,
            });
        }
        debug_assert_eq!(queued_guard.count, 0);
    }

    fn drain_into_scheduler(&mut self) {
        let Some(scheduler) = self.scheduler.as_mut() else {
            return;
        };
        while let Ok(queued) = self.receiver.try_recv() {
            Self::enqueue_into_scheduler(scheduler, queued);
        }
    }

    fn peek_next_len(&mut self) -> Option<usize> {
        self.peek_next_len_and_bulk().map(|(len, _)| len)
    }

    fn peek_next_len_and_bulk(&mut self) -> Option<(usize, bool)> {
        self.drain_into_scheduler();
        if self.peeked_heartbeat.is_none()
            && let Some(heartbeat) = &mut self.heartbeat
            && let Ok(packet) = heartbeat.try_recv()
        {
            self.peeked_heartbeat = Some(packet.packet);
        }
        if let Some(hb) = &self.peeked_heartbeat {
            return Some((hb.buf_len(), false));
        }
        if let Some(scheduler) = &mut self.scheduler {
            return scheduler.peek_next_len_and_bulk();
        }
        if self.non_conn_pending.is_none()
            && let Ok(queued) = self.receiver.try_recv()
        {
            self.non_conn_pending = Some(queued.packet);
        }
        self.non_conn_pending.as_ref().map(|pkt| {
            (
                pkt.buf_len(),
                matches!(classify_packet(pkt), QueueClass::L4Mux(_)),
            )
        })
    }

    fn try_recv(&mut self) -> Option<ZCPacket> {
        self.drain_into_scheduler();
        if let Some(packet) = self.peeked_heartbeat.take() {
            return Some(packet);
        }
        if let Some(heartbeat) = &mut self.heartbeat
            && let Ok(packet) = heartbeat.try_recv()
        {
            return Some(packet.packet);
        }
        if let Some(scheduler) = &mut self.scheduler {
            return scheduler.dequeue(Instant::now(), self.expired_drops.as_ref());
        }
        if let Some(packet) = self.non_conn_pending.take() {
            return Some(packet);
        }
        self.receiver.try_recv().ok().map(|queued| queued.packet)
    }

    fn has_bypass(&mut self, can_bypass: &(dyn Fn(&ZCPacket) -> bool + Send + Sync)) -> bool {
        self.drain_into_scheduler();
        if self.peeked_heartbeat.is_none()
            && let Some(heartbeat) = &mut self.heartbeat
            && let Ok(packet) = heartbeat.try_recv()
        {
            self.peeked_heartbeat = Some(packet.packet);
        }
        if let Some(hb) = &self.peeked_heartbeat
            && can_bypass(hb)
        {
            return true;
        }
        if let Some(scheduler) = &self.scheduler {
            return scheduler.has_bypass(can_bypass);
        }
        if self.non_conn_pending.is_none()
            && let Ok(queued) = self.receiver.try_recv()
        {
            self.non_conn_pending = Some(queued.packet);
        }
        self.non_conn_pending.as_ref().is_some_and(can_bypass)
    }

    fn try_recv_bypass(
        &mut self,
        can_bypass: &(dyn Fn(&ZCPacket) -> bool + Send + Sync),
    ) -> Option<ZCPacket> {
        self.drain_into_scheduler();
        if self.peeked_heartbeat.as_ref().is_some_and(can_bypass) {
            return self.peeked_heartbeat.take();
        }
        if self.peeked_heartbeat.is_none()
            && let Some(heartbeat) = &mut self.heartbeat
            && let Ok(packet) = heartbeat.try_recv()
        {
            if can_bypass(&packet.packet) {
                return Some(packet.packet);
            }
            self.peeked_heartbeat = Some(packet.packet);
        }
        if let Some(scheduler) = &mut self.scheduler {
            return scheduler.dequeue_bypass(
                Instant::now(),
                self.expired_drops.as_ref(),
                can_bypass,
            );
        }
        if self.non_conn_pending.is_none()
            && let Ok(queued) = self.receiver.try_recv()
        {
            self.non_conn_pending = Some(queued.packet);
        }
        if self.non_conn_pending.as_ref().is_some_and(can_bypass) {
            return self.non_conn_pending.take();
        }
        None
    }

    async fn wait_readable(&mut self) -> bool {
        loop {
            if self.peek_next_len().is_some() {
                return true;
            }
            if self.receiver_closed && self.heartbeat_closed {
                return false;
            }
            let (from_heartbeat, queued) = match (
                self.heartbeat.as_mut().filter(|_| !self.heartbeat_closed),
                !self.receiver_closed,
            ) {
                (Some(heartbeat), true) => {
                    tokio::select! {
                        biased;
                        packet = heartbeat.recv() => (true, packet),
                        packet = self.receiver.recv() => (false, packet),
                    }
                }
                (Some(heartbeat), false) => (true, heartbeat.recv().await),
                (None, true) => (false, self.receiver.recv().await),
                (None, false) => return false,
            };
            match (from_heartbeat, queued) {
                (true, Some(queued)) => {
                    self.peeked_heartbeat = Some(queued.packet);
                    return true;
                }
                (true, None) => {
                    self.heartbeat_closed = true;
                }
                (false, Some(queued)) => {
                    if let Some(scheduler) = &mut self.scheduler {
                        Self::enqueue_into_scheduler(scheduler, queued);
                    } else {
                        self.non_conn_pending = Some(queued.packet);
                    }
                    return true;
                }
                (false, None) => {
                    self.receiver_closed = true;
                }
            }
        }
    }

    async fn wait_for_bypass(
        &mut self,
        can_bypass: &(dyn Fn(&ZCPacket) -> bool + Send + Sync),
    ) -> bool {
        loop {
            if self.has_bypass(can_bypass) {
                return true;
            }
            if self.receiver_closed && self.heartbeat_closed {
                return false;
            }
            let (from_heartbeat, queued) = match (
                self.heartbeat
                    .as_mut()
                    .filter(|_| !self.heartbeat_closed && self.peeked_heartbeat.is_none()),
                !self.receiver_closed
                    && (self.scheduler.is_some() || self.non_conn_pending.is_none()),
            ) {
                (Some(heartbeat), true) => {
                    tokio::select! {
                        biased;
                        packet = heartbeat.recv() => (true, packet),
                        packet = self.receiver.recv() => (false, packet),
                    }
                }
                (Some(heartbeat), false) => (true, heartbeat.recv().await),
                (None, true) => (false, self.receiver.recv().await),
                (None, false) => return false,
            };
            match (from_heartbeat, queued) {
                (true, Some(queued)) => {
                    if self.peeked_heartbeat.is_none() {
                        self.peeked_heartbeat = Some(queued.packet);
                    }
                }
                (true, None) => {
                    self.heartbeat_closed = true;
                }
                (false, Some(queued)) => {
                    if let Some(scheduler) = &mut self.scheduler {
                        Self::enqueue_into_scheduler(scheduler, queued);
                    } else if self.non_conn_pending.is_none() {
                        self.non_conn_pending = Some(queued.packet);
                    }
                }
                (false, None) => {
                    self.receiver_closed = true;
                }
            }
        }
    }

    pub(crate) async fn recv(&mut self) -> Option<ZCPacket> {
        loop {
            if let Some(packet) = self.try_recv() {
                return Some(packet);
            }
            if self.receiver_closed && self.heartbeat_closed {
                return None;
            }
            let (from_heartbeat, queued) = match (
                self.heartbeat.as_mut().filter(|_| !self.heartbeat_closed),
                !self.receiver_closed,
            ) {
                (Some(heartbeat), true) => {
                    tokio::select! {
                        biased;
                        packet = heartbeat.recv() => (true, packet),
                        packet = self.receiver.recv() => (false, packet),
                    }
                }
                (Some(heartbeat), false) => (true, heartbeat.recv().await),
                (None, true) => (false, self.receiver.recv().await),
                (None, false) => return None,
            };
            match (from_heartbeat, queued) {
                (true, Some(queued)) => return Some(queued.packet),
                (true, None) => {
                    self.heartbeat_closed = true;
                }
                (false, Some(queued)) => {
                    if let Some(scheduler) = &mut self.scheduler {
                        Self::enqueue_into_scheduler(scheduler, queued);
                    } else {
                        return Some(queued.packet);
                    }
                }
                (false, None) => {
                    self.receiver_closed = true;
                }
            }
        }
    }

    pub(crate) fn close(&mut self) {
        self.receiver.close();
        while self.receiver.try_recv().is_ok() {}
        if let Some(heartbeat) = &mut self.heartbeat {
            heartbeat.close();
            while heartbeat.try_recv().is_ok() {}
        }
        self.receiver_closed = true;
        self.heartbeat_closed = true;
        self.peeked_heartbeat = None;
        self.non_conn_pending = None;
        if let Some(scheduler) = &mut self.scheduler {
            scheduler.clear();
        }
    }
}

pub struct MpscTunnel<T> {
    tx: Option<MpscTunnelSender>,
    tunnel: T,
    stream: Option<Pin<Box<dyn ZCPacketStream>>>,
    task: JoinHandle<()>,
}

impl<T: Tunnel> MpscTunnel<T> {
    pub fn new(tunnel: T, send_timeout: Option<Duration>) -> Self {
        Self::new_inner(tunnel, send_timeout, MpscTunnelReceiver::channel(false))
    }

    pub fn new_peer_conn(
        tunnel: T,
        send_timeout: Duration,
        expire_enabled: bool,
        expired_drops: Option<CounterHandle>,
    ) -> Self {
        Self::new_peer_conn_with_config(
            tunnel,
            send_timeout,
            MpscTunnelConfig {
                aqm_enabled: expire_enabled,
                expired_drops,
                ..MpscTunnelConfig::default()
            },
        )
    }

    pub(crate) fn new_peer_conn_with_config(
        tunnel: T,
        send_timeout: Duration,
        config: MpscTunnelConfig,
    ) -> Self {
        Self::new_inner(
            tunnel,
            Some(send_timeout),
            MpscTunnelReceiver::channel_with_config(true, config),
        )
    }

    fn new_inner(
        tunnel: T,
        send_timeout: Option<Duration>,
        (tx, mut rx): (MpscTunnelSender, MpscTunnelReceiver),
    ) -> Self {
        let flush_notifier = tunnel.control_flush_notifier();
        let mut bypass_sink = tunnel.datagram_bypass_sink();
        let (stream, mut sink) = tunnel.split();

        let task = tokio::spawn(async move {
            loop {
                if let Err(e) = Self::forward_one_round_with_notifier(
                    &mut rx,
                    &mut sink,
                    send_timeout,
                    flush_notifier.as_deref(),
                    bypass_sink.as_mut(),
                )
                .await
                {
                    tracing::error!(?e, "forward error");
                    break;
                }
            }
            rx.close();
            drop(rx);
            if let Some(mut bypass) = bypass_sink {
                let close_bypass = timeout(Duration::from_secs(5), bypass.sink.close()).await;
                tracing::debug!(?close_bypass, "mpsc close bypass sink");
            }
            let close_ret = timeout(Duration::from_secs(5), sink.close()).await;
            tracing::warn!(?close_ret, "mpsc close sink");
        });

        Self {
            tx: Some(tx),
            tunnel,
            stream: Some(stream),
            task,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    async fn forward_one_round(
        rx: &mut MpscTunnelReceiver,
        sink: &mut Pin<Box<dyn ZCPacketSink>>,
        send_timeout_ms: Option<Duration>,
    ) -> Result<(), TunnelError> {
        Self::forward_one_round_with_notifier(rx, sink, send_timeout_ms, None, None).await
    }

    async fn wait_flush_notified(flush_notifier: Option<&Notify>) {
        match flush_notifier {
            Some(notifier) => notifier.notified().await,
            None => std::future::pending::<()>().await,
        }
    }

    async fn wait_sink_ready_with_notifier(
        sink: &mut Pin<Box<dyn ZCPacketSink>>,
        flush_notifier: Option<&Notify>,
    ) -> Result<(), TunnelError> {
        loop {
            tokio::select! {
                biased;
                ready = std::future::poll_fn(|cx| sink.as_mut().poll_ready(cx)) => {
                    return ready;
                }
                _ = Self::wait_flush_notified(flush_notifier) => {
                    sink.flush().await?;
                }
            }
        }
    }

    async fn run_bypass_until_ready_or_drained(
        rx: &mut MpscTunnelReceiver,
        sink: &mut Pin<Box<dyn ZCPacketSink>>,
        flush_notifier: Option<&Notify>,
        bypass: &mut DatagramBypassSink,
    ) -> Result<bool, TunnelError> {
        let can_bypass = bypass.can_bypass.clone();
        let bypass_sink = &mut bypass.sink;
        let mut bypass_needs_flush = false;
        let mut wait_bypass_exhausted = false;
        loop {
            if rx.peek_next_len().is_none() {
                if bypass_needs_flush {
                    bypass_sink.flush().await?;
                }
                return Ok(true);
            }
            if rx.has_bypass(&*can_bypass) {
                wait_bypass_exhausted = false;
                if bypass_needs_flush {
                    tokio::select! {
                        biased;
                        ready = std::future::poll_fn(|cx| sink.as_mut().poll_ready(cx)) => {
                            ready?;
                            bypass_sink.flush().await?;
                            return Ok(false);
                        }
                        res = bypass_sink.flush() => {
                            res?;
                            bypass_needs_flush = false;
                        }
                        _ = Self::wait_flush_notified(flush_notifier) => {
                            sink.flush().await?;
                        }
                    }
                } else {
                    tokio::select! {
                        biased;
                        ready = std::future::poll_fn(|cx| sink.as_mut().poll_ready(cx)) => {
                            ready?;
                            return Ok(false);
                        }
                        bypass_ready = std::future::poll_fn(|cx| bypass_sink.as_mut().poll_ready(cx)) => {
                            bypass_ready?;
                            if let Some(pkt) = rx.try_recv_bypass(&*can_bypass) {
                                bypass_sink.as_mut().start_send(pkt)?;
                                bypass_needs_flush = true;
                            }
                        }
                        _ = Self::wait_flush_notified(flush_notifier) => {
                            sink.flush().await?;
                        }
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    ready = std::future::poll_fn(|cx| sink.as_mut().poll_ready(cx)) => {
                        ready?;
                        if bypass_needs_flush {
                            bypass_sink.flush().await?;
                        }
                        return Ok(false);
                    }
                    res = bypass_sink.flush(), if bypass_needs_flush => {
                        res?;
                        bypass_needs_flush = false;
                    }
                    has_bypass = rx.wait_for_bypass(&*can_bypass), if !wait_bypass_exhausted => {
                        if !has_bypass {
                            if !bypass_needs_flush {
                                Self::wait_sink_ready_with_notifier(sink, flush_notifier).await?;
                                return Ok(false);
                            }
                            wait_bypass_exhausted = true;
                        }
                    }
                    _ = Self::wait_flush_notified(flush_notifier) => {
                        sink.flush().await?;
                    }
                }
            }
        }
    }

    async fn forward_one_round_with_notifier(
        rx: &mut MpscTunnelReceiver,
        sink: &mut Pin<Box<dyn ZCPacketSink>>,
        send_timeout_ms: Option<Duration>,
        flush_notifier: Option<&Notify>,
        bypass_sink: Option<&mut DatagramBypassSink>,
    ) -> Result<(), TunnelError> {
        let Some(bypass) = bypass_sink else {
            let item = if let Some(notifier) = flush_notifier {
                loop {
                    tokio::select! {
                        biased;
                        item = rx.recv() => break item.ok_or(TunnelError::Shutdown)?,
                        _ = notifier.notified() => {
                            if let Some(timeout_ms) = send_timeout_ms {
                                timeout(timeout_ms, sink.flush()).await??;
                            } else {
                                sink.flush().await?;
                            }
                        }
                    }
                }
            } else {
                rx.recv().await.ok_or(TunnelError::Shutdown)?
            };
            return if let Some(timeout_ms) = send_timeout_ms {
                Self::forward_one_round_with_timeout(rx, sink, item, timeout_ms).await
            } else {
                Self::forward_one_round_no_timeout(rx, sink, item).await
            };
        };

        while rx.peek_next_len().is_none() {
            if let Some(notifier) = flush_notifier {
                tokio::select! {
                    biased;
                    readable = rx.wait_readable() => {
                        if !readable {
                            return Err(TunnelError::Shutdown);
                        }
                    }
                    _ = notifier.notified() => {
                        if let Some(timeout_ms) = send_timeout_ms {
                            timeout(timeout_ms, sink.flush()).await??;
                        } else {
                            sink.flush().await?;
                        }
                    }
                }
            } else if !rx.wait_readable().await {
                return Err(TunnelError::Shutdown);
            }
        }

        match std::future::poll_fn(|cx| std::task::Poll::Ready(sink.as_mut().poll_ready(cx))).await
        {
            std::task::Poll::Ready(Ok(())) => {}
            std::task::Poll::Ready(Err(e)) => return Err(e),
            std::task::Poll::Pending => {
                let drained = if let Some(timeout_ms) = send_timeout_ms {
                    timeout(
                        timeout_ms,
                        Self::run_bypass_until_ready_or_drained(rx, sink, flush_notifier, bypass),
                    )
                    .await??
                } else {
                    Self::run_bypass_until_ready_or_drained(rx, sink, flush_notifier, bypass)
                        .await?
                };
                if drained {
                    if let Some(timeout_ms) = send_timeout_ms {
                        timeout(timeout_ms, sink.flush()).await??;
                    } else {
                        sink.flush().await?;
                    }
                    return Ok(());
                }
            }
        }

        let Some(item) = rx.try_recv() else {
            if let Some(timeout_ms) = send_timeout_ms {
                timeout(timeout_ms, sink.flush()).await??;
            } else {
                sink.flush().await?;
            }
            return Ok(());
        };
        if let Some(timeout_ms) = send_timeout_ms {
            Self::forward_one_round_with_timeout(rx, sink, item, timeout_ms).await
        } else {
            Self::forward_one_round_no_timeout(rx, sink, item).await
        }
    }

    async fn forward_one_round_no_timeout(
        rx: &mut MpscTunnelReceiver,
        sink: &mut Pin<Box<dyn ZCPacketSink>>,
        initial_item: ZCPacket,
    ) -> Result<(), TunnelError> {
        let connection = rx.heartbeat.is_some();
        let heartbeat = connection && is_heartbeat(&initial_item);
        let initial_is_l4_mux_bulk =
            connection && matches!(classify_packet(&initial_item), QueueClass::L4Mux(_));
        let mut flushed_bytes = initial_item.buf_len();
        let mut flushed_packets = 1usize;
        sink.feed(initial_item).await?;
        if heartbeat {
            return sink.flush().await;
        }

        // Bound each flush/timeout round by dual packet + byte budgets
        // (MAX_FLUSH_PACKETS = 32, MAX_FLUSH_BYTES = 64 KiB) so small TUN frames
        // coalesce into full 16 KiB TLS records while 16 KiB L4Mux chunks flush
        // promptly without owning one seven-second send future or starving Ping/Pong.
        let max_packets = if connection {
            MAX_FLUSH_PACKETS
        } else {
            usize::MAX
        };
        let max_bytes = if connection {
            MAX_FLUSH_BYTES
        } else {
            usize::MAX
        };
        while flushed_packets < max_packets && flushed_bytes < max_bytes {
            if connection {
                let Some((next_bytes, next_is_l4_mux_bulk)) = rx.peek_next_len_and_bulk() else {
                    break;
                };
                if next_is_l4_mux_bulk != initial_is_l4_mux_bulk {
                    break;
                }
                if flushed_bytes.saturating_add(next_bytes) > max_bytes {
                    break;
                }
                match std::future::poll_fn(|cx| {
                    std::task::Poll::Ready(sink.as_mut().poll_ready(cx))
                })
                .await
                {
                    std::task::Poll::Ready(Ok(())) => {}
                    std::task::Poll::Ready(Err(e)) => {
                        tracing::error!(?e, "feed error");
                        return Err(e);
                    }
                    std::task::Poll::Pending => {
                        break;
                    }
                }
                let Some(item) = rx.try_recv() else {
                    break;
                };
                let item_bytes = item.buf_len();
                let heartbeat = is_heartbeat(&item);
                if let Err(e) = sink.as_mut().start_send(item) {
                    tracing::error!(?e, "feed error");
                    return Err(e);
                }
                flushed_packets += 1;
                flushed_bytes = flushed_bytes.saturating_add(item_bytes);
                if heartbeat {
                    break;
                }
            } else {
                let Some(item) = rx.try_recv() else {
                    break;
                };
                let item_bytes = item.buf_len();
                if let Err(e) = sink.feed(item).await {
                    tracing::error!(?e, "feed error");
                    return Err(e);
                }
                flushed_packets += 1;
                flushed_bytes = flushed_bytes.saturating_add(item_bytes);
            }
        }

        sink.flush().await
    }

    async fn forward_one_round_with_timeout(
        rx: &mut MpscTunnelReceiver,
        sink: &mut Pin<Box<dyn ZCPacketSink>>,
        initial_item: ZCPacket,
        timeout_ms: Duration,
    ) -> Result<(), TunnelError> {
        match timeout(timeout_ms, async move {
            Self::forward_one_round_no_timeout(rx, sink, initial_item).await
        })
        .await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => {
                tracing::error!(?e, "forward error");
                Err(e)
            }
            Err(e) => {
                tracing::error!(?e, "forward timeout");
                Err(e.into())
            }
        }
    }

    pub fn get_stream(&mut self) -> Pin<Box<dyn ZCPacketStream>> {
        self.stream.take().unwrap()
    }

    pub fn get_sink(&self) -> MpscTunnelSender {
        self.tx.as_ref().unwrap().clone()
    }

    pub fn close(&mut self) {
        self.tx.take();
        self.task.abort();
    }

    pub fn tunnel_info(&self) -> Option<TunnelInfo> {
        self.tunnel.info()
    }
}

impl<T> Drop for MpscTunnel<T> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sender_falls_back_to_waiting_when_channel_is_full() {
        let (tx, mut rx) = channel(1);
        let sender = MpscTunnelSender {
            sender: tx,
            heartbeat: None,
            base_slots: None,
            network_slots: None,
            network_slots_used: None,
            l4_mux_data_slots: None,
            l4_mux_ctrl_slots: None,
            baseline_rtt_us: None,
            queued_items: Arc::new(AtomicUsize::new(0)),
            ordinary_capacity: 1,
            max_peer_network_slots: 0,
            sent_count: Arc::new(AtomicUsize::new(0)),
            aqm_enabled: false,
        };
        sender
            .send(ZCPacket::new_with_payload(b"first"))
            .await
            .unwrap();

        let blocked_send = sender.send(ZCPacket::new_with_payload(b"second"));
        tokio::pin!(blocked_send);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut blocked_send)
                .await
                .is_err()
        );

        assert_eq!(rx.recv().await.unwrap().packet.payload(), b"first");
        tokio::time::timeout(Duration::from_secs(1), &mut blocked_send)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rx.recv().await.unwrap().packet.payload(), b"second");
    }
    fn rpc_fragment(payload: &[u8]) -> ZCPacket {
        let mut packet = ZCPacket::new_with_payload(payload);
        packet.fill_peer_manager_hdr(1, 2, PacketType::RpcReq as u8);
        packet
    }

    #[tokio::test(start_paused = true)]
    async fn expired_data_releases_shared_slots_and_preserves_control_and_fifo() {
        use crate::foundation::stats::{LabelSet, MetricName, StatsManager};

        let stats = StatsManager::new();
        let drop_counter = stats.get_counter(MetricName::MpscExpiredDrops, LabelSet::new());
        let network_slots = Arc::new(Semaphore::new(1));
        let (mut sender, mut receiver) =
            MpscTunnelReceiver::channel_with_options(true, true, Some(drop_counter.clone()));
        sender.set_network_slots(network_slots.clone());
        let make_packet = |kind: PacketType, payload: &[u8]| {
            let mut packet = ZCPacket::new_with_payload(payload);
            packet.fill_peer_manager_hdr(1, 2, kind as u8);
            packet
        };
        // A single packet in its bucket is never CoDel-dropped even with no RTT sample.
        sender
            .try_send(make_packet(PacketType::Data, b"no RTT sample"))
            .unwrap();
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(receiver.recv().await.unwrap().payload(), b"no RTT sample");

        // 100 ms baseline RTT -> 200 ms CoDel interval (2 * baseline_rtt).
        sender.set_baseline_rtt_us(100_000);
        sender
            .try_send(ZCPacket::batch(vec![
                rpc_fragment(b"rpc"),
                rpc_fragment(b"tail"),
            ]))
            .unwrap();
        for idx in 1..ORDINARY_QUEUE_CAPACITY {
            sender
                .try_send(make_packet(PacketType::Data, format!("d{idx}").as_bytes()))
                .unwrap();
        }
        sender
            .try_send(ZCPacket::batch(vec![
                make_packet(PacketType::Data, b"expired batch head"),
                make_packet(PacketType::Data, b"expired batch tail"),
            ]))
            .unwrap();
        assert_eq!(network_slots.available_permits(), 0);
        sender
            .try_send(make_packet(PacketType::Ping, b"ping"))
            .unwrap();

        // Transient burst (< 200 ms CoDel interval) must suffer 0 drops while preserving Ping & RPC FIFO.
        tokio::time::advance(Duration::from_millis(40)).await;
        assert_eq!(receiver.recv().await.unwrap().payload(), b"ping");
        assert_eq!(receiver.recv().await.unwrap().payload(), b"rpc");
        assert_eq!(receiver.recv().await.unwrap().payload(), b"tail");
        // First Data dequeue establishes CoDel first_above_time without dropping.
        assert_eq!(receiver.recv().await.unwrap().payload(), b"d1");
        assert_eq!(drop_counter.get(), 0);

        // Sustained congestion (>= 200 ms CoDel interval) triggers drops and frees borrowed slots.
        tokio::time::advance(Duration::from_millis(205)).await;
        let mut received_data = Vec::new();
        while let Some(pkt) = receiver.try_recv() {
            received_data.push(pkt.payload().to_vec());
            tokio::time::advance(Duration::from_millis(205)).await;
        }
        assert!(drop_counter.get() > 0);
        assert_eq!(
            received_data.last().map(Vec::as_slice),
            Some(b"expired batch tail".as_slice()),
            "last packet in bucket must never be dropped"
        );
        assert_eq!(network_slots.available_permits(), 1);
        assert_eq!(sender.queued_items_count(), 0);

        sender
            .try_send(make_packet(PacketType::Data, b"fresh"))
            .unwrap();
        assert_eq!(receiver.recv().await.unwrap().payload(), b"fresh");
        assert!(receiver.try_recv().is_none());
    }

    #[test]
    fn connections_compete_for_shared_slots_and_keep_their_base() {
        let network_slots = Arc::new(Semaphore::new(1));
        let (mut first, first_rx) = MpscTunnelReceiver::channel(true);
        let (mut second, second_rx) = MpscTunnelReceiver::channel(true);
        for sender in [&mut first, &mut second] {
            sender.set_network_slots(network_slots.clone());
            for _ in 0..ORDINARY_QUEUE_CAPACITY {
                sender.try_send(rpc_fragment(b"base")).unwrap();
            }
        }
        assert_eq!(network_slots.available_permits(), 1);

        let barrier = std::sync::Barrier::new(2);
        let send = |sender: &MpscTunnelSender| {
            barrier.wait();
            sender.try_send(rpc_fragment(b"borrow"))
        };
        let (first_result, second_result) = std::thread::scope(|scope| {
            let first = scope.spawn(|| send(&first));
            let second = send(&second);
            (first.join().unwrap(), second)
        });
        let (winner_rx, loser, loser_rx) = match (first_result, second_result) {
            (Ok(()), Err(TunnelError::BufferFull)) => (first_rx, second, second_rx),
            (Err(TunnelError::BufferFull), Ok(())) => (second_rx, first, first_rx),
            results => panic!("expected exactly one borrower, got {results:?}"),
        };
        assert_eq!(network_slots.available_permits(), 0);

        let (mut newcomer, _newcomer_rx) = MpscTunnelReceiver::channel(true);
        newcomer.set_network_slots(network_slots.clone());
        let (mut other, _other_rx) = MpscTunnelReceiver::channel(true);
        other.set_network_slots(Arc::new(Semaphore::new(1)));
        for _ in 0..ORDINARY_QUEUE_CAPACITY {
            newcomer.try_send(rpc_fragment(b"base")).unwrap();
            other.try_send(rpc_fragment(b"base")).unwrap();
        }
        assert!(matches!(
            newcomer.try_send(rpc_fragment(b"borrow")),
            Err(TunnelError::BufferFull)
        ));
        other.try_send(rpc_fragment(b"borrow")).unwrap();

        drop(winner_rx);
        let (channel, queued) = loser.prepare(rpc_fragment(b"borrow")).unwrap();
        assert_eq!(network_slots.available_permits(), 0);
        drop(loser_rx);
        assert!(matches!(
            channel.try_send(queued),
            Err(TrySendError::Closed(_))
        ));
        assert_eq!(network_slots.available_permits(), 1);
        newcomer.try_send(rpc_fragment(b"borrow")).unwrap();
    }

    #[test]
    fn borrowed_rpc_batch_uses_one_slot_and_expands_in_fifo_order() {
        let network_slots = Arc::new(Semaphore::new(1));
        let (mut sender, mut receiver) = MpscTunnelReceiver::channel(true);
        sender.set_network_slots(network_slots.clone());
        for _ in 0..ORDINARY_QUEUE_CAPACITY {
            sender.try_send(rpc_fragment(b"base")).unwrap();
        }

        let batch = ZCPacket::batch(vec![rpc_fragment(b"first"), rpc_fragment(b"last")]);
        sender.try_send(batch).unwrap();
        assert_eq!(network_slots.available_permits(), 0);
        assert!(matches!(
            sender.try_send(rpc_fragment(b"full")),
            Err(TunnelError::BufferFull)
        ));

        for _ in 0..ORDINARY_QUEUE_CAPACITY {
            assert_eq!(receiver.try_recv().unwrap().payload(), b"base");
        }
        assert_eq!(network_slots.available_permits(), 0);
        assert_eq!(receiver.try_recv().unwrap().payload(), b"first");
        // Shared SlotLease stays held until the last sub-packet of the expanded batch leaves.
        assert_eq!(network_slots.available_permits(), 0);
        let mut pong = rpc_fragment(b"pong");
        pong.fill_peer_manager_hdr(1, 2, PacketType::Pong as u8);
        sender.try_send(pong).unwrap();
        assert_eq!(receiver.try_recv().unwrap().payload(), b"pong");
        assert_eq!(receiver.try_recv().unwrap().payload(), b"last");
        assert_eq!(network_slots.available_permits(), 1);
        sender.try_send(rpc_fragment(b"next")).unwrap();
        assert_eq!(receiver.try_recv().unwrap().payload(), b"next");
    }

    #[tokio::test(start_paused = true)]
    async fn rpc_batch_leaves_room_for_heartbeats_on_slow_connection() {
        use crate::tunnel::ring::{RingTunnel, create_ring_socket_pair};
        use futures::StreamExt;

        let (local, remote) = create_ring_socket_pair(1);
        let mut tunnel = MpscTunnel::new_peer_conn(
            RingTunnel::new(local, None),
            Duration::from_secs(7),
            true,
            None,
        );
        let sender = tunnel.get_sink();
        let (mut received, _) = RingTunnel::new(remote, None).split();
        let packets = (0u32..207)
            .map(|index| {
                let mut packet = ZCPacket::new_with_payload(&index.to_le_bytes());
                packet.fill_peer_manager_hdr(1, 2, PacketType::RpcReq as u8);
                packet
            })
            .collect();
        sender.send(ZCPacket::batch(packets)).await.unwrap();
        // Ring sockets reserve at least eight transport slots. Let the
        // writer fill those slots and wait on the next fragment.
        tokio::task::yield_now().await;
        for kind in [PacketType::Ping, PacketType::Pong] {
            let mut packet = ZCPacket::new_with_payload(b"heartbeat");
            packet.fill_peer_manager_hdr(1, 2, kind as u8);
            sender.send(packet).await.unwrap();
        }
        let mut indexes = Vec::new();
        let mut heartbeats = Vec::new();
        for _ in 0..209 {
            let packet = received.next().await.unwrap().unwrap();
            assert_eq!(packet.batch_len(), 1);
            let kind = packet.peer_manager_header().unwrap().packet_type;
            if kind == PacketType::RpcReq as u8 {
                indexes.push(u32::from_le_bytes(packet.payload().try_into().unwrap()));
            } else {
                heartbeats.push((kind, indexes.len()));
            }
            // About 2.93 KB/s for a normal RPC fragment. The complete batch
            // takes much longer than seven seconds, but each flush progresses.
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        assert_eq!(indexes, (0..207).collect::<Vec<_>>());
        assert_eq!(heartbeats.len(), 2);
        assert_eq!(heartbeats[0].0, PacketType::Ping as u8);
        assert_eq!(heartbeats[1].0, PacketType::Pong as u8);
        // Eight packets may already be buffered, and one feed may already
        // be waiting when the heartbeats arrive. Neither can be preempted.
        assert!(heartbeats.iter().all(|(_, before)| *before <= 9));
        tunnel.close();
        tokio::task::yield_now().await;
        assert!(matches!(
            sender.send(rpc_fragment(b"closed")).await,
            Err(TunnelError::Shutdown)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_writer_closes_both_queues_and_releases_pending_batch() {
        use crate::tunnel::ring::{RingTunnel, create_ring_socket_pair};

        let (local, _remote) = create_ring_socket_pair(1);
        let tunnel = MpscTunnel::new_peer_conn(
            RingTunnel::new(local, None),
            Duration::from_secs(7),
            true,
            None,
        );
        let sender = tunnel.get_sink();
        sender
            .send(ZCPacket::batch(
                (0..207).map(|_| rpc_fragment(b"fragment")).collect(),
            ))
            .await
            .unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(8)).await;
        tokio::task::yield_now().await;
        let mut ping = ZCPacket::new_with_payload(b"ping");
        ping.fill_peer_manager_hdr(1, 2, PacketType::Ping as u8);
        assert!(matches!(sender.try_send(ping), Err(TunnelError::Shutdown)));
        assert!(matches!(
            sender.try_send(rpc_fragment(b"data")),
            Err(TunnelError::Shutdown)
        ));
        drop(tunnel);
    }

    #[tokio::test]
    async fn ordinary_batches_remain_fifo_and_control_capacity_is_independent() {
        let (sender, mut receiver) = MpscTunnelReceiver::channel(true);
        for batch in 0u32..ORDINARY_QUEUE_CAPACITY as u32 {
            sender
                .try_send(ZCPacket::batch(
                    (0u32..207)
                        .map(|piece| {
                            rpc_fragment(&[batch.to_le_bytes(), piece.to_le_bytes()].concat())
                        })
                        .collect(),
                ))
                .unwrap();
        }
        assert!(matches!(
            sender.try_send(rpc_fragment(b"full")),
            Err(TunnelError::BufferFull)
        ));
        let mut pong = ZCPacket::new_with_payload(b"pong");
        pong.fill_peer_manager_hdr(1, 2, PacketType::Pong as u8);
        sender.try_send(pong.clone()).unwrap();
        assert_eq!(receiver.recv().await.unwrap().payload(), b"pong");
        for batch in 0u32..ORDINARY_QUEUE_CAPACITY as u32 {
            for piece in 0u32..207 {
                assert_eq!(
                    receiver.recv().await.unwrap().payload(),
                    &[batch.to_le_bytes(), piece.to_le_bytes()].concat()
                );
            }
        }
        for _ in 0..8 {
            sender.try_send(pong.clone()).unwrap();
        }
        assert!(matches!(
            sender.try_send(pong),
            Err(TunnelError::BufferFull)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn test_mpsc_send_reliable_no_buffer_full_drop() {
        let network_slots = Arc::new(Semaphore::new(NETWORK_QUEUE_SLOTS));
        let (mut sender, mut receiver) = MpscTunnelReceiver::channel(true);
        sender.set_network_slots(network_slots.clone());
        sender.set_baseline_rtt_us(100_000);

        let make_l4_mux_tcp = |msg_type: u8, tag: u32| {
            let mut payload = vec![0u8; 16];
            payload[0] = 1; // version
            payload[1] = msg_type;
            payload[4..8].copy_from_slice(&1u32.to_be_bytes());
            payload[8..12].copy_from_slice(&tag.to_be_bytes());
            let mut packet = ZCPacket::new_with_payload(&payload);
            packet.fill_peer_manager_hdr(1, 2, PacketType::L4MuxTcp as u8);
            packet
        };

        for idx in 0..L4MUX_DATA_MAX_SLOTS as u32 {
            sender
                .send_reliable(make_l4_mux_tcp(0x03, idx), Duration::from_secs(30))
                .await
                .unwrap();
        }

        // Next L4MuxTcp Data frame must wait for drainage rather than failing with BufferFull.
        let blocked_data = sender.send_reliable(
            make_l4_mux_tcp(0x03, L4MUX_DATA_MAX_SLOTS as u32),
            Duration::from_secs(30),
        );
        tokio::pin!(blocked_data);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut blocked_data)
                .await
                .is_err()
        );

        // Control frames (WindowUpdate=0x04, Rst=0x06) and Ping heartbeats must succeed immediately.
        sender.try_send(make_l4_mux_tcp(0x04, 1000)).unwrap();
        sender.try_send(make_l4_mux_tcp(0x06, 1001)).unwrap();
        let mut ping = ZCPacket::new_with_payload(b"ping");
        ping.fill_peer_manager_hdr(1, 2, PacketType::Ping as u8);
        sender.try_send(ping).unwrap();

        // Advance past CoDel target + interval: L4MuxTcp frames must NOT expire.
        tokio::time::advance(Duration::from_millis(150)).await;

        assert_eq!(receiver.recv().await.unwrap().payload(), b"ping");
        let ctrl_win = receiver.recv().await.unwrap();
        assert_eq!(ctrl_win.payload()[1], 0x04);
        let ctrl_rst = receiver.recv().await.unwrap();
        assert_eq!(ctrl_rst.payload()[1], 0x06);
        for idx in 0..L4MUX_DATA_MAX_SLOTS as u32 {
            let pkt = receiver.recv().await.unwrap();
            assert_eq!(pkt.payload()[1], 0x03);
            assert_eq!(&pkt.payload()[8..12], &idx.to_be_bytes());
        }

        // Once capacity frees, the blocked L4MuxTcp frame completes without error.
        tokio::time::timeout(Duration::from_secs(1), &mut blocked_data)
            .await
            .unwrap()
            .unwrap();

        let pkt_65 = receiver.recv().await.unwrap();
        assert_eq!(pkt_65.payload()[1], 0x03);
        assert_eq!(
            &pkt_65.payload()[8..12],
            &(L4MUX_DATA_MAX_SLOTS as u32).to_be_bytes()
        );

        // L4MuxUdp undergoes CoDel drops under sustained congestion (>= 2 packets in bucket).
        for idx in 0..5u32 {
            let mut udp_pkt = ZCPacket::new_with_payload(&[1, 0x10, 0, 0, 0, 0, 0, 1]);
            udp_pkt.fill_peer_manager_hdr(1, 2, PacketType::L4MuxUdp as u8);
            let _ = idx;
            sender.try_send(udp_pkt).unwrap();
        }
        tokio::time::advance(Duration::from_millis(30)).await;
        assert!(receiver.try_recv().is_some()); // seeds first_above_time
        tokio::time::advance(Duration::from_millis(205)).await;
        let mut udp_remaining = 0usize;
        while receiver.try_recv().is_some() {
            udp_remaining += 1;
            tokio::time::advance(Duration::from_millis(205)).await;
        }
        assert!(udp_remaining < 4);

        // Tunnel close immediately wakes a waiting send_reliable with TunnelError::Shutdown.
        for idx in 0..L4MUX_DATA_MAX_SLOTS as u32 {
            sender
                .send_reliable(make_l4_mux_tcp(0x03, idx), Duration::from_secs(30))
                .await
                .unwrap();
        }
        let blocked_until_close =
            sender.send_reliable(make_l4_mux_tcp(0x03, 9999), Duration::from_secs(30));
        tokio::pin!(blocked_until_close);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut blocked_until_close)
                .await
                .is_err()
        );
        drop(receiver);
        let close_err = tokio::time::timeout(Duration::from_millis(50), &mut blocked_until_close)
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(close_err, TunnelError::Shutdown));

        // Even when all base_slots + shared network_slots are exhausted across peers by
        // ordinary Data bursts, L4MuxTcp control frames (Rst via try_send and WindowUpdate
        // via send_reliable) must still succeed immediately via dedicated l4_mux_ctrl_slots.
        let saturated_network = Arc::new(Semaphore::new(NETWORK_QUEUE_SLOTS));
        let (mut saturated_tx, mut saturated_rx) = MpscTunnelReceiver::channel(true);
        saturated_tx.set_network_slots(saturated_network.clone());
        let (mut peer2_tx, _peer2_rx) = MpscTunnelReceiver::channel(true);
        peer2_tx.set_network_slots(saturated_network.clone());

        let first_peer_cap = ORDINARY_QUEUE_CAPACITY + MAX_PEER_NETWORK_SLOTS;
        for _ in 0..first_peer_cap {
            let mut ordinary = ZCPacket::new_with_payload(b"burst");
            ordinary.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
            saturated_tx.try_send(ordinary).unwrap();
        }
        // Per-peer fairness cap prevents a single peer from exhausting all shared network_slots.
        assert_eq!(
            saturated_network.available_permits(),
            NETWORK_QUEUE_SLOTS - MAX_PEER_NETWORK_SLOTS
        );
        let mut capped = ZCPacket::new_with_payload(b"capped");
        capped.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        assert!(matches!(
            saturated_tx.try_send(capped),
            Err(TunnelError::BufferFull)
        ));

        for _ in 0..(ORDINARY_QUEUE_CAPACITY + (NETWORK_QUEUE_SLOTS - MAX_PEER_NETWORK_SLOTS)) {
            let mut ordinary = ZCPacket::new_with_payload(b"peer2");
            ordinary.fill_peer_manager_hdr(1, 3, PacketType::Data as u8);
            peer2_tx.try_send(ordinary).unwrap();
        }
        assert_eq!(saturated_network.available_permits(), 0);
        saturated_tx.try_send(make_l4_mux_tcp(0x06, 2001)).unwrap();
        saturated_tx
            .send_reliable(make_l4_mux_tcp(0x04, 2002), Duration::from_millis(50))
            .await
            .unwrap();
        assert_eq!(saturated_rx.recv().await.unwrap().payload()[1], 0x06);
        assert_eq!(saturated_rx.recv().await.unwrap().payload()[1], 0x04);
        for _ in 0..first_peer_cap {
            assert_eq!(saturated_rx.recv().await.unwrap().payload(), b"burst");
        }
    }

    #[tokio::test]
    async fn forward_one_round_enforces_dual_32_packet_and_64kib_byte_flush_budgets() {
        use futures::Sink;
        use std::task::{Context, Poll};

        struct RecordingBatchSink {
            in_flight_packets: usize,
            in_flight_bytes: usize,
            flushes: Arc<parking_lot::Mutex<Vec<(usize, usize)>>>,
        }

        impl Sink<ZCPacket> for RecordingBatchSink {
            type Error = TunnelError;

            fn poll_ready(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }

            fn start_send(mut self: Pin<&mut Self>, item: ZCPacket) -> Result<(), Self::Error> {
                self.in_flight_packets += 1;
                self.in_flight_bytes += item.buf_len();
                Ok(())
            }

            fn poll_flush(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                if self.in_flight_packets > 0 {
                    let batch = (self.in_flight_packets, self.in_flight_bytes);
                    self.flushes.lock().push(batch);
                    self.in_flight_packets = 0;
                    self.in_flight_bytes = 0;
                }
                Poll::Ready(Ok(()))
            }

            fn poll_close(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                self.poll_flush(cx)
            }
        }

        assert_eq!(MAX_FLUSH_PACKETS, 32);
        assert_eq!(MAX_FLUSH_BYTES, 64 * 1024);

        let network_slots = Arc::new(Semaphore::new(NETWORK_QUEUE_SLOTS));
        let (mut sender, mut receiver) = MpscTunnelReceiver::channel(true);
        sender.set_network_slots(network_slots);

        let flushes = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let mut sink: Pin<Box<dyn ZCPacketSink>> = Box::pin(RecordingBatchSink {
            in_flight_packets: 0,
            in_flight_bytes: 0,
            flushes: flushes.clone(),
        });

        // 1. 40 small 128 B packets -> flushes at 32 packets (MAX_FLUSH_PACKETS), then 8 packets on drain.
        for _ in 0..40 {
            let mut pkt = ZCPacket::new_with_payload(&[0x11; 128]);
            pkt.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
            sender.try_send(pkt).unwrap();
        }
        MpscTunnel::<crate::tunnel::ring::RingTunnel>::forward_one_round(
            &mut receiver,
            &mut sink,
            None,
        )
        .await
        .unwrap();
        MpscTunnel::<crate::tunnel::ring::RingTunnel>::forward_one_round(
            &mut receiver,
            &mut sink,
            None,
        )
        .await
        .unwrap();
        {
            let recorded = flushes.lock();
            assert_eq!(recorded.len(), 2);
            assert_eq!(recorded[0].0, 32);
            assert!(recorded[0].1 < MAX_FLUSH_BYTES);
            assert_eq!(recorded[1].0, 8);
        }
        flushes.lock().clear();

        // 2. 8 large 16,256 B chunks -> flushes at <= 64 KiB (4 packets = 65,104 B <= 65,536 B), then remaining 4.
        let large_payload = vec![0x22; 16_256];
        for _ in 0..8 {
            let mut pkt = ZCPacket::new_with_payload(&large_payload);
            pkt.fill_peer_manager_hdr(1, 2, PacketType::L4MuxTcp as u8);
            sender.try_send(pkt).unwrap();
        }
        MpscTunnel::<crate::tunnel::ring::RingTunnel>::forward_one_round(
            &mut receiver,
            &mut sink,
            None,
        )
        .await
        .unwrap();
        MpscTunnel::<crate::tunnel::ring::RingTunnel>::forward_one_round(
            &mut receiver,
            &mut sink,
            None,
        )
        .await
        .unwrap();
        {
            let recorded = flushes.lock();
            assert_eq!(recorded.len(), 2);
            assert_eq!(recorded[0].0, 4);
            assert!((60 * 1024..=MAX_FLUSH_BYTES).contains(&recorded[0].1));
            assert_eq!(recorded[1].0, 4);
            assert!((60 * 1024..=MAX_FLUSH_BYTES).contains(&recorded[1].1));
        }
        flushes.lock().clear();

        // 3. A single jumbo packet exceeding MAX_FLUSH_BYTES still flushes immediately as initial_item.
        let jumbo_payload = vec![0x33; 65_536];
        let mut jumbo_pkt = ZCPacket::new_with_payload(&jumbo_payload);
        jumbo_pkt.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        sender.try_send(jumbo_pkt).unwrap();
        MpscTunnel::<crate::tunnel::ring::RingTunnel>::forward_one_round(
            &mut receiver,
            &mut sink,
            None,
        )
        .await
        .unwrap();
        {
            let recorded = flushes.lock();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].0, 1);
            assert!(recorded[0].1 > MAX_FLUSH_BYTES);
        }
    }

    #[test]
    fn per_peer_fairness_cap_and_tracked_slot_permit_drop_guard() {
        let network_slots = Arc::new(Semaphore::new(NETWORK_QUEUE_SLOTS));
        let (mut congested_tx, congested_rx) = MpscTunnelReceiver::channel(true);
        congested_tx.set_network_slots(network_slots.clone());
        let (mut healthy_tx, mut healthy_rx) = MpscTunnelReceiver::channel(true);
        healthy_tx.set_network_slots(network_slots.clone());

        for _ in 0..(ORDINARY_QUEUE_CAPACITY + MAX_PEER_NETWORK_SLOTS) {
            congested_tx.try_send(rpc_fragment(b"slow-peer")).unwrap();
        }
        // Congested peer hit its per-peer fairness cap; healthy peer still has half the pool.
        assert!(matches!(
            congested_tx.try_send(rpc_fragment(b"over-cap")),
            Err(TunnelError::BufferFull)
        ));
        assert_eq!(
            network_slots.available_permits(),
            NETWORK_QUEUE_SLOTS - MAX_PEER_NETWORK_SLOTS
        );
        for _ in 0..(ORDINARY_QUEUE_CAPACITY + (NETWORK_QUEUE_SLOTS - MAX_PEER_NETWORK_SLOTS)) {
            healthy_tx.try_send(rpc_fragment(b"healthy-peer")).unwrap();
        }
        assert_eq!(network_slots.available_permits(), 0);
        assert_eq!(
            congested_tx
                .network_slots_used
                .as_ref()
                .unwrap()
                .load(Ordering::Relaxed),
            MAX_PEER_NETWORK_SLOTS
        );

        // Drain healthy_rx, then verify failed prepare/drop releases TrackedSlotPermit cleanly.
        while healthy_rx.try_recv().is_some() {}
        assert_eq!(
            network_slots.available_permits(),
            NETWORK_QUEUE_SLOTS - MAX_PEER_NETWORK_SLOTS
        );
        for _ in 0..ORDINARY_QUEUE_CAPACITY {
            healthy_tx.try_send(rpc_fragment(b"fill-ordinary")).unwrap();
        }
        let (channel, queued) = healthy_tx
            .prepare(rpc_fragment(b"drop-on-close"))
            .expect("prepare succeeds while receiver is open");
        assert_eq!(
            network_slots.available_permits(),
            NETWORK_QUEUE_SLOTS - MAX_PEER_NETWORK_SLOTS - 1
        );
        drop(healthy_rx);
        assert!(matches!(
            channel.try_send(queued),
            Err(TrySendError::Closed(_))
        ));
        assert_eq!(
            healthy_tx
                .network_slots_used
                .as_ref()
                .unwrap()
                .load(Ordering::Relaxed),
            0
        );
        drop(congested_rx);
        assert!(matches!(
            congested_tx.prepare(rpc_fragment(b"after-close")),
            Err(TunnelError::Shutdown)
        ));
        assert_eq!(network_slots.available_permits(), NETWORK_QUEUE_SLOTS);
        assert_eq!(
            congested_tx
                .network_slots_used
                .as_ref()
                .unwrap()
                .load(Ordering::Relaxed),
            0
        );
    }

    #[tokio::test(start_paused = true)]
    async fn expire_disabled_preserves_reliable_packets_while_expire_enabled_counts_drops() {
        use crate::foundation::stats::{LabelSet, MetricName, StatsManager};

        let stats = StatsManager::new();
        let drop_counter = stats.get_counter(MetricName::MpscExpiredDrops, LabelSet::new());

        let (reliable_tx, mut reliable_rx) =
            MpscTunnelReceiver::channel_with_options(true, false, Some(drop_counter.clone()));
        reliable_tx.set_baseline_rtt_us(100_000);
        for i in 0..6u8 {
            let mut data_pkt = ZCPacket::new_with_payload(&[b'r', i]);
            data_pkt.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
            reliable_tx.try_send(data_pkt).unwrap();
        }

        let (lossy_tx, mut lossy_rx) =
            MpscTunnelReceiver::channel_with_options(true, true, Some(drop_counter.clone()));
        lossy_tx.set_baseline_rtt_us(100_000);
        for i in 0..8u8 {
            let mut lossy_pkt = ZCPacket::new_with_payload(&[b'l', i]);
            lossy_pkt.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
            lossy_tx.try_send(lossy_pkt).unwrap();
        }

        // Transient burst (< 100 ms interval): 0 drops on both.
        tokio::time::advance(Duration::from_millis(30)).await;
        assert_eq!(reliable_rx.recv().await.unwrap().payload(), b"r\x00");
        assert_eq!(lossy_rx.recv().await.unwrap().payload(), b"l\x00");
        assert_eq!(drop_counter.get(), 0);

        // Sustained congestion (>= 100 ms interval): aqm_enabled=false keeps all, aqm_enabled=true drops.
        tokio::time::advance(Duration::from_millis(120)).await;
        let mut reliable_count = 1usize;
        while reliable_rx.try_recv().is_some() {
            reliable_count += 1;
            tokio::time::advance(Duration::from_millis(120)).await;
        }
        assert_eq!(reliable_count, 6);
        assert_eq!(drop_counter.get(), 0);

        let mut lossy_count = 1usize;
        while lossy_rx.try_recv().is_some() {
            lossy_count += 1;
            tokio::time::advance(Duration::from_millis(120)).await;
        }
        assert!(lossy_count < 8);
        assert!(drop_counter.get() > 0);
    }

    #[tokio::test]
    async fn control_flush_notifier_flushes_sink_while_tx_is_idle() {
        use futures::Sink;
        use std::task::{Context, Poll};

        struct FlushCountingSink {
            flushes: Arc<AtomicUsize>,
        }

        impl Sink<ZCPacket> for FlushCountingSink {
            type Error = TunnelError;

            fn poll_ready(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }

            fn start_send(self: Pin<&mut Self>, _item: ZCPacket) -> Result<(), Self::Error> {
                Ok(())
            }

            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                self.flushes.fetch_add(1, Ordering::Relaxed);
                Poll::Ready(Ok(()))
            }

            fn poll_close(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }
        }

        let flushes = Arc::new(AtomicUsize::new(0));
        let notifier = Arc::new(Notify::new());
        let wrapper = crate::tunnel::wrapper::TunnelWrapper::new(
            futures::stream::pending::<Result<ZCPacket, TunnelError>>(),
            FlushCountingSink {
                flushes: flushes.clone(),
            },
            None,
        )
        .with_flush_notifier(notifier.clone());

        let tunnel = MpscTunnel::new_peer_conn(wrapper, Duration::from_secs(30), false, None);
        tokio::task::yield_now().await;
        assert_eq!(flushes.load(Ordering::Relaxed), 0);

        notifier.notify_one();
        tokio::time::timeout(Duration::from_secs(1), async {
            while flushes.load(Ordering::Relaxed) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(tunnel);
    }
}

#[cfg(test)]
#[path = "mpsc_fq_codel_tests.rs"]
mod mpsc_fq_codel_tests;
