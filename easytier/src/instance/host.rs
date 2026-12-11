use std::{
    collections::{BTreeSet, HashSet},
    io::Write as _,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicUsize},
};

use anyhow::Context as _;
use easytier_core::{
    connectivity::{
        composite::{ConnectorEnvironment, ConnectorHostAdapter},
        transport_priority::TransportPriority,
    },
    instance::CoreInstance,
    socket::{NetNamespace, SocketContext},
    tunnel::Tunnel,
};
use serde::{Deserialize, Serialize};

use crate::{
    common::global_ctx::ArcGlobalCtx,
    host_runtime::{NativeHostRuntime, native_host_runtime},
};

pub type NativeInstanceHost = ConnectorHostAdapter<NativeHostRuntime, NativeInstanceEnvironment>;

const MAX_PERSISTED_BOOTSTRAP_PEERS: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedBootstrapPeers {
    pub version: u32,
    pub urls: Vec<url::Url>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum PersistedBootstrapPeersCompat {
    Versioned(PersistedBootstrapPeers),
    LegacyList(Vec<url::Url>),
}

fn sanitize_instance_key(instance_key: &str) -> String {
    let sanitized: String = instance_key
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "default".to_owned()
    } else {
        sanitized
    }
}

fn is_persistable_peer_scheme(scheme: &str) -> bool {
    matches!(
        scheme.to_ascii_lowercase().as_str(),
        "tcp"
            | "udp"
            | "ws"
            | "wss"
            | "wg"
            | "quic"
            | "quic-hy2"
            | "tls-stealth"
            | "faketcp"
            | "http"
            | "https"
            | "txt"
            | "srv"
    )
}

pub fn bootstrap_peers_snapshot_path(state_dir: &Path, instance_key: &str) -> PathBuf {
    let sanitized = sanitize_instance_key(instance_key);
    state_dir.join(format!("bootstrap_peers_{sanitized}.json"))
}

pub fn normalize_bootstrap_peer_urls(urls: &[url::Url]) -> Vec<url::Url> {
    let mut seen = HashSet::new();
    let mut normalized = Vec::new();
    for url in urls {
        if !is_persistable_peer_scheme(url.scheme()) {
            continue;
        }
        if seen.insert(url.as_str().to_owned()) {
            normalized.push(url.clone());
            if normalized.len() >= MAX_PERSISTED_BOOTSTRAP_PEERS {
                break;
            }
        }
    }
    normalized
}

/// Atomically persists live outbound peer URLs to `<state_dir>/bootstrap_peers_<instance>.json`.
/// Does not overwrite an existing non-empty snapshot when `urls` is empty, and skips writing
/// when the normalized URL set matches the already-persisted v1 snapshot on disk.
pub fn save_bootstrap_peers_snapshot(
    state_dir: &Path,
    instance_key: &str,
    urls: &[url::Url],
) -> anyhow::Result<Option<PathBuf>> {
    let normalized = normalize_bootstrap_peer_urls(urls);
    if normalized.is_empty() {
        return Ok(None);
    }

    let target = bootstrap_peers_snapshot_path(state_dir, instance_key);
    if let Ok(raw) = std::fs::read_to_string(&target)
        && let Ok(PersistedBootstrapPeersCompat::Versioned(existing)) =
            serde_json::from_str::<PersistedBootstrapPeersCompat>(&raw)
        && existing.version == 1
    {
        let existing_normalized = normalize_bootstrap_peer_urls(&existing.urls);
        let existing_set: BTreeSet<&str> =
            existing_normalized.iter().map(url::Url::as_str).collect();
        let next_set: BTreeSet<&str> = normalized.iter().map(url::Url::as_str).collect();
        if existing_set == next_set {
            return Ok(None);
        }
    }

    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("failed to create state_dir {}", state_dir.display()))?;

    let sanitized = sanitize_instance_key(instance_key);
    let tmp_path = state_dir.join(format!(
        ".bootstrap_peers_{sanitized}.tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));

    let payload = serde_json::to_vec_pretty(&PersistedBootstrapPeers {
        version: 1,
        urls: normalized,
    })
    .context("failed to serialize bootstrap peers snapshot")?;

    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .with_context(|| format!("failed to open temp file {}", tmp_path.display()))?;
        file.write_all(&payload)
            .with_context(|| format!("failed to write {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to sync {}", tmp_path.display()))?;
    }

    if let Err(err) = std::fs::rename(&tmp_path, &target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to move bootstrap peers snapshot into {}",
                target.display()
            )
        });
    }

    Ok(Some(target))
}

