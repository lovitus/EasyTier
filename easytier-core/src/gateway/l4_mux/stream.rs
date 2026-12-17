use std::{
    collections::VecDeque,
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
};

use bytes::{Buf, Bytes, BytesMut};
use parking_lot::Mutex;
use quanta::Instant;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{Notify, mpsc, oneshot},
};
use tokio_util::{sync::PollSender, task::AbortOnDropHandle};

use crate::{
    config::PeerId,
    foundation::time::{self, Duration},
    packet::{PacketType, ZCPacket, ZCPacketType},
    peers::conn::peer_conn::PeerConnId,
};

use super::codec::{
    L4_MUX_FLAG_FROM_RESPONDER, L4_MUX_HEADER_LEN, L4_MUX_MAX_DATA_CHUNK, L4_MUX_MAX_RX_DATA_CHUNK,
    L4_MUX_VERSION, L4MuxData, L4MuxErrorCode, L4MuxFin, L4MuxHeader, L4MuxMsgType, L4MuxRst,
    L4MuxTcpFrame, L4MuxWindowUpdate,
};

pub const L4_MUX_INITIAL_RX_WINDOW: u32 = 4 * 1024 * 1024;
pub const L4_MUX_WINDOW_UPDATE_THRESHOLD: u32 = 1024 * 1024;
pub const L4_MUX_WRITE_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
pub const L4_MUX_HALF_CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);
const STREAM_TX_CHANNEL_CAPACITY: usize = 32;
const TUN_STREAM_TX_CHANNEL_CAPACITY: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct L4MuxStreamConfig {
    pub initial_rx_window: u32,
    pub window_update_threshold: u32,
    pub tx_channel_capacity: usize,
    pub half_close_idle_timeout: Duration,
}

impl L4MuxStreamConfig {
    pub(crate) fn for_tun() -> Self {
        Self {
            tx_channel_capacity: TUN_STREAM_TX_CHANNEL_CAPACITY,
            half_close_idle_timeout: L4_MUX_WRITE_IDLE_TIMEOUT,
            ..Self::default()
        }
    }
}

impl Default for L4MuxStreamConfig {
    fn default() -> Self {
        Self {
            initial_rx_window: L4_MUX_INITIAL_RX_WINDOW,
            window_update_threshold: L4_MUX_WINDOW_UPDATE_THRESHOLD,
            tx_channel_capacity: STREAM_TX_CHANNEL_CAPACITY,
            half_close_idle_timeout: L4_MUX_HALF_CLOSE_DRAIN_TIMEOUT,
        }
    }
}

#[async_trait::async_trait]
pub(crate) trait L4MuxTransport: Send + Sync + 'static {
    async fn send_l4_mux_packet(
        &self,
        dst_peer_id: PeerId,
        is_exit_node: bool,
        reliable: bool,
        packet: ZCPacket,
    ) -> anyhow::Result<()>;

    fn try_send_l4_mux_packet(
        &self,
        dst_peer_id: PeerId,
        is_exit_node: bool,
        packet: ZCPacket,
    ) -> anyhow::Result<()>;

    async fn send_l4_mux_packet_pinned(
        &self,
        dst_peer_id: PeerId,
        pinned_conn_id: Option<PeerConnId>,
        is_exit_node: bool,
        reliable: bool,
        packet: ZCPacket,
    ) -> anyhow::Result<()> {
        let _ = pinned_conn_id;
        self.send_l4_mux_packet(dst_peer_id, is_exit_node, reliable, packet)
            .await
    }

    fn try_send_l4_mux_packet_pinned(
        &self,
        dst_peer_id: PeerId,
        pinned_conn_id: Option<PeerConnId>,
        is_exit_node: bool,
        packet: ZCPacket,
    ) -> anyhow::Result<()> {
        let _ = pinned_conn_id;
        self.try_send_l4_mux_packet(dst_peer_id, is_exit_node, packet)
    }
}

pub(crate) trait L4MuxStreamLifecycleSink: Send + Sync + 'static {
    fn on_stream_closed(&self, id: L4MuxStreamIdentity, was_reset: bool);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct L4MuxStreamIdentity {
    pub remote_peer_id: PeerId,
    pub initiator_epoch: u32,
    pub stream_id: u32,
    pub is_initiator: bool,
    pub is_exit_node: bool,
    pub shard_key: u32,
    pub pinned_conn_id: Option<PeerConnId>,
}

struct RxState {
    queue: VecDeque<Bytes>,
    rx_credit_remaining: u32,
    unacked_consumed: u32,
    pending_window_update: u32,
    remote_fin: bool,
    rst_error: Option<L4MuxErrorCode>,
    closed_locally: bool,
    last_rx_activity: Instant,
    waker: Option<Waker>,
}

struct TxState {
    tx_credit: u32,
    tx_closed: bool,
    rst_error: Option<L4MuxErrorCode>,
    waker: Option<Waker>,
}

enum TxCommand {
    Data(ZCPacket),
    Fin(Option<oneshot::Sender<anyhow::Result<()>>>),
    Flush(oneshot::Sender<()>),
}

pub(crate) struct L4MuxStreamHandle {
    pub(crate) inner: Arc<L4MuxStreamInner>,
}

pub(crate) struct L4MuxStreamInner {
    id: L4MuxStreamIdentity,
    transport: Arc<dyn L4MuxTransport>,
    lifecycle_sink: Arc<dyn L4MuxStreamLifecycleSink>,
    window_update_threshold: u32,
    half_close_idle_timeout: Duration,
    rx: Mutex<RxState>,
    tx: Mutex<TxState>,
    ctrl_notify: Notify,
    rst_notify: Notify,
    lifecycle_closed_notify: Notify,
    lifecycle_notified: AtomicBool,
    rst_emitted: AtomicBool,
    drain_timer: Mutex<Option<AbortOnDropHandle<()>>>,
}

impl L4MuxStreamInner {
    pub(crate) fn id(&self) -> L4MuxStreamIdentity {
        self.id
    }

    fn notify_closed_once(&self, was_reset: bool) {
        if !self.lifecycle_notified.swap(true, Ordering::AcqRel) {
            self.drain_timer.lock().take();
            self.lifecycle_sink.on_stream_closed(self.id, was_reset);
            self.lifecycle_closed_notify.notify_waiters();
        }
    }

