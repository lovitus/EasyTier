use std::{
    fmt,
    io::{self, IoSliceMut},
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, atomic::Ordering},
    task::{Context, Poll},
};

use atomic_shim::AtomicU64;

use blake2::{Blake2b, Digest as _, digest::consts::U32};
use easytier_core::tunnel::TunnelError;
use parking_lot::Mutex;
use quinn::{AsyncUdpSocket, UdpPoller, default_runtime};
#[cfg(windows)]
use quinn_udp::UdpSocketState;
use quinn_udp::{RecvMeta, Transmit};
use rand::RngCore;
use sha2::Sha256;

use crate::{
    common::netns::NetNS,
    tunnel::common::{BindDev, DEFAULT_UDP_SOCKET_BUFFER_SIZE, bind},
};

type Blake2b256 = Blake2b<U32>;

pub const SALAMANDER_SALT_LEN: usize = 8;
pub const MAX_UDP_BATCH_BYTES: usize = 65_535;
/// Keeps `42 * (1472 + 8) = 62,160 <= 65,535` inside a single stack/preallocated GSO transmit.
pub const MAX_SALAMANDER_GSO_SEGMENTS: usize = 42;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StealthMode {
    #[default]
    H3,
    Salamander,
}

impl StealthMode {
    pub fn resolve(url: &url::Url, flags_stealth_mode: &str) -> Self {
        let raw = url
            .query_pairs()
            .find(|(k, _)| k.eq_ignore_ascii_case("stealth"))
            .map(|(_, v)| v.into_owned())
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| flags_stealth_mode.to_owned());

        if raw.trim().eq_ignore_ascii_case("salamander") {
            Self::Salamander
        } else {
            Self::H3
        }
    }
}

pub fn derive_salamander_psk(network_name: &str, network_secret: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"easytier-salamander-v2:");
    hasher.update((network_name.len() as u32).to_be_bytes());
    hasher.update(network_name.as_bytes());
    hasher.update((network_secret.len() as u32).to_be_bytes());
    hasher.update(network_secret.as_bytes());
    hasher.finalize().into()
}

#[inline]
pub fn salamander_packet_key(psk: &[u8; 32], salt: &[u8; SALAMANDER_SALT_LEN]) -> [u8; 32] {
    let mut hasher = Blake2b256::new();
    hasher.update(psk);
    hasher.update(salt);
    hasher.finalize().into()
}

#[inline]
pub fn xor_keystream_copy(dst: &mut [u8], src: &[u8], key: &[u8; 32]) {
    debug_assert_eq!(dst.len(), src.len());
    let k0 = u64::from_ne_bytes(key[0..8].try_into().unwrap());
    let k1 = u64::from_ne_bytes(key[8..16].try_into().unwrap());
    let k2 = u64::from_ne_bytes(key[16..24].try_into().unwrap());
    let k3 = u64::from_ne_bytes(key[24..32].try_into().unwrap());

    let mut dst_chunks = dst.chunks_exact_mut(32);
    let mut src_chunks = src.chunks_exact(32);
    for (d_block, s_block) in dst_chunks.by_ref().zip(src_chunks.by_ref()) {
        let s0 = u64::from_ne_bytes(s_block[0..8].try_into().unwrap()) ^ k0;
        let s1 = u64::from_ne_bytes(s_block[8..16].try_into().unwrap()) ^ k1;
        let s2 = u64::from_ne_bytes(s_block[16..24].try_into().unwrap()) ^ k2;
        let s3 = u64::from_ne_bytes(s_block[24..32].try_into().unwrap()) ^ k3;
        d_block[0..8].copy_from_slice(&s0.to_ne_bytes());
        d_block[8..16].copy_from_slice(&s1.to_ne_bytes());
        d_block[16..24].copy_from_slice(&s2.to_ne_bytes());
        d_block[24..32].copy_from_slice(&s3.to_ne_bytes());
    }

    let d_rem = dst_chunks.into_remainder();
    let s_rem = src_chunks.remainder();
    for (i, (d, &s)) in d_rem.iter_mut().zip(s_rem.iter()).enumerate() {
        *d = s ^ key[i & 31];
    }
}

#[inline]
pub fn xor_keystream_in_place(buf: &mut [u8], key: &[u8; 32]) {
    let k0 = u64::from_ne_bytes(key[0..8].try_into().unwrap());
    let k1 = u64::from_ne_bytes(key[8..16].try_into().unwrap());
    let k2 = u64::from_ne_bytes(key[16..24].try_into().unwrap());
    let k3 = u64::from_ne_bytes(key[24..32].try_into().unwrap());

    let mut chunks = buf.chunks_exact_mut(32);
    for block in chunks.by_ref() {
        let v0 = u64::from_ne_bytes(block[0..8].try_into().unwrap()) ^ k0;
        let v1 = u64::from_ne_bytes(block[8..16].try_into().unwrap()) ^ k1;
        let v2 = u64::from_ne_bytes(block[16..24].try_into().unwrap()) ^ k2;
        let v3 = u64::from_ne_bytes(block[24..32].try_into().unwrap()) ^ k3;
        block[0..8].copy_from_slice(&v0.to_ne_bytes());
        block[8..16].copy_from_slice(&v1.to_ne_bytes());
        block[16..24].copy_from_slice(&v2.to_ne_bytes());
        block[24..32].copy_from_slice(&v3.to_ne_bytes());
    }

    for (i, byte) in chunks.into_remainder().iter_mut().enumerate() {
        *byte ^= key[i & 31];
    }
}

