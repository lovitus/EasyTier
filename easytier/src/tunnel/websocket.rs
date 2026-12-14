use super::FromUrl;
use crate::tunnel::common::bind;
use crate::{proto::common::TunnelInfo, socket::tcp::RuntimeTcpSocket};
use anyhow::Context as _;
use bytes::BytesMut;
use cidr::IpCidr;
use easytier_core::{
    packet::{ZCPacket, ZCPacketType},
    socket::tcp::VirtualTcpSocket,
    tunnel::{IpVersion, Tunnel, TunnelError, wrapper::TunnelWrapper},
};
use forwarded_header_value::ForwardedHeaderValue;
use futures::{Sink, StreamExt};
use std::{
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{Arc, LazyLock},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{net::TcpListener, task::JoinSet, time::timeout};
use tokio_rustls::TlsAcceptor;
use tokio_util::either::Either;
use tokio_websockets::{ClientBuilder, Config, Limits, MaybeTlsStream, Message, ServerBuilder};
use zerocopy::AsBytes as _;

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const SERVER_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
const WS_MAX_PAYLOAD_LEN: usize = easytier_core::tunnel::framed::TCP_MAX_PACKET_SIZE + 64;
const MAX_CONCURRENT_WS_HANDSHAKES: usize = 64;
const WS_FLUSH_THRESHOLD: usize = 64 * 1024;
const WS_SERVER_CERT_TTL: Duration = Duration::from_secs(24 * 60 * 60);

static TRUSTED_PROXIES: LazyLock<Vec<IpCidr>> = LazyLock::new(|| {
    [
        "127.0.0.0/8",
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "::1/128",
        "fc00::/7",
    ]
    .into_iter()
    .map(|cidr| cidr.parse().unwrap())
    .collect()
});

fn trusted_proxy_contains(ip: IpAddr) -> bool {
    TRUSTED_PROXIES.iter().any(|cidr| match (cidr, ip) {
        (IpCidr::V4(cidr), IpAddr::V4(ip)) => cidr.contains(&ip),
        (IpCidr::V6(cidr), IpAddr::V6(ip)) => cidr.contains(&ip),
        _ => false,
    })
}

fn websocket_error(error: impl std::fmt::Display) -> TunnelError {
    TunnelError::ProtocolError(format!("websocket error: {error}"))
}

fn is_wss(url: &url::Url) -> Result<bool, TunnelError> {
    match url.scheme() {
        "ws" => Ok(false),
        "wss" => Ok(true),
        scheme => Err(TunnelError::InvalidProtocol(scheme.to_owned())),
    }
}

struct WebSocketPacketSink<S> {
    inner: S,
}

impl<S> WebSocketPacketSink<S> {
    fn new(inner: S) -> Self {
        Self { inner }
    }
}

impl<S, E> Sink<ZCPacket> for WebSocketPacketSink<S>
where
    S: Sink<Message, Error = E> + Unpin,
    E: std::fmt::Display,
{
    type Error = TunnelError;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.inner)
            .poll_ready(cx)
            .map(|result| result.map_err(websocket_error))
    }

    fn start_send(mut self: Pin<&mut Self>, packet: ZCPacket) -> Result<(), Self::Error> {
        Pin::new(&mut self.inner)
            .start_send(Message::binary(packet.tunnel_payload_bytes().freeze()))
            .map_err(websocket_error)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.inner)
            .poll_flush(cx)
            .map(|result| result.map_err(websocket_error))
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.inner)
            .poll_close(cx)
            .map(|result| result.map_err(websocket_error))
    }
}

async fn map_from_ws_message(
    message: Result<Message, tokio_websockets::Error>,
) -> Option<Result<ZCPacket, TunnelError>> {
    let message = match message {
        Ok(message) => message,
        Err(error) => {
            tracing::error!(?error, "recv from websocket error");
            return Some(Err(websocket_error(error)));
        }
    };
    if message.is_close() {
        tracing::warn!("recv close message from websocket");
        return None;
    }
    if message.is_ping() || message.is_pong() {
        tracing::trace!("ignoring websocket ping/pong control frame");
        return None;
    }
    if !message.is_binary() {
        let message = format!("{message:?}");
        tracing::error!(?message, "Invalid packet");
        return Some(Err(TunnelError::InvalidPacket(message)));
    }
    Some(Ok(ZCPacket::new_from_buf(
        BytesMut::from(message.into_payload().as_bytes()),
        ZCPacketType::DummyTunnel,
    )))
}

