use parking_lot::Mutex;
use smoltcp::{
    iface::{SocketHandle as InnerSocketHandle, SocketSet},
    socket::{Socket, tcp, udp},
    time::Duration,
    wire::IpEndpoint,
};
use std::{
    collections::HashSet,
    io,
    ops::{Deref, DerefMut},
    sync::Arc,
};

pub(super) const TCP_TIMEOUT: Duration = Duration::from_secs(60);
pub(super) const TCP_LISTENER_TIMEOUT: Duration = Duration::from_secs(5);

/// Default per-stream TCP RX/TX window size for `smoltcp` stacks (`1 MiB` on native 64-bit,
/// `256 KiB` on 32-bit / WASI targets).
#[allow(dead_code)]
pub const DEFAULT_SMOLTCP_STREAM_BUFFER_SIZE: usize =
    crate::config::memory_tier::smoltcp_tcp_buffer_size(crate::config::MemoryTier::default_const());

/// `BufferSize` is used to configure the size of the socket buffer.
#[derive(Debug, Clone, Copy)]
pub struct BufferSize {
    pub tcp_rx_size: usize,
    pub tcp_tx_size: usize,
    pub max_tcp_sockets: Option<usize>,

    pub udp_rx_size: usize,
    pub udp_tx_size: usize,
    pub udp_rx_meta_size: usize,
    pub udp_tx_meta_size: usize,
}

impl Default for BufferSize {
    fn default() -> Self {
        BufferSize {
            tcp_rx_size: 8192,
            tcp_tx_size: 8192,
            max_tcp_sockets: None,

            udp_rx_size: 8192,
            udp_tx_size: 8192,
            udp_rx_meta_size: 32,
            udp_tx_meta_size: 32,
        }
    }
}

type SharedSocketSet = Arc<Mutex<SocketSet<'static>>>;

#[derive(Clone)]
pub struct SocketAlloctor {
    sockets: SharedSocketSet,
    buffer_size: BufferSize,
    closing_tcp_sockets: Arc<Mutex<HashSet<InnerSocketHandle>>>,
}

impl SocketAlloctor {
    pub(crate) fn new(buffer_size: BufferSize) -> SocketAlloctor {
        let sockets = Arc::new(Mutex::new(SocketSet::new(Vec::new())));
        SocketAlloctor {
            sockets,
            buffer_size,
            closing_tcp_sockets: Arc::new(Mutex::new(HashSet::new())),
        }
    }
    pub(crate) fn sockets(&self) -> &SharedSocketSet {
        &self.sockets
    }
    pub(super) fn mark_closing_tcp(&self, handle: InnerSocketHandle) {
        if self.buffer_size.max_tcp_sockets.is_some() {
            self.closing_tcp_sockets.lock().insert(handle);
        }
    }
    fn can_alloc_tcp_socket(&self, sockets: &SocketSet<'static>) -> bool {
        let Some(max_tcp_sockets) = self.buffer_size.max_tcp_sockets else {
            return true;
        };
        let mut closing = self.closing_tcp_sockets.lock();
        closing.retain(|handle| sockets.iter().any(|(live, _)| live == *handle));
        let active_count = sockets
            .iter()
            .filter(|(handle, socket)| {
                matches!(socket, Socket::Tcp(_)) && !closing.contains(handle)
            })
            .count();
        active_count < max_tcp_sockets
    }
    pub fn try_new_tcp_socket(&self) -> io::Result<SocketHandle> {
        let mut set = self.sockets.lock();
        if !self.can_alloc_tcp_socket(&set) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "smoltcp active tcp socket limit reached",
            ));
        }
        let handle = set.add(self.alloc_tcp_socket());
        Ok(SocketHandle::new(handle, self.sockets.clone()))
    }
    #[allow(dead_code)]
    pub fn new_tcp_socket(&self) -> SocketHandle {
        let mut set = self.sockets.lock();
        let handle = set.add(self.alloc_tcp_socket());
        SocketHandle::new(handle, self.sockets.clone())
    }
    pub(super) fn add_tcp_listener_socket(
        &self,
        sockets: &mut SocketSet<'static>,
        local_endpoint: IpEndpoint,
    ) -> Result<Option<InnerSocketHandle>, tcp::ListenError> {
        if !self.can_alloc_tcp_socket(sockets) {
            return Ok(None);
        }
        let mut socket = self.alloc_tcp_socket();
        socket.set_timeout(Some(TCP_LISTENER_TIMEOUT));
        socket.listen(local_endpoint)?;
        Ok(Some(sockets.add(socket)))
    }
    pub(super) fn own_socket(&self, handle: InnerSocketHandle) -> SocketHandle {
        SocketHandle::new(handle, self.sockets.clone())
    }
    fn alloc_tcp_socket(&self) -> tcp::Socket<'static> {
        let rx_buffer = tcp::SocketBuffer::new(vec![0; self.buffer_size.tcp_rx_size]);
        let tx_buffer = tcp::SocketBuffer::new(vec![0; self.buffer_size.tcp_tx_size]);
        let mut tcp = tcp::Socket::new(rx_buffer, tx_buffer);
        tcp.set_nagle_enabled(false);
        tcp.set_ack_delay(None);
        tcp.set_congestion_control(tcp::CongestionControl::Cubic);
        tcp.set_keep_alive(Some(Duration::from_secs(10)));
        tcp.set_timeout(Some(TCP_TIMEOUT));

        tcp
    }

    pub fn new_udp_socket(&self) -> SocketHandle {
        let mut set = self.sockets.lock();
        let handle = set.add(self.alloc_udp_socket());
        SocketHandle::new(handle, self.sockets.clone())
    }

    fn alloc_udp_socket(&self) -> udp::Socket<'static> {
        let rx_buffer = udp::PacketBuffer::new(
            vec![udp::PacketMetadata::EMPTY; self.buffer_size.udp_rx_meta_size],
            vec![0; self.buffer_size.udp_rx_size],
        );
        let tx_buffer = udp::PacketBuffer::new(
            vec![udp::PacketMetadata::EMPTY; self.buffer_size.udp_tx_meta_size],
            vec![0; self.buffer_size.udp_tx_size],
        );

        udp::Socket::new(rx_buffer, tx_buffer)
    }
}

