use std::{
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use easytier_core::{
    socket::tcp::{
        TcpBindOptions, TcpConnectOptions, TcpListenOptions, TcpListenPurpose, TcpSocketPurpose,
        VirtualTcpListener, VirtualTcpSocket, VirtualTcpSplit,
    },
    tunnel::TunnelError,
};
use socket2::{SockRef, TcpKeepalive};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpSocket, TcpStream},
};

use crate::{
    common::netns::NetNS,
    socket_protector::protect_native_socket,
    tunnel::common::{BindDev, apply_socket_mark, bind},
};

enum RuntimeTcpSocketInner {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
    #[cfg(feature = "faketcp")]
    FakeTcp(crate::socket::fake_tcp::FakeTcpSocket),
}

pub struct RuntimeTcpSocket {
    inner: RuntimeTcpSocketInner,
}

impl RuntimeTcpSocket {
    pub(crate) fn new(stream: TcpStream) -> Self {
        if let Err(error) = stream.set_nodelay(true) {
            tracing::warn!(?error, "set_nodelay failed for tcp stream");
        }
        Self {
            inner: RuntimeTcpSocketInner::Tcp(stream),
        }
    }

    #[cfg(unix)]
    pub(crate) fn from_unix(stream: UnixStream) -> Self {
        Self {
            inner: RuntimeTcpSocketInner::Unix(stream),
        }
    }

    #[cfg(feature = "faketcp")]
    pub(crate) fn from_fake_tcp(socket: crate::socket::fake_tcp::FakeTcpSocket) -> Self {
        Self {
            inner: RuntimeTcpSocketInner::FakeTcp(socket),
        }
    }
}

#[cfg(unix)]
pub(crate) fn url_from_unix_socket_addr(addr: tokio::net::unix::SocketAddr) -> Option<url::Url> {
    addr.as_pathname()
        .and_then(|path| path.to_str())
        .and_then(|path| format!("unix://{path}").parse().ok())
}

impl AsyncRead for RuntimeTcpSocket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut self.inner {
            RuntimeTcpSocketInner::Tcp(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(unix)]
            RuntimeTcpSocketInner::Unix(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(feature = "faketcp")]
            RuntimeTcpSocketInner::FakeTcp(socket) => Pin::new(socket).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for RuntimeTcpSocket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.inner {
            RuntimeTcpSocketInner::Tcp(stream) => Pin::new(stream).poll_write(cx, buf),
            #[cfg(unix)]
            RuntimeTcpSocketInner::Unix(stream) => Pin::new(stream).poll_write(cx, buf),
            #[cfg(feature = "faketcp")]
            RuntimeTcpSocketInner::FakeTcp(socket) => Pin::new(socket).poll_write(cx, buf),
        }
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match &mut self.inner {
            RuntimeTcpSocketInner::Tcp(stream) => Pin::new(stream).poll_write_vectored(cx, bufs),
            #[cfg(unix)]
            RuntimeTcpSocketInner::Unix(stream) => Pin::new(stream).poll_write_vectored(cx, bufs),
            #[cfg(feature = "faketcp")]
            RuntimeTcpSocketInner::FakeTcp(socket) => {
                Pin::new(socket).poll_write_vectored(cx, bufs)
            }
        }
    }

    fn is_write_vectored(&self) -> bool {
        match &self.inner {
            RuntimeTcpSocketInner::Tcp(stream) => stream.is_write_vectored(),
            #[cfg(unix)]
            RuntimeTcpSocketInner::Unix(stream) => stream.is_write_vectored(),
            #[cfg(feature = "faketcp")]
            RuntimeTcpSocketInner::FakeTcp(socket) => socket.is_write_vectored(),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.inner {
            RuntimeTcpSocketInner::Tcp(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(unix)]
            RuntimeTcpSocketInner::Unix(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(feature = "faketcp")]
            RuntimeTcpSocketInner::FakeTcp(socket) => Pin::new(socket).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.inner {
            RuntimeTcpSocketInner::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(unix)]
            RuntimeTcpSocketInner::Unix(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(feature = "faketcp")]
            RuntimeTcpSocketInner::FakeTcp(socket) => Pin::new(socket).poll_shutdown(cx),
        }
    }
}

