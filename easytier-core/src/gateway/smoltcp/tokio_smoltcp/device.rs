use bytes::BytesMut;
use futures::{Sink, Stream};
pub use smoltcp::phy::DeviceCapabilities;
use smoltcp::{
    phy::{Device, RxToken, TxToken},
    time::Instant,
};
use std::{collections::VecDeque, future::Future, io};

/// Default value of `max_burst_size`.
#[cfg(not(any(target_arch = "wasm32", target_pointer_width = "32")))]
pub const DEFAULT_MAX_BURST_SIZE: usize = 512;
#[cfg(any(target_arch = "wasm32", target_pointer_width = "32"))]
pub const DEFAULT_MAX_BURST_SIZE: usize = 256;

/// Alias for [`DEFAULT_MAX_BURST_SIZE`].
#[allow(dead_code)]
pub const MAX_BURST_SIZE: usize = DEFAULT_MAX_BURST_SIZE;

/// A packet used in `AsyncDevice`.
pub type Packet = BytesMut;

/// A device that send and receive packets asynchronously.
pub trait AsyncDevice:
    Stream<Item = io::Result<Packet>> + Sink<Packet, Error = io::Error> + Send + Unpin
{
    /// Returns the device capabilities.
    fn capabilities(&self) -> &DeviceCapabilities;

    /// Receives up to `max` inbound packets into `out`, awaiting until at least one packet
    /// arrives or the stream closes. Returns the number of items pushed into `out`.
    fn recv_batch(
        &mut self,
        out: &mut Vec<io::Result<Packet>>,
        max: usize,
    ) -> impl Future<Output = usize> + Send {
        async move {
            use futures::{FutureExt, StreamExt};
            if max == 0 {
                return 0;
            }
            let Some(first) = self.next().await else {
                return 0;
            };
            out.push(first);
            let mut count = 1;
            while count < max {
                let Some(next) = self.next().now_or_never().flatten() else {
                    break;
                };
                out.push(next);
                count += 1;
            }
            count
        }
    }

    /// Non-blockingly drains up to `max` available inbound packets into `out`.
    fn try_recv_batch(&mut self, out: &mut Vec<io::Result<Packet>>, max: usize) -> usize {
        use futures::{FutureExt, StreamExt};
        let mut count = 0;
        while count < max {
            let Some(next) = self.next().now_or_never().flatten() else {
                break;
            };
            out.push(next);
            count += 1;
        }
        count
    }

    /// Drains and sends all packets in `packets`.
    fn send_batch(
        &mut self,
        packets: &mut Vec<Packet>,
    ) -> impl Future<Output = io::Result<()>> + Send {
        async move {
            use futures::SinkExt;
            if packets.is_empty() {
                return Ok(());
            }
            self.send_all(&mut futures::stream::iter(packets.drain(..).map(Ok)))
                .await
        }
    }
}

impl<T> AsyncDevice for Box<T>
where
    T: AsyncDevice,
{
    fn capabilities(&self) -> &DeviceCapabilities {
        (**self).capabilities()
    }

    fn recv_batch(
        &mut self,
        out: &mut Vec<io::Result<Packet>>,
        max: usize,
    ) -> impl Future<Output = usize> + Send {
        (**self).recv_batch(out, max)
    }

    fn try_recv_batch(&mut self, out: &mut Vec<io::Result<Packet>>, max: usize) -> usize {
        (**self).try_recv_batch(out, max)
    }

    fn send_batch(
        &mut self,
        packets: &mut Vec<Packet>,
    ) -> impl Future<Output = io::Result<()>> + Send {
        (**self).send_batch(packets)
    }
}

/// A device that send and receive packets synchronously.
pub struct BufferDevice {
    caps: DeviceCapabilities,
    max_burst_size: usize,
    tx_headroom: usize,
    recv_queue: VecDeque<Packet>,
    send_queue: VecDeque<Packet>,
}

/// RxToken for `BufferDevice`.
pub struct BufferRxToken(Packet);

impl RxToken for BufferRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0[..])
    }
}

