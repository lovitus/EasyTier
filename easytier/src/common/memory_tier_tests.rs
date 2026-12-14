use easytier_core::config::memory_tier::{
    dataplane_channel_cap, fq_codel_l3_buckets, fq_codel_l4mux_buckets, framed_max_buffer_bytes,
    host_packet_channel_capacity, l4_mux_initial_rx_window, l4_mux_stream_tx_cap,
    l4_mux_udp_ingress_cap, l4_mux_window_update_threshold, mpsc_l4_mux_data_slots,
    mpsc_network_queue_slots, mpsc_ordinary_capacity, not_sent_lowat_bytes,
    packet_recv_chan_capacity, smoltcp_max_tcp_sockets, smoltcp_tcp_buffer_size,
    smoltcp_udp_buffer_size, smoltcp_udp_meta_size, udp_proxy_response_channel_cap,
    udp_session_queue_capacity,
};

use super::*;

#[test]
fn parses_proc_meminfo_and_classifies_compact_vs_standard() {
    let mem_256m = "MemTotal:         262144 kB\nMemFree:          131072 kB\n";
    let mem_512m = "MemTotal:         524288 kB\n";
    let mem_just_under_1g = "MemTotal:        1048575 kB\n";
    let mem_1g = "MemTotal:        1048576 kB\n";
    let mem_1g_mib = "MemTotal: 1024 MiB\n";
    let mem_2g_gib = "MemTotal: 2 GiB\n";

    assert_eq!(parse_proc_meminfo_bytes(mem_256m), Some(256 * 1024 * 1024));
    assert_eq!(parse_proc_meminfo_bytes(mem_512m), Some(512 * 1024 * 1024));
    assert_eq!(
        parse_proc_meminfo_bytes(mem_just_under_1g),
        Some((1024 * 1024 - 1) * 1024)
    );
    assert_eq!(parse_proc_meminfo_bytes(mem_1g), Some(1024 * 1024 * 1024));
    assert_eq!(
        parse_proc_meminfo_bytes(mem_1g_mib),
        Some(1024 * 1024 * 1024)
    );
    assert_eq!(
        parse_proc_meminfo_bytes(mem_2g_gib),
        Some(2 * 1024 * 1024 * 1024)
    );
    assert_eq!(parse_proc_meminfo_bytes("MemTotal: 0 kB\n"), None);
    assert_eq!(parse_proc_meminfo_bytes("MemFree: 1024 kB\n"), None);
    assert_eq!(parse_proc_meminfo_bytes(""), None);

    assert_eq!(
        classify_memory_tier(parse_proc_meminfo_bytes(mem_256m), false),
        MemoryTier::Compact
    );
    assert_eq!(
        classify_memory_tier(parse_proc_meminfo_bytes(mem_512m), false),
        MemoryTier::Compact
    );
    assert_eq!(
        classify_memory_tier(parse_proc_meminfo_bytes(mem_just_under_1g), false),
        MemoryTier::Compact
    );
    assert_eq!(
        classify_memory_tier(parse_proc_meminfo_bytes(mem_1g), false),
        MemoryTier::Standard
    );
    assert_eq!(
        classify_memory_tier(Some(COMPACT_RAM_THRESHOLD_BYTES), false),
        MemoryTier::Standard
    );
    // 32-bit or WASI/WASM targets always resolve to Compact regardless of host RAM.
    assert_eq!(
        classify_memory_tier(Some(4 * COMPACT_RAM_THRESHOLD_BYTES), true),
        MemoryTier::Compact
    );
    // Unknown host memory resolves conservatively to Compact.
    assert_eq!(classify_memory_tier(None, false), MemoryTier::Compact);
}

