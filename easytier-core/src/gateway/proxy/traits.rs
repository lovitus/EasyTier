use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};

use bytes::Bytes;
use cidr::Ipv4Inet;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::socket::tcp::VirtualTcpSocket;

use super::tcp_proxy_engine::TcpProxyMode;
use super::udp_proxy_engine::UdpNatEntryId;

pub use super::icmp_host::{IcmpProxyHost, IcmpProxySocket, ProxyRuntimeError};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ProxyRuntimeSnapshot {
    pub local_inet: Option<Ipv4Inet>,
    pub virtual_ipv4: Option<Ipv4Addr>,
    pub no_tun: bool,
    pub enable_exit_node: bool,
    pub smoltcp_enabled: bool,
    pub latency_first: bool,
}

pub(crate) trait ProxyRuntimeInfo: Send + Sync {
    fn proxy_runtime_snapshot(&self) -> ProxyRuntimeSnapshot;
    fn is_ip_local_virtual_ip(&self, ip: &IpAddr) -> bool;
    fn low_memory_smoltcp(&self) -> bool {
        cfg!(any(target_arch = "wasm32", target_pointer_width = "32"))
    }
}

pub(crate) trait WrappedTcpDestinationRuntime: Send + Sync {
    fn is_ip_local_virtual_ip(&self, ip: &IpAddr) -> bool;
    fn no_tun(&self) -> bool;
    fn should_deny_tcp_proxy(&self, dst: SocketAddr) -> bool;
}

#[async_trait::async_trait]
pub(crate) trait IcmpProxyRuntime: ProxyRuntimeInfo {
    type Socket: IcmpProxySocket + ?Sized;

    async fn start_icmp(&self) -> Result<Arc<Self::Socket>, ProxyRuntimeError>;

    fn stop_icmp(&self);
}

#[async_trait::async_trait]
pub(crate) trait UdpProxyResponseSink: Send + Sync {
    async fn handle_socket_response(
        &self,
        entry_id: UdpNatEntryId,
        src: SocketAddr,
        payload: Bytes,
    );
}

pub(crate) trait UdpProxyPolicy: ProxyRuntimeInfo {
    fn should_deny_udp_proxy(&self, dst: SocketAddr) -> bool;
    fn udp_response_ipv4_mtu(&self) -> usize;
}

#[async_trait::async_trait]
pub(crate) trait UdpProxyRuntime: ProxyRuntimeInfo {
    fn should_deny_udp_proxy(&self, dst: SocketAddr) -> bool;
    fn udp_response_ipv4_mtu(&self) -> usize;

    async fn send_udp_to_socket(
        &self,
        entry_id: UdpNatEntryId,
        dst: SocketAddr,
        payload: Bytes,
        response_sink: Weak<dyn UdpProxyResponseSink>,
    ) -> Result<(), ProxyRuntimeError>;

    fn close_udp_socket(&self, entry_id: UdpNatEntryId);
}

pub trait TcpProxyStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T> TcpProxyStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

/// Wraps a [`VirtualTcpSocket`] so callers can request an abortive TCP `RST`
/// (`SO_LINGER(0)`) on drop whenever the paired proxy stream terminates
/// abnormally, instead of silently converting a reset into clean EOF.
pub(crate) struct AbortableVirtualTcpStream<S: VirtualTcpSocket> {
    inner: S,
    abort_on_drop: Arc<AtomicBool>,
}

impl<S: VirtualTcpSocket> AbortableVirtualTcpStream<S> {
    pub(crate) fn new(inner: S, abort_on_drop: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            abort_on_drop,
        }
    }
}

impl<S: VirtualTcpSocket> Drop for AbortableVirtualTcpStream<S> {
    fn drop(&mut self) {
        if self.abort_on_drop.load(Ordering::Acquire) {
            self.inner.set_abortive_close();
        }
    }
}

impl<S: VirtualTcpSocket> AsyncRead for AbortableVirtualTcpStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: VirtualTcpSocket> AsyncWrite for AbortableVirtualTcpStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Tracks forward I/O progress on a local proxy/client socket so post-double-FIN
/// drain watchdogs allow actively draining readers to finish while aborting
/// permanently stalled writers.
pub(crate) struct ProgressTrackedStream<S> {
    inner: S,
    progress_ticks: Arc<atomic_shim::AtomicU64>,
}

impl<S> ProgressTrackedStream<S> {
    pub(crate) fn new(inner: S) -> (Self, Arc<atomic_shim::AtomicU64>) {
        let progress_ticks = Arc::new(atomic_shim::AtomicU64::new(0));
        (
            Self {
                inner,
                progress_ticks: progress_ticks.clone(),
            },
            progress_ticks,
        )
    }

