//! A system-configured accessory. Never configures a gadget, UDC or ADB.
mod worker;

use crate::arrivals::Arrivals;
use openlife_proto::{
    frame::{self, Chunk},
    transport::{Receiver, Sender, Transport},
};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    sync::atomic::{AtomicBool, Ordering},
};
use tokio::sync::{mpsc, oneshot};
use worker::{Interrupt, Worker};

const REQUEST: usize = 16 * 1024;

/// Open one Linux accessory. Both halves reserve SIGUSR1 until dropped.
/// The caller must not change its disposition during this time.
pub struct Accessory(AccessoryRx, AccessoryTx);

// Drop channels first to release workers waiting on a queue before joining.
pub struct AccessoryRx {
    stream: Arrivals,
    _worker: Worker,
}

pub struct AccessoryTx {
    writes: mpsc::Sender<WriteRequest>,
    _worker: Worker,
}

struct WriteRequest {
    frame: Chunk,
    complete: oneshot::Sender<io::Result<()>>,
}

impl Accessory {
    pub fn open() -> io::Result<Self> {
        Self::from_file(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/usb_accessory")?,
        )
    }

    /// Take ownership of an already opened, blocking, full-duplex descriptor.
    pub fn from_file(mut source: File) -> io::Result<Self> {
        let mut sink = source.try_clone()?;
        let signal = Interrupt::reserve()?;
        let (tx, pieces) = mpsc::channel(8);
        let reader = Worker::spawn("accessory-rx", signal.clone(), move |stop| {
            while !stop.load(Ordering::Acquire) {
                let mut data = vec![0; REQUEST];
                let piece = match source.read(&mut data) {
                    Ok(0) => return,
                    Ok(n) => {
                        data.truncate(n);
                        Ok(data)
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                        tracing::debug!("accessory read interrupted: {e}");
                        continue;
                    }
                    Err(e) => Err(e),
                };
                let failed = piece.is_err();
                if let Err(e) = tx.blocking_send(piece) {
                    tracing::debug!("accessory read consumer closed: {e}");
                    return;
                }
                if failed {
                    return;
                }
            }
        })?;
        let rx = AccessoryRx {
            stream: Arrivals {
                pieces,
                pending: Vec::new(),
                at: 0,
            },
            _worker: reader,
        };
        let (writes, mut requests) = mpsc::channel::<WriteRequest>(1);
        let writer = Worker::spawn("accessory-tx", signal, move |stop| {
            while let Some(request) = requests.blocking_recv() {
                let result = write_frame(&mut sink, &request.frame, stop);
                let failed = result.is_err();
                if let Err(result) = request.complete.send(result) {
                    tracing::debug!("accessory write waiter cancelled: {result:?}");
                }
                if failed {
                    return;
                }
            }
        })?;
        Ok(Self(
            rx,
            AccessoryTx {
                writes,
                _worker: writer,
            },
        ))
    }
}

fn write_frame(file: &mut File, frame: &Chunk, stop: &AtomicBool) -> io::Result<()> {
    let header = frame::outer_head(frame.channel, frame.body.len());
    for mut bytes in [&header[..], &frame.body] {
        while !bytes.is_empty() {
            if stop.load(Ordering::Acquire) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            match file.write(&bytes[..bytes.len().min(REQUEST)]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => bytes = &bytes[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    tracing::debug!("accessory write interrupted: {e}")
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

impl Transport for Accessory {
    type Rx = AccessoryRx;
    type Tx = AccessoryTx;

    fn split(self) -> (Self::Rx, Self::Tx) {
        (self.0, self.1)
    }
}

impl Receiver for AccessoryRx {
    async fn recv(&mut self) -> io::Result<Option<Chunk>> {
        frame::read_chunk(&mut self.stream).await
    }
}

impl Sender for AccessoryTx {
    async fn send(&mut self, frame: Chunk) -> io::Result<()> {
        frame::validate_inner(frame.channel, &frame.body)?;
        let (complete, done) = oneshot::channel();
        self.writes
            .send(WriteRequest { frame, complete })
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        done.await.map_err(|_| io::ErrorKind::BrokenPipe)?
    }

    async fn send_confirmed(&mut self, frame: Chunk) -> io::Result<()> {
        // The worker completes send only after write_frame returns.
        self.send(frame).await
    }
}
