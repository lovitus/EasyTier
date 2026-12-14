use std::{num::NonZeroUsize, sync::Arc, time::Duration};

use async_trait::async_trait;
use easytier_core::{
    connectivity::{
        protocol::{
            ClientProtocolUpgrader, ServerProtocolAdmission, ServerProtocolUpgrade,
            ServerProtocolUpgrader,
        },
        transport::ConnectedTransport,
    },
    socket::udp::UdpSession,
    tunnel::Tunnel,
};
use parking_lot::Mutex;

use crate::{
    common::global_ctx::ArcGlobalCtx,
    socket::tcp::RuntimeTcpSocket,
    tunnel::{
        stealth_tls::{ServerTlsConfigCache, resolve_client_sni},
        tls_stealth::{
            TLS_STEALTH_CONNECT_TIMEOUT, TLS_STEALTH_SCHEME, TlsStealthAdmissionSupervisor,
            build_client_tls_config, resolve_fallback_addr, server_alpn_protocols,
            upgrade_client_with_config, upgrade_server_supervised,
        },
    },
};

use super::{ClientAdapter, ServerAdapter};

struct TlsStealthAdapter {
    global_ctx: ArcGlobalCtx,
    cached_server_config: ServerTlsConfigCache,
    cached_client_config: Mutex<Option<Arc<rustls::ClientConfig>>>,
    supervisor: TlsStealthAdmissionSupervisor,
}

impl TlsStealthAdapter {
    fn new(global_ctx: ArcGlobalCtx) -> Self {
        Self {
            global_ctx,
            cached_server_config: ServerTlsConfigCache::new(),
            cached_client_config: Mutex::new(None),
            supervisor: TlsStealthAdmissionSupervisor::default(),
        }
    }

    fn client_tls_config(&self) -> anyhow::Result<Arc<rustls::ClientConfig>> {
        let mut guard = self.cached_client_config.lock();
        if let Some(cfg) = guard.as_ref() {
            return Ok(cfg.clone());
        }
        let built = build_client_tls_config()?;
        *guard = Some(built.clone());
        Ok(built)
    }

    fn server_tls_config(
        &self,
        local_url: &url::Url,
        network_name: &str,
        stealth_sni: &str,
        cert_path: &str,
        key_path: &str,
        has_fallback_backend: bool,
    ) -> anyhow::Result<Arc<rustls::ServerConfig>> {
        let effective_sni = resolve_client_sni(local_url, stealth_sni, network_name);
        let alpn = server_alpn_protocols(has_fallback_backend);
        let (config, _) =
            self.cached_server_config
                .get_or_reload(&effective_sni, cert_path, key_path, &alpn)?;
        Ok(config)
    }
}

pub(super) fn client_adapter(global_ctx: &ArcGlobalCtx) -> ClientAdapter {
    Arc::new(TlsStealthAdapter::new(global_ctx.clone()))
}

pub(super) fn server_adapter(global_ctx: &ArcGlobalCtx) -> ServerAdapter {
    Arc::new(TlsStealthAdapter::new(global_ctx.clone()))
}

#[async_trait]
impl ClientProtocolUpgrader<RuntimeTcpSocket> for TlsStealthAdapter {
    fn supports_scheme(&self, scheme: &str) -> bool {
        scheme == TLS_STEALTH_SCHEME
    }

    fn connect_timeout(&self, scheme: &str) -> Option<Duration> {
        (scheme == TLS_STEALTH_SCHEME).then_some(TLS_STEALTH_CONNECT_TIMEOUT)
    }

    async fn upgrade_client(
        &self,
        connected: ConnectedTransport<RuntimeTcpSocket>,
        requested_url: url::Url,
    ) -> anyhow::Result<Box<dyn Tunnel>> {
        let ConnectedTransport::Tcp(socket) = connected else {
            anyhow::bail!("tls-stealth protocol requires a TCP transport");
        };
        let identity = self.global_ctx.get_network_identity();
        let flags = self.global_ctx.get_flags();
        let client_config = self.client_tls_config()?;
        Ok(upgrade_client_with_config(
            socket,
            requested_url,
            &identity.network_name,
            identity.network_secret.as_deref().unwrap_or(""),
            &flags.stealth_sni,
            client_config,
        )
        .await?)
    }
}