#[test]
fn compact_and_standard_tier_sizing_bounds_match_spec() {
    // Core bounds (easytier-core)
    assert_eq!(smoltcp_tcp_buffer_size(MemoryTier::Compact), 256 * 1024);
    assert_eq!(smoltcp_tcp_buffer_size(MemoryTier::Standard), 1024 * 1024);
    assert_eq!(smoltcp_max_tcp_sockets(MemoryTier::Compact), Some(64));
    assert_eq!(smoltcp_max_tcp_sockets(MemoryTier::Standard), None);
    assert_eq!(smoltcp_udp_buffer_size(MemoryTier::Compact), 64 * 1024);
    assert_eq!(smoltcp_udp_buffer_size(MemoryTier::Standard), 256 * 1024);
    assert_eq!(smoltcp_udp_meta_size(MemoryTier::Compact), 128);
    assert_eq!(smoltcp_udp_meta_size(MemoryTier::Standard), 256);

    assert_eq!(dataplane_channel_cap(MemoryTier::Compact), 1024);
    assert_eq!(dataplane_channel_cap(MemoryTier::Standard), 2048);
    assert_eq!(host_packet_channel_capacity(MemoryTier::Compact), 2048);
    assert_eq!(host_packet_channel_capacity(MemoryTier::Standard), 4096);
    assert_eq!(packet_recv_chan_capacity(MemoryTier::Compact), 512);
    assert_eq!(packet_recv_chan_capacity(MemoryTier::Standard), 1024);

    assert_eq!(mpsc_ordinary_capacity(MemoryTier::Compact), 32);
    assert_eq!(mpsc_ordinary_capacity(MemoryTier::Standard), 64);
    assert_eq!(mpsc_network_queue_slots(MemoryTier::Compact), 2048);
    assert_eq!(mpsc_network_queue_slots(MemoryTier::Standard), 2048);
    assert_eq!(mpsc_l4_mux_data_slots(MemoryTier::Compact), 32);
    assert_eq!(mpsc_l4_mux_data_slots(MemoryTier::Standard), 128);
    assert_eq!(fq_codel_l3_buckets(MemoryTier::Compact), 1024);
    assert_eq!(fq_codel_l3_buckets(MemoryTier::Standard), 2048);
    assert_eq!(fq_codel_l4mux_buckets(MemoryTier::Compact), 256);
    assert_eq!(fq_codel_l4mux_buckets(MemoryTier::Standard), 512);

    assert_eq!(l4_mux_initial_rx_window(MemoryTier::Compact), 1024 * 1024);
    assert_eq!(
        l4_mux_initial_rx_window(MemoryTier::Standard),
        4 * 1024 * 1024
    );
    assert_eq!(
        l4_mux_window_update_threshold(MemoryTier::Compact),
        256 * 1024
    );
    assert_eq!(
        l4_mux_window_update_threshold(MemoryTier::Standard),
        1024 * 1024
    );
    assert_eq!(l4_mux_stream_tx_cap(MemoryTier::Compact), 16);
    assert_eq!(l4_mux_stream_tx_cap(MemoryTier::Standard), 32);
    assert_eq!(l4_mux_udp_ingress_cap(MemoryTier::Compact), 256);
    assert_eq!(l4_mux_udp_ingress_cap(MemoryTier::Standard), 512);

    assert_eq!(udp_proxy_response_channel_cap(MemoryTier::Compact), 256);
    assert_eq!(udp_proxy_response_channel_cap(MemoryTier::Standard), 512);
    assert_eq!(udp_session_queue_capacity(MemoryTier::Compact), 256);
    assert_eq!(udp_session_queue_capacity(MemoryTier::Standard), 512);
    assert_eq!(not_sent_lowat_bytes(MemoryTier::Compact), 32 * 1024);
    assert_eq!(not_sent_lowat_bytes(MemoryTier::Standard), 32 * 1024);
    assert_eq!(framed_max_buffer_bytes(MemoryTier::Compact), 32 * 1024);
    assert_eq!(framed_max_buffer_bytes(MemoryTier::Standard), 64 * 1024);

    // Native transport bounds (easytier)
    assert_eq!(tls_max_pending_write_bytes(MemoryTier::Compact), 64 * 1024);
    assert_eq!(tls_max_pending_write_bytes(MemoryTier::Standard), 64 * 1024);
    assert_eq!(
        quic_conn_receive_window(MemoryTier::Compact),
        8 * 1024 * 1024
    );
    assert_eq!(
        quic_conn_receive_window(MemoryTier::Standard),
        16 * 1024 * 1024
    );
    assert_eq!(
        quic_stream_receive_window(MemoryTier::Compact),
        4 * 1024 * 1024
    );
    assert_eq!(
        quic_stream_receive_window(MemoryTier::Standard),
        8 * 1024 * 1024
    );
    assert_eq!(
        quic_send_window_bounds(MemoryTier::Compact),
        (256 * 1024, 32 * 1024, 8 * 1024 * 1024)
    );
    assert_eq!(
        quic_send_window_bounds(MemoryTier::Standard),
        (256 * 1024, 64 * 1024, 16 * 1024 * 1024)
    );
    assert_eq!(quic_session_pool_limits(MemoryTier::Compact), (64, 32));
    assert_eq!(quic_session_pool_limits(MemoryTier::Standard), (256, 128));
    assert_eq!(quic_session_queue_capacity(MemoryTier::Compact), 128);
    assert_eq!(quic_session_queue_capacity(MemoryTier::Standard), 256);
    assert_eq!(
        quic_hy2_conn_receive_window(MemoryTier::Compact),
        8 * 1024 * 1024
    );
    assert_eq!(
        quic_hy2_conn_receive_window(MemoryTier::Standard),
        16 * 1024 * 1024
    );
    assert_eq!(
        quic_hy2_stream_receive_window(MemoryTier::Compact),
        4 * 1024 * 1024
    );
    assert_eq!(
        quic_hy2_stream_receive_window(MemoryTier::Standard),
        8 * 1024 * 1024
    );
    assert_eq!(
        quic_hy2_datagram_recv_buffer(MemoryTier::Compact),
        2 * 1024 * 1024
    );
    assert_eq!(
        quic_hy2_datagram_recv_buffer(MemoryTier::Standard),
        4 * 1024 * 1024
    );
    assert_eq!(
        quic_hy2_datagram_send_buffer(MemoryTier::Compact),
        256 * 1024
    );
    assert_eq!(
        quic_hy2_datagram_send_buffer(MemoryTier::Standard),
        512 * 1024
    );
    assert_eq!(
        quic_hy2_send_window_bounds(MemoryTier::Compact),
        (256 * 1024, 32 * 1024, 8 * 1024 * 1024)
    );
    assert_eq!(
        quic_hy2_send_window_bounds(MemoryTier::Standard),
        (512 * 1024, 64 * 1024, 16 * 1024 * 1024)
    );
    assert_eq!(member_tunnel_buffer_size(MemoryTier::Compact), 512);
    assert_eq!(member_tunnel_buffer_size(MemoryTier::Standard), 1024);

    assert_eq!(
        crate::instance::config::compact_runtime_core_host_config().memory_tier,
        MemoryTier::Compact
    );
}
