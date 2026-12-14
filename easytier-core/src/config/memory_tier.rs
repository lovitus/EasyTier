//! Runtime memory tiering and pure sizing constants for `easytier-core`.
//!
//! `easytier-core` stays WASI-portable and syscall-free; native hosts detect
//! physical RAM in `easytier` and inject [`MemoryTier`] via
//! [`crate::instance::CoreInstanceHostConfig`].

use serde::{Deserialize, Serialize};

/// Memory profile controlling bounded queues, buffers, and stream windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MemoryTier {
    /// Conservative bounds for `< 1 GiB` physical RAM devices (e.g. 256–512 MiB OpenWrt),
    /// 32-bit targets, WASI/WASM guests, or unknown host memory environments.
    Compact,
    /// Full-BDP bounds for 64-bit native hosts with `>= 1 GiB` physical RAM.
    Standard,
}

impl MemoryTier {
    /// Compile-time default tier (`Compact` on 32-bit/WASI, `Standard` on 64-bit native).
    pub const fn default_const() -> Self {
        #[cfg(any(target_arch = "wasm32", target_pointer_width = "32"))]
        {
            Self::Compact
        }
        #[cfg(not(any(target_arch = "wasm32", target_pointer_width = "32")))]
        {
            Self::Standard
        }
    }
}

impl Default for MemoryTier {
    fn default() -> Self {
        Self::default_const()
    }
}

pub const fn smoltcp_tcp_buffer_size(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 256 * 1024,
        MemoryTier::Standard => 1024 * 1024,
    }
}

pub const fn smoltcp_udp_buffer_size(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 64 * 1024,
        MemoryTier::Standard => 256 * 1024,
    }
}

pub const fn smoltcp_udp_meta_size(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 128,
        MemoryTier::Standard => 256,
    }
}

pub const fn smoltcp_max_tcp_sockets(tier: MemoryTier) -> Option<usize> {
    match tier {
        MemoryTier::Compact => Some(64),
        MemoryTier::Standard => None,
    }
}

pub const fn dataplane_channel_cap(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 1024,
        MemoryTier::Standard => 2048,
    }
}

pub const fn host_packet_channel_capacity(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 2048,
        MemoryTier::Standard => 4096,
    }
}

pub const fn packet_recv_chan_capacity(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 512,
        MemoryTier::Standard => 1024,
    }
}

pub const fn mpsc_ordinary_capacity(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 32,
        MemoryTier::Standard => 64,
    }
}

pub const fn mpsc_network_queue_slots(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 2048,
        MemoryTier::Standard => 2048,
    }
}

pub const fn mpsc_l4_mux_data_slots(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 32,
        MemoryTier::Standard => 128,
    }
}

pub const fn fq_codel_l3_buckets(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 1024,
        MemoryTier::Standard => 2048,
    }
}

pub const fn fq_codel_l4mux_buckets(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 256,
        MemoryTier::Standard => 512,
    }
}

pub const fn l4_mux_initial_rx_window(tier: MemoryTier) -> u32 {
    match tier {
        MemoryTier::Compact => 1024 * 1024,
        MemoryTier::Standard => 4 * 1024 * 1024,
    }
}

pub const fn l4_mux_window_update_threshold(tier: MemoryTier) -> u32 {
    match tier {
        MemoryTier::Compact => 256 * 1024,
        MemoryTier::Standard => 1024 * 1024,
    }
}

pub const fn l4_mux_stream_tx_cap(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 16,
        MemoryTier::Standard => 32,
    }
}

pub const fn l4_mux_udp_ingress_cap(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 256,
        MemoryTier::Standard => 512,
    }
}

pub const fn udp_proxy_response_channel_cap(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 256,
        MemoryTier::Standard => 512,
    }
}

pub const fn udp_session_queue_capacity(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 256,
        MemoryTier::Standard => 512,
    }
}

pub const fn not_sent_lowat_bytes(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact | MemoryTier::Standard => 32 * 1024,
    }
}

pub const fn framed_max_buffer_bytes(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 32 * 1024,
        MemoryTier::Standard => 64 * 1024,
    }
}
