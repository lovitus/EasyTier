use std::{
    cell::RefCell,
    fmt,
    io::{self, IoSliceMut},
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};

use atomic_shim::AtomicU64;

use blake2::{Blake2b, Digest as _, digest::consts::U32};
use easytier_core::tunnel::TunnelError;
use quinn::{AsyncUdpSocket, UdpPoller, default_runtime};
#[cfg(windows)]
use quinn_udp::UdpSocketState;
use quinn_udp::{RecvMeta, Transmit};
use rand::RngCore;
use sha2::Sha256;

use crate::{
    common::netns::NetNS,
    tunnel::common::{BindDev, QUIC_HY2_UDP_SOCKET_BUFFER_SIZE, bind},
};

use super::brutal::ENDPOINT_MAX_UDP_PAYLOAD;

type Blake2b256 = Blake2b<U32>;

pub const SALAMANDER_SALT_LEN: usize = 8;
pub const MAX_UDP_BATCH_BYTES: usize = 65_535;
/// Keeps `42 * (1472 + 8) = 62,160 <= 65,535` inside a single stack/preallocated GSO transmit.
pub const MAX_SALAMANDER_GSO_SEGMENTS: usize = 42;
const STACK_SALAMANDER_BUF_LEN: usize = 2048;
const RX_SCRATCH_SLOTS: usize = 64;

thread_local! {
    static SALAMANDER_TX_SCRATCH: RefCell<Box<[u8; 65_536]>> =
        RefCell::new(Box::new([0u8; 65_536]));
    static SALAMANDER_RX_SCRATCH: RefCell<Vec<[u8; STACK_SALAMANDER_BUF_LEN]>> =
        RefCell::new(vec![[0u8; STACK_SALAMANDER_BUF_LEN]; RX_SCRATCH_SLOTS]);
}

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

#[inline]
pub fn is_gso_fallback_error(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
    ) {
        return true;
    }
    let Some(code) = err.raw_os_error() else {
        return false;
    };
    #[cfg(unix)]
    {
        code == nix::libc::EIO
            || code == nix::libc::EINVAL
            || code == nix::libc::EMSGSIZE
            || code == nix::libc::EOPNOTSUPP
            || code == nix::libc::ENOPROTOOPT
    }
    #[cfg(windows)]
    {
        use windows::Win32::Networking::WinSock::{WSAEINVAL, WSAEMSGSIZE};
        code == 5 || code == 87 || code == 1117 || code == WSAEINVAL.0 || code == WSAEMSGSIZE.0
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = code;
        false
    }
}

/// Wraps plain (`H3`) QUIC sockets so any `UDP_SEGMENT` / GSO failure (`EIO`, `EINVAL`, or
/// `EMSGSIZE` with `segment_size.is_some()`) permanently latches GSO off for that socket and
/// immediately retries unsegmented datagrams inline without dropping the QUIC session.
pub struct GsoFallbackUdpSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    gso_disabled: AtomicBool,
}

impl fmt::Debug for GsoFallbackUdpSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GsoFallbackUdpSocket")
            .field("inner", &self.inner)
            .field("gso_disabled", &self.gso_disabled.load(Ordering::Relaxed))
            .finish()
    }
}

impl GsoFallbackUdpSocket {
    pub fn new(inner: Arc<dyn AsyncUdpSocket>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            gso_disabled: AtomicBool::new(false),
        })
    }

    pub fn is_gso_disabled(&self) -> bool {
        self.gso_disabled.load(Ordering::Relaxed)
    }

    fn send_unsegmented_chunks(&self, transmit: &Transmit<'_>, seg_size: usize) -> io::Result<()> {
        for chunk in transmit.contents.chunks(seg_size) {
            let single = Transmit {
                destination: transmit.destination,
                ecn: transmit.ecn,
                contents: chunk,
                segment_size: None,
                src_ip: transmit.src_ip,
            };
            self.inner.try_send(&single)?;
        }
        Ok(())
    }
}

