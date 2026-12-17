//! Host-listener adapter that translates SOCKS5 sessions into data-plane calls.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::{
    sync::{Mutex, Notify},
    task::JoinSet,
};

use crate::{
    config::{gateway::Socks5AuthConfig, runtime::CoreRuntimeConfigStore},
    foundation::task::reap_joinset_background,
    gateway::{
        dataplane::{
            DataPlaneError, DataPlaneErrorKind, DataPlaneRuntime, DataPlaneTcpConnectOptions,
            DataPlaneTcpStream, DataPlaneUdpSocket,
        },
        l4_mux::L4MuxUdpSocketHandle,
        proxy::traits::{AbortableVirtualTcpStream, BoxLifecycleFuture, PostFinDrainSignal},
    },
    host::dns::DnsResolver,
    process_runtime::{ProtectedTcpPortLease, ProtectedTcpPortRegistry},
    socket::{
        SocketContext,
        tcp::{
            TcpListenOptions, TcpSocketPurpose, VirtualTcpListener, VirtualTcpListenerFactory,
            VirtualTcpSocket, VirtualTcpSocketFactory,
        },
        udp::VirtualUdpSocketFactory,
    },
};

use super::{
    AcceptAuthentication, AsyncTcpConnector, Config, HostSocks5ServerRuntime, PasswordAuth, Result,
    Socks5Socket, SocksError,
    codec::ReplyError,
    host::{Socks5OverlayUdpRouter, Socks5OverlayUdpSocket},
    resolve_udp_reply_ip,
};

struct LazyOverlayUdpSocket<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    data_plane: Arc<DataPlaneRuntime<H>>,
    l4_mux: L4MuxUdpSocketHandle,
    fallback: Mutex<Option<Arc<DataPlaneUdpSocket>>>,
    fallback_bound: Notify,
}

impl<H> LazyOverlayUdpSocket<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    fn new(data_plane: Arc<DataPlaneRuntime<H>>) -> Self {
        let l4_mux = data_plane
            .l4_mux
            .bind_udp_socket(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0));
        Self {
            data_plane,
            l4_mux,
            fallback: Mutex::new(None),
            fallback_bound: Notify::new(),
        }
    }

    async fn get_or_bind_fallback(&self) -> io::Result<Arc<DataPlaneUdpSocket>> {
        let mut guard = self.fallback.lock().await;
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.clone());
        }
        let sock = Arc::new(
            self.data_plane
                .data_plane_udp_bind(0, Duration::from_secs(5))
                .await
                .map_err(DataPlaneError::into_io_error)?,
        );
        *guard = Some(sock.clone());
        self.fallback_bound.notify_waiters();
        Ok(sock)
    }
}

#[async_trait::async_trait]
impl<H> Socks5OverlayUdpSocket for LazyOverlayUdpSocket<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    async fn send_to(&self, buf: &[u8], addr: SocketAddr) -> io::Result<usize> {
        if let Some(len) = self.l4_mux.try_send_to(buf, addr).await? {
            return Ok(len);
        }
        let fallback = self.get_or_bind_fallback().await?;
        fallback.send_to(buf, addr).await
    }

    async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        loop {
            let notified = self.fallback_bound.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();

            let fallback = self.fallback.lock().await.clone();
            if let Some(fallback) = fallback {
                return tokio::select! {
                    biased;
                    res = self.l4_mux.recv() => match res {
                        Some((payload, addr)) => {
                            let copy_len = payload.len().min(buf.len());
                            buf[..copy_len].copy_from_slice(&payload[..copy_len]);
                            Ok((copy_len, addr))
                        }
                        None => fallback.recv_from(buf).await,
                    },
                    res = fallback.recv_from(buf) => res,
                };
            }

            tokio::select! {
                biased;
                res = self.l4_mux.recv() => match res {
                    Some((payload, addr)) => {
                        let copy_len = payload.len().min(buf.len());
                        buf[..copy_len].copy_from_slice(&payload[..copy_len]);
                        return Ok((copy_len, addr));
                    }
                    None => {
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "L4Mux UDP channel closed",
                        ));
                    }
                },
                _ = &mut notified => {}
            }
        }
    }
}

struct DataPlaneOverlayUdpRouter<H>(Arc<DataPlaneRuntime<H>>)
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory;

#[async_trait::async_trait]
impl<H> Socks5OverlayUdpRouter for DataPlaneOverlayUdpRouter<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    async fn has_overlay_route(&self, dst_ip: IpAddr) -> bool {
        self.0.has_overlay_udp_route(dst_ip).await
    }

    async fn bind_overlay_udp(&self) -> anyhow::Result<Arc<dyn Socks5OverlayUdpSocket>> {
        if !self.0.runtime_started.load(Ordering::Acquire) {
            return Err(anyhow::Error::new(DataPlaneError::new(
                DataPlaneErrorKind::InstanceStopped,
                "data-plane runtime is not running",
            )));
        }
        Ok(Arc::new(LazyOverlayUdpSocket::new(self.0.clone())))
    }
}

