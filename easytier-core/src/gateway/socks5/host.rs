use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6},
    sync::{Arc, Mutex},
};

use bytes::{BufMut, BytesMut};
use tokio::sync::{Mutex as AsyncMutex, Notify};

use crate::{
    foundation::time::{Duration, Instant},
    host::dns::{DnsQuery, DnsResolver},
    socket::{
        IpVersion, SocketContext,
        udp::{UdpBindOptions, VirtualUdpSocket, VirtualUdpSocketFactory},
    },
};

#[cfg(test)]
use super::codec::new_udp_header;
use super::{
    codec::{AddrError, Result, SocksError, TargetAddr, parse_udp_request},
    server::{Socks5ServerRuntime, Socks5UdpAssociation},
};

const UDP_DNS_CACHE_CAPACITY: usize = 64;
const UDP_DNS_CACHE_TTL: Duration = Duration::from_secs(30);

#[async_trait::async_trait]
pub(crate) trait Socks5OverlayUdpSocket: Send + Sync {
    async fn send_to(&self, buf: &[u8], addr: SocketAddr) -> io::Result<usize>;
    async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)>;
}

#[async_trait::async_trait]
pub(crate) trait Socks5OverlayUdpRouter: Send + Sync {
    async fn has_overlay_route(&self, dst_ip: Ipv4Addr) -> bool;
    async fn bind_overlay_udp(&self) -> anyhow::Result<Arc<dyn Socks5OverlayUdpSocket>>;
}

#[derive(Default)]
struct BoundedDnsCache {
    entries: Mutex<HashMap<String, (IpAddr, Instant)>>,
}

impl BoundedDnsCache {
    fn get(&self, domain: &str) -> Option<IpAddr> {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap();
        if let Some(&(ip, expires_at)) = guard.get(domain) {
            if expires_at > now {
                return Some(ip);
            }
            guard.remove(domain);
        }
        None
    }

    fn insert(&self, domain: String, ip: IpAddr) {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap();
        guard.retain(|_, (_, expires_at)| *expires_at > now);
        if guard.len() >= UDP_DNS_CACHE_CAPACITY
            && let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, (_, expires_at))| *expires_at)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest_key);
        }
        guard.insert(domain, (ip, now + UDP_DNS_CACHE_TTL));
    }
}

/// Portable SOCKS command runtime backed exclusively by host capabilities.
pub(crate) struct HostSocks5ServerRuntime<H>
where
    H: VirtualUdpSocketFactory,
{
    host: Arc<H>,
    dns: Arc<dyn DnsResolver>,
    dns_cache: Arc<BoundedDnsCache>,
    socket_context: SocketContext,
    overlay_router: Option<Arc<dyn Socks5OverlayUdpRouter>>,
}

impl<H> HostSocks5ServerRuntime<H>
where
    H: VirtualUdpSocketFactory,
{
    pub fn new(host: Arc<H>, dns: Arc<dyn DnsResolver>, socket_context: SocketContext) -> Self {
        Self {
            host,
            dns,
            dns_cache: Arc::new(BoundedDnsCache::default()),
            socket_context,
            overlay_router: None,
        }
    }

    pub fn with_overlay_router(mut self, router: Arc<dyn Socks5OverlayUdpRouter>) -> Self {
        self.overlay_router = Some(router);
        self
    }

    async fn resolve_target(&self, target: TargetAddr) -> Result<SocketAddr> {
        match target {
            TargetAddr::Ip(address) => Ok(address),
            TargetAddr::Domain(domain, port) => {
                if let Some(cached_ip) = self.dns_cache.get(&domain) {
                    return Ok(SocketAddr::new(cached_ip, port));
                }
                tracing::debug!(%domain, "attempting SOCKS DNS resolution");
                let address = self
                    .dns
                    .resolve(DnsQuery::new(domain.clone(), self.socket_context.clone()))
                    .await
                    .map_err(|error| {
                        SocksError::Other(error.context(AddrError::DNSResolutionFailed))
                    })?
                    .into_iter()
                    // The TCP data plane only routes IPv4. Preserve its reply for IPv6-only targets.
                    .min_by_key(IpAddr::is_ipv6)
                    .ok_or_else(|| {
                        SocksError::Other(anyhow::Error::new(AddrError::Custom(format!(
                            "cannot resolve SOCKS domain {domain}"
                        ))))
                    })?;
                self.dns_cache.insert(domain, address);
                let address = SocketAddr::new(address, port);
                tracing::debug!(%address, "SOCKS domain resolved");
                Ok(address)
            }
        }
    }

    fn udp_bind_options(&self) -> UdpBindOptions {
        UdpBindOptions::socks5()
            .with_need_protect(false)
            .with_context(self.socket_context.clone().with_ip_version(IpVersion::V6))
            .with_local_addr(Some(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::UNSPECIFIED,
                0,
                0,
                0,
            ))))
    }
}

