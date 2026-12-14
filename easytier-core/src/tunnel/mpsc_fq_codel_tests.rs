use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, atomic::Ordering},
    task::{Context, Poll},
    time::Duration,
};

use futures::Sink;
use parking_lot::Mutex;
use tokio::{
    sync::Semaphore,
    time::{Instant, Sleep},
};

use super::*;
use crate::{
    config::memory_tier::mpsc_network_queue_slots,
    foundation::stats::{LabelSet, MetricName, StatsManager},
    tunnel::wrapper::TunnelWrapper,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordedKind {
    TcpBulk(u32),
    Icmp(u16),
    UdpDns(u32),
    Route(u32),
    L4MuxTcp(u32),
    Ping(u32),
}

#[derive(Debug, Clone, Copy)]
struct RecordedArrival {
    dequeued_at: Instant,
    kind: RecordedKind,
}

struct RateLimitedSink {
    bytes_per_sec: f64,
    wire_free_at: Instant,
    sleep: Pin<Box<Sleep>>,
    records: Arc<Mutex<Vec<RecordedArrival>>>,
    next_expected_tcp_seq: u32,
    drop_signal: Option<Arc<Mutex<Option<Instant>>>>,
}

impl RateLimitedSink {
    const PACING_QUANTUM: Duration = Duration::from_millis(1);

    fn new(bytes_per_sec: f64, records: Arc<Mutex<Vec<RecordedArrival>>>) -> Self {
        let now = Instant::now();
        Self {
            bytes_per_sec,
            wire_free_at: now,
            sleep: Box::pin(tokio::time::sleep_until(now)),
            records,
            next_expected_tcp_seq: 0,
            drop_signal: None,
        }
    }

    fn with_drop_signal(mut self, signal: Arc<Mutex<Option<Instant>>>) -> Self {
        self.drop_signal = Some(signal);
        self
    }
}

fn classify_recorded_packet(item: &ZCPacket) -> RecordedKind {
    let hdr = item.peer_manager_header().expect("peer manager header");
    let ptype = hdr.packet_type;
    let payload = item.payload();
    if ptype == PacketType::Ping as u8 {
        let seq = u32::from_le_bytes(payload[0..4].try_into().unwrap());
        RecordedKind::Ping(seq)
    } else if ptype == PacketType::RoutePacket as u8 {
        let seq = u32::from_le_bytes(payload[0..4].try_into().unwrap());
        RecordedKind::Route(seq)
    } else if ptype == PacketType::L4MuxTcp as u8 {
        let seq = u32::from_le_bytes(payload[16..20].try_into().unwrap());
        RecordedKind::L4MuxTcp(seq)
    } else if ptype == PacketType::Data as u8 {
        match payload[9] {
            6 => {
                let seq = u32::from_le_bytes(payload[40..44].try_into().unwrap());
                RecordedKind::TcpBulk(seq)
            }
            1 => {
                let seq = u16::from_be_bytes(payload[26..28].try_into().unwrap());
                RecordedKind::Icmp(seq)
            }
            17 => {
                let seq = u32::from_le_bytes(payload[28..32].try_into().unwrap());
                RecordedKind::UdpDns(seq)
            }
            other => panic!("unexpected IPv4 protocol {other}"),
        }
    } else {
        panic!("unexpected PacketType {ptype}");
    }
}

impl Sink<ZCPacket> for RateLimitedSink {
    type Error = TunnelError;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let now = Instant::now();
        if self.wire_free_at <= now + Self::PACING_QUANTUM {
            return Poll::Ready(Ok(()));
        }
        match self.sleep.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Ok(())),
            Poll::Pending => Poll::Pending,
        }
    }

    fn start_send(mut self: Pin<&mut Self>, item: ZCPacket) -> Result<(), Self::Error> {
        let now = Instant::now();
        let kind = classify_recorded_packet(&item);
        if let RecordedKind::TcpBulk(seq) = kind {
            if seq > self.next_expected_tcp_seq
                && let Some(signal) = &self.drop_signal
            {
                let mut guard = signal.lock();
                if guard.is_none() {
                    *guard = Some(now);
                }
            }
            if seq >= self.next_expected_tcp_seq {
                self.next_expected_tcp_seq = seq + 1;
            }
        }
        self.records.lock().push(RecordedArrival {
            dequeued_at: now,
            kind,
        });
        let bytes = item.payload_len().max(1) as f64;
        let tx_dur = Duration::from_secs_f64(bytes / self.bytes_per_sec);
        let wire_free_at = self.wire_free_at.max(now) + tx_dur;
        self.wire_free_at = wire_free_at;
        let wake_at = wire_free_at
            .checked_sub(Self::PACING_QUANTUM)
            .map_or(now, |t| t.max(now));
        self.sleep = Box::pin(tokio::time::sleep_until(wake_at));
        Ok(())
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let now = Instant::now();
        if self.wire_free_at <= now + Self::PACING_QUANTUM {
            return Poll::Ready(Ok(()));
        }
        match self.sleep.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Ok(())),
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.poll_flush(cx)
    }
}

