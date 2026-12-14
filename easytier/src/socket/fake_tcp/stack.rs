//! A minimum, userspace TCP based datagram stack
//!
//! # Overview
//!
//! `fake-tcp` is a reusable library that implements a minimum TCP stack in
//! user space using the Tun interface. It allows programs to send datagrams
//! as if they are part of a TCP connection. `fake-tcp` has been tested to
//! be able to pass through a variety of NAT and stateful firewalls while
//! fully preserves certain desirable behavior such as out of order delivery
//! and no congestion/flow controls.
//!
//! # Core Concepts
//!
//! The core of the `fake-tcp` crate compose of two structures. [`Stack`] and
//! [`Socket`].
//!
//! ## [`Stack`]
//!
//! [`Stack`] represents a virtual TCP stack that operates at
//! Layer 3. It is responsible for:
//!
//! * TCP active and passive open and handshake
//! * `RST` handling
//! * Interact with the Tun interface at Layer 3
//! * Distribute incoming datagrams to corresponding [`Socket`]
//!
//! ## [`Socket`]
//!
//! [`Socket`] represents a TCP connection. It registers the identifying
//! tuple `(src_ip, src_port, dest_ip, dest_port)` inside the [`Stack`] so
//! so that incoming packets can be distributed to the right [`Socket`] with
//! using a channel. It is also what the client should use for
//! sending/receiving datagrams.
//!
//! # Examples
//!
//! Please see [`client.rs`](https://github.com/dndx/phantun/blob/main/phantun/src/bin/client.rs)
//! and [`server.rs`](https://github.com/dndx/phantun/blob/main/phantun/src/bin/server.rs) files
//! from the `phantun` crate for how to use this library in client/server mode, respectively.

use super::packet::*;
use bytes::{Bytes, BytesMut};
use crossbeam::atomic::AtomicCell;
use std::collections::{HashMap, VecDeque};
use std::fmt;
#[cfg(test)]
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, AtomicU32, Ordering},
};
use std::time::{Duration as StdDuration, Instant as StdInstant};
use tokio::sync::broadcast;
use tokio::time;
use tokio_util::task::AbortOnDropHandle;
use tracing::{error, info, trace, warn};

const TIMEOUT: time::Duration = time::Duration::from_secs(1);
const MPMC_BUFFER_LEN: usize = 512;
const EARLY_PACKET_TTL: StdDuration = StdDuration::from_secs(5);
const MAX_EARLY_PACKET_TUPLES: usize = 64;
const MAX_EARLY_PACKETS_PER_TUPLE: usize = 8;
const MAX_SEQ_ACK_ADVANCE: u32 = 16 * 1024 * 1024;
#[cfg(test)]
const TCP_OPTION_END: u8 = 0;
#[cfg(test)]
const TCP_OPTION_NOP: u8 = 1;
#[cfg(test)]
const TCP_OPTION_SACK: u8 = 5;

#[cfg(test)]
struct TcpOptionIter<'a> {
    remaining: &'a [u8],
}

#[cfg(test)]
impl<'a> TcpOptionIter<'a> {
    fn new(options: &'a [u8]) -> Self {
        Self { remaining: options }
    }
}

#[cfg(test)]
impl<'a> Iterator for TcpOptionIter<'a> {
    type Item = (u8, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let kind = *self.remaining.first()?;
        if kind == TCP_OPTION_END {
            self.remaining = &[];
            return None;
        }
        if kind == TCP_OPTION_NOP {
            self.remaining = &self.remaining[1..];
            return Some((kind, &[]));
        }
        let Some(&length) = self.remaining.get(1) else {
            self.remaining = &[];
            return None;
        };
        let length = usize::from(length);
        if length < 2 || length > self.remaining.len() {
            self.remaining = &[];
            return None;
        }
        let payload = &self.remaining[2..length];
        self.remaining = &self.remaining[length..];
        Some((kind, payload))
    }
}

#[async_trait::async_trait]
pub trait Tun: Send + Sync + 'static {
    async fn recv(&self, packet: &mut BytesMut) -> Result<usize, std::io::Error>;
    fn try_send(&self, packet: &Bytes) -> Result<(), std::io::Error>;
    fn driver_type(&self) -> &'static str;
}

