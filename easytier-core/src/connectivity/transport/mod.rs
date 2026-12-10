use std::{future::Future, net::SocketAddr, sync::Arc};

use futures::{StreamExt, stream::FuturesUnordered};
use url::Url;

use crate::{
    connectivity::protocol::ClientProtocolUpgrader,
    socket::{
        tcp::{TcpBindOptions, TcpSocketPurpose, VirtualTcpSocketFactory},
        udp::{UdpBindOptions, VirtualUdpSocketFactory},
    },
    tunnel::Tunnel,
};

mod tcp;
mod udp;

pub(crate) use tcp::connect_tcp;
pub use udp::{ConnectedUdpSession, UdpSessionMode, connect_udp};

/// A host-created non-IP byte stream with host-provided endpoint metadata.
///
/// Unix and in-process transports use the same stream framing boundary as TCP,
/// but their endpoints cannot be represented by `SocketAddr`.
pub struct ConnectedByteStream<S> {
    socket: S,
    local_url: Option<Url>,
    remote_url: Url,
    resolved_remote_url: Option<Url>,
}

impl<S> ConnectedByteStream<S> {
    pub fn new(
        socket: S,
        local_url: Option<Url>,
        remote_url: Url,
        resolved_remote_url: Option<Url>,
    ) -> Self {
        Self {
            socket,
            local_url,
            remote_url,
            resolved_remote_url,
        }
    }

    pub fn into_parts(self) -> (S, Option<Url>, Url, Option<Url>) {
        (
            self.socket,
            self.local_url,
            self.remote_url,
            self.resolved_remote_url,
        )
    }
}

/// A transport endpoint established by a connectivity strategy.
///
/// Manual, direct, and hole-punch strategies stop at this boundary. Protocol
/// code consumes the endpoint and upgrades it into an EasyTier tunnel.
pub enum ConnectedTransport<TcpSocket> {
    Tcp(TcpSocket),
    Udp(ConnectedUdpSession),
    ByteStream(ConnectedByteStream<TcpSocket>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransportConnectKind {
    Tcp(TcpSocketPurpose),
    Udp(UdpSessionMode),
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn connect_and_upgrade<H, P>(
    host: Arc<H>,
    protocol: &P,
    kind: TransportConnectKind,
    remote_addr: SocketAddr,
    bind_addrs: Vec<SocketAddr>,
    tcp_bind: TcpBindOptions,
    udp_bind: UdpBindOptions,
    requested_url: Url,
) -> anyhow::Result<Box<dyn Tunnel>>
where
    H: VirtualTcpSocketFactory + VirtualUdpSocketFactory,
    P: ClientProtocolUpgrader<<H as VirtualTcpSocketFactory>::Socket> + ?Sized,
{
    match kind {
        TransportConnectKind::Tcp(purpose) => {
            let futures = FuturesUnordered::new();
            for bind in tcp::tcp_bind_candidates(remote_addr, bind_addrs, tcp_bind) {
                let host = host.clone();
                let requested_url = requested_url.clone();
                futures.push(async move {
                    let socket =
                        tcp::bind_and_connect_tcp(host, remote_addr, bind, purpose).await?;
                    protocol
                        .upgrade_client(ConnectedTransport::Tcp(socket), requested_url)
                        .await
                });
            }
            first_success(futures).await
        }
        TransportConnectKind::Udp(mode) => {
            let futures = FuturesUnordered::new();
            for bind in udp::udp_bind_candidates(remote_addr, bind_addrs, udp_bind) {
                let host = host.clone();
                let requested_url = requested_url.clone();
                futures.push(async move {
                    let session = udp::bind_and_connect(host, bind, remote_addr, mode).await?;
                    protocol
                        .upgrade_client(ConnectedTransport::Udp(session), requested_url)
                        .await
                });
            }
            first_success(futures).await
        }
    }
}

async fn first_success<F, T>(mut futures: FuturesUnordered<F>) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>> + Send,
{
    let mut last_error = None;
    while let Some(result) = futures.next().await {
        match result {
            Ok(value) => return Ok(value),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("no transport candidates")))
}
