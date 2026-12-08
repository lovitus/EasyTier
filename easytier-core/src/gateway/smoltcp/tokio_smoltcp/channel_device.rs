use bytes::BytesMut;
use futures::{Sink, Stream};
use smoltcp::phy::DeviceCapabilities;
use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::sync::mpsc::{Receiver, Sender, channel, error::TrySendError};
use tokio_util::sync::{PollSendError, PollSender};

use super::device::{AsyncDevice, Packet};

#[cfg(not(any(target_arch = "wasm32", target_pointer_width = "32")))]
pub const DEFAULT_CHANNEL_CAPACITY: usize = 4096;
#[cfg(any(target_arch = "wasm32", target_pointer_width = "32"))]
pub const DEFAULT_CHANNEL_CAPACITY: usize = 2048;

/// A device that send and receive packets using a channel.
pub struct ChannelDevice {
    recv: Receiver<io::Result<BytesMut>>,
    tx: Sender<BytesMut>,
    send: PollSender<BytesMut>,
    caps: DeviceCapabilities,
    packet_cap: usize,
}

pub type ChannelDeviceNewRet = (
    ChannelDevice,
    Sender<io::Result<BytesMut>>,
    Receiver<BytesMut>,
);

impl ChannelDevice {
    /// Make a new `ChannelDevice` with the default bounded channel capacity.
    ///
    /// The `caps` is used to determine the device capabilities. `DeviceCapabilities::max_transmission_unit` must be set.
    pub fn new(caps: DeviceCapabilities) -> ChannelDeviceNewRet {
        Self::new_with_capacity(caps, DEFAULT_CHANNEL_CAPACITY)
    }

    /// Make a new `ChannelDevice` with an explicit bounded channel capacity.
    pub fn new_with_capacity(caps: DeviceCapabilities, packet_cap: usize) -> ChannelDeviceNewRet {
        let packet_cap = packet_cap.max(1);
        let (tx1, rx1) = channel(packet_cap);
        let (tx2, rx2) = channel(packet_cap);
        (
            ChannelDevice {
                tx: tx1.clone(),
                send: PollSender::new(tx1),
                recv: rx2,
                caps,
                packet_cap,
            },
            tx2,
            rx1,
        )
    }

    #[allow(dead_code)]
    pub fn capacity(&self) -> usize {
        self.packet_cap
    }
}

impl Stream for ChannelDevice {
    type Item = io::Result<BytesMut>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.recv.poll_recv(cx)
    }
}

fn map_err(e: PollSendError<BytesMut>) -> io::Error {
    io::Error::other(e)
}

impl Sink<BytesMut> for ChannelDevice {
    type Error = io::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.send.poll_reserve(cx).map_err(map_err)
    }

    fn start_send(mut self: Pin<&mut Self>, item: BytesMut) -> Result<(), Self::Error> {
        self.send.send_item(item).map_err(map_err)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.send.poll_reserve(cx).map_err(map_err)
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncDevice for ChannelDevice {
    fn capabilities(&self) -> &DeviceCapabilities {
        &self.caps
    }

    fn recv_batch(
        &mut self,
        out: &mut Vec<io::Result<Packet>>,
        max: usize,
    ) -> impl Future<Output = usize> + Send {
        self.recv.recv_many(out, max)
    }

    fn try_recv_batch(&mut self, out: &mut Vec<io::Result<Packet>>, max: usize) -> usize {
        let mut count = 0;
        while count < max {
            match self.recv.try_recv() {
                Ok(item) => {
                    out.push(item);
                    count += 1;
                }
                Err(_) => break,
            }
        }
        count
    }

    #[allow(clippy::manual_async_fn)]
    fn send_batch(
        &mut self,
        packets: &mut Vec<Packet>,
    ) -> impl Future<Output = io::Result<()>> + Send {
        async move {
            if packets.is_empty() {
                return Ok(());
            }
            for pkt in packets.drain(..) {
                match self.tx.try_send(pkt) {
                    Ok(()) => {}
                    Err(TrySendError::Full(pkt)) => {
                        self.tx
                            .send(pkt)
                            .await
                            .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e))?;
                    }
                    Err(TrySendError::Closed(_)) => {
                        return Err(io::Error::new(io::ErrorKind::BrokenPipe, "channel closed"));
                    }
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smoltcp::phy::Medium;

    #[tokio::test]
    async fn channel_device_batch_send_and_recv() {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = 1380;

        let (mut dev, ingress, mut egress) = ChannelDevice::new_with_capacity(caps, 8);
        assert_eq!(dev.capacity(), 8);

        for i in 0..4u8 {
            ingress.send(Ok(BytesMut::from(&[i][..]))).await.unwrap();
        }
        let mut in_batch = Vec::new();
        let n = dev.recv_batch(&mut in_batch, 16).await;
        assert_eq!(n, 4);
        assert_eq!(in_batch.len(), 4);

        let mut out_batch = (0..3u8).map(|i| BytesMut::from(&[i + 10][..])).collect();
        dev.send_batch(&mut out_batch).await.unwrap();
        assert!(out_batch.is_empty());

        let mut drained = Vec::new();
        assert_eq!(egress.recv_many(&mut drained, 8).await, 3);
        assert_eq!(drained[0].as_ref(), &[10]);
        assert_eq!(drained[2].as_ref(), &[12]);
    }
}