#[derive(Hash, Eq, PartialEq, Clone, Debug)]
struct AddrTuple {
    local_addr: SocketAddr,
    remote_addr: SocketAddr,
}

impl AddrTuple {
    fn new(local_addr: SocketAddr, remote_addr: SocketAddr) -> AddrTuple {
        AddrTuple {
            local_addr,
            remote_addr,
        }
    }
}

#[derive(Default)]
struct StackState {
    tuples: HashMap<AddrTuple, flume::Sender<Bytes>>,
    early_packets: HashMap<AddrTuple, VecDeque<(StdInstant, Bytes)>>,
    closed: bool,
}

impl StackState {
    fn prune_expired_early_packets(&mut self, now: StdInstant) {
        self.early_packets.retain(|_, queue| {
            while let Some((ts, _)) = queue.front() {
                if now.saturating_duration_since(*ts) > EARLY_PACKET_TTL {
                    queue.pop_front();
                } else {
                    break;
                }
            }
            !queue.is_empty()
        });
    }

    fn buffer_early_packet(&mut self, tuple: AddrTuple, packet: Bytes) {
        if self.closed {
            return;
        }
        let now = StdInstant::now();
        self.prune_expired_early_packets(now);
        if !self.early_packets.contains_key(&tuple)
            && self.early_packets.len() >= MAX_EARLY_PACKET_TUPLES
            && let Some(oldest_key) = self
                .early_packets
                .iter()
                .min_by_key(|(_, queue)| queue.front().map(|(ts, _)| *ts).unwrap_or(now))
                .map(|(key, _)| key.clone())
        {
            self.early_packets.remove(&oldest_key);
        }
        let queue = self.early_packets.entry(tuple).or_default();
        while queue.len() >= MAX_EARLY_PACKETS_PER_TUPLE {
            queue.pop_front();
        }
        queue.push_back((now, packet));
    }

    fn take_early_packets(&mut self, tuple: &AddrTuple) -> Vec<Bytes> {
        let now = StdInstant::now();
        let Some(mut queue) = self.early_packets.remove(tuple) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(queue.len());
        while let Some((ts, pkt)) = queue.pop_front() {
            if now.saturating_duration_since(ts) <= EARLY_PACKET_TTL {
                out.push(pkt);
            }
        }
        out
    }
}

struct Shared {
    state: RwLock<StackState>,
    tun: Arc<dyn Tun>,
    tuples_purge: broadcast::Sender<AddrTuple>,
}

impl Shared {
    fn is_closed(&self) -> bool {
        self.state.read().unwrap().closed
    }

    fn mark_closed_and_clear_tuples(&self) -> usize {
        let mut state = self.state.write().unwrap();
        state.closed = true;
        let len = state.tuples.len();
        state.tuples.clear();
        state.early_packets.clear();
        len
    }
}

pub struct Stack {
    shared: Arc<Shared>,
    local_mac: MacAddr,
    reader_task: AbortOnDropHandle<()>,
}

#[derive(Hash, Eq, PartialEq, Clone, Copy, Debug)]
pub enum State {
    Idle,
    SynSent,
    Established,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FakeTcpTrySendError {
    WouldBlock,
    Closed,
}

pub struct Socket {
    shared: Arc<Shared>,
    tun: Arc<dyn Tun>,
    incoming: flume::Receiver<Bytes>,
    local_addr: SocketAddr,
    remote_addr: SocketAddr,
    local_mac: MacAddr,
    remote_mac: AtomicCell<Option<MacAddr>>,
    seq: AtomicU32,
    ack: AtomicU32,
    last_ack: AtomicU32,
    seq_initialized: AtomicBool,
    ack_initialized: AtomicBool,
    state: AtomicCell<State>,
}

/// A socket that represents a unique TCP connection between a server and client.
///
/// The `Socket` object itself satisfies `Sync` and `Send`, which means it can
/// be safely called within an async future.
///
/// To close a TCP connection that is no longer needed, simply drop this object
/// out of scope.
impl Socket {
    #[allow(clippy::too_many_arguments)]
    fn new(
        shared: Arc<Shared>,
        tun: Arc<dyn Tun>,
        local_addr: SocketAddr,
        remote_addr: SocketAddr,
        local_mac: MacAddr,
        remote_mac: Option<MacAddr>,
        ack: Option<u32>,
        state: State,
    ) -> (Socket, flume::Sender<Bytes>) {
        let (incoming_tx, incoming_rx) = flume::bounded(MPMC_BUFFER_LEN);

        (
            Socket {
                shared,
                tun,
                incoming: incoming_rx,
                local_addr,
                remote_addr,
                local_mac,
                remote_mac: AtomicCell::new(remote_mac),
                seq: AtomicU32::new(0),
                ack: AtomicU32::new(ack.unwrap_or(0)),
                last_ack: AtomicU32::new(ack.unwrap_or(0)),
                seq_initialized: AtomicBool::new(false),
                ack_initialized: AtomicBool::new(false),
                state: AtomicCell::new(state),
            },
            incoming_tx,
        )
    }