#[derive(Debug)]
struct SkipServerVerification(Arc<rustls::crypto::CryptoProvider>);

impl SkipServerVerification {
    fn new(provider: Arc<rustls::crypto::CryptoProvider>) -> Arc<Self> {
        Arc::new(Self(provider))
    }
}

impl rustls::client::danger::ServerCertVerifier for SkipServerVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn get_insecure_tls_client_config() -> rustls::ClientConfig {
    // Library callers may not have initialized a process-wide provider.
    // Use the same explicit backend for TLS and signature verification.
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("ring supports the default TLS protocol versions")
        .dangerous()
        .with_custom_certificate_verifier(SkipServerVerification::new(provider))
        .with_no_client_auth();
    config.enable_sni = true;
    config.enable_early_data = false;
    config
}

fn get_insecure_tls_cert<'a>() -> (
    Vec<rustls::pki_types::CertificateDer<'a>>,
    rustls::pki_types::PrivateKeyDer<'a>,
) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert_der = cert.cert.der().clone();
    let private_key = cert.signing_key.serialize_der();
    let private_key = rustls::pki_types::PrivatePkcs8KeyDer::from(private_key);
    (vec![cert_der], private_key.into())
}

static INSECURE_TLS_CLIENT_CONFIG: LazyLock<Arc<rustls::ClientConfig>> =
    LazyLock::new(|| Arc::new(get_insecure_tls_client_config()));

type CachedServerTlsConfig =
    std::sync::Mutex<Option<(std::time::Instant, Arc<rustls::ServerConfig>)>>;

static CACHED_SERVER_TLS_CONFIG: LazyLock<CachedServerTlsConfig> =
    LazyLock::new(|| std::sync::Mutex::new(None));

fn get_cached_insecure_tls_server_config() -> Result<Arc<rustls::ServerConfig>, TunnelError> {
    let mut guard = CACHED_SERVER_TLS_CONFIG
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((generated_at, config)) = guard.as_ref()
        && generated_at.elapsed() < WS_SERVER_CERT_TTL
    {
        return Ok(config.clone());
    }
    let (certificates, private_key) = get_insecure_tls_cert();
    // Do not rely on another tunnel initializing the global provider.
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .with_context(|| "Failed to select TLS protocol versions")?
    .with_no_client_auth()
    .with_single_cert(certificates, private_key)
    .with_context(|| "Failed to create server config")?;
    let config = Arc::new(config);
    *guard = Some((std::time::Instant::now(), config.clone()));
    Ok(config)
}

pub(crate) async fn upgrade_accepted<S>(
    stream: S,
    local_url: url::Url,
) -> Result<Box<dyn Tunnel>, TunnelError>
where
    S: VirtualTcpSocket,
{
    let peer_addr = stream.peer_addr()?;
    let mut remote_url = socket_url(local_url.scheme(), peer_addr);
    let stream = if is_wss(&local_url)? {
        let config = get_cached_insecure_tls_server_config()?;
        Either::Left(TlsAcceptor::from(config).accept(stream).await?)
    } else {
        Either::Right(stream)
    };

    let (request, stream) = ServerBuilder::new()
        .config(Config::default().flush_threshold(WS_FLUSH_THRESHOLD))
        .limits(Limits::default().max_payload_len(Some(WS_MAX_PAYLOAD_LEN)))
        .max_headers(128)
        .accept(stream)
        .await
        .map_err(websocket_error)?;

    if trusted_proxy_contains(peer_addr.ip())
        && let Some(forwarded) = request
            .headers()
            .get("Forwarded")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| ForwardedHeaderValue::from_forwarded(value).ok())
            .or_else(|| {
                request
                    .headers()
                    .get("X-Forwarded-For")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| ForwardedHeaderValue::from_x_forwarded_for(value).ok())
            })
        && let Some(ip) = forwarded.remotest_forwarded_for_ip()
    {
        remote_url
            .set_ip_host(ip)
            .map_err(|_| TunnelError::InvalidAddr(format!("invalid forwarded ip {ip}")))?;
        remote_url
            .query_pairs_mut()
            .append_pair("proxy", &peer_addr.to_string());
    }

    let (write, read) = stream.split();
    let remote_url: crate::proto::common::Url = remote_url.into();
    let info = TunnelInfo {
        tunnel_type: local_url.scheme().to_owned(),
        local_addr: Some(local_url.into()),
        remote_addr: Some(remote_url.clone()),
        resolved_remote_addr: Some(remote_url),
    };
    Ok(Box::new(TunnelWrapper::new(
        read.filter_map(map_from_ws_message),
        WebSocketPacketSink::new(write),
        Some(info),
    )))
}

