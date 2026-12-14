use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use futures::{SinkExt, Stream, StreamExt};
use tokio::task::JoinHandle;

use crate::{
    config::MemoryTier,
    foundation::time::{Duration, Instant, sleep_until, timeout},
    packet::ZCPacket,
    tunnel::{
        StreamItem, Tunnel, TunnelError, ZCPacketSink, ZCPacketStream,
        filter::TunnelFilter,
        mpsc::{MpscTunnelConfig, MpscTunnelReceiver, MpscTunnelSender},
    },
};

use super::{PeerConnFec, send::Tx, wire};

pub(crate) struct PeerConnFecIo {
    sender: Option<MpscTunnelSender>,
    stream: Option<Pin<Box<dyn ZCPacketStream>>>,
    task: JoinHandle<()>,
    fec: Arc<PeerConnFec>,
    _tunnel: Box<dyn Tunnel>,
}

struct CloseOnDrop(Arc<PeerConnFec>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl PeerConnFecIo {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(
        tunnel: Box<dyn Tunnel>,
        filter: impl TunnelFilter + 'static,
        fec: Arc<PeerConnFec>,
    ) -> Self {
        Self::new_with_options(
            tunnel,
            filter,
            fec,
            MpscTunnelConfig::for_tier(MemoryTier::default()),
        )
    }

    pub(crate) fn new_with_options(
        tunnel: Box<dyn Tunnel>,
        filter: impl TunnelFilter + 'static,
        fec: Arc<PeerConnFec>,
        mpsc_config: MpscTunnelConfig,
    ) -> Self {
        let (stream, sink) = tunnel.split();
        let (sender, receiver) = MpscTunnelReceiver::channel_with_config(true, mpsc_config);
        let filter = Arc::new(filter);
        let task = tokio::spawn(writer(receiver, sink, filter.clone(), fec.clone()));
        Self {
            sender: Some(sender),
            stream: Some(Box::pin(ReceiveStream {
                stream,
                filter,
                fec: fec.clone(),
            })),
            task,
            fec,
            _tunnel: tunnel,
        }
    }

    pub(crate) fn get_stream(&mut self) -> Pin<Box<dyn ZCPacketStream>> {
        self.stream.take().unwrap()
    }

    pub(crate) fn get_sink(&self) -> MpscTunnelSender {
        self.sender.as_ref().unwrap().clone()
    }

    pub(crate) fn close(&mut self) {
        self.sender.take();
        self.fec.close();
        self.task.abort();
    }
}

impl Drop for PeerConnFecIo {
    fn drop(&mut self) {
        self.close();
    }
}

async fn deadline(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(at).await,
        None => std::future::pending().await,
    }
}

const TX_BATCH_MAX_PACKETS: usize = 32;
const TX_BATCH_MAX_BYTES: usize = 64 * 1024;

async fn write_batch(
    sink: &mut Pin<Box<dyn ZCPacketSink>>,
    frames: Vec<ZCPacket>,
    fec: &PeerConnFec,
    tx: &mut Tx,
) -> Result<(), TunnelError> {
    // Preserve one feed+flush future across cache-maintenance wakeups.
    // Retrying a partially accepted Sink::feed would duplicate packets.
    let send = timeout(Duration::from_secs(7), async {
        for frame in frames {
            sink.feed(frame).await?;
        }
        sink.flush().await
    });
    tokio::pin!(send);
    loop {
        tokio::select! {
            result = &mut send => return result?,
            _ = deadline(fec.deadline().into_iter().chain(tx.expiry_deadline()).min()) => {
                let now = Instant::now();
                fec.expire(now);
                tx.expire(now);
            },
            _ = fec.writer_wake.notified() => {
                if fec.closed() { return Err(TunnelError::Shutdown); }
            }
        }
    }
}

