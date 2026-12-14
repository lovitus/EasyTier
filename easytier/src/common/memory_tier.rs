use std::sync::OnceLock;

use easytier_core::config::MemoryTier;

pub const COMPACT_RAM_THRESHOLD_BYTES: u64 = 1024 * 1024 * 1024;

pub fn classify_memory_tier(total_bytes: Option<u64>, is_32bit_or_wasm: bool) -> MemoryTier {
    if is_32bit_or_wasm {
        return MemoryTier::Compact;
    }
    match total_bytes {
        Some(bytes) if bytes >= COMPACT_RAM_THRESHOLD_BYTES => MemoryTier::Standard,
        _ => MemoryTier::Compact,
    }
}

pub fn parse_proc_meminfo_bytes(meminfo: &str) -> Option<u64> {
    for line in meminfo.lines() {
        let Some(rest) = line.strip_prefix("MemTotal:") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let value_str = parts.next()?;
        let value = value_str.parse::<u64>().ok()?;
        if value == 0 {
            return None;
        }
        let unit = parts.next().unwrap_or("kB");
        let multiplier: u64 = match unit {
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

#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn detect_physical_memory_bytes() -> Option<u64> {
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

#[cfg(target_os = "macos")]
pub fn detect_physical_memory_bytes() -> Option<u64> {
    let mut memsize: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    let ret = unsafe {
        nix::libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut memsize).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (ret == 0 && size == std::mem::size_of::<u64>() && memsize > 0).then_some(memsize)
}

#[cfg(target_os = "freebsd")]
pub fn detect_physical_memory_bytes() -> Option<u64> {
    let mut physmem: nix::libc::c_ulong = 0;
    let mut size = std::mem::size_of::<nix::libc::c_ulong>();
    let ret = unsafe {
        nix::libc::sysctlbyname(
            c"hw.physmem".as_ptr(),
            (&raw mut physmem).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if ret == 0 && size == std::mem::size_of::<nix::libc::c_ulong>() && physmem > 0 {
        Some(u64::from(physmem))
    } else {
        None
    }
}

#[cfg(target_os = "windows")]
pub fn detect_physical_memory_bytes() -> Option<u64> {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut status) }.is_ok() && status.ullTotalPhys > 0 {
        Some(status.ullTotalPhys)
    } else {
        None
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "windows"
)))]
pub fn detect_physical_memory_bytes() -> Option<u64> {
    None
}

pub fn host_memory_tier() -> MemoryTier {
    static HOST_MEMORY_TIER: OnceLock<MemoryTier> = OnceLock::new();
    *HOST_MEMORY_TIER.get_or_init(|| {
        let total_bytes = detect_physical_memory_bytes();
        let is_32bit_or_wasm = cfg!(any(target_arch = "wasm32", target_pointer_width = "32"));
        let tier = classify_memory_tier(total_bytes, is_32bit_or_wasm);
        tracing::info!(
            target: "easytier::memory_tier",
            ?tier,
            total_ram_bytes = ?total_bytes,
            is_32bit_or_wasm,
            "detected host memory tier"
        );
        tier
    })
}

pub const fn tls_max_pending_write_bytes(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact | MemoryTier::Standard => 64 * 1024,
    }
}

pub const fn quic_conn_receive_window(tier: MemoryTier) -> u32 {
    match tier {
        MemoryTier::Compact => 8 * 1024 * 1024,
        MemoryTier::Standard => 16 * 1024 * 1024,
    }
}

pub const fn quic_stream_receive_window(tier: MemoryTier) -> u32 {
    match tier {
        MemoryTier::Compact => 4 * 1024 * 1024,
        MemoryTier::Standard => 8 * 1024 * 1024,
    }
}

/// Returns `(min_win, lowat, max_win)` for vanilla `quic://` dynamic `set_send_window`.
pub const fn quic_send_window_bounds(tier: MemoryTier) -> (u64, u64, u64) {
    match tier {
        MemoryTier::Compact => (256 * 1024, 32 * 1024, 8 * 1024 * 1024),
        MemoryTier::Standard => (256 * 1024, 64 * 1024, 16 * 1024 * 1024),
    }
}

/// Returns `(max_pooled_bufs, max_pooled_batches)` for `quic/session_socket.rs`.
pub const fn quic_session_pool_limits(tier: MemoryTier) -> (usize, usize) {
    match tier {
        MemoryTier::Compact => (64, 32),
        MemoryTier::Standard => (256, 128),
    }
}

/// Returns bounded RX/TX ring capacity for `quic/session_socket.rs`.
pub const fn quic_session_queue_capacity(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 128,
        MemoryTier::Standard => 256,
    }
}

pub const fn quic_hy2_conn_receive_window(tier: MemoryTier) -> u32 {
    match tier {
        MemoryTier::Compact => 8 * 1024 * 1024,
        MemoryTier::Standard => 16 * 1024 * 1024,
    }
}

pub const fn quic_hy2_stream_receive_window(tier: MemoryTier) -> u32 {
    match tier {
        MemoryTier::Compact => 4 * 1024 * 1024,
        MemoryTier::Standard => 8 * 1024 * 1024,
    }
}

pub const fn quic_hy2_datagram_recv_buffer(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 2 * 1024 * 1024,
        MemoryTier::Standard => 4 * 1024 * 1024,
    }
}

pub const fn quic_hy2_datagram_send_buffer(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 256 * 1024,
        MemoryTier::Standard => 512 * 1024,
    }
}

/// Returns `(min_win, lowat, max_win)` for `quic-hy2://` dynamic `set_send_window`.
pub const fn quic_hy2_send_window_bounds(tier: MemoryTier) -> (u64, u64, u64) {
    match tier {
        MemoryTier::Compact => (256 * 1024, 32 * 1024, 8 * 1024 * 1024),
        MemoryTier::Standard => (512 * 1024, 64 * 1024, 16 * 1024 * 1024),
    }
}

pub const fn member_tunnel_buffer_size(tier: MemoryTier) -> usize {
    match tier {
        MemoryTier::Compact => 512,
        MemoryTier::Standard => 1024,
    }
}

#[cfg(test)]
#[path = "memory_tier_tests.rs"]
mod memory_tier_tests;