#[async_trait]
impl ServerProtocolUpgrader<RuntimeTcpSocket> for TlsStealthAdapter {
    fn supports_scheme(&self, scheme: &str) -> bool {
        scheme == TLS_STEALTH_SCHEME
    }

    fn max_pending_tcp_upgrades(&self, _scheme: &str) -> Option<NonZeroUsize> {
        // Never block TcpTransportListener::accept(); pre-auth admission, per-IP caps, two-stage
        // deadlines, and watermark FIFO eviction are enforced by `self.supervisor`.
        None
    }

    async fn upgrade_tcp(
        &self,
        socket: RuntimeTcpSocket,
        local_url: url::Url,
    ) -> anyhow::Result<ServerProtocolUpgrade> {
        let identity = self.global_ctx.get_network_identity();
        let flags = self.global_ctx.get_flags();
        let fallback_addr = resolve_fallback_addr(&local_url, &flags.stealth_fallback_addr);
        let server_config = self.server_tls_config(
            &local_url,
            &identity.network_name,
            &flags.stealth_sni,
            &flags.stealth_cert_path,
            &flags.stealth_key_path,
            fallback_addr.is_some(),
        )?;
        Ok(ServerProtocolUpgrade::Tunnel(
            upgrade_server_supervised(
                socket,
                local_url,
                &identity.network_name,
                identity.network_secret.as_deref().unwrap_or(""),
                server_config,
                Some(&self.supervisor),
                fallback_addr.as_deref(),
                Some(&self.global_ctx.net_ns),
            )
            .await?,
        ))
    }

    async fn upgrade_udp(
        &self,
        _session: UdpSession,
        _local_url: url::Url,
        _admission: Option<ServerProtocolAdmission>,
    ) -> anyhow::Result<ServerProtocolUpgrade> {
        anyhow::bail!("tls-stealth protocol requires a TCP transport")
    }

    async fn upgrade_byte_stream(
        &self,
        _socket: RuntimeTcpSocket,
        _local_url: url::Url,
        _remote_url: Option<url::Url>,
    ) -> anyhow::Result<ServerProtocolUpgrade> {
        anyhow::bail!("tls-stealth protocol requires a TCP transport")
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write as _,
        time::{Instant, SystemTime},
    };