fn socket_url(scheme: &str, addr: SocketAddr) -> url::Url {
    let mut url = url::Url::parse(&format!("{scheme}://0.0.0.0"))
        .expect("WebSocket transport scheme should be a valid URL scheme");
    url.set_ip_host(addr.ip()).unwrap();
    url.set_port(Some(addr.port())).unwrap();
    url
}

pub struct WsTunnelListener {
    addr: url::Url,
    listener: Option<TcpListener>,
    socket_mark: Option<u32>,
    handshakes: JoinSet<Result<Box<dyn Tunnel>, TunnelError>>,
}

impl std::fmt::Debug for WsTunnelListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WsTunnelListener")
            .field("addr", &self.addr)
            .field("listening", &self.listener.is_some())
            .field("pending_handshakes", &self.handshakes.len())
            .finish()
    }
}

impl WsTunnelListener {
    pub fn new(addr: url::Url) -> Self {
        WsTunnelListener {
            addr,
            listener: None,
            socket_mark: None,
            handshakes: JoinSet::new(),
        }
    }

    pub fn set_socket_mark(&mut self, socket_mark: Option<u32>) {
        self.socket_mark = socket_mark;
    }

    async fn listen_tunnel(&mut self) -> Result<(), TunnelError> {
        self.handshakes.abort_all();
        self.listener = None;

        let addr = SocketAddr::from_url(self.addr.clone(), IpVersion::Both).await?;
        let listener = bind::<TcpListener>()
            .addr(addr)
            .only_v6(true)
            .maybe_socket_mark(self.socket_mark)
            .call()
            .await?;

        self.addr
            .set_port(Some(listener.local_addr()?.port()))
            .unwrap();
        self.listener = Some(listener);

        Ok(())
    }