impl VirtualTcpSocket for RuntimeTcpSocket {
    fn into_split(self) -> VirtualTcpSplit {
        match self.inner {
            RuntimeTcpSocketInner::Tcp(stream) => {
                let (reader, writer) = stream.into_split();
                (Box::new(reader), Box::new(writer))
            }
            #[cfg(unix)]
            RuntimeTcpSocketInner::Unix(stream) => {
                let (reader, writer) = stream.into_split();
                (Box::new(reader), Box::new(writer))
            }
            #[cfg(feature = "faketcp")]
            RuntimeTcpSocketInner::FakeTcp(socket) => {
                let (reader, writer) = tokio::io::split(socket);
                (Box::new(reader), Box::new(writer))
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        match &self.inner {
            RuntimeTcpSocketInner::Tcp(stream) => stream.local_addr(),
            #[cfg(unix)]
            RuntimeTcpSocketInner::Unix(_) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Unix stream has no IP local address",
            )),
            #[cfg(feature = "faketcp")]
            RuntimeTcpSocketInner::FakeTcp(socket) => socket.local_addr(),
        }
    }

    fn peer_addr(&self) -> io::Result<SocketAddr> {
        match &self.inner {
            RuntimeTcpSocketInner::Tcp(stream) => stream.peer_addr(),
            #[cfg(unix)]
            RuntimeTcpSocketInner::Unix(_) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Unix stream has no IP peer address",
            )),
            #[cfg(feature = "faketcp")]
            RuntimeTcpSocketInner::FakeTcp(socket) => socket.peer_addr(),
        }
    }

    fn transport_label(&self) -> Option<&str> {
        match &self.inner {
            #[cfg(feature = "faketcp")]
            RuntimeTcpSocketInner::FakeTcp(socket) => socket.transport_label(),
            RuntimeTcpSocketInner::Tcp(_) => None,
            #[cfg(unix)]
            RuntimeTcpSocketInner::Unix(_) => None,
        }
    }

    fn set_abortive_close(&mut self) {
        if let RuntimeTcpSocketInner::Tcp(stream) = &self.inner {
            let _ = SockRef::from(stream).set_linger(Some(Duration::ZERO));
        }
    }
}

#[derive(Debug)]
pub struct RuntimeTcpListener {
    listener: TcpListener,
    purpose: TcpListenPurpose,
    need_protect: bool,
}

#[async_trait::async_trait]
impl VirtualTcpListener for RuntimeTcpListener {
    type Socket = RuntimeTcpSocket;

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    async fn accept(&self) -> io::Result<(Self::Socket, SocketAddr)> {
        let (stream, addr) = self.listener.accept().await?;
        protect_native_socket(&SockRef::from(&stream), self.need_protect).await?;
        match self.purpose {
            TcpListenPurpose::ProxyNat => prepare_proxy_tcp_socket(&stream)?,
            TcpListenPurpose::DirectConnect
            | TcpListenPurpose::ManualConnect
            | TcpListenPurpose::HolePunch => prepare_tunnel_tcp_socket(&stream),
            _ => {}
        }
        Ok((RuntimeTcpSocket::new(stream), addr))
    }
}

fn unspecified_bind_addr(remote_addr: SocketAddr) -> SocketAddr {
    match remote_addr {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::from([0, 0, 0, 0]), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::from([0, 0, 0, 0, 0, 0, 0, 0]), 0),
    }
}

