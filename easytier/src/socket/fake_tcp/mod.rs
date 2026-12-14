mod netfilter;
mod packet;
mod stack;

use bytes::BytesMut;
use network_interface::NetworkInterfaceConfig;
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    net::TcpStream,
};

use easytier_core::{
    socket::tcp::VirtualTcpSocket,
    tunnel::{IpVersion, TunnelError},
};

use crate::{common::netns::NetNS, tunnel::FromUrl};

use self::netfilter::create_tun;
use self::packet::MacAddr;

use futures::Stream as _;
use tokio_util::task::AbortOnDropHandle;

use dashmap::DashMap;

const FAKE_TCP_MSS: usize = 1380;

struct IpToIfNameCache {
    ip_to_ifname: DashMap<IpAddr, (String, Option<MacAddr>)>,
}

fn parse_mac_addr(value: &str) -> Option<MacAddr> {
    let mut bytes = [0; 6];
    let mut octets = value.split([':', '-']);
    for byte in &mut bytes {
        *byte = u8::from_str_radix(octets.next()?, 16).ok()?;
    }
    octets.next().is_none().then(|| MacAddr::from_bytes(&bytes))
}

impl IpToIfNameCache {
    fn new() -> Self {
        Self {
            ip_to_ifname: DashMap::new(),
        }
    }

    fn reload_ip_to_ifname(&self) {
        self.ip_to_ifname.clear();
        let Ok(interfaces) = network_interface::NetworkInterface::show() else {
            tracing::warn!("failed to enumerate interfaces when reloading faketcp ip cache");
            return;
        };
        for iface in interfaces {
            let mac = iface.mac_addr.as_deref().and_then(|mac| {
                parse_mac_addr(mac).or_else(|| {
                    tracing::debug!(iface = %iface.name, mac, "failed to parse interface mac");
                    None
                })
            });
            for ip in iface.addr.iter() {
                self.ip_to_ifname.insert(ip.ip(), (iface.name.clone(), mac));
            }
        }
    }

    fn get_ifname(&self, ip: &IpAddr) -> Option<(String, Option<MacAddr>)> {
        if let Some(ifname) = self.ip_to_ifname.get(ip) {
            Some(ifname.clone())
        } else {
            self.reload_ip_to_ifname();
            self.ip_to_ifname.get(ip).map(|s| s.clone())
        }
    }
}

fn faketcp_transport_label(driver_type: &str) -> String {
    format!("faketcp_{}", driver_type)
}

async fn create_tun_off_runtime(
    interface_name: String,
    src_addr: Option<SocketAddr>,
    dst_addr: SocketAddr,
    net_ns: NetNS,
) -> Result<Arc<dyn stack::Tun>, TunnelError> {
    tokio::task::spawn_blocking(move || {
        net_ns.run(|| create_tun(&interface_name, src_addr, dst_addr))
    })
    .await
    .map_err(|e| TunnelError::InternalError(format!("faketcp create_tun task failed: {e}")))?
    .map_err(Into::into)
}

pub(crate) struct FakeTcpSocketListener {
    addr: url::Url,
    net_ns: NetNS,
    os_listener: Option<tokio::net::TcpListener>,
    // interface_name -> (bound local ip, fake tcp stack)
    stack_map: DashMap<String, (IpAddr, Arc<stack::Stack>)>,
    // a cache from ip addr to interface name
    ip_to_ifname: IpToIfNameCache,
}

impl std::fmt::Debug for FakeTcpSocketListener {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FakeTcpSocketListener")
            .field("addr", &self.addr)
            .field("net_ns", &self.net_ns)
            .field("listening", &self.os_listener.is_some())
            .finish()
    }
}

impl FakeTcpSocketListener {
    pub(crate) fn new(addr: url::Url, net_ns: NetNS) -> Self {
        FakeTcpSocketListener {
            addr,
            net_ns,
            os_listener: None,
            stack_map: DashMap::new(),
            ip_to_ifname: IpToIfNameCache::new(),
        }
    }