fn make_ipv4_tcp_packet(
    src_ip: [u8; 4],
    dst_ip: [u8; 4],
    src_port: u16,
    dst_port: u16,
    seq: u32,
    total_len: usize,
) -> ZCPacket {
    assert!(total_len >= 44);
    let mut buf = vec![0u8; total_len];
    buf[0] = 0x45;
    buf[2..4].copy_from_slice(&(total_len as u16).to_be_bytes());
    buf[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
    buf[8] = 64;
    buf[9] = 6;
    buf[12..16].copy_from_slice(&src_ip);
    buf[16..20].copy_from_slice(&dst_ip);
    buf[20..22].copy_from_slice(&src_port.to_be_bytes());
    buf[22..24].copy_from_slice(&dst_port.to_be_bytes());
    buf[32] = 0x50;
    buf[40..44].copy_from_slice(&seq.to_le_bytes());

    let mut pkt = ZCPacket::new_with_payload(&buf);
    pkt.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
    pkt
}

fn make_ipv4_icmp_echo_packet(
    src_ip: [u8; 4],
    dst_ip: [u8; 4],
    echo_id: u16,
    seq: u16,
    total_len: usize,
) -> ZCPacket {
    assert!(total_len >= 28);
    let mut buf = vec![0u8; total_len];
    buf[0] = 0x45;
    buf[2..4].copy_from_slice(&(total_len as u16).to_be_bytes());
    buf[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
    buf[8] = 64;
    buf[9] = 1;
    buf[12..16].copy_from_slice(&src_ip);
    buf[16..20].copy_from_slice(&dst_ip);
    buf[20] = 8;
    buf[21] = 0;
    buf[24..26].copy_from_slice(&echo_id.to_be_bytes());
    buf[26..28].copy_from_slice(&seq.to_be_bytes());

    let mut pkt = ZCPacket::new_with_payload(&buf);
    pkt.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
    pkt
}

fn make_ipv4_udp_packet(
    src_ip: [u8; 4],
    dst_ip: [u8; 4],
    src_port: u16,
    dst_port: u16,
    seq: u32,
    total_len: usize,
) -> ZCPacket {
    assert!(total_len >= 32);
    let mut buf = vec![0u8; total_len];
    buf[0] = 0x45;
    buf[2..4].copy_from_slice(&(total_len as u16).to_be_bytes());
    buf[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
    buf[8] = 64;
    buf[9] = 17;
    buf[12..16].copy_from_slice(&src_ip);
    buf[16..20].copy_from_slice(&dst_ip);
    buf[20..22].copy_from_slice(&src_port.to_be_bytes());
    buf[22..24].copy_from_slice(&dst_port.to_be_bytes());
    buf[24..26].copy_from_slice(&((total_len - 20) as u16).to_be_bytes());
    buf[28..32].copy_from_slice(&seq.to_le_bytes());

    let mut pkt = ZCPacket::new_with_payload(&buf);
    pkt.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
    pkt
}

fn make_route_packet(seq: u32) -> ZCPacket {
    let mut pkt = ZCPacket::new_with_payload(&seq.to_le_bytes());
    pkt.fill_peer_manager_hdr(1, 2, PacketType::RoutePacket as u8);
    pkt
}

fn make_l4_mux_tcp_data_packet(stream_id: u32, seq: u32, payload_len: usize) -> ZCPacket {
    assert!(payload_len >= 20);
    let mut buf = vec![0u8; payload_len];
    buf[0] = 1;
    buf[1] = L4MUX_MSG_TYPE_DATA;
    buf[4..8].copy_from_slice(&stream_id.to_be_bytes());
    buf[12..14].copy_from_slice(&((payload_len - 16) as u16).to_be_bytes());
    buf[16..20].copy_from_slice(&seq.to_le_bytes());

    let mut pkt = ZCPacket::new_with_payload(&buf);
    pkt.fill_peer_manager_hdr(1, 2, PacketType::L4MuxTcp as u8);
    pkt.set_l4_mux_is_data(true);
    pkt.set_l4_mux_shard_key(Some(stream_id));
    pkt
}

fn make_ping_packet(seq: u32) -> ZCPacket {
    let mut pkt = ZCPacket::new_with_payload(&seq.to_le_bytes());
    pkt.fill_peer_manager_hdr(1, 2, PacketType::Ping as u8);
    pkt
}

#[tokio::test(start_paused = true)]
async fn mpsc_fq_codel_sparse_flow_latency_and_intra_flow_fifo_under_bulk_saturation() {
    let records = Arc::new(Mutex::new(Vec::new()));
    let sink = RateLimitedSink::new(2_500_000.0, records.clone());
    let wrapper = TunnelWrapper::new(
        futures::stream::pending::<Result<ZCPacket, TunnelError>>(),
        sink,
        None,
    );

    let network_slots = Arc::new(Semaphore::new(NETWORK_QUEUE_SLOTS));
    let mut tunnel = MpscTunnel::new_peer_conn(wrapper, Duration::from_secs(30), true, None);
    let mut sender = tunnel.get_sink();
    sender.set_network_slots(network_slots.clone());
    sender.set_baseline_rtt_us(250_000);

    let src_ip = [192, 0, 2, 1];
    let dst_ip = [192, 0, 2, 2];

    let mut tcp_seq = 0u32;
    for _ in 0..150 {
        let pkt = make_ipv4_tcp_packet(src_ip, dst_ip, 40000, 5201, tcp_seq, 1400);
        sender.send(pkt).await.unwrap();
        tcp_seq += 1;
    }
    tokio::task::yield_now().await;

    let mut icmp_enqueued = Vec::with_capacity(10);
    let mut dns_enqueued = Vec::with_capacity(10);

    for round in 0..10u32 {
        tokio::time::sleep(Duration::from_millis(16)).await;
        for _ in 0..20 {
            let pkt = make_ipv4_tcp_packet(src_ip, dst_ip, 40000, 5201, tcp_seq, 1400);
            sender.send(pkt).await.unwrap();
            tcp_seq += 1;
        }
        icmp_enqueued.push(Instant::now());
        sender
            .send(make_ipv4_icmp_echo_packet(
                src_ip,
                dst_ip,
                0x1234,
                round as u16,
                64,
            ))
            .await
            .unwrap();
        dns_enqueued.push(Instant::now());
        sender
            .send(make_ipv4_udp_packet(src_ip, dst_ip, 53000, 53, round, 80))
            .await
            .unwrap();
    }
    assert_eq!(tcp_seq, 350);

    tokio::time::timeout(Duration::from_secs(5), async {
        while records.lock().len() < 370 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for 370 packets to drain through rate-limited sink (recorded={}, queued={})",
            records.lock().len(),
            sender.queued_items_count()
        )
    });

    let captured = records.lock().clone();
    let mut received_tcp = Vec::with_capacity(350);
    let mut max_icmp_delay = Duration::ZERO;
    let mut max_dns_delay = Duration::ZERO;
    let mut icmp_count = 0usize;
    let mut dns_count = 0usize;

    for rec in captured {
        match rec.kind {
            RecordedKind::TcpBulk(seq) => received_tcp.push(seq),
            RecordedKind::Icmp(seq) => {
                let delay = rec
                    .dequeued_at
                    .saturating_duration_since(icmp_enqueued[seq as usize]);
                max_icmp_delay = max_icmp_delay.max(delay);
                icmp_count += 1;
            }
            RecordedKind::UdpDns(seq) => {
                let delay = rec
                    .dequeued_at
                    .saturating_duration_since(dns_enqueued[seq as usize]);
                max_dns_delay = max_dns_delay.max(delay);
                dns_count += 1;
            }
            other => panic!("unexpected packet kind {other:?}"),
        }
    }

    assert_eq!(icmp_count, 10);
    assert_eq!(dns_count, 10);
    assert_eq!(
        received_tcp,
        (0..350).collect::<Vec<u32>>(),
        "bulk TCP flow must preserve strict 0..350 FIFO order with zero intra-flow reordering"
    );
    assert!(
        max_icmp_delay < Duration::from_millis(15),
        "sparse ICMP queuing delay {max_icmp_delay:?} exceeded 15ms under bulk TCP saturation"
    );
    assert!(
        max_dns_delay < Duration::from_millis(15),
        "sparse UDP DNS queuing delay {max_dns_delay:?} exceeded 15ms under bulk TCP saturation"
    );

    tunnel.close();
}

#[tokio::test(start_paused = true)]
async fn mpsc_fq_codel_sustained_overload_bounds_sojourn_and_preserves_control_and_l4mux() {
    let stats = StatsManager::new();
    let drop_counter = stats.get_counter(MetricName::MpscExpiredDrops, LabelSet::new());
    let drop_signal = Arc::new(Mutex::new(None::<Instant>));

    let records = Arc::new(Mutex::new(Vec::new()));
    let sink =
        RateLimitedSink::new(2_500_000.0, records.clone()).with_drop_signal(drop_signal.clone());
    let wrapper = TunnelWrapper::new(
        futures::stream::pending::<Result<ZCPacket, TunnelError>>(),
        sink,
        None,
    );

    let network_slots = Arc::new(Semaphore::new(NETWORK_QUEUE_SLOTS));
    let mut tunnel = MpscTunnel::new_peer_conn_with_config(
        wrapper,
        Duration::from_secs(30),
        MpscTunnelConfig {
            memory_tier: MemoryTier::Standard,
            aqm_enabled: true,
            expired_drops: Some(drop_counter.clone()),
        },
    );
    let mut sender = tunnel.get_sink();
    sender.set_network_slots(network_slots.clone());
    sender.set_baseline_rtt_us(100_000);

    let start = Instant::now();
    let overload_end = start + Duration::from_millis(900);
    let tcp_enqueued = Arc::new(Mutex::new(Vec::<Instant>::new()));

    // Loss-responsive bulk flow: probes at ~33.6 Mbps (3 * 1400 B / 1 ms) until receiver
    // observes a CoDel drop (+50 ms feedback), drains standing queue over 220 ms, then resumes
    // pacing at ~16.8 Mbps (3 * 1400 B / 2 ms). Under b1861ea0 (no CoDel), 0 drops occur so
    // sender stays at ~33.6 Mbps and standing queue bloats >300 ms.
    let bulk_sender = sender.clone();
    let bulk_enqueued = tcp_enqueued.clone();
    let bulk_signal = drop_signal.clone();
    let bulk_task = tokio::spawn(async move {
        let mut seq = 0u32;
        let mut backed_off = false;
        let mut batch_count = 0usize;
        while Instant::now() < overload_end {
            let observed_drop_at = *bulk_signal.lock();
            if !backed_off
                && let Some(drop_at) = observed_drop_at
                && Instant::now() >= drop_at + Duration::from_millis(50)
            {
                backed_off = true;
                batch_count = 0;
                tokio::select! {
                    _ = tokio::time::sleep_until(overload_end) => break,
                    _ = tokio::time::sleep(Duration::from_millis(220)) => {}
                }
                continue;
            }

            let pkt = make_ipv4_tcp_packet([192, 0, 2, 1], [192, 0, 2, 2], 40000, 5201, seq, 1400);
            let completed = tokio::select! {
                _ = tokio::time::sleep_until(overload_end) => false,
                res = bulk_sender.send(pkt) => {
                    res.unwrap();
                    true
                }
            };
            if !completed {
                break;
            }
            bulk_enqueued.lock().push(Instant::now());
            seq += 1;
            batch_count += 1;
            let sleep_dur = if backed_off && batch_count >= 3 {
                batch_count = 0;
                Some(Duration::from_millis(2))
            } else if !backed_off && batch_count >= 3 {
                batch_count = 0;
                Some(Duration::from_millis(1))
            } else {
                None
            };
            if let Some(pacing) = sleep_dur {
                tokio::select! {
                    _ = tokio::time::sleep_until(overload_end) => break,
                    _ = tokio::time::sleep(pacing) => {}
                }
            }
        }
    });

    let ctrl_sender = sender.clone();
    let ctrl_task = tokio::spawn(async move {
        for i in 0..16u32 {
            ctrl_sender.send(make_route_packet(i)).await.unwrap();
            ctrl_sender
                .send(make_l4_mux_tcp_data_packet(77, i, 1400))
                .await
                .unwrap();
            ctrl_sender.send(make_ping_packet(i)).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });

    let (bulk_res, ctrl_res) = tokio::join!(bulk_task, ctrl_task);
    bulk_res.unwrap();
    ctrl_res.unwrap();

    // Drain remaining queued packets after the 900 ms overload window ends.
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut last_len = records.lock().len();
        let mut quiet_ticks = 0usize;
        loop {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let cur_len = records.lock().len();
            if cur_len == last_len && network_slots.available_permits() == NETWORK_QUEUE_SLOTS {
                quiet_ticks += 1;
                if quiet_ticks >= 5 {
                    break;
                }
            } else {
                last_len = cur_len;
                quiet_ticks = 0;
            }
        }
    })
    .await
    .expect("timed out draining sustained overload queue");

    assert!(
        drop_counter.get() > 0,
        "expected CoDel to drop excess L3 Data packets under sustained overload"
    );

    let captured = records.lock().clone();
    let enqueued_times = tcp_enqueued.lock().clone();
    let steady_start = start + Duration::from_millis(530);

    let mut steady_sojourns = Vec::new();
    let mut route_seqs = Vec::new();
    let mut l4mux_seqs = Vec::new();
    let mut ping_seqs = Vec::new();

    for rec in captured {
        match rec.kind {
            RecordedKind::TcpBulk(seq) => {
                if rec.dequeued_at >= steady_start && rec.dequeued_at <= overload_end {
                    let sojourn = rec
                        .dequeued_at
                        .saturating_duration_since(enqueued_times[seq as usize]);
                    steady_sojourns.push(sojourn);
                }
            }
            RecordedKind::Route(seq) => route_seqs.push(seq),
            RecordedKind::L4MuxTcp(seq) => l4mux_seqs.push(seq),
            RecordedKind::Ping(seq) => ping_seqs.push(seq),
            other => panic!("unexpected packet kind {other:?}"),
        }
    }

    assert!(
        !steady_sojourns.is_empty(),
        "expected L3 Data samples in steady-state window 530..900 ms"
    );
    let max_steady_sojourn = *steady_sojourns.iter().max().unwrap();
    assert!(
        max_steady_sojourn < Duration::from_millis(40),
        "steady-state L3 Data sojourn {max_steady_sojourn:?} exceeded 40ms"
    );

    assert_eq!(
        route_seqs,
        (0..16).collect::<Vec<u32>>(),
        "RoutePacket control traffic must suffer 0 drops"
    );
    assert_eq!(
        l4mux_seqs,
        (0..16).collect::<Vec<u32>>(),
        "L4MuxTcp reliable data must suffer 0 CoDel drops"
    );
    assert_eq!(
        ping_seqs,
        (0..16).collect::<Vec<u32>>(),
        "Ping heartbeats must suffer 0 drops"
    );

    tunnel.close();
}

#[tokio::test(start_paused = true)]
async fn mpsc_fq_codel_transient_150ms_bbr_startup_burst_suffers_zero_drops() {
    let stats = StatsManager::new();
    let drop_counter = stats.get_counter(MetricName::MpscExpiredDrops, LabelSet::new());

    // 4.0 MB/s (32 Mbps) drains 250 * 1400 B = 350 KB in 87.5 ms (< 90 ms < 150 ms CoDel interval).
    let records = Arc::new(Mutex::new(Vec::new()));
    let sink = RateLimitedSink::new(4_000_000.0, records.clone());
    let wrapper = TunnelWrapper::new(
        futures::stream::pending::<Result<ZCPacket, TunnelError>>(),
        sink,
        None,
    );

    let network_slots = Arc::new(Semaphore::new(NETWORK_QUEUE_SLOTS));
    let mut tunnel = MpscTunnel::new_peer_conn_with_config(
        wrapper,
        Duration::from_secs(30),
        MpscTunnelConfig {
            memory_tier: MemoryTier::Standard,
            aqm_enabled: true,
            expired_drops: Some(drop_counter.clone()),
        },
    );
    let mut sender = tunnel.get_sink();
    sender.set_network_slots(network_slots);
    sender.set_baseline_rtt_us(150_000);

    let start = Instant::now();
    for seq in 0..250u32 {
        let pkt = make_ipv4_tcp_packet([192, 0, 2, 1], [192, 0, 2, 2], 41000, 5201, seq, 1400);
        sender.send(pkt).await.unwrap();
    }

    tokio::time::timeout(Duration::from_secs(5), async {
        while records.lock().len() < 250 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for 250-packet transient burst to drain (recorded={}, drops={}, queued={})",
            records.lock().len(),
            drop_counter.get(),
            sender.queued_items_count()
        )
    });

    let drain_elapsed = start.elapsed();
    assert!(
        drain_elapsed <= Duration::from_millis(95),
        "expected transient burst to drain within ~90 ms, took {drain_elapsed:?}"
    );
    assert_eq!(
        drop_counter.get(),
        0,
        "transient burst draining in {drain_elapsed:?} (< 150 ms interval) must suffer 0 CoDel drops"
    );

    let seqs: Vec<u32> = records
        .lock()
        .iter()
        .map(|rec| match rec.kind {
            RecordedKind::TcpBulk(seq) => seq,
            other => panic!("unexpected packet kind {other:?}"),
        })
        .collect();
    assert_eq!(seqs, (0..250).collect::<Vec<u32>>());

    tunnel.close();
}