    pub(super) fn incoming_stream(&self) -> flume::r#async::RecvStream<'static, Bytes> {
        self.incoming.clone().into_stream()
    }

    pub(super) fn state_is_idle(&self) -> bool {
        self.state.load() == State::Idle
    }

    fn build_tcp_packet(&self, flags: u8, payload: Option<&[u8]>) -> Bytes {
        let ack = self.ack.load(Ordering::Relaxed);
        self.last_ack.store(ack, Ordering::Relaxed);

        build_tcp_packet(
            self.local_mac,
            self.remote_mac.load().unwrap_or_default(),
            self.local_addr,
            self.remote_addr,
            self.seq.load(Ordering::Relaxed),
            ack,
            flags,
            payload,
        )
    }

    /// Sends a datagram to the other end.
    ///
    /// This method takes `&self`, and it can be called safely by multiple threads
    /// at the same time.
    ///
    /// Returns `WouldBlock` on transient driver backpressure without advancing `seq`,
    /// or `Closed` when the socket or underlying TUN device is closed.
    pub fn try_send(&self, payload: &[u8]) -> Result<(), FakeTcpTrySendError> {
        match self.state.load() {
            State::Established => {
                let buf = self.build_tcp_packet(TCP_FLAG_ACK, Some(payload));
                match self.tun.try_send(&buf) {
                    Ok(()) => {
                        self.seq.fetch_add(payload.len() as u32, Ordering::Relaxed);
                        self.seq_initialized.store(true, Ordering::Release);
                        Ok(())
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) || is_transient_send_os_error(&err) =>
                    {
                        Err(FakeTcpTrySendError::WouldBlock)
                    }
                    Err(err) => {
                        tracing::debug!(?err, "FakeTCP tun try_send failed");
                        Err(FakeTcpTrySendError::Closed)
                    }
                }
            }
            State::Idle | State::SynSent => Err(FakeTcpTrySendError::Closed),
        }
    }

    pub fn close(&self) {
        if self.state.load() != State::Idle {
            let buf = self.build_tcp_packet(TCP_FLAG_RST, None);
            let _ = self.tun.try_send(&buf);
            self.state.store(State::Idle);
        }
    }

    pub(super) fn process_established_packet(
        &self,
        raw_buf: &Bytes,
        buf: &mut BytesMut,
    ) -> Option<usize> {
        let Some((src_mac, dst_mac, _v4_packet, tcp_packet)) = parse_ip_packet(raw_buf) else {
            trace!("Dropping malformed fake tcp packet for established socket");
            return Some(0);
        };

        tracing::trace!(
            "Socket received TCP packet from {}({:?}) to {}({:?}): {:?}",
            self.remote_addr,
            src_mac,
            self.local_addr,
            dst_mac,
            tcp_packet
        );

        self.remote_mac.store(Some(src_mac));

        if tcp_packet.rst() {
            info!("Connection {} reset by peer", self);
            self.state.store(State::Idle);
            return None;
        }

        if tcp_packet.ack() && tcp_packet.payload().is_empty() {
            let incoming_ack = tcp_packet.ack_number().0 as u32;
            if !self.seq_initialized.swap(true, Ordering::AcqRel) {
                self.seq.store(incoming_ack, Ordering::Relaxed);
            } else {
                let cur_seq = self.seq.load(Ordering::Relaxed);
                let delta = incoming_ack.wrapping_sub(cur_seq);
                if delta > 0 && delta <= MAX_SEQ_ACK_ADVANCE {
                    self.seq.store(incoming_ack, Ordering::Relaxed);
                }
            }
        }

        let payload = tcp_packet.payload();

        let new_ack = (tcp_packet.seq_number().0 as u32).wrapping_add(payload.len() as u32);
        if !self.ack_initialized.swap(true, Ordering::AcqRel) {
            self.ack.store(new_ack, Ordering::Relaxed);
        } else {
            let cur_ack = self.ack.load(Ordering::Relaxed);
            let delta = new_ack.wrapping_sub(cur_ack);
            if delta > 0 && delta <= MAX_SEQ_ACK_ADVANCE {
                self.ack.store(new_ack, Ordering::Relaxed);
            }
        }

        if payload.is_empty() {
            return Some(0);
        }

        buf.extend_from_slice(payload);
        Some(payload.len())
    }