    pub(crate) async fn wait_lifecycle_closed(&self) {
        loop {
            let notified = self.lifecycle_closed_notify.notified();
            if self.lifecycle_notified.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    fn emit_rst_nonblocking_once(&self, error_code: L4MuxErrorCode) {
        if self.rst_emitted.swap(true, Ordering::AcqRel) {
            return;
        }
        let frame = L4MuxTcpFrame::Rst(L4MuxRst {
            stream_id: self.id.stream_id,
            from_responder: !self.id.is_initiator,
            error_code,
        });
        if let Ok(mut pkt) = frame.encode_to_zc_packet() {
            pkt.set_l4_mux_shard_key(Some(self.id.shard_key));
            if self
                .transport
                .try_send_l4_mux_packet_pinned(
                    self.id.remote_peer_id,
                    self.id.pinned_conn_id,
                    self.id.is_exit_node,
                    pkt.clone(),
                )
                .is_err()
                && tokio::runtime::Handle::try_current().is_ok()
            {
                let transport = self.transport.clone();
                let remote_peer_id = self.id.remote_peer_id;
                let pinned_conn_id = self.id.pinned_conn_id;
                let is_exit_node = self.id.is_exit_node;
                tokio::spawn(async move {
                    let _ = time::timeout(
                        Duration::from_secs(5),
                        transport.send_l4_mux_packet_pinned(
                            remote_peer_id,
                            pinned_conn_id,
                            is_exit_node,
                            true,
                            pkt,
                        ),
                    )
                    .await;
                });
            }
        }
    }

    fn take_pending_window_update(&self) -> u32 {
        let mut rx = self.rx.lock();
        if rx.pending_window_update > 0
            && !rx.remote_fin
            && rx.rst_error.is_none()
            && !rx.closed_locally
        {
            let delta = rx.pending_window_update;
            rx.pending_window_update = 0;
            rx.rx_credit_remaining = rx.rx_credit_remaining.saturating_add(delta);
            delta
        } else {
            0
        }
    }

    fn take_window_delta_for_piggyback(&self) -> u32 {
        let mut rx = self.rx.lock();
        let total = rx.unacked_consumed.saturating_add(rx.pending_window_update);
        if total > 0 && !rx.remote_fin && rx.rst_error.is_none() && !rx.closed_locally {
            rx.unacked_consumed = 0;
            rx.pending_window_update = 0;
            rx.rx_credit_remaining = rx.rx_credit_remaining.saturating_add(total);
            total
        } else {
            0
        }
    }

    fn mark_rst_locally(&self, error_code: L4MuxErrorCode) {
        {
            let mut rx = self.rx.lock();
            if rx.rst_error.is_none() {
                rx.rst_error = Some(error_code);
            }
            rx.queue.clear();
            if let Some(waker) = rx.waker.take() {
                waker.wake();
            }
        }
        {
            let mut tx = self.tx.lock();
            if tx.rst_error.is_none() {
                tx.rst_error = Some(error_code);
            }
            if let Some(waker) = tx.waker.take() {
                waker.wake();
            }
        }
        self.rst_notify.notify_waiters();
    }

    pub(crate) async fn wait_reset(&self) {
        loop {
            let notified = self.rst_notify.notified();
            if self.rx.lock().rst_error.is_some() || self.tx.lock().rst_error.is_some() {
                return;
            }
            notified.await;
        }
    }

    pub(crate) fn is_reset_or_closed(&self) -> bool {
        let rx = self.rx.lock();
        if rx.rst_error.is_some() || rx.closed_locally {
            return true;
        }
        drop(rx);
        let tx = self.tx.lock();
        tx.rst_error.is_some() || tx.tx_closed
    }

    pub(crate) fn abort_with_rst(&self, error_code: L4MuxErrorCode) {
        self.mark_rst_locally(error_code);
        self.emit_rst_nonblocking_once(error_code);
        self.notify_closed_once(true);
    }

    pub(crate) fn abort_from_peer_disconnect(&self) {
        // Peer is already disconnected; never transmit Rst packets.
        self.rst_emitted.store(true, Ordering::Release);
        self.mark_rst_locally(L4MuxErrorCode::NormalAbort);
        self.notify_closed_once(true);
    }

    pub(crate) fn grant_tx_credit(&self, delta: u32) {
        if delta == 0 {
            return;
        }
        let mut tx = self.tx.lock();
        tx.tx_credit = tx.tx_credit.saturating_add(delta);
        if let Some(waker) = tx.waker.take() {
            waker.wake();
        }
    }

    pub(crate) fn handle_data(&self, data: L4MuxData) {
        if data.payload.len() > L4_MUX_MAX_RX_DATA_CHUNK {
            self.abort_with_rst(L4MuxErrorCode::WindowViolation);
            return;
        }
        if data.window_delta > 0 {
            self.grant_tx_credit(data.window_delta);
        }
        let payload_len = data.payload.len() as u32;
        let mut violation = false;
        {
            let mut rx = self.rx.lock();
            if rx.closed_locally || rx.rst_error.is_some() {
                return;
            }
            if rx.remote_fin || payload_len > rx.rx_credit_remaining {
                violation = true;
            } else {
                rx.rx_credit_remaining -= payload_len;
                if !data.payload.is_empty() {
                    rx.last_rx_activity = Instant::now();
                    rx.queue.push_back(data.payload);
                    if let Some(waker) = rx.waker.take() {
                        waker.wake();
                    }
                }
            }
        }
        if violation {
            self.abort_with_rst(L4MuxErrorCode::WindowViolation);
        }
    }

    pub(crate) fn handle_window_update(&self, delta: u32) {
        self.grant_tx_credit(delta);
    }

    pub(crate) fn handle_fin(&self) {
        {
            let mut rx = self.rx.lock();
            if rx.rst_error.is_some() || rx.closed_locally {
                return;
            }
            rx.remote_fin = true;
            if let Some(waker) = rx.waker.take() {
                waker.wake();
            }
        }
        if self.tx.lock().tx_closed {
            self.notify_closed_once(false);
        }
    }

    pub(crate) fn handle_rst(&self, error_code: L4MuxErrorCode) {
        // Hard Rst-storm rule: never emit Rst in response to incoming Rst.
        self.rst_emitted.store(true, Ordering::Release);
        self.mark_rst_locally(error_code);
        self.notify_closed_once(true);
    }

    fn on_local_fin_sent(self: &Arc<Self>) {
        {
            let mut tx = self.tx.lock();
            tx.tx_closed = true;
            if let Some(waker) = tx.waker.take() {
                waker.wake();
            }
        }
        let remote_fin = self.rx.lock().remote_fin;
        if remote_fin {
            self.notify_closed_once(false);
            return;
        }
        // Keep RX open while the remote peer continues sending data, resetting only after
        // `half_close_idle_timeout` of complete RX inactivity so half-closed downloads
        // (e.g. client `shutdown(Write)` followed by a >15s response) complete cleanly.
        let mut timer = self.drain_timer.lock();
        if timer.is_none() && !self.lifecycle_notified.load(Ordering::Acquire) {
            let idle_timeout = self.half_close_idle_timeout;
            {
                let mut rx = self.rx.lock();
                rx.last_rx_activity = Instant::now();
            }
            let weak = Arc::downgrade(self);
            let handle = tokio::spawn(async move {
                loop {
                    let sleep_for = {
                        let Some(inner) = weak.upgrade() else {
                            return;
                        };
                        let rx = inner.rx.lock();
                        if rx.remote_fin || rx.rst_error.is_some() || rx.closed_locally {
                            drop(rx);
                            inner.notify_closed_once(false);
                            return;
                        }
                        let elapsed = Instant::now().saturating_duration_since(rx.last_rx_activity);
                        if elapsed >= idle_timeout {
                            drop(rx);
                            inner.on_half_close_drain_timeout();
                            return;
                        }
                        idle_timeout.saturating_sub(elapsed)
                    };
                    time::sleep(sleep_for).await;
                }
            });
            *timer = Some(AbortOnDropHandle::new(handle));
        }
    }

    fn on_half_close_drain_timeout(&self) {
        let already_done = {
            let rx = self.rx.lock();
            rx.remote_fin || rx.rst_error.is_some() || rx.closed_locally
        };
        if !already_done {
            self.abort_with_rst(L4MuxErrorCode::Timeout);
        } else {
            self.notify_closed_once(false);
        }
    }

    fn on_stream_dropped(&self) {
        let (remote_fin, rx_rst) = {
            let mut rx = self.rx.lock();
            rx.closed_locally = true;
            let remote_fin = rx.remote_fin;
            let rx_rst = rx.rst_error.is_some();
            rx.queue.clear();
            if let Some(waker) = rx.waker.take() {
                waker.wake();
            }
            (remote_fin, rx_rst)
        };
        let (tx_closed, tx_rst) = {
            let tx = self.tx.lock();
            (tx.tx_closed, tx.rst_error.is_some())
        };
        let cleanly_closed = (tx_closed && remote_fin) || rx_rst || tx_rst;
        if cleanly_closed {
            self.notify_closed_once(false);
        } else {
            self.abort_with_rst(L4MuxErrorCode::NormalAbort);
        }
    }
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

enum WritePollState {
    Idle,
    WaitingCredit { sleep: BoxFuture<()> },
    Flushing(BoxFuture<Result<(), oneshot::error::RecvError>>),
    ShuttingDown(BoxFuture<anyhow::Result<()>>),
}

pub struct L4MuxStream {
    inner: Arc<L4MuxStreamInner>,
    tx_sender: PollSender<TxCommand>,
    tx_chan: Option<mpsc::Sender<TxCommand>>,
    _writer_task: AbortOnDropHandle<()>,
    write_state: std::sync::Mutex<WritePollState>,
    abort_on_drop: Option<Arc<AtomicBool>>,
    _slot_guard: Option<Box<dyn Send + Sync>>,
}

impl L4MuxStream {
    #[allow(dead_code)]
    pub(crate) fn new(
        id: L4MuxStreamIdentity,
        initial_tx_credit: u32,
        transport: Arc<dyn L4MuxTransport>,
        lifecycle_sink: Arc<dyn L4MuxStreamLifecycleSink>,
    ) -> (Self, L4MuxStreamHandle) {
        Self::new_with_config(
            id,
            initial_tx_credit,
            transport,
            lifecycle_sink,
            L4MuxStreamConfig::default(),
        )
    }

    pub(crate) fn new_with_config(
        id: L4MuxStreamIdentity,
        initial_tx_credit: u32,
        transport: Arc<dyn L4MuxTransport>,
        lifecycle_sink: Arc<dyn L4MuxStreamLifecycleSink>,
        config: L4MuxStreamConfig,
    ) -> (Self, L4MuxStreamHandle) {
        let inner = Arc::new(L4MuxStreamInner {
            id,
            transport,
            lifecycle_sink,
            window_update_threshold: config.window_update_threshold,
            half_close_idle_timeout: config.half_close_idle_timeout,
            rx: Mutex::new(RxState {
                queue: VecDeque::new(),
                rx_credit_remaining: config.initial_rx_window,
                unacked_consumed: 0,
                pending_window_update: 0,
                remote_fin: false,
                rst_error: None,
                closed_locally: false,
                last_rx_activity: Instant::now(),
                waker: None,
            }),
            tx: Mutex::new(TxState {
                tx_credit: initial_tx_credit,
                tx_closed: false,
                rst_error: None,
                waker: None,
            }),
            ctrl_notify: Notify::new(),
            rst_notify: Notify::new(),
            lifecycle_closed_notify: Notify::new(),
            lifecycle_notified: AtomicBool::new(false),
            rst_emitted: AtomicBool::new(false),
            drain_timer: Mutex::new(None),
        });

        let (tx_chan, tx_rx) = mpsc::channel(config.tx_channel_capacity.max(1));
        let tx_sender = PollSender::new(tx_chan.clone());
        let writer_inner = inner.clone();
        let writer_task = AbortOnDropHandle::new(tokio::spawn(async move {
            run_stream_writer(writer_inner, tx_rx).await;
        }));

        let handle = L4MuxStreamHandle {
            inner: inner.clone(),
        };
        let stream = Self {
            inner,
            tx_sender,
            tx_chan: Some(tx_chan),
            _writer_task: writer_task,
            write_state: std::sync::Mutex::new(WritePollState::Idle),
            abort_on_drop: None,
            _slot_guard: None,
        };
        (stream, handle)
    }

    pub(crate) fn with_abort_on_drop(mut self, abort_on_drop: Arc<AtomicBool>) -> Self {
        self.abort_on_drop = Some(abort_on_drop);
        self
    }

    pub(crate) fn with_slot_guard(mut self, guard: Box<dyn Send + Sync>) -> Self {
        self._slot_guard = Some(guard);
        self
    }

    pub(crate) fn reset_waiter(&self) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        let inner = self.inner.clone();
        Box::pin(async move {
            inner.wait_reset().await;
        })
    }

    pub(crate) fn lifecycle_closed_waiter(
        &self,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        let inner = self.inner.clone();
        Box::pin(async move {
            inner.wait_lifecycle_closed().await;
        })
    }

    #[allow(dead_code)]
    pub fn stream_id(&self) -> u32 {
        self.inner.id.stream_id
    }

    #[allow(dead_code)]
    pub fn remote_peer_id(&self) -> PeerId {
        self.inner.id.remote_peer_id
    }

    #[allow(dead_code)]
    pub fn tx_credit(&self) -> u32 {
        self.inner.tx.lock().tx_credit
    }
}

impl Drop for L4MuxStream {
    fn drop(&mut self) {
        self.tx_sender.abort_send();
        self.tx_sender.close();
        self.tx_chan.take();
        if self
            .abort_on_drop
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            self.inner.abort_with_rst(L4MuxErrorCode::NormalAbort);
        }
        self.inner.on_stream_dropped();
    }
}

async fn send_window_update_reliable(inner: &Arc<L4MuxStreamInner>, delta: u32) -> bool {
    let frame = L4MuxTcpFrame::WindowUpdate(L4MuxWindowUpdate {
        stream_id: inner.id.stream_id,
        from_responder: !inner.id.is_initiator,
        window_delta: delta,
    });
    let Ok(mut pkt) = frame.encode_to_zc_packet() else {
        inner.abort_with_rst(L4MuxErrorCode::NormalAbort);
        return false;
    };
    pkt.set_l4_mux_shard_key(Some(inner.id.shard_key));
    if let Err(err) = inner
        .transport
        .send_l4_mux_packet_pinned(
            inner.id.remote_peer_id,
            inner.id.pinned_conn_id,
            inner.id.is_exit_node,
            true,
            pkt,
        )
        .await
    {
        tracing::debug!(
            ?err,
            stream_id = inner.id.stream_id,
            remote_peer_id = inner.id.remote_peer_id,
            "L4Mux reliable WindowUpdate send failed; resetting stream"
        );
        inner.abort_with_rst(L4MuxErrorCode::NormalAbort);
        return false;
    }
    true
}

async fn run_stream_writer(inner: Arc<L4MuxStreamInner>, mut rx: mpsc::Receiver<TxCommand>) {
    loop {
        let wu_delta = inner.take_pending_window_update();
        if wu_delta > 0 {
            if !send_window_update_reliable(&inner, wu_delta).await {
                break;
            }
            continue;
        }

        tokio::select! {
            biased;
            _ = inner.ctrl_notify.notified() => {
                continue;
            }
            cmd = rx.recv() => {
                let Some(cmd) = cmd else {
                    break;
                };
                match cmd {
                    TxCommand::Data(pkt) => {
                        if let Err(err) = inner
                            .transport
                            .send_l4_mux_packet_pinned(
                                inner.id.remote_peer_id,
                                inner.id.pinned_conn_id,
                                inner.id.is_exit_node,
                                true,
                                pkt,
                            )
                            .await
                        {
                            tracing::debug!(
                                ?err,
                                stream_id = inner.id.stream_id,
                                remote_peer_id = inner.id.remote_peer_id,
                                "L4Mux reliable Data send failed; resetting stream"
                            );
                            inner.abort_with_rst(L4MuxErrorCode::NormalAbort);
                            break;
                        }
                    }
                    TxCommand::Fin(ack) => {
                        let wu_delta = inner.take_pending_window_update();
                        if wu_delta > 0 && !send_window_update_reliable(&inner, wu_delta).await {
                            if let Some(ack) = ack {
                                let _ = ack.send(Err(anyhow::anyhow!(
                                    "L4Mux WindowUpdate send failed before Fin"
                                )));
                            }
                            break;
                        }
                        let frame = L4MuxTcpFrame::Fin(L4MuxFin {
                            stream_id: inner.id.stream_id,
                            from_responder: !inner.id.is_initiator,
                        });
                        let res = match frame.encode_to_zc_packet() {
                            Ok(mut pkt) => {
                                pkt.set_l4_mux_shard_key(Some(inner.id.shard_key));
                                inner
                                    .transport
                                    .send_l4_mux_packet_pinned(
                                        inner.id.remote_peer_id,
                                        inner.id.pinned_conn_id,
                                        inner.id.is_exit_node,
                                        true,
                                        pkt,
                                    )
                                    .await
                            }
                            Err(err) => Err(anyhow::Error::new(err)),
                        };
                        let ok = res.is_ok();
                        if let Some(ack) = ack {
                            let _ = ack.send(res);
                        }
                        if ok {
                            inner.on_local_fin_sent();
                        } else {
                            inner.abort_with_rst(L4MuxErrorCode::NormalAbort);
                            break;
                        }
                    }
                    TxCommand::Flush(ack) => {
                        let _ = ack.send(());
                    }
                }
            }
        }
    }
}

pub(crate) fn error_code_to_io_error(code: L4MuxErrorCode) -> io::Error {
    match code {
        L4MuxErrorCode::NormalAbort => {
            io::Error::new(io::ErrorKind::ConnectionReset, "L4Mux stream reset")
        }
        L4MuxErrorCode::ConnRefused => {
            io::Error::new(io::ErrorKind::ConnectionRefused, "L4Mux connection refused")
        }
        L4MuxErrorCode::DeniedPolicy => io::Error::new(
            io::ErrorKind::PermissionDenied,
            "L4Mux denied by policy or ACL",
        ),
        L4MuxErrorCode::WindowViolation => io::Error::new(
            io::ErrorKind::InvalidData,
            "L4Mux flow-control window violation",
        ),
        L4MuxErrorCode::Timeout => {
            io::Error::new(io::ErrorKind::TimedOut, "L4Mux stream timed out")
        }
        L4MuxErrorCode::StreamLimit => {
            io::Error::new(io::ErrorKind::OutOfMemory, "L4Mux stream limit exceeded")
        }
        L4MuxErrorCode::UnsupportedVersion => {
            io::Error::new(io::ErrorKind::Unsupported, "L4Mux unsupported version")
        }
        L4MuxErrorCode::L4MuxDisabled => {
            io::Error::new(io::ErrorKind::ConnectionRefused, "L4Mux disabled on peer")
        }
    }
}

impl AsyncRead for L4MuxStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }

        let (copied, notify_window_update, result) = {
            let mut rx = self.inner.rx.lock();
            if !rx.queue.is_empty() {
                let mut copied = 0usize;
                while buf.remaining() > 0 {
                    let Some(front) = rx.queue.front_mut() else {
                        break;
                    };
                    let n = front.len().min(buf.remaining());
                    buf.put_slice(&front[..n]);
                    front.advance(n);
                    copied += n;
                    if front.is_empty() {
                        rx.queue.pop_front();
                    }
                }
                rx.unacked_consumed = rx.unacked_consumed.saturating_add(copied as u32);
                let notify_wu = if rx.unacked_consumed >= self.inner.window_update_threshold
                    && !rx.remote_fin
                    && rx.rst_error.is_none()
                    && !rx.closed_locally
                {
                    let delta = rx.unacked_consumed;
                    rx.unacked_consumed = 0;
                    rx.pending_window_update = rx.pending_window_update.saturating_add(delta);
                    true
                } else {
                    false
                };
                (copied, notify_wu, Poll::Ready(Ok(())))
            } else if let Some(code) = rx.rst_error {
                (0, false, Poll::Ready(Err(error_code_to_io_error(code))))
            } else if rx.remote_fin {
                (0, false, Poll::Ready(Ok(())))
            } else if rx.closed_locally {
                (
                    0,
                    false,
                    Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "L4Mux stream closed",
                    ))),
                )
            } else {
                rx.waker = Some(cx.waker().clone());
                (0, false, Poll::Pending)
            }
        };

        let _ = copied;
        if notify_window_update {
            self.inner.ctrl_notify.notify_one();
        }
        result
    }
}

