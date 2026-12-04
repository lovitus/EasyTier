//! Host-listener adapter that translates SOCKS5 sessions into data-plane calls.

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::{sync::Mutex, task::JoinSet};

use crate::{
    config::{gateway::Socks5AuthConfig, runtime::CoreRuntimeConfigStore},
    foundation::task::reap_joinset_background,
    gateway::dataplane::{
        DataPlaneConsumerLease, DataPlaneError, DataPlaneErrorKind, DataPlaneRuntime,
        DataPlaneTcpConnectOptions, DataPlaneTcpStream, DataPlaneUdpSocket,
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

#[async_trait::async_trait]
impl Socks5OverlayUdpSocket for DataPlaneUdpSocket {
    async fn send_to(&self, buf: &[u8], addr: SocketAddr) -> std::io::Result<usize> {
        Self::send_to(self, buf, addr).await
    }

    async fn recv_from(&self, buf: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
        Self::recv_from(self, buf).await
    }
}

#[async_trait::async_trait]
impl<H> Socks5OverlayUdpRouter for DataPlaneRuntime<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    async fn has_overlay_route(&self, dst_ip: std::net::Ipv4Addr) -> bool {
        self.has_overlay_udp_route(dst_ip).await
    }

    async fn bind_overlay_udp(&self) -> anyhow::Result<Arc<dyn Socks5OverlayUdpSocket>> {
        let sock = self
            .data_plane_udp_bind(0, Duration::from_secs(5))
            .await
            .map_err(anyhow::Error::new)?;
        Ok(Arc::new(sock))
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
    let connector = Socks5DataPlaneConnector {
        data_plane,
        source_addr,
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
    consumer_lease: Mutex<Option<DataPlaneConsumerLease>>,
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
                .with_overlay_router(data_plane.clone()),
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
            consumer_lease: Mutex::new(None),
            protected_port_lease: Mutex::new(None),
            tasks: Arc::new(std::sync::Mutex::new(JoinSet::new())),
        })
    }

    async fn start_inner(&self) -> anyhow::Result<()> {
        let gateway_cfg = self.runtime_config.snapshot().services.gateway.clone();
        let Some(bind_addr) = gateway_cfg.socks5_bind else {
            return Ok(());
        };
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
        let consumer_lease = self.data_plane.acquire_consumer_lease()?;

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
        self.consumer_lease.lock().await.replace(consumer_lease);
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
        self.consumer_lease.lock().await.take();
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