impl AsyncUdpSocket for GsoFallbackUdpSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        if transmit.contents.is_empty() {
            return Ok(());
        }
        match transmit.segment_size {
            None => self.inner.try_send(transmit),
            Some(0) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "QUIC GSO segment_size cannot be zero",
            )),
            Some(seg_size) => {
                if self.gso_disabled.load(Ordering::Relaxed) {
                    return self.send_unsegmented_chunks(transmit, seg_size);
                }
                match self.inner.try_send(transmit) {
                    Ok(()) => Ok(()),
                    Err(err) if is_gso_fallback_error(&err) => {
                        if !self.gso_disabled.swap(true, Ordering::Relaxed) {
                            tracing::warn!(
                                ?err,
                                segment_size = seg_size,
                                "quic-hy2 H3 UDP GSO send failed; latching GSO off and retrying unsegmented"
                            );
                        }
                        self.send_unsegmented_chunks(transmit, seg_size)
                    }
                    Err(err) => Err(err),
                }
            }
        }
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        self.inner.poll_recv(cx, bufs, meta)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        if self.gso_disabled.load(Ordering::Relaxed) {
            1
        } else {
            self.inner.max_transmit_segments()
        }
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

/// Zero-allocation Hysteria2-compatible 8-byte Salamander UDP obfuscation wrapper that
/// preserves full kernel GSO (`UDP_SEGMENT` / Windows USO) and GRO (`UDP_GRO` / Windows URO).
pub struct SalamanderUdpSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    psk: [u8; 32],
    salt_key0: u64,
    salt_key1: u64,
    counter: AtomicU64,
    gso_disabled: AtomicBool,
}

