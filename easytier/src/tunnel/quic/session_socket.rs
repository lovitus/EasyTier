use std::{
    collections::VecDeque,
    fmt,
    io::{self, IoSliceMut},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, Waker},
};

use easytier_core::{
    config::MemoryTier,
    connectivity::transport::ConnectedUdpSession,
    socket::udp::{UdpSession, UdpSessionSocket},
};
use parking_lot::Mutex;
use quinn::{
    AsyncUdpSocket, UdpPoller,
    udp::{RecvMeta, Transmit},
};
use tokio::sync::Notify;
use tokio_util::task::AbortOnDropHandle;

#[allow(dead_code)]
const DATAGRAM_QUEUE_CAPACITY: usize =
    crate::common::memory_tier::quic_session_queue_capacity(MemoryTier::default_const());
const MAX_POOLED_BUF_CAP: usize = 64 * 1024;

struct ReceivedDatagram {
    payload: Vec<u8>,
    dst_ip: Option<std::net::IpAddr>,
}

struct RxRingState {
    datagrams: VecDeque<ReceivedDatagram>,
    free_bufs: Vec<Vec<u8>>,
    terminal_err: Option<io::Error>,
    closed: bool,
    rx_waker: Option<Waker>,
}

struct SharedRxState {
    inner: Mutex<RxRingState>,
    space_notify: Notify,
    queue_capacity: usize,
}

impl SharedRxState {
    fn new(queue_capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(RxRingState {
                datagrams: VecDeque::with_capacity(64),
                free_bufs: Vec::with_capacity(64),
                terminal_err: None,
                closed: false,
                rx_waker: None,
            }),
            space_notify: Notify::new(),
            queue_capacity,
        })
    }

    fn push_error_and_close(&self, err: io::Error) {
        let waker = {
            let mut state = self.inner.lock();
            if state.terminal_err.is_none() {
                state.terminal_err = Some(err);
            }
            state.closed = true;
            state.rx_waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

struct TxRingState {
    batches: VecDeque<Vec<Vec<u8>>>,
    free_bufs: Vec<Vec<u8>>,
    free_batches: Vec<Vec<Vec<u8>>>,
    closed: bool,
    writable_wakers: Vec<Waker>,
}

struct SharedTxState {
    inner: Mutex<TxRingState>,
    tx_notify: Notify,
    queue_capacity: usize,
}

impl SharedTxState {
    fn new(queue_capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(TxRingState {
                batches: VecDeque::with_capacity(64),
                free_bufs: Vec::with_capacity(64),
                free_batches: Vec::with_capacity(32),
                closed: false,
                writable_wakers: Vec::new(),
            }),
            tx_notify: Notify::new(),
            queue_capacity,
        })
    }

    fn close_and_wake(&self) {
        let wakers = {
            let mut state = self.inner.lock();
            state.closed = true;
            std::mem::take(&mut state.writable_wakers)
        };
        self.tx_notify.notify_waiters();
        for waker in wakers {
            waker.wake();
        }
    }
}

fn recycle_buf(pool: &mut Vec<Vec<u8>>, mut buf: Vec<u8>, max_pooled_bufs: usize) {
    if pool.len() < max_pooled_bufs && buf.capacity() <= MAX_POOLED_BUF_CAP {
        buf.clear();
        pool.push(buf);
    }
}

pub(crate) struct QuicUdpSessionSocket {
    _session: Arc<dyn UdpSessionSocket>,
    local_addr: std::net::SocketAddr,
    peer_addr: std::net::SocketAddr,
    max_pooled_bufs: usize,
    rx: Arc<SharedRxState>,
    tx: Arc<SharedTxState>,
    _recv_task: AbortOnDropHandle<()>,
    _send_task: AbortOnDropHandle<()>,
    _session_guard: Box<dyn Send + Sync>,
}

impl fmt::Debug for QuicUdpSessionSocket {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("QuicUdpSessionSocket")
            .field("local_addr", &self.local_addr)
            .field("peer_addr", &self.peer_addr)
            .finish_non_exhaustive()
    }
}