fn encode_data_slices_to_zc_packet(
    stream_id: u32,
    from_responder: bool,
    window_delta: u32,
    bufs: &[io::IoSlice<'_>],
    chunk_len: usize,
) -> io::Result<ZCPacket> {
    if chunk_len > L4_MUX_MAX_DATA_CHUNK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("L4Mux data chunk too large: {chunk_len}"),
        ));
    }
    let payload_offset = ZCPacketType::NIC.get_packet_offsets().payload_offset;
    let mut buf = BytesMut::with_capacity(payload_offset + L4_MUX_HEADER_LEN + chunk_len);
    buf.resize(payload_offset, 0);
    L4MuxHeader {
        version: L4_MUX_VERSION,
        msg_type: L4MuxMsgType::Data as u8,
        flags: if from_responder {
            L4_MUX_FLAG_FROM_RESPONDER
        } else {
            0
        },
        stream_id,
        window_delta_or_err_or_epoch: window_delta,
        payload_len: chunk_len as u16,
        reserved_or_port: 0,
    }
    .encode_into(&mut buf);

    let mut remaining = chunk_len;
    for slice in bufs {
        if remaining == 0 {
            break;
        }
        let take = slice.len().min(remaining);
        if take > 0 {
            buf.extend_from_slice(&slice[..take]);
            remaining -= take;
        }
    }

    let mut packet = ZCPacket::new_from_buf(buf, ZCPacketType::NIC);
    packet.fill_peer_manager_hdr(0, 0, PacketType::L4MuxTcp as u8);
    Ok(packet)
}