fn bind_dev_from_options(options: &TcpBindOptions, local_addr_was_defaulted: bool) -> BindDev {
    options
        .bind_device
        .clone()
        .map(BindDev::from)
        .unwrap_or_else(|| {
            if local_addr_was_defaulted {
                BindDev::Disabled
            } else {
                BindDev::Auto
            }
        })
}

async fn bind_tcp_socket(
    remote_addr: SocketAddr,
    bind_options: &TcpBindOptions,
) -> Result<TcpSocket, TunnelError> {
    let (bind_addr, local_addr_was_defaulted) = match bind_options.local_addr {
        Some(addr) => (addr, false),
        None => (unspecified_bind_addr(remote_addr), true),
    };
    let bind_dev = bind_dev_from_options(bind_options, local_addr_was_defaulted);

    bind::<TcpSocket>()
        .addr(bind_addr)
        .dev(bind_dev)
        .net_ns(NetNS::from_socket_context(&bind_options.context))
        .only_v6(bind_options.only_v6)
        .reuse_addr(native_reuse_addr(bind_options))
        .reuse_port(bind_options.reuse_port)
        .maybe_socket_mark(bind_options.context.socket_mark)
        .need_protect(bind_options.need_protect)
        .call()
        .await
}

pub(crate) async fn create_tcp_socket(
    remote_addr: SocketAddr,
    bind_options: &TcpBindOptions,
) -> Result<TcpSocket, TunnelError> {
    if must_bind_before_connect(bind_options) {
        return bind_tcp_socket(remote_addr, bind_options).await;
    }
    // A network namespace is a thread property, but the socket retains its
    // namespace after creation. Never keep the guard across connect().await.
    let socket =
        NetNS::from_socket_context(&bind_options.context).run(|| -> Result<_, TunnelError> {
            let socket = if remote_addr.is_ipv4() {
                TcpSocket::new_v4()?
            } else {
                TcpSocket::new_v6()?
            };
            apply_socket_mark(
                &socket2::SockRef::from(&socket),
                bind_options.context.socket_mark,
            )?;
            Ok(socket)
        })?;
    protect_native_socket(&SockRef::from(&socket), bind_options.need_protect).await?;
    Ok(socket)
}

fn must_bind_before_connect(bind_options: &TcpBindOptions) -> bool {
    bind_options.local_addr.is_some()
        || bind_options.bind_device.is_some()
        || bind_options.reuse_port
        || bind_options.only_v6
        || bind_options
            .reuse_addr
            .is_some_and(|reuse_addr| reuse_addr != native_reuse_addr_default())
}

fn native_reuse_addr_default() -> bool {
    !cfg!(target_os = "windows")
}

fn native_reuse_addr(bind_options: &TcpBindOptions) -> bool {
    bind_options
        .reuse_addr
        .unwrap_or_else(native_reuse_addr_default)
}

pub(crate) async fn bind_tcp_listener(
    options: TcpListenOptions,
) -> Result<RuntimeTcpListener, TunnelError> {
    let purpose = options.purpose;
    let mut bind_options = options.bind;
    let addr = bind_options.local_addr.ok_or_else(|| {
        TunnelError::InvalidAddr("tcp listener requires a local bind address".to_owned())
    })?;
    if bind_options.bind_device.is_none() && purpose == TcpListenPurpose::PortLease {
        bind_options.bind_device = Some(String::new());
    }
    let listener = create_tcp_socket(addr, &bind_options).await?.listen(1024)?;
    Ok(RuntimeTcpListener {
        listener,
        purpose,
        need_protect: bind_options.need_protect,
    })
}

pub(crate) async fn connect_tcp(
    options: TcpConnectOptions,
) -> Result<RuntimeTcpSocket, TunnelError> {
    let remote_addr = options.remote_addr;
    let purpose = options.purpose;
    let bind_options = options.bind;

    let socket = create_tcp_socket(remote_addr, &bind_options).await?;
    let stream = socket.connect(remote_addr).await?;
    prepare_connected_tcp_socket(&stream, purpose)?;
    Ok(RuntimeTcpSocket::new(stream))
}

