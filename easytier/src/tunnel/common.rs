use bon::builder;
use std::{
    net::{IpAddr, SocketAddr},
    sync::atomic::{AtomicBool, Ordering},
};

use crate::common::netns::NetNS;
use easytier_core::tunnel::TunnelError;
use tokio::net::{TcpListener, TcpSocket, UdpSocket};

/// Default target kernel socket buffer size (2 MiB) for UDP/QUIC datagram sockets.
pub const DEFAULT_UDP_SOCKET_BUFFER_SIZE: usize = 2 * 1024 * 1024;
/// Minimum recommended kernel UDP socket buffer size (2 MiB) before startup/clamp warnings trigger.
pub const MIN_RECOMMENDED_UDP_SOCKET_BUFFER_SIZE: usize = 2 * 1024 * 1024;
/// Target kernel socket buffer size (8 MiB) for high-throughput `quic-hy2` UDP sockets.
pub const QUIC_HY2_UDP_SOCKET_BUFFER_SIZE: usize = 8 * 1024 * 1024;
static WARNED_RECV_BUF_CLAMP_ONCE: AtomicBool = AtomicBool::new(false);
static WARNED_SEND_BUF_CLAMP_ONCE: AtomicBool = AtomicBool::new(false);

pub(crate) fn get_interface_name_by_ip(local_ip: &IpAddr) -> Option<String> {
    if local_ip.is_unspecified() || local_ip.is_multicast() {
        return None;
    }
    #[cfg(target_os = "windows")]
    let ifaces = crate::common::network::get_interfaces_cached()?;
    // Enumerate under the caller's namespace guard on non-Windows platforms.
    #[cfg(not(target_os = "windows"))]
    let ifaces = {
        use network_interface::NetworkInterfaceConfig;
        network_interface::NetworkInterface::show().ok()?
    };
    for iface in ifaces.iter() {
        for addr in &iface.addr {
            if addr.ip() == *local_ip {
                return Some(iface.name.clone());
            }
        }
    }

    tracing::error!(?local_ip, "can not find interface name by ip");
    None
}

#[cfg(any(
    all(target_os = "linux", not(target_env = "ohos")),
    all(target_os = "macos", not(feature = "macos-ne")),
    target_os = "freebsd"
))]
fn is_virtual_or_tunnel_iface_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "lo",
        "tun",
        "tap",
        "utun",
        "wg",
        "ppp",
        "ipsec",
        "gif",
        "stf",
        "awdl",
        "llw",
        "anpi",
        "bridge",
        "docker",
        "veth",
        "br-",
        "virbr",
        "vmnet",
        "vboxnet",
        "tailscale",
        "easytier",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
fn linux_is_tun_device(name: &str) -> bool {
    std::path::Path::new(&format!("/sys/class/net/{name}/tun_flags")).exists()
}

#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
fn parse_linux_default_route_iface(
    content: &str,
    mut is_tun: impl FnMut(&str) -> bool,
) -> Option<String> {
    let mut best: Option<(u32, String)> = None;
    for line in content.lines().skip(1) {
        let mut fields = line.split_whitespace();
        let Some(iface) = fields.next() else {
            continue;
        };
        let Some(dest) = fields.next() else {
            continue;
        };
        let _gateway = fields.next();
        let Some(flags_hex) = fields.next() else {
            continue;
        };
        let Ok(flags) = u32::from_str_radix(flags_hex, 16) else {
            continue;
        };
        let _refcnt = fields.next();
        let _use = fields.next();
        let metric = fields
            .next()
            .and_then(|m| m.parse::<u32>().ok())
            .unwrap_or(u32::MAX);
        let mask = fields.next().unwrap_or("");
        // Match main default route (0.0.0.0/0, RTF_UP) on a physical non-TUN NIC;
        // split-tunnel VPNs use 0.0.0.0/1 (mask 00000080) or policy tables.
        if dest == "00000000"
            && mask == "00000000"
            && (flags & 0x1) != 0
            && !is_virtual_or_tunnel_iface_name(iface)
            && !is_tun(iface)
        {
            let replace = best
                .as_ref()
                .is_none_or(|(best_metric, _)| metric < *best_metric);
            if replace {
                best = Some((metric, iface.to_owned()));
            }
        }
    }
    best.map(|(_, iface)| iface)
}

#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
fn linux_default_route_physical_iface() -> Option<String> {
    let content = std::fs::read_to_string("/proc/net/route").ok()?;
    parse_linux_default_route_iface(&content, linux_is_tun_device)
}

fn resolve_egress_physical_interface(remote_addr: SocketAddr) -> Option<String> {
    let sock = socket2::Socket::new(
        socket2::Domain::for_address(remote_addr),
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .ok()?;
    sock.connect(&socket2::SockAddr::from(remote_addr)).ok()?;
    let local_ip = sock.local_addr().ok()?.as_socket()?.ip();
    let iface = get_interface_name_by_ip(&local_ip)?;
    #[cfg(any(
        all(target_os = "linux", not(target_env = "ohos")),
        all(target_os = "macos", not(feature = "macos-ne")),
        target_os = "freebsd"
    ))]
    if is_virtual_or_tunnel_iface_name(&iface) {
        return None;
    }
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    if linux_is_tun_device(&iface) {
        return None;
    }
    Some(iface)
}