impl L4MuxStream {
    fn poll_write_slices(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let total_len: usize = bufs.iter().map(|s| s.len()).sum();
        if total_len == 0 {
            return Poll::Ready(Ok(0));
        }

        let write_state = self
            .write_state
            .get_mut()
            .unwrap_or_else(|e| e.into_inner());

        loop {
            {
                let tx = self.inner.tx.lock();
                if let Some(code) = tx.rst_error {
                    *write_state = WritePollState::Idle;
                    self.tx_sender.abort_send();
                    return Poll::Ready(Err(error_code_to_io_error(code)));
                }
                if tx.tx_closed {
                    *write_state = WritePollState::Idle;
                    self.tx_sender.abort_send();
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "L4Mux write half is shut down",
                    )));
                }
            }

            match write_state {
                WritePollState::Idle => {
                    let has_credit = {
                        let mut tx = self.inner.tx.lock();
                        if tx.tx_credit == 0 {
                            tx.waker = Some(cx.waker().clone());
                            false
                        } else {
                            true
                        }
                    };
                    if !has_credit {
                        let sleep = Box::pin(time::sleep(L4_MUX_WRITE_IDLE_TIMEOUT));
                        *write_state = WritePollState::WaitingCredit { sleep };
                        continue;
                    }
                    match self.tx_sender.poll_reserve(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(_)) => {
                            let err = self
                                .inner
                                .tx
                                .lock()
                                .rst_error
                                .map(error_code_to_io_error)
                                .unwrap_or_else(|| {
                                    io::Error::new(
                                        io::ErrorKind::BrokenPipe,
                                        "L4Mux writer stopped",
                                    )
                                });
                            return Poll::Ready(Err(err));
                        }
                        Poll::Ready(Ok(())) => {
                            let chunk_len = {
                                let mut tx = self.inner.tx.lock();
                                if let Some(code) = tx.rst_error {
                                    self.tx_sender.abort_send();
                                    return Poll::Ready(Err(error_code_to_io_error(code)));
                                }
                                if tx.tx_closed {
                                    self.tx_sender.abort_send();
                                    return Poll::Ready(Err(io::Error::new(
                                        io::ErrorKind::BrokenPipe,
                                        "L4Mux write half is shut down",
                                    )));
                                }
                                if tx.tx_credit == 0 {
                                    tx.waker = Some(cx.waker().clone());
                                    self.tx_sender.abort_send();
                                    let sleep = Box::pin(time::sleep(L4_MUX_WRITE_IDLE_TIMEOUT));
                                    *write_state = WritePollState::WaitingCredit { sleep };
                                    continue;
                                }
                                let n = total_len
                                    .min(L4_MUX_MAX_DATA_CHUNK)
                                    .min(tx.tx_credit as usize);
                                tx.tx_credit -= n as u32;
                                n
                            };
                            let window_delta = self.inner.take_window_delta_for_piggyback();
                            let mut pkt = if bufs.len() == 1 {
                                L4MuxTcpFrame::encode_data_slice_to_zc_packet(
                                    self.inner.id.stream_id,
                                    !self.inner.id.is_initiator,
                                    window_delta,
                                    &bufs[0][..chunk_len],
                                )
                                .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?
                            } else {
                                encode_data_slices_to_zc_packet(
                                    self.inner.id.stream_id,
                                    !self.inner.id.is_initiator,
                                    window_delta,
                                    bufs,
                                    chunk_len,
                                )?
                            };
                            pkt.set_l4_mux_shard_key(Some(self.inner.id.shard_key));
                            if self.tx_sender.send_item(TxCommand::Data(pkt)).is_err() {
                                return Poll::Ready(Err(io::Error::new(
                                    io::ErrorKind::BrokenPipe,
                                    "L4Mux writer stopped",
                                )));
                            }
                            return Poll::Ready(Ok(chunk_len));
                        }
                    }
                }
                WritePollState::WaitingCredit { sleep } => {
                    let has_credit = {
                        let mut tx = self.inner.tx.lock();
                        if tx.tx_credit > 0 {
                            true
                        } else {
                            tx.waker = Some(cx.waker().clone());
                            false
                        }
                    };
                    if has_credit {
                        *write_state = WritePollState::Idle;
                        continue;
                    }
                    if sleep.as_mut().poll(cx).is_ready() {
                        *write_state = WritePollState::Idle;
                        self.inner.abort_with_rst(L4MuxErrorCode::Timeout);
                        return Poll::Ready(Err(error_code_to_io_error(L4MuxErrorCode::Timeout)));
                    }
                    return Poll::Pending;
                }
                WritePollState::Flushing(_) => {
                    *write_state = WritePollState::Idle;
                }
                WritePollState::ShuttingDown(_) => {
                    self.tx_sender.abort_send();
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "L4Mux stream is shutting down",
                    )));
                }
            }
        }
    }
}

