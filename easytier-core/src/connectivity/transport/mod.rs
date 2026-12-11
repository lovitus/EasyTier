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

const MULTI_NIC_TCP_CONNECT_STAGGER: std::time::Duration = std::time::Duration::from_millis(50);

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
            let candidates = tcp::tcp_bind_candidates(remote_addr, bind_addrs, tcp_bind);
            if candidates.len() <= 1 {
                let Some(bind) = candidates.into_iter().next() else {
                    anyhow::bail!("no transport candidates");
                };
                let socket = tcp::bind_and_connect_tcp(host, remote_addr, bind, purpose).await?;
                return protocol
                    .upgrade_client(ConnectedTransport::Tcp(socket), requested_url)
                    .await;
            }

            let mut pending_binds = candidates.into_iter().peekable();
            let mut connecting = FuturesUnordered::new();
            let mut last_error: Option<anyhow::Error> = None;

            loop {
                let winning_socket = loop {
                    if connecting.is_empty() {
                        let Some(bind) = pending_binds.next() else {
                            break None;
                        };
                        connecting.push(tcp::bind_and_connect_tcp(
                            host.clone(),
                            remote_addr,
                            bind,
                            purpose,
                        ));
                    }

                    if pending_binds.peek().is_some() {
                        let stagger = crate::foundation::time::sleep(MULTI_NIC_TCP_CONNECT_STAGGER);
                        tokio::pin!(stagger);
                        tokio::select! {
                            res = connecting.next() => {
                                match res {
                                    Some(Ok(socket)) => break Some(socket),
                                    Some(Err(err)) => {
                                        last_error = Some(err);
                                    }
                                    None => {}
                                }
                            }
                            () = &mut stagger => {
                                if let Some(bind) = pending_binds.next() {
                                    connecting.push(tcp::bind_and_connect_tcp(
                                        host.clone(),
                                        remote_addr,
                                        bind,
                                        purpose,
                                    ));
                                }
                            }
                        }
                    } else {
                        match connecting.next().await {
                            Some(Ok(socket)) => break Some(socket),
                            Some(Err(err)) => {
                                last_error = Some(err);
                            }
                            None => break None,
                        }
                    }
                };

                let Some(socket) = winning_socket else {
                    return Err(
                        last_error.unwrap_or_else(|| anyhow::anyhow!("no transport candidates"))
                    );
                };

                match protocol
                    .upgrade_client(ConnectedTransport::Tcp(socket), requested_url.clone())
                    .await
                {
                    Ok(tunnel) => return Ok(tunnel),
                    Err(err) => {
                        last_error = Some(err);
                    }
                }
            }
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

