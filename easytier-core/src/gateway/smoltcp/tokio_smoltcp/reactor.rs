use super::{
    device::{BufferDevice, DEFAULT_MAX_BURST_SIZE, Packet},
    socket::TCP_LISTENER_MAX_PENDING,
    socket_allocator::{
        BufferSize, SocketAlloctor, SocketHandle as OwnedSocketHandle, TCP_LISTENER_TIMEOUT,
        TCP_TIMEOUT,
    },
};
use atomic_shim::AtomicU64;
use parking_lot::{MappedMutexGuard, Mutex, MutexGuard};
use smoltcp::{
    iface::{
        Context, Interface, PollIngressSingleResult, PollResult, SocketHandle as SmolSocketHandle,
        SocketSet,
    },
    socket::{AnySocket, Socket, tcp},
    time::{Duration, Instant},
    wire::{
        IpAddress, IpEndpoint, IpProtocol, Ipv4Packet, Ipv6ExtHeader, Ipv6ExtHeaderRepr,
        Ipv6Packet, TcpPacket,
    },
};
use std::{
    collections::VecDeque,
    future::Future,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context as TaskContext, Poll, Waker},
};
use tokio::{
    pin, select,
    sync::{Notify, mpsc},
};

use crate::foundation::time::sleep;

pub(crate) type BufferInterface = Arc<Mutex<Interface>>;

pub(crate) struct CoalescedNotifier {
    pending: AtomicBool,
    notify: Notify,
}

impl CoalescedNotifier {
    pub(crate) fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    pub(crate) fn notify(&self) {
        // Dekker SeqCst fence before reading/updating `pending` (after caller
        // releases `SocketSet`) prevents Store-Load reordering with `clear()`
        // on ARM64 / WASI.
        std::sync::atomic::fence(Ordering::SeqCst);
        if self
            .pending
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.notify.notify_one();
        }
    }

    pub(crate) fn clear(&self) {
        self.pending.store(false, Ordering::SeqCst);
        // Dekker SeqCst fence before locking `iface`/`sockets` ensures the
        // cleared flag is globally visible before polling socket state.
        std::sync::atomic::fence(Ordering::SeqCst);
    }

    pub(crate) async fn notified(&self) {
        self.notify.notified().await;
    }
}