/// Bijective 64-bit SplitMix64 whitener keyed per socket so every emitted 8-byte Salamander
/// salt is uniform pseudorandom over a full `2^64` non-repeating cycle without a static prefix
/// or visible monotonic counter.
#[inline]
pub fn whiten_salamander_salt(seq: u64, key0: u64, key1: u64) -> [u8; SALAMANDER_SALT_LEN] {
    let mut z = seq.wrapping_add(key0).wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z = z ^ (z >> 31) ^ key1;
    z.to_le_bytes()
}

/// Zero-allocation Hysteria2-compatible 8-byte Salamander UDP obfuscation wrapper that
/// preserves full kernel GSO (`UDP_SEGMENT` / Windows USO) and GRO (`UDP_GRO` / Windows URO).
pub struct SalamanderUdpSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    psk: [u8; 32],
    salt_key0: u64,
    salt_key1: u64,
    counter: AtomicU64,
    tx_scratch: Mutex<Box<[u8; 65_536]>>,
}

impl fmt::Debug for SalamanderUdpSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SalamanderUdpSocket")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl SalamanderUdpSocket {
    pub fn new(inner: Arc<dyn AsyncUdpSocket>, psk: [u8; 32]) -> Arc<Self> {
        let mut rng = rand::thread_rng();
        let salt_key0 = rng.next_u64();
        let salt_key1 = rng.next_u64();
        let initial_seq = rng.next_u64();
        Arc::new(Self {
            inner,
            psk,
            salt_key0,
            salt_key1,
            counter: AtomicU64::new(initial_seq),
            tx_scratch: Mutex::new(Box::new([0u8; 65_536])),
        })
    }

    #[inline]
    fn next_salt(&self) -> [u8; SALAMANDER_SALT_LEN] {
        let seq = self.counter.fetch_add(1, Ordering::Relaxed);
        whiten_salamander_salt(seq, self.salt_key0, self.salt_key1)
    }

    #[inline]
    fn mask_one_segment(&self, dst: &mut [u8], plain: &[u8]) -> usize {
        let salt = self.next_salt();
        let key = salamander_packet_key(&self.psk, &salt);
        dst[..SALAMANDER_SALT_LEN].copy_from_slice(&salt);
        xor_keystream_copy(
            &mut dst[SALAMANDER_SALT_LEN..SALAMANDER_SALT_LEN + plain.len()],
            plain,
            &key,
        );
        SALAMANDER_SALT_LEN + plain.len()
    }

    /// Unmasks a single received buffer (either one datagram or a `UDP_GRO` coalesced batch)
    /// completely in-place, returning `(new_len, new_stride)`.
    pub fn unmask_gro_buffer_in_place(&self, buf: &mut [u8], meta: &RecvMeta) -> (usize, usize) {
        let total_len = meta.len.min(buf.len());
        if total_len <= SALAMANDER_SALT_LEN {
            return (0, 0);
        }

        let raw_stride = if meta.stride == 0 {
            total_len
        } else {
            meta.stride.min(total_len)
        };
        if raw_stride <= SALAMANDER_SALT_LEN {
            return (0, 0);
        }

        let unmasked_stride = raw_stride - SALAMANDER_SALT_LEN;
        let mut read_offset = 0usize;
        let mut write_offset = 0usize;

        while read_offset < total_len {
            let seg_len = raw_stride.min(total_len - read_offset);
            if seg_len <= SALAMANDER_SALT_LEN {
                // Drop trailing malformed fragment without corrupting earlier GRO segments.
                break;
            }
            let plain_len = seg_len - SALAMANDER_SALT_LEN;
            let mut salt = [0u8; SALAMANDER_SALT_LEN];
            salt.copy_from_slice(&buf[read_offset..read_offset + SALAMANDER_SALT_LEN]);
            let key = salamander_packet_key(&self.psk, &salt);

            buf.copy_within(
                read_offset + SALAMANDER_SALT_LEN..read_offset + seg_len,
                write_offset,
            );
            xor_keystream_in_place(&mut buf[write_offset..write_offset + plain_len], &key);

            read_offset += seg_len;
            write_offset += plain_len;
        }

        if write_offset == 0 {
            return (0, 0);
        }

        let final_stride = if write_offset <= unmasked_stride {
            write_offset
        } else {
            unmasked_stride
        };
        (write_offset, final_stride.max(1))
    }
}