pub struct SocketHandle(InnerSocketHandle, SharedSocketSet);

impl SocketHandle {
    fn new(inner: InnerSocketHandle, set: SharedSocketSet) -> SocketHandle {
        SocketHandle(inner, set)
    }
}

impl Drop for SocketHandle {
    fn drop(&mut self) {
        let mut iface = self.1.lock();
        iface.remove(self.0);
    }
}

impl Deref for SocketHandle {
    type Target = InnerSocketHandle;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for SocketHandle {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        MemoryTier,
        memory_tier::{smoltcp_max_tcp_sockets, smoltcp_tcp_buffer_size},
    };
    use smoltcp::wire::IpAddress;

    #[test]
    fn compact_64_socket_cap_enforced_and_cycling_is_leak_free() {
        let tcp_buf_size = smoltcp_tcp_buffer_size(MemoryTier::Compact);
        assert_eq!(tcp_buf_size, 256 * 1024);
        let max_sockets = smoltcp_max_tcp_sockets(MemoryTier::Compact).unwrap();
        assert_eq!(max_sockets, 64);

        let allocator = SocketAlloctor::new(BufferSize {
            tcp_rx_size: tcp_buf_size,
            tcp_tx_size: tcp_buf_size,
            max_tcp_sockets: Some(max_sockets),
            ..Default::default()
        });

        let mut active = Vec::with_capacity(max_sockets);
        for _ in 0..max_sockets {
            active.push(allocator.try_new_tcp_socket().unwrap());
        }

        let err = allocator
            .try_new_tcp_socket()
            .err()
            .expect("65th active TCP socket must fail with WouldBlock");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);

        // Listener allocation must check limit without deadlocking on caller-held sockets lock.
        {
            let mut sockets = allocator.sockets().lock();
            let listener_res = allocator
                .add_tcp_listener_socket(
                    &mut sockets,
                    IpEndpoint::new(IpAddress::v4(192, 0, 2, 1), 8080),
                )
                .unwrap();
            assert!(listener_res.is_none());
        }

        // Closing sockets marked via mark_closing_tcp are excluded from the active cap.
        allocator.mark_closing_tcp(*active[0]);
        let replacement = allocator.try_new_tcp_socket().unwrap();
        assert_eq!(
            allocator
                .try_new_tcp_socket()
                .err()
                .expect("65th active socket after replacement must fail")
                .kind(),
            io::ErrorKind::WouldBlock
        );

        drop(replacement);
        active.clear();

        // Cycle > 100 open+close iterations including direct sockets.remove(...) as in reactor.rs.
        for iter in 0..120u16 {
            let handle = allocator.try_new_tcp_socket().unwrap();
            let raw = *handle;
            allocator.mark_closing_tcp(raw);
            if iter % 2 == 0 {
                drop(handle);
            } else {
                // Simulate reactor.rs direct removal from SocketSet without SocketHandle::drop().
                let _removed = allocator.sockets().lock().remove(raw);
                std::mem::forget(handle);
            }

            let listener_handle = {
                let mut sockets = allocator.sockets().lock();
                allocator
                    .add_tcp_listener_socket(
                        &mut sockets,
                        IpEndpoint::new(IpAddress::v4(192, 0, 2, 1), 9000 + iter),
                    )
                    .unwrap()
                    .expect("listener allocation should succeed within cap")
            };
            allocator.mark_closing_tcp(listener_handle);
            allocator.sockets().lock().remove(listener_handle);
        }

        // Verify zero slot or closing_tcp_sockets leaks: full 64 active sockets remain allocatable.
        let mut refilled = Vec::with_capacity(max_sockets);
        for _ in 0..max_sockets {
            refilled.push(allocator.try_new_tcp_socket().unwrap());
        }
        assert_eq!(
            allocator
                .try_new_tcp_socket()
                .err()
                .expect("65th active socket after 120 cycles must fail with WouldBlock")
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(allocator.closing_tcp_sockets.lock().is_empty());
        drop(refilled);
    }

    #[test]
    fn standard_tier_does_not_retain_closing_tcp_handles() {
        let tcp_buf_size = smoltcp_tcp_buffer_size(MemoryTier::Standard);
        assert_eq!(smoltcp_max_tcp_sockets(MemoryTier::Standard), None);
        let allocator = SocketAlloctor::new(BufferSize {
            tcp_rx_size: tcp_buf_size,
            tcp_tx_size: tcp_buf_size,
            max_tcp_sockets: smoltcp_max_tcp_sockets(MemoryTier::Standard),
            ..Default::default()
        });
        let handle = allocator.try_new_tcp_socket().unwrap();
        let raw = *handle;
        allocator.mark_closing_tcp(raw);
        assert!(allocator.closing_tcp_sockets.lock().is_empty());
        drop(handle);
    }
}