#[cfg(all(test, not(target_os = "wasi")))]
mod tests {
    use std::{
        collections::HashMap,
        net::IpAddr,
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use async_trait::async_trait;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::{
        host::testkit::{TestHost, TestTcpSocket, TestUdpSocket},
        socket::tcp::TcpConnectOptions,
        tunnel::ring::create_ring_tunnel_pair,
    };

    #[derive(Clone, Copy)]
    enum NicBehavior {
        Immediate(u8),
        Delayed(Duration, u8),
        Pending,
    }

    struct MultiNicTcpHost {
        behaviors: HashMap<IpAddr, NicBehavior>,
        connect_calls: AtomicUsize,
    }

    #[async_trait]
    impl VirtualTcpSocketFactory for MultiNicTcpHost {
        type Socket = TestTcpSocket;

        async fn connect_tcp(&self, options: TcpConnectOptions) -> anyhow::Result<Self::Socket> {
            self.connect_calls.fetch_add(1, Ordering::Relaxed);
            let local_ip = options
                .bind
                .local_addr
                .expect("multi-NIC connect must pass local bind_addr")
                .ip();
            match self.behaviors[&local_ip] {
                NicBehavior::Immediate(tag) => {
                    let (client, mut server) = tokio::io::duplex(64);
                    tokio::spawn(async move {
                        let _ = server.write_u8(tag).await;
                    });
                    Ok(TestTcpSocket(client))
                }
                NicBehavior::Delayed(delay, tag) => {
                    crate::foundation::time::sleep(delay).await;
                    let (client, mut server) = tokio::io::duplex(64);
                    tokio::spawn(async move {
                        let _ = server.write_u8(tag).await;
                    });
                    Ok(TestTcpSocket(client))
                }
                NicBehavior::Pending => std::future::pending().await,
            }
        }
    }

    #[async_trait]
    impl VirtualUdpSocketFactory for MultiNicTcpHost {
        type Socket = TestUdpSocket;

        async fn bind_udp(&self, options: UdpBindOptions) -> anyhow::Result<Arc<Self::Socket>> {
            TestHost::default().bind_udp(options).await
        }
    }

    struct CountingUpgrader {
        upgrades: AtomicUsize,
        reject_tag: Option<u8>,
    }

    #[async_trait]
    impl ClientProtocolUpgrader<TestTcpSocket> for CountingUpgrader {
        fn supports_scheme(&self, scheme: &str) -> bool {
            scheme == "tls-stealth"
        }

        async fn upgrade_client(
            &self,
            connected: ConnectedTransport<TestTcpSocket>,
            _requested_url: Url,
        ) -> anyhow::Result<Box<dyn Tunnel>> {
            self.upgrades.fetch_add(1, Ordering::Relaxed);
            let ConnectedTransport::Tcp(mut socket) = connected else {
                anyhow::bail!("expected TCP socket");
            };
            let tag = socket.read_u8().await?;
            // Simulate non-trivial TLS+EKM upgrade latency so concurrent upgrades would overlap.
            crate::foundation::time::sleep(Duration::from_millis(20)).await;
            if self.reject_tag == Some(tag) {
                anyhow::bail!("simulated middlebox TLS failure on NIC tag {tag}");
            }
            let (client, _server) = create_ring_tunnel_pair();
            Ok(Box::new(client))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn multi_nic_tcp_connect_races_sockets_with_stagger_and_calls_upgrade_client_once() {
        let nic0: SocketAddr = "192.0.2.10:0".parse().unwrap();
        let nic1: SocketAddr = "192.0.2.20:0".parse().unwrap();
        let nic2: SocketAddr = "192.0.2.30:0".parse().unwrap();
        let remote: SocketAddr = "203.0.113.50:11014".parse().unwrap();
        let url: Url = "tls-stealth://203.0.113.50:11014".parse().unwrap();

        // 1. All 3 NICs reachable: NIC 0 connects immediately -> upgrade_client runs ONCE (not 3x!).
        let host_all_ok = Arc::new(MultiNicTcpHost {
            behaviors: [
                (nic0.ip(), NicBehavior::Immediate(0)),
                (nic1.ip(), NicBehavior::Immediate(1)),
                (nic2.ip(), NicBehavior::Immediate(2)),
            ]
            .into_iter()
            .collect(),
            connect_calls: AtomicUsize::new(0),
        });
        let upgrader_once = CountingUpgrader {
            upgrades: AtomicUsize::new(0),
            reject_tag: None,
        };
        let _tunnel = connect_and_upgrade(
            host_all_ok.clone(),
            &upgrader_once,
            TransportConnectKind::Tcp(TcpSocketPurpose::DirectConnect),
            remote,
            vec![nic0, nic1, nic2],
            TcpBindOptions::default(),
            UdpBindOptions::direct_connect(),
            url.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            upgrader_once.upgrades.load(Ordering::Relaxed),
            1,
            "multi-NIC TCP connect must run TLS/protocol upgrade_client only once on the winning socket"
        );
        assert_eq!(host_all_ok.connect_calls.load(Ordering::Relaxed), 1);

        // 2. NIC 0 hangs, NIC 1 connects 5ms after 50ms stagger, NIC 2 pending -> 1 upgrade_client!
        let host_stagger = Arc::new(MultiNicTcpHost {
            behaviors: [
                (nic0.ip(), NicBehavior::Pending),
                (nic1.ip(), NicBehavior::Delayed(Duration::from_millis(5), 1)),
                (nic2.ip(), NicBehavior::Pending),
            ]
            .into_iter()
            .collect(),
            connect_calls: AtomicUsize::new(0),
        });
        let upgrader_stagger = CountingUpgrader {
            upgrades: AtomicUsize::new(0),
            reject_tag: None,
        };
        let started = tokio::time::Instant::now();
        let _tunnel = connect_and_upgrade(
            host_stagger,
            &upgrader_stagger,
            TransportConnectKind::Tcp(TcpSocketPurpose::DirectConnect),
            remote,
            vec![nic0, nic1, nic2],
            TcpBindOptions::default(),
            UdpBindOptions::direct_connect(),
            url.clone(),
        )
        .await
        .unwrap();
        assert_eq!(upgrader_stagger.upgrades.load(Ordering::Relaxed), 1);
        assert_eq!(
            tokio::time::Instant::now() - started,
            MULTI_NIC_TCP_CONNECT_STAGGER + Duration::from_millis(25)
        );

        // 3. NIC 0 connects immediately, its upgrade_client fails -> falls back to NIC 1 and succeeds!
        let host_fallback = Arc::new(MultiNicTcpHost {
            behaviors: [
                (nic0.ip(), NicBehavior::Immediate(0)),
                (nic1.ip(), NicBehavior::Immediate(1)),
            ]
            .into_iter()
            .collect(),
            connect_calls: AtomicUsize::new(0),
        });
        let upgrader_fallback = CountingUpgrader {
            upgrades: AtomicUsize::new(0),
            reject_tag: Some(0),
        };
        let _tunnel = connect_and_upgrade(
            host_fallback,
            &upgrader_fallback,
            TransportConnectKind::Tcp(TcpSocketPurpose::DirectConnect),
            remote,
            vec![nic0, nic1],
            TcpBindOptions::default(),
            UdpBindOptions::direct_connect(),
            url,
        )
        .await
        .unwrap();
        assert_eq!(upgrader_fallback.upgrades.load(Ordering::Relaxed), 2);
    }
}