impl AsyncUdpSocket for SalamanderUdpSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        let contents = transmit.contents;
        if contents.is_empty() {
            return Ok(());
        }

        let mut scratch = self.tx_scratch.lock();
        match transmit.segment_size {
            None => {
                let wire_len = contents.len() + SALAMANDER_SALT_LEN;
                if wire_len > MAX_UDP_BATCH_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "salamander datagram exceeds 65535 bytes",
                    ));
                }
                let written = self.mask_one_segment(&mut scratch[..wire_len], contents);
                let out = Transmit {
                    destination: transmit.destination,
                    ecn: transmit.ecn,
                    contents: &scratch[..written],
                    segment_size: None,
                    src_ip: transmit.src_ip,
                };
                self.inner.try_send(&out)
            }
            Some(0) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "QUIC GSO segment_size cannot be zero",
            )),
            Some(seg_size) => {
                let wire_seg_size = seg_size + SALAMANDER_SALT_LEN;
                if wire_seg_size > MAX_UDP_BATCH_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "salamander GSO segment exceeds 65535 bytes",
                    ));
                }
                let max_segs_per_call = (MAX_UDP_BATCH_BYTES / wire_seg_size).max(1);
                let max_plain_chunk = max_segs_per_call * seg_size;

                for batch_plain in contents.chunks(max_plain_chunk) {
                    let mut write_pos = 0usize;
                    let mut seg_count = 0usize;
                    for seg in batch_plain.chunks(seg_size) {
                        write_pos += self.mask_one_segment(
                            &mut scratch[write_pos..write_pos + seg.len() + SALAMANDER_SALT_LEN],
                            seg,
                        );
                        seg_count += 1;
                    }
                    let out = Transmit {
                        destination: transmit.destination,
                        ecn: transmit.ecn,
                        contents: &scratch[..write_pos],
                        segment_size: (seg_count > 1).then_some(wire_seg_size),
                        src_ip: transmit.src_ip,
                    };
                    self.inner.try_send(&out)?;
                }
                Ok(())
            }
        }
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        loop {
            let count = match self.inner.poll_recv(cx, bufs, meta) {
                Poll::Ready(Ok(n)) => n,
                other => return other,
            };
            if count == 0 {
                return Poll::Ready(Ok(0));
            }

            let mut any_valid = false;
            for idx in 0..count {
                let (new_len, new_stride) =
                    self.unmask_gro_buffer_in_place(&mut bufs[idx], &meta[idx]);
                meta[idx].len = new_len;
                meta[idx].stride = new_stride;
                if new_len > 0 {
                    any_valid = true;
                }
            }

            if any_valid {
                return Poll::Ready(Ok(count));
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner
            .max_transmit_segments()
            .clamp(1, MAX_SALAMANDER_GSO_SEGMENTS)
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

pub struct BoundStealthUdpOptions {
    pub bind_addr: SocketAddr,
    pub remote_addr: Option<SocketAddr>,
    pub bind_dev: BindDev,
    pub net_ns: NetNS,
    pub only_v6: bool,
    pub reuse_addr: bool,
    pub socket_mark: Option<u32>,
    pub need_protect: bool,
    pub stealth_mode: StealthMode,
    pub salamander_psk: [u8; 32],
}

/// Binds a real OS `UdpSocket` through EasyTier's socket setup (2 MiB buffers, `SO_MARK`,
/// Android `VpnService::protect`, `NetNS`, and physical interface `IP_BOUND_IF`/`SO_BINDTODEVICE`),
/// wraps it in native `quinn-udp` GSO/GRO, and optionally layers zero-alloc 8B Salamander.
pub async fn bind_quinn_stealth_socket(
    opts: BoundStealthUdpOptions,
) -> Result<Arc<dyn AsyncUdpSocket>, TunnelError> {
    let tokio_sock = bind::<tokio::net::UdpSocket>()
        .addr(opts.bind_addr)
        .dev(opts.bind_dev)
        .maybe_remote_addr(opts.remote_addr)
        .net_ns(opts.net_ns)
        .only_v6(opts.only_v6)
        .reuse_addr(opts.reuse_addr)
        .maybe_socket_mark(opts.socket_mark)
        .need_protect(opts.need_protect)
        .recv_buffer_size(DEFAULT_UDP_SOCKET_BUFFER_SIZE)
        .send_buffer_size(DEFAULT_UDP_SOCKET_BUFFER_SIZE)
        .call()
        .await?;

    let std_sock = tokio_sock.into_std()?;

    #[cfg(windows)]
    {
        if let Ok(state) = UdpSocketState::new((&std_sock).into())
            && let Err(err) = state.set_gro((&std_sock).into(), true)
        {
            tracing::debug!(?err, "Windows URO (set_gro) unavailable on UDP socket");
        }
    }

    let runtime = default_runtime().ok_or_else(|| {
        TunnelError::InternalError("no tokio runtime available for quic-hy2".to_owned())
    })?;
    let native_sock = runtime.wrap_udp_socket(std_sock)?;

    match opts.stealth_mode {
        StealthMode::H3 => Ok(native_sock),
        StealthMode::Salamander => Ok(SalamanderUdpSocket::new(native_sock, opts.salamander_psk)),
    }
}