    /// Attempt to receive a datagram from the other end.
    ///
    /// This method takes `&self`, and it can be called safely by multiple threads
    /// at the same time.
    ///
    /// A return of `None` means the TCP connection is broken
    /// and this socket must be closed.
    pub async fn recv(&self, buf: &mut BytesMut) -> Option<usize> {
        tracing::trace!(
            "Socket recv called, local_addr: {:?}, remote_addr: {:?}",
            self.local_addr,
            self.remote_addr
        );
        loop {
            match self.state.load() {
                State::Established => {
                    let Ok(raw_buf) = self.incoming.recv_async().await else {
                        info!("Connection {} recv error", self);
                        return None;
                    };

                    match self.process_established_packet(&raw_buf, buf) {
                        Some(0) => continue,
                        other => return other,
                    }
                }
                State::SynSent => {
                    let Ok(Ok(buf)) = time::timeout(TIMEOUT, self.incoming.recv_async()).await
                    else {
                        info!("Waiting for client SYN + ACK timed out");
                        return None;
                    };
                    let Some((src_mac, _dst_mac, _v4_packet, tcp_packet)) = parse_ip_packet(&buf)
                    else {
                        trace!("Dropping malformed fake tcp packet during handshake");
                        continue;
                    };

                    if tcp_packet.rst() {
                        tracing::trace!("Connection {} reset by peer", self);
                        self.state.store(State::Idle);
                        return None;
                    }

                    if tcp_packet.syn() && tcp_packet.ack() {
                        // found our SYN + ACK
                        self.seq
                            .store(tcp_packet.ack_number().0 as u32, Ordering::Relaxed);
                        self.seq_initialized.store(true, Ordering::Release);
                        self.ack.store(
                            (tcp_packet.seq_number().0 as u32).wrapping_add(1),
                            Ordering::Relaxed,
                        );
                        self.ack_initialized.store(true, Ordering::Release);
                        self.remote_mac.store(Some(src_mac));
                        self.state.store(State::Established);
                        return Some(0);
                    }
                }

                State::Idle => return None,
            }
        }
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }
}

fn is_transient_send_os_error(err: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(
            err.raw_os_error(),
            Some(nix::libc::ENOBUFS | nix::libc::EAGAIN)
        )
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

impl Drop for Socket {
    /// Drop the socket and close the TCP connection
    fn drop(&mut self) {
        let tuple = AddrTuple::new(self.local_addr, self.remote_addr);
        // dissociates ourself from the dispatch map
        let (removed, closed) = {
            let mut state = self.shared.state.write().unwrap();
            (state.tuples.remove(&tuple).is_some(), state.closed)
        };
        if !removed {
            if closed {
                trace!(?tuple, "Fake TCP tuple already removed after stack closed");
            } else {
                warn!(?tuple, "Fake TCP tuple missing while dropping socket");
            }
        }
        // purge cache
        let _ = self.shared.tuples_purge.send(tuple);

        let buf = build_tcp_packet(
            self.local_mac,
            self.remote_mac.load().unwrap_or_default(),
            self.local_addr,
            self.remote_addr,
            self.seq.load(Ordering::Relaxed),
            0,
            TCP_FLAG_RST,
            None,
        );
        if let Err(e) = self.tun.try_send(&buf) {
            warn!("Unable to send RST to remote end: {}", e);
        }

        info!("Fake TCP connection to {} closed", self);
    }
}

impl fmt::Display for Socket {
    /// User-friendly string representation of the socket
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "(Fake TCP connection from {} to {})",
            self.local_addr, self.remote_addr
        )
    }
}