    async fn do_accept(&mut self) -> Result<AcceptResult, TunnelError> {
        loop {
            match self.os_listener.as_mut().unwrap().accept().await {
                Ok((s, remote_addr)) => {
                    let Ok(local_addr) = s.local_addr() else {
                        tracing::warn!("accept fail with local_addr error");
                        continue;
                    };
                    let Some((interface_name, mac)) = self
                        .net_ns
                        .run(|| self.ip_to_ifname.get_ifname(&local_addr.ip()))
                    else {
                        tracing::warn!("accept fail with interface_name error");
                        continue;
                    };
                    return Ok(AcceptResult {
                        socket: s,
                        local_addr,
                        remote_addr,
                        interface_name,
                        mac,
                    });
                }
                Err(e) => {
                    use std::io::ErrorKind::*;
                    if matches!(
                        e.kind(),
                        NotConnected | ConnectionAborted | ConnectionRefused | ConnectionReset
                    ) {
                        tracing::warn!(?e, "accept fail with retryable error: {:?}", e);
                        continue;
                    }
                    tracing::warn!(?e, "accept fail");
                    return Err(e.into());
                }
            }
        }
    }

    async fn ensure_stack(
        &self,
        interface_name: &str,
        local_socket_addr: SocketAddr,
        mac: Option<MacAddr>,
    ) -> Result<Arc<stack::Stack>, TunnelError> {
        if let Some(entry) = self.stack_map.get(interface_name) {
            let (bound_ip, stack) = entry.clone();
            drop(entry);

            if bound_ip == local_socket_addr.ip() && !stack.is_closed() {
                return Ok(stack);
            }

            if stack.is_closed() {
                tracing::warn!(
                    interface_name,
                    "fake_tcp stack reader_task finished, recreating stack"
                );
            } else {
                tracing::debug!(
                    interface_name,
                    old_ip = %bound_ip,
                    new_ip = %local_socket_addr.ip(),
                    "recreating fake_tcp stack for new local IP"
                );
            }
            self.stack_map.remove(interface_name);
        }

        let tun = create_tun_off_runtime(
            interface_name.to_string(),
            None,
            local_socket_addr,
            self.net_ns.clone(),
        )
        .await?;
        tracing::info!(
            ?local_socket_addr,
            "create new stack with interface_name: {:?}",
            interface_name
        );
        let stack = Arc::new(stack::Stack::new(tun, mac));
        self.stack_map.insert(
            interface_name.to_string(),
            (local_socket_addr.ip(), stack.clone()),
        );

        Ok(stack)
    }

    async fn get_stack(
        &self,
        accept_result: &AcceptResult,
    ) -> Result<Arc<stack::Stack>, TunnelError> {
        self.ensure_stack(
            &accept_result.interface_name,
            accept_result.local_addr,
            accept_result.mac,
        )
        .await
    }

    async fn prewarm_stack(&self, actual_addr: SocketAddr) {
        if !actual_addr.ip().is_unspecified() {
            let if_info = self
                .net_ns
                .run(|| self.ip_to_ifname.get_ifname(&actual_addr.ip()));
            if let Some((interface_name, mac)) = if_info
                && let Err(error) = self.ensure_stack(&interface_name, actual_addr, mac).await
            {
                tracing::debug!(?error, %actual_addr, interface_name, "faketcp prewarm failed");
            }
            return;
        }

        let targets = self.net_ns.run(|| {
            self.ip_to_ifname.reload_ip_to_ifname();
            let Ok(interfaces) = network_interface::NetworkInterface::show() else {
                return Vec::new();
            };
            let want_v4 = actual_addr.is_ipv4();
            let mut per_iface = Vec::new();
            for iface in interfaces {
                let mac = iface.mac_addr.as_deref().and_then(parse_mac_addr);
                let mut candidates: Vec<IpAddr> = iface
                    .addr
                    .iter()
                    .map(|addr| addr.ip())
                    .filter(|ip| ip.is_ipv4() == want_v4)
                    .collect();
                // Prefer non-link-local addresses on each interface so the BPF filter
                // binds to the routable interface address rather than fe80:: / 169.254.x.x.
                candidates.sort_by_key(|ip| match ip {
                    IpAddr::V4(v4) => v4.is_link_local(),
                    IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
                });
                if let Some(ip) = candidates.into_iter().next() {
                    per_iface.push((iface.name, SocketAddr::new(ip, actual_addr.port()), mac));
                }
            }
            per_iface
        });

        for (interface_name, local_addr, mac) in targets {
            if let Err(error) = self.ensure_stack(&interface_name, local_addr, mac).await {
                tracing::debug!(?error, %local_addr, interface_name, "faketcp prewarm failed");
            }
        }
    }
}

