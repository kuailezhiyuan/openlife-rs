use crate::aoa;
use nusb::{
    transfer::{Buffer, Bulk as BulkEp, In, Out, TransferError},
    Device, Endpoint, Interface, MaybeFuture,
};
use openlife_proto::{
    frame::{self, Chunk},
    transport::{Multiplexed, Receiver, Sender, Transport},
};
use std::{
    io::{self, Cursor},
    pin::Pin,
    sync::Arc,
    task::{ready, Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::{mpsc, oneshot},
};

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
        let channel = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
        let length = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
        let head_len = frame::head_len(channel);
        if !(frame::CMD..=frame::VEHICLE).contains(&channel)
            || length < head_len
            || length as u32 > frame::MAX_MESSAGE
            || (length - head_len) as u32 > frame::max_body(channel)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("channel {channel:#x} with a length of {length}"),
            ));
        }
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

/// Build a [`Transport`] over raw USB AOA bulk read/write functions (for embedded / Android FD).
///
/// `read` and `write` should surface transient USB timeouts as [`io::ErrorKind::TimedOut`],
/// [`io::ErrorKind::WouldBlock`], or [`io::ErrorKind::Interrupted`]. When `exit_on_close` is
/// `true`, dropping the sender writes the 8-byte AOA exit frame (`0xFFFF_FFFF`, length `0`) so the
/// mobile device leaves accessory mode cleanly.
pub fn aoa_transport<R, W>(read: R, write: W, exit_on_close: bool) -> impl Transport
where
    R: FnMut(&mut [u8]) -> io::Result<usize> + Send + 'static,
    W: FnMut(&[u8]) -> io::Result<usize> + Send + 'static,
{
    BlockingBulk(read, write, exit_on_close)
}

struct BlockingBulk<R, W>(R, W, bool);
struct Input {
    pieces: mpsc::Receiver<io::Result<Vec<u8>>>,
    pending: Cursor<Vec<u8>>,
}
struct Output(mpsc::Sender<Request>);
struct Request {
    chunk: Chunk,
    done: oneshot::Sender<io::Result<()>>,
}

impl<R, W> Transport for BlockingBulk<R, W>
where
    R: FnMut(&mut [u8]) -> io::Result<usize> + Send + 'static,
    W: FnMut(&[u8]) -> io::Result<usize> + Send + 'static,
{
    type Rx = Multiplexed<Input>;
    type Tx = Output;

    fn split(self) -> (Self::Rx, Self::Tx) {
        let BlockingBulk(mut read, mut write, exit_on_close) = self;
        let (incoming, pieces) = mpsc::channel(8);
        tokio::task::spawn_blocking(move || {
            let mut buf = vec![0; 64 * 1024];
            while !incoming.is_closed() {
                let piece = match read(&mut buf) {
                    Ok(0) => continue,
                    Ok(n) => Ok(buf[..n].to_vec()),
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::TimedOut
                                | io::ErrorKind::WouldBlock
                                | io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(e) => Err(e),
                };
                let failed = piece.is_err();
                if incoming.blocking_send(piece).is_err() || failed {
                    break;
                }
            }
        });
        let (writes, mut requests) = mpsc::channel::<Request>(1);
        tokio::task::spawn_blocking(move || {
            let mut healthy = true;
            while let Some(request) = requests.blocking_recv() {
                let header = frame::outer_head(request.chunk.channel, request.chunk.body.len());
                let result = [&header[..], &request.chunk.body]
                    .into_iter()
                    .try_for_each(|bytes| write_all(&mut write, bytes));
                let failed = result.is_err();
                let _ = request.done.send(result);
                if failed {
                    healthy = false;
                    break;
                }
            }
            if exit_on_close && healthy {
                let _ = write_all(&mut write, &aoa::EXIT_FRAME);
            }
        });
        (
            Multiplexed(Input {
                pieces,
                pending: Cursor::default(),
            }),
            Output(writes),
        )
    }
}

fn write_all(
    mut write: impl FnMut(&[u8]) -> io::Result<usize>,
    mut bytes: &[u8],
) -> io::Result<()> {
    while !bytes.is_empty() {
        let n = write(&bytes[..bytes.len().min(MAX_WRITE_TRANSFER)])?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[n..];
    }
    Ok(())
}

impl AsyncRead for Input {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() > 0 && self.pending.position() as usize == self.pending.get_ref().len() {
            let Some(piece) = ready!(self.pieces.poll_recv(cx)) else {
                return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
            };
            self.pending = Cursor::new(piece?);
        }
        Pin::new(&mut self.pending).poll_read(cx, buf)
    }
}

impl Sender for Output {
    async fn send(&mut self, chunk: Chunk) -> io::Result<()> {
        frame::validate_inner(chunk.channel, &chunk.body)?;
        let (done, completion) = oneshot::channel();
        self.0
            .send(Request { chunk, done })
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        completion.await.map_err(|_| io::ErrorKind::BrokenPipe)?
    }

    async fn send_confirmed(&mut self, chunk: Chunk) -> io::Result<()> {
        self.send(chunk).await
    }
}

#[cfg(test)]
#[path = "../../tests/unit/host_transport.rs"]
mod tests;