/// A userspace TCP state machine
impl Stack {
    /// Create a new stack, `tun` is an array of [`Tun`](tokio_tun::Tun).
    /// When more than one [`Tun`](tokio_tun::Tun) object is passed in, same amount
    /// of reader will be spawned later. This allows user to utilize the performance
    /// benefit of Multiqueue Tun support on machines with SMP.
    pub fn new(tun: Arc<dyn Tun>, local_mac: Option<MacAddr>) -> Stack {
        let (tuples_purge_tx, _tuples_purge_rx) = broadcast::channel(16);
        let shared = Arc::new(Shared {
            state: RwLock::new(StackState::default()),
            tun: tun.clone(),
            tuples_purge: tuples_purge_tx.clone(),
        });

        let t = tokio::spawn(Stack::reader_task(
            tun,
            shared.clone(),
            tuples_purge_tx.subscribe(),
        ));

        Stack {
            shared,
            local_mac: local_mac.unwrap_or_default(),
            reader_task: AbortOnDropHandle::new(t),
        }
    }

    /// Returns the driver type of the stack.
    pub fn driver_type(&self) -> &'static str {
        self.shared.tun.driver_type()
    }

    pub fn is_closed(&self) -> bool {
        self.shared.is_closed() || self.reader_task.is_finished()
    }

    pub fn try_alloc_established_socket(
        &self,
        local_addr: SocketAddr,
        remote_addr: SocketAddr,
        state: State,
    ) -> Option<Socket> {
        let tuple = AddrTuple::new(local_addr, remote_addr);
        let mut stack_state = self.shared.state.write().unwrap();
        if stack_state.closed || self.reader_task.is_finished() {
            stack_state.closed = true;
            warn!(
                ?tuple,
                "fake_tcp stack is closed, refusing to allocate socket"
            );
            return None;
        }
        let (sock, incoming) = Socket::new(
            self.shared.clone(),
            // self.shared.tun.choose(&mut rng).unwrap().clone(),
            self.shared.tun.clone(), // Simplification: just use the first tun
            local_addr,
            remote_addr,
            self.local_mac,
            None,
            Some(0), // Initial ACK
            state,
        );
        if state == State::Established {
            for pkt in stack_state.take_early_packets(&tuple) {
                let _ = incoming.try_send(pkt);
            }
        }
        assert!(stack_state.tuples.insert(tuple, incoming).is_none());
        Some(sock)
    }

    async fn reader_task(
        tun: Arc<dyn Tun>,
        shared: Arc<Shared>,
        mut tuples_purge: broadcast::Receiver<AddrTuple>,
    ) {
        let mut tuples: HashMap<AddrTuple, flume::Sender<Bytes>> = HashMap::new();

        loop {
            let mut buf = BytesMut::new();

            tokio::select! {
                size = tun.recv(&mut buf) => {
                    let size = match size {
                        Ok(size) => size,
                        Err(e) => {
                            let shared_tuple_count = shared.mark_closed_and_clear_tuples();
                            let cached_tuple_count = tuples.len();
                            tuples.clear();
                            error!(
                                ?e,
                                driver_type = tun.driver_type(),
                                shared_tuple_count,
                                cached_tuple_count,
                                "fake_tcp tun recv failed, reader_task exiting"
                            );
                            break;
                        }
                    };
                    tracing::trace!(len = size, ?buf, "PnetTun received packet");
                    let buf = buf.split().freeze();

                    match parse_ip_packet(&buf) {
                        Some((_src_mac, _dst_mac, ip_packet, tcp_packet)) => {
                            let local_addr = SocketAddr::new(
                                ip_packet.get_destination(),
                                tcp_packet.dst_port(),
                            );
                            let remote_addr = SocketAddr::new(
                                ip_packet.get_source(),
                                tcp_packet.src_port(),
                            );

                            let tuple = AddrTuple::new(local_addr, remote_addr);
                            if let Some(c) = tuples.get(&tuple) {
                                if c.send_async(buf).await.is_err() {
                                    trace!("Cache hit, but receiver already closed, dropping packet");
                                }

                                continue;

                                // If not Ok, receiver has been closed and just fall through to the slow
                                // path below
                            } else {
                                trace!("Cache miss, checking the shared tuples table for connection");
                                enum SlowPathAction {
                                    Forward(flume::Sender<Bytes>, Bytes),
                                    Buffered,
                                    Ignore,
                                }
                                let is_early_payload = !tcp_packet.syn()
                                    && !tcp_packet.rst()
                                    && !tcp_packet.fin()
                                    && !tcp_packet.payload().is_empty();
                                let is_rst = tcp_packet.rst();
                                let action = {
                                    let mut state = shared.state.write().unwrap();
                                    if let Some(c) = state.tuples.get(&tuple).cloned() {
                                        SlowPathAction::Forward(c, buf)
                                    } else if is_early_payload {
                                        trace!(
                                            ?tuple,
                                            "Buffering early fake_tcp payload before socket allocation"
                                        );
                                        state.buffer_early_packet(tuple.clone(), buf);
                                        SlowPathAction::Buffered
                                    } else {
                                        SlowPathAction::Ignore
                                    }
                                };
                                match action {
                                    SlowPathAction::Forward(c, buf) => {
                                        trace!("Storing connection information into local tuples");
                                        tuples.insert(tuple, c.clone());
                                        if let Err(e) = c.send_async(buf).await {
                                            trace!("Error sending packet to connection: {:?}", e);
                                        }
                                        continue;
                                    }
                                    SlowPathAction::Buffered => continue,
                                    SlowPathAction::Ignore => {
                                        if is_rst {
                                            info!(
                                                "Unknown RST TCP packet from {}, ignoring",
                                                remote_addr
                                            );
                                        } else {
                                            trace!(
                                                "Unknown TCP packet from {}, ignoring",
                                                remote_addr
                                            );
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                        None => {
                            trace!("Dropping packet with no IP/TCP header");
                            continue;
                        }
                    }
                },
                tuple = tuples_purge.recv() => {
                    match tuple {
                        Ok(tuple) => {
                            tuples.remove(&tuple);
                            trace!("Removed cached tuple: {:?}", tuple);
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            let cached_tuple_count = tuples.len();
                            tuples.clear();
                            warn!(
                                skipped,
                                cached_tuple_count,
                                "fake_tcp tuples purge receiver lagged, cleared local cache"
                            );
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            let shared_tuple_count = shared.mark_closed_and_clear_tuples();
                            let cached_tuple_count = tuples.len();
                            tuples.clear();
                            warn!(
                                shared_tuple_count,
                                cached_tuple_count,
                                "fake_tcp tuples purge channel closed, reader_task exiting"
                            );
                            break;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use tokio::{
        sync::Notify,
        time::{Duration, timeout},
    };

    #[test]
    fn tcp_option_iterator_preserves_all_sack_blocks() {
        for block_count in 1..=4_u32 {
            let mut options = vec![TCP_OPTION_NOP, TCP_OPTION_SACK, (2 + block_count * 8) as u8];
            for block in 0..block_count {
                options.extend_from_slice(&(100 + block * 10).to_be_bytes());
                options.extend_from_slice(&(110 + block * 10).to_be_bytes());
            }
            options.push(TCP_OPTION_END);

            let parsed = TcpOptionIter::new(&options).collect::<Vec<_>>();
            assert_eq!(parsed[0], (TCP_OPTION_NOP, &[][..]));
            assert_eq!(parsed[1].0, TCP_OPTION_SACK);
            assert_eq!(parsed[1].1.len(), block_count as usize * 8);
            let last = parsed[1].1.len() - 8;
            assert_eq!(
                u32::from_be_bytes(parsed[1].1[last..last + 4].try_into().unwrap()),
                100 + (block_count - 1) * 10
            );
            assert_eq!(
                u32::from_be_bytes(parsed[1].1[last + 4..last + 8].try_into().unwrap()),
                110 + (block_count - 1) * 10
            );
        }
    }

    #[test]
    fn tcp_option_iterator_stops_at_end_or_malformed_length() {
        assert_eq!(
            TcpOptionIter::new(&[TCP_OPTION_END, TCP_OPTION_SACK, 2]).count(),
            0
        );
        assert_eq!(TcpOptionIter::new(&[TCP_OPTION_SACK]).count(), 0);
        assert_eq!(TcpOptionIter::new(&[TCP_OPTION_SACK, 1]).count(), 0);
        assert_eq!(TcpOptionIter::new(&[TCP_OPTION_SACK, 10, 0, 0]).count(), 0);
    }

    #[derive(Default)]
    struct FailingTun {
        fail: Notify,
    }

    impl FailingTun {
        fn fail(&self) {
            self.fail.notify_one();
        }
    }

    #[async_trait::async_trait]
    impl Tun for FailingTun {
        async fn recv(&self, _packet: &mut BytesMut) -> Result<usize, io::Error> {
            self.fail.notified().await;
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "test tun closed"))
        }

        fn try_send(&self, _packet: &Bytes) -> Result<(), io::Error> {
            Ok(())
        }

        fn driver_type(&self) -> &'static str {
            "test"
        }
    }

    #[tokio::test]
    async fn reader_task_closes_sockets_on_tun_recv_error() {
        let tun = Arc::new(FailingTun::default());
        let mut stack = Stack::new(tun.clone(), None);
        let socket = stack
            .try_alloc_established_socket(
                SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 10_000),
                SocketAddr::new(Ipv4Addr::new(192, 0, 2, 1).into(), 20_000),
                State::Established,
            )
            .expect("socket allocation should succeed before tun failure");

        tun.fail();

        let join_result = timeout(Duration::from_secs(1), &mut stack.reader_task)
            .await
            .expect("reader task should exit after tun recv error");
        assert!(join_result.is_ok());
        assert!(stack.is_closed());

        let mut buf = BytesMut::new();
        let recv_result = timeout(Duration::from_secs(1), socket.recv(&mut buf))
            .await
            .expect("socket recv should not hang after reader task exits");
        assert_eq!(recv_result, None);

        let new_socket = stack.try_alloc_established_socket(
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 10_001),
            SocketAddr::new(Ipv4Addr::new(192, 0, 2, 1).into(), 20_001),
            State::Established,
        );
        assert!(new_socket.is_none());

        drop(socket);
    }

    #[tokio::test]
    async fn early_payload_packets_are_buffered_until_established_socket_is_allocated() {
        struct ScriptedTun {
            rx: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Bytes>>,
        }

        #[async_trait::async_trait]
        impl Tun for ScriptedTun {
            async fn recv(&self, packet: &mut BytesMut) -> Result<usize, io::Error> {
                let Some(next) = self.rx.lock().await.recv().await else {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"));
                };
                packet.extend_from_slice(&next);
                Ok(next.len())
            }

            fn try_send(&self, _packet: &Bytes) -> Result<(), io::Error> {
                Ok(())
            }

            fn driver_type(&self) -> &'static str {
                "scripted"
            }
        }

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let tun = Arc::new(ScriptedTun {
            rx: tokio::sync::Mutex::new(rx),
        });
        let stack = Stack::new(tun, None);

        let local_addr: SocketAddr = "[2001:db8::1]:11013".parse().unwrap();
        let remote_addr: SocketAddr = "[2001:db8::2]:42000".parse().unwrap();
        let early_pkt = build_tcp_packet(
            MacAddr::default(),
            MacAddr::default(),
            remote_addr,
            local_addr,
            100,
            1,
            TCP_FLAG_ACK,
            Some(b"first-handshake"),
        );
        let syn_pkt = build_tcp_packet(
            MacAddr::default(),
            MacAddr::default(),
            remote_addr,
            local_addr,
            99,
            0,
            TCP_FLAG_SYN,
            None,
        );
        tx.send(syn_pkt).unwrap();
        tx.send(early_pkt).unwrap();

        let tuple = AddrTuple::new(local_addr, remote_addr);
        timeout(Duration::from_secs(1), async {
            loop {
                if stack
                    .shared
                    .state
                    .read()
                    .unwrap()
                    .early_packets
                    .contains_key(&tuple)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reader_task should buffer early non-SYN payload packet");

        let socket = stack
            .try_alloc_established_socket(local_addr, remote_addr, State::Established)
            .unwrap();
        let mut buf = BytesMut::new();
        let len = timeout(Duration::from_secs(1), socket.recv(&mut buf))
            .await
            .expect("buffered early packet should be delivered immediately")
            .unwrap();
        assert_eq!(&buf[..len], b"first-handshake");
    }

    #[tokio::test]
    async fn sack_option_does_not_inject_zero_bytes_and_seq_ack_stay_monotonic() {
        use smoltcp::wire::{Ipv4Packet, TcpPacket};

        #[derive(Default)]
        struct CaptureTun {
            sent: std::sync::Mutex<Vec<Bytes>>,
        }

        #[async_trait::async_trait]
        impl Tun for CaptureTun {
            async fn recv(&self, _packet: &mut BytesMut) -> Result<usize, io::Error> {
                std::future::pending().await
            }

            fn try_send(&self, packet: &Bytes) -> Result<(), io::Error> {
                self.sent.lock().unwrap().push(packet.clone());
                Ok(())
            }

            fn driver_type(&self) -> &'static str {
                "capture"
            }
        }

        let tun = Arc::new(CaptureTun::default());
        let stack = Stack::new(tun.clone(), None);
        let local: SocketAddr = "192.0.2.1:11013".parse().unwrap();
        let remote: SocketAddr = "198.51.100.2:40000".parse().unwrap();
        let socket = stack
            .try_alloc_established_socket(local, remote, State::Established)
            .unwrap();

        // Build an ACK packet with a SACK option block; must NOT inject zero-byte payload.
        let base = build_tcp_packet(
            MacAddr::default(),
            MacAddr::default(),
            remote,
            local,
            5000,
            1000,
            TCP_FLAG_ACK,
            None,
        );
        let eth_len = smoltcp::wire::ETHERNET_HEADER_LEN;
        let ip_len = smoltcp::wire::IPV4_HEADER_LEN;
        let sack_opt = [
            TCP_OPTION_NOP,
            TCP_OPTION_NOP,
            TCP_OPTION_SACK,
            10,
            0,
            0,
            4,
            0,
            0,
            0,
            4,
            200,
        ];
        let mut with_sack = BytesMut::with_capacity(base.len() + sack_opt.len());
        with_sack.extend_from_slice(&base);
        with_sack.extend_from_slice(&sack_opt);
        {
            let mut tcp = TcpPacket::new_unchecked(&mut with_sack[eth_len + ip_len..]);
            tcp.set_header_len((smoltcp::wire::TCP_HEADER_LEN + sack_opt.len()) as u8);
            let total_ip_len = with_sack.len() - eth_len;
            let mut v4 = Ipv4Packet::new_unchecked(&mut with_sack[eth_len..]);
            v4.set_total_len(total_ip_len as u16);
            v4.fill_checksum();
        }
        let with_sack = with_sack.freeze();
        let mut out = BytesMut::new();
        assert_eq!(
            socket.process_established_packet(&with_sack, &mut out),
            Some(0)
        );
        assert!(
            tun.sent.lock().unwrap().is_empty(),
            "SACK must not inject fake zero-byte segments"
        );
        assert_eq!(socket.seq.load(Ordering::Relaxed), 1000);
        assert_eq!(socket.ack.load(Ordering::Relaxed), 5000);

        // Stale/reordered lower ACK must not move seq backwards.
        let stale_ack = build_tcp_packet(
            MacAddr::default(),
            MacAddr::default(),
            remote,
            local,
            4900,
            900,
            TCP_FLAG_ACK,
            None,
        );
        assert_eq!(
            socket.process_established_packet(&stale_ack, &mut out),
            Some(0)
        );
        assert_eq!(socket.seq.load(Ordering::Relaxed), 1000);
        assert_eq!(socket.ack.load(Ordering::Relaxed), 5000);

        // Higher ACK and payload advance seq/ack monotonically.
        let data_pkt = build_tcp_packet(
            MacAddr::default(),
            MacAddr::default(),
            remote,
            local,
            5000,
            1000,
            TCP_FLAG_ACK,
            Some(b"hello"),
        );
        assert_eq!(
            socket.process_established_packet(&data_pkt, &mut out),
            Some(5)
        );
        assert_eq!(socket.ack.load(Ordering::Relaxed), 5005);
    }
}