fn build_os_socket_reader_task(mut socket: TcpStream) -> AbortOnDropHandle<()> {
    AbortOnDropHandle::new(tokio::spawn(async move {
        // read the os socket until it's closed
        let mut buf = [0u8; 1024];
        while let Ok(size) = socket.read(&mut buf).await {
            tracing::trace!("read {} bytes from os socket", size);
            if size == 0 {
                break;
            }
        }
        tracing::info!("FakeTcpSocketListener os socket closed");
    }))
}

pub(crate) struct FakeTcpSocket {
    socket: Arc<stack::Socket>,
    incoming: flume::r#async::RecvStream<'static, bytes::Bytes>,
    read_buf: BytesMut,
    read_closed: bool,
    transport_label: String,
    _lifetime_guard: Box<dyn Send + Sync>,
}

impl FakeTcpSocket {
    fn new<T>(socket: stack::Socket, transport_label: String, lifetime_guard: T) -> Self
    where
        T: Send + Sync + 'static,
    {
        let incoming = socket.incoming_stream();
        Self {
            socket: Arc::new(socket),
            incoming,
            read_buf: BytesMut::new(),
            read_closed: false,
            transport_label,
            _lifetime_guard: Box::new(lifetime_guard),
        }
    }
}

impl AsyncRead for FakeTcpSocket {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if output.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }

        loop {
            if !this.read_buf.is_empty() {
                let length = this.read_buf.len().min(output.remaining());
                output.put_slice(&this.read_buf.split_to(length));
                return Poll::Ready(Ok(()));
            }
            if this.read_closed || this.socket.state_is_idle() {
                this.read_closed = true;
                return Poll::Ready(Ok(()));
            }
            match Pin::new(&mut this.incoming).poll_next(context) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    this.read_closed = true;
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(raw_buf)) => {
                    if this
                        .socket
                        .process_established_packet(&raw_buf, &mut this.read_buf)
                        .is_none()
                    {
                        this.read_closed = true;
                        return Poll::Ready(Ok(()));
                    }
                }
            }
        }
    }
}

impl AsyncWrite for FakeTcpSocket {
    fn poll_write(
        self: Pin<&mut Self>,
        _context: &mut TaskContext<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buffer.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let chunk_len = buffer.len().min(FAKE_TCP_MSS);
        match self.socket.try_send(&buffer[..chunk_len]) {
            Ok(()) => Poll::Ready(Ok(chunk_len)),
            Err(stack::FakeTcpTrySendError::WouldBlock) => {
                tracing::debug!(
                    len = chunk_len,
                    "FakeTCP socket dropped outgoing segment on transient WouldBlock"
                );
                Poll::Ready(Ok(chunk_len))
            }
            Err(stack::FakeTcpTrySendError::Closed) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "FakeTCP socket closed",
            ))),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _context: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _context: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        self.socket.close();
        Poll::Ready(Ok(()))
    }
}

impl VirtualTcpSocket for FakeTcpSocket {
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.socket.local_addr())
    }

    fn peer_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.socket.remote_addr())
    }

    fn transport_label(&self) -> Option<&str> {
        Some(&self.transport_label)
    }
}

#[derive(Debug)]
struct AcceptResult {
    socket: TcpStream,
    local_addr: SocketAddr,
    remote_addr: SocketAddr,
    interface_name: String,
    mac: Option<MacAddr>,
}

impl FakeTcpSocketListener {
    pub(crate) async fn accept_socket(&mut self) -> Result<FakeTcpSocket, TunnelError> {
        tracing::debug!("FakeTcpSocketListener waiting for accept");
        let (res, stack, socket) = loop {
            let res = self.do_accept().await?;
            let stack = self.get_stack(&res).await?;
            let socket = stack.try_alloc_established_socket(
                res.local_addr,
                res.remote_addr,
                stack::State::Established,
            );
            let Some(socket) = socket else {
                tracing::warn!(
                    interface_name = res.interface_name,
                    "fake_tcp stack closed while accepting connection, dropping accepted socket"
                );
                self.stack_map.remove(&res.interface_name);
                continue;
            };
            break (res, stack, socket);
        };

        tracing::info!(
            ?res,
            remote = socket.remote_addr().to_string(),
            "FakeTcpSocketListener accepted connection"
        );

        let transport_label = faketcp_transport_label(stack.driver_type());
        Ok(FakeTcpSocket::new(
            socket,
            transport_label,
            (build_os_socket_reader_task(res.socket), stack),
        ))
    }