/// Loads persisted bootstrap peer URLs from `<state_dir>/bootstrap_peers_<instance>.json`.
pub fn load_bootstrap_peers_snapshot(state_dir: &Path, instance_key: &str) -> Vec<url::Url> {
    let path = bootstrap_peers_snapshot_path(state_dir, instance_key);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                %err,
                "ignoring unreadable bootstrap peers snapshot"
            );
            return Vec::new();
        }
    };

    match serde_json::from_str::<PersistedBootstrapPeersCompat>(&raw) {
        Ok(PersistedBootstrapPeersCompat::Versioned(v)) => normalize_bootstrap_peer_urls(&v.urls),
        Ok(PersistedBootstrapPeersCompat::LegacyList(urls)) => normalize_bootstrap_peer_urls(&urls),
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                %err,
                "ignoring malformed bootstrap peers snapshot"
            );
            Vec::new()
        }
    }
}

pub fn filter_bootstrap_peer_urls_for_priority(
    urls: Vec<url::Url>,
    priority: &TransportPriority,
) -> Vec<url::Url> {
    urls.into_iter()
        .filter(|url| priority.allows_auto_dial(url.scheme()))
        .collect()
}

/// Feeds persisted bootstrap peer URLs from `state_dir` into `add_runtime_bootstrap_helper`
/// when starting an instance, filtering against the active `TransportPriority` without
/// modifying the saved snapshot on disk.
pub fn restore_instance_bootstrap_peers(
    instance: &CoreInstance<NativeInstanceHost>,
    state_dir: &Path,
) -> usize {
    let urls = load_bootstrap_peers_snapshot(state_dir, instance.instance_name());
    let priority = instance.peer_manager().transport_priority();
    let mut loaded = 0usize;
    let mut skipped_by_priority = 0usize;
    for url in urls {
        if !priority.allows_auto_dial(url.scheme()) {
            skipped_by_priority += 1;
            tracing::debug!(
                instance = instance.instance_name(),
                %url,
                "skipping persisted bootstrap helper url disallowed by transport priority"
            );
            continue;
        }
        match instance.add_runtime_bootstrap_helper(url.clone()) {
            Ok(()) => loaded += 1,
            Err(err) => {
                tracing::debug!(
                    instance = instance.instance_name(),
                    %url,
                    ?err,
                    "skipping persisted bootstrap helper url"
                );
            }
        }
    }
    if loaded > 0 || skipped_by_priority > 0 {
        tracing::info!(
            instance = instance.instance_name(),
            loaded,
            skipped_by_priority,
            "restored persisted bootstrap peer helpers"
        );
    }
    loaded
}

/// Snapshots live outbound peer URLs from `instance` to `<state_dir>/bootstrap_peers_<instance>.json`.
pub fn persist_instance_bootstrap_peers(
    instance: &CoreInstance<NativeInstanceHost>,
    state_dir: &Path,
) {
    let live_urls = instance.live_outbound_peer_urls();
    if live_urls.is_empty() {
        return;
    }
    if let Err(err) = save_bootstrap_peers_snapshot(state_dir, instance.instance_name(), &live_urls)
    {
        tracing::warn!(
            instance = instance.instance_name(),
            ?err,
            "failed to persist bootstrap peers snapshot"
        );
    }
}

/// Instance facts and native external tunnel connectors queried by portable connector policy.
pub struct NativeInstanceEnvironment {
    global_ctx: ArcGlobalCtx,
    runtime: Arc<NativeHostRuntime>,
    socket_context: SocketContext,
    #[cfg_attr(not(feature = "quic"), allow(dead_code))]
    outbound_quic_hy2_conns: Arc<AtomicUsize>,
}