/// Resolves the active physical underlay interface for `0.0.0.0` / `[::]` outbound sockets
/// so underlay packets bypass default-route VPN/TUN self-capture loops.
pub(crate) fn get_default_physical_interface(is_ipv6: bool) -> Option<String> {
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    if !is_ipv6 && let Some(iface) = linux_default_route_physical_iface() {
        return Some(iface);
    }

    #[cfg(any(
        all(target_os = "linux", not(target_env = "ohos")),
        all(target_os = "macos", not(feature = "macos-ne")),
        target_os = "freebsd"
    ))]
    {
        use nix::net::if_::InterfaceFlags;

        let Ok(addrs) = nix::ifaddrs::getifaddrs() else {
            return None;
        };
        let mut fallback: Option<String> = None;
        for ifaddr in addrs {
            let name = &ifaddr.interface_name;
            if is_virtual_or_tunnel_iface_name(name) {
                continue;
            }
            #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
            if linux_is_tun_device(name) {
                continue;
            }
            let flags = ifaddr.flags;
            if flags.contains(InterfaceFlags::IFF_LOOPBACK)
                || flags.contains(InterfaceFlags::IFF_POINTOPOINT)
                || !flags.contains(InterfaceFlags::IFF_UP)
            {
                continue;
            }
            #[cfg(target_os = "linux")]
            if !flags.contains(InterfaceFlags::IFF_LOWER_UP) {
                continue;
            }
            let Some(storage) = ifaddr.address else {
                continue;
            };
            let has_routable_ip = if !is_ipv6 {
                storage.as_sockaddr_in().is_some_and(|sin| {
                    let ip = sin.ip();
                    !ip.is_loopback()
                        && !ip.is_unspecified()
                        && !ip.is_multicast()
                        && !ip.is_link_local()
                })
            } else {
                storage.as_sockaddr_in6().is_some_and(|sin6| {
                    let ip = sin6.ip();
                    !ip.is_loopback()
                        && !ip.is_unspecified()
                        && !ip.is_multicast()
                        && !ip.is_unicast_link_local()
                })
            };
            if !has_routable_ip {
                continue;
            }
            #[cfg(target_os = "macos")]
            if name == "en0" {
                return Some(name.clone());
            }
            if fallback.is_none() {
                fallback = Some(name.clone());
            }
        }
        fallback
    }

    #[cfg(not(any(
        all(target_os = "linux", not(target_env = "ohos")),
        all(target_os = "macos", not(feature = "macos-ne")),
        target_os = "freebsd"
    )))]
    {
        let _ = is_ipv6;
        None
    }
}

#[inline]
fn is_buffer_clamped_severely(requested: usize, actual: usize) -> bool {
    actual < requested.min(MIN_RECOMMENDED_UDP_SOCKET_BUFFER_SIZE) / 2
}

#[inline]
fn claim_socket_buf_clamp_warn_once(
    sys_tuning_already_warned: bool,
    warned_once: &AtomicBool,
) -> bool {
    !sys_tuning_already_warned && !warned_once.swap(true, Ordering::Relaxed)
}

#[inline]
fn should_emit_clamp_warn(warned_once: &AtomicBool) -> bool {
    claim_socket_buf_clamp_warn_once(
        crate::tunnel::sys_tuning::has_warned_udp_buffer_ceiling(),
        warned_once,
    )
}

/// Attempts `requested` first and then walks `FALLBACK_SIZES` down to `256 KiB`.
///
/// This handles OSes where `setsockopt` fails with an error (such as `ENOBUFS`/`EINVAL` on
/// macOS/BSD) when the request exceeds kernel limits. On Linux, `setsockopt` typically returns
/// `Ok(())` and silently clamps to `net.core.{r,w}mem_max`, which the caller verifies right
/// afterward via `recv_buffer_size()` / `send_buffer_size()`.
fn apply_socket_buffer_with_fallback(
    requested: usize,
    mut try_set: impl FnMut(usize) -> std::io::Result<()>,
) -> Option<usize> {
    const FALLBACK_SIZES: [usize; 5] = [
        4 * 1024 * 1024,
        2 * 1024 * 1024,
        1024 * 1024,
        512 * 1024,
        256 * 1024,
    ];

    if try_set(requested).is_ok() {
        return Some(requested);
    }
    FALLBACK_SIZES
        .iter()
        .copied()
        .filter(|&s| s < requested)
        .find(|&fallback| try_set(fallback).is_ok())
}

fn try_set_socket_buffer_sizes(
    socket: &socket2::Socket,
    recv_buffer_size: Option<usize>,
    send_buffer_size: Option<usize>,
) {
    if let Some(requested) = recv_buffer_size.filter(|&size| size > 0) {
        let _ =
            apply_socket_buffer_with_fallback(requested, |size| socket.set_recv_buffer_size(size));
        if let Ok(actual) = socket.recv_buffer_size()
            && actual < requested
        {
            if is_buffer_clamped_severely(requested, actual)
                && should_emit_clamp_warn(&WARNED_RECV_BUF_CLAMP_ONCE)
            {
                tracing::warn!(
                    target: "easytier::sys_tuning",
                    requested,
                    actual,
                    "OS kernel clamped SO_RCVBUF below half of recommended minimum; recommend raising net.core.rmem_max / kern.ipc.maxsockbuf"
                );
            } else {
                tracing::debug!(
                    requested,
                    actual,
                    "OS capped socket recv_buffer_size below requested target"
                );
            }
        }
    }

    if let Some(requested) = send_buffer_size.filter(|&size| size > 0) {
        let _ =
            apply_socket_buffer_with_fallback(requested, |size| socket.set_send_buffer_size(size));
        if let Ok(actual) = socket.send_buffer_size()
            && actual < requested
        {
            if is_buffer_clamped_severely(requested, actual)
                && should_emit_clamp_warn(&WARNED_SEND_BUF_CLAMP_ONCE)
            {
                tracing::warn!(
                    target: "easytier::sys_tuning",
                    requested,
                    actual,
                    "OS kernel clamped SO_SNDBUF below half of recommended minimum; recommend raising net.core.wmem_max / kern.ipc.maxsockbuf"
                );
            } else {
                tracing::debug!(
                    requested,
                    actual,
                    "OS capped socket send_buffer_size below requested target"
                );
            }
        }
    }
}