#[tokio::test(start_paused = true)]
async fn mpsc_fq_codel_foreign_network_data_and_l4mux_isolation() {
    let stats = StatsManager::new();
    let drop_counter = stats.get_counter(MetricName::MpscExpiredDrops, LabelSet::new());

    let network_slots = Arc::new(Semaphore::new(mpsc_network_queue_slots(
        MemoryTier::Standard,
    )));
    let (mut sender, mut receiver) = MpscTunnelReceiver::channel_with_config(
        true,
        MpscTunnelConfig {
            memory_tier: MemoryTier::Standard,
            aqm_enabled: true,
            expired_drops: Some(drop_counter.clone()),
        },
    );
    sender.set_network_slots(network_slots.clone());
    sender.set_baseline_rtt_us(100_000);

    let wrap_foreign = |inner: &ZCPacket| {
        let mut pkt = ZCPacket::new_for_foreign_network(&"foreign-net".to_owned(), 2, inner);
        pkt.fill_peer_manager_hdr(1, 2, PacketType::ForeignNetworkPacket as u8);
        pkt
    };

    let sample_bulk = wrap_foreign(&make_ipv4_tcp_packet(
        [192, 0, 2, 10],
        [192, 0, 2, 20],
        45000,
        5201,
        0,
        1400,
    ));
    let sample_icmp = wrap_foreign(&make_ipv4_icmp_echo_packet(
        [192, 0, 2, 10],
        [192, 0, 2, 20],
        0x4321,
        0,
        64,
    ));
    let sample_l4mux = make_l4_mux_tcp_data_packet(88, 0, 256);

    assert!(
        matches!(classify_packet(&sample_bulk), QueueClass::L3(_)),
        "unencrypted ForeignNetworkPacket(Data TCP) must classify into Tier 3 L3"
    );
    assert!(
        matches!(classify_packet(&sample_icmp), QueueClass::L3(_)),
        "unencrypted ForeignNetworkPacket(Data ICMP) must classify into Tier 3 L3"
    );
    assert!(
        matches!(classify_packet(&sample_l4mux), QueueClass::L4Mux(_)),
        "L4MuxTcp data must classify into Tier 3 L4Mux"
    );

    // Enqueue bulk foreign data first, then sparse foreign ICMP, L4MuxTcp data, and RoutePacket.
    for seq in 0..80u32 {
        let bulk = wrap_foreign(&make_ipv4_tcp_packet(
            [192, 0, 2, 10],
            [192, 0, 2, 20],
            45000,
            5201,
            seq,
            1400,
        ));
        sender.try_send(bulk).unwrap();
    }
    for seq in 0..4u16 {
        let icmp = wrap_foreign(&make_ipv4_icmp_echo_packet(
            [192, 0, 2, 10],
            [192, 0, 2, 20],
            0x4321,
            seq,
            64,
        ));
        sender.try_send(icmp).unwrap();
    }
    for seq in 0..10u32 {
        sender
            .try_send(make_l4_mux_tcp_data_packet(88, seq, 256))
            .unwrap();
    }
    sender.try_send(make_route_packet(999)).unwrap();

    // Tier 2 Control (RoutePacket) must dequeue first.
    let first = receiver.recv().await.unwrap();
    assert_eq!(
        first.peer_manager_header().unwrap().packet_type,
        PacketType::RoutePacket as u8
    );

    // Sparse foreign ICMP and fresh L4MuxTcp must interleave ahead of the 80-packet bulk foreign flow.
    let mut early_icmp = 0usize;
    let mut early_l4mux = 0usize;
    for _ in 0..20 {
        let pkt = receiver.try_recv().unwrap();
        let hdr = pkt.peer_manager_header().unwrap();
        if hdr.packet_type == PacketType::L4MuxTcp as u8 {
            early_l4mux += 1;
        } else if hdr.packet_type == PacketType::ForeignNetworkPacket as u8 {
            let unwrapped = pkt.foreign_network_packet();
            if unwrapped.payload()[9] == 1 {
                early_icmp += 1;
            }
        }
    }
    assert_eq!(
        early_icmp, 4,
        "all 4 sparse foreign ICMP packets must preempt bulk foreign TCP"
    );
    assert!(
        early_l4mux >= 8,
        "fresh L4MuxTcp flow must get DRR service ahead of saturated bulk foreign TCP"
    );

    // Advance past CoDel interval and drain remainder: foreign bulk L3 Data gets CoDel drops,
    // while L4MuxTcp suffers 0 CoDel drops.
    tokio::time::advance(Duration::from_millis(120)).await;
    let mut total_l4mux = early_l4mux;
    while let Some(pkt) = receiver.try_recv() {
        if pkt.peer_manager_header().unwrap().packet_type == PacketType::L4MuxTcp as u8 {
            total_l4mux += 1;
        }
        tokio::time::advance(Duration::from_millis(120)).await;
    }

    assert_eq!(
        total_l4mux, 10,
        "L4MuxTcp must suffer 0 CoDel drops even alongside CoDel-dropping foreign L3 Data"
    );
    assert!(
        drop_counter.get() > 0,
        "unencrypted ForeignNetworkPacket(Data) must receive CoDel protection under sustained queuing"
    );
    assert_eq!(sender.queued_items_count(), 0);
    assert_eq!(sender.network_slots_used_count(), 0);
    assert_eq!(
        network_slots.available_permits(),
        mpsc_network_queue_slots(MemoryTier::Standard)
    );
}