#[derive(Default)]
#[allow(dead_code)]
pub struct ReactorMetrics {
    pub rx_packets: AtomicU64,
    pub tx_packets: AtomicU64,
    pub rx_drops: AtomicU64,
    pub tx_drops: AtomicU64,
    pub poll_cycles: AtomicU64,
    pub closed_aborts: AtomicU64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TcpListenerId(u64);

struct TcpListenerEntry {
    id: TcpListenerId,
    local_endpoint: IpEndpoint,
    // Raw handles stay owned by the listener until accept transfers one to TcpStream.
    pending: Vec<SmolSocketHandle>,
    accept_waker: Option<Waker>,
}

#[derive(Default)]
struct TcpListenerRegistry {
    next_id: u64,
    entries: Vec<TcpListenerEntry>,
}

type SharedTcpListenerRegistry = Arc<Mutex<TcpListenerRegistry>>;

struct ClosingTcpSocket {
    handle: OwnedSocketHandle,
    deadline: Instant,
    _keep_alive: Box<dyn Send>,
}

pub(crate) struct Reactor {
    notify: Arc<CoalescedNotifier>,
    iface: BufferInterface,
    socket_allocator: SocketAlloctor,
    tcp_listeners: SharedTcpListenerRegistry,
    closing_tcp: mpsc::UnboundedSender<ClosingTcpSocket>,
    metrics: Arc<ReactorMetrics>,
}

async fn receive(
    async_iface: &mut impl super::device::AsyncDevice,
    recv_buf: &mut VecDeque<Packet>,
    scratch: &mut Vec<io::Result<Packet>>,
    max_burst_size: usize,
    metrics: &ReactorMetrics,
) -> bool {
    let remaining = max_burst_size.saturating_sub(recv_buf.len());
    if remaining == 0 {
        return false;
    }
    scratch.clear();
    let count = async_iface.recv_batch(scratch, remaining).await;
    if count == 0 {
        return true;
    }
    for item in scratch.drain(..) {
        match item {
            Ok(packet) => recv_buf.push_back(packet),
            Err(_) => {
                metrics.rx_drops.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    false
}

fn tcp_syn_endpoints(packet: &[u8]) -> Option<(IpEndpoint, IpEndpoint)> {
    let (src_addr, dst_addr, payload) = match packet.first()? >> 4 {
        4 => {
            let packet = Ipv4Packet::new_checked(packet).ok()?;
            if packet.next_header() != IpProtocol::Tcp {
                return None;
            }
            (
                IpAddress::Ipv4(packet.src_addr()),
                IpAddress::Ipv4(packet.dst_addr()),
                packet.payload(),
            )
        }
        6 => {
            let packet = Ipv6Packet::new_checked(packet).ok()?;
            let mut next_header = packet.next_header();
            let mut payload = packet.payload();
            if next_header == IpProtocol::HopByHop {
                let header = Ipv6ExtHeader::new_checked(payload).ok()?;
                let repr = Ipv6ExtHeaderRepr::parse(&header).ok()?;
                next_header = repr.next_header;
                payload = &payload[repr.header_len() + repr.data.len()..];
            }
            if next_header != IpProtocol::Tcp {
                return None;
            }
            (
                IpAddress::Ipv6(packet.src_addr()),
                IpAddress::Ipv6(packet.dst_addr()),
                payload,
            )
        }
        _ => return None,
    };
    let packet = TcpPacket::new_checked(payload).ok()?;
    if !packet.syn() || packet.ack() || packet.rst() || packet.fin() {
        return None;
    }
    Some((
        IpEndpoint::new(src_addr, packet.src_port()),
        IpEndpoint::new(dst_addr, packet.dst_port()),
    ))
}

fn tcp_tuple_exists(
    sockets: &SocketSet<'_>,
    remote_endpoint: IpEndpoint,
    local_endpoint: IpEndpoint,
) -> bool {
    sockets.iter().any(|(_, socket)| {
        let Socket::Tcp(socket) = socket else {
            return false;
        };
        socket.state() != smoltcp::socket::tcp::State::Closed
            && socket.remote_endpoint() == Some(remote_endpoint)
            && socket.local_endpoint() == Some(local_endpoint)
    })
}

fn tcp_listener_connection_ready(state: tcp::State) -> bool {
    matches!(state, tcp::State::Established | tcp::State::CloseWait)
}

fn prepare_tcp_listener_socket(
    remote_endpoint: IpEndpoint,
    local_endpoint: IpEndpoint,
    listeners: &mut TcpListenerRegistry,
    sockets: &mut SocketSet<'static>,
    socket_allocator: &SocketAlloctor,
) -> bool {
    let Some(listener) = listeners
        .entries
        .iter_mut()
        .find(|listener| listener.local_endpoint == local_endpoint)
    else {
        return false;
    };
    if listener.pending.len() >= TCP_LISTENER_MAX_PENDING {
        return false;
    }
    // Keep the global lookup off the rejected-SYN path. Once pending is full,
    // retransmissions can still reach their exact socket without a new Listen socket.
    if tcp_tuple_exists(sockets, remote_endpoint, local_endpoint) {
        return false;
    }
    // The socket exists only for this packet. update_tcp_listeners removes it unless
    // smoltcp binds it to the SYN's four-tuple.
    match socket_allocator.add_tcp_listener_socket(sockets, local_endpoint) {
        Ok(Some(handle)) => {
            listener.pending.push(handle);
            true
        }
        Ok(None) => {
            tracing::debug!(
                target: "easytier_core::gateway::smoltcp",
                ?local_endpoint,
                "smoltcp active tcp socket limit reached; rejecting SYN"
            );
            false
        }
        Err(error) => {
            tracing::error!(
                target: "easytier_core::gateway::smoltcp",
                ?error,
                ?local_endpoint,
                "failed to allocate TCP listener socket"
            );
            false
        }
    }
}

fn update_tcp_listeners(
    listeners: &mut TcpListenerRegistry,
    sockets: &mut SocketSet<'static>,
) -> Vec<Waker> {
    let mut wakers = Vec::new();
    for listener in &mut listeners.entries {
        let mut index = 0;
        let mut ready = false;
        while index < listener.pending.len() {
            let handle = listener.pending[index];
            let state = sockets.get::<tcp::Socket>(handle).state();
            if matches!(state, tcp::State::Closed | tcp::State::Listen) {
                listener.pending.swap_remove(index);
                sockets.remove(handle);
                continue;
            }
            if tcp_listener_connection_ready(state) {
                let socket = sockets.get_mut::<tcp::Socket>(handle);
                if socket.timeout() == Some(TCP_LISTENER_TIMEOUT) {
                    socket.set_timeout(Some(TCP_TIMEOUT));
                }
                ready = true;
            }
            index += 1;
        }
        if ready && let Some(waker) = listener.accept_waker.take() {
            wakers.push(waker);
        }
    }
    wakers
}

#[allow(clippy::too_many_arguments)]
async fn run(
    mut async_iface: impl super::device::AsyncDevice,
    iface: BufferInterface,
    mut device: BufferDevice,
    socket_allocator: SocketAlloctor,
    tcp_listeners: SharedTcpListenerRegistry,
    mut closing_tcp: mpsc::UnboundedReceiver<ClosingTcpSocket>,
    notify: Arc<CoalescedNotifier>,
    stopper: Arc<Notify>,
    metrics: Arc<ReactorMetrics>,
) -> io::Result<()> {
    let default_timeout = Duration::from_secs(60);
    let timer = sleep(default_timeout.into());
    let max_burst_size = async_iface
        .capabilities()
        .max_burst_size
        .unwrap_or(DEFAULT_MAX_BURST_SIZE);
    let mut recv_buf = VecDeque::with_capacity(max_burst_size);
    let mut recv_scratch = Vec::with_capacity(max_burst_size);
    let mut tx_batch = Vec::with_capacity(max_burst_size);
    let mut closing = Vec::<ClosingTcpSocket>::new();
    let mut closed = Vec::new();
    let mut inbound_closed = false;
    pin!(timer);

    loop {
        loop {
            tx_batch.clear();
            let tx_count = device.pop_outbound_batch(&mut tx_batch, max_burst_size);
            if tx_count == 0 {
                break;
            }
            if let Err(err) = async_iface.send_batch(&mut tx_batch).await {
                metrics
                    .tx_drops
                    .fetch_add(tx_count as u64, Ordering::Relaxed);
                return Err(err);
            }
            metrics
                .tx_packets
                .fetch_add(tx_count as u64, Ordering::Relaxed);
        }
        // Keep routing and stack leases until the last protocol output has
        // left the device queue. Drop handles outside the socket-set lock.
        closed.clear();
        while let Ok(socket) = closing_tcp.try_recv() {
            closing.push(socket);
        }

        if recv_buf.is_empty() && device.need_wait() {
            let start = Instant::now();
            let mut deadline = {
                iface
                    .lock()
                    .poll_delay(start, &socket_allocator.sockets().lock())
                    .unwrap_or(default_timeout)
            };
            for socket in &closing {
                deadline = deadline.min(if socket.deadline <= start {
                    Duration::ZERO
                } else {
                    socket.deadline - start
                });
            }

            if deadline != Duration::ZERO {
                timer
                    .as_mut()
                    .reset(crate::foundation::time::Instant::now() + deadline.into());
                select! {
                    _ = &mut timer => {},
                    eof = receive(&mut async_iface, &mut recv_buf, &mut recv_scratch, max_burst_size, &metrics), if !inbound_closed => {
                        inbound_closed = eof;
                    }
                    _ = notify.notified() => {}
                    Some(socket) = closing_tcp.recv() => closing.push(socket),
                    _ = stopper.notified() => break,
                };
            }

            if !inbound_closed && recv_buf.len() < max_burst_size {
                recv_scratch.clear();
                let remaining = max_burst_size - recv_buf.len();
                let _ = async_iface.try_recv_batch(&mut recv_scratch, remaining);
                for item in recv_scratch.drain(..) {
                    match item {
                        Ok(packet) => recv_buf.push_back(packet),
                        Err(_) => {
                            metrics.rx_drops.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        }

        notify.clear();
        metrics.poll_cycles.fetch_add(1, Ordering::Relaxed);

        let now = Instant::now();
        let mut iface = iface.lock();
        let mut listeners = tcp_listeners.lock();
        let mut sockets = socket_allocator.sockets().lock();
        let recv_count = device.avaliable_recv_queue().min(recv_buf.len());
        if recv_count > 0 {
            metrics
                .rx_packets
                .fetch_add(recv_count as u64, Ordering::Relaxed);
        }
        let mut had_ingress_or_state_change = recv_count > 0;
        let mut listener_wakers = Vec::new();
        for packet in recv_buf.drain(..recv_count) {
            let listener_socket_added = if let Some((remote_endpoint, local_endpoint)) =
                tcp_syn_endpoints(&packet)
            {
                // Advance timers, reclaim stale pending sockets, and preserve packet
                // order before exposing a generic Listen socket.
                if iface.poll(now, &mut device, &mut sockets) == PollResult::SocketStateChanged {
                    had_ingress_or_state_change = true;
                }
                listener_wakers.extend(update_tcp_listeners(&mut listeners, &mut sockets));
                prepare_tcp_listener_socket(
                    remote_endpoint,
                    local_endpoint,
                    &mut listeners,
                    &mut sockets,
                    &socket_allocator,
                )
            } else {
                false
            };
            device.push_inbound_batch(std::iter::once(packet));
            if listener_socket_added {
                // Bind the generic Listen socket to this SYN before another packet
                // can be dispatched to it.
                if iface.poll_ingress_single(now, &mut device, &mut sockets)
                    == PollIngressSingleResult::SocketStateChanged
                {
                    had_ingress_or_state_change = true;
                }
                listener_wakers.extend(update_tcp_listeners(&mut listeners, &mut sockets));
            }
        }

        if iface.poll(now, &mut device, &mut sockets) == PollResult::SocketStateChanged {
            had_ingress_or_state_change = true;
        }
        listener_wakers.extend(update_tcp_listeners(&mut listeners, &mut sockets));

        if prepare_tcp_close(now, &closing, &mut sockets)
            && iface.poll(now, &mut device, &mut sockets) == PollResult::SocketStateChanged
        {
            had_ingress_or_state_change = true;
        }
        let mut index = 0;
        while index < closing.len() {
            let socket = sockets.get::<tcp::Socket>(*closing[index].handle);
            // Closed can still have an RST to dispatch. TIME-WAIT must also
            // remain available to acknowledge a retransmitted peer FIN.
            if socket.state() == tcp::State::Closed && socket.remote_endpoint().is_none() {
                closed.push(closing.swap_remove(index));
            } else {
                index += 1;
            }
        }

        // Only scan for Closed sockets when ingress packets arrived or smoltcp
        // reported a timer/socket state transition; skip the O(N) scan on idle ticks.
        if had_ingress_or_state_change {
            // wake up all closed sockets (smoltcp seems have a bug that it doesn't wake up closed sockets)
            let mut closed_aborts = 0u64;
            for (_, socket) in sockets.iter_mut() {
                if let Socket::Tcp(tcp) = socket
                    && tcp.state() == smoltcp::socket::tcp::State::Closed
                {
                    tcp.abort();
                    closed_aborts += 1;
                }
            }
            if closed_aborts > 0 {
                metrics
                    .closed_aborts
                    .fetch_add(closed_aborts, Ordering::Relaxed);
            }
        }
        drop(sockets);
        drop(listeners);
        drop(iface);
        for waker in listener_wakers {
            waker.wake();
        }
    }

    Ok(())
}

fn prepare_tcp_close(
    now: Instant,
    closing: &[ClosingTcpSocket],
    sockets: &mut SocketSet<'static>,
) -> bool {
    let mut changed = false;
    for entry in closing {
        let socket = sockets.get_mut::<tcp::Socket>(*entry.handle);
        // There is no application reader anymore. Keep the receive window
        // open so queued peer data cannot prevent its FIN from reaching us.
        if socket.can_recv() {
            let _ = socket.recv(|data| (data.len(), ()));
            changed = true;
        }
        // The normal TCP timeout measures inactivity, so ACKs can extend it.
        // A released application resource has an absolute teardown deadline.
        if now >= entry.deadline && socket.state() != tcp::State::Closed {
            socket.abort();
            changed = true;
        }
    }
    changed
}

impl Reactor {
    pub fn new(
        async_device: impl super::device::AsyncDevice,
        iface: Interface,
        device: BufferDevice,
        buffer_size: BufferSize,
        stopper: Arc<Notify>,
    ) -> (Self, impl Future<Output = io::Result<()>> + Send) {
        let iface = Arc::new(Mutex::new(iface));
        let notify = Arc::new(CoalescedNotifier::new());
        let metrics = Arc::new(ReactorMetrics::default());
        let socket_allocator = SocketAlloctor::new(buffer_size);
        let tcp_listeners = Arc::new(Mutex::new(TcpListenerRegistry::default()));
        let (closing_tx, closing_rx) = mpsc::unbounded_channel();
        let fut = run(
            async_device,
            iface.clone(),
            device,
            socket_allocator.clone(),
            tcp_listeners.clone(),
            closing_rx,
            notify.clone(),
            stopper,
            metrics.clone(),
        );

        (
            Reactor {
                notify,
                iface,
                socket_allocator,
                tcp_listeners,
                closing_tcp: closing_tx,
                metrics,
            },
            fut,
        )
    }
    pub fn get_socket<T: AnySocket<'static>>(
        &self,
        handle: SmolSocketHandle,
    ) -> MappedMutexGuard<'_, T> {
        MutexGuard::map(
            self.socket_allocator.sockets().lock(),
            |sockets: &mut smoltcp::iface::SocketSet<'_>| sockets.get_mut::<T>(handle),
        )
    }
    pub(super) fn close_tcp(
        &self,
        handle: OwnedSocketHandle,
        keep_alive: Box<dyn Send>,
        deadline: Instant,
    ) {
        self.get_socket::<tcp::Socket>(*handle).close();
        self.socket_allocator.mark_closing_tcp(*handle);
        // The receiver and all closing sockets belong to run(), so stopping
        // the reactor also releases them without a detached cleanup task.
        let _ = self.closing_tcp.send(ClosingTcpSocket {
            handle,
            deadline,
            _keep_alive: keep_alive,
        });
    }
    pub(super) fn abort_tcp(&self, handle: OwnedSocketHandle) {
        self.get_socket::<tcp::Socket>(*handle).abort();
        self.socket_allocator.mark_closing_tcp(*handle);
        let _ = self.closing_tcp.send(ClosingTcpSocket {
            handle,
            deadline: Instant::now() + Duration::from_secs(5),
            _keep_alive: Box::new(()),
        });
        self.notify();
    }
    pub fn context(&self) -> MappedMutexGuard<'_, Context> {
        MutexGuard::map(self.iface.lock(), |iface| iface.context())
    }
    pub fn socket_allocator(&self) -> &SocketAlloctor {
        &self.socket_allocator
    }
    pub(super) fn register_tcp_listener(
        &self,
        local_endpoint: IpEndpoint,
    ) -> io::Result<TcpListenerId> {
        let mut listeners = self.tcp_listeners.lock();
        if listeners
            .entries
            .iter()
            .any(|listener| listener.local_endpoint == local_endpoint)
        {
            return Err(io::ErrorKind::AddrInUse.into());
        }
        let id = TcpListenerId(listeners.next_id);
        listeners.next_id += 1;
        listeners.entries.push(TcpListenerEntry {
            id,
            local_endpoint,
            pending: Vec::new(),
            accept_waker: None,
        });
        Ok(id)
    }
    pub(super) fn poll_tcp_accept(
        &self,
        id: TcpListenerId,
        cx: &TaskContext<'_>,
    ) -> Poll<io::Result<(OwnedSocketHandle, IpEndpoint, IpEndpoint)>> {
        let mut listeners = self.tcp_listeners.lock();
        let Some(listener) = listeners
            .entries
            .iter_mut()
            .find(|listener| listener.id == id)
        else {
            return Poll::Ready(Err(io::ErrorKind::NotConnected.into()));
        };
        let mut sockets = self.socket_allocator.sockets().lock();
        let mut index = 0;
        while index < listener.pending.len() {
            let handle = listener.pending[index];
            let (state, endpoints) = {
                let socket = sockets.get::<tcp::Socket>(handle);
                (
                    socket.state(),
                    (socket.remote_endpoint(), socket.local_endpoint()),
                )
            };
            if matches!(state, tcp::State::Closed | tcp::State::Listen) {
                listener.pending.swap_remove(index);
                sockets.remove(handle);
                continue;
            }
            if tcp_listener_connection_ready(state) {
                let handle = listener.pending.swap_remove(index);
                let (Some(remote_endpoint), Some(local_endpoint)) = endpoints else {
                    sockets.remove(handle);
                    return Poll::Ready(Err(io::ErrorKind::NotConnected.into()));
                };
                drop(sockets);
                drop(listeners);
                return Poll::Ready(Ok((
                    self.socket_allocator.own_socket(handle),
                    remote_endpoint,
                    local_endpoint,
                )));
            }
            index += 1;
        }
        if listener
            .accept_waker
            .as_ref()
            .is_none_or(|waker| !waker.will_wake(cx.waker()))
        {
            listener.accept_waker = Some(cx.waker().clone());
        }
        Poll::Pending
    }
    pub(super) fn unregister_tcp_listener(&self, id: TcpListenerId) {
        let mut listeners = self.tcp_listeners.lock();
        let Some(index) = listeners
            .entries
            .iter()
            .position(|listener| listener.id == id)
        else {
            return;
        };
        let listener = listeners.entries.swap_remove(index);
        let mut sockets = self.socket_allocator.sockets().lock();
        for handle in listener.pending {
            sockets.remove(handle);
        }
    }
    #[cfg(test)]
    pub(super) fn tcp_listener_handles(&self, id: TcpListenerId) -> Vec<SmolSocketHandle> {
        self.tcp_listeners
            .lock()
            .entries
            .iter()
            .find(|listener| listener.id == id)
            .map(|listener| listener.pending.clone())
            .unwrap_or_default()
    }
    pub fn notify(&self) {
        // The externally driven WASI runtime can park immediately after a
        // socket enqueues work. Keep one permit when the reactor has not
        // reached its select yet; notify_waiters() would lose that edge.
        self.notify.notify();
    }
    #[allow(dead_code)]
    pub fn metrics(&self) -> &Arc<ReactorMetrics> {
        &self.metrics
    }
    pub fn iface(&self) -> &BufferInterface {
        &self.iface
    }
}

impl Drop for Reactor {
    fn drop(&mut self) {
        for (_, socket) in self.socket_allocator.sockets().lock().iter_mut() {
            if let Socket::Tcp(tcp) = socket {
                tcp.close()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration as StdDuration;

    #[tokio::test]
    async fn coalesced_notifier_deduplicates_until_cleared() {
        let notifier = CoalescedNotifier::new();
        assert!(!notifier.pending.load(Ordering::SeqCst));
        notifier.notify();
        assert!(notifier.pending.load(Ordering::SeqCst));
        notifier.notify();
        notifier.notify();

        tokio::time::timeout(StdDuration::from_millis(50), notifier.notified())
            .await
            .expect("first coalesced notification must wake");
        assert!(
            tokio::time::timeout(StdDuration::from_millis(10), notifier.notified())
                .await
                .is_err(),
            "coalesced notifications must produce only one wakeup before clear"
        );

        notifier.clear();
        assert!(!notifier.pending.load(Ordering::SeqCst));
        notifier.notify();
        assert!(notifier.pending.load(Ordering::SeqCst));
        tokio::time::timeout(StdDuration::from_millis(50), notifier.notified())
            .await
            .expect("clear must re-arm coalesced notification");
    }
}
