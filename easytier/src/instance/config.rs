use std::sync::{Arc, OnceLock};

#[cfg(feature = "management")]
use crate::common::credential_manager::runtime_credential_storage;
#[cfg(test)]
use crate::common::global_ctx::GlobalCtxEvent;
use crate::{
    common::{constants::EASYTIER_VERSION, global_ctx::ArcGlobalCtx},
    tunnel::supported_endpoint_schemes,
};
use easytier_core::{
    config::peers::HostRoutingPolicy,
    instance::{CoreConnectivityMode, CoreInstanceHostConfig},
    peers::credential_manager::CredentialStorage,
};

/// Only constrain user-space `--no-tun` `smoltcp` ring buffers (`256 KiB` + `64` sockets) on
/// genuinely RAM-starved embedded routers (`< 512 MiB` physical RAM) or 32-bit / WASM targets.
/// All `>= 512 MiB` 64-bit hosts (including 1 GB VPSes with ~970 MiB visible RAM) use full windows.
const LOW_MEMORY_SMOLTCP_THRESHOLD_BYTES: u64 = 512 * 1024 * 1024;

#[cfg(any(target_os = "linux", target_os = "android", test))]
fn parse_proc_meminfo_bytes(meminfo: &str) -> Option<u64> {
    for line in meminfo.lines() {
        let Some(rest) = line.strip_prefix("MemTotal:") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let value = parts.next()?.parse::<u64>().ok()?;
        if value == 0 {
            return None;
        }
        let multiplier: u64 = match parts.next().unwrap_or("kB") {
            "B" | "b" => 1,
            "kB" | "KB" | "KiB" => 1024,
            "mB" | "MB" | "MiB" => 1024 * 1024,
            "gB" | "GB" | "GiB" => 1024 * 1024 * 1024,
            _ => return None,
        };
        return value.checked_mul(multiplier);
    }
    None
}