#[async_trait::async_trait]
impl<H> Socks5ServerRuntime for HostSocks5ServerRuntime<H>
where
    H: VirtualUdpSocketFactory,
{
    async fn resolve_dns(&self, target_addr: TargetAddr) -> Result<TargetAddr> {
        self.resolve_target(target_addr).await.map(TargetAddr::Ip)
    }

    async fn bind_udp_association(&self) -> Result<Box<dyn Socks5UdpAssociation>> {
        let inbound = self
            .host
            .bind_udp(self.udp_bind_options())
            .await
            .map_err(SocksError::Other)?;
        Ok(Box::new(HostSocks5UdpAssociation {
            inbound,
            host: self.host.clone(),
            dns: self.dns.clone(),
            dns_cache: self.dns_cache.clone(),
            socket_context: self.socket_context.clone(),
            overlay_router: self.overlay_router.clone(),
            overlay_outbound: AsyncMutex::new(None),
            overlay_bound: Notify::new(),
            client: Mutex::new(None),
        }))
    }
}

struct HostSocks5UdpAssociation<H>
where
    H: VirtualUdpSocketFactory,
{
    inbound: Arc<H::Socket>,
    host: Arc<H>,
    dns: Arc<dyn DnsResolver>,
    dns_cache: Arc<BoundedDnsCache>,
    socket_context: SocketContext,
    overlay_router: Option<Arc<dyn Socks5OverlayUdpRouter>>,
    overlay_outbound: AsyncMutex<Option<Arc<dyn Socks5OverlayUdpSocket>>>,
    overlay_bound: Notify,
    client: Mutex<Option<SocketAddr>>,
}

impl<H> HostSocks5UdpAssociation<H>
where
    H: VirtualUdpSocketFactory,
{
    async fn resolve_udp_domain(&self, domain: &str, port: u16) -> Option<SocketAddr> {
        if let Some(ip) = self.dns_cache.get(domain) {
            return Some(SocketAddr::new(ip, port));
        }
        let ips = match self
            .dns
            .resolve(DnsQuery::new(
                domain.to_owned(),
                self.socket_context.clone(),
            ))
            .await
        {
            Ok(ips) => ips,
            Err(error) => {
                tracing::debug!(%domain, ?error, "SOCKS UDP DNS resolution failed; dropping datagram");
                return None;
            }
        };
        let ip = ips.into_iter().min_by_key(IpAddr::is_ipv6)?;
        self.dns_cache.insert(domain.to_owned(), ip);
        Some(SocketAddr::new(ip, port))
    }

    async fn get_or_bind_overlay_udp(&self) -> Option<Arc<dyn Socks5OverlayUdpSocket>> {
        let router = self.overlay_router.as_ref()?;
        let mut guard = self.overlay_outbound.lock().await;
        if let Some(existing) = guard.as_ref() {
            return Some(existing.clone());
        }
        match router.bind_overlay_udp().await {
            Ok(sock) => {
                *guard = Some(sock.clone());
                self.overlay_bound.notify_waiters();
                Some(sock)
            }
            Err(error) => {
                tracing::debug!(?error, "failed to bind overlay UDP socket for SOCKS5");
                None
            }
        }
    }
}

#[async_trait::async_trait]
impl<H> Socks5UdpAssociation for HostSocks5UdpAssociation<H>
where
    H: VirtualUdpSocketFactory,
{
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inbound.local_addr()
    }

    async fn transfer(self: Box<Self>) -> Result<()> {
        let outbound = self
            .host
            .bind_udp(
                UdpBindOptions::socks5()
                    .with_context(self.socket_context.clone().with_ip_version(IpVersion::V6))
                    .with_local_addr(Some(SocketAddr::V6(SocketAddrV6::new(
                        Ipv6Addr::UNSPECIFIED,
                        0,
                        0,
                        0,
                    )))),
            )
            .await
            .map_err(SocksError::Other)?;
        tokio::select! {
            res = transfer_requests(self.as_ref(), outbound.as_ref()) => res,
            res = transfer_responses(self.as_ref(), outbound.as_ref()) => res,
            res = transfer_overlay_responses(self.as_ref()) => res,
        }
    }
}

