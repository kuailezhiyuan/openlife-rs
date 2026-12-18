use super::aoa;
use openlife_proto::{
    frame::{self, Chunk},
    transport::{Multiplexed, Sender, Transport},
};
use rusb::{DeviceHandle, GlobalContext};
use std::{
    io::{self, Cursor},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::{ready, Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::{mpsc, oneshot},
};

fn map_rusb_error(err: rusb::Error) -> io::Error {
    match err {
        rusb::Error::Timeout => io::Error::new(io::ErrorKind::TimedOut, err),
        rusb::Error::Interrupted => io::Error::new(io::ErrorKind::Interrupted, err),
        other => io::Error::other(other),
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
    Bulk(read, write, move |w: &mut W, healthy: bool| {
        if exit_on_close && healthy {
            let _ = write_all_bytes(w, &aoa::EXIT_FRAME);
        }
    })
}

pub(super) fn transport(
    handle: DeviceHandle<GlobalContext>,
    interface: u8,
    input: u8,
    output: u8,
    exit_on_close: bool,
    reset_on_close: bool,
) -> impl Transport {
    let reader = Arc::new(handle);
    let writer = reader.clone();
    let closer = reader.clone();
    let stop_rx = Arc::new(AtomicBool::new(false));
    let stop_tx = stop_rx.clone();
    Bulk(
        move |buf: &mut [u8]| {
            if stop_rx.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "USB transport closing",
                ));
            }
            reader
                .read_bulk(input, buf, Duration::from_millis(100))
                .map_err(map_rusb_error)
        },
        move |buf: &[u8]| {
            writer
                .write_bulk(output, buf, Duration::from_millis(500))
                .map_err(map_rusb_error)
        },
        move |w: &mut _, healthy: bool| {
            stop_tx.store(true, Ordering::Release);
            if exit_on_close && healthy {
                let _ = write_all_bytes(w, &aoa::EXIT_FRAME);
            }
            if reset_on_close {
                // Wait briefly for any in-flight 100ms bulk read to observe `stop_tx` and release
                // the interface cleanly before issuing a USB port reset.
                let deadline = Instant::now() + Duration::from_millis(150);
                loop {
                    match closer.release_interface(interface) {
                        Ok(()) => break,
                        Err(rusb::Error::Busy) if Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        Err(err) => {
                            tracing::debug!("USB release_interface({interface}) ignored: {err}");
                            break;
                        }
                    }
                }
                if let Err(err) = closer.reset() {
                    tracing::debug!("USB reset on close ignored: {err}");
                }
            }
        },
    )
}

struct Bulk<R, W, C>(R, W, C);
struct Input {
    pieces: mpsc::Receiver<io::Result<Vec<u8>>>,
    pending: Cursor<Vec<u8>>,
}
struct Output(mpsc::Sender<Request>);
struct Request {
    chunk: Chunk,
    done: oneshot::Sender<io::Result<()>>,
}

impl<R, W, C> Transport for Bulk<R, W, C>
where
    R: FnMut(&mut [u8]) -> io::Result<usize> + Send + 'static,
    W: FnMut(&[u8]) -> io::Result<usize> + Send + 'static,
    C: FnOnce(&mut W, bool) + Send + 'static,
{
    type Rx = Multiplexed<Input>;
    type Tx = Output;

    fn split(self) -> (Self::Rx, Self::Tx) {
        let Bulk(mut read, mut write, on_close) = self;
        let (incoming, pieces) = mpsc::channel(8);
        tokio::task::spawn_blocking(move || {
            let mut buf = vec![0; 64 * 1024];
            while !incoming.is_closed() {
                let piece = match read(&mut buf) {
                    Ok(0) => continue, // A zero-length USB packet is not EOF.
                    Ok(n) => Ok(buf[..n].to_vec()),
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::TimedOut
                                | io::ErrorKind::WouldBlock
                                | io::ErrorKind::Interrupted
                        ) =>
                    {
                        tracing::trace!("USB bulk read idle: {e}");
                        continue;
                    }
                    Err(e) => Err(e),
                };
                let failed = piece.is_err();
                if let Err(e) = incoming.blocking_send(piece) {
                    tracing::debug!("USB reader closed: {e}, error={:?}", e.0.as_ref().err());
                    return;
                }
                if failed {
                    return;
                }
            }
        });
        let (writes, mut requests) = mpsc::channel::<Request>(1);
        tokio::task::spawn_blocking(move || {
            let mut healthy = true;
            while let Some(request) = requests.blocking_recv() {
                let mut timeouts = 0u8;
                let result = write_frame(&request.chunk, |bytes| loop {
                    if requests.is_closed() {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "USB writer shutting down",
                        ));
                    }
                    match write(bytes) {
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::TimedOut
                                    | io::ErrorKind::WouldBlock
                                    | io::ErrorKind::Interrupted
                            ) && timeouts < 9 =>
                        {
                            timeouts += 1;
                            continue;
                        }
                        other => return other,
                    }
                });
                let failed = result.is_err();
                if let Err(result) = request.done.send(result) {
                    tracing::debug!("USB write waiter cancelled: {result:?}");
                }
                if failed {
                    healthy = false;
                    break;
                }
            }
            on_close(&mut write, healthy);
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

fn write_all_bytes(
    mut write: impl FnMut(&[u8]) -> io::Result<usize>,
    mut bytes: &[u8],
) -> io::Result<()> {
    while !bytes.is_empty() {
        let n = write(bytes)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[n..];
    }
    Ok(())
}

fn write_frame(chunk: &Chunk, mut write: impl FnMut(&[u8]) -> io::Result<usize>) -> io::Result<()> {
    // CarLife over Android `/dev/usb_accessory` reads the 8-byte AOA header and
    // the message payload with two separate `InputStream.read()` calls; since
    // `f_accessory` delivers one USB bulk URB per read, merging header + body
    // into one transfer drops or misaligns the payload on the phone.
    let header = frame::outer_head(chunk.channel, chunk.body.len());
    for mut bytes in [&header[..], &chunk.body] {
        while !bytes.is_empty() {
            let n = write(&bytes[..bytes.len().min(16 * 1024)])?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[n..];
        }
    }
    Ok(())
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
mod tests;
