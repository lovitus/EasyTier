use std::{
    any::Any,
    pin::Pin,
    sync::{Arc, Mutex},
};

use crate::proto::common::TunnelInfo;

use super::{DatagramBypassSink, Tunnel, ZCPacketSink, ZCPacketStream};

pub struct TunnelWrapper<R, W> {
    reader: Arc<Mutex<Option<R>>>,
    writer: Arc<Mutex<Option<W>>>,
    info: Option<TunnelInfo>,
    flush_notifier: Option<Arc<tokio::sync::Notify>>,
    bypass_sink: Arc<Mutex<Option<DatagramBypassSink>>>,
    _associate_data: Option<Box<dyn Any + Send + 'static>>,
}

impl<R, W> TunnelWrapper<R, W> {
    pub fn new(reader: R, writer: W, info: Option<TunnelInfo>) -> Self {
        Self::new_with_associate_data(reader, writer, info, None)
    }

    pub fn new_with_associate_data(
        reader: R,
        writer: W,
        info: Option<TunnelInfo>,
        associate_data: Option<Box<dyn Any + Send + 'static>>,
    ) -> Self {
        Self {
            reader: Arc::new(Mutex::new(Some(reader))),
            writer: Arc::new(Mutex::new(Some(writer))),
            info,
            flush_notifier: None,
            bypass_sink: Arc::new(Mutex::new(None)),
            _associate_data: associate_data,
        }
    }

    pub fn with_flush_notifier(mut self, flush_notifier: Arc<tokio::sync::Notify>) -> Self {
        self.flush_notifier = Some(flush_notifier);
        self
    }

    pub fn with_bypass_sink(self, bypass: DatagramBypassSink) -> Self {
        *self.bypass_sink.lock().unwrap() = Some(bypass);
        self
    }
}

impl<R, W> Tunnel for TunnelWrapper<R, W>
where
    R: ZCPacketStream + Send + 'static,
    W: ZCPacketSink + Send + 'static,
{
    fn split(&self) -> (Pin<Box<dyn ZCPacketStream>>, Pin<Box<dyn ZCPacketSink>>) {
        let reader = self.reader.lock().unwrap().take().unwrap();
        let writer = self.writer.lock().unwrap().take().unwrap();
        (Box::pin(reader), Box::pin(writer))
    }

    fn info(&self) -> Option<TunnelInfo> {
        self.info.clone()
    }

    fn control_flush_notifier(&self) -> Option<Arc<tokio::sync::Notify>> {
        self.flush_notifier.clone()
    }

    fn datagram_bypass_sink(&self) -> Option<DatagramBypassSink> {
        self.bypass_sink.lock().unwrap().take()
    }
}