async fn transfer_requests<H>(
    association: &HostSocks5UdpAssociation<H>,
    outbound: &H::Socket,
) -> Result<()>
where
    H: VirtualUdpSocketFactory,
{
    let mut buffer = vec![0u8; 0x10000];
    loop {
        let (size, client) = association.inbound.recv_from(&mut buffer).await?;
        {
            let mut pinned = association.client.lock().unwrap();
            match *pinned {
                None => *pinned = Some(client),
                Some(current) if current == client => {}
                Some(_) => continue,
            }
        }

        let (fragment, target, data) = match parse_udp_request(&buffer[..size]).await {
            Ok(parsed) => parsed,
            Err(error) => {
                tracing::debug!(?error, "discarding malformed SOCKS UDP request");
                continue;
            }
        };
        if fragment != 0 {
            tracing::debug!(fragment, "discarding fragmented SOCKS UDP request");
            continue;
        }

        let target = match target {
            TargetAddr::Ip(address) => address,
            TargetAddr::Domain(domain, port) => {
                let Some(resolved) = association.resolve_udp_domain(&domain, port).await else {
                    continue;
                };
                resolved
            }
        };

        if let IpAddr::V4(dst_ipv4) = target.ip()
            && let Some(router) = &association.overlay_router
            && router.has_overlay_route(dst_ipv4).await
        {
            if let Some(overlay_sock) = association.get_or_bind_overlay_udp().await
                && let Err(error) = overlay_sock.send_to(data, target).await
            {
                tracing::debug!(?error, %target, "overlay SOCKS UDP send failed");
            }
            continue;
        }

        outbound.send_to(data, ipv4_mapped_addr(target)).await?;
    }
}

fn write_socks5_udp_frame(scratch: &mut BytesMut, remote: SocketAddr, payload: &[u8]) {
    scratch.clear();
    scratch.put_slice(&[0, 0, 0]);
    match remote {
        SocketAddr::V4(addr) => {
            scratch.put_u8(super::codec::consts::SOCKS5_ADDR_TYPE_IPV4);
            scratch.put_slice(&addr.ip().octets());
            scratch.put_u16(addr.port());
        }
        SocketAddr::V6(addr) => {
            scratch.put_u8(super::codec::consts::SOCKS5_ADDR_TYPE_IPV6);
            scratch.put_slice(&addr.ip().octets());
            scratch.put_u16(addr.port());
        }
    }
    scratch.put_slice(payload);
}

async fn transfer_responses<H>(
    association: &HostSocks5UdpAssociation<H>,
    outbound: &H::Socket,
) -> Result<()>
where
    H: VirtualUdpSocketFactory,
{
    let mut buffer = vec![0u8; 0x10000];
    let mut scratch = BytesMut::with_capacity(65_536);
    loop {
        let (size, remote) = outbound.recv_from(&mut buffer).await?;
        let client = *association.client.lock().unwrap();
        let Some(client) = client else {
            continue;
        };
        write_socks5_udp_frame(&mut scratch, ipv4_mapped_addr(remote), &buffer[..size]);
        association.inbound.send_to(&scratch, client).await?;
    }
}

async fn transfer_overlay_responses<H>(association: &HostSocks5UdpAssociation<H>) -> Result<()>
where
    H: VirtualUdpSocketFactory,
{
    let overlay_sock = loop {
        let notified = association.overlay_bound.notified();
        if let Some(sock) = association.overlay_outbound.lock().await.clone() {
            break sock;
        }
        notified.await;
    };
    let mut buffer = vec![0u8; 0x10000];
    let mut scratch = BytesMut::with_capacity(65_536);
    loop {
        let (size, remote) = overlay_sock.recv_from(&mut buffer).await?;
        let client = *association.client.lock().unwrap();
        let Some(client) = client else {
            continue;
        };
        write_socks5_udp_frame(&mut scratch, remote, &buffer[..size]);
        association.inbound.send_to(&scratch, client).await?;
    }
}