    use easytier_core::packet::ZCPacket;
    use futures::{SinkExt as _, StreamExt as _};
    use rcgen::generate_simple_self_signed;
    use rustls::pki_types::ServerName;
    use tempfile::NamedTempFile;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::{TcpListener, TcpStream},
    };
    use tokio_rustls::TlsConnector;

    use super::*;
    use crate::{
        common::{config::NetworkIdentity, global_ctx::tests::get_mock_global_ctx_with_network},
        tunnel::{
            stealth_tls::{build_tls13_client_config, derive_auto_sni},
            tls_stealth::{ALPN_H2, ALPN_HTTP11},
        },
    };

    #[test]
    fn adapter_caches_client_tls_config_across_dials() {
        crate::utils::init_crypto_provider();
        let ctx = get_mock_global_ctx_with_network(Some(NetworkIdentity::new(
            "cache-mesh".to_owned(),
            "cache-secret".to_owned(),
        )));
        let adapter = TlsStealthAdapter::new(ctx);
        let first = adapter.client_tls_config().unwrap();
        let second = adapter.client_tls_config().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn adapter_survives_128_idle_slowloris_sockets_and_authenticates_client_under_1s() {
        crate::utils::init_crypto_provider();
        let ctx = get_mock_global_ctx_with_network(Some(NetworkIdentity::new(
            "slowloris-mesh".to_owned(),
            "slowloris-secret".to_owned(),
        )));
        let server_adapter = Arc::new(TlsStealthAdapter::new(ctx.clone()));
        let client_adapter = Arc::new(TlsStealthAdapter::new(ctx));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen_addr = listener.local_addr().unwrap();
        let listen_url: url::Url = format!("tls-stealth://{listen_addr}").parse().unwrap();

        let (tunnel_tx, mut tunnel_rx) = tokio::sync::mpsc::channel(16);
        let accept_url = listen_url.clone();
        let accept_adapter = server_adapter.clone();
        let accept_loop = tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let adapter = accept_adapter.clone();
                let url = accept_url.clone();
                let tx = tunnel_tx.clone();
                tokio::spawn(async move {
                    if let Ok(ServerProtocolUpgrade::Tunnel(tunnel)) =
                        adapter.upgrade_tcp(RuntimeTcpSocket::new(sock), url).await
                    {
                        let _ = tx.send(tunnel).await;
                    }
                });
            }
        });

        // Open 64 raw empty TCP Slowloris sockets + 64 post-TLS silent Slowloris sockets (128 total).
        let mut raw_idle_sockets = Vec::with_capacity(64);
        for _ in 0..64 {
            raw_idle_sockets.push(TcpStream::connect(listen_addr).await.unwrap());
        }

        let probe_tls_cfg =
            Arc::new(build_tls13_client_config(vec![ALPN_HTTP11.to_vec()]).unwrap());
        let probe_connector = TlsConnector::from(probe_tls_cfg);
        let sni = ServerName::try_from(derive_auto_sni("slowloris-mesh", None)).unwrap();
        let mut post_tls_silent_sockets = Vec::with_capacity(64);
        for _ in 0..64 {
            let tcp = TcpStream::connect(listen_addr).await.unwrap();
            if let Ok(tls) = probe_connector.connect(sni.clone(), tcp).await {
                post_tls_silent_sockets.push(tls);
            }
        }
        tokio::task::yield_now().await;

        assert!(
            server_adapter
                .supervisor
                .per_ip_preauth_count(listen_addr.ip())
                <= crate::tunnel::tls_stealth::TLS_STEALTH_MAX_PER_IP_PREAUTH,
            "per-IP pre-auth cap must never exceed 8 active slots"
        );

        // Now connect a legitimate client while all 128 Slowloris handles remain open on the client side.
        let started = Instant::now();
        let legit_sock = TcpStream::connect(listen_addr).await.unwrap();
        let client_tunnel = tokio::time::timeout(
            Duration::from_millis(950),
            client_adapter.upgrade_client(
                ConnectedTransport::Tcp(RuntimeTcpSocket::new(legit_sock)),
                listen_url,
            ),
        )
        .await
        .expect("legitimate tls-stealth client must connect in < 1s under 128-socket Slowloris")
        .expect("legitimate tls-stealth handshake must succeed");
        let server_tunnel = tokio::time::timeout(Duration::from_millis(950), tunnel_rx.recv())
            .await
            .expect("server must yield authenticated tunnel in < 1s")
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "legitimate auth took {:?} (>= 1s)",
            started.elapsed()
        );

        let (mut c_rx, mut c_tx) = client_tunnel.split();
        let (mut s_rx, mut s_tx) = server_tunnel.split();
        c_tx.send(ZCPacket::new_with_payload(b"anti-slowloris-ok"))
            .await
            .unwrap();
        assert_eq!(
            s_rx.next().await.unwrap().unwrap().payload(),
            b"anti-slowloris-ok"
        );
        s_tx.send(ZCPacket::new_with_payload(b"anti-slowloris-ack"))
            .await
            .unwrap();
        assert_eq!(
            c_rx.next().await.unwrap().unwrap().payload(),
            b"anti-slowloris-ack"
        );

        drop(raw_idle_sockets);
        drop(post_tls_silent_sockets);
        accept_loop.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn adapter_splices_unauthenticated_probes_to_fallback_backend_and_authenticates_peers() {
        crate::utils::init_crypto_provider();

        // Start a local mock HTTP backend returning 200 OK.
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = http_listener.accept().await {
                tokio::spawn(async move {
                    let mut req = Vec::with_capacity(512);
                    let mut tmp = [0u8; 512];
                    while let Ok(n) = sock.read(&mut tmp).await {
                        if n == 0 {
                            break;
                        }
                        req.extend_from_slice(&tmp[..n]);
                        if req.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let body = b"real-backend-200-ok\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let ctx = get_mock_global_ctx_with_network(Some(NetworkIdentity::new(
            "trojan-fallback-mesh".to_owned(),
            "trojan-fallback-secret".to_owned(),
        )));
        let mut flags = ctx.get_flags();
        flags.stealth_fallback_addr = http_addr.to_string();
        ctx.set_flags(flags);

        let server_adapter = Arc::new(TlsStealthAdapter::new(ctx.clone()));
        let client_adapter = Arc::new(TlsStealthAdapter::new(ctx));

        let stealth_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stealth_addr = stealth_listener.local_addr().unwrap();
        let stealth_url: url::Url = format!("tls-stealth://{stealth_addr}").parse().unwrap();

        let (tunnel_tx, mut tunnel_rx) = tokio::sync::mpsc::channel(8);
        let accept_url = stealth_url.clone();
        let accept_adapter = server_adapter.clone();
        let accept_loop = tokio::spawn(async move {
            while let Ok((sock, _)) = stealth_listener.accept().await {
                let adapter = accept_adapter.clone();
                let url = accept_url.clone();
                let tx = tunnel_tx.clone();
                tokio::spawn(async move {
                    if let Ok(ServerProtocolUpgrade::Tunnel(tunnel)) =
                        adapter.upgrade_tcp(RuntimeTcpSocket::new(sock), url).await
                    {
                        let _ = tx.send(tunnel).await;
                    }
                });
            }
        });

        // 1. Both HTTP/1.1-only and curl-style [h2, http/1.1] unauthenticated probes receive
        // transparent 200 OK from the real backend web server!
        let sni = ServerName::try_from(derive_auto_sni("trojan-fallback-mesh", None)).unwrap();
        for offered_alpn in [
            vec![ALPN_HTTP11.to_vec()],
            vec![ALPN_H2.to_vec(), ALPN_HTTP11.to_vec()],
        ] {
            let tcp = TcpStream::connect(stealth_addr).await.unwrap();
            let connector =
                TlsConnector::from(Arc::new(build_tls13_client_config(offered_alpn).unwrap()));
            let mut tls = connector.connect(sni.clone(), tcp).await.unwrap();
            assert_eq!(tls.get_ref().1.alpn_protocol(), Some(ALPN_HTTP11));
            tls.write_all(
                b"GET /index.html HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            tls.flush().await.unwrap();
            let mut resp = Vec::new();
            tls.read_to_end(&mut resp).await.unwrap();
            let resp_str = String::from_utf8_lossy(&resp);
            assert!(
                resp_str.starts_with("HTTP/1.1 200 OK\r\n")
                    && resp_str.ends_with("real-backend-200-ok\n"),
                "expected transparent 200 OK splice, got: {resp_str}"
            );
        }

        // 2. Legitimate EasyTier peer on the EXACT SAME listener authenticates and passes traffic!
        let peer_sock = TcpStream::connect(stealth_addr).await.unwrap();
        let client_tunnel = client_adapter
            .upgrade_client(
                ConnectedTransport::Tcp(RuntimeTcpSocket::new(peer_sock)),
                stealth_url.clone(),
            )
            .await
            .unwrap();
        let server_tunnel = tunnel_rx.recv().await.unwrap();
        let (mut c_rx, mut c_tx) = client_tunnel.split();
        let (mut s_rx, mut s_tx) = server_tunnel.split();
        c_tx.send(ZCPacket::new_with_payload(b"tunnel-on-fallback-listener"))
            .await
            .unwrap();
        assert_eq!(
            s_rx.next().await.unwrap().unwrap().payload(),
            b"tunnel-on-fallback-listener"
        );
        s_tx.send(ZCPacket::new_with_payload(b"tunnel-reply-ok"))
            .await
            .unwrap();
        assert_eq!(
            c_rx.next().await.unwrap().unwrap().payload(),
            b"tunnel-reply-ok"
        );

        // 3. If fallback backend stops (unreachable), listener gracefully falls back to built-in 404 decoy.
        http_server.abort();
        tokio::task::yield_now().await;
        let dead_port_url: url::Url = format!("tls-stealth://{stealth_addr}?fallback=127.0.0.1:1")
            .parse()
            .unwrap();
        let (c_sock, s_sock) = tokio::join!(TcpStream::connect(stealth_addr), async {
            // Direct upgrade_tcp call with unreachable ?fallback= query override:
            TcpListener::bind("127.0.0.1:0").await.unwrap()
        });
        drop(c_sock);
        let addr2 = s_sock.local_addr().unwrap();
        let url2: url::Url = format!("tls-stealth://{addr2}?fallback=127.0.0.1:1")
            .parse()
            .unwrap();
        let _ = dead_port_url;
        let srv_adapter2 = server_adapter.clone();
        let srv_task = tokio::spawn(async move {
            let (accepted, _) = s_sock.accept().await.unwrap();
            let _ = srv_adapter2
                .upgrade_tcp(RuntimeTcpSocket::new(accepted), url2)
                .await;
        });
        let probe_tcp = TcpStream::connect(addr2).await.unwrap();
        let connector = TlsConnector::from(Arc::new(
            build_tls13_client_config(vec![ALPN_HTTP11.to_vec()]).unwrap(),
        ));
        let mut probe_tls = connector.connect(sni, probe_tcp).await.unwrap();
        probe_tls
            .write_all(b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        probe_tls.flush().await.unwrap();
        let mut decoy_resp = Vec::new();
        probe_tls.read_to_end(&mut decoy_resp).await.unwrap();
        assert!(decoy_resp.starts_with(b"HTTP/1.1 404 Not Found\r\n"));
        let _ = srv_task.await;

        accept_loop.abort();
    }

    #[tokio::test]
    async fn adapter_hot_reloads_renewed_pem_certificate_on_disk() {
        crate::utils::init_crypto_provider();
        let cert_v1 = generate_simple_self_signed(vec!["tls-acme.example.net".to_owned()]).unwrap();
        let cert_v2 = generate_simple_self_signed(vec![
            "tls-acme.example.net".to_owned(),
            "renewed.tls-acme.example.net".to_owned(),
        ])
        .unwrap();
        let der_v1 = cert_v1.cert.der().as_ref().to_vec();
        let der_v2 = cert_v2.cert.der().as_ref().to_vec();

        let mut cert_file = NamedTempFile::new().unwrap();
        cert_file.write_all(cert_v1.cert.pem().as_bytes()).unwrap();
        cert_file.flush().unwrap();
        let mut key_file = NamedTempFile::new().unwrap();
        key_file
            .write_all(cert_v1.signing_key.serialize_pem().as_bytes())
            .unwrap();
        key_file.flush().unwrap();

        let ctx = get_mock_global_ctx_with_network(Some(NetworkIdentity::new(
            "tls-pem-reload".to_owned(),
            "tls-pem-secret".to_owned(),
        )));
        let mut flags = ctx.get_flags();
        flags.stealth_sni = "tls-acme.example.net".to_owned();
        flags.stealth_cert_path = cert_file.path().display().to_string();
        flags.stealth_key_path = key_file.path().display().to_string();
        ctx.set_flags(flags);

        let server_adapter = Arc::new(TlsStealthAdapter::new(ctx));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url: url::Url = format!("tls-stealth://{addr}").parse().unwrap();

        async fn fetch_leaf_der(
            listener: &TcpListener,
            addr: std::net::SocketAddr,
            adapter: Arc<TlsStealthAdapter>,
            url: url::Url,
        ) -> Vec<u8> {
            let client_fut = async {
                let tcp = TcpStream::connect(addr).await.unwrap();
                let connector = TlsConnector::from(Arc::new(
                    build_tls13_client_config(vec![ALPN_HTTP11.to_vec()]).unwrap(),
                ));
                let mut tls = connector
                    .connect(ServerName::try_from("tls-acme.example.net").unwrap(), tcp)
                    .await
                    .unwrap();
                let leaf = tls.get_ref().1.peer_certificates().unwrap()[0]
                    .as_ref()
                    .to_vec();
                let _ = tls.shutdown().await;
                leaf
            };
            let server_fut = async {
                let (sock, _) = listener.accept().await.unwrap();
                let _ = adapter.upgrade_tcp(RuntimeTcpSocket::new(sock), url).await;
            };
            let (leaf, _) = tokio::join!(client_fut, server_fut);
            leaf
        }

        assert_eq!(
            fetch_leaf_der(&listener, addr, server_adapter.clone(), url.clone()).await,
            der_v1
        );

        std::fs::write(cert_file.path(), cert_v2.cert.pem().as_bytes()).unwrap();
        std::fs::write(
            key_file.path(),
            cert_v2.signing_key.serialize_pem().as_bytes(),
        )
        .unwrap();
        let bumped = SystemTime::now() + Duration::from_secs(10);
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .open(cert_file.path())
            .and_then(|f| f.set_modified(bumped));
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .open(key_file.path())
            .and_then(|f| f.set_modified(bumped));

        tokio::time::sleep(
            crate::tunnel::stealth_tls::PEM_STAT_POLL_INTERVAL + Duration::from_millis(50),
        )
        .await;

        assert_eq!(
            fetch_leaf_der(&listener, addr, server_adapter, url).await,
            der_v2
        );
    }
}