impl AsyncWrite for L4MuxStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let slice = [io::IoSlice::new(buf)];
        self.get_mut().poll_write_slices(cx, &slice)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().poll_write_slices(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let write_state = this
            .write_state
            .get_mut()
            .unwrap_or_else(|e| e.into_inner());

        loop {
            {
                let tx = this.inner.tx.lock();
                if let Some(code) = tx.rst_error {
                    *write_state = WritePollState::Idle;
                    return Poll::Ready(Err(error_code_to_io_error(code)));
                }
                if tx.tx_closed {
                    *write_state = WritePollState::Idle;
                    return Poll::Ready(Ok(()));
                }
            }

            match write_state {
                WritePollState::Flushing(fut) => match fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(())) => {
                        *write_state = WritePollState::Idle;
                        return Poll::Ready(Ok(()));
                    }
                    Poll::Ready(Err(_)) => {
                        *write_state = WritePollState::Idle;
                        let err = this
                            .inner
                            .tx
                            .lock()
                            .rst_error
                            .map(error_code_to_io_error)
                            .unwrap_or_else(|| {
                                io::Error::new(io::ErrorKind::BrokenPipe, "L4Mux flush failed")
                            });
                        return Poll::Ready(Err(err));
                    }
                },
                WritePollState::ShuttingDown(fut) => match fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(())) => {
                        *write_state = WritePollState::Idle;
                        return Poll::Ready(Ok(()));
                    }
                    Poll::Ready(Err(err)) => {
                        *write_state = WritePollState::Idle;
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            err.to_string(),
                        )));
                    }
                },
                _ => {
                    let Some(tx_chan) = this.tx_chan.clone() else {
                        return Poll::Ready(Ok(()));
                    };
                    let (ack_tx, ack_rx) = oneshot::channel();
                    let fut = Box::pin(async move {
                        if tx_chan.send(TxCommand::Flush(ack_tx)).await.is_err() {
                            return Ok(());
                        }
                        ack_rx.await
                    });
                    *write_state = WritePollState::Flushing(fut);
                }
            }
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let write_state = this
            .write_state
            .get_mut()
            .unwrap_or_else(|e| e.into_inner());

        loop {
            {
                let tx = this.inner.tx.lock();
                if let Some(code) = tx.rst_error {
                    *write_state = WritePollState::Idle;
                    return Poll::Ready(Err(error_code_to_io_error(code)));
                }
                if tx.tx_closed {
                    *write_state = WritePollState::Idle;
                    return Poll::Ready(Ok(()));
                }
            }

            match write_state {
                WritePollState::ShuttingDown(fut) => match fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(())) => {
                        *write_state = WritePollState::Idle;
                        return Poll::Ready(Ok(()));
                    }
                    Poll::Ready(Err(err)) => {
                        *write_state = WritePollState::Idle;
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            err.to_string(),
                        )));
                    }
                },
                _ => {
                    this.tx_sender.abort_send();
                    let Some(tx_chan) = this.tx_chan.clone() else {
                        return Poll::Ready(Ok(()));
                    };
                    let (ack_tx, ack_rx) = oneshot::channel();
                    let fut = Box::pin(async move {
                        tx_chan
                            .send(TxCommand::Fin(Some(ack_tx)))
                            .await
                            .map_err(|_| anyhow::anyhow!("L4Mux writer stopped before Fin"))?;
                        ack_rx
                            .await
                            .map_err(|_| anyhow::anyhow!("L4Mux Fin ack dropped"))?
                    });
                    *write_state = WritePollState::ShuttingDown(fut);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct MockTransport {
        tx: mpsc::UnboundedSender<(PeerId, bool, bool, ZCPacket)>,
    }

    #[async_trait::async_trait]
    impl L4MuxTransport for MockTransport {
        async fn send_l4_mux_packet(
            &self,
            dst_peer_id: PeerId,
            is_exit_node: bool,
            reliable: bool,
            packet: ZCPacket,
        ) -> anyhow::Result<()> {
            self.tx
                .send((dst_peer_id, is_exit_node, reliable, packet))
                .map_err(|_| anyhow::anyhow!("mock transport closed"))
        }

        fn try_send_l4_mux_packet(
            &self,
            dst_peer_id: PeerId,
            is_exit_node: bool,
            packet: ZCPacket,
        ) -> anyhow::Result<()> {
            self.tx
                .send((dst_peer_id, is_exit_node, false, packet))
                .map_err(|_| anyhow::anyhow!("mock transport closed"))
        }
    }

    #[derive(Default)]
    struct MockLifecycle {
        closed_calls: AtomicUsize,
        reset_calls: AtomicUsize,
    }

    impl L4MuxStreamLifecycleSink for MockLifecycle {
        fn on_stream_closed(&self, _id: L4MuxStreamIdentity, was_reset: bool) {
            self.closed_calls.fetch_add(1, Ordering::AcqRel);
            if was_reset {
                self.reset_calls.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    type StreamTestParts = (
        L4MuxStream,
        L4MuxStreamHandle,
        mpsc::UnboundedReceiver<(PeerId, bool, bool, ZCPacket)>,
        Arc<MockLifecycle>,
    );

    fn make_test_stream(initial_tx_credit: u32) -> StreamTestParts {
        let (tx, rx) = mpsc::unbounded_channel();
        let transport = Arc::new(MockTransport { tx });
        let lifecycle = Arc::new(MockLifecycle::default());
        let id = L4MuxStreamIdentity {
            remote_peer_id: 2,
            initiator_epoch: 0x1122_3344,
            stream_id: 1,
            is_initiator: true,
            is_exit_node: false,
            shard_key: 7,
            pinned_conn_id: None,
        };
        let (stream, handle) =
            L4MuxStream::new(id, initial_tx_credit, transport, lifecycle.clone());
        (stream, handle, rx, lifecycle)
    }

    #[tokio::test]
    async fn test_l4_mux_credit_window_rst_and_epoch() {
        // 1. Chunking <= 16_384 B and tx_credit == 0 pause + WindowUpdate resume
        let (mut stream, handle, mut wire_rx, lifecycle) = make_test_stream(20_000);
        let payload = vec![0x7Au8; 25_000];
        let write_task = tokio::spawn(async move {
            stream.write_all(&payload).await.unwrap();
            stream
        });

        let (_, _, reliable1, pkt1) = wire_rx.recv().await.unwrap();
        assert!(reliable1);
        let frame1 = L4MuxTcpFrame::decode_slice(pkt1.payload()).unwrap();
        let L4MuxTcpFrame::Data(d1) = frame1 else {
            panic!("expected Data frame");
        };
        assert_eq!(d1.payload.len(), L4_MUX_MAX_DATA_CHUNK);

        let (_, _, reliable2, pkt2) = wire_rx.recv().await.unwrap();
        assert!(reliable2);
        let frame2 = L4MuxTcpFrame::decode_slice(pkt2.payload()).unwrap();
        let L4MuxTcpFrame::Data(d2) = frame2 else {
            panic!("expected Data frame");
        };
        assert_eq!(d2.payload.len(), 20_000 - L4_MUX_MAX_DATA_CHUNK);

        tokio::task::yield_now().await;
        assert!(
            !write_task.is_finished(),
            "writer must block at tx_credit == 0"
        );

        handle.inner.handle_window_update(5_000);
        let (_, _, _, pkt3) = wire_rx.recv().await.unwrap();
        let L4MuxTcpFrame::Data(d3) = L4MuxTcpFrame::decode_slice(pkt3.payload()).unwrap() else {
            panic!("expected final Data chunk");
        };
        assert_eq!(d3.payload.len(), 5_000);
        let mut stream = write_task.await.unwrap();

        // 2. Receiver WindowUpdate emitted when unacked_consumed >= L4_MUX_WINDOW_UPDATE_THRESHOLD
        let mut remaining = L4_MUX_WINDOW_UPDATE_THRESHOLD as usize;
        while remaining > 0 {
            let chunk = remaining.min(L4_MUX_MAX_DATA_CHUNK);
            handle.inner.handle_data(L4MuxData {
                stream_id: 1,
                from_responder: true,
                window_delta: 0,
                payload: Bytes::from(vec![0x11; chunk]),
            });
            remaining -= chunk;
        }
        let mut read_buf = vec![0u8; L4_MUX_WINDOW_UPDATE_THRESHOLD as usize];
        stream.read_exact(&mut read_buf).await.unwrap();
        let (_, _, _, wu_pkt) = wire_rx.recv().await.unwrap();
        assert_eq!(
            L4MuxTcpFrame::decode_slice(wu_pkt.payload()).unwrap(),
            L4MuxTcpFrame::WindowUpdate(L4MuxWindowUpdate {
                stream_id: 1,
                from_responder: false,
                window_delta: L4_MUX_WINDOW_UPDATE_THRESHOLD,
            })
        );

        // 3. poll_shutdown sends Fin while keeping RX open for remote response until Fin
        stream.shutdown().await.unwrap();
        let (_, _, reliable_fin, fin_pkt) = wire_rx.recv().await.unwrap();
        assert!(reliable_fin);
        assert_eq!(
            L4MuxTcpFrame::decode_slice(fin_pkt.payload()).unwrap(),
            L4MuxTcpFrame::Fin(L4MuxFin {
                stream_id: 1,
                from_responder: false,
            })
        );
        handle.inner.handle_data(L4MuxData {
            stream_id: 1,
            from_responder: true,
            window_delta: 0,
            payload: Bytes::from_static(b"post-shutdown-reply"),
        });
        handle.inner.handle_fin();
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply).await.unwrap();
        assert_eq!(reply, b"post-shutdown-reply");
        drop(stream);
        assert!(wire_rx.try_recv().is_err(), "clean close must not emit Rst");
        assert_eq!(lifecycle.closed_calls.load(Ordering::Acquire), 1);
        assert_eq!(lifecycle.reset_calls.load(Ordering::Acquire), 0);

        // 4. Drop without shutdown emits non-blocking Rst(NormalAbort)
        let (stream_drop, _h_drop, mut rx_drop, lc_drop) = make_test_stream(1024);
        drop(stream_drop);
        let (_, _, _, rst_pkt) = rx_drop.recv().await.unwrap();
        assert_eq!(
            L4MuxTcpFrame::decode_slice(rst_pkt.payload()).unwrap(),
            L4MuxTcpFrame::Rst(L4MuxRst {
                stream_id: 1,
                from_responder: false,
                error_code: L4MuxErrorCode::NormalAbort,
            })
        );
        assert_eq!(lc_drop.reset_calls.load(Ordering::Acquire), 1);

        // 5. WindowViolation emits Rst(WindowViolation) and never echoes incoming Rst
        let (mut stream_wv, h_wv, mut rx_wv, _) = make_test_stream(1024);
        let mut overflow = L4_MUX_INITIAL_RX_WINDOW as usize + 1;
        while overflow > 0 {
            let chunk = overflow.min(L4_MUX_MAX_DATA_CHUNK);
            h_wv.inner.handle_data(L4MuxData {
                stream_id: 1,
                from_responder: true,
                window_delta: 0,
                payload: Bytes::from(vec![0x22; chunk]),
            });
            overflow -= chunk;
        }
        let (_, _, _, wv_pkt) = rx_wv.recv().await.unwrap();
        assert_eq!(
            L4MuxTcpFrame::decode_slice(wv_pkt.payload()).unwrap(),
            L4MuxTcpFrame::Rst(L4MuxRst {
                stream_id: 1,
                from_responder: false,
                error_code: L4MuxErrorCode::WindowViolation,
            })
        );
        let err = stream_wv.read(&mut [0u8; 8]).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let (mut stream_rst, h_rst, mut rx_rst, _) = make_test_stream(1024);
        h_rst.inner.handle_rst(L4MuxErrorCode::ConnRefused);
        assert!(rx_rst.try_recv().is_err(), "must never emit Rst for Rst");
        let err = stream_rst.write_all(b"hi").await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
        drop(stream_rst);
        assert!(
            rx_rst.try_recv().is_err(),
            "Drop after Rst must not emit Rst"
        );
    }

    #[tokio::test]
    async fn test_l4_mux_window_update_reliable_under_buffer_full() {
        struct BackpressureTransport {
            reliable_tx: mpsc::Sender<(PeerId, bool, bool, ZCPacket)>,
            nonblocking_drops: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl L4MuxTransport for BackpressureTransport {
            async fn send_l4_mux_packet(
                &self,
                dst_peer_id: PeerId,
                is_exit_node: bool,
                reliable: bool,
                packet: ZCPacket,
            ) -> anyhow::Result<()> {
                self.reliable_tx
                    .send((dst_peer_id, is_exit_node, reliable, packet))
                    .await
                    .map_err(|_| anyhow::anyhow!("closed"))
            }

            fn try_send_l4_mux_packet(
                &self,
                _dst_peer_id: PeerId,
                _is_exit_node: bool,
                _packet: ZCPacket,
            ) -> anyhow::Result<()> {
                // Simulate BufferFull on all non-blocking try_send calls.
                self.nonblocking_drops.fetch_add(1, Ordering::AcqRel);
                anyhow::bail!("simulated BufferFull")
            }
        }

        // Bounded capacity=1 simulates backpressure; reliable WindowUpdate must await and succeed.
        let (tx, mut rx) = mpsc::channel(1);
        let transport = Arc::new(BackpressureTransport {
            reliable_tx: tx,
            nonblocking_drops: AtomicUsize::new(0),
        });
        let lifecycle = Arc::new(MockLifecycle::default());
        let id = L4MuxStreamIdentity {
            remote_peer_id: 2,
            initiator_epoch: 0x2222_3333,
            stream_id: 9,
            is_initiator: true,
            is_exit_node: false,
            shard_key: 3,
            pinned_conn_id: None,
        };
        let (mut stream, handle) = L4MuxStream::new(id, 0, transport.clone(), lifecycle);

        // Even with tx_credit == 0 and simulated BufferFull on try_send, WindowUpdate is sent reliably.
        let mut remaining = L4_MUX_WINDOW_UPDATE_THRESHOLD as usize;
        while remaining > 0 {
            let chunk = remaining.min(L4_MUX_MAX_DATA_CHUNK);
            handle.inner.handle_data(L4MuxData {
                stream_id: 9,
                from_responder: true,
                window_delta: 0,
                payload: Bytes::from(vec![0x33; chunk]),
            });
            remaining -= chunk;
        }
        let mut buf = vec![0u8; L4_MUX_WINDOW_UPDATE_THRESHOLD as usize];
        stream.read_exact(&mut buf).await.unwrap();

        let (_, _, reliable, wu_pkt) = rx.recv().await.unwrap();
        assert!(reliable, "WindowUpdate must use reliable send path");
        assert_eq!(
            L4MuxTcpFrame::decode_slice(wu_pkt.payload()).unwrap(),
            L4MuxTcpFrame::WindowUpdate(L4MuxWindowUpdate {
                stream_id: 9,
                from_responder: false,
                window_delta: L4_MUX_WINDOW_UPDATE_THRESHOLD,
            })
        );
        assert_eq!(transport.nonblocking_drops.load(Ordering::Acquire), 0);

        // Also works after poll_shutdown (half-close drain) without losing WindowUpdate.
        stream.shutdown().await.unwrap();
        let (_, _, reliable_fin, fin_pkt) = rx.recv().await.unwrap();
        assert!(reliable_fin);
        assert!(matches!(
            L4MuxTcpFrame::decode_slice(fin_pkt.payload()).unwrap(),
            L4MuxTcpFrame::Fin(_)
        ));

        let mut remaining2 = L4_MUX_WINDOW_UPDATE_THRESHOLD as usize;
        while remaining2 > 0 {
            let chunk = remaining2.min(L4_MUX_MAX_DATA_CHUNK);
            handle.inner.handle_data(L4MuxData {
                stream_id: 9,
                from_responder: true,
                window_delta: 0,
                payload: Bytes::from(vec![0x44; chunk]),
            });
            remaining2 -= chunk;
        }
        stream.read_exact(&mut buf).await.unwrap();
        let (_, _, reliable_wu2, wu_pkt2) = rx.recv().await.unwrap();
        assert!(reliable_wu2);
        assert_eq!(
            L4MuxTcpFrame::decode_slice(wu_pkt2.payload()).unwrap(),
            L4MuxTcpFrame::WindowUpdate(L4MuxWindowUpdate {
                stream_id: 9,
                from_responder: false,
                window_delta: L4_MUX_WINDOW_UPDATE_THRESHOLD,
            })
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_l4_mux_concurrent_fin_and_drop_no_deadlock() {
        time::timeout(Duration::from_secs(5), async {
            let mut set = tokio::task::JoinSet::new();
            for i in 0..100u32 {
                let (mut stream, handle, _rx, _lc) = make_test_stream(65_536);
                let _ = i;
                set.spawn(async move {
                    let h = tokio::spawn(async move {
                        handle.inner.handle_fin();
                    });
                    let _ = stream.shutdown().await;
                    drop(stream);
                    h.await.unwrap();
                });
            }
            while let Some(res) = set.join_next().await {
                res.unwrap();
            }
        })
        .await
        .expect("concurrent Fin and Drop must never deadlock");
    }

    #[tokio::test]
    async fn test_l4_mux_drop_delivers_rst_reliably_when_try_send_full() {
        struct TrySendFullTransport {
            try_send_calls: AtomicUsize,
            tx: mpsc::UnboundedSender<(PeerId, bool, bool, ZCPacket)>,
        }

        #[async_trait::async_trait]
        impl L4MuxTransport for TrySendFullTransport {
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
                _dst_peer_id: PeerId,
                _is_exit_node: bool,
                _packet: ZCPacket,
            ) -> anyhow::Result<()> {
                self.try_send_calls.fetch_add(1, Ordering::AcqRel);
                Err(anyhow::anyhow!("queue full"))
            }
        }

        let (tx, mut rx) = mpsc::unbounded_channel();
        let transport = Arc::new(TrySendFullTransport {
            try_send_calls: AtomicUsize::new(0),
            tx,
        });
        let lifecycle = Arc::new(MockLifecycle::default());
        let id = L4MuxStreamIdentity {
            remote_peer_id: 2,
            initiator_epoch: 0xAABB_CCDD,
            stream_id: 42,
            is_initiator: true,
            is_exit_node: false,
            shard_key: 11,
            pinned_conn_id: None,
        };
        let (stream, _handle) = L4MuxStream::new(id, 65_536, transport.clone(), lifecycle);

        drop(stream);
        assert_eq!(transport.try_send_calls.load(Ordering::Acquire), 1);

        let (dst, is_exit, reliable, pkt) = time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("reliable fallback Rst must be delivered promptly")
            .expect("transport channel open");
        assert_eq!(dst, 2);
        assert!(!is_exit);
        assert!(reliable);
        assert_eq!(
            L4MuxTcpFrame::decode_slice(pkt.payload()).unwrap(),
            L4MuxTcpFrame::Rst(L4MuxRst {
                stream_id: 42,
                from_responder: false,
                error_code: L4MuxErrorCode::NormalAbort,
            })
        );
    }

    #[tokio::test]
    async fn test_l4_mux_rx_accepts_legacy_16384_data_chunk() {
        let (mut stream, handle, _rx, _lc) = make_test_stream(65_536);
        handle.inner.handle_data(L4MuxData {
            stream_id: 1,
            from_responder: true,
            window_delta: 0,
            payload: Bytes::from(vec![0x5A; L4_MUX_MAX_RX_DATA_CHUNK]),
        });
        let mut buf = vec![0u8; L4_MUX_MAX_RX_DATA_CHUNK];
        tokio::io::AsyncReadExt::read_exact(&mut stream, &mut buf)
            .await
            .unwrap();
        assert!(buf.iter().all(|b| *b == 0x5A));
    }

    #[tokio::test]
    async fn test_l4_mux_window_scaling_and_vectored_write() {
        let cfg = L4MuxStreamConfig::default();
        assert_eq!(cfg.initial_rx_window, 4 * 1024 * 1024);
        assert_eq!(cfg.window_update_threshold, 1024 * 1024);
        assert_eq!(cfg.tx_channel_capacity, 32);
        assert_eq!(L4_MUX_INITIAL_RX_WINDOW, 4 * 1024 * 1024);
        assert_eq!(L4_MUX_WINDOW_UPDATE_THRESHOLD, 1024 * 1024);

        let (mut stream, _handle, mut wire_rx, _lc) = make_test_stream(65_536);
        assert!(stream.is_write_vectored());

        let part1 = b"hello-";
        let part2 = b"vectored-";
        let part3 = b"l4mux";
        let slices = [
            io::IoSlice::new(part1),
            io::IoSlice::new(part2),
            io::IoSlice::new(part3),
        ];
        let written = stream.write_vectored(&slices).await.unwrap();
        assert_eq!(written, part1.len() + part2.len() + part3.len());

        let (_, _, reliable, pkt) = wire_rx.recv().await.unwrap();
        assert!(reliable);
        let L4MuxTcpFrame::Data(frame) = L4MuxTcpFrame::decode_slice(pkt.payload()).unwrap() else {
            panic!("expected Data frame");
        };
        assert_eq!(frame.payload.as_ref(), b"hello-vectored-l4mux");
    }

    struct GatedMockTransport {
        tx: mpsc::UnboundedSender<(PeerId, bool, bool, ZCPacket)>,
        gate: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl L4MuxTransport for GatedMockTransport {
        async fn send_l4_mux_packet(
            &self,
            dst_peer_id: PeerId,
            is_exit_node: bool,
            reliable: bool,
            packet: ZCPacket,
        ) -> anyhow::Result<()> {
            self.gate.notified().await;
            self.tx
                .send((dst_peer_id, is_exit_node, reliable, packet))
                .map_err(|_| anyhow::anyhow!("gated mock transport closed"))
        }

        fn try_send_l4_mux_packet(
            &self,
            dst_peer_id: PeerId,
            is_exit_node: bool,
            packet: ZCPacket,
        ) -> anyhow::Result<()> {
            self.tx
                .send((dst_peer_id, is_exit_node, false, packet))
                .map_err(|_| anyhow::anyhow!("gated mock transport closed"))
        }
    }

    #[tokio::test]
    async fn test_l4_mux_poll_flush_and_write_do_not_cancel_pending_shutdown() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let gate = Arc::new(Notify::new());
        let transport = Arc::new(GatedMockTransport {
            tx,
            gate: gate.clone(),
        });
        let lifecycle = Arc::new(MockLifecycle::default());
        let id = L4MuxStreamIdentity {
            remote_peer_id: 2,
            initiator_epoch: 0x1122_3344,
            stream_id: 7,
            is_initiator: true,
            is_exit_node: false,
            shard_key: 9,
            pinned_conn_id: None,
        };
        let (mut stream, _handle) = L4MuxStream::new(id, 65_536, transport, lifecycle);

        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);

        assert!(Pin::new(&mut stream).poll_shutdown(&mut cx).is_pending());
        // Let the background writer task dequeue TxCommand::Fin and block on gate.notified().
        tokio::task::yield_now().await;

        let write_err = match Pin::new(&mut stream).poll_write(&mut cx, b"after-fin") {
            Poll::Ready(Err(err)) => err,
            other => {
                panic!("poll_write during ShuttingDown must fail with BrokenPipe, got {other:?}")
            }
        };
        assert_eq!(write_err.kind(), io::ErrorKind::BrokenPipe);

        // poll_flush must continue polling the in-flight ShuttingDown future, not replace it.
        assert!(Pin::new(&mut stream).poll_flush(&mut cx).is_pending());

        gate.notify_waiters();
        let (_, _, reliable, pkt) = time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("Fin must be delivered after gate opens")
            .expect("transport open");
        assert!(reliable);
        assert!(matches!(
            L4MuxTcpFrame::decode_slice(pkt.payload()).unwrap(),
            L4MuxTcpFrame::Fin(_)
        ));

        Pin::new(&mut stream).flush().await.unwrap();
    }

    #[tokio::test]
    async fn test_l4_mux_half_close_refreshes_idle_timeout_on_active_rx() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let transport = Arc::new(MockTransport { tx });
        let lifecycle = Arc::new(MockLifecycle::default());
        let id = L4MuxStreamIdentity {
            remote_peer_id: 2,
            initiator_epoch: 9,
            stream_id: 11,
            is_initiator: true,
            is_exit_node: false,
            shard_key: 3,
            pinned_conn_id: None,
        };
        let cfg = L4MuxStreamConfig {
            half_close_idle_timeout: Duration::from_millis(120),
            ..L4MuxStreamConfig::for_tun()
        };
        let (mut stream, handle) =
            L4MuxStream::new_with_config(id, 65_536, transport, lifecycle, cfg);

        // Local half-close (`shutdown(Write)`): remote keeps streaming chunks past 2x the idle timeout.
        stream.shutdown().await.unwrap();
        let (_, _, _, fin_pkt) = rx.recv().await.unwrap();
        assert!(matches!(
            L4MuxTcpFrame::decode_slice(fin_pkt.payload()).unwrap(),
            L4MuxTcpFrame::Fin(_)
        ));

        for chunk_idx in 0..5u8 {
            time::sleep(Duration::from_millis(60)).await;
            handle.inner.handle_data(L4MuxData {
                stream_id: id.stream_id,
                from_responder: true,
                window_delta: 0,
                payload: Bytes::from(vec![chunk_idx; 8]),
            });
            let mut buf = [0u8; 8];
            stream.read_exact(&mut buf).await.unwrap();
            assert_eq!(buf, [chunk_idx; 8]);
        }

        // Complete cleanly with remote FIN after 300ms (> 2.5x 120ms idle timeout).
        handle.inner.handle_fin();
        let mut eof = [0u8; 8];
        assert_eq!(stream.read(&mut eof).await.unwrap(), 0);
        assert!(
            rx.try_recv().is_err(),
            "active half-close must not emit Timeout Rst"
        );
    }

    #[tokio::test]
    async fn test_l4_mux_abort_on_drop_emits_rst_even_after_remote_fin() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let transport = Arc::new(MockTransport { tx });
        let lifecycle = Arc::new(MockLifecycle::default());
        let id = L4MuxStreamIdentity {
            remote_peer_id: 2,
            initiator_epoch: 15,
            stream_id: 21,
            is_initiator: true,
            is_exit_node: false,
            shard_key: 5,
            pinned_conn_id: None,
        };
        let abort_flag = Arc::new(AtomicBool::new(false));
        let (stream, handle) = L4MuxStream::new_with_config(
            id,
            65_536,
            transport,
            lifecycle,
            L4MuxStreamConfig::for_tun(),
        );
        let stream = stream.with_abort_on_drop(abort_flag.clone());

        // Remote closes its send half cleanly (FIN), then local side experiences abnormal reset.
        handle.inner.handle_fin();
        abort_flag.store(true, Ordering::Release);
        drop(stream);

        let (_, _, _, rst_pkt) = time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("abort_on_drop must emit Rst on drop")
            .expect("transport open");
        assert!(matches!(
            L4MuxTcpFrame::decode_slice(rst_pkt.payload()).unwrap(),
            L4MuxTcpFrame::Rst(rst) if rst.error_code == L4MuxErrorCode::NormalAbort
        ));
    }
}