fn ipv4_mapped_addr(mut address: SocketAddr) -> SocketAddr {
    if let IpAddr::V4(ipv4) = address.ip() {
        address.set_ip(IpAddr::V6(ipv4.to_ipv6_mapped()));
    }
    address
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StaticDns;

    #[async_trait::async_trait]
    impl DnsResolver for StaticDns {
        async fn resolve(&self, query: DnsQuery) -> anyhow::Result<Vec<IpAddr>> {
            assert_eq!(query.context.ip_version, IpVersion::Both);
            let ipv6 = "2001:db8::8".parse().unwrap();
            match query.host.as_str() {
                "peer.example" => Ok(vec![ipv6, "192.0.2.8".parse().unwrap()]),
                "overlay.example" => Ok(vec!["198.51.100.44".parse().unwrap()]),
                "ipv6-only.example" => Ok(vec![ipv6]),
                host => anyhow::bail!("unexpected DNS query for {host}"),
            }
        }
    }

    #[derive(Default)]
    struct MockSocket {
        receives: Mutex<VecDeque<(Vec<u8>, SocketAddr)>>,
        sends: Mutex<Vec<(Vec<u8>, SocketAddr)>>,
    }

    #[async_trait::async_trait]
    impl VirtualUdpSocket for MockSocket {
        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok("[::]:42000".parse().unwrap())
        }

        async fn send_to(&self, data: &[u8], addr: SocketAddr) -> io::Result<usize> {
            self.sends.lock().unwrap().push((data.to_vec(), addr));
            Ok(data.len())
        }

        async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
            let Some((data, addr)) = self.receives.lock().unwrap().pop_front() else {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "mock socket queue exhausted",
                ));
            };
            buf[..data.len()].copy_from_slice(&data);
            Ok((data.len(), addr))
        }
    }

    #[derive(Default)]
    struct MockOverlayUdpSocket {
        sends: Mutex<Vec<(Vec<u8>, SocketAddr)>>,
    }

    #[async_trait::async_trait]
    impl Socks5OverlayUdpSocket for MockOverlayUdpSocket {
        async fn send_to(&self, buf: &[u8], addr: SocketAddr) -> io::Result<usize> {
            self.sends.lock().unwrap().push((buf.to_vec(), addr));
            Ok(buf.len())
        }

        async fn recv_from(&self, _buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
            Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed"))
        }
    }

    struct MockOverlayRouter {
        overlay_ip: Ipv4Addr,
        socket: Arc<MockOverlayUdpSocket>,
    }

    #[async_trait::async_trait]
    impl Socks5OverlayUdpRouter for MockOverlayRouter {
        async fn has_overlay_route(&self, dst_ip: Ipv4Addr) -> bool {
            dst_ip == self.overlay_ip
        }

        async fn bind_overlay_udp(&self) -> anyhow::Result<Arc<dyn Socks5OverlayUdpSocket>> {
            Ok(self.socket.clone())
        }
    }

    #[derive(Default)]
    struct MockHost {
        binds: AtomicUsize,
        options: Mutex<Vec<UdpBindOptions>>,
    }

    #[async_trait::async_trait]
    impl VirtualUdpSocketFactory for MockHost {
        type Socket = MockSocket;

        async fn bind_udp(&self, options: UdpBindOptions) -> anyhow::Result<Arc<Self::Socket>> {
            self.binds.fetch_add(1, Ordering::Relaxed);
            self.options.lock().unwrap().push(options);
            Ok(Arc::new(MockSocket::default()))
        }
    }

    fn test_association(
        inbound: Arc<MockSocket>,
        overlay_router: Option<Arc<dyn Socks5OverlayUdpRouter>>,
    ) -> HostSocks5UdpAssociation<MockHost> {
        HostSocks5UdpAssociation {
            inbound,
            host: Arc::new(MockHost::default()),
            dns: Arc::new(StaticDns),
            dns_cache: Arc::new(BoundedDnsCache::default()),
            socket_context: SocketContext::default(),
            overlay_router,
            overlay_outbound: AsyncMutex::new(None),
            overlay_bound: Notify::new(),
            client: Mutex::new(None),
        }
    }

    #[tokio::test]
    async fn resolves_and_binds_only_through_host_capabilities() {
        let host = Arc::new(MockHost::default());
        let context = SocketContext::default().with_socket_mark(Some(7));
        let runtime =
            HostSocks5ServerRuntime::new(host.clone(), Arc::new(StaticDns), context.clone());

        assert_eq!(
            runtime
                .resolve_dns(TargetAddr::Domain("peer.example".into(), 443))
                .await
                .unwrap(),
            TargetAddr::Ip("192.0.2.8:443".parse().unwrap())
        );
        assert_eq!(
            runtime
                .resolve_dns(TargetAddr::Domain("ipv6-only.example".into(), 443))
                .await
                .unwrap(),
            TargetAddr::Ip("[2001:db8::8]:443".parse().unwrap())
        );
        let association = runtime.bind_udp_association().await.unwrap();
        assert_eq!(association.local_addr().unwrap().port(), 42000);
        assert_eq!(host.binds.load(Ordering::Relaxed), 1);
        let options = host.options.lock().unwrap();
        assert_eq!(
            options[0].purpose,
            crate::socket::udp::UdpSocketPurpose::Socks5
        );
        assert_eq!(options[0].context.socket_mark, context.socket_mark);
        assert_eq!(options[0].context.ip_version, IpVersion::V6);
        assert!(
            !options[0].need_protect,
            "SOCKS5 association socket is inbound"
        );
    }

    #[tokio::test]
    async fn udp_requests_pin_first_client_and_keep_association_alive_after_fragments() {
        let client: SocketAddr = "192.0.2.1:1000".parse().unwrap();
        let other_client: SocketAddr = "192.0.2.2:1000".parse().unwrap();
        let target: SocketAddr = "198.51.100.3:53".parse().unwrap();
        let inbound = Arc::new(MockSocket::default());
        let outbound = MockSocket::default();

        let mut request = new_udp_header(target).unwrap();
        request.extend_from_slice(b"first");
        let mut ignored = new_udp_header(target).unwrap();
        ignored.extend_from_slice(b"ignored");
        let mut fragmented = new_udp_header(target).unwrap();
        fragmented[2] = 1;
        fragmented.extend_from_slice(b"frag");
        let mut post_frag = new_udp_header(target).unwrap();
        post_frag.extend_from_slice(b"after-frag");
        inbound.receives.lock().unwrap().extend([
            (request, client),
            (ignored, other_client),
            (fragmented, client),
            (post_frag, client),
        ]);

        let association = test_association(inbound, None);
        let err = transfer_requests(&association, &outbound)
            .await
            .unwrap_err();
        assert!(
            matches!(err, SocksError::Io(ref io_err) if io_err.kind() == io::ErrorKind::UnexpectedEof)
        );

        assert_eq!(*association.client.lock().unwrap(), Some(client));
        let sends = outbound.sends.lock().unwrap();
        assert_eq!(sends.len(), 2);
        assert_eq!(sends[0].0, b"first");
        assert_eq!(sends[0].1, "[::ffff:198.51.100.3]:53".parse().unwrap());
        assert_eq!(sends[1].0, b"after-frag");
        assert_eq!(sends[1].1, "[::ffff:198.51.100.3]:53".parse().unwrap());
    }

    #[tokio::test]
    async fn udp_requests_resolve_domain_targets_and_route_overlay_destinations() {
        let client: SocketAddr = "192.0.2.1:1000".parse().unwrap();
        let inbound = Arc::new(MockSocket::default());
        let outbound = MockSocket::default();
        let overlay_socket = Arc::new(MockOverlayUdpSocket::default());
        let router = Arc::new(MockOverlayRouter {
            overlay_ip: "198.51.100.44".parse().unwrap(),
            socket: overlay_socket.clone(),
        });

        let mut direct_domain = new_udp_header(("peer.example", 53)).unwrap();
        direct_domain.extend_from_slice(b"dns-direct");
        let mut bad_domain = new_udp_header(("missing.example", 53)).unwrap();
        bad_domain.extend_from_slice(b"dns-miss");
        let mut overlay_domain = new_udp_header(("overlay.example", 5353)).unwrap();
        overlay_domain.extend_from_slice(b"dns-overlay");
        inbound.receives.lock().unwrap().extend([
            (direct_domain, client),
            (bad_domain, client),
            (overlay_domain, client),
        ]);

        let association = test_association(inbound, Some(router));
        let err = transfer_requests(&association, &outbound)
            .await
            .unwrap_err();
        assert!(
            matches!(err, SocksError::Io(ref io_err) if io_err.kind() == io::ErrorKind::UnexpectedEof)
        );

        let direct_sends = outbound.sends.lock().unwrap();
        assert_eq!(direct_sends.len(), 1);
        assert_eq!(direct_sends[0].0, b"dns-direct");
        assert_eq!(direct_sends[0].1, "[::ffff:192.0.2.8]:53".parse().unwrap());

        let overlay_sends = overlay_socket.sends.lock().unwrap();
        assert_eq!(overlay_sends.len(), 1);
        assert_eq!(overlay_sends[0].0, b"dns-overlay");
        assert_eq!(overlay_sends[0].1, "198.51.100.44:5353".parse().unwrap());
    }

    #[test]
    fn udp_response_preserves_ipv6_wire_family_for_mapped_ipv4() {
        let remote = ipv4_mapped_addr("198.51.100.3:53".parse().unwrap());
        let header = new_udp_header(remote).unwrap();

        assert_eq!(
            header[3],
            crate::gateway::socks5::codec::consts::SOCKS5_ADDR_TYPE_IPV6
        );
    }
}