impl NativeInstanceEnvironment {
    fn new(global_ctx: ArcGlobalCtx, runtime: Arc<NativeHostRuntime>) -> Self {
        let socket_context = SocketContext::default()
            .with_socket_mark(global_ctx.get_flags().socket_mark)
            .with_netns(global_ctx.net_ns.name().map(NetNamespace::new));
        Self {
            global_ctx,
            runtime,
            socket_context,
            outbound_quic_hy2_conns: Arc::new(AtomicUsize::new(0)),
        }
    }
}

pub(crate) fn native_instance_host(global_ctx: ArcGlobalCtx) -> Arc<NativeInstanceHost> {
    let runtime = native_host_runtime();
    Arc::new(ConnectorHostAdapter::new(
        runtime.clone(),
        Arc::new(NativeInstanceEnvironment::new(global_ctx, runtime)),
    ))
}

#[async_trait::async_trait]
impl ConnectorEnvironment for NativeInstanceEnvironment {
    fn socket_context(&self) -> SocketContext {
        self.socket_context.clone()
    }

    fn mapped_listeners(&self) -> Vec<url::Url> {
        self.global_ctx.runtime_mapped_listeners()
    }

    fn is_local_ip(&self, ip: &IpAddr) -> bool {
        self.global_ctx.is_ip_local_virtual_ip(ip)
            || self.runtime.is_local_ip(ip, &self.socket_context)
    }

    #[allow(clippy::match_like_matches_macro)]
    fn supports_external_tunnel(&self, scheme: &str) -> bool {
        match scheme {
            "quic-hy2" => cfg!(feature = "quic"),
            _ => false,
        }
    }

    async fn connect_external_tunnel(
        &self,
        url: &url::Url,
    ) -> anyhow::Result<Option<Box<dyn Tunnel>>> {
        match url.scheme() {
            #[cfg(feature = "quic")]
            "quic-hy2" => {
                let opts = crate::tunnel::quic_hy2::QuicHy2Options::from_global_ctx(
                    &self.global_ctx,
                    self.socket_context.clone(),
                )
                .with_active_conns(self.outbound_quic_hy2_conns.clone());
                let connector =
                    crate::tunnel::quic_hy2::QuicHy2TunnelConnector::new(url.clone(), opts);
                let tunnel = connector.connect_tunnel().await?;
                Ok(Some(tunnel))
            }
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::global_ctx::tests::get_mock_global_ctx;

    #[test]
    fn bootstrap_peers_snapshot_roundtrips_deduplicates_and_preserves_existing_on_empty() {
        let dir = tempfile::tempdir().unwrap();
        let urls: Vec<url::Url> = vec![
            "quic-hy2://198.51.100.10:11014?stealth=salamander"
                .parse()
                .unwrap(),
            "tcp://203.0.113.20:11010".parse().unwrap(),
            "quic-hy2://198.51.100.10:11014?stealth=salamander"
                .parse()
                .unwrap(),
            "ring://00000000-0000-0000-0000-000000000001"
                .parse()
                .unwrap(),
        ];

        let saved_path = save_bootstrap_peers_snapshot(dir.path(), "prod/mesh:1", &urls)
            .unwrap()
            .expect("non-empty persistable peers must be written");
        assert!(
            saved_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .eq("bootstrap_peers_prod_mesh_1.json")
        );

        let loaded = load_bootstrap_peers_snapshot(dir.path(), "prod/mesh:1");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0], urls[0]);
        assert_eq!(loaded[1], urls[1]);

        // Empty shutdown list must not wipe out previously persisted good peers.
        assert!(
            save_bootstrap_peers_snapshot(dir.path(), "prod/mesh:1", &[])
                .unwrap()
                .is_none()
        );
        assert_eq!(
            load_bootstrap_peers_snapshot(dir.path(), "prod/mesh:1"),
            loaded
        );

        // Unchanged normalized URL set (even reordered or with non-persistable schemes) skips write.
        let reordered = vec![urls[1].clone(), urls[0].clone(), urls[3].clone()];
        assert!(
            save_bootstrap_peers_snapshot(dir.path(), "prod/mesh:1", &reordered)
                .unwrap()
                .is_none()
        );

        // Changed normalized URL set triggers atomic write.
        let updated = vec![
            urls[0].clone(),
            "quic-hy2://[2001:db8::1]:11014?stealth=salamander"
                .parse()
                .unwrap(),
        ];
        assert!(
            save_bootstrap_peers_snapshot(dir.path(), "prod/mesh:1", &updated)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            load_bootstrap_peers_snapshot(dir.path(), "prod/mesh:1"),
            updated
        );
    }