impl fmt::Debug for SalamanderUdpSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SalamanderUdpSocket")
            .field("inner", &self.inner)
            .field("gso_disabled", &self.gso_disabled.load(Ordering::Relaxed))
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
            gso_disabled: AtomicBool::new(false),
        })
    }

    pub fn is_gso_disabled(&self) -> bool {
        self.gso_disabled.load(Ordering::Relaxed)
    }

    fn send_unsegmented_chunks(&self, transmit: &Transmit<'_>, seg_size: usize) -> io::Result<()> {
        let mut stack_buf = [0u8; STACK_SALAMANDER_BUF_LEN];
        for seg in transmit.contents.chunks(seg_size) {
            let wire_len = seg.len() + SALAMANDER_SALT_LEN;
            if wire_len > MAX_UDP_BATCH_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "salamander datagram exceeds 65535 bytes",
                ));
            }
            if wire_len <= stack_buf.len() {
                let written = self.mask_one_segment(&mut stack_buf[..wire_len], seg);
                let single = Transmit {
                    destination: transmit.destination,
                    ecn: transmit.ecn,
                    contents: &stack_buf[..written],
                    segment_size: None,
                    src_ip: transmit.src_ip,
                };
                self.inner.try_send(&single)?;
            } else {
                let mut heap_buf = vec![0u8; wire_len];
                let written = self.mask_one_segment(&mut heap_buf, seg);
                let single = Transmit {
                    destination: transmit.destination,
                    ecn: transmit.ecn,
                    contents: &heap_buf[..written],
                    segment_size: None,
                    src_ip: transmit.src_ip,
                };
                self.inner.try_send(&single)?;
            }
        }
        Ok(())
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

        match transmit.segment_size {
            None => {
                let wire_len = contents.len() + SALAMANDER_SALT_LEN;
                if wire_len > MAX_UDP_BATCH_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "salamander datagram exceeds 65535 bytes",
                    ));
                }
                if wire_len <= STACK_SALAMANDER_BUF_LEN {
                    let mut stack_buf = [0u8; STACK_SALAMANDER_BUF_LEN];
                    let written = self.mask_one_segment(&mut stack_buf[..wire_len], contents);
                    let out = Transmit {
                        destination: transmit.destination,
                        ecn: transmit.ecn,
                        contents: &stack_buf[..written],
                        segment_size: None,
                        src_ip: transmit.src_ip,
                    };
                    self.inner.try_send(&out)
                } else {
                    SALAMANDER_TX_SCRATCH.with(|cell| {
                        if let Ok(mut scratch) = cell.try_borrow_mut() {
                            let written = self.mask_one_segment(&mut scratch[..wire_len], contents);
                            let out = Transmit {
                                destination: transmit.destination,
                                ecn: transmit.ecn,
                                contents: &scratch[..written],
                                segment_size: None,
                                src_ip: transmit.src_ip,
                            };
                            self.inner.try_send(&out)
                        } else {
                            let mut heap_buf = vec![0u8; wire_len];
                            let written = self.mask_one_segment(&mut heap_buf, contents);
                            let out = Transmit {
                                destination: transmit.destination,
                                ecn: transmit.ecn,
                                contents: &heap_buf[..written],
                                segment_size: None,
                                src_ip: transmit.src_ip,
                            };
                            self.inner.try_send(&out)
                        }
                    })
                }
            }
            Some(0) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "QUIC GSO segment_size cannot be zero",
            )),
            Some(seg_size) => {
                if self.gso_disabled.load(Ordering::Relaxed) {
                    return self.send_unsegmented_chunks(transmit, seg_size);
                }

                let wire_seg_size = seg_size + SALAMANDER_SALT_LEN;
                if wire_seg_size > MAX_UDP_BATCH_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "salamander GSO segment exceeds 65535 bytes",
                    ));
                }
                let max_segs_per_call = (MAX_UDP_BATCH_BYTES / wire_seg_size).max(1);
                let max_plain_chunk = max_segs_per_call * seg_size;

                let fallback_from_batch = SALAMANDER_TX_SCRATCH.with(|cell| {
                    let mut scratch_guard = cell.try_borrow_mut().ok();
                    let mut heap_fallback = scratch_guard
                        .is_none()
                        .then(|| vec![0u8; MAX_UDP_BATCH_BYTES + 1]);
                    let scratch: &mut [u8] = match scratch_guard.as_deref_mut() {
                        Some(buf) => buf.as_mut_slice(),
                        None => heap_fallback.as_mut().unwrap().as_mut_slice(),
                    };

                    for (batch_idx, batch_plain) in contents.chunks(max_plain_chunk).enumerate() {
                        let mut write_pos = 0usize;
                        let mut seg_count = 0usize;
                        for seg in batch_plain.chunks(seg_size) {
                            write_pos += self.mask_one_segment(
                                &mut scratch
                                    [write_pos..write_pos + seg.len() + SALAMANDER_SALT_LEN],
                                seg,
                            );
                            seg_count += 1;
                        }
                        let out_segment_size = (seg_count > 1).then_some(wire_seg_size);
                        let out = Transmit {
                            destination: transmit.destination,
                            ecn: transmit.ecn,
                            contents: &scratch[..write_pos],
                            segment_size: out_segment_size,
                            src_ip: transmit.src_ip,
                        };
                        if let Err(err) = self.inner.try_send(&out) {
                            if out_segment_size.is_some() && is_gso_fallback_error(&err) {
                                return Ok(Some((batch_idx, err)));
                            }
                            return Err(err);
                        }
                    }
                    Ok(None)
                })?;

                if let Some((batch_idx, err)) = fallback_from_batch {
                    if !self.gso_disabled.swap(true, Ordering::Relaxed) {
                        tracing::warn!(
                            ?err,
                            segment_size = wire_seg_size,
                            "quic-hy2 Salamander UDP GSO send failed; latching GSO off and retrying unsegmented"
                        );
                    }
                    let remaining = Transmit {
                        destination: transmit.destination,
                        ecn: transmit.ecn,
                        contents: &contents[batch_idx * max_plain_chunk..],
                        segment_size: None,
                        src_ip: transmit.src_ip,
                    };
                    return self.send_unsegmented_chunks(&remaining, seg_size);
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
        if bufs.is_empty() || meta.is_empty() {
            return Poll::Ready(Ok(0));
        }

        let needs_rx_expansion = bufs
            .iter()
            .take(meta.len())
            .any(|b| b.len() < usize::from(ENDPOINT_MAX_UDP_PAYLOAD));

        if !needs_rx_expansion {
            loop {
                let count = match self.inner.poll_recv(cx, bufs, meta) {
                    Poll::Ready(Ok(n)) => n,
                    other => return other,
                };
                if count == 0 {
                    return Poll::Ready(Ok(0));
                }

                let mut valid_count = 0usize;
                for idx in 0..count {
                    let (new_len, new_stride) =
                        self.unmask_gro_buffer_in_place(&mut bufs[idx], &meta[idx]);
                    if new_len == 0 {
                        continue;
                    }
                    if valid_count != idx {
                        let (dst_slice, src_slice) = bufs.split_at_mut(idx);
                        if dst_slice[valid_count].len() < new_len {
                            continue;
                        }
                        dst_slice[valid_count][..new_len].copy_from_slice(&src_slice[0][..new_len]);
                        meta[valid_count] = meta[idx];
                    }
                    meta[valid_count].len = new_len;
                    meta[valid_count].stride = new_stride;
                    valid_count += 1;
                }

                if valid_count > 0 {
                    return Poll::Ready(Ok(valid_count));
                }
            }
        }

        loop {
            let batch_cap = bufs.len().min(meta.len()).min(RX_SCRATCH_SLOTS);
            enum ExpandedRecv {
                Pending,
                Err(io::Error),
                InnerZero,
                Count(usize),
            }
            let recv_res = SALAMANDER_RX_SCRATCH.with(|cell| {
                let mut scratch_guard = cell.try_borrow_mut().ok();
                let mut heap_scratch = scratch_guard
                    .is_none()
                    .then(|| vec![[0u8; STACK_SALAMANDER_BUF_LEN]; batch_cap]);
                let scratch: &mut [[u8; STACK_SALAMANDER_BUF_LEN]] =
                    match scratch_guard.as_deref_mut() {
                        Some(v) => &mut v[..batch_cap],
                        None => heap_scratch.as_mut().unwrap().as_mut_slice(),
                    };

                let mut scratch_slices: Vec<IoSliceMut<'_>> =
                    scratch.iter_mut().map(|b| IoSliceMut::new(b)).collect();
                let count =
                    match self
                        .inner
                        .poll_recv(cx, &mut scratch_slices, &mut meta[..batch_cap])
                    {
                        Poll::Ready(Ok(n)) => n,
                        Poll::Ready(Err(err)) => return ExpandedRecv::Err(err),
                        Poll::Pending => return ExpandedRecv::Pending,
                    };
                if count == 0 {
                    return ExpandedRecv::InnerZero;
                }

                let mut valid_count = 0usize;
                for idx in 0..count {
                    let (new_len, new_stride) =
                        self.unmask_gro_buffer_in_place(&mut scratch[idx], &meta[idx]);
                    if new_len == 0 || bufs[valid_count].len() < new_len {
                        continue;
                    }
                    bufs[valid_count][..new_len].copy_from_slice(&scratch[idx][..new_len]);
                    meta[valid_count] = meta[idx];
                    meta[valid_count].len = new_len;
                    meta[valid_count].stride = new_stride;
                    valid_count += 1;
                }
                ExpandedRecv::Count(valid_count)
            });

            match recv_res {
                ExpandedRecv::Pending => return Poll::Pending,
                ExpandedRecv::Err(err) => return Poll::Ready(Err(err)),
                ExpandedRecv::InnerZero => return Poll::Ready(Ok(0)),
                ExpandedRecv::Count(0) => continue,
                ExpandedRecv::Count(valid_count) => return Poll::Ready(Ok(valid_count)),
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        if self.gso_disabled.load(Ordering::Relaxed) {
            1
        } else {
            self.inner
                .max_transmit_segments()
                .clamp(1, MAX_SALAMANDER_GSO_SEGMENTS)
        }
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

/// Binds a real OS `UdpSocket` through EasyTier's socket setup (8 MiB buffers, `SO_MARK`,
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
        .recv_buffer_size(QUIC_HY2_UDP_SOCKET_BUFFER_SIZE)
        .send_buffer_size(QUIC_HY2_UDP_SOCKET_BUFFER_SIZE)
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
        StealthMode::H3 => Ok(GsoFallbackUdpSocket::new(native_sock)),
        StealthMode::Salamander => Ok(SalamanderUdpSocket::new(native_sock, opts.salamander_psk)),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use super::*;

    #[derive(Debug)]
    struct ReadyPoller;

    impl UdpPoller for ReadyPoller {
        fn poll_writable(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Debug)]
    struct FailingGsoMockSocket {
        addr: SocketAddr,
        fail_gso: Option<fn() -> io::Error>,
        fail_unsegmented: Option<fn() -> io::Error>,
        sent: StdMutex<Vec<(Vec<u8>, Option<usize>)>>,
    }

    impl FailingGsoMockSocket {
        fn new(fail_gso: Option<fn() -> io::Error>) -> Arc<Self> {
            Arc::new(Self {
                addr: "127.0.0.1:45000".parse().unwrap(),
                fail_gso,
                fail_unsegmented: None,
                sent: StdMutex::new(Vec::new()),
            })
        }
    }

    impl AsyncUdpSocket for FailingGsoMockSocket {
        fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
            Box::pin(ReadyPoller)
        }

        fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
            if transmit.segment_size.is_some()
                && let Some(make_err) = self.fail_gso
            {
                return Err(make_err());
            }
            if transmit.segment_size.is_none()
                && let Some(make_err) = self.fail_unsegmented
            {
                return Err(make_err());
            }
            self.sent
                .lock()
                .unwrap()
                .push((transmit.contents.to_vec(), transmit.segment_size));
            Ok(())
        }

        fn poll_recv(
            &self,
            _cx: &mut Context<'_>,
            _bufs: &mut [IoSliceMut<'_>],
            _meta: &mut [RecvMeta],
        ) -> Poll<io::Result<usize>> {
            Poll::Pending
        }

        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok(self.addr)
        }

        fn max_transmit_segments(&self) -> usize {
            16
        }
    }

    fn assert_gso_fallback_for_error(make_err: fn() -> io::Error) {
        let dst: SocketAddr = "198.51.100.10:11014".parse().unwrap();
        let payload: Vec<u8> = (0..2500).map(|i| (i % 251) as u8).collect();
        let psk = derive_salamander_psk("gso-mesh", "gso-secret");

        // 1. H3 wrapper
        let mock_h3 = FailingGsoMockSocket::new(Some(make_err));
        let h3_sock = GsoFallbackUdpSocket::new(mock_h3.clone());
        assert_eq!(h3_sock.max_transmit_segments(), 16);

        h3_sock
            .try_send(&Transmit {
                destination: dst,
                ecn: None,
                contents: &payload,
                segment_size: Some(1200),
                src_ip: None,
            })
            .expect("H3 inline GSO fallback must succeed");

        assert!(h3_sock.is_gso_disabled());
        assert_eq!(h3_sock.max_transmit_segments(), 1);
        let sent_h3 = mock_h3.sent.lock().unwrap();
        assert_eq!(sent_h3.len(), 3);
        assert!(sent_h3.iter().all(|(_, seg)| seg.is_none()));
        assert_eq!(sent_h3[0].0.len(), 1200);
        assert_eq!(sent_h3[1].0.len(), 1200);
        assert_eq!(sent_h3[2].0.len(), 100);
        drop(sent_h3);

        // Subsequent segmented transmit skips GSO directly.
        h3_sock
            .try_send(&Transmit {
                destination: dst,
                ecn: None,
                contents: &payload[..1500],
                segment_size: Some(1200),
                src_ip: None,
            })
            .unwrap();
        assert_eq!(mock_h3.sent.lock().unwrap().len(), 5);

        // 2. Salamander wrapper
        let mock_sal = FailingGsoMockSocket::new(Some(make_err));
        let sal_sock = SalamanderUdpSocket::new(mock_sal.clone(), psk);
        assert_eq!(sal_sock.max_transmit_segments(), 16);

        sal_sock
            .try_send(&Transmit {
                destination: dst,
                ecn: None,
                contents: &payload,
                segment_size: Some(1200),
                src_ip: None,
            })
            .expect("Salamander inline GSO fallback must succeed");

        assert!(sal_sock.is_gso_disabled());
        assert_eq!(sal_sock.max_transmit_segments(), 1);
        let sent_sal = mock_sal.sent.lock().unwrap();
        assert_eq!(sent_sal.len(), 3);
        assert!(sent_sal.iter().all(|(_, seg)| seg.is_none()));
        assert_eq!(sent_sal[0].0.len(), 1200 + SALAMANDER_SALT_LEN);
        assert_eq!(sent_sal[1].0.len(), 1200 + SALAMANDER_SALT_LEN);
        assert_eq!(sent_sal[2].0.len(), 100 + SALAMANDER_SALT_LEN);
    }

    #[test]
    fn h3_and_salamander_latch_gso_off_on_invalid_input_and_propagate_unsegmented_errors() {
        assert_gso_fallback_for_error(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "GSO rejected")
        });

        let dst: SocketAddr = "198.51.100.10:11014".parse().unwrap();
        let payload = [0xABu8; 1400];
        let mut mock_pmtu = FailingGsoMockSocket::new(None);
        Arc::get_mut(&mut mock_pmtu).unwrap().fail_unsegmented =
            Some(|| io::Error::new(io::ErrorKind::InvalidInput, "PMTU exceeded"));
        let h3_pmtu = GsoFallbackUdpSocket::new(mock_pmtu);
        let err = h3_pmtu
            .try_send(&Transmit {
                destination: dst,
                ecn: None,
                contents: &payload,
                segment_size: None,
                src_ip: None,
            })
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(!h3_pmtu.is_gso_disabled());
    }

    #[cfg(unix)]
    #[test]
    fn h3_and_salamander_latch_gso_off_and_retry_unsegmented_inline() {
        assert_gso_fallback_for_error(|| io::Error::from_raw_os_error(nix::libc::EIO));
        assert_gso_fallback_for_error(|| io::Error::from_raw_os_error(nix::libc::EINVAL));
        assert_gso_fallback_for_error(|| io::Error::from_raw_os_error(nix::libc::EMSGSIZE));

        // Genuine single-datagram EMSGSIZE when segment_size is None MUST propagate!
        let dst: SocketAddr = "198.51.100.10:11014".parse().unwrap();
        let payload = [0xCDu8; 1400];
        let mut mock_pmtu = FailingGsoMockSocket::new(None);
        Arc::get_mut(&mut mock_pmtu).unwrap().fail_unsegmented =
            Some(|| io::Error::from_raw_os_error(nix::libc::EMSGSIZE));
        let h3_pmtu = GsoFallbackUdpSocket::new(mock_pmtu);
        let err = h3_pmtu
            .try_send(&Transmit {
                destination: dst,
                ecn: None,
                contents: &payload,
                segment_size: None,
                src_ip: None,
            })
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(nix::libc::EMSGSIZE));
        assert!(!h3_pmtu.is_gso_disabled());

        // Unsupported / EOPNOTSUPP / ENOPROTOOPT must also trigger GSO fallback.
        assert_gso_fallback_for_error(|| io::Error::from(io::ErrorKind::Unsupported));
        assert_gso_fallback_for_error(|| io::Error::from_raw_os_error(nix::libc::EOPNOTSUPP));
        assert_gso_fallback_for_error(|| io::Error::from_raw_os_error(nix::libc::ENOPROTOOPT));
    }

    #[test]
    fn salamander_poll_recv_compacts_short_packets_and_handles_1472b_wire_on_1464b_rx_bufs() {
        use std::collections::VecDeque;
        use std::task::{RawWaker, RawWakerVTable, Waker};

        #[derive(Debug)]
        struct QueueMockUdpSocket {
            addr: SocketAddr,
            batches: parking_lot::Mutex<VecDeque<Vec<Vec<u8>>>>,
        }

        impl AsyncUdpSocket for QueueMockUdpSocket {
            fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
                Box::pin(ReadyPoller)
            }

            fn try_send(&self, _transmit: &Transmit<'_>) -> io::Result<()> {
                Ok(())
            }

            fn poll_recv(
                &self,
                _cx: &mut Context<'_>,
                bufs: &mut [IoSliceMut<'_>],
                meta: &mut [RecvMeta],
            ) -> Poll<io::Result<usize>> {
                let Some(batch) = self.batches.lock().pop_front() else {
                    return Poll::Pending;
                };
                let count = batch.len().min(bufs.len()).min(meta.len());
                for (idx, pkt) in batch.into_iter().take(count).enumerate() {
                    let n = pkt.len().min(bufs[idx].len());
                    bufs[idx][..n].copy_from_slice(&pkt[..n]);
                    meta[idx] = RecvMeta {
                        addr: self.addr,
                        len: n,
                        stride: n,
                        ecn: None,
                        dst_ip: None,
                    };
                }
                Poll::Ready(Ok(count))
            }

            fn local_addr(&self) -> io::Result<SocketAddr> {
                Ok(self.addr)
            }

            fn max_receive_segments(&self) -> usize {
                1
            }
        }

        fn noop_waker() -> Waker {
            unsafe fn clone(_: *const ()) -> RawWaker {
                RawWaker::new(std::ptr::null(), &VTABLE)
            }
            unsafe fn noop(_: *const ()) {}
            static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
            unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
        }

        let psk = derive_salamander_psk("compaction-mesh", "compaction-secret");
        let encoder = SalamanderUdpSocket::new(FailingGsoMockSocket::new(None), psk);

        let make_wire = |plain: &[u8]| -> Vec<u8> {
            let mut out = vec![0u8; plain.len() + SALAMANDER_SALT_LEN];
            encoder.mask_one_segment(&mut out, plain);
            out
        };

        let valid_small = b"hello-salamander".to_vec();
        let valid_max_1464: Vec<u8> = (0..1464).map(|i| (i % 241) as u8).collect();
        let wire_max_1472 = make_wire(&valid_max_1464);
        assert_eq!(wire_max_1472.len(), 1472);

        let mock = Arc::new(QueueMockUdpSocket {
            addr: "198.51.100.20:11014".parse().unwrap(),
            batches: parking_lot::Mutex::new(VecDeque::from([
                // Batch 1: only <8B packets -> poll_recv MUST NOT return Ok(0), must continue to Batch 2.
                vec![vec![1, 2, 3], vec![4, 5, 6, 7, 8]],
                // Batch 2: <8B garbage, valid small, <8B garbage, 1472B wire packet -> compacts to 2.
                vec![
                    vec![0xAA; 4],
                    make_wire(&valid_small),
                    vec![0xBB; 8],
                    wire_max_1472,
                ],
            ])),
        });
        let sal = SalamanderUdpSocket::new(mock, psk);

        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut b0 = vec![0u8; 1464];
        let mut b1 = vec![0u8; 1464];
        let mut b2 = vec![0u8; 1464];
        let mut b3 = vec![0u8; 1464];
        let mut meta = [RecvMeta::default(); 4];

        let count = {
            let mut io_bufs = [
                IoSliceMut::new(&mut b0),
                IoSliceMut::new(&mut b1),
                IoSliceMut::new(&mut b2),
                IoSliceMut::new(&mut b3),
            ];
            match sal.poll_recv(&mut cx, &mut io_bufs, &mut meta) {
                Poll::Ready(Ok(n)) => n,
                other => panic!("expected Ready(Ok(2)), got {other:?}"),
            }
        };
        assert_eq!(count, 2);
        assert_eq!(meta[0].len, valid_small.len());
        assert_eq!(&b0[..meta[0].len], valid_small.as_slice());
        assert_eq!(meta[1].len, 1464);
        assert_eq!(&b1[..meta[1].len], valid_max_1464.as_slice());

        // Subsequent poll on empty queue returns Pending (not Ok(0)).
        {
            let mut io_bufs = [
                IoSliceMut::new(&mut b0),
                IoSliceMut::new(&mut b1),
                IoSliceMut::new(&mut b2),
                IoSliceMut::new(&mut b3),
            ];
            assert!(matches!(
                sal.poll_recv(&mut cx, &mut io_bufs, &mut meta),
                Poll::Pending
            ));
        }
    }
}