pub(crate) async fn connect_tcp_with_local_callback(
    options: TcpConnectOptions,
    on_bound: Box<dyn FnOnce(SocketAddr) -> bool + Send>,
) -> Result<RuntimeTcpSocket, TunnelError> {
    let remote_addr = options.remote_addr;
    let purpose = options.purpose;
    let mut bind_options = options.bind;
    if bind_options.local_addr.is_none() {
        bind_options.local_addr = Some(unspecified_bind_addr(remote_addr));
    }

    let socket = create_tcp_socket(remote_addr, &bind_options).await?;
    let bound_addr = socket.local_addr()?;
    if !on_bound(bound_addr) {
        return Err(TunnelError::Shutdown);
    }
    let stream = socket.connect(remote_addr).await?;
    prepare_connected_tcp_socket(&stream, purpose)?;
    Ok(RuntimeTcpSocket::new(stream))
}

fn prepare_connected_tcp_socket(stream: &TcpStream, purpose: TcpSocketPurpose) -> io::Result<()> {
    match purpose {
        TcpSocketPurpose::ProxyNat => prepare_proxy_tcp_socket(stream),
        TcpSocketPurpose::StunProbe => SockRef::from(stream).set_linger(Some(Duration::ZERO)),
        TcpSocketPurpose::DirectConnect
        | TcpSocketPurpose::ManualConnect
        | TcpSocketPurpose::HolePunch => {
            prepare_tunnel_tcp_socket(stream);
            Ok(())
        }
        _ => Ok(()),
    }
}