#[tokio::test(start_paused = true)]
async fn mpsc_fq_codel_close_and_disconnect_drain_release_slots_and_queued_items() {
    let total_network_slots = mpsc_network_queue_slots(MemoryTier::Standard);
    let ordinary_cap = crate::config::memory_tier::mpsc_ordinary_capacity(MemoryTier::Standard);

    // Part A: Channel disconnect drains control_queue + FqCodelScheduler buckets cleanly before None.
    let network_slots = Arc::new(Semaphore::new(total_network_slots));
    let (mut sender, mut receiver) = MpscTunnelReceiver::channel_with_config(
        true,
        MpscTunnelConfig::for_tier(MemoryTier::Standard),
    );
    sender.set_network_slots(network_slots.clone());

    let queued_items_ref = sender.queued_items.clone();
    let network_slots_used_ref = sender.network_slots_used.as_ref().unwrap().clone();

    for seq in 0..(ordinary_cap + 8) {
        let pkt = make_ipv4_tcp_packet(
            [192, 0, 2, 1],
            [192, 0, 2, 2],
            42000,
            5201,
            seq as u32,
            1400,
        );
        sender.try_send(pkt).unwrap();
    }
    sender
        .try_send(ZCPacket::batch(vec![
            make_route_packet(1),
            make_route_packet(2),
            make_route_packet(3),
        ]))
        .unwrap();
    sender
        .try_send(make_l4_mux_tcp_data_packet(99, 0, 256))
        .unwrap();

    assert_eq!(network_slots_used_ref.load(Ordering::Relaxed), 10);
    assert_eq!(
        queued_items_ref.load(Ordering::Relaxed),
        ordinary_cap + 8 + 3 + 1
    );

    drop(sender);

    let mut drained = 0usize;
    while receiver.recv().await.is_some() {
        drained += 1;
    }
    assert_eq!(drained, ordinary_cap + 8 + 3 + 1);
    assert_eq!(queued_items_ref.load(Ordering::Relaxed), 0);
    assert_eq!(network_slots_used_ref.load(Ordering::Relaxed), 0);
    assert_eq!(network_slots.available_permits(), total_network_slots);

    // Part B: MpscTunnelReceiver::close() drops all queued items & permits immediately.
    let (mut sender2, mut receiver2) = MpscTunnelReceiver::channel_with_config(
        true,
        MpscTunnelConfig::for_tier(MemoryTier::Standard),
    );
    sender2.set_network_slots(network_slots.clone());
    let queued_items_ref2 = sender2.queued_items.clone();
    let network_slots_used_ref2 = sender2.network_slots_used.as_ref().unwrap().clone();

    for seq in 0..(ordinary_cap + 10) {
        let pkt = make_ipv4_tcp_packet(
            [192, 0, 2, 3],
            [192, 0, 2, 4],
            43000,
            5201,
            seq as u32,
            1400,
        );
        sender2.try_send(pkt).unwrap();
    }
    sender2.try_send(make_route_packet(10)).unwrap();
    sender2
        .try_send(make_l4_mux_tcp_data_packet(100, 0, 256))
        .unwrap();
    sender2.try_send(make_ping_packet(1)).unwrap();

    assert_eq!(network_slots_used_ref2.load(Ordering::Relaxed), 12);
    assert!(queued_items_ref2.load(Ordering::Relaxed) > 0);

    receiver2.close();

    assert_eq!(queued_items_ref2.load(Ordering::Relaxed), 0);
    assert_eq!(network_slots_used_ref2.load(Ordering::Relaxed), 0);
    assert_eq!(network_slots.available_permits(), total_network_slots);
    assert!(receiver2.recv().await.is_none());
}