impl QuicUdpSessionSocket {
    #[allow(dead_code)]
    pub(crate) fn new(connected: ConnectedUdpSession) -> io::Result<Self> {
        Self::new_with_tier(connected, crate::common::memory_tier::host_memory_tier())
    }

    pub(crate) fn new_with_tier(
        connected: ConnectedUdpSession,
        tier: MemoryTier,
    ) -> io::Result<Self> {
        let (session, session_guard) = connected.into_parts();
        Self::from_session_with_tier(Arc::new(session), session_guard, tier)
    }

    #[allow(dead_code)]
    pub(crate) fn from_accepted<T>(session: UdpSession, session_guard: T) -> io::Result<Self>
    where
        T: Send + Sync + 'static,
    {
        Self::from_accepted_with_tier(
            session,
            session_guard,
            crate::common::memory_tier::host_memory_tier(),
        )
    }

    pub(crate) fn from_accepted_with_tier<T>(
        session: UdpSession,
        session_guard: T,
        tier: MemoryTier,
    ) -> io::Result<Self>
    where
        T: Send + Sync + 'static,
    {
        Self::from_session_with_tier(Arc::new(session), Box::new(session_guard), tier)
    }

    #[cfg(test)]
    pub(crate) fn from_session(
        session: Arc<dyn UdpSessionSocket>,
        session_guard: Box<dyn Send + Sync>,
    ) -> io::Result<Self> {
        Self::from_session_with_tier(session, session_guard, MemoryTier::default())
    }

    fn from_session_with_tier(
        session: Arc<dyn UdpSessionSocket>,
        session_guard: Box<dyn Send + Sync>,
        tier: MemoryTier,
    ) -> io::Result<Self> {
        let (max_pooled_bufs, max_pooled_batches) =
            crate::common::memory_tier::quic_session_pool_limits(tier);
        let queue_capacity = crate::common::memory_tier::quic_session_queue_capacity(tier);
        let local_addr = session.local_addr()?;
        let peer_addr = session.peer_addr()?;
        let rx = SharedRxState::new(queue_capacity);
        let tx = SharedTxState::new(queue_capacity);

        let recv_session = session.clone();
        let recv_rx = rx.clone();
        let recv_task = AbortOnDropHandle::new(tokio::spawn(async move {
            let mut buffer = vec![0; 64 * 1024];
            loop {
                match recv_session.recv_with_meta(&mut buffer).await {
                    Ok((length, meta)) => loop {
                        let waker_or_wait = {
                            let mut state = recv_rx.inner.lock();
                            if state.closed {
                                return;
                            }
                            if state.datagrams.len() < recv_rx.queue_capacity {
                                let mut payload = state
                                    .free_bufs
                                    .pop()
                                    .unwrap_or_else(|| Vec::with_capacity(length.max(2048)));
                                payload.clear();
                                payload.extend_from_slice(&buffer[..length]);
                                state.datagrams.push_back(ReceivedDatagram {
                                    payload,
                                    dst_ip: meta.dst_ip,
                                });
                                Ok(state.rx_waker.take())
                            } else {
                                Err(())
                            }
                        };
                        match waker_or_wait {
                            Ok(Some(waker)) => {
                                waker.wake();
                                break;
                            }
                            Ok(None) => break,
                            Err(()) => recv_rx.space_notify.notified().await,
                        }
                    },
                    Err(error) => {
                        recv_rx.push_error_and_close(error);
                        break;
                    }
                }
            }
        }));

        let send_session = session.clone();
        let send_tx = tx.clone();
        let send_rx = rx.clone();
        let send_task = AbortOnDropHandle::new(tokio::spawn(async move {
            loop {
                let maybe_batch = {
                    let mut state = send_tx.inner.lock();
                    if let Some(batch) = state.batches.pop_front() {
                        let wakers = std::mem::take(&mut state.writable_wakers);
                        drop(state);
                        for waker in wakers {
                            waker.wake();
                        }
                        Some(batch)
                    } else if state.closed {
                        break;
                    } else {
                        None
                    }
                };
                let Some(mut batch) = maybe_batch else {
                    send_tx.tx_notify.notified().await;
                    continue;
                };

                for datagram in &batch {
                    match send_session.send(datagram).await {
                        Ok(length) if length == datagram.len() => {}
                        Ok(_) => {
                            send_tx.close_and_wake();
                            send_rx.push_error_and_close(io::Error::new(
                                io::ErrorKind::WriteZero,
                                "QUIC UDP session partially sent a datagram",
                            ));
                            return;
                        }
                        Err(error) => {
                            send_tx.close_and_wake();
                            send_rx.push_error_and_close(error);
                            return;
                        }
                    }
                }

                let mut state = send_tx.inner.lock();
                for buf in batch.drain(..) {
                    recycle_buf(&mut state.free_bufs, buf, max_pooled_bufs);
                }
                if state.free_batches.len() < max_pooled_batches {
                    state.free_batches.push(batch);
                }
            }
        }));

        Ok(Self {
            _session: session,
            local_addr,
            peer_addr,
            max_pooled_bufs,
            rx,
            tx,
            _recv_task: recv_task,
            _send_task: send_task,
            _session_guard: session_guard,
        })
    }