// region bind

pub trait Bindable: Sized {
    const TYPE: socket2::Type;
    const PROTOCOL: Option<socket2::Protocol>;

    fn finalize(socket: socket2::Socket) -> Result<Self, TunnelError>;
}

impl Bindable for TcpSocket {
    const TYPE: socket2::Type = socket2::Type::STREAM;
    const PROTOCOL: Option<socket2::Protocol> = Some(socket2::Protocol::TCP);

    fn finalize(socket: socket2::Socket) -> Result<Self, TunnelError> {
        let socket = TcpSocket::from_std_stream(socket.into());

        if let Err(error) = socket.set_nodelay(true) {
            tracing::warn!(?error, "set_nodelay failed for tcp socket");
        }

        Ok(socket)
    }
}

impl Bindable for TcpListener {
    const TYPE: socket2::Type = socket2::Type::STREAM;
    const PROTOCOL: Option<socket2::Protocol> = Some(socket2::Protocol::TCP);

    fn finalize(socket: socket2::Socket) -> Result<Self, TunnelError> {
        Ok(TcpSocket::finalize(socket)?.listen(1024)?)
    }
}

impl Bindable for UdpSocket {
    const TYPE: socket2::Type = socket2::Type::DGRAM;
    const PROTOCOL: Option<socket2::Protocol> = Some(socket2::Protocol::UDP);

    fn finalize(socket: socket2::Socket) -> Result<Self, TunnelError> {
        Ok(UdpSocket::from_std(socket.into())?)
    }
}

#[allow(clippy::too_many_arguments)]
fn setup_socket2_ext(
    socket2_socket: &socket2::Socket,
    bind_addr: &SocketAddr,
    #[allow(unused_variables)] bind_dev: Option<String>,
    #[allow(unused_variables)] bind_dev_strict: bool,
    only_v6: bool,
    reuse_addr: bool,
    reuse_port: bool,
    recv_buffer_size: Option<usize>,
    send_buffer_size: Option<usize>,
) -> Result<(), TunnelError> {
    let is_udp = matches!(socket2_socket.r#type()?, socket2::Type::DGRAM);

    #[cfg(target_os = "windows")]
    {
        crate::arch::windows::setup_socket_for_win(
            socket2_socket,
            bind_addr,
            bind_dev.clone(),
            is_udp,
        )?;
    }

    if bind_addr.is_ipv6() {
        socket2_socket.set_only_v6(only_v6)?;
    }

    let recv_buf = recv_buffer_size.or_else(|| is_udp.then_some(DEFAULT_UDP_SOCKET_BUFFER_SIZE));
    let send_buf = send_buffer_size.or_else(|| is_udp.then_some(DEFAULT_UDP_SOCKET_BUFFER_SIZE));
    try_set_socket_buffer_sizes(socket2_socket, recv_buf, send_buf);

    socket2_socket.set_nonblocking(true)?;
    socket2_socket.set_reuse_address(reuse_addr)?;
    #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
    if reuse_port {
        socket2_socket.set_reuse_port(true)?;
    }
    #[cfg(not(all(unix, not(target_os = "solaris"), not(target_os = "illumos"))))]
    {
        let _ = reuse_port;
    }

    socket2_socket.bind(&socket2::SockAddr::from(*bind_addr))?;

    // linux/mac does not use interface of bind_addr to send packet, so we need to bind device
    // even when bind_addr.ip().is_unspecified() (0.0.0.0 / [::]) to avoid TUN self-capture loops.
    #[cfg(any(target_os = "ios", target_os = "macos"))]
    if let Some(dev_name) = bind_dev {
        // use IP_BOUND_IF / IPV6_BOUND_IF to bind device
        let c_dev_name = std::ffi::CString::new(dev_name.clone()).map_err(|err| {
            TunnelError::InvalidAddr(format!("invalid interface name {dev_name}: {err}"))
        })?;
        let dev_idx = unsafe { nix::libc::if_nametoindex(c_dev_name.as_ptr()) };
        if let Some(dev_idx) = std::num::NonZeroU32::new(dev_idx) {
            tracing::debug!(?dev_idx, ?dev_name, ?bind_addr, "bind device");
            let res = if bind_addr.is_ipv4() {
                socket2_socket.bind_device_by_index_v4(Some(dev_idx))
            } else {
                socket2_socket.bind_device_by_index_v6(Some(dev_idx))
            };
            if let Err(err) = res {
                if bind_dev_strict {
                    return Err(err.into());
                }
                tracing::debug!(?err, ?dev_name, "auto bind_device_by_index skipped");
            }
        } else if bind_dev_strict {
            return Err(TunnelError::InvalidAddr(format!(
                "network interface not found: {dev_name}"
            )));
        }
    }

    #[cfg(any(
        target_os = "android",
        target_os = "fuchsia",
        target_os = "linux",
        target_env = "ohos"
    ))]
    if let Some(dev_name) = bind_dev {
        tracing::trace!(dev_name = ?dev_name, ?bind_addr, "bind device");
        if let Err(err) = socket2_socket.bind_device(Some(dev_name.as_bytes())) {
            if bind_dev_strict {
                return Err(err.into());
            }
            tracing::debug!(?err, ?dev_name, "auto SO_BINDTODEVICE skipped");
        }
    }

    Ok(())
}

