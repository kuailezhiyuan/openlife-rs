use crate::{events::Record, Diagnostics, Mode, Observer, Role};
use openlife_proto::{
    frame,
    transport::{Receiver, Sender, Transport, WriteCompletion},
    Chunk,
};
use serde_json::json;
use std::{
    io,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Instant,
};
#[derive(Default)]
pub(crate) struct Stats {
    tx: AtomicU64,
    rx: AtomicU64,
    tx_bytes: AtomicU64,
    rx_bytes: AtomicU64,
    media: AtomicU64,
    write_ns: AtomicU64,
    max_ns: AtomicU64,
    video_ns: AtomicU64,
}
impl Stats {
    pub(crate) fn status(&self, mode: Mode) -> serde_json::Value {
        let read = |v: &AtomicU64| v.load(Ordering::Relaxed);
        json!({
            "mode": match mode { Mode::Usb => "usb", Mode::Tcp => "tcp" },
            "sent": read(&self.tx),
            "received": read(&self.rx),
            "tx_frames": read(&self.tx),
            "rx_frames": read(&self.rx),
            "tx_bytes": read(&self.tx_bytes),
            "rx_bytes": read(&self.rx_bytes),
            "media_frames": read(&self.media),
            "write_ms": read(&self.write_ns) / 1_000_000,
            "max_write_ms": read(&self.max_ns) / 1_000_000,
            "video_write_ms": read(&self.video_ns) / 1_000_000,
        })
    }
}
#[derive(Clone)]
struct Trace {
    d: Diagnostics,
    mode: Mode,
    observer: Arc<dyn Observer>,
}

pub(crate) struct Observed<T> {
    inner: T,
    trace: Trace,
}

impl<T> Observed<T> {
    pub(crate) fn new(inner: T, d: Diagnostics, mode: Mode, observer: impl Observer) -> Self {
        Self {
            inner,
            trace: Trace {
                d,
                mode,
                observer: Arc::new(observer),
            },
        }
    }
}

impl<T: Transport> Transport for Observed<T> {
    type Rx = Observed<T::Rx>;
    type Tx = Observed<T::Tx>;
    fn split(self) -> (Self::Rx, Self::Tx) {
        let (rx, tx) = self.inner.split();
        (
            Observed {
                inner: rx,
                trace: self.trace.clone(),
            },
            Observed {
                inner: tx,
                trace: self.trace,
            },
        )
    }
}

impl<R: Receiver> Receiver for Observed<R> {
    async fn recv(&mut self) -> io::Result<Option<Chunk>> {
        let chunk = self.inner.recv().await?;
        if let Some(c) = &chunk {
            let stats = &self.trace.d.stats;
            stats.rx.fetch_add(1, Ordering::Relaxed);
            stats
                .rx_bytes
                .fetch_add(c.body.len() as u64, Ordering::Relaxed);
            let d = &self.trace.d;
            let o = self.trace.observer.as_ref();
            let r = Record::new(c, d.role == Role::Hu, false, o);
            r.emit(d, o, "received");
        }
        Ok(chunk)
    }
}

struct Write {
    start: Instant,
    channel: u32,
    len: u64,
    record: Record,
}
impl Write {
    fn new(c: &Chunk, t: &Trace) -> Self {
        let record = Record::new(c, t.d.role == Role::Md, true, t.observer.as_ref());
        Self {
            start: Instant::now(),
            channel: c.channel,
            len: c.body.len() as u64,
            record,
        }
    }
    fn complete(self, t: &Trace, confirmed: bool) {
        let stats = &t.d.stats;
        let ns = self.start.elapsed().as_nanos() as u64;
        stats.tx.fetch_add(1, Ordering::Relaxed);
        stats.tx_bytes.fetch_add(self.len, Ordering::Relaxed);
        stats.write_ns.fetch_add(ns, Ordering::Relaxed);
        stats.max_ns.fetch_max(ns, Ordering::Relaxed);
        if self.channel == frame::VIDEO {
            stats.video_ns.fetch_add(ns, Ordering::Relaxed);
        }
        if self.channel == frame::MEDIA {
            stats.media.fetch_add(1, Ordering::Relaxed);
        }
        let stage = if confirmed || t.mode == Mode::Usb {
            "written"
        } else {
            "socket_queued"
        };
        if let Some(id) = &self.record.probe {
            t.observer.probe_written(id);
        }
        self.record.emit(&t.d, t.observer.as_ref(), stage);
    }
}
impl<W: Sender> Sender for Observed<W> {
    async fn send(&mut self, c: Chunk) -> io::Result<()> {
        let write = Write::new(&c, &self.trace);
        let confirm = write.record.probe.is_some();
        if confirm {
            self.inner.send_confirmed(c).await?;
        } else {
            self.inner.send(c).await?;
        }
        write.complete(&self.trace, confirm);
        Ok(())
    }
    async fn send_confirmed(&mut self, c: Chunk) -> io::Result<()> {
        let write = Write::new(&c, &self.trace);
        self.inner.send_confirmed(c).await?;
        write.complete(&self.trace, true);
        Ok(())
    }
    async fn start_confirmed(&mut self, c: Chunk) -> io::Result<WriteCompletion> {
        let write = Write::new(&c, &self.trace);
        let mut done = self.inner.start_confirmed(c).await?;
        // Serial transports already wrote the frame. Account for it even if
        // the caller defers or drops the returned completion.
        use std::task::{Context, Poll, Waker};
        if let Poll::Ready(result) = done.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            if result.is_ok() {
                write.complete(&self.trace, true);
            }
            return Ok(Box::pin(std::future::ready(result)));
        }
        let t = self.trace.clone();
        Ok(Box::pin(async move {
            done.await?;
            write.complete(&t, true);
            Ok(())
        }))
    }
}