async fn writer<F: TunnelFilter + 'static>(
    mut receiver: MpscTunnelReceiver,
    mut sink: Pin<Box<dyn ZCPacketSink>>,
    filter: Arc<F>,
    fec: Arc<PeerConnFec>,
) {
    let _close = CloseOnDrop(fec.clone());
    let mut tx = Tx::new(super::MAX_SYMBOL_SIZE);
    let result: Result<(), TunnelError> = async {
        loop {
            if fec.closed() {
                return Ok(());
            }
            let now = Instant::now();
            fec.expire(now);
            tx.expire(now);

            let mut frames: Vec<ZCPacket> = Vec::new();
            let mut repair_bytes_list: Vec<u64> = Vec::new();
            let mut batch_bytes = 0usize;

            if fec.active() && tx.repairs_due(now) {
                for repair in tx.take_repairs(now) {
                    let bytes = repair.tunnel_payload().len() as u64;
                    batch_bytes += bytes as usize;
                    repair_bytes_list.push(bytes);
                    frames.push(repair);
                }
            }

            let mut receiver_closed = false;
            let mut first_packet = None;
            if frames.is_empty() {
                let next_deadline = tx.deadline().into_iter().chain(fec.deadline()).min();
                let packet = tokio::select! {
                    _ = deadline(next_deadline) => None,
                    _ = fec.writer_wake.notified() => None,
                    packet = receiver.recv() => match packet {
                        Some(packet) => Some(packet),
                        None => return Ok(()),
                    },
                };
                if packet.is_none() {
                    continue;
                }
                first_packet = packet;
            }

            let max_fec_sources = tx.max_batch_sources();
            let mut fec_pending: Vec<(u64, ZCPacket, u64)> = Vec::new();

            let push_packet = |packet: ZCPacket,
                               frames: &mut Vec<ZCPacket>,
                               fec_pending: &mut Vec<(u64, ZCPacket, u64)>,
                               batch_bytes: &mut usize| {
                let Some(packet) = filter.before_send(packet) else {
                    return;
                };
                if fec.should_encode(&packet) {
                    let id = tx.next_source() + fec_pending.len() as u64;
                    if let Some(frame) = tx.prepare_with_id(id, &packet) {
                        let bytes = frame.tunnel_payload().len() as u64;
                        *batch_bytes += bytes as usize;
                        fec_pending.push((id, packet, bytes));
                        frames.push(frame);
                        return;
                    }
                }
                *batch_bytes += packet.tunnel_payload().len();
                frames.push(packet);
            };

            if let Some(packet) = first_packet {
                push_packet(packet, &mut frames, &mut fec_pending, &mut batch_bytes);
            }

            while frames.len() < TX_BATCH_MAX_PACKETS
                && batch_bytes < TX_BATCH_MAX_BYTES
                && (max_fec_sources == 0 || fec_pending.len() < max_fec_sources)
            {
                let recv_fut = receiver.recv();
                tokio::pin!(recv_fut);
                match futures::poll!(recv_fut) {
                    Poll::Ready(Some(packet)) => {
                        push_packet(packet, &mut frames, &mut fec_pending, &mut batch_bytes);
                    }
                    Poll::Ready(None) => {
                        receiver_closed = true;
                        break;
                    }
                    Poll::Pending => break,
                }
            }

            if !frames.is_empty() {
                write_batch(&mut sink, frames, &fec, &mut tx).await?;
                if !repair_bytes_list.is_empty() {
                    let total_bytes: u64 = repair_bytes_list.iter().sum();
                    let count = repair_bytes_list.len() as u64;
                    let mut state = fec.state.lock();
                    state.stats.tx_repairs += count;
                    state.stats.tx_repair_bytes += total_bytes;
                    if let Some(metrics) = &state.metrics {
                        metrics.tx_repairs.add(count);
                        metrics.tx_repair_bytes.add(total_bytes);
                    }
                }
                if !fec_pending.is_empty() {
                    let committed_at = Instant::now();
                    let count = fec_pending.len() as u64;
                    let mut total_bytes = 0u64;
                    for (id, packet, bytes) in fec_pending {
                        tx.accepted(id, packet.tunnel_payload(), committed_at);
                        total_bytes += bytes;
                    }
                    let mut state = fec.state.lock();
                    state.stats.tx_sources += count;
                    state.stats.tx_source_bytes += total_bytes;
                    if let Some(metrics) = &state.metrics {
                        metrics.tx_sources.add(count);
                        metrics.tx_source_bytes.add(total_bytes);
                    }
                }
            }

            if receiver_closed {
                return Ok(());
            }
        }
    }
    .await;
    if let Err(error) = result {
        tracing::debug!(?error, "UDP FEC writer stopped");
    }
    receiver.close();
    drop(receiver);
    fec.close();
    let _ = timeout(Duration::from_secs(5), sink.close()).await;
}

struct ReceiveStream<F> {
    stream: Pin<Box<dyn ZCPacketStream>>,
    filter: Arc<F>,
    fec: Arc<PeerConnFec>,
}

impl<F: TunnelFilter + 'static> Stream for ReceiveStream<F> {
    type Item = StreamItem;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        this.fec.reader_wake.register(cx.waker());
        for _ in 0..64 {
            if this.fec.closed() {
                return Poll::Ready(None);
            }
            if let Some(packet) = this.fec.take_received(Instant::now()) {
                if let Some(result) = this.filter.after_received(Ok(packet)) {
                    return Poll::Ready(Some(result));
                }
                continue;
            }
            match this.stream.poll_next_unpin(cx) {
                Poll::Ready(Some(Ok(packet))) => {
                    // Classify before any peer filter, even while handshaking.
                    // A framed datagram may overtake the last plain handshake;
                    // changing the parser with activation would misread it.
                    let packet = if wire::classify(&packet) == wire::FrameKind::Plain {
                        Some(packet)
                    } else {
                        this.fec.receive(packet, Instant::now())
                    };
                    if let Some(packet) = packet
                        && let Some(result) = this.filter.after_received(Ok(packet))
                    {
                        return Poll::Ready(Some(result));
                    }
                }
                Poll::Ready(Some(Err(error))) => {
                    if let Some(result) = this.filter.after_received(Err(error)) {
                        return Poll::Ready(Some(result));
                    }
                }
                Poll::Ready(None) => {
                    this.fec.close();
                    return Poll::Ready(None);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl<F> Drop for ReceiveStream<F> {
    fn drop(&mut self) {
        self.fec.close();
    }
}