/// Apply Linux SO_MARK (a.k.a. fwmark) to a `socket2::Socket`. `None` leaves
/// SO_MARK untouched (kernel default 0); `Some(mark)` applies that exact value
/// — including `Some(0)`, which is a legitimate mark. On non-Linux platforms
/// this is unconditionally a no-op.
///
/// Exposed so transports that bypass [`bind`] (currently the WebSocket
/// default-bind path and FakeTCP) can apply the same mark.
pub fn apply_socket_mark(
    socket: &socket2::Socket,
    socket_mark: Option<u32>,
) -> Result<(), TunnelError> {
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    if let Some(mark) = socket_mark {
        tracing::trace!(socket_mark = mark, "set SO_MARK on socket");
        socket.set_mark(mark)?;
    }
    #[cfg(not(any(target_os = "android", target_os = "fuchsia", target_os = "linux")))]
    {
        let _ = (socket, socket_mark);
    }
    Ok(())
}

#[derive(Debug, Default, Clone)]
pub enum BindDev {
    #[default]
    Auto,
    Disabled,
    Custom(String),
}

impl From<String> for BindDev {
    fn from(value: String) -> Self {
        if value.is_empty() {
            Self::Disabled
        } else {
            Self::Custom(value)
        }
    }
}

impl From<&str> for BindDev {
    fn from(value: &str) -> Self {
        value.to_string().into()
    }
}

/// Binds a socket to a specific address and optionally a network interface.
///
/// This function creates a new socket, applies specific configurations (such as
/// binding to a device or setting IPv6-only flags), and finalizes it into the
/// requested [`Bindable`] type.
/// Protection is acknowledged before bind/listen; namespace guards never cross
/// an await. Failures drop the unbound socket instead of allowing early I/O.
///
/// # Arguments
///
/// * `addr` - The `SocketAddr` to bind the socket to.
/// * `dev` - The name of the network interface to bind to:
///   * **(default) `BindDev::Auto`**: Enables **auto-discovery**. The function will attempt to automatically
///     resolve the interface name associated with the provided `addr.ip()`.
///   * **empty string or `BindDev::Disabled`**: **Disables** auto-discovery and
///     explicitly chooses **not** to bind to any specific device. The routing will be
///     left entirely to the OS.
///   * **non-empty string or `BindDev::Custom(..)`**: Skips auto-discovery and explicitly binds to
///     the specified interface.
/// * `net_ns` - An optional network namespace to switch into before creating the socket.
/// * `only_v6` - If `true`, sets the `IPV6_V6ONLY` flag on the socket.
///
/// # Errors
///
/// Returns a [`TunnelError`] if socket creation, configuration, or finalization fails.
#[builder]
pub async fn bind<B: Bindable>(
    addr: SocketAddr,
    #[builder(default, into)] dev: BindDev,
    /// Optional peer address for outbound unspecified (`0.0.0.0:0` / `[::]:0`) binds:
    /// when `dev` is `BindDev::Auto` and `remote_addr` is non-loopback, resolves the
    /// default physical underlay interface so packets never loop into EasyTier's own TUN.
    remote_addr: Option<SocketAddr>,
    net_ns: Option<NetNS>,
    #[builder(default)] only_v6: bool,
    #[builder(default = !cfg!(target_os = "windows"))] reuse_addr: bool,
    #[builder(default)] reuse_port: bool,
    /// Linux SO_MARK (fwmark) to apply to the socket. `None` leaves SO_MARK
    /// untouched; `Some(mark)` applies that exact value, including `Some(0)`.
    socket_mark: Option<u32>,
    #[builder(default)] need_protect: bool,
    recv_buffer_size: Option<usize>,
    send_buffer_size: Option<usize>,
) -> Result<B, TunnelError> {
    let (socket, dev, bind_dev_strict) = {
        let _g = net_ns.as_ref().map(|n| n.guard());
        let (dev, bind_dev_strict) = match dev {
            BindDev::Auto => {
                if !addr.ip().is_unspecified() {
                    (get_interface_name_by_ip(&addr.ip()), true)
                } else if let Some(remote) = remote_addr.filter(|r| {
                    !r.ip().is_loopback() && !r.ip().is_unspecified() && !r.ip().is_multicast()
                }) {
                    let iface = resolve_egress_physical_interface(remote)
                        .or_else(|| get_default_physical_interface(addr.is_ipv6()));
                    (iface, false)
                } else {
                    (None, false)
                }
            }
            BindDev::Disabled => (None, false),
            BindDev::Custom(s) => (Some(s), true),
        };
        let socket =
            socket2::Socket::new(socket2::Domain::for_address(addr), B::TYPE, B::PROTOCOL)?;
        // A platform protector may set its own routing mark. Never overwrite
        // that mark with caller options after its acknowledgement.
        apply_socket_mark(&socket, socket_mark)?;
        (socket, dev, bind_dev_strict)
    };
    crate::socket_protector::protect_native_socket(&socket, need_protect).await?;
    // Restore the requested namespace for synchronous bind/device lookup only.
    let _g = net_ns.as_ref().map(|n| n.guard());
    setup_socket2_ext(
        &socket,
        &addr,
        dev,
        bind_dev_strict,
        only_v6,
        reuse_addr,
        reuse_port,
        recv_buffer_size,
        send_buffer_size,
    )?;
    B::finalize(socket)
}

// endregion