#[tokio::test(start_paused = true)]
async fn mpsc_fq_codel_transit_encrypted_foreign_packet_routes_to_l4mux_without_starving_ping_or_icmp()
 {
    let stats = StatsManager::new();
    let drop_counter = stats.get_counter(MetricName::MpscExpiredDrops, LabelSet::new());

    let network_slots = Arc::new(Semaphore::new(mpsc_network_queue_slots(
        MemoryTier::Standard,
    )));
    let (mut sender, mut receiver) = MpscTunnelReceiver::channel_with_config(
        true,
        MpscTunnelConfig {
            memory_tier: MemoryTier::Standard,
            aqm_enabled: true,
            expired_drops: Some(drop_counter.clone()),
        },
    );
    sender.set_network_slots(network_slots);
    sender.set_baseline_rtt_us(100_000);

    let make_transit_encrypted_foreign = |seq: u32| {
        let mut payload = vec![0xaa; 1400];
        payload[0..4].copy_from_slice(&seq.to_le_bytes());
        let mut pkt = ZCPacket::new_with_payload(&payload);
        pkt.fill_peer_manager_hdr(10, 20, PacketType::ForeignNetworkPacket as u8);
        pkt.mut_peer_manager_header().unwrap().set_encrypted(true);
        pkt
    };

    let sample = make_transit_encrypted_foreign(0);
    assert!(sample.flow_key().is_none());
    assert!(sample.flow_hash().is_none());
    assert!(!sample.is_aqm_droppable());
    assert!(
        matches!(classify_packet(&sample), QueueClass::L4Mux(_)),
        "transit encrypted ForeignNetworkPacket must route to Tier 3 L4Mux, not Tier 2 Control"
    );

    for seq in 0..60u32 {
        sender
            .try_send(make_transit_encrypted_foreign(seq))
            .unwrap();
    }
    for seq in 0..4u16 {
        sender
            .try_send(make_ipv4_icmp_echo_packet(
                [192, 0, 2, 1],
                [192, 0, 2, 2],
                0x5555,
                seq,
                64,
            ))
            .unwrap();
    }
    sender.try_send(make_ping_packet(1)).unwrap();
    sender.try_send(make_ping_packet(2)).unwrap();

    // Tier 1 Ping heartbeats must dequeue first despite 60 transit encrypted ForeignNetworkPackets.
    for expected_seq in [1u32, 2u32] {
        let pkt = receiver.recv().await.unwrap();
        assert_eq!(
            pkt.peer_manager_header().unwrap().packet_type,
            PacketType::Ping as u8
        );
        assert_eq!(
            u32::from_le_bytes(pkt.payload()[0..4].try_into().unwrap()),
            expected_seq
        );
    }

    // Sparse ICMP packets in Tier 3 L3 must not be starved by transit encrypted ForeignNetworkPacket.
    let mut early_icmp = 0usize;
    let mut dequeued_total = 0usize;
    for _ in 0..10 {
        let pkt = receiver.try_recv().unwrap();
        dequeued_total += 1;
        if pkt.peer_manager_header().unwrap().packet_type == PacketType::Data as u8
            && pkt.payload()[9] == 1
        {
            early_icmp += 1;
        }
    }
    assert_eq!(
        early_icmp, 4,
        "all 4 sparse ICMP packets must dequeue promptly ahead of 60 transit encrypted ForeignNetworkPackets"
    );

    // Advance past CoDel interval while draining remainder: transit encrypted ForeignNetworkPacket
    // in Tier 3 L4Mux must suffer 0 CoDel drops.
    tokio::time::advance(Duration::from_millis(150)).await;
    while receiver.try_recv().is_some() {
        dequeued_total += 1;
        tokio::time::advance(Duration::from_millis(150)).await;
    }
    assert_eq!(dequeued_total, 64);
    assert_eq!(drop_counter.get(), 0);
}