    pub(crate) fn peer_addr(&self) -> std::net::SocketAddr {
        self.peer_addr
    }

    fn send_batch(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        if transmit.destination != self.peer_addr {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!(
                    "QUIC UDP session is connected to {}, not {}",
                    self.peer_addr, transmit.destination
                ),
            ));
        }
        if matches!(transmit.segment_size, Some(0)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "QUIC segment size cannot be zero",
            ));
        }

        {
            let mut state = self.tx.inner.lock();
            if state.closed {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "QUIC UDP session closed",
                ));
            }
            if state.batches.len() >= self.tx.queue_capacity {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "QUIC send queue full",
                ));
            }

            let mut batch = state.free_batches.pop().unwrap_or_default();
            batch.clear();
            match transmit.segment_size {
                Some(segment_size) => {
                    for chunk in transmit.contents.chunks(segment_size) {
                        let mut buf = state
                            .free_bufs
                            .pop()
                            .unwrap_or_else(|| Vec::with_capacity(chunk.len().max(2048)));
                        buf.clear();
                        buf.extend_from_slice(chunk);
                        batch.push(buf);
                    }
                }
                None => {
                    let mut buf = state
                        .free_bufs
                        .pop()
                        .unwrap_or_else(|| Vec::with_capacity(transmit.contents.len().max(2048)));
                    buf.clear();
                    buf.extend_from_slice(transmit.contents);
                    batch.push(buf);
                }
            }
            state.batches.push_back(batch);
        }

        self.tx.tx_notify.notify_one();
        Ok(())
    }
}

struct QuicUdpSessionPoller {
    tx: Arc<SharedTxState>,
}

impl fmt::Debug for QuicUdpSessionPoller {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("QuicUdpSessionPoller")
            .finish_non_exhaustive()
    }
}

impl UdpPoller for QuicUdpSessionPoller {
    fn poll_writable(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut state = self.tx.inner.lock();
        if state.closed {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "QUIC UDP session closed",
            )));
        }
        if state.batches.len() < self.tx.queue_capacity {
            return Poll::Ready(Ok(()));
        }
        let waker = context.waker();
        if !state
            .writable_wakers
            .iter()
            .any(|existing| existing.will_wake(waker))
        {
            state.writable_wakers.push(waker.clone());
        }
        Poll::Pending
    }
}