    async fn listen_socket(&mut self) -> Result<(), TunnelError> {
        let bind_addr = self
            .net_ns
            .run_async(|| SocketAddr::from_url(self.addr.clone(), IpVersion::Both))
            .await?;
        let os_listener = self.net_ns.run(|| {
            let socket = if bind_addr.is_ipv4() {
                tokio::net::TcpSocket::new_v4()?
            } else {
                let socket = tokio::net::TcpSocket::new_v6()?;
                socket2::SockRef::from(&socket).set_only_v6(true)?;
                socket
            };
            #[cfg(not(target_os = "windows"))]
            socket.set_reuseaddr(true)?;
            socket.bind(bind_addr)?;
            socket.listen(1024)
        })?;
        let actual_addr = os_listener.local_addr()?;
        let _ = self.addr.set_port(Some(actual_addr.port()));
        tracing::info!(port = actual_addr.port(), %actual_addr, "FakeTcpSocketListener listening");
        self.os_listener = Some(os_listener);
        self.prewarm_stack(actual_addr).await;
        Ok(())
    }
}

#[async_trait::async_trait]
impl easytier_core::socket::SocketListener for FakeTcpSocketListener {
    type Accepted = FakeTcpSocket;

    async fn listen(&mut self) -> anyhow::Result<()> {
        Ok(self.listen_socket().await?)
    }

    async fn accept(&mut self) -> anyhow::Result<Self::Accepted> {
        Ok(self.accept_socket().await?)
    }

    fn local_url(&self) -> url::Url {
        self.addr.clone()
    }
}

fn get_local_ip_for_destination(destination: IpAddr) -> Option<IpAddr> {
    // 使用一个不可路由的、私有的、或回环地址创建一个临时的 socket，让内核自动选择源接口。
    // 对于 IPv4，使用 0.0.0.0; 对于 IPv6，使用 ::
    let bind_addr = if destination.is_ipv4() {
        IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0))
    } else {
        IpAddr::V6(std::net::Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 0))
    };

    // 绑定到一个临时端口 (0)
    let socket = UdpSocket::bind((bind_addr, 0)).ok()?;

    // 尝试连接到目标地址。这不会真正发送数据包，只是让内核确定路由。
    socket.connect((destination, 80)).ok()?; // 使用一个常见的端口，例如 80

    // 获取 socket 的本地地址信息
    socket.local_addr().map(|addr| addr.ip()).ok()
}

async fn connect_socket_with_cache(
    remote_addr: SocketAddr,
    socket_mark: Option<u32>,
    ip_to_if_name: &IpToIfNameCache,
    net_ns: NetNS,
) -> Result<FakeTcpSocket, TunnelError> {
    let (local_addr, interface_name, mac, os_socket) = net_ns.run(|| {
        let local_ip = get_local_ip_for_destination(remote_addr.ip())
            .ok_or(TunnelError::InternalError("Failed to get local ip".into()))?;

        let (os_socket, bind_addr) = if remote_addr.is_ipv4() {
            (
                tokio::net::TcpSocket::new_v4()?,
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            )
        } else {
            (
                tokio::net::TcpSocket::new_v6()?,
                SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0),
            )
        };
        // SO_MARK applies only to the kernel-visible "decoy" socket below.
        // The actual FakeTCP payload travels via crafted segments written
        // straight to the TUN device, which the kernel doesn't tag with
        // SO_MARK. Operators relying on fwmark for FakeTCP must mark the
        // TUN device's traffic with a separate nftables/iptables rule.
        crate::tunnel::common::apply_socket_mark(&socket2::SockRef::from(&os_socket), socket_mark)?;
        os_socket.bind(bind_addr)?;
        let local_addr = SocketAddr::new(local_ip, os_socket.local_addr()?.port());

        let (interface_name, mac) =
            ip_to_if_name
                .get_ifname(&local_ip)
                .ok_or(TunnelError::InternalError(
                    "Failed to get interface name".into(),
                ))?;
        Ok::<_, TunnelError>((local_addr, interface_name, mac, os_socket))
    })?;

    let tun = create_tun_off_runtime(interface_name, Some(remote_addr), local_addr, net_ns).await?;
    let stack = stack::Stack::new(tun, mac);
    let transport_label = faketcp_transport_label(stack.driver_type());

    let socket = stack
        .try_alloc_established_socket(local_addr, remote_addr, stack::State::SynSent)
        .ok_or(TunnelError::InternalError(
            "FakeTCP stack closed while allocating socket".into(),
        ))?;

    let os_stream = os_socket.connect(remote_addr).await?;

    tracing::info!(?remote_addr, "FakeTCP socket connecting");

    let mut buf = BytesMut::new();
    socket
        .recv(&mut buf)
        .await
        .ok_or(TunnelError::InternalError(
            "Failed to recv bytes to establish connection".into(),
        ))?;

    tracing::info!(local_addr = ?socket.local_addr(), "FakeTCP socket connected");

    Ok(FakeTcpSocket::new(
        socket,
        transport_label,
        (build_os_socket_reader_task(os_stream), stack),
    ))
}

