#![cfg(all(
    feature = "test-utils",
    feature = "proxy-cidr-monitor",
    not(feature = "wrapped-transport")
))]

use easytier_core::{
    config::toml::TomlConfig,
    instance::{CoreInstanceConfig, CoreInstanceHostConfig},
};

#[test]
fn manual_routes_require_cidr_monitor_not_wrapped_transport() {
    let toml = TomlConfig::new_from_str(
        r#"
        instance_name = "manual-routes-cidr-monitor"
        routes = ["192.0.2.0/24"]
        "#,
    )
    .unwrap();
    let config = CoreInstanceConfig::from_toml(&toml).unwrap();

    config.validate_build_capabilities_for_test().unwrap();
}

#[test]
fn feature_reduced_core_without_proxy_smoltcp_stack_disables_l4_mux_advertisement() {
    let toml = TomlConfig::new_from_str(
        r#"
        instance_name = "feature-reduced-l4-mux-gate"
        "#,
    )
    .unwrap();
    let host = CoreInstanceHostConfig {
        l4_mux_enabled: true,
        ..Default::default()
    };
    let config = CoreInstanceConfig::from_toml_with_host(&toml, &host).unwrap();
    assert!(config.connectivity.runtime.gateway.l4_mux_enabled);
    assert_eq!(
        config.peer.snapshot.runtime.feature_flags.l4_mux,
        cfg!(feature = "proxy-smoltcp-stack")
    );
    assert!(!config.peer.snapshot.runtime.feature_flags.l4_mux);
}