fn classify_low_memory_smoltcp(total_bytes: Option<u64>, is_32bit_or_wasm: bool) -> bool {
    if is_32bit_or_wasm {
        return true;
    }
    matches!(total_bytes, Some(bytes) if bytes < LOW_MEMORY_SMOLTCP_THRESHOLD_BYTES)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn detect_physical_memory_bytes() -> Option<u64> {
    if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo")
        && let Some(bytes) = parse_proc_meminfo_bytes(&meminfo)
    {
        return Some(bytes);
    }
    let pages = unsafe { nix::libc::sysconf(nix::libc::_SC_PHYS_PAGES) };
    let page_size = unsafe { nix::libc::sysconf(nix::libc::_SC_PAGESIZE) };
    if pages > 0 && page_size > 0 {
        u64::try_from(pages)
            .ok()
            .and_then(|p| u64::try_from(page_size).ok().and_then(|s| p.checked_mul(s)))
            .filter(|&b| b > 0)
    } else {
        None
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn detect_physical_memory_bytes() -> Option<u64> {
    None
}

fn detect_low_memory_smoltcp() -> bool {
    static LOW_MEM: OnceLock<bool> = OnceLock::new();
    *LOW_MEM.get_or_init(|| {
        classify_low_memory_smoltcp(
            detect_physical_memory_bytes(),
            cfg!(any(target_arch = "wasm32", target_pointer_width = "32")),
        )
    })
}

fn parse_l4_mux_env_enabled(value: Option<&std::ffi::OsStr>) -> bool {
    let Some(value) = value else {
        return true;
    };
    let trimmed = value.to_string_lossy();
    let trimmed = trimmed.trim();
    !(trimmed == "0" || trimmed.eq_ignore_ascii_case("false"))
}

/// Projects only native Host policy and build capabilities. All TOML-derived
/// Instance configuration is normalized by `easytier-core`.
pub(crate) fn runtime_core_host_config() -> CoreInstanceHostConfig {
    let hostname = gethostname::gethostname().to_string_lossy().to_string();
    CoreInstanceHostConfig {
        hostname_fallback: (!hostname.is_empty()).then_some(hostname),
        host_routing: HostRoutingPolicy {
            local_exit_node_fallback: cfg!(target_env = "ohos"),
        },
        force_exit_node: cfg!(target_env = "ohos"),
        allow_interface_bind: !cfg!(any(
            target_os = "android",
            target_os = "ios",
            all(target_os = "macos", feature = "macos-ne"),
            target_env = "ohos"
        )),
        smoltcp_available: cfg!(feature = "smoltcp"),
        requires_smoltcp: cfg!(any(
            target_os = "android",
            target_os = "ios",
            all(target_os = "macos", feature = "macos-ne"),
            target_env = "ohos"
        )),
        icmp_failure_is_fatal: cfg!(not(any(
            target_os = "android",
            target_os = "ios",
            all(target_os = "macos", feature = "macos-ne"),
            target_env = "ohos"
        ))),
        public_ipv6_provider_supported: cfg!(all(
            target_os = "linux",
            feature = "public-ipv6-provider"
        )),
        gateway_enabled: cfg!(feature = "socks5"),
        proxy_enabled: cfg!(any(feature = "kcp", feature = "quic")),
        vpn_portal_enabled: cfg!(feature = "wireguard"),
        magic_dns_enabled: cfg!(feature = "magic-dns"),
        kcp_enabled: cfg!(feature = "kcp"),
        quic_enabled: cfg!(feature = "quic"),
        udp_broadcast_enabled: cfg!(all(target_os = "windows", feature = "tun")),
        upnp_enabled: cfg!(feature = "upnp"),
        tcp_hole_punching_enabled: cfg!(feature = "tcp-hole-punch"),
        l4_mux_enabled: cfg!(feature = "smoltcp")
            && parse_l4_mux_env_enabled(std::env::var_os("EASYTIER_L4_MUX").as_deref()),
        ignore_unsupported_config: false,
        connectivity: CoreConnectivityMode::Full,
        easytier_version: EASYTIER_VERSION.to_owned(),
        endpoint_protocols: supported_endpoint_schemes(),
        low_memory_smoltcp: detect_low_memory_smoltcp(),
    }
}

#[allow(dead_code)]
pub(crate) fn compact_runtime_core_host_config() -> CoreInstanceHostConfig {
    let mut config = runtime_core_host_config();
    config.force_exit_node = false;
    config.host_routing.local_exit_node_fallback = false;
    config.public_ipv6_provider_supported = false;
    config.gateway_enabled = false;
    config.proxy_enabled = cfg!(feature = "smoltcp");
    config.vpn_portal_enabled = false;
    config.magic_dns_enabled = false;
    config.kcp_enabled = false;
    config.quic_enabled = false;
    config.udp_broadcast_enabled = false;
    config.upnp_enabled = false;
    config.tcp_hole_punching_enabled = false;
    config.l4_mux_enabled = false;
    config.ignore_unsupported_config = true;
    config.low_memory_smoltcp = true;
    let mut protocols = Vec::new();
    if cfg!(feature = "quic") {
        protocols.push("quic-hy2".to_owned());
    }
    if cfg!(feature = "tls-stealth") {
        protocols.push("tls-stealth".to_owned());
    }
    protocols.push("tcp".to_owned());
    protocols.push("udp".to_owned());
    config.endpoint_protocols = protocols;
    config
}

pub(crate) fn runtime_peer_credential_storage(
    global_ctx: &ArcGlobalCtx,
) -> Option<Arc<dyn CredentialStorage>> {
    #[cfg(not(feature = "management"))]
    {
        let _ = global_ctx;
        None
    }
    #[cfg(feature = "management")]
    runtime_credential_storage(global_ctx.config.get_credential_file())
}

#[cfg(test)]
pub(crate) fn test_core_instance_config(
    global_ctx: &ArcGlobalCtx,
) -> easytier_core::instance::CoreInstanceConfig {
    use easytier_core::config::toml::{ConfigLoader as _, TomlConfig};

    let config = TomlConfig::new_from_str(&global_ctx.config.dump())
        .expect("test configuration should round-trip through TOML");
    config.set_ipv4(global_ctx.get_ipv4());
    config.set_ipv6(global_ctx.get_ipv6());
    config.set_flags(global_ctx.get_flags());
    let mut host = runtime_core_host_config();
    let hostname = global_ctx.get_hostname();
    host.hostname_fallback = (!hostname.is_empty()).then_some(hostname);
    easytier_core::instance::CoreInstanceConfig::from_toml_with_host(&config, &host)
        .expect("test configuration should normalize")
}

#[cfg(test)]
pub(crate) fn test_runtime_instance_config(
    global_ctx: &ArcGlobalCtx,
) -> easytier_core::config::runtime::CoreInstanceRuntimeConfig {
    let config = test_core_instance_config(global_ctx);
    easytier_core::config::runtime::CoreInstanceRuntimeConfig {
        services: config.connectivity.runtime,
        peer: Arc::new(config.peer.snapshot),
    }
}

#[cfg(test)]
mod tests {
    use easytier_core::{
        config::toml::TomlConfig,
        events::{CoreEvent, CoreEventSink},
    };

    use crate::common::global_ctx::tests::get_mock_global_ctx;

    use super::*;

    #[test]
    fn native_host_config_contains_only_platform_policy() {
        let config = runtime_core_host_config();
        let hostname = gethostname::gethostname().to_string_lossy().to_string();

        assert_eq!(
            config.hostname_fallback,
            (!hostname.is_empty()).then_some(hostname)
        );
        assert_eq!(config.gateway_enabled, cfg!(feature = "socks5"));
        assert_eq!(config.smoltcp_available, cfg!(feature = "smoltcp"));
        assert_eq!(
            config.public_ipv6_provider_supported,
            cfg!(all(target_os = "linux", feature = "public-ipv6-provider"))
        );
        assert_eq!(config.easytier_version, EASYTIER_VERSION);
    }

    #[test]
    fn clearing_configured_hostname_does_not_reuse_the_old_value() {
        let host = runtime_core_host_config();
        let initial = TomlConfig::new_from_str("hostname = \"configured-host\"").unwrap();
        let cleared = TomlConfig::new_from_str("hostname = \"\"").unwrap();

        let initial =
            easytier_core::instance::CoreInstanceConfig::from_toml_with_host(&initial, &host)
                .unwrap();
        let cleared =
            easytier_core::instance::CoreInstanceConfig::from_toml_with_host(&cleared, &host)
                .unwrap();

        assert_eq!(
            initial.peer.snapshot.runtime.core.node.hostname.as_deref(),
            Some("configured-host")
        );
        assert_ne!(
            cleared.peer.snapshot.runtime.core.node.hostname.as_deref(),
            Some("configured-host")
        );
        assert_eq!(
            cleared.peer.snapshot.runtime.core.node.hostname.as_deref(),
            host.hostname_fallback.as_deref()
        );
    }

    #[test]
    fn test_config_uses_current_global_context_hostname_as_fallback() {
        let global_ctx = get_mock_global_ctx();
        global_ctx.set_hostname("test-hostname".to_owned());

        let config = test_core_instance_config(&global_ctx);

        assert_eq!(
            config.peer.snapshot.runtime.core.node.hostname.as_deref(),
            Some("test-hostname")
        );
    }

    #[tokio::test]
    async fn core_event_sink_projects_peer_events_to_global_context() {
        let global_ctx = get_mock_global_ctx();
        let mut events = global_ctx.subscribe();
        CoreEventSink::emit(global_ctx.as_ref(), CoreEvent::PeerAdded(7));

        assert!(matches!(
            events.recv().await.unwrap(),
            GlobalCtxEvent::PeerAdded(7)
        ));
    }

    #[test]
    fn l4_mux_env_parsing_disables_only_on_zero_or_false() {
        use std::ffi::OsStr;

        assert!(parse_l4_mux_env_enabled(None));
        assert!(parse_l4_mux_env_enabled(Some(OsStr::new(""))));
        assert!(parse_l4_mux_env_enabled(Some(OsStr::new("1"))));
        assert!(parse_l4_mux_env_enabled(Some(OsStr::new("true"))));
        assert!(!parse_l4_mux_env_enabled(Some(OsStr::new("0"))));
        assert!(!parse_l4_mux_env_enabled(Some(OsStr::new(" 0 "))));
        assert!(!parse_l4_mux_env_enabled(Some(OsStr::new("false"))));
        assert!(!parse_l4_mux_env_enabled(Some(OsStr::new("FALSE"))));
    }

    #[tokio::test]
    async fn core_event_sink_projects_credential_changes_to_global_context() {
        let global_ctx = get_mock_global_ctx();
        let mut events = global_ctx.subscribe();
        CoreEventSink::emit(global_ctx.as_ref(), CoreEvent::CredentialChanged);

        assert!(matches!(
            events.recv().await.unwrap(),
            GlobalCtxEvent::CredentialChanged
        ));
    }

    #[test]
    fn low_memory_smoltcp_only_triggers_below_512m_or_32bit() {
        assert!(classify_low_memory_smoltcp(
            parse_proc_meminfo_bytes("MemTotal:       262144 kB\n"),
            false,
        ));
        assert!(!classify_low_memory_smoltcp(
            parse_proc_meminfo_bytes("MemTotal:       524288 kB\n"),
            false,
        ));
        assert!(!classify_low_memory_smoltcp(
            parse_proc_meminfo_bytes("MemTotal:       995328 kB\n"),
            false,
        ));
        assert!(!classify_low_memory_smoltcp(None, false));
        assert!(classify_low_memory_smoltcp(
            Some(4 * 1024 * 1024 * 1024),
            true,
        ));
    }
}
