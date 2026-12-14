use std::{
    collections::{HashMap, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use atomic_shim::AtomicU64;
use bytes::{Bytes, BytesMut};
use dashmap::{DashMap, mapref::entry::Entry};
use parking_lot::{Mutex, RwLock};
use quanta::Instant;
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;

use crate::{
    config::PeerId,
    foundation::time::{self, Duration},
    socket::{
        IpVersion, SocketContext,
        udp::{UdpBindOptions, VirtualUdpSocket, VirtualUdpSocketFactory},
    },
};

use super::{
    codec::{
        L4_MUX_UDP_FRAG_CHUNK_SIZE, L4_MUX_UDP_MAX_DATAGRAM, L4_MUX_UDP_MAX_FRAG_COUNT,
        L4MuxUdpFrame,
    },
    stream::L4MuxTransport,
};

pub const L4_MUX_UDP_SOCKET_CHANNEL_CAP: usize = 256;
pub const L4_MUX_UDP_NAT_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
pub const L4_MUX_UDP_NAT_RECV_BUF_SIZE: usize = 65_536;
pub const L4_MUX_UDP_MAX_NAT_ENTRIES: usize = 4_096;
pub const L4_MUX_UDP_FRAG_REASM_MAX_ENTRIES: usize = 512;
pub const L4_MUX_UDP_FRAG_REASM_MAX_BYTES: usize = 2 * 1024 * 1024;
pub const L4_MUX_UDP_FRAG_REASM_TTL: Duration = Duration::from_secs(2);

#[async_trait::async_trait]
pub(crate) trait L4MuxUdpBackend: Send + Sync + 'static {
    async fn try_send_udp(
        &self,
        assoc_id: u32,
        local_port: u16,
        buf: &[u8],
        addr: SocketAddr,
    ) -> io::Result<Option<usize>>;

    fn unregister_udp_socket(&self, assoc_id: u32, local_port: u16);
}

pub struct L4MuxUdpSocketHandle {
    assoc_id: u32,
    local_addr: SocketAddr,
    rx: tokio::sync::Mutex<mpsc::Receiver<(Bytes, SocketAddr)>>,
    backend: Arc<dyn L4MuxUdpBackend>,
}

impl L4MuxUdpSocketHandle {
    pub(crate) fn new(
        assoc_id: u32,
        local_addr: SocketAddr,
        rx: mpsc::Receiver<(Bytes, SocketAddr)>,
        backend: Arc<dyn L4MuxUdpBackend>,
    ) -> Self {
        Self {
            assoc_id,
            local_addr,
            rx: tokio::sync::Mutex::new(rx),
            backend,
        }
    }

    #[allow(dead_code)]
    pub fn assoc_id(&self) -> u32 {
        self.assoc_id
    }

    #[allow(dead_code)]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub async fn recv(&self) -> Option<(Bytes, SocketAddr)> {
        self.rx.lock().await.recv().await
    }

    #[allow(dead_code)]
    pub async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let Some((payload, addr)) = self.recv().await else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "L4Mux UDP socket closed",
            ));
        };
        let copy_len = payload.len().min(buf.len());
        buf[..copy_len].copy_from_slice(&payload[..copy_len]);
        Ok((copy_len, addr))
    }

    #[allow(dead_code)]
    pub async fn recv_from_limited(
        &self,
        max_len: usize,
    ) -> io::Result<(Vec<u8>, SocketAddr, bool)> {
        let Some((payload, addr)) = self.recv().await else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "L4Mux UDP socket closed",
            ));
        };
        let copy_len = payload.len().min(max_len);
        let truncated = copy_len < payload.len();
        Ok((payload[..copy_len].to_vec(), addr, truncated))
    }

    pub async fn try_send_to(&self, buf: &[u8], addr: SocketAddr) -> io::Result<Option<usize>> {
        self.backend
            .try_send_udp(self.assoc_id, self.local_addr.port(), buf, addr)
            .await
    }
}