    async fn accept_tunnel(&mut self) -> Result<Box<dyn Tunnel>, TunnelError> {
        loop {
            let listener = self.listener.as_ref().unwrap();
            let accept_enabled = self.handshakes.len() < MAX_CONCURRENT_WS_HANDSHAKES;
            tokio::select! {
                biased;
                Some(res) = self.handshakes.join_next(), if !self.handshakes.is_empty() => {
                    match res {
                        Ok(Ok(tunnel)) => return Ok(tunnel),
                        Ok(Err(e)) => {
                            tracing::debug!(?e, ?self, "Failed to accept ws/wss tunnel");
                        }
                        Err(e) => {
                            tracing::warn!(?e, ?self, "ws/wss handshake task cancelled/panicked");
                        }
                    }
                }
                accept_res = listener.accept(), if accept_enabled => {
                    // only fail on tcp accept error
                    let (stream, _) = accept_res?;
                    if let Err(err) = stream.set_nodelay(true) {
                        tracing::debug!(?err, ?self, "ws accept set_nodelay failed");
                        continue;
                    }
                    crate::socket::tcp::prepare_tunnel_tcp_socket(&stream);
                    let addr = self.addr.clone();
                    self.handshakes.spawn(async move {
                        timeout(
                            SERVER_HANDSHAKE_TIMEOUT,
                            upgrade_accepted(RuntimeTcpSocket::new(stream), addr),
                        )
                        .await
                        .map_err(TunnelError::Timeout)?
                    });
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl easytier_core::socket::SocketListener for WsTunnelListener {
    type Accepted = Box<dyn Tunnel>;

    async fn listen(&mut self) -> anyhow::Result<()> {
        Ok(self.listen_tunnel().await?)
    }

    async fn accept(&mut self) -> anyhow::Result<Self::Accepted> {
        Ok(self.accept_tunnel().await?)
    }

    fn local_url(&self) -> url::Url {
        self.addr.clone()
    }
}

pub(crate) async fn upgrade_connected<S>(
    stream: S,
    remote_url: url::Url,
) -> Result<Box<dyn Tunnel>, TunnelError>
where
    S: VirtualTcpSocket,
{
    let is_wss = is_wss(&remote_url)?;
    let local_addr = stream.local_addr()?;
    let resolved_remote_addr = stream.peer_addr()?;
    let info = TunnelInfo {
        tunnel_type: remote_url.scheme().to_owned(),
        local_addr: Some(
            super::build_url_from_socket_addr(&local_addr.to_string(), remote_url.scheme()).into(),
        ),
        remote_addr: Some(remote_url.clone().into()),
        resolved_remote_addr: Some(
            super::build_url_from_socket_addr(
                &resolved_remote_addr.to_string(),
                remote_url.scheme(),
            )
            .into(),
        ),
    };

    let client = ClientBuilder::from_uri(http::Uri::try_from(remote_url.to_string()).unwrap())
        .config(Config::default().flush_threshold(WS_FLUSH_THRESHOLD))
        .limits(Limits::default().max_payload_len(Some(WS_MAX_PAYLOAD_LEN)))
        .max_headers(128);
    let stream: MaybeTlsStream<S> = if is_wss {
        let tls = tokio_rustls::TlsConnector::from(INSECURE_TLS_CLIENT_CONFIG.clone());
        let sni = remote_url.domain().unwrap_or("localhost").to_owned();
        let server_name = rustls::pki_types::ServerName::try_from(sni)
            .map_err(|_| TunnelError::InvalidProtocol("Invalid SNI".to_owned()))?;
        MaybeTlsStream::Rustls(tls.connect(server_name, stream).await?)
    } else {
        MaybeTlsStream::Plain(stream)
    };

    let (client, _) = client.connect_on(stream).await.map_err(websocket_error)?;
    let (write, read) = client.split();
    Ok(Box::new(TunnelWrapper::new(
        read.filter_map(map_from_ws_message),
        WebSocketPacketSink::new(write),
        Some(info),
    )))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use easytier_core::socket::SocketListener;
    use futures::SinkExt;
    use std::io;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpSocket,
    };

    struct FailingWebSocketSink {
        close_called: bool,
    }

    impl Sink<Message> for FailingWebSocketSink {
        type Error = io::Error;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "send failed",
            )))
        }

        fn poll_close(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            self.close_called = true;
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "close failed",
            )))
        }
    }

    #[tokio::test]
    async fn packet_sink_maps_send_and_close_errors_independently() {
        let mut sink = WebSocketPacketSink::new(FailingWebSocketSink {
            close_called: false,
        });

        sink.send(ZCPacket::new_with_payload(b"packet"))
            .await
            .expect_err("send should fail");
        sink.close().await.expect_err("close should fail");
        assert!(sink.inner.close_called);
    }

    #[rstest::rstest]
    #[case::xff_ipv4("X-Forwarded-For: 203.0.113.5, 192.168.1.1", "203.0.113.5")]
    #[case::xff_ipv6("X-Forwarded-For: 2409:8a21:0:1::e87b", "2409:8a21:0:1::e87b")]
    #[case::xff_ipv6_private("X-Forwarded-For: fd00::1", "fd00::1")]
    #[case::xff_ipv6_loopback("X-Forwarded-For: ::1", "::1")]
    #[case::forwarded_ipv4("Forwarded: for=203.0.113.5", "203.0.113.5")]
    #[case::forwarded_ipv6(
        "Forwarded: for=\"[2409:8a21:0:1::e87b]\";proto=https",
        "2409:8a21:0:1::e87b"
    )]
    #[case::forwarded_ipv6_loopback("Forwarded: for=\"[::1]\"", "::1")]
    #[case::forwarded_preferred(
        "Forwarded: for=\"[2409:8a21:0:1::e87b]\"\r\nX-Forwarded-For: 203.0.113.5",
        "2409:8a21:0:1::e87b"
    )]
    #[case::invalid_forwarded_falls_back(
        "Forwarded: for=invalid\r\nX-Forwarded-For: 2409:8a21:0:1::e87b",
        "2409:8a21:0:1::e87b"
    )]
    #[tokio::test]
    async fn ws_forwarded(#[case] forwarded_headers: &str, #[case] expected_ip: &str) {
        let mut listener = WsTunnelListener::new("ws://127.0.0.1:0".parse().unwrap());
        listener.listen().await.unwrap();
        let listener_addr =
            SocketAddr::from(([127, 0, 0, 1], listener.local_url().port().unwrap()));
        let server_task = tokio::spawn(async move { listener.accept().await.unwrap() });

        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut stream = socket.connect(listener_addr).await.unwrap();
        let peer_addr = stream.local_addr().unwrap();

        let handshake = format!(
            "GET / HTTP/1.1\r\n\
                         Host: {listener_addr}\r\n\
                         Upgrade: websocket\r\n\
                         Connection: Upgrade\r\n\
                         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                         Sec-WebSocket-Version: 13\r\n\
                         {forwarded_headers}\r\n\
                         \r\n"
        );

        stream.write_all(handshake.as_bytes()).await.unwrap();

        let mut buf = [0u8; 1024];
        let bytes_read = stream.read(&mut buf).await.unwrap();
        let response = String::from_utf8_lossy(&buf[..bytes_read]);

        assert!(response.contains("101 Switching Protocols"));

        let tunnel = timeout(Duration::from_secs(3), server_task)
            .await
            .expect("forwarded WebSocket connection should be accepted")
            .unwrap();
        let info = tunnel.info().unwrap();
        assert_eq!(info.remote_addr, info.resolved_remote_addr);
        let remote_addr: url::Url = info.remote_addr.unwrap().into();
        let expected_host = match expected_ip.parse::<IpAddr>().unwrap() {
            IpAddr::V4(ip) => url::Host::Ipv4(ip),
            IpAddr::V6(ip) => url::Host::Ipv6(ip),
        };
        assert_eq!(remote_addr.host(), Some(expected_host));
        assert_eq!(remote_addr.port(), Some(peer_addr.port()));
        let proxy_addr = remote_addr
            .query_pairs()
            .find(|(k, _)| k == "proxy")
            .map(|(_, v)| v.into_owned())
            .unwrap();
        assert_eq!(proxy_addr, peer_addr.to_string());
    }

    #[tokio::test]
    async fn websocket_server_rejects_oversized_frame_beyond_limit() {
        use easytier_core::tunnel::Tunnel;
        use futures::StreamExt as _;
        use tokio::net::TcpStream;

        let mut listener = WsTunnelListener::new("ws://127.0.0.1:0".parse().unwrap());
        listener.listen().await.unwrap();
        let local_url = listener.local_url();
        let listener_addr = SocketAddr::from(([127, 0, 0, 1], local_url.port().unwrap()));

        // 1. Valid 20_000-byte frame (well within 65_600B bound) must roundtrip cleanly.
        let client_url = local_url.clone();
        let client_task = tokio::spawn(async move {
            let tcp = TcpStream::connect(listener_addr).await.unwrap();
            super::upgrade_connected(RuntimeTcpSocket::new(tcp), client_url)
                .await
                .unwrap()
        });
        let server_tunnel = timeout(Duration::from_secs(3), listener.accept())
            .await
            .expect("valid WS accept timed out")
            .unwrap();
        let client_tunnel = timeout(Duration::from_secs(3), client_task)
            .await
            .expect("valid WS connect timed out")
            .unwrap();

        let (mut server_stream, mut server_sink) = server_tunnel.split();
        let (mut client_stream, mut client_sink) = client_tunnel.split();

        let payload_20k = vec![0xabu8; 20_000];
        client_sink
            .send(ZCPacket::new_with_payload(&payload_20k))
            .await
            .unwrap();
        client_sink.flush().await.unwrap();
        let received = timeout(Duration::from_secs(3), server_stream.next())
            .await
            .expect("20_000-byte WS frame recv timed out")
            .unwrap()
            .unwrap();
        assert_eq!(received.payload(), payload_20k.as_slice());

        server_sink
            .send(ZCPacket::new_with_payload(&payload_20k))
            .await
            .unwrap();
        server_sink.flush().await.unwrap();
        let echo = timeout(Duration::from_secs(3), client_stream.next())
            .await
            .expect("20_000-byte WS echo recv timed out")
            .unwrap()
            .unwrap();
        assert_eq!(echo.payload(), payload_20k.as_slice());
        drop((
            server_stream,
            server_sink,
            client_stream,
            client_sink,
            server_tunnel,
            client_tunnel,
        ));

        // 2. Oversized masked binary frame (128 KiB > 65_600B) must be rejected by server.
        let mut raw_client = TcpStream::connect(listener_addr).await.unwrap();
        let handshake = format!(
            "GET / HTTP/1.1\r\n\
             Host: {listener_addr}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\
             \r\n"
        );
        let (accept_res, handshake_resp) =
            tokio::join!(timeout(Duration::from_secs(3), listener.accept()), async {
                raw_client.write_all(handshake.as_bytes()).await.unwrap();
                let mut resp_buf = [0u8; 1024];
                let n = timeout(Duration::from_secs(3), raw_client.read(&mut resp_buf))
                    .await
                    .expect("raw WS handshake response timed out")
                    .unwrap();
                String::from_utf8_lossy(&resp_buf[..n]).into_owned()
            });
        assert!(
            handshake_resp.contains("101 Switching Protocols"),
            "unexpected handshake response: {handshake_resp}"
        );

        let server_tunnel = accept_res.expect("raw WS accept timed out").unwrap();
        let (mut server_stream, _server_sink) = server_tunnel.split();

        let oversized_len = 128 * 1024usize;
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut frame = Vec::with_capacity(14 + oversized_len);
        frame.push(0x82); // FIN=1, opcode=Binary
        frame.push(0x80 | 127); // MASK=1, 64-bit extended length
        frame.extend_from_slice(&(oversized_len as u64).to_be_bytes());
        frame.extend_from_slice(&mask);
        for i in 0..oversized_len {
            frame.push(0x5au8 ^ mask[i % 4]);
        }

        let writer_task = tokio::spawn(async move {
            let _ = raw_client.write_all(&frame).await;
            let _ = raw_client.flush().await;
        });

        let server_next = timeout(Duration::from_secs(3), server_stream.next())
            .await
            .expect("server must promptly reject oversized WebSocket frame");
        assert!(
            matches!(server_next, Some(Err(_)) | None),
            "server must reject oversized 128 KiB frame, got {server_next:?}"
        );
        writer_task.abort();
    }

    #[tokio::test]
    async fn ws_ignores_ping_pong_control_frames_and_avoids_accept_hol_blocking() {
        assert!(
            map_from_ws_message(Ok(Message::ping(Vec::new())))
                .await
                .is_none()
        );
        assert!(
            map_from_ws_message(Ok(Message::pong(Vec::new())))
                .await
                .is_none()
        );
        let text_res = map_from_ws_message(Ok(Message::text("bad"))).await;
        assert!(matches!(text_res, Some(Err(TunnelError::InvalidPacket(_)))));

        let mut listener = WsTunnelListener::new("ws://127.0.0.1:0".parse().unwrap());
        listener.listen().await.unwrap();
        let local_url = listener.local_url();
        let listener_addr = SocketAddr::from(([127, 0, 0, 1], local_url.port().unwrap()));

        // Hold one slowloris TCP connection open without sending any HTTP upgrade bytes.
        let _slow_client = tokio::net::TcpStream::connect(listener_addr).await.unwrap();

        // A second valid client must still be accepted promptly (well below SERVER_HANDSHAKE_TIMEOUT = 3s).
        let client_url = local_url.clone();
        let (accept_res, client_res) = timeout(Duration::from_millis(1500), async {
            tokio::join!(listener.accept(), async move {
                let tcp = tokio::net::TcpStream::connect(listener_addr).await.unwrap();
                super::upgrade_connected(RuntimeTcpSocket::new(tcp), client_url).await
            })
        })
        .await
        .expect("slowloris TCP client must not head-of-line block WsTunnelListener::accept");
        accept_res.unwrap();
        client_res.unwrap();
    }
}