    #[cfg(feature = "proxy-smoltcp-stack")]
    pub(crate) fn inner_mut(&mut self) -> &mut S {
        &mut self.inner
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ProgressTrackedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(res, Poll::Ready(Ok(()))) {
            self.progress_ticks.fetch_add(1, Ordering::Release);
        }
        res
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ProgressTrackedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let res = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = res
            && n > 0
        {
            self.progress_ticks.fetch_add(1, Ordering::Release);
        }
        res
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let res = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(n)) = res
            && n > 0
        {
            self.progress_ticks.fetch_add(1, Ordering::Release);
        }
        res
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let res = Pin::new(&mut self.inner).poll_flush(cx);
        if matches!(res, Poll::Ready(Ok(()))) {
            self.progress_ticks.fetch_add(1, Ordering::Release);
        }
        res
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let res = Pin::new(&mut self.inner).poll_shutdown(cx);
        if matches!(res, Poll::Ready(Ok(()))) {
            self.progress_ticks.fetch_add(1, Ordering::Release);
        }
        res
    }
}

pub(crate) type BoxLifecycleFuture =
    Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>;
pub(crate) type PostFinDrainSignal = (BoxLifecycleFuture, std::time::Duration);

pub(crate) async fn wait_post_fin_drain_stall(
    post_fin_drain: Option<PostFinDrainSignal>,
    progress: Arc<atomic_shim::AtomicU64>,
) -> io::Error {
    match post_fin_drain {
        Some((closed_waiter, stall_window)) => {
            closed_waiter.await;
            let mut last_ticks = progress.load(Ordering::Acquire);
            loop {
                crate::foundation::time::sleep(stall_window).await;
                let now_ticks = progress.load(Ordering::Acquire);
                if now_ticks == last_ticks {
                    return io::Error::new(
                        io::ErrorKind::TimedOut,
                        "initiator post-FIN local socket drain stalled without progress",
                    );
                }
                last_ticks = now_ticks;
            }
        }
        None => std::future::pending().await,
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TcpProxyConnectContext {
    pub src: SocketAddr,
    pub real_dst: SocketAddr,
    pub mapped_dst: SocketAddr,
    pub admission_generation: u64,
}

pub(crate) trait TcpProxyRuntime: ProxyRuntimeInfo {
    fn should_deny_tcp_proxy(&self, dst: SocketAddr) -> bool;

    fn record_tcp_proxy_connect(&self, ctx: TcpProxyConnectContext, socket_dst: SocketAddr);

    fn validate_l4_mux_syn_release(
        &self,
        _src: SocketAddr,
        _dst: SocketAddr,
        _admission_generation: u64,
    ) -> bool {
        true
    }

    fn with_valid_l4_mux_syn_release(
        &self,
        src: SocketAddr,
        dst: SocketAddr,
        admission_generation: u64,
        f: &mut dyn FnMut() -> super::tcp_proxy_engine::TcpProxyPacketAction,
    ) -> Option<super::tcp_proxy_engine::TcpProxyPacketAction> {
        if self.validate_l4_mux_syn_release(src, dst, admission_generation) {
            Some(f())
        } else {
            None
        }
    }
}

#[async_trait::async_trait]
pub(crate) trait TcpProxyDestinationConnector: Send + Sync + 'static {
    type DstStream: TcpProxyStream + 'static;

    async fn connect(&self, src: SocketAddr, dst: SocketAddr) -> anyhow::Result<Self::DstStream>;

    async fn connect_abortable(
        &self,
        src: SocketAddr,
        dst: SocketAddr,
        _abort_on_drop: Arc<AtomicBool>,
    ) -> anyhow::Result<Self::DstStream> {
        self.connect(src, dst).await
    }

    async fn connect_with_context(
        &self,
        ctx: TcpProxyConnectContext,
        socket_dst: SocketAddr,
        abort_on_drop: Arc<AtomicBool>,
    ) -> anyhow::Result<Self::DstStream> {
        self.connect_abortable(ctx.src, socket_dst, abort_on_drop)
            .await
    }

    fn reset_signal(
        &self,
        _stream: &Self::DstStream,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>> {
        Box::pin(std::future::pending())
    }

    fn post_fin_drain_signal(&self, _stream: &Self::DstStream) -> Option<PostFinDrainSignal> {
        None
    }

    fn proxy_mode(&self) -> TcpProxyMode;
}