impl Drop for L4MuxUdpSocketHandle {
    fn drop(&mut self) {
        self.backend
            .unregister_udp_socket(self.assoc_id, self.local_addr.port());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct L4MuxUdpNatKey {
    pub from_peer_id: PeerId,
    pub initiator_epoch: u32,
    pub assoc_id: u32,
    pub src_port: u16,
    pub is_ipv6: bool,
}

struct UdpNatEntry<S: VirtualUdpSocket> {
    socket: Arc<S>,
    reverse_map: Arc<RwLock<HashMap<SocketAddr, SocketAddr>>>,
    last_active: Arc<Mutex<Instant>>,
    _recv_task: AbortOnDropHandle<()>,
}

enum NatSlotState<S: VirtualUdpSocket> {
    Pending(Arc<tokio::sync::Notify>),
    Ready(Arc<UdpNatEntry<S>>),
}

struct PendingNatSlotGuard<'a, S: VirtualUdpSocket> {
    entries: &'a DashMap<L4MuxUdpNatKey, NatSlotState<S>>,
    key: L4MuxUdpNatKey,
    notify: &'a Arc<tokio::sync::Notify>,
    armed: bool,
}

impl<S: VirtualUdpSocket> PendingNatSlotGuard<'_, S> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<S: VirtualUdpSocket> Drop for PendingNatSlotGuard<'_, S> {
    fn drop(&mut self) {
        if self.armed {
            self.entries.remove_if(
                &self.key,
                |_, state| matches!(state, NatSlotState::Pending(n) if Arc::ptr_eq(n, self.notify)),
            );
            self.notify.notify_waiters();
        }
    }
}

pub(crate) struct L4MuxUdpNatTable<H: VirtualUdpSocketFactory> {
    host: Arc<H>,
    socket_context: SocketContext,
    entries: Arc<DashMap<L4MuxUdpNatKey, NatSlotState<H::Socket>>>,
    udp_tx_packets: Arc<AtomicU64>,
    next_frag_msg_id: Arc<AtomicU32>,
    max_entries: usize,
    idle_timeout: Duration,
}

impl<H: VirtualUdpSocketFactory + 'static> L4MuxUdpNatTable<H> {
    pub(crate) fn new(
        host: Arc<H>,
        socket_context: SocketContext,
        udp_tx_packets: Arc<AtomicU64>,
    ) -> Self {
        Self::new_with_limits(
            host,
            socket_context,
            udp_tx_packets,
            L4_MUX_UDP_MAX_NAT_ENTRIES,
            L4_MUX_UDP_NAT_IDLE_TIMEOUT,
        )
    }

    pub(crate) fn new_with_limits(
        host: Arc<H>,
        socket_context: SocketContext,
        udp_tx_packets: Arc<AtomicU64>,
        max_entries: usize,
        idle_timeout: Duration,
    ) -> Self {
        Self {
            host,
            socket_context,
            entries: Arc::new(DashMap::new()),
            udp_tx_packets,
            next_frag_msg_id: Arc::new(AtomicU32::new(1)),
            max_entries: max_entries.max(1),
            idle_timeout,
        }
    }

    #[cfg(test)]
    pub(crate) fn active_count(&self) -> usize {
        self.entries.len()
    }