pub(crate) fn prepare_tunnel_tcp_socket(stream: &TcpStream) {
    const TUNNEL_KEEPALIVE_IDLE: Duration = Duration::from_secs(60);
    const TUNNEL_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
    // 32 KiB TCP_NOTSENT_LOWAT: places zero cap on in-flight cwnd / high-BDP WAN windows
    // while keeping unsent sk_write_queue FIFO bloat tightly bounded downstream of
    // MpscTunnel's sparse-flow DRR scheduler (essential when L4Mux saturates outer TLS/TCP).
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    const TUNNEL_TCP_NOTSENT_LOWAT_BYTES: u32 = 32 * 1024;

    let keepalive = TcpKeepalive::new()
        .with_time(TUNNEL_KEEPALIVE_IDLE)
        .with_interval(TUNNEL_KEEPALIVE_INTERVAL);
    let _ = SockRef::from(stream).set_tcp_keepalive(&keepalive);

    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        if let Err(err) =
            SockRef::from(stream).set_tcp_notsent_lowat(TUNNEL_TCP_NOTSENT_LOWAT_BYTES)
            && !matches!(
                err.raw_os_error(),
                Some(nix::libc::ENOPROTOOPT) | Some(nix::libc::EOPNOTSUPP)
            )
        {
            tracing::debug!(
                ?err,
                lowat = TUNNEL_TCP_NOTSENT_LOWAT_BYTES,
                "set_tcp_notsent_lowat failed"
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd as _;

        // Darwin <netinet/tcp.h>: #define TCP_NOTSENT_LOWAT 0x201
        const MACOS_TCP_NOTSENT_LOWAT: nix::libc::c_int = 0x201;
        let lowat_val: nix::libc::c_int = TUNNEL_TCP_NOTSENT_LOWAT_BYTES as nix::libc::c_int;
        let _ = unsafe {
            nix::libc::setsockopt(
                stream.as_raw_fd(),
                nix::libc::IPPROTO_TCP,
                MACOS_TCP_NOTSENT_LOWAT,
                (&raw const lowat_val).cast(),
                std::mem::size_of::<nix::libc::c_int>() as nix::libc::socklen_t,
            )
        };
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd as _;

        // Best-effort upgrade tunnel TCP sockets from kernel default (typically cubic) to bbr
        // for lossy high-RTT WAN tunnels; silently ignore errors if tcp_bbr is unavailable.
        const BBR: &[u8] = b"bbr";
        unsafe {
            let _ = nix::libc::setsockopt(
                stream.as_raw_fd(),
                nix::libc::IPPROTO_TCP,
                nix::libc::TCP_CONGESTION,
                BBR.as_ptr().cast(),
                3,
            );
        }
    }
}

pub(crate) fn prepare_proxy_tcp_socket(stream: &TcpStream) -> io::Result<()> {
    const TCP_KEEPALIVE_TIME: std::time::Duration = std::time::Duration::from_secs(5);
    const TCP_KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
    #[cfg(not(target_os = "windows"))]
    const TCP_KEEPALIVE_RETRIES: u32 = 2;

    let keepalive = TcpKeepalive::new()
        .with_time(TCP_KEEPALIVE_TIME)
        .with_interval(TCP_KEEPALIVE_INTERVAL);

    #[cfg(not(target_os = "windows"))]
    let keepalive = keepalive.with_retries(TCP_KEEPALIVE_RETRIES);

    let socket = SockRef::from(stream);
    socket.set_tcp_keepalive(&keepalive)?;
    if let Err(error) = socket.set_tcp_nodelay(true) {
        tracing::warn!(?error, "set_nodelay failed, ignore it");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    #[tokio::test]
    async fn runtime_tcp_owned_split_preserves_full_duplex_and_shutdown() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (client, accepted) = tokio::join!(TcpStream::connect(address), listener.accept());
        let client = client.unwrap();
        let (mut server, _) = accepted.unwrap();
        let (mut reader, mut writer) = RuntimeTcpSocket::new(client).into_split();

        writer.write_all(b"client-to-server").await.unwrap();
        let mut from_client = [0; 16];
        server.read_exact(&mut from_client).await.unwrap();
        assert_eq!(&from_client, b"client-to-server");

        server.write_all(b"server-to-client").await.unwrap();
        let mut from_server = [0; 16];
        reader.read_exact(&mut from_server).await.unwrap();
        assert_eq!(&from_server, b"server-to-client");

        writer.shutdown().await.unwrap();
        let mut after_shutdown = [0; 1];
        assert_eq!(server.read(&mut after_shutdown).await.unwrap(), 0);
    }

    #[test]
    fn tcp_connect_binds_when_socket_option_requires_pre_connect_setup() {
        assert!(must_bind_before_connect(
            &TcpBindOptions::default().with_local_addr(Some("127.0.0.1:0".parse().unwrap()))
        ));
        assert!(must_bind_before_connect(
            &TcpBindOptions::default().with_reuse_port(true)
        ));
        assert!(must_bind_before_connect(
            &TcpBindOptions::default().with_only_v6(true)
        ));
        assert!(must_bind_before_connect(
            &TcpBindOptions::default().with_bind_device(Some("eth0".to_owned()))
        ));
        assert!(!must_bind_before_connect(&TcpBindOptions::default()));
        assert!(!must_bind_before_connect(
            &TcpBindOptions::default().with_reuse_addr(native_reuse_addr_default())
        ));
        assert!(must_bind_before_connect(
            &TcpBindOptions::default().with_reuse_addr(!native_reuse_addr_default())
        ));
        assert_eq!(
            native_reuse_addr(&TcpBindOptions::default()),
            native_reuse_addr_default()
        );
    }

    #[tokio::test]
    async fn runtime_tcp_socket_forwards_vectored_writes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (client, accepted) = tokio::join!(TcpStream::connect(address), listener.accept());
        let mut client = RuntimeTcpSocket::new(client.unwrap());
        let (mut server, _) = accepted.unwrap();

        assert!(client.is_write_vectored());
        let slices = [
            io::IoSlice::new(b"tls-record-1|"),
            io::IoSlice::new(b"tls-record-2|"),
            io::IoSlice::new(b"tls-record-3"),
        ];
        let total_len: usize = slices.iter().map(|s| s.len()).sum();
        let written = client.write_vectored(&slices).await.unwrap();
        assert_eq!(written, total_len);
        client.flush().await.unwrap();

        let mut received = vec![0u8; total_len];
        server.read_exact(&mut received).await.unwrap();
        assert_eq!(received, b"tls-record-1|tls-record-2|tls-record-3");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_tunnel_tcp_sockets_attempt_bbr_without_touching_proxy_nat() {
        use std::os::fd::AsRawFd as _;

        fn read_tcp_congestion(stream: &TcpStream) -> String {
            let mut buf = [0u8; 32];
            let mut len = buf.len() as nix::libc::socklen_t;
            let rc = unsafe {
                nix::libc::getsockopt(
                    stream.as_raw_fd(),
                    nix::libc::IPPROTO_TCP,
                    nix::libc::TCP_CONGESTION,
                    buf.as_mut_ptr().cast(),
                    &mut len,
                )
            };
            assert_eq!(rc, 0);
            let nul_pos = buf[..len as usize]
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(len as usize);
            String::from_utf8_lossy(&buf[..nul_pos]).into_owned()
        }

        let default_cc = std::fs::read_to_string("/proc/sys/net/ipv4/tcp_congestion_control")
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();

        let tunnel_listener = bind_tcp_listener(
            TcpListenOptions::direct_connect("127.0.0.1:0".parse().unwrap()).with_bind(
                TcpBindOptions::default()
                    .with_local_addr(Some("127.0.0.1:0".parse().unwrap()))
                    .with_need_protect(false),
            ),
        )
        .await
        .unwrap();
        let tunnel_addr = tunnel_listener.local_addr().unwrap();
        let (outbound, accepted) = tokio::join!(
            connect_tcp(
                TcpConnectOptions::direct_connect(tunnel_addr)
                    .with_bind(TcpBindOptions::default().with_need_protect(false))
            ),
            tunnel_listener.accept()
        );
        let outbound = outbound.unwrap();
        let (accepted_sock, _) = accepted.unwrap();

        // Read tcp_available_congestion_control AFTER prepare_tunnel_tcp_socket's setsockopt("bbr")
        // so demand-loaded tcp_bbr.ko on Linux kernels is visible and asserted.
        let bbr_available =
            std::fs::read_to_string("/proc/sys/net/ipv4/tcp_available_congestion_control")
                .map(|s| s.split_whitespace().any(|alg| alg == "bbr"))
                .unwrap_or(false);
        if bbr_available {
            let RuntimeTcpSocketInner::Tcp(out_stream) = &outbound.inner else {
                unreachable!()
            };
            let RuntimeTcpSocketInner::Tcp(in_stream) = &accepted_sock.inner else {
                unreachable!()
            };
            assert_eq!(read_tcp_congestion(out_stream), "bbr");
            assert_eq!(read_tcp_congestion(in_stream), "bbr");
        }

        // ProxyNat sockets must NOT force BBR when system default is non-bbr.
        let proxy_listener =
            bind_tcp_listener(TcpListenOptions::proxy_nat("127.0.0.1:0".parse().unwrap()))
                .await
                .unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let (proxy_out, proxy_in) = tokio::join!(
            connect_tcp(
                TcpConnectOptions::proxy_nat(proxy_addr)
                    .with_bind(TcpBindOptions::default().with_need_protect(false))
            ),
            proxy_listener.accept()
        );
        let proxy_out = proxy_out.unwrap();
        let _ = proxy_in.unwrap();
        if !default_cc.is_empty() && default_cc != "bbr" {
            let RuntimeTcpSocketInner::Tcp(proxy_stream) = &proxy_out.inner else {
                unreachable!()
            };
            assert_eq!(read_tcp_congestion(proxy_stream), default_cc);
        }
    }
}