#[cfg(test)]
pub(crate) mod tests {
    use atomic_shim::AtomicU64;
    #[cfg(target_os = "windows")]
    use std::time::Duration;
    use std::{sync::Arc, time::Instant};

    use anyhow::Context as _;
    use futures::{Future, SinkExt, StreamExt};
    use tokio::net::{TcpListener, TcpSocket, UdpSocket};
    use tokio_util::bytes::{BufMut, Bytes, BytesMut};
    use tokio_util::task::AbortOnDropHandle;

    use easytier_core::{
        connectivity::protocol::raw::TunnelDialer,
        packet::ZCPacket,
        socket::SocketListener,
        tunnel::{Tunnel, TunnelError},
    };

    use crate::common::netns::NetNS;

    #[cfg(target_os = "windows")]
    #[test]
    fn interface_snapshot_lookup_smoke_test() {
        // The process-global cache may expire between reads. Identity checks
        // belong to the isolated helper tests in common::network instead.
        for _ in 0..2 {
            let ifaces = crate::common::network::get_interfaces_cached()
                .expect("interface lookup should work");
            assert!(!ifaces.is_empty());
        }
    }

    // Diagnostic probe for the issue #2735 slow candidate loop: run with
    // `cargo test -p easytier --lib probe_interface_lookup -- --ignored --nocapture`.
    // Compare only IP-to-name and name-to-index lookups, not socket binding.
    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "diagnostic probe; enumerates live Windows adapters"]
    fn probe_interface_lookup_latency_with_and_without_cache() {
        use network_interface::{NetworkInterface, NetworkInterfaceConfig};
        use std::net::IpAddr;

        type EnumerateInterfaces = fn() -> Option<Arc<Vec<NetworkInterface>>>;

        fn lookup_index(ip: IpAddr, enumerate: EnumerateInterfaces) -> Option<u32> {
            let ifaces = enumerate()?;
            let name = &ifaces
                .iter()
                .find(|iface| iface.addr.iter().any(|addr| addr.ip() == ip))?
                .name;
            let ifaces = enumerate()?;
            ifaces
                .iter()
                .find(|iface| iface.name == *name)
                .map(|iface| iface.index)
        }

        let ifaces = NetworkInterface::show().unwrap();
        let candidates: Vec<_> = ifaces
            .iter()
            .flat_map(|iface| {
                iface.addr.iter().filter_map(move |addr| {
                    matches!(addr.ip(), IpAddr::V4(_)).then(|| (iface.name.clone(), addr.ip()))
                })
            })
            .collect();
        println!("IPv4 lookup candidates ({}):", candidates.len());

        let providers: [(&str, EnumerateInterfaces); 2] = [
            ("uncached", || NetworkInterface::show().ok().map(Arc::new)),
            ("cached", crate::common::network::get_interfaces_cached),
        ];
        for (label, enumerate) in providers {
            let mut total = Duration::ZERO;
            for (name, ip) in &candidates {
                let start = Instant::now();
                let index = lookup_index(*ip, enumerate);
                let elapsed = start.elapsed();
                total += elapsed;
                println!("  [{label}] {ip:>16} ({name}): lookup {elapsed:?}, index={index:?}");
            }
            println!(
                "{label} lookup total: {total:?} ({} candidates)",
                candidates.len()
            );
        }
    }

    #[tokio::test]
    async fn bind_rejects_occupied_ports() {
        for ip in ["127.0.0.1", "::1"] {
            let ip: std::net::IpAddr = ip.parse().unwrap();
            let occupied_udp = std::net::UdpSocket::bind((ip, 0)).unwrap();
            let occupied_tcp = std::net::TcpListener::bind((ip, 0)).unwrap();
            let udp_addr = occupied_udp.local_addr().unwrap();
            let tcp_addr = occupied_tcp.local_addr().unwrap();

            for error in [
                super::bind::<UdpSocket>()
                    .addr(udp_addr)
                    .call()
                    .await
                    .unwrap_err(),
                super::bind::<TcpSocket>()
                    .addr(tcp_addr)
                    .call()
                    .await
                    .unwrap_err(),
                super::bind::<TcpListener>()
                    .addr(tcp_addr)
                    .call()
                    .await
                    .unwrap_err(),
            ] {
                assert!(matches!(
                    error,
                    TunnelError::IOError(error) if error.kind() == std::io::ErrorKind::AddrInUse
                ));
            }
        }
    }

    #[tokio::test]
    async fn bind_rejects_nonlocal_ipv6_address() {
        let addr = "[2001:db8::ffff]:0".parse().unwrap();
        for error in [
            super::bind::<UdpSocket>()
                .addr(addr)
                .dev(super::BindDev::Disabled)
                .call()
                .await
                .unwrap_err(),
            super::bind::<TcpSocket>()
                .addr(addr)
                .dev(super::BindDev::Disabled)
                .call()
                .await
                .unwrap_err(),
            super::bind::<TcpListener>()
                .addr(addr)
                .dev(super::BindDev::Disabled)
                .call()
                .await
                .unwrap_err(),
        ] {
            assert!(matches!(
                error,
                TunnelError::IOError(error) if error.kind() == std::io::ErrorKind::AddrNotAvailable
            ));
        }
    }

    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    #[test]
    fn apply_socket_mark_none_is_noop_and_does_not_error() {
        // The contract for `None` is "no syscall is made and no error is
        // returned" — must not require CAP_NET_ADMIN to call.
        let socket = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .unwrap();
        super::apply_socket_mark(&socket, None).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires CAP_NET_ADMIN; run as root or with sudo -E cargo test"]
    fn apply_socket_mark_sets_so_mark_when_capable() {
        use nix::libc;
        use std::os::fd::AsRawFd;

        fn read_so_mark(s: &socket2::Socket) -> u32 {
            let mut value: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let r = unsafe {
                libc::getsockopt(
                    s.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_MARK,
                    &mut value as *mut _ as *mut libc::c_void,
                    &mut len,
                )
            };
            assert_eq!(r, 0, "getsockopt(SO_MARK) failed");
            value as u32
        }

        let socket = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .unwrap();
        super::apply_socket_mark(&socket, Some(0x1234))
            .expect("set_mark failed; need CAP_NET_ADMIN");
        assert_eq!(read_so_mark(&socket), 0x1234);

        // Some(0) is a legitimate value: it must reach setsockopt and clear
        // the mark, distinct from None which makes no syscall.
        super::apply_socket_mark(&socket, Some(0)).expect("set_mark(0) failed");
        assert_eq!(read_so_mark(&socket), 0);
    }

    #[cfg(any(
        target_os = "android",
        target_os = "fuchsia",
        target_os = "ios",
        target_os = "linux",
        target_os = "macos",
        target_env = "ohos"
    ))]
    #[tokio::test]
    async fn bind_custom_device_is_applied_for_unspecified_addr() {
        use std::net::SocketAddr;
        use tokio::net::UdpSocket;

        let addr: SocketAddr = "0.0.0.0:0".parse().unwrap();
        let _err = super::bind::<UdpSocket>()
            .addr(addr)
            .dev("et/invalid-device-name")
            .call()
            .await
            .expect_err("custom device must not be skipped for unspecified bind addr");
    }

    #[tokio::test]
    async fn udp_bind_requests_large_buffers_without_failing_on_os_clamp() {
        for target in [
            super::DEFAULT_UDP_SOCKET_BUFFER_SIZE,
            super::QUIC_HY2_UDP_SOCKET_BUFFER_SIZE,
        ] {
            let sock = super::bind::<UdpSocket>()
                .addr("127.0.0.1:0".parse().unwrap())
                .dev(super::BindDev::Disabled)
                .recv_buffer_size(target)
                .send_buffer_size(target)
                .call()
                .await
                .expect("UDP bind must succeed even if kernel clamps buffer");
            let sock_ref = socket2::SockRef::from(&sock);
            assert!(sock_ref.recv_buffer_size().unwrap() > 0);
            assert!(sock_ref.send_buffer_size().unwrap() > 0);
        }
    }

    #[test]
    fn sys_tuning_and_clamp_warn_once_suppresses_repeat_and_duplicate_clamp_warns() {
        let flag = std::sync::atomic::AtomicBool::new(false);
        assert!(
            !super::claim_socket_buf_clamp_warn_once(true, &flag),
            "clamp warn must be suppressed when startup sys_tuning already warned"
        );
        assert!(
            !flag.load(std::sync::atomic::Ordering::Relaxed),
            "suppressed clamp warn must not mutate the per-direction flag"
        );
        assert!(
            super::claim_socket_buf_clamp_warn_once(false, &flag),
            "first clamp warn without prior startup warning must emit once"
        );
        for _ in 0..9 {
            assert!(
                !super::claim_socket_buf_clamp_warn_once(false, &flag),
                "subsequent socket binds must never repeat clamp warnings"
            );
        }
    }

    pub async fn _tunnel_echo_server(tunnel: Box<dyn Tunnel>, once: bool) {
        let (mut recv, mut send) = tunnel.split();

        if !once {
            while let Some(item) = recv.next().await {
                let Ok(msg) = item else {
                    break;
                };
                tracing::debug!(?msg, "recv a msg, try echo back");
                if send.send(msg).await.is_err() {
                    break;
                }
            }
        } else {
            let Some(ret) = recv.next().await else {
                panic!("recv error");
            };

            if ret.is_err() {
                tracing::debug!(?ret, "recv error");
                return;
            }

            let res = ret.unwrap();
            tracing::debug!(?res, "recv a msg, try echo back");
            send.send(res).await.unwrap();
        }
        let _ = send.flush().await;
        let _ = send.close().await;

        tracing::warn!("echo server exit...");
    }

    #[tokio::test]
    async fn echo_server_stops_on_read_error() {
        use easytier_core::tunnel::{TunnelError, wrapper::TunnelWrapper};

        let mut failed = false;
        let reader = futures::stream::poll_fn(move |_| {
            assert!(!failed, "a terminal read error must not be polled again");
            failed = true;
            std::task::Poll::Ready(Some(Err::<ZCPacket, _>(TunnelError::IOError(
                std::io::ErrorKind::NotConnected.into(),
            ))))
        });
        let writer = futures::sink::drain().sink_map_err(|err| -> TunnelError { match err {} });

        _tunnel_echo_server(Box::new(TunnelWrapper::new(reader, writer, None)), false).await;
    }

    async fn _tunnel_pingpong_netns<L, C>(
        mut listener: L,
        connector: C,
        l_netns: NetNS,
        c_netns: NetNS,
        buf: Vec<u8>,
        timeout: std::time::Duration,
    ) -> anyhow::Result<()>
    where
        L: SocketListener<Accepted = Box<dyn Tunnel>> + Sync + 'static,
        C: TunnelDialer,
    {
        tokio::time::timeout(timeout, l_netns.run_async(|| listener.listen()))
            .await
            .context("listener setup timed out")?
            .context("listener setup failed")?;

        let lis = AbortOnDropHandle::new(tokio::spawn(async move {
            let ret = listener.accept().await.unwrap();
            println!("accept: {:?}", ret.info());
            assert_eq!(
                url::Url::from(ret.info().unwrap().local_addr.unwrap()),
                listener.local_url()
            );
            _tunnel_echo_server(ret, false).await
        }));

        let tunnel = tokio::time::timeout(timeout, c_netns.run_async(|| connector.connect()))
            .await
            .context("connect timed out")?
            .context("connect failed")?;
        println!("connect: {:?}", tunnel.info());

        if connector.remote_url().scheme() == "faketcp" {
            // listener need some time to start capturing packet
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        assert_eq!(
            url::Url::from(tunnel.info().unwrap().remote_addr.unwrap()),
            connector.remote_url(),
        );

        let (mut recv, mut send) = tunnel.split();

        tokio::time::timeout(
            timeout,
            send.send(ZCPacket::new_with_payload(buf.as_slice())),
        )
        .await
        .context("send timed out")?
        .context("send failed")?;

        let ret = tokio::time::timeout(tokio::time::Duration::from_secs(1), recv.next())
            .await
            .context("echo timed out")?
            .context("tunnel closed before echo")?
            .context("echo read failed")?;
        println!("echo back: {:?}", ret);
        assert_eq!(ret.payload(), Bytes::from(buf));

        tokio::time::timeout(std::time::Duration::from_secs(1), send.close())
            .await
            .context("client close timed out")?
            .context("client close failed")?;

        if ["udp", "wg"].contains(&connector.remote_url().scheme()) {
            lis.abort();
            let _ = lis.await;
        } else {
            // lis should finish in 1 second
            let ret = tokio::time::timeout(tokio::time::Duration::from_secs(1), lis).await;
            ret.context("echo server shutdown timed out")?
                .context("echo server task failed")?;
        }
        Ok(())
    }

    pub(crate) async fn _tunnel_pingpong_netns_with_timeout<L, C>(
        listener: L,
        connector: C,
        l_netns: NetNS,
        c_netns: NetNS,
        buf: Vec<u8>,
        timeout: std::time::Duration,
    ) -> Result<(), anyhow::Error>
    where
        L: SocketListener<Accepted = Box<dyn Tunnel>> + Sync + 'static,
        C: TunnelDialer,
    {
        // Each phase has its own deadline; connection setup must not consume
        // the echo or shutdown budget. Dropping the caller cancels both tasks.
        let handle = AbortOnDropHandle::new(tokio::spawn(async move {
            _tunnel_pingpong_netns(listener, connector, l_netns, c_netns, buf, timeout).await
        }));

        match handle.await {
            Ok(result) => {
                result.inspect_err(|error| eprintln!("tunnel pingpong failed: {error:#}"))
            }
            Err(join_err) => {
                if join_err.is_panic() {
                    let payload = join_err.into_panic();
                    let msg = match payload.downcast::<String>() {
                        Ok(s) => *s,
                        Err(payload) => match payload.downcast::<&str>() {
                            Ok(s) => (*s).to_string(),
                            Err(_) => "non-string panic payload".to_string(),
                        },
                    };
                    Err(anyhow::anyhow!("task panicked: {}", msg))
                } else {
                    Err(anyhow::anyhow!("task cancelled"))
                }
            }
        }
    }

    pub(crate) async fn _tunnel_bench_netns<L, C>(
        mut listener: L,
        connector: C,
        netns_l: NetNS,
        netns_c: NetNS,
        meter: Option<&(dyn Fn() -> u64 + Sync)>,
    ) -> (usize, Option<(u64, std::time::Duration)>)
    where
        L: SocketListener<Accepted = Box<dyn Tunnel>> + Sync + 'static,
        C: TunnelDialer,
    {
        {
            let _g = netns_l.guard();
            listener.listen().await.unwrap();
        }

        let bps = Arc::new(AtomicU64::new(0));
        let bps_clone = bps.clone();

        let lis = tokio::spawn(async move {
            let ret = listener.accept().await.unwrap();
            // _tunnel_echo_server(ret, false).await
            let (mut r, _s) = ret.split();
            let now = Instant::now();
            let mut count = 0;
            let warmup = std::time::Duration::from_secs(1);
            while let Some(Ok(p)) = r.next().await {
                let elapsed = now.elapsed();
                if elapsed < warmup {
                    continue;
                }
                count += p.payload_len();
                let elapsed = (elapsed - warmup).as_secs();
                if elapsed >= 1 {
                    bps_clone.store(count as u64 / elapsed, std::sync::atomic::Ordering::Relaxed);
                }
            }
        });

        let tunnel = {
            let _g = netns_c.guard();
            connector.connect().await.unwrap()
        };

        let (_recv, mut send) = tunnel.split();

        // prepare a 4k buffer with random data
        let mut send_buf = BytesMut::new();
        for _ in 0..64 {
            send_buf.put_i128(rand::random::<i128>());
        }

        let now = Instant::now();
        let mut meter_base = None;
        while now.elapsed().as_secs() < 10 {
            // Skip the initial burst so the metered window reflects the
            // sustained rate the limiter enforces.
            if meter_base.is_none() && now.elapsed() >= std::time::Duration::from_secs(1) {
                meter_base = meter.map(|meter| (meter(), now.elapsed()));
            }
            // send.feed(item)
            let item = ZCPacket::new_with_payload(send_buf.as_ref());
            send.feed(item).await.unwrap();
        }
        let metered = match (meter_base, meter) {
            (Some((metered, started)), Some(meter)) => {
                Some((meter().saturating_sub(metered), now.elapsed() - started))
            }
            _ => None,
        };

        send.close().await.unwrap();
        drop(send);
        drop(connector);
        drop(tunnel);

        tracing::warn!("wait for recv to finish...");
        let bps = bps.load(std::sync::atomic::Ordering::Acquire);
        println!("bps: {}", bps);

        lis.abort();
        (bps as usize, metered)
    }

    pub async fn wait_for_condition<F, FRet>(condition: F, timeout: std::time::Duration)
    where
        F: FnMut() -> FRet + Send,
        FRet: Future<Output = bool>,
    {
        wait_for_condition_named(condition, timeout, "condition").await
    }

    /// Like [`wait_for_condition`], but the panic names the gate that timed out.
    pub async fn wait_for_condition_named<F, FRet>(
        mut condition: F,
        timeout: std::time::Duration,
        what: &str,
    ) where
        F: FnMut() -> FRet + Send,
        FRet: Future<Output = bool>,
    {
        let now = std::time::Instant::now();
        while now.elapsed() < timeout {
            if condition().await {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(condition().await, "Timeout waiting for {what}")
    }

    #[test]
    fn socket_buffer_constants_and_step_down_fallback_behave_as_expected() {
        assert_eq!(super::DEFAULT_UDP_SOCKET_BUFFER_SIZE, 2 * 1024 * 1024);
        assert_eq!(
            super::MIN_RECOMMENDED_UDP_SOCKET_BUFFER_SIZE,
            2 * 1024 * 1024
        );
        assert_eq!(super::QUIC_HY2_UDP_SOCKET_BUFFER_SIZE, 8 * 1024 * 1024);

        let mut attempts = Vec::new();
        let granted = super::apply_socket_buffer_with_fallback(
            super::QUIC_HY2_UDP_SOCKET_BUFFER_SIZE,
            |size| {
                attempts.push(size);
                if size <= 4 * 1024 * 1024 {
                    Ok(())
                } else {
                    Err(std::io::Error::from_raw_os_error(105))
                }
            },
        );
        assert_eq!(granted, Some(4 * 1024 * 1024));
        assert_eq!(attempts, vec![8 * 1024 * 1024, 4 * 1024 * 1024]);

        let mut attempts_2m = Vec::new();
        let granted_2m = super::apply_socket_buffer_with_fallback(
            super::QUIC_HY2_UDP_SOCKET_BUFFER_SIZE,
            |size| {
                attempts_2m.push(size);
                if size <= 2 * 1024 * 1024 {
                    Ok(())
                } else {
                    Err(std::io::Error::from_raw_os_error(105))
                }
            },
        );
        assert_eq!(granted_2m, Some(2 * 1024 * 1024));
        assert_eq!(
            attempts_2m,
            vec![8 * 1024 * 1024, 4 * 1024 * 1024, 2 * 1024 * 1024]
        );

        let mut attempts_256k = Vec::new();
        let granted_256k = super::apply_socket_buffer_with_fallback(
            super::QUIC_HY2_UDP_SOCKET_BUFFER_SIZE,
            |size| {
                attempts_256k.push(size);
                if size <= 256 * 1024 {
                    Ok(())
                } else {
                    Err(std::io::Error::from_raw_os_error(105))
                }
            },
        );
        assert_eq!(granted_256k, Some(256 * 1024));
        assert_eq!(
            attempts_256k,
            vec![
                8 * 1024 * 1024,
                4 * 1024 * 1024,
                2 * 1024 * 1024,
                1024 * 1024,
                512 * 1024,
                256 * 1024,
            ]
        );
    }

    #[test]
    fn socket_buffer_severe_clamping_threshold_detects_below_half() {
        assert!(super::is_buffer_clamped_severely(2 * 1024 * 1024, 425_984));
        assert!(super::is_buffer_clamped_severely(2 * 1024 * 1024, 212_992));
        assert!(super::is_buffer_clamped_severely(
            2 * 1024 * 1024,
            1024 * 1024 - 1
        ));
        assert!(!super::is_buffer_clamped_severely(
            2 * 1024 * 1024,
            1024 * 1024
        ));
        assert!(!super::is_buffer_clamped_severely(
            2 * 1024 * 1024,
            2 * 1024 * 1024
        ));

        // 8 MiB quic-hy2 target clamped to 2 MiB or 4 MiB on macOS/FreeBSD/OpenWrt must NOT
        // trigger a severe-clamp warning, while 208 KiB (212,992 B) MUST flag severe.
        assert!(!super::is_buffer_clamped_severely(
            super::QUIC_HY2_UDP_SOCKET_BUFFER_SIZE,
            4 * 1024 * 1024
        ));
        assert!(!super::is_buffer_clamped_severely(
            super::QUIC_HY2_UDP_SOCKET_BUFFER_SIZE,
            2 * 1024 * 1024
        ));
        assert!(!super::is_buffer_clamped_severely(
            super::QUIC_HY2_UDP_SOCKET_BUFFER_SIZE,
            1024 * 1024
        ));
        assert!(super::is_buffer_clamped_severely(
            super::QUIC_HY2_UDP_SOCKET_BUFFER_SIZE,
            212_992
        ));
    }

    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    #[test]
    fn linux_default_route_parser_prefers_lowest_metric_and_skips_virtual_ifaces() {
        let route_table = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
tun0\t00000000\t00000000\t0001\t0\t0\t10\t00000000\t0\t0\t0
eth1\t00000000\t0100A8C0\t0003\t0\t0\t200\t00000000\t0\t0\t0
eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
";
        let picked = super::parse_linux_default_route_iface(route_table, |name| name == "tun0");
        assert_eq!(picked.as_deref(), Some("eth0"));
    }
}