#[tokio::test(start_paused = true)]
async fn mpsc_fq_codel_origin_encrypted_foreign_data_enters_l3_and_codel_drops_while_preserving_control_and_l4mux()
 {
    let stats = StatsManager::new();
    let drop_counter = stats.get_counter(MetricName::MpscExpiredDrops, LabelSet::new());

    let network_slots = Arc::new(Semaphore::new(mpsc_network_queue_slots(
        MemoryTier::Standard,
    )));
    let (mut sender, mut receiver) = MpscTunnelReceiver::channel_with_config(
        true,
        MpscTunnelConfig {
            memory_tier: MemoryTier::Standard,
            aqm_enabled: true,
            expired_drops: Some(drop_counter.clone()),
        },
    );
    sender.set_network_slots(network_slots);
    sender.set_baseline_rtt_us(100_000);

    let make_origin_encrypted_foreign_data = |seq: u32| {
        let inner = make_ipv4_tcp_packet([192, 0, 2, 30], [192, 0, 2, 40], 46000, 5201, seq, 1400);
        let mut pkt = ZCPacket::new_for_foreign_network(&"origin-net".to_owned(), 2, &inner);
        pkt.fill_peer_manager_hdr(1, 2, PacketType::ForeignNetworkPacket as u8);
        let hash = crate::packet::flow::derive_aqm_flow_hash(&pkt);
        pkt.set_flow_hash(hash);
        pkt.set_aqm_droppable(true);
        pkt.mut_peer_manager_header().unwrap().set_encrypted(true);
        pkt
    };

    let sample = make_origin_encrypted_foreign_data(0);
    assert!(sample.is_aqm_droppable());
    assert!(sample.flow_hash().is_some());
    assert!(
        matches!(classify_packet(&sample), QueueClass::L3(_)),
        "origin-encrypted ForeignNetworkPacket(Data) must enter Tier 3 L3"
    );

    for seq in 0..80u32 {
        sender
            .try_send(make_origin_encrypted_foreign_data(seq))
            .unwrap();
    }
    for seq in 0..8u32 {
        sender.try_send(make_route_packet(seq)).unwrap();
        sender
            .try_send(make_l4_mux_tcp_data_packet(101, seq, 256))
            .unwrap();
    }

    tokio::time::advance(Duration::from_millis(120)).await;
    let mut received_route = 0usize;
    let mut received_l4mux = 0usize;
    while let Some(pkt) = receiver.try_recv() {
        let ptype = pkt.peer_manager_header().unwrap().packet_type;
        if ptype == PacketType::RoutePacket as u8 {
            received_route += 1;
        } else if ptype == PacketType::L4MuxTcp as u8 {
            received_l4mux += 1;
        }
        tokio::time::advance(Duration::from_millis(120)).await;
    }

    assert!(
        drop_counter.get() > 0,
        "origin-encrypted ForeignNetworkPacket(Data) must be CoDel-dropped under sustained queuing"
    );
    assert_eq!(received_route, 8, "RoutePacket must suffer 0 drops");
    assert_eq!(received_l4mux, 8, "L4MuxTcp data must suffer 0 drops");
}