    fn evict_lru_entry(&self) -> bool {
        let mut oldest: Option<(L4MuxUdpNatKey, Instant)> = None;
        for item in self.entries.iter() {
            if let NatSlotState::Ready(entry) = item.value() {
                let ts = *entry.last_active.lock();
                if oldest.is_none_or(|(_, best_ts)| ts < best_ts) {
                    oldest = Some((*item.key(), ts));
                }
            }
        }
        if let Some((lru_key, _)) = oldest {
            return self.entries.remove(&lru_key).is_some();
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_datagram(
        &self,
        key: L4MuxUdpNatKey,
        origin_src_ip: IpAddr,
        mapped_dst: SocketAddr,
        socket_dst: SocketAddr,
        is_exit_node: bool,
        payload: Bytes,
        transport: Arc<dyn L4MuxTransport>,
    ) -> anyhow::Result<()> {
        let entry = self
            .get_or_create_entry(key, origin_src_ip, is_exit_node, transport)
            .await?;

        *entry.last_active.lock() = Instant::now();
        if socket_dst != mapped_dst {
            let mut reverse = entry.reverse_map.write();
            if reverse.len() >= 256 && !reverse.contains_key(&socket_dst) {
                reverse.clear();
            }
            reverse.insert(socket_dst, mapped_dst);
        }

        entry.socket.send_to(&payload, socket_dst).await?;
        Ok(())
    }

    async fn get_or_create_entry(
        &self,
        key: L4MuxUdpNatKey,
        origin_src_ip: IpAddr,
        is_exit_node: bool,
        transport: Arc<dyn L4MuxTransport>,
    ) -> anyhow::Result<Arc<UdpNatEntry<H::Socket>>> {
        loop {
            if let Some(slot) = self.entries.get(&key) {
                match slot.value() {
                    NatSlotState::Ready(entry) => {
                        *entry.last_active.lock() = Instant::now();
                        return Ok(entry.clone());
                    }
                    NatSlotState::Pending(notify) => {
                        let notified = notify.clone();
                        drop(slot);
                        notified.notified().await;
                        continue;
                    }
                }
            }

            for _ in 0..4 {
                if self.entries.len() < self.max_entries {
                    break;
                }
                if !self.evict_lru_entry() {
                    break;
                }
            }
            if self.entries.len() >= self.max_entries {
                anyhow::bail!("L4Mux UDP NAT table saturated with pending entries");
            }

            let notify = Arc::new(tokio::sync::Notify::new());
            match self.entries.entry(key) {
                Entry::Occupied(slot) => match slot.get() {
                    NatSlotState::Ready(entry) => {
                        *entry.last_active.lock() = Instant::now();
                        return Ok(entry.clone());
                    }
                    NatSlotState::Pending(existing) => {
                        let existing = existing.clone();
                        drop(slot);
                        existing.notified().await;
                        continue;
                    }
                },
                Entry::Vacant(vacant) => {
                    vacant.insert(NatSlotState::Pending(notify.clone()));
                }
            }

            let mut guard = PendingNatSlotGuard {
                entries: &self.entries,
                key,
                notify: &notify,
                armed: true,
            };

            let ip_version = if key.is_ipv6 {
                IpVersion::V6
            } else {
                IpVersion::V4
            };
            let socket = self
                .host
                .bind_udp(
                    UdpBindOptions::proxy_nat()
                        .with_context(self.socket_context.clone().with_ip_version(ip_version)),
                )
                .await?;

            let reverse_map = Arc::new(RwLock::new(HashMap::new()));
            let last_active = Arc::new(Mutex::new(Instant::now()));
            let recv_task = Self::spawn_receive_task(
                key,
                origin_src_ip,
                is_exit_node,
                socket.clone(),
                reverse_map.clone(),
                last_active.clone(),
                self.idle_timeout,
                transport,
                self.entries.clone(),
                self.udp_tx_packets.clone(),
                self.next_frag_msg_id.clone(),
            );
            let entry = Arc::new(UdpNatEntry {
                socket,
                reverse_map,
                last_active,
                _recv_task: recv_task,
            });
            if let Entry::Occupied(mut slot) = self.entries.entry(key) {
                slot.insert(NatSlotState::Ready(entry.clone()));
            }
            guard.disarm();
            notify.notify_waiters();
            return Ok(entry);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_receive_task(
        key: L4MuxUdpNatKey,
        origin_src_ip: IpAddr,
        is_exit_node: bool,
        socket: Arc<H::Socket>,
        reverse_map: Arc<RwLock<HashMap<SocketAddr, SocketAddr>>>,
        last_active: Arc<Mutex<Instant>>,
        idle_timeout: Duration,
        transport: Arc<dyn L4MuxTransport>,
        entries: Arc<DashMap<L4MuxUdpNatKey, NatSlotState<H::Socket>>>,
        udp_tx_packets: Arc<AtomicU64>,
        next_frag_msg_id: Arc<AtomicU32>,
    ) -> AbortOnDropHandle<()> {
        AbortOnDropHandle::new(tokio::spawn(async move {
            let mut recv_buf = vec![0u8; L4_MUX_UDP_NAT_RECV_BUF_SIZE];
            let mut wait_timeout = idle_timeout;
            loop {
                let (len, remote_addr) =
                    match time::timeout(wait_timeout, socket.recv_from(&mut recv_buf)).await {
                        Ok(Ok(res)) => {
                            *last_active.lock() = Instant::now();
                            wait_timeout = idle_timeout;
                            res
                        }
                        Ok(Err(err))
                            if matches!(
                                err.kind(),
                                io::ErrorKind::WouldBlock
                                    | io::ErrorKind::Interrupted
                                    | io::ErrorKind::ConnectionReset
                                    | io::ErrorKind::ConnectionRefused
                            ) =>
                        {
                            tracing::debug!(
                                ?err,
                                ?key,
                                "L4Mux UDP NAT transient receive error; keeping NAT entry"
                            );
                            continue;
                        }
                        Ok(Err(err)) => {
                            tracing::debug!(?err, ?key, "L4Mux UDP NAT receive failed");
                            break;
                        }
                        Err(_) => {
                            let elapsed = last_active.lock().elapsed();
                            if elapsed < idle_timeout {
                                wait_timeout = idle_timeout
                                    .saturating_sub(elapsed)
                                    .max(Duration::from_millis(1));
                                continue;
                            }
                            tracing::trace!(?key, "L4Mux UDP NAT entry expired after idle timeout");
                            break;
                        }
                    };

                let reply_src = reverse_map
                    .read()
                    .get(&remote_addr)
                    .copied()
                    .unwrap_or(remote_addr);
                let msg_id = (next_frag_msg_id.fetch_add(1, Ordering::Relaxed) & 0xffff) as u16;
                match L4MuxUdpFrame::encode_udp_fragments(
                    key.assoc_id,
                    key.initiator_epoch,
                    true,
                    reply_src,
                    SocketAddr::new(origin_src_ip, key.src_port),
                    Bytes::copy_from_slice(&recv_buf[..len]),
                    msg_id,
                ) {
                    Ok(pkts) => {
                        for pkt in pkts {
                            if let Err(err) = transport
                                .send_l4_mux_packet(key.from_peer_id, is_exit_node, false, pkt)
                                .await
                            {
                                tracing::debug!(
                                    ?err,
                                    ?key,
                                    "L4Mux UDP NAT reply send failed; dropping datagram"
                                );
                                break;
                            }
                            udp_tx_packets.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Err(err) => {
                        tracing::debug!(?err, ?key, "L4Mux UDP NAT reply encode failed");
                    }
                }
            }
            entries.remove_if(&key, |_, slot| {
                matches!(slot, NatSlotState::Ready(e) if Arc::ptr_eq(&e.last_active, &last_active))
            });
        }))
    }

    pub(crate) fn remove_peer(&self, peer_id: PeerId) {
        self.entries.retain(|k, _| k.from_peer_id != peer_id);
        self.entries.shrink_to_fit();
    }

    pub(crate) fn clear(&self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FragReasmKey {
    from_peer_id: PeerId,
    initiator_epoch: u32,
    assoc_id: u32,
    is_reply: bool,
    src_addr: SocketAddr,
    dst_addr: SocketAddr,
    msg_id: u16,
}

struct FragAssemblyEntry {
    created_at: Instant,
    frag_cnt: u8,
    received_cnt: u8,
    total_bytes: usize,
    chunks: Vec<Option<Bytes>>,
}

struct FragReasmInner {
    entries: HashMap<FragReasmKey, FragAssemblyEntry>,
    order: VecDeque<FragReasmKey>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    ttl: Duration,
}

impl FragReasmInner {
    fn remove_entry(&mut self, key: &FragReasmKey) {
        if let Some(removed) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.total_bytes);
        }
    }

    fn gc_expired(&mut self) {
        while let Some(front_key) = self.order.front().copied() {
            let Some(entry) = self.entries.get(&front_key) else {
                self.order.pop_front();
                continue;
            };
            if entry.created_at.elapsed() >= self.ttl {
                self.order.pop_front();
                self.remove_entry(&front_key);
            } else {
                break;
            }
        }
    }
}

pub(crate) struct L4MuxUdpFragReassembler {
    inner: Mutex<FragReasmInner>,
}

impl Default for L4MuxUdpFragReassembler {
    fn default() -> Self {
        Self::new_with_limits(
            L4_MUX_UDP_FRAG_REASM_MAX_ENTRIES,
            L4_MUX_UDP_FRAG_REASM_MAX_BYTES,
            L4_MUX_UDP_FRAG_REASM_TTL,
        )
    }
}

impl L4MuxUdpFragReassembler {
    pub(crate) fn new_with_limits(max_entries: usize, max_bytes: usize, ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(FragReasmInner {
                entries: HashMap::new(),
                order: VecDeque::new(),
                total_bytes: 0,
                max_entries: max_entries.max(1),
                max_bytes,
                ttl,
            }),
        }
    }

    pub(crate) fn push(
        &self,
        from_peer_id: PeerId,
        mut frame: L4MuxUdpFrame,
    ) -> Option<L4MuxUdpFrame> {
        let Some(frag) = frame.frag else {
            return Some(frame);
        };
        if frag.frag_cnt < 2
            || usize::from(frag.frag_cnt) > L4_MUX_UDP_MAX_FRAG_COUNT
            || frag.frag_idx >= frag.frag_cnt
            || frame.payload.len() > L4_MUX_UDP_FRAG_CHUNK_SIZE
        {
            return None;
        }

        let key = FragReasmKey {
            from_peer_id,
            initiator_epoch: frame.initiator_epoch,
            assoc_id: frame.assoc_id,
            is_reply: frame.is_reply,
            src_addr: frame.src_addr,
            dst_addr: frame.dst_addr,
            msg_id: frag.msg_id,
        };
        let payload_len = frame.payload.len();

        let completed = {
            let mut inner = self.inner.lock();
            inner.gc_expired();

            if inner
                .entries
                .get(&key)
                .is_some_and(|e| e.frag_cnt != frag.frag_cnt)
            {
                inner.remove_entry(&key);
            }

            while (!inner.entries.contains_key(&key) && inner.entries.len() >= inner.max_entries)
                || (inner.total_bytes + payload_len > inner.max_bytes)
            {
                let old_key = inner.order.pop_front()?;
                if old_key == key && inner.entries.len() <= 1 {
                    inner.remove_entry(&old_key);
                    if payload_len > inner.max_bytes {
                        return None;
                    }
                    break;
                }
                inner.remove_entry(&old_key);
            }

            if let std::collections::hash_map::Entry::Vacant(v) = inner.entries.entry(key) {
                v.insert(FragAssemblyEntry {
                    created_at: Instant::now(),
                    frag_cnt: frag.frag_cnt,
                    received_cnt: 0,
                    total_bytes: 0,
                    chunks: vec![None; usize::from(frag.frag_cnt)],
                });
                inner.order.push_back(key);
            }

            let idx = usize::from(frag.frag_idx);
            let is_complete = {
                let entry = inner.entries.get_mut(&key)?;
                if entry.chunks[idx].is_some() {
                    return None;
                }
                entry.chunks[idx] = Some(std::mem::take(&mut frame.payload));
                entry.total_bytes += payload_len;
                entry.received_cnt += 1;
                entry.received_cnt == entry.frag_cnt
            };
            inner.total_bytes += payload_len;

            if !is_complete {
                return None;
            }
            let entry = inner.entries.remove(&key)?;
            inner.total_bytes = inner.total_bytes.saturating_sub(entry.total_bytes);
            entry
        };

        if completed.total_bytes > L4_MUX_UDP_MAX_DATAGRAM {
            return None;
        }
        let mut assembled = BytesMut::with_capacity(completed.total_bytes);
        for chunk in completed.chunks.into_iter().flatten() {
            assembled.extend_from_slice(&chunk);
        }
        Some(L4MuxUdpFrame {
            assoc_id: frame.assoc_id,
            initiator_epoch: frame.initiator_epoch,
            is_reply: frame.is_reply,
            src_addr: frame.src_addr,
            dst_addr: frame.dst_addr,
            frag: None,
            payload: assembled.freeze(),
        })
    }

    pub(crate) fn gc_expired(&self) {
        self.inner.lock().gc_expired();
    }

    pub(crate) fn remove_peer(&self, peer_id: PeerId) {
        let mut inner = self.inner.lock();
        let mut removed_bytes = 0usize;
        inner.entries.retain(|k, v| {
            if k.from_peer_id == peer_id {
                removed_bytes += v.total_bytes;
                false
            } else {
                true
            }
        });
        inner.total_bytes = inner.total_bytes.saturating_sub(removed_bytes);
    }

    pub(crate) fn clear(&self) {
        let mut inner = self.inner.lock();
        inner.entries.clear();
        inner.order.clear();
        inner.total_bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    struct MockUdpBackend {
        unregistered: AtomicBool,
    }

    #[async_trait::async_trait]
    impl L4MuxUdpBackend for MockUdpBackend {
        async fn try_send_udp(
            &self,
            _assoc_id: u32,
            _local_port: u16,
            buf: &[u8],
            _addr: SocketAddr,
        ) -> io::Result<Option<usize>> {
            Ok(Some(buf.len()))
        }

        fn unregister_udp_socket(&self, _assoc_id: u32, _local_port: u16) {
            self.unregistered.store(true, Ordering::Release);
        }
    }

    #[tokio::test]
    async fn udp_socket_handle_receives_and_unregisters_on_drop() {
        let backend = Arc::new(MockUdpBackend {
            unregistered: AtomicBool::new(false),
        });
        let (tx, rx) = mpsc::channel(4);
        let handle =
            L4MuxUdpSocketHandle::new(77, "192.0.2.1:50000".parse().unwrap(), rx, backend.clone());
        assert_eq!(handle.assoc_id(), 77);
        assert_eq!(
            handle
                .try_send_to(b"ping", "198.51.100.2:53".parse().unwrap())
                .await
                .unwrap(),
            Some(4)
        );

        let src: SocketAddr = "198.51.100.2:53".parse().unwrap();
        tx.send((Bytes::from_static(b"pong-reply"), src))
            .await
            .unwrap();
        let mut buf = [0u8; 32];
        let (n, peer) = handle.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"pong-reply");
        assert_eq!(peer, src);

        tx.send((Bytes::from_static(b"abcdef"), src)).await.unwrap();
        let (limited, peer2, truncated) = handle.recv_from_limited(3).await.unwrap();
        assert_eq!(limited, b"abc");
        assert_eq!(peer2, src);
        assert!(truncated);

        drop(handle);
        assert!(backend.unregistered.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn udp_nat_table_evicts_lru_and_refreshes_last_active_on_tx() {
        use crate::packet::ZCPacket;
        use std::net::Ipv4Addr;
        use tokio::sync::Notify;

        struct IdleUdpSocket;

        #[async_trait::async_trait]
        impl VirtualUdpSocket for IdleUdpSocket {
            fn local_addr(&self) -> io::Result<SocketAddr> {
                Ok("127.0.0.1:41000".parse().unwrap())
            }

            async fn send_to(&self, data: &[u8], _addr: SocketAddr) -> io::Result<usize> {
                Ok(data.len())
            }

            async fn recv_from(&self, _buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
                std::future::pending().await
            }
        }

        struct TestUdpHost {
            block_bind: Option<Arc<Notify>>,
        }

        #[async_trait::async_trait]
        impl VirtualUdpSocketFactory for TestUdpHost {
            type Socket = IdleUdpSocket;

            async fn bind_udp(
                &self,
                _options: UdpBindOptions,
            ) -> anyhow::Result<Arc<Self::Socket>> {
                if let Some(notify) = &self.block_bind {
                    notify.notified().await;
                }
                Ok(Arc::new(IdleUdpSocket))
            }
        }

        struct NoopTransport;

        #[async_trait::async_trait]
        impl L4MuxTransport for NoopTransport {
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

        let host = Arc::new(TestUdpHost { block_bind: None });
        let table = L4MuxUdpNatTable::new_with_limits(
            host,
            SocketContext::default(),
            Arc::new(AtomicU64::new(0)),
            2,
            Duration::from_millis(80),
        );
        let transport: Arc<dyn L4MuxTransport> = Arc::new(NoopTransport);
        let origin_ip = IpAddr::V4(Ipv4Addr::new(10, 144, 144, 1));
        let dst: SocketAddr = "198.51.100.10:53".parse().unwrap();

        let k1 = L4MuxUdpNatKey {
            from_peer_id: 2,
            initiator_epoch: 1,
            assoc_id: 1,
            src_port: 10001,
            is_ipv6: false,
        };
        let k2 = L4MuxUdpNatKey {
            from_peer_id: 2,
            initiator_epoch: 1,
            assoc_id: 2,
            src_port: 10002,
            is_ipv6: false,
        };
        let k3 = L4MuxUdpNatKey {
            from_peer_id: 2,
            initiator_epoch: 1,
            assoc_id: 3,
            src_port: 10003,
            is_ipv6: false,
        };

        table
            .send_datagram(
                k1,
                origin_ip,
                dst,
                dst,
                false,
                Bytes::from_static(b"a"),
                transport.clone(),
            )
            .await
            .unwrap();
        time::sleep(Duration::from_millis(20)).await;
        table
            .send_datagram(
                k2,
                origin_ip,
                dst,
                dst,
                false,
                Bytes::from_static(b"b"),
                transport.clone(),
            )
            .await
            .unwrap();
        // Refresh k1 via TX so k2 becomes the LRU entry.
        time::sleep(Duration::from_millis(20)).await;
        table
            .send_datagram(
                k1,
                origin_ip,
                dst,
                dst,
                false,
                Bytes::from_static(b"a2"),
                transport.clone(),
            )
            .await
            .unwrap();
        assert_eq!(table.active_count(), 2);

        // Inserting k3 at cap=2 must evict k2 (LRU) while keeping k1.
        table
            .send_datagram(
                k3,
                origin_ip,
                dst,
                dst,
                false,
                Bytes::from_static(b"c"),
                transport.clone(),
            )
            .await
            .unwrap();
        assert_eq!(table.active_count(), 2);
        assert!(table.entries.contains_key(&k1));
        assert!(!table.entries.contains_key(&k2));
        assert!(table.entries.contains_key(&k3));

        // TX refresh keeps k1 alive past the first idle_timeout boundary; eventually idle expires.
        time::sleep(Duration::from_millis(120)).await;
        assert_eq!(table.active_count(), 0);

        // Cancelled bind_udp cleans up Pending slot cleanly via PendingNatSlotGuard.
        let gate = Arc::new(Notify::new());
        let blocking_host = Arc::new(TestUdpHost {
            block_bind: Some(gate),
        });
        let blocking_table = Arc::new(L4MuxUdpNatTable::new_with_limits(
            blocking_host,
            SocketContext::default(),
            Arc::new(AtomicU64::new(0)),
            2,
            Duration::from_secs(5),
        ));
        let bt = blocking_table.clone();
        let fut = tokio::spawn(async move {
            let _ = bt
                .send_datagram(
                    k1,
                    origin_ip,
                    dst,
                    dst,
                    false,
                    Bytes::from_static(b"x"),
                    transport,
                )
                .await;
        });
        tokio::task::yield_now().await;
        assert_eq!(blocking_table.active_count(), 1);
        fut.abort();
        let _ = fut.await;
        assert_eq!(blocking_table.active_count(), 0);
    }

    #[tokio::test]
    async fn udp_frag_reassembler_handles_out_of_order_bounds_and_ttl() {
        let reasm = L4MuxUdpFragReassembler::new_with_limits(2, 4_096, Duration::from_millis(60));
        let src: SocketAddr = "192.0.2.10:5000".parse().unwrap();
        let dst: SocketAddr = "198.51.100.20:53".parse().unwrap();

        let payload = Bytes::from((0..1_900usize).map(|i| (i % 251) as u8).collect::<Vec<_>>());
        let pkts = L4MuxUdpFrame::encode_udp_fragments(1, 99, false, src, dst, payload.clone(), 10)
            .unwrap();
        assert_eq!(pkts.len(), 2);

        let f1 = L4MuxUdpFrame::decode_slice(pkts[1].payload()).unwrap();
        let f0 = L4MuxUdpFrame::decode_slice(pkts[0].payload()).unwrap();

        // Out-of-order arrival: frag 1 first, duplicate frag 1 ignored, frag 0 completes.
        assert!(reasm.push(7, f1.clone()).is_none());
        assert!(reasm.push(7, f1).is_none());
        let full = reasm
            .push(7, f0)
            .expect("second fragment must complete reassembly");
        assert_eq!(full.frag, None);
        assert_eq!(full.payload, payload);

        // Bounded max_entries = 2 evicts oldest pending entry on 3rd incomplete msg_id.
        let p_a = L4MuxUdpFrame::encode_udp_fragments(
            1,
            99,
            false,
            src,
            dst,
            Bytes::from(vec![1u8; 1_500]),
            1,
        )
        .unwrap();
        let p_b = L4MuxUdpFrame::encode_udp_fragments(
            1,
            99,
            false,
            src,
            dst,
            Bytes::from(vec![2u8; 1_500]),
            2,
        )
        .unwrap();
        let p_c = L4MuxUdpFrame::encode_udp_fragments(
            1,
            99,
            false,
            src,
            dst,
            Bytes::from(vec![3u8; 1_500]),
            3,
        )
        .unwrap();
        assert!(
            reasm
                .push(7, L4MuxUdpFrame::decode_slice(p_a[0].payload()).unwrap())
                .is_none()
        );
        assert!(
            reasm
                .push(7, L4MuxUdpFrame::decode_slice(p_b[0].payload()).unwrap())
                .is_none()
        );
        assert!(
            reasm
                .push(7, L4MuxUdpFrame::decode_slice(p_c[0].payload()).unwrap())
                .is_none()
        );
        // msg_id 1 was evicted, so pushing its second fragment cannot complete.
        assert!(
            reasm
                .push(7, L4MuxUdpFrame::decode_slice(p_a[1].payload()).unwrap())
                .is_none()
        );

        // TTL expiry discards stale incomplete fragments.
        time::sleep(Duration::from_millis(80)).await;
        reasm.gc_expired();
        assert_eq!(reasm.inner.lock().entries.len(), 0);
        assert_eq!(reasm.inner.lock().total_bytes, 0);
    }

    #[tokio::test]
    async fn udp_nat_entry_survives_transient_send_and_recv_errors() {
        use crate::packet::ZCPacket;
        use std::net::Ipv4Addr;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct TransientErrorUdpSocket {
            recv_step: AtomicUsize,
            sent: Mutex<Vec<Vec<u8>>>,
        }

        #[async_trait::async_trait]
        impl VirtualUdpSocket for TransientErrorUdpSocket {
            fn local_addr(&self) -> io::Result<SocketAddr> {
                Ok("127.0.0.1:41001".parse().unwrap())
            }

            async fn send_to(&self, data: &[u8], _addr: SocketAddr) -> io::Result<usize> {
                self.sent.lock().push(data.to_vec());
                Ok(data.len())
            }

            async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
                let step = self.recv_step.fetch_add(1, Ordering::Relaxed);
                match step {
                    0 => {
                        buf[..6].copy_from_slice(b"first!");
                        Ok((6, "198.51.100.10:53".parse().unwrap()))
                    }
                    1 => Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "icmp port unreachable",
                    )),
                    2 => {
                        buf[..7].copy_from_slice(b"second!");
                        Ok((7, "198.51.100.10:53".parse().unwrap()))
                    }
                    _ => std::future::pending().await,
                }
            }
        }

        struct FlakyHost {
            binds: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl VirtualUdpSocketFactory for FlakyHost {
            type Socket = TransientErrorUdpSocket;

            async fn bind_udp(
                &self,
                _options: UdpBindOptions,
            ) -> anyhow::Result<Arc<Self::Socket>> {
                self.binds.fetch_add(1, Ordering::Relaxed);
                Ok(Arc::new(TransientErrorUdpSocket {
                    recv_step: AtomicUsize::new(0),
                    sent: Mutex::new(Vec::new()),
                }))
            }
        }

        struct FlakyTransport {
            attempts: AtomicUsize,
            delivered: Mutex<Vec<Bytes>>,
        }

        #[async_trait::async_trait]
        impl L4MuxTransport for FlakyTransport {
            async fn send_l4_mux_packet(
                &self,
                _dst_peer_id: PeerId,
                _is_exit_node: bool,
                _reliable: bool,
                packet: ZCPacket,
            ) -> anyhow::Result<()> {
                let idx = self.attempts.fetch_add(1, Ordering::Relaxed);
                if idx == 0 {
                    anyhow::bail!("simulated transient backpressure drop");
                }
                let frame = L4MuxUdpFrame::decode_slice(packet.payload()).unwrap();
                self.delivered.lock().push(frame.payload);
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

        let host = Arc::new(FlakyHost {
            binds: AtomicUsize::new(0),
        });
        let table = L4MuxUdpNatTable::new_with_limits(
            host.clone(),
            SocketContext::default(),
            Arc::new(AtomicU64::new(0)),
            4,
            Duration::from_secs(5),
        );
        let transport = Arc::new(FlakyTransport {
            attempts: AtomicUsize::new(0),
            delivered: Mutex::new(Vec::new()),
        });
        let key = L4MuxUdpNatKey {
            from_peer_id: 2,
            initiator_epoch: 1,
            assoc_id: 9,
            src_port: 12345,
            is_ipv6: false,
        };
        let dst: SocketAddr = "198.51.100.10:53".parse().unwrap();

        table
            .send_datagram(
                key,
                IpAddr::V4(Ipv4Addr::new(10, 144, 144, 1)),
                dst,
                dst,
                false,
                Bytes::from_static(b"req"),
                transport.clone(),
            )
            .await
            .unwrap();

        time::timeout(Duration::from_secs(2), async {
            loop {
                if !transport.delivered.lock().is_empty() {
                    break;
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("second reply must succeed after transient send/recv errors");

        assert_eq!(
            transport.delivered.lock().as_slice(),
            &[Bytes::from_static(b"second!")]
        );
        assert_eq!(table.active_count(), 1);
        assert_eq!(host.binds.load(Ordering::Relaxed), 1);
    }
}
