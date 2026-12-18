use crate::aoa;
use nusb::{
    transfer::{Buffer, Bulk as BulkEp, In, Out, TransferError},
    Device, Endpoint, Interface, MaybeFuture,
};
use openlife_proto::{
    frame::{self, Chunk},
    transport::{Receiver, Sender, Transport},
};
use std::{io, sync::Arc, time::Duration};

const MAX_WRITE_TRANSFER: usize = 16 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

fn map_transfer_error(err: TransferError) -> io::Error {
    match err {
        TransferError::Cancelled => io::Error::new(io::ErrorKind::TimedOut, err),
        TransferError::Disconnected => io::Error::new(io::ErrorKind::ConnectionAborted, err),
        other => other.into(),
    }
}

struct HostCleanup {
    device: Device,
    interface: Option<Interface>,
    reset_on_close: bool,
}

impl Drop for HostCleanup {
    fn drop(&mut self) {
        // Release the claimed interface before issuing a USB device reset.
        drop(self.interface.take());
        if self.reset_on_close {
            if let Err(err) = self.device.reset().wait() {
                tracing::debug!("USB reset on close ignored: {err}");
            }
        }
    }
}

struct HostTransport {
    rx: HostRx,
    tx: HostTx,
}

impl Transport for HostTransport {
    type Rx = HostRx;
    type Tx = HostTx;

    fn split(self) -> (Self::Rx, Self::Tx) {
        (self.rx, self.tx)
    }
}

struct HostRx {
    ep: Endpoint<BulkEp, In>,
    buf: Option<Buffer>,
    pos: usize,
    len: usize,
    _cleanup: Arc<HostCleanup>,
}

impl Drop for HostRx {
    fn drop(&mut self) {
        self.ep.cancel_all();
    }
}

impl HostRx {
    async fn read_exact(&mut self, mut dst: &mut [u8]) -> io::Result<()> {
        while !dst.is_empty() {
            if self.pos == self.len {
                if self.ep.pending() == 0 {
                    let mut buf = self
                        .buf
                        .take()
                        .unwrap_or_else(|| self.ep.allocate(64 * 1024));
                    buf.clear();
                    buf.set_requested_len(64 * 1024);
                    self.ep.submit(buf);
                }
                let completion = self.ep.next_complete().await;
                self.len = completion.actual_len;
                self.pos = 0;
                let status = completion.status;
                self.buf = Some(completion.buffer);
                if self.len == 0 {
                    match status {
                        Ok(()) | Err(TransferError::Cancelled) => continue,
                        Err(err) => return Err(map_transfer_error(err)),
                    }
                }
            }
            let buf = self.buf.as_ref().expect("rx buffer present");
            let take = dst.len().min(self.len - self.pos);
            dst[..take].copy_from_slice(&buf[self.pos..self.pos + take]);
            self.pos += take;
            dst = &mut dst[take..];
        }
        Ok(())
    }
}

impl Receiver for HostRx {
    async fn recv(&mut self) -> io::Result<Option<Chunk>> {
        let mut head = [0u8; frame::OUTER_HEAD];
        self.read_exact(&mut head).await?;
        let (channel, length) = frame::parse_outer_head(&head)?;
        let mut body = vec![0u8; length];
        self.read_exact(&mut body).await?;
        Ok(Some(Chunk { channel, body }))
    }
}

struct HostTx {
    ep: Endpoint<BulkEp, Out>,
    buf: Option<Buffer>,
    exit_on_close: bool,
    healthy: bool,
    _cleanup: Arc<HostCleanup>,
}

impl HostTx {
    async fn write_slice(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let chunk = &bytes[..bytes.len().min(MAX_WRITE_TRANSFER)];
            let mut buf = self
                .buf
                .take()
                .unwrap_or_else(|| self.ep.allocate(MAX_WRITE_TRANSFER));
            if buf.capacity() < chunk.len() {
                buf = Buffer::new(chunk.len());
            }
            buf.clear();
            buf.extend_from_slice(chunk);
            self.ep.submit(buf);
            let n = match tokio::time::timeout(WRITE_TIMEOUT, self.ep.next_complete()).await {
                Ok(completion) => {
                    let n = completion.actual_len;
                    let status = completion.status;
                    self.buf = Some(completion.buffer);
                    if n > 0 {
                        n
                    } else {
                        status.map(|()| 0).map_err(map_transfer_error)?
                    }
                }
                Err(_) => {
                    self.ep.cancel_all();
                    let completion = self.ep.next_complete().await;
                    self.buf = Some(completion.buffer);
                    return Err(io::Error::from(io::ErrorKind::TimedOut));
                }
            };
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[n..];
        }
        Ok(())
    }
}

impl Sender for HostTx {
    async fn send(&mut self, chunk: Chunk) -> io::Result<()> {
        frame::validate_inner(chunk.channel, &chunk.body)?;
        // CarLife over `/dev/usb_accessory` reads the 8-byte AOA header and payload with
        // separate `read()` calls; merging them into one URB desyncs mobile framing.
        let header = frame::outer_head(chunk.channel, chunk.body.len());
        let res = async {
            self.write_slice(&header).await?;
            self.write_slice(&chunk.body).await
        }
        .await;
        if res.is_err() {
            self.healthy = false;
        }
        res
    }

    async fn send_confirmed(&mut self, chunk: Chunk) -> io::Result<()> {
        self.send(chunk).await
    }
}

impl Drop for HostTx {
    fn drop(&mut self) {
        if self.exit_on_close && self.healthy && self.ep.pending() == 0 {
            let mut buf = self
                .buf
                .take()
                .unwrap_or_else(|| self.ep.allocate(aoa::EXIT_FRAME.len()));
            buf.clear();
            buf.extend_from_slice(&aoa::EXIT_FRAME);
            let _ = self.ep.transfer_blocking(buf, Duration::from_millis(200));
        }
    }
}

pub(super) fn nusb_transport(
    device: Device,
    interface: Interface,
    ep_in: Endpoint<BulkEp, In>,
    ep_out: Endpoint<BulkEp, Out>,
    exit_on_close: bool,
    reset_on_close: bool,
) -> impl Transport {
    let cleanup = Arc::new(HostCleanup {
        device,
        interface: Some(interface),
        reset_on_close,
    });
    HostTransport {
        rx: HostRx {
            ep: ep_in,
            buf: None,
            pos: 0,
            len: 0,
            _cleanup: cleanup.clone(),
        },
        tx: HostTx {
            ep: ep_out,
            buf: None,
            exit_on_close,
            healthy: true,
            _cleanup: cleanup,
        },
    }
}

#[cfg(test)]
#[path = "../../tests/unit/host_transport.rs"]
mod tests;