#[tokio::test(start_paused = true)]
async fn mpsc_fq_codel_transit_encrypted_l4mux_tcp_consumes_data_slots_and_spares_ctrl_slots() {
    let compact_l4mux_data_cap =
        crate::config::memory_tier::mpsc_l4_mux_data_slots(MemoryTier::Compact);
    assert_eq!(compact_l4mux_data_cap, 32);

    let network_slots = Arc::new(Semaphore::new(mpsc_network_queue_slots(
        MemoryTier::Compact,
    )));
    let (mut sender, mut receiver) = MpscTunnelReceiver::channel_with_config(
        true,
        MpscTunnelConfig::for_tier(MemoryTier::Compact),
    );
    sender.set_network_slots(network_slots);

    let make_transit_encrypted_l4mux = |seq: u32| {
        let mut payload = vec![0x55; 256];
        payload[0..4].copy_from_slice(&seq.to_le_bytes());
        let mut pkt = ZCPacket::new_with_payload(&payload);
        pkt.fill_peer_manager_hdr(10, 20, PacketType::L4MuxTcp as u8);
        pkt.mut_peer_manager_header().unwrap().set_encrypted(true);
        pkt
    };

    let make_local_l4mux_ctrl = |msg_type: u8, stream_id: u32| {
        let mut payload = vec![0u8; 16];
        payload[0] = 1;
        payload[1] = msg_type;
        payload[4..8].copy_from_slice(&stream_id.to_be_bytes());
        let mut pkt = ZCPacket::new_with_payload(&payload);
        pkt.fill_peer_manager_hdr(1, 2, PacketType::L4MuxTcp as u8);
        pkt
    };

    let sample_transit = make_transit_encrypted_l4mux(0);
    assert!(!sample_transit.l4_mux_is_data());
    assert!(is_l4_mux_tcp_data(&sample_transit));
    assert!(!is_l4_mux_tcp_control(&sample_transit));

    let sample_ctrl = make_local_l4mux_ctrl(0x04, 1);
    assert!(is_l4_mux_tcp_control(&sample_ctrl));
    assert!(!is_l4_mux_tcp_data(&sample_ctrl));

    for seq in 0..compact_l4mux_data_cap as u32 {
        sender.try_send(make_transit_encrypted_l4mux(seq)).unwrap();
    }
    assert!(
        matches!(
            sender.try_send(make_transit_encrypted_l4mux(999)),
            Err(TunnelError::BufferFull)
        ),
        "33rd transit encrypted L4MuxTcp packet must hit Compact l4_mux_data_slots cap (32)"
    );

    // Local unencrypted L4MuxTcp control frames (Syn=0x01, WindowUpdate=0x04) must still succeed
    // because transit encrypted L4MuxTcp did not consume l4_mux_ctrl_slots.
    for i in 0..16u32 {
        let msg_type = if i % 2 == 0 { 0x01 } else { 0x04 };
        sender.try_send(make_local_l4mux_ctrl(msg_type, i)).unwrap();
    }

    let mut drained = 0usize;
    while receiver.try_recv().is_some() {
        drained += 1;
    }
    assert_eq!(drained, compact_l4mux_data_cap + 16);
    assert_eq!(sender.queued_items_count(), 0);
    assert_eq!(sender.network_slots_used_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn mpsc_fq_codel_l4mux_fin_never_overtakes_data_and_window_update_preempts() {
    let compact_l4mux_data_cap =
        crate::config::memory_tier::mpsc_l4_mux_data_slots(MemoryTier::Compact);
    assert_eq!(compact_l4mux_data_cap, 32);

    let network_slots = Arc::new(Semaphore::new(mpsc_network_queue_slots(
        MemoryTier::Compact,
    )));
    let (mut sender, mut receiver) = MpscTunnelReceiver::channel_with_config(
        true,
        MpscTunnelConfig::for_tier(MemoryTier::Compact),
    );
    sender.set_network_slots(network_slots);

    let make_l4mux_ctrl_or_fin = |stream_id: u32, msg_type: u8, seq: u32| {
        let mut buf = vec![0u8; 20];
        buf[0] = 1;
        buf[1] = msg_type;
        buf[4..8].copy_from_slice(&stream_id.to_be_bytes());
        buf[16..20].copy_from_slice(&seq.to_le_bytes());
        let mut pkt = ZCPacket::new_with_payload(&buf);
        pkt.fill_peer_manager_hdr(1, 2, PacketType::L4MuxTcp as u8);
        pkt.set_l4_mux_shard_key(Some(stream_id));
        pkt
    };

    const STREAM_ID: u32 = 42;
    for seq in 0..compact_l4mux_data_cap as u32 {
        sender
            .try_send(make_l4_mux_tcp_data_packet(STREAM_ID, seq, 256))
            .unwrap();
    }
    assert!(
        matches!(
            sender.try_send(make_l4_mux_tcp_data_packet(STREAM_ID, 999, 256)),
            Err(TunnelError::BufferFull)
        ),
        "33rd L4MuxTcp Data frame must hit Compact l4_mux_data_slots cap (32)"
    );

    // Fin (0x05) then WindowUpdate (0x04) on the same stream_id = 42.
    sender
        .try_send(make_l4mux_ctrl_or_fin(STREAM_ID, 0x05, 1000))
        .unwrap();
    sender
        .try_send(make_l4mux_ctrl_or_fin(STREAM_ID, 0x04, 2000))
        .unwrap();

    let mut dequeued = Vec::with_capacity(compact_l4mux_data_cap + 2);
    while let Some(pkt) = receiver.try_recv() {
        let payload = pkt.payload();
        let msg_type = payload[1];
        let seq = u32::from_le_bytes(payload[16..20].try_into().unwrap());
        dequeued.push((msg_type, seq));
    }

    let mut expected = Vec::with_capacity(compact_l4mux_data_cap + 2);
    expected.push((0x04, 2000));
    for seq in 0..compact_l4mux_data_cap as u32 {
        expected.push((L4MUX_MSG_TYPE_DATA, seq));
    }
    expected.push((0x05, 1000));

    assert_eq!(
        dequeued, expected,
        "WindowUpdate (0x04) must preempt ahead of Data, and Fin (0x05) must dequeue strictly after all Data frames of stream_id=42"
    );
    assert_eq!(sender.queued_items_count(), 0);
    assert_eq!(sender.network_slots_used_count(), 0);
}

#[tokio::test]
async fn datagram_bypass_sink_delivers_udp_and_ping_while_primary_sink_is_stalled() {
    use std::sync::atomic::AtomicBool;
    use std::task::Waker;

    struct GatedPrimarySink {
        gate: Arc<AtomicBool>,
        waker: Arc<Mutex<Option<Waker>>>,
        sent: Arc<Mutex<Vec<RecordedKind>>>,
    }

    impl Sink<ZCPacket> for GatedPrimarySink {
        type Error = TunnelError;

        fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            if self.gate.load(Ordering::Acquire) {
                Poll::Ready(Ok(()))
            } else {
                *self.waker.lock() = Some(cx.waker().clone());
                Poll::Pending
            }
        }

        fn start_send(self: Pin<&mut Self>, item: ZCPacket) -> Result<(), Self::Error> {
            self.sent.lock().push(classify_recorded_packet(&item));
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    struct RecordingBypassSink {
        sent: Arc<Mutex<Vec<RecordedKind>>>,
    }

    impl Sink<ZCPacket> for RecordingBypassSink {
        type Error = TunnelError;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: ZCPacket) -> Result<(), Self::Error> {
            self.sent.lock().push(classify_recorded_packet(&item));
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    let gate = Arc::new(AtomicBool::new(false));
    let waker = Arc::new(Mutex::new(None::<Waker>));
    let primary_sent = Arc::new(Mutex::new(Vec::new()));
    let bypass_sent = Arc::new(Mutex::new(Vec::new()));

    let wrapper = TunnelWrapper::new(
        futures::stream::pending::<Result<ZCPacket, TunnelError>>(),
        GatedPrimarySink {
            gate: gate.clone(),
            waker: waker.clone(),
            sent: primary_sent.clone(),
        },
        None,
    )
    .with_bypass_sink(crate::tunnel::DatagramBypassSink {
        sink: Box::pin(RecordingBypassSink {
            sent: bypass_sent.clone(),
        }),
        can_bypass: Arc::new(|pkt| {
            if let Some(hdr) = pkt.peer_manager_header() {
                if hdr.packet_type == PacketType::L4MuxTcp as u8 {
                    return false;
                }
                if hdr.packet_type == PacketType::Data as u8 && pkt.payload()[9] == 6 {
                    return false;
                }
                return hdr.packet_type == PacketType::Ping as u8 || pkt.is_lossy();
            }
            false
        }),
    });

    let tunnel = MpscTunnel::new_peer_conn(wrapper, Duration::from_secs(5), false, None);
    let tx = tunnel.get_sink();

    // 1. Enqueue TCP + L4MuxTcp while primary sink is stalled (Poll::Pending).
    for seq in 0..8u32 {
        tx.send(make_ipv4_tcp_packet(
            [192, 0, 2, 1],
            [192, 0, 2, 2],
            40000,
            5201,
            seq,
            1200,
        ))
        .await
        .unwrap();
    }
    for seq in 0..4u32 {
        tx.send(make_l4_mux_tcp_data_packet(7, seq, 256))
            .await
            .unwrap();
    }

    // Let MpscTunnel enter the stalled bypass wait loop with only non-bypass packets queued.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(primary_sent.lock().is_empty());
    assert!(bypass_sent.lock().is_empty());

    // 2. Now enqueue UDP Data and Ping while primary sink stays stalled: both must bypass immediately.
    for seq in 0..3u32 {
        tx.send(make_ipv4_udp_packet(
            [192, 0, 2, 1],
            [192, 0, 2, 2],
            50000,
            9999,
            seq,
            128,
        ))
        .await
        .unwrap();
    }
    tx.send(make_ping_packet(77)).await.unwrap();

    tokio::time::timeout(Duration::from_secs(1), async {
        while bypass_sent.lock().len() < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("UDP and Ping packets must traverse DatagramBypassSink while primary sink is stalled");

    {
        let recorded = bypass_sent.lock();
        assert_eq!(recorded[0], RecordedKind::Ping(77));
        assert_eq!(recorded[1], RecordedKind::UdpDns(0));
        assert_eq!(recorded[2], RecordedKind::UdpDns(1));
        assert_eq!(recorded[3], RecordedKind::UdpDns(2));
    }
    assert!(
        primary_sent.lock().is_empty(),
        "primary sink must still be stalled during bypass"
    );

    // 3. Unblock primary sink and verify all 12 TCP / L4MuxTcp packets arrive intact without loss.
    gate.store(true, Ordering::Release);
    if let Some(w) = waker.lock().take() {
        w.wake();
    }

    tokio::time::timeout(Duration::from_secs(1), async {
        while primary_sent.lock().len() < 12 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("stalled TCP and L4MuxTcp packets must drain once primary sink unblocks");

    let tcp_seqs: Vec<u32> = primary_sent
        .lock()
        .iter()
        .filter_map(|k| match k {
            RecordedKind::TcpBulk(seq) => Some(*seq),
            _ => None,
        })
        .collect();
    let mux_seqs: Vec<u32> = primary_sent
        .lock()
        .iter()
        .filter_map(|k| match k {
            RecordedKind::L4MuxTcp(seq) => Some(*seq),
            _ => None,
        })
        .collect();
    assert_eq!(tcp_seqs, (0..8).collect::<Vec<_>>());
    assert_eq!(mux_seqs, (0..4).collect::<Vec<_>>());

    drop(tunnel);
}

#[tokio::test]
async fn datagram_bypass_sink_preserves_multiple_non_bypassable_heartbeats_under_backpressure() {
    use std::sync::atomic::AtomicBool;
    use std::task::Waker;

    struct GatedPrimarySink {
        gate: Arc<AtomicBool>,
        waker: Arc<Mutex<Option<Waker>>>,
        sent: Arc<Mutex<Vec<RecordedKind>>>,
    }

    impl Sink<ZCPacket> for GatedPrimarySink {
        type Error = TunnelError;

        fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            if self.gate.load(Ordering::Acquire) {
                Poll::Ready(Ok(()))
            } else {
                *self.waker.lock() = Some(cx.waker().clone());
                Poll::Pending
            }
        }

        fn start_send(self: Pin<&mut Self>, item: ZCPacket) -> Result<(), Self::Error> {
            self.sent.lock().push(classify_recorded_packet(&item));
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    struct RecordingBypassSink {
        sent: Arc<Mutex<Vec<RecordedKind>>>,
    }

    impl Sink<ZCPacket> for RecordingBypassSink {
        type Error = TunnelError;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: ZCPacket) -> Result<(), Self::Error> {
            self.sent.lock().push(classify_recorded_packet(&item));
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    let gate = Arc::new(AtomicBool::new(false));
    let waker = Arc::new(Mutex::new(None::<Waker>));
    let primary_sent = Arc::new(Mutex::new(Vec::new()));
    let bypass_sent = Arc::new(Mutex::new(Vec::new()));

    let wrapper = TunnelWrapper::new(
        futures::stream::pending::<Result<ZCPacket, TunnelError>>(),
        GatedPrimarySink {
            gate: gate.clone(),
            waker: waker.clone(),
            sent: primary_sent.clone(),
        },
        None,
    )
    .with_bypass_sink(crate::tunnel::DatagramBypassSink {
        sink: Box::pin(RecordingBypassSink {
            sent: bypass_sent.clone(),
        }),
        can_bypass: Arc::new(|pkt| {
            if let Some(hdr) = pkt.peer_manager_header() {
                return hdr.packet_type == PacketType::Data as u8
                    && pkt.payload().get(9).copied() == Some(17);
            }
            false
        }),
    });

    let tunnel = MpscTunnel::new_peer_conn(wrapper, Duration::from_secs(5), false, None);
    let tx = tunnel.get_sink();

    for seq in 0..4u32 {
        tx.send(make_ipv4_tcp_packet(
            [192, 0, 2, 1],
            [192, 0, 2, 2],
            40000,
            5201,
            seq,
            1200,
        ))
        .await
        .unwrap();
    }

    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(primary_sent.lock().is_empty());
    assert!(bypass_sent.lock().is_empty());

    for seq in [10u32, 11, 12] {
        tx.send(make_ping_packet(seq)).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(20)).await;

    tx.send(make_ipv4_udp_packet(
        [192, 0, 2, 1],
        [192, 0, 2, 2],
        50000,
        9999,
        42,
        128,
    ))
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(1), async {
        while bypass_sent.lock().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect(
        "UDP Data packet must bypass immediately while non-bypassable Ping heartbeats stay queued",
    );

    assert_eq!(*bypass_sent.lock(), vec![RecordedKind::UdpDns(42)]);
    assert!(
        primary_sent.lock().is_empty(),
        "primary sink must still be stalled during bypass"
    );

    gate.store(true, Ordering::Release);
    if let Some(w) = waker.lock().take() {
        w.wake();
    }

    tokio::time::timeout(Duration::from_secs(1), async {
        while primary_sent.lock().len() < 7 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect(
        "all TCP bulk and non-bypassable Ping heartbeats must drain once primary sink unblocks",
    );

    let recorded = primary_sent.lock().clone();
    let ping_seqs: Vec<u32> = recorded
        .iter()
        .filter_map(|k| match k {
            RecordedKind::Ping(seq) => Some(*seq),
            _ => None,
        })
        .collect();
    let tcp_seqs: Vec<u32> = recorded
        .iter()
        .filter_map(|k| match k {
            RecordedKind::TcpBulk(seq) => Some(*seq),
            _ => None,
        })
        .collect();
    assert_eq!(ping_seqs, vec![10, 11, 12]);
    assert_eq!(tcp_seqs, vec![0, 1, 2, 3]);
    assert_eq!(*bypass_sent.lock(), vec![RecordedKind::UdpDns(42)]);

    drop(tunnel);
}