    #[test]
    fn bootstrap_restore_filter_respects_stealth_first_without_mutating_disk_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let mixed: Vec<url::Url> = vec![
            "tcp://203.0.113.20:11010".parse().unwrap(),
            "quic-hy2://198.51.100.10:11014?stealth=salamander"
                .parse()
                .unwrap(),
            "udp://203.0.113.21:11010".parse().unwrap(),
            "quic-hy2://[2001:db8::10]:11014".parse().unwrap(),
        ];
        let path = save_bootstrap_peers_snapshot(dir.path(), "filter-inst", &mixed)
            .unwrap()
            .unwrap();
        let raw_before = std::fs::read_to_string(&path).unwrap();

        let loaded = load_bootstrap_peers_snapshot(dir.path(), "filter-inst");
        let stealth_filtered = filter_bootstrap_peer_urls_for_priority(
            loaded.clone(),
            &TransportPriority::stealth_first(),
        );
        assert_eq!(
            stealth_filtered,
            vec![mixed[1].clone(), mixed[3].clone()],
            "StealthFirst restore must skip unmasked tcp/udp schemes"
        );

        let auto_filtered =
            filter_bootstrap_peer_urls_for_priority(loaded.clone(), &TransportPriority::auto());
        assert_eq!(
            auto_filtered, mixed,
            "default auto (StealthFallback) restore must preserve fallback tcp/udp entries"
        );

        let compat_filtered = filter_bootstrap_peer_urls_for_priority(
            loaded,
            &TransportPriority::compatibility_first(),
        );
        assert_eq!(compat_filtered, mixed);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw_before);
    }

    #[test]
    fn native_environment_advertises_quic_hy2_external_tunnel_per_feature() {
        let env = NativeInstanceEnvironment::new(get_mock_global_ctx(), native_host_runtime());
        assert_eq!(
            env.supports_external_tunnel("quic-hy2"),
            cfg!(feature = "quic")
        );
        assert!(!env.supports_external_tunnel("tcp"));
    }

    #[cfg(feature = "quic")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_environment_shares_outbound_active_conns_across_quic_hy2_dials() {
        use std::sync::atomic::Ordering;

        use crate::tunnel::quic_hy2::{QuicHy2Options, QuicHy2TunnelListener};
        use easytier_core::socket::SocketListener as _;
        use futures::StreamExt as _;

        crate::utils::init_crypto_provider();
        let ctx = get_mock_global_ctx();
        let mut flags = ctx.get_flags();
        flags.bind_device = false;
        ctx.set_flags(flags);
        let env = NativeInstanceEnvironment::new(ctx.clone(), native_host_runtime());

        let mut server_opts = QuicHy2Options::from_global_ctx(&ctx, env.socket_context());
        server_opts.bind_device = false;
        let mut listener =
            QuicHy2TunnelListener::new("quic-hy2://127.0.0.1:0".parse().unwrap(), server_opts);
        listener.listen().await.unwrap();
        let dial_url = listener.local_url();

        let accept_task = tokio::spawn(async move {
            let t1 = listener.accept().await.unwrap();
            let t2 = listener.accept().await.unwrap();
            (t1, t2)
        });

        let t1 = env
            .connect_external_tunnel(&dial_url)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(env.outbound_quic_hy2_conns.load(Ordering::Relaxed), 1);

        let t2 = env
            .connect_external_tunnel(&dial_url)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(env.outbound_quic_hy2_conns.load(Ordering::Relaxed), 2);

        drop(t1);
        drop(t2);
        assert_eq!(env.outbound_quic_hy2_conns.load(Ordering::Relaxed), 0);

        let (s1, s2) = accept_task.await.unwrap();
        let (mut r1, _) = s1.split();
        let (mut r2, _) = s2.split();
        let _ = r1.next().await;
        let _ = r2.next().await;
    }
}
