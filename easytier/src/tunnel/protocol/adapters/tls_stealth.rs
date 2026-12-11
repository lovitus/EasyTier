use std::{num::NonZeroUsize, path::Path, sync::Arc, time::Duration};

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
        stealth_tls::resolve_server_sni,
        tls_stealth::{
            TLS_STEALTH_CONNECT_TIMEOUT, TLS_STEALTH_MAX_PENDING_UPGRADES, TLS_STEALTH_SCHEME,
            build_server_tls_config, upgrade_client, upgrade_server_with_config,
        },
    },
};

use super::{ClientAdapter, ServerAdapter};

const MAX_PENDING_UPGRADES: NonZeroUsize = NonZeroUsize::new(TLS_STEALTH_MAX_PENDING_UPGRADES)
    .expect("TLS_STEALTH_MAX_PENDING_UPGRADES must be non-zero");

struct CachedServerTlsConfig {
    sni: String,
    cert_path: String,
    key_path: String,
    config: Arc<rustls::ServerConfig>,
}

struct TlsStealthAdapter {
    global_ctx: ArcGlobalCtx,
    cached_server_config: Mutex<Option<CachedServerTlsConfig>>,
}

impl TlsStealthAdapter {
    fn new(global_ctx: ArcGlobalCtx) -> Self {
        Self {
            global_ctx,
            cached_server_config: Mutex::new(None),
        }
    }

    fn server_tls_config(
        &self,
        network_name: &str,
        stealth_sni: &str,
        cert_path: &str,
        key_path: &str,
    ) -> anyhow::Result<Arc<rustls::ServerConfig>> {
        let effective_sni = resolve_server_sni(stealth_sni, network_name);
        let trimmed_cert = cert_path.trim();
        let trimmed_key = key_path.trim();

        let mut guard = self.cached_server_config.lock();
        if let Some(cached) = guard.as_ref()
            && cached.sni == effective_sni
            && cached.cert_path == trimmed_cert
            && cached.key_path == trimmed_key
        {
            return Ok(cached.config.clone());
        }

        let (cert_opt, key_opt) = match (trimmed_cert.is_empty(), trimmed_key.is_empty()) {
            (true, true) => (None, None),
            (false, false) => (Some(Path::new(trimmed_cert)), Some(Path::new(trimmed_key))),
            _ => anyhow::bail!(
                "stealth_cert_path and stealth_key_path must both be configured together"
            ),
        };
        let config = build_server_tls_config(&effective_sni, cert_opt, key_opt)?;
        *guard = Some(CachedServerTlsConfig {
            sni: effective_sni,
            cert_path: trimmed_cert.to_owned(),
            key_path: trimmed_key.to_owned(),
            config: config.clone(),
        });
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
        Ok(upgrade_client(
            socket,
            requested_url,
            &identity.network_name,
            identity.network_secret.as_deref().unwrap_or(""),
            &flags.stealth_sni,
        )
        .await?)
    }
}

#[async_trait]
impl ServerProtocolUpgrader<RuntimeTcpSocket> for TlsStealthAdapter {
    fn supports_scheme(&self, scheme: &str) -> bool {
        scheme == TLS_STEALTH_SCHEME
    }

    fn max_pending_tcp_upgrades(&self, scheme: &str) -> Option<NonZeroUsize> {
        (scheme == TLS_STEALTH_SCHEME).then_some(MAX_PENDING_UPGRADES)
    }

    async fn upgrade_tcp(
        &self,
        socket: RuntimeTcpSocket,
        local_url: url::Url,
    ) -> anyhow::Result<ServerProtocolUpgrade> {
        let identity = self.global_ctx.get_network_identity();
        let flags = self.global_ctx.get_flags();
        let server_config = self.server_tls_config(
            &identity.network_name,
            &flags.stealth_sni,
            &flags.stealth_cert_path,
            &flags.stealth_key_path,
        )?;
        Ok(ServerProtocolUpgrade::Tunnel(
            upgrade_server_with_config(
                socket,
                local_url,
                &identity.network_name,
                identity.network_secret.as_deref().unwrap_or(""),
                server_config,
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