pub(crate) async fn connect_socket(
    remote_addr: SocketAddr,
    socket_mark: Option<u32>,
    net_ns: NetNS,
) -> Result<FakeTcpSocket, TunnelError> {
    connect_socket_with_cache(remote_addr, socket_mark, &IpToIfNameCache::new(), net_ns).await
}

#[cfg(test)]
mod tests {
    use easytier_core::socket::SocketListener;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[tokio::test]
    async fn faketcp_socket_pingpong() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            #[cfg(target_family = "unix")]
            {
                if unsafe { nix::libc::geteuid() } != 0 {
                    return;
                }
            }

            let mut listener = FakeTcpSocketListener::new(
                "faketcp://0.0.0.0:31011".parse().unwrap(),
                NetNS::new(None),
            );
            listener.listen().await.unwrap();
            let (server_ready_tx, server_ready_rx) = tokio::sync::oneshot::channel();

            let server = tokio::spawn(async move {
                let mut socket = listener.accept().await.unwrap();
                server_ready_tx.send(()).unwrap();
                let mut request = [0; 4];
                socket.read_exact(&mut request).await.unwrap();
                assert_eq!(&request, b"ping");
                socket.write_all(b"pong").await.unwrap();
            });

            let mut socket =
                connect_socket("127.0.0.1:31011".parse().unwrap(), None, NetNS::new(None))
                    .await
                    .unwrap();
            server_ready_rx.await.unwrap();
            socket.write_all(b"ping").await.unwrap();
            let mut response = [0; 4];
            socket.read_exact(&mut response).await.unwrap();
            assert_eq!(&response, b"pong");