impl AsyncUdpSocket for QuicUdpSessionSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(QuicUdpSessionPoller {
            tx: self.tx.clone(),
        })
    }

    fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        self.send_batch(transmit)
    }

    fn poll_recv(
        &self,
        context: &mut Context<'_>,
        buffers: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        if buffers.is_empty() || meta.is_empty() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "QUIC UDP recv buffers are empty",
            )));
        }

        let max_batch = buffers.len().min(meta.len());
        let mut filled = 0usize;
        let mut popped = 0usize;
        let result = {
            let mut state = self.rx.inner.lock();
            while filled < max_batch {
                let Some(datagram) = state.datagrams.pop_front() else {
                    break;
                };
                popped += 1;
                if buffers[filled].len() < datagram.payload.len() {
                    tracing::debug!(
                        payload_len = datagram.payload.len(),
                        recv_buf_len = buffers[filled].len(),
                        peer_addr = ?self.peer_addr,
                        "drop oversized QUIC UDP session datagram"
                    );
                    recycle_buf(&mut state.free_bufs, datagram.payload, self.max_pooled_bufs);
                    continue;
                }
                buffers[filled][..datagram.payload.len()].copy_from_slice(&datagram.payload);
                meta[filled] = RecvMeta {
                    addr: self.peer_addr,
                    len: datagram.payload.len(),
                    stride: datagram.payload.len(),
                    ecn: None,
                    dst_ip: datagram.dst_ip,
                };
                recycle_buf(&mut state.free_bufs, datagram.payload, self.max_pooled_bufs);
                filled += 1;
            }

            if filled > 0 {
                Ok(filled)
            } else if let Some(error) = state.terminal_err.take() {
                Err(error)
            } else if state.closed {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "QUIC UDP session closed",
                ))
            } else {
                state.rx_waker = Some(context.waker().clone());
                drop(state);
                if popped > 0 {
                    self.rx.space_notify.notify_one();
                }
                return Poll::Pending;
            }
        };

        if popped > 0 {
            self.rx.space_notify.notify_one();
        }
        Poll::Ready(result)
    }

    fn local_addr(&self) -> io::Result<std::net::SocketAddr> {
        Ok(self.local_addr)
    }

    fn may_fragment(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use std::task::{RawWaker, RawWakerVTable};

    use super::*;

    fn noop_waker() -> Waker {
        unsafe fn clone(_: *const ()) -> RawWaker {
            RawWaker::new(std::ptr::null(), &VTABLE)
        }
        unsafe fn noop(_: *const ()) {}
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
        unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
    }

    #[test]
    fn poller_waits_without_boxing_and_wakes_when_tx_ring_drains() {
        let tx = SharedTxState::new(DATAGRAM_QUEUE_CAPACITY);
        {
            let mut state = tx.inner.lock();
            for _ in 0..DATAGRAM_QUEUE_CAPACITY {
                state.batches.push_back(vec![vec![1, 2, 3]]);
            }
        }

        let mut poller = Box::pin(QuicUdpSessionPoller { tx: tx.clone() });
        let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let woken_flag = woken.clone();
        let waker = futures::task::waker(Arc::new(FlagWaker(woken_flag)));
        let mut cx = Context::from_waker(&waker);

        assert!(matches!(
            poller.as_mut().poll_writable(&mut cx),
            Poll::Pending
        ));
        assert!(!woken.load(std::sync::atomic::Ordering::Relaxed));

        let wakers = {
            let mut state = tx.inner.lock();
            state.batches.pop_front();
            std::mem::take(&mut state.writable_wakers)
        };
        for w in wakers {
            w.wake();
        }
        assert!(woken.load(std::sync::atomic::Ordering::Relaxed));

        let noop = noop_waker();
        let mut noop_cx = Context::from_waker(&noop);
        assert!(matches!(
            poller.as_mut().poll_writable(&mut noop_cx),
            Poll::Ready(Ok(()))
        ));
    }

    struct FlagWaker(Arc<std::sync::atomic::AtomicBool>);

    impl futures::task::ArcWake for FlagWaker {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn poll_recv_batches_multiple_datagrams_and_recycles_buffers() {
        use std::net::SocketAddr;

        struct MockUdpSessionSocket {
            local: SocketAddr,
            peer: SocketAddr,
            rx: Mutex<VecDeque<Vec<u8>>>,
            notify: Notify,
        }

        #[async_trait::async_trait]
        impl UdpSessionSocket for MockUdpSessionSocket {
            fn kind(&self) -> easytier_core::socket::udp::UdpSessionKind {
                easytier_core::socket::udp::UdpSessionKind::Quic
            }

            fn local_addr(&self) -> io::Result<SocketAddr> {
                Ok(self.local)
            }

            fn peer_addr(&self) -> io::Result<SocketAddr> {
                Ok(self.peer)
            }

            async fn send(&self, data: &[u8]) -> io::Result<usize> {
                Ok(data.len())
            }

            async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
                loop {
                    if let Some(pkt) = self.rx.lock().pop_front() {
                        buf[..pkt.len()].copy_from_slice(&pkt);
                        return Ok(pkt.len());
                    }
                    self.notify.notified().await;
                }
            }
        }

        let mock = Arc::new(MockUdpSessionSocket {
            local: "127.0.0.1:40000".parse().unwrap(),
            peer: "198.51.100.5:11012".parse().unwrap(),
            rx: Mutex::new(VecDeque::from([
                b"pkt-one".to_vec(),
                b"pkt-two".to_vec(),
                b"pkt-three".to_vec(),
            ])),
            notify: Notify::new(),
        });

        let sock = QuicUdpSessionSocket::from_session(mock, Box::new(())).unwrap();
        // Wait briefly for recv_task to drain all 3 packets into the RX ring.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if sock.rx.inner.lock().datagrams.len() == 3 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        let mut b0 = [0u8; 64];
        let mut b1 = [0u8; 64];
        let mut meta = [RecvMeta::default(); 2];
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        let count1 = {
            let mut bufs = [IoSliceMut::new(&mut b0), IoSliceMut::new(&mut b1)];
            match sock.poll_recv(&mut cx, &mut bufs, &mut meta) {
                Poll::Ready(Ok(n)) => n,
                other => panic!("expected Ready(Ok(2)), got {other:?}"),
            }
        };
        assert_eq!(count1, 2);
        assert_eq!(&b0[..meta[0].len], b"pkt-one");
        assert_eq!(&b1[..meta[1].len], b"pkt-two");
        assert_eq!(sock.rx.inner.lock().free_bufs.len(), 2);

        let count2 = {
            let mut bufs = [IoSliceMut::new(&mut b0), IoSliceMut::new(&mut b1)];
            match sock.poll_recv(&mut cx, &mut bufs, &mut meta) {
                Poll::Ready(Ok(n)) => n,
                other => panic!("expected Ready(Ok(1)), got {other:?}"),
            }
        };
        assert_eq!(count2, 1);
        assert_eq!(&b0[..meta[0].len], b"pkt-three");
        assert_eq!(sock.rx.inner.lock().free_bufs.len(), 3);
    }

    #[tokio::test]
    async fn poll_recv_notifies_space_notify_when_discarding_oversized_datagrams() {
        use std::net::SocketAddr;

        struct IdleUdpSessionSocket {
            local: SocketAddr,
            peer: SocketAddr,
        }

        #[async_trait::async_trait]
        impl UdpSessionSocket for IdleUdpSessionSocket {
            fn kind(&self) -> easytier_core::socket::udp::UdpSessionKind {
                easytier_core::socket::udp::UdpSessionKind::Quic
            }

            fn local_addr(&self) -> io::Result<SocketAddr> {
                Ok(self.local)
            }

            fn peer_addr(&self) -> io::Result<SocketAddr> {
                Ok(self.peer)
            }

            async fn send(&self, data: &[u8]) -> io::Result<usize> {
                Ok(data.len())
            }

            async fn recv(&self, _buf: &mut [u8]) -> io::Result<usize> {
                std::future::pending().await
            }
        }

        let sock = QuicUdpSessionSocket::from_session(
            Arc::new(IdleUdpSessionSocket {
                local: "127.0.0.1:10001".parse().unwrap(),
                peer: "127.0.0.1:10002".parse().unwrap(),
            }),
            Box::new(()),
        )
        .unwrap();
        {
            let mut state = sock.rx.inner.lock();
            state.datagrams.push_back(ReceivedDatagram {
                payload: vec![0xab; 128],
                dst_ip: None,
            });
        }

        let space_wait = sock.rx.space_notify.notified();
        tokio::pin!(space_wait);
        // Enable waiter before poll_recv discards the oversized datagram.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1), &mut space_wait)
                .await
                .is_err()
        );

        let mut small_buf = [0u8; 32];
        let mut meta = [RecvMeta::default(); 1];
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        {
            let mut bufs = [IoSliceMut::new(&mut small_buf)];
            assert!(matches!(
                sock.poll_recv(&mut cx, &mut bufs, &mut meta),
                Poll::Pending
            ));
        }

        tokio::time::timeout(std::time::Duration::from_millis(200), &mut space_wait)
            .await
            .expect("poll_recv must notify space_notify even when discarding oversized datagrams");
    }
}