/// TxToken for `BufferDevice`.
pub struct BufferTxToken<'a>(&'a mut BufferDevice);

impl<'d> TxToken for BufferTxToken<'d> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let tx_headroom = self.0.tx_headroom;
        let mut buffer =
            BytesMut::with_capacity(tx_headroom + len + crate::packet::TAIL_RESERVED_SIZE);
        buffer.resize(tx_headroom + len, 0);
        let result = f(&mut buffer[tx_headroom..]);

        self.0.send_queue.push_back(buffer);

        result
    }
}

impl Device for BufferDevice {
    type RxToken<'a>
        = BufferRxToken
    where
        Self: 'a;
    type TxToken<'a>
        = BufferTxToken<'a>
    where
        Self: 'a;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        self.recv_queue
            .pop_front()
            .map(|p| (BufferRxToken(p), BufferTxToken(self)))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        if self.send_queue.len() < self.max_burst_size {
            Some(BufferTxToken(self))
        } else {
            None
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        self.caps.clone()
    }
}

impl BufferDevice {
    #[allow(dead_code)]
    pub(crate) fn new(caps: DeviceCapabilities) -> BufferDevice {
        Self::with_tx_headroom(caps, 0)
    }

    pub(crate) fn with_tx_headroom(caps: DeviceCapabilities, tx_headroom: usize) -> BufferDevice {
        let max_burst_size = caps.max_burst_size.unwrap_or(DEFAULT_MAX_BURST_SIZE);
        BufferDevice {
            caps,
            max_burst_size,
            tx_headroom,
            recv_queue: VecDeque::with_capacity(max_burst_size),
            send_queue: VecDeque::with_capacity(max_burst_size),
        }
    }
    #[allow(dead_code)]
    pub(crate) fn take_send_queue(&mut self) -> VecDeque<Packet> {
        std::mem::replace(
            &mut self.send_queue,
            VecDeque::with_capacity(self.max_burst_size),
        )
    }
    pub fn pop_outbound_batch(&mut self, out: &mut Vec<BytesMut>, max: usize) -> usize {
        let count = self.send_queue.len().min(max);
        out.extend(self.send_queue.drain(..count));
        count
    }
    #[allow(dead_code)]
    pub(crate) fn push_recv_queue(&mut self, p: impl Iterator<Item = Packet>) {
        self.recv_queue.extend(p.take(self.avaliable_recv_queue()));
    }
    pub fn push_inbound_batch<I>(&mut self, pkts: I) -> usize
    where
        I: IntoIterator<Item = Packet>,
    {
        let avail = self.avaliable_recv_queue();
        let before = self.recv_queue.len();
        self.recv_queue.extend(pkts.into_iter().take(avail));
        self.recv_queue.len() - before
    }
    pub(crate) fn avaliable_recv_queue(&self) -> usize {
        self.max_burst_size.saturating_sub(self.recv_queue.len())
    }
    pub(crate) fn need_wait(&self) -> bool {
        self.recv_queue.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smoltcp::phy::Medium;

    #[test]
    fn buffer_device_batch_push_and_pop() {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = 1380;
        caps.max_burst_size = Some(4);
        let mut dev = BufferDevice::new(caps);

        let pushed = dev.push_inbound_batch((0..6).map(|i| BytesMut::from(&[i as u8][..])));
        assert_eq!(pushed, 4);
        assert_eq!(dev.avaliable_recv_queue(), 0);
        assert!(!dev.need_wait());

        for i in 0..4 {
            let token = dev.transmit(Instant::ZERO).unwrap();
            token.consume(4, |buf| buf.fill(i as u8));
        }
        assert!(dev.transmit(Instant::ZERO).is_none());

        let mut out = Vec::new();
        assert_eq!(dev.pop_outbound_batch(&mut out, 2), 2);
        assert_eq!(out.len(), 2);
        assert_eq!(dev.pop_outbound_batch(&mut out, 8), 2);
        assert_eq!(out.len(), 4);
        assert_eq!(dev.pop_outbound_batch(&mut out, 8), 0);
    }
}