            server.await.unwrap();
        })
        .await
        .expect("FakeTCP socket ping-pong timed out");
    }

    #[test]
    fn faketcp_listener_retains_configured_netns() {
        let listener = FakeTcpSocketListener::new(
            "faketcp://[::]:11013".parse().unwrap(),
            NetNS::new(Some("isolated-ns".to_owned())),
        );
        assert_eq!(listener.net_ns.name().as_deref(), Some("isolated-ns"));
    }

    #[tokio::test]
    async fn faketcp_socket_ipv6_pingpong() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            #[cfg(target_family = "unix")]
            {
                if unsafe { nix::libc::geteuid() } != 0 {
                    return;
                }
            }
            if get_local_ip_for_destination(std::net::Ipv6Addr::LOCALHOST.into()).is_none() {
                return;
            }

            let mut listener =
                FakeTcpSocketListener::new("faketcp://[::1]:0".parse().unwrap(), NetNS::new(None));
            listener.listen().await.unwrap();
            let port = listener.local_url().port().unwrap();
            let (server_ready_tx, server_ready_rx) = tokio::sync::oneshot::channel();

            let server = tokio::spawn(async move {
                let mut socket = listener.accept().await.unwrap();
                server_ready_tx.send(()).unwrap();
                let mut request = [0; 4];
                socket.read_exact(&mut request).await.unwrap();
                assert_eq!(&request, b"ping");
                socket.write_all(b"pong").await.unwrap();
            });

            let mut socket = connect_socket(
                SocketAddr::new(std::net::Ipv6Addr::LOCALHOST.into(), port),
                None,
                NetNS::new(None),
            )
            .await
            .unwrap();
            server_ready_rx.await.unwrap();
            socket.write_all(b"ping").await.unwrap();
            let mut response = [0; 4];
            socket.read_exact(&mut response).await.unwrap();
            assert_eq!(&response, b"pong");

            server.await.unwrap();
        })
        .await
        .expect("FakeTCP IPv6 socket ping-pong timed out");
    }

    #[tokio::test]
    async fn faketcp_poll_write_segments_mss_handles_idle_and_wouldblock_without_seq_drift() {
        use bytes::Bytes;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use tokio::io::AsyncWriteExt;

        struct ScriptedSendTun {
            sent: std::sync::Mutex<Vec<Bytes>>,
            fail_would_block: AtomicBool,
            rx: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Bytes>>,
        }

        #[async_trait::async_trait]
        impl stack::Tun for ScriptedSendTun {
            async fn recv(&self, packet: &mut BytesMut) -> Result<usize, io::Error> {
                let Some(next) = self.rx.lock().await.recv().await else {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"));
                };
                packet.extend_from_slice(&next);
                Ok(next.len())
            }

            fn try_send(&self, packet: &Bytes) -> Result<(), io::Error> {
                if self.fail_would_block.load(AtomicOrdering::Relaxed) {
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "busy"));
                }
                self.sent.lock().unwrap().push(packet.clone());
                Ok(())
            }

            fn driver_type(&self) -> &'static str {
                "scripted"
            }
        }

        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let tun = Arc::new(ScriptedSendTun {
            sent: std::sync::Mutex::new(Vec::new()),
            fail_would_block: AtomicBool::new(false),
            rx: tokio::sync::Mutex::new(rx),
        });
        let stack = stack::Stack::new(tun.clone(), None);
        let local: SocketAddr = "192.0.2.1:11013".parse().unwrap();
        let remote: SocketAddr = "198.51.100.2:40000".parse().unwrap();
        let raw_sock = stack
            .try_alloc_established_socket(local, remote, stack::State::Established)
            .unwrap();
        let mut socket = FakeTcpSocket::new(raw_sock, "faketcp_test".to_owned(), stack);

        // 1. Oversized write (> MSS) must be segmented into <= FAKE_TCP_MSS frames.
        let payload = vec![0x42u8; FAKE_TCP_MSS * 2 + 123];
        socket.write_all(&payload).await.unwrap();
        {
            let sent = tun.sent.lock().unwrap();
            assert_eq!(sent.len(), 3);
            let mut seqs = Vec::new();
            let mut lens = Vec::new();
            for pkt in sent.iter() {
                let (_, _, _, tcp) = packet::parse_ip_packet(pkt).unwrap();
                seqs.push(tcp.seq_number().0 as u32);
                lens.push(tcp.payload().len());
                assert!(tcp.payload().len() <= FAKE_TCP_MSS);
            }
            assert_eq!(lens, vec![FAKE_TCP_MSS, FAKE_TCP_MSS, 123]);
            assert_eq!(
                seqs,
                vec![0, FAKE_TCP_MSS as u32, (FAKE_TCP_MSS * 2) as u32]
            );
        }

        // 2. Transient WouldBlock does NOT return Err(WouldBlock) and does NOT advance seq.
        tun.fail_would_block.store(true, AtomicOrdering::Relaxed);
        socket.write_all(b"dropped").await.unwrap();
        tun.fail_would_block.store(false, AtomicOrdering::Relaxed);
        socket.write_all(b"after").await.unwrap();
        {
            let sent = tun.sent.lock().unwrap();
            assert_eq!(sent.len(), 4);
            let (_, _, _, tcp) = packet::parse_ip_packet(&sent[3]).unwrap();
            assert_eq!(tcp.seq_number().0 as u32, payload.len() as u32);
            assert_eq!(tcp.payload(), b"after");
        }

        // 3. Shutdown transitions to State::Idle; subsequent write returns BrokenPipe (no panic).
        socket.shutdown().await.unwrap();
        let err = socket.write_all(b"after-close").await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }
}