pub(crate) fn should_protect_socks5_bind_addr(bind_addr: SocketAddr) -> bool {
    bind_addr.ip().is_loopback()
}

struct Socks5DataPlaneConnector<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    data_plane: Arc<DataPlaneRuntime<H>>,
    source_addr: SocketAddr,
    inbound_abort: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl<H> AsyncTcpConnector for Socks5DataPlaneConnector<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    type S = DataPlaneTcpStream;

    async fn tcp_connect(&self, addr: SocketAddr, timeout_s: u64) -> Result<Self::S> {
        self.data_plane
            .connect_tcp(
                addr,
                DataPlaneTcpConnectOptions::gateway(
                    Duration::from_secs(timeout_s),
                    TcpSocketPurpose::Socks5,
                    self.source_addr,
                ),
            )
            .await
            .map_err(map_data_plane_error)
    }

    fn take_outbound_lifecycle(
        &self,
        stream: &mut Self::S,
    ) -> (Option<BoxLifecycleFuture>, Option<PostFinDrainSignal>) {
        stream.take_l4_mux_lifecycle()
    }

    fn on_transfer_aborted(&self, stream: &Self::S) {
        self.inbound_abort.store(true, Ordering::Release);
        stream.mark_abort_on_drop();
    }
}

fn map_data_plane_error(error: DataPlaneError) -> SocksError {
    match error.kind() {
        DataPlaneErrorKind::DeadlineExceeded => ReplyError::ConnectionTimeout.into(),
        DataPlaneErrorKind::ConnectionRefused => ReplyError::ConnectionRefused.into(),
        DataPlaneErrorKind::NoOverlayRoute | DataPlaneErrorKind::PathNotReady => {
            ReplyError::NetworkUnreachable.into()
        }
        DataPlaneErrorKind::AddressFamilyUnsupported => ReplyError::AddressTypeNotSupported.into(),
        DataPlaneErrorKind::Cancelled
        | DataPlaneErrorKind::InstanceStopped
        | DataPlaneErrorKind::HandleClosed
        | DataPlaneErrorKind::NetworkChanged => ReplyError::ConnectionNotAllowed.into(),
        DataPlaneErrorKind::AddressInUse
        | DataPlaneErrorKind::ResourceLimit
        | DataPlaneErrorKind::BufferTooSmall
        | DataPlaneErrorKind::Io => SocksError::Other(anyhow::Error::new(error)),
    }
}

pub(crate) fn build_authenticated_socks5_config(auth: Socks5AuthConfig) -> Config<PasswordAuth> {
    let mut config = Config::<AcceptAuthentication>::default();
    config.set_request_timeout(10);
    config.set_skip_auth(false);
    config.set_allow_no_auth(false);
    config.set_allow_udp(true);
    config.with_authentication(PasswordAuth::new(auth.username, auth.password))
}

async fn handle_socks5_stream<H, S>(
    stream: S,
    data_plane: Arc<DataPlaneRuntime<H>>,
    source_addr: SocketAddr,
    bind_addr: SocketAddr,
    socks5_auth: Option<Socks5AuthConfig>,
    command_runtime: Arc<HostSocks5ServerRuntime<H>>,
) where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
    S: VirtualTcpSocket,
{
    let reply_ip = resolve_udp_reply_ip(stream.local_addr().ok(), bind_addr);
    let inbound_abort = Arc::new(AtomicBool::new(false));
    let stream = AbortableVirtualTcpStream::new(stream, inbound_abort.clone());
    let connector = Socks5DataPlaneConnector {
        data_plane,
        source_addr,
        inbound_abort,
    };

    let result = if let Some(auth) = socks5_auth {
        let config = build_authenticated_socks5_config(auth);
        Socks5Socket::new(stream, Arc::new(config), connector, command_runtime)
            .with_reply_ip(Some(reply_ip))
            .upgrade_to_socks5()
            .await
            .map(|_| ())
    } else {
        let mut config = Config::<AcceptAuthentication>::default();
        config.set_request_timeout(10);
        config.set_skip_auth(false);
        config.set_allow_no_auth(true);
        config.set_allow_udp(true);
        Socks5Socket::new(stream, Arc::new(config), connector, command_runtime)
            .with_reply_ip(Some(reply_ip))
            .upgrade_to_socks5()
            .await
            .map(|_| ())
    };
    if let Err(error) = result {
        tracing::error!(?error, "SOCKS5 session failed");
    }
}

pub(crate) struct Socks5GatewayAdapter<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    operation: Mutex<()>,
    started: AtomicBool,
    runtime_config: CoreRuntimeConfigStore,
    data_plane: Arc<DataPlaneRuntime<H>>,
    host: Arc<H>,
    protected_tcp_ports: Arc<ProtectedTcpPortRegistry>,
    socket_context: SocketContext,
    command_runtime: Arc<HostSocks5ServerRuntime<H>>,
    protected_port_lease: Mutex<Option<ProtectedTcpPortLease>>,
    tasks: Arc<std::sync::Mutex<JoinSet<()>>>,
}

impl<H> Socks5GatewayAdapter<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    pub(crate) fn new(
        runtime_config: CoreRuntimeConfigStore,
        data_plane: Arc<DataPlaneRuntime<H>>,
        host: Arc<H>,
        protected_tcp_ports: Arc<ProtectedTcpPortRegistry>,
        dns: Arc<dyn DnsResolver>,
        socket_context: SocketContext,
    ) -> Arc<Self> {
        let command_runtime = Arc::new(
            HostSocks5ServerRuntime::new(host.clone(), dns, socket_context.clone())
                .with_overlay_router(Arc::new(DataPlaneOverlayUdpRouter(data_plane.clone()))),
        );
        Arc::new(Self {
            operation: Mutex::new(()),
            started: AtomicBool::new(false),
            runtime_config,
            data_plane,
            host,
            protected_tcp_ports,
            socket_context,
            command_runtime,
            protected_port_lease: Mutex::new(None),
            tasks: Arc::new(std::sync::Mutex::new(JoinSet::new())),
        })
    }

    async fn start_inner(&self) -> anyhow::Result<()> {
        let gateway_cfg = self.runtime_config.snapshot().services.gateway.clone();
        let Some(bind_addr) = gateway_cfg.socks5_bind else {
            return Ok(());
        };
        if !self.data_plane.runtime_started.load(Ordering::Acquire) {
            return Err(anyhow::Error::new(DataPlaneError::new(
                DataPlaneErrorKind::InstanceStopped,
                "data-plane runtime is not running",
            )));
        }
        let socks5_auth = gateway_cfg.socks5_auth;
        let options = TcpListenOptions::socks5(bind_addr);
        let bind = options
            .bind
            .clone()
            .with_context(self.socket_context.clone());
        let listener = self.host.bind_tcp(options.with_bind(bind)).await?;
        let actual_port = listener
            .local_addr()
            .map(|addr| addr.port())
            .unwrap_or_else(|_| bind_addr.port());
        let protected_lease = should_protect_socks5_bind_addr(bind_addr)
            .then(|| self.protected_tcp_ports.protect(actual_port));

        self.tasks.lock().unwrap().spawn(reap_joinset_background(
            Arc::downgrade(&self.tasks),
            "SOCKS5 gateway adapter",
        ));
        let data_plane = self.data_plane.clone();
        let command_runtime = self.command_runtime.clone();
        let session_tasks = self.tasks.clone();
        self.tasks.lock().unwrap().spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((socket, source_addr)) => {
                        tracing::info!(?source_addr, "accepted a SOCKS5 connection");
                        session_tasks.lock().unwrap().spawn(handle_socks5_stream(
                            socket,
                            data_plane.clone(),
                            source_addr,
                            bind_addr,
                            socks5_auth.clone(),
                            command_runtime.clone(),
                        ));
                    }
                    Err(error) => tracing::error!(?error, "SOCKS5 accept failed"),
                }
            }
        });
        if let Some(lease) = protected_lease {
            self.protected_port_lease.lock().await.replace(lease);
        }
        Ok(())
    }

    pub(crate) async fn start(&self) -> anyhow::Result<()> {
        let _operation = self.operation.lock().await;
        if self.started.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Err(error) = self.start_inner().await {
            self.stop_inner().await;
            return Err(error);
        }
        self.started.store(true, Ordering::Release);
        Ok(())
    }

    async fn stop_inner(&self) {
        self.started.store(false, Ordering::Release);
        self.protected_port_lease.lock().await.take();
        let mut tasks = {
            let mut tasks = self.tasks.lock().unwrap();
            std::mem::replace(&mut *tasks, JoinSet::new())
        };
        tasks.shutdown().await;
    }

    pub(crate) async fn stop(&self) {
        let _operation = self.operation.lock().await;
        self.stop_inner().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protects_socks5_port_only_when_bound_to_loopback() {
        let registry = Arc::new(ProtectedTcpPortRegistry::default());

        for loopback in ["127.0.0.1:1080", "[::1]:1080"] {
            let addr: SocketAddr = loopback.parse().unwrap();
            assert!(should_protect_socks5_bind_addr(addr));
            let lease =
                should_protect_socks5_bind_addr(addr).then(|| registry.protect(addr.port()));
            assert!(registry.contains(1080));
            drop(lease);
            assert!(!registry.contains(1080));
        }

        for reachable in ["0.0.0.0:1080", "[::]:1080", "198.51.100.10:1080"] {
            let addr: SocketAddr = reachable.parse().unwrap();
            assert!(
                !should_protect_socks5_bind_addr(addr),
                "non-loopback SOCKS5 bind {addr} must remain reachable to remote --no-tun peers"
            );
            let _lease =
                should_protect_socks5_bind_addr(addr).then(|| registry.protect(addr.port()));
            assert!(!registry.contains(1080));
        }
    }
}
