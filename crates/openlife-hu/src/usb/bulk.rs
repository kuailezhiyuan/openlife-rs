use openlife_proto::{
    frame::{self, Chunk},
    transport::{Multiplexed, Sender, Transport},
};
use rusb::{DeviceHandle, GlobalContext};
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

pub(super) fn transport(
    handle: DeviceHandle<GlobalContext>,
    input: u8,
    output: u8,
) -> impl Transport {
    let reader = Arc::new(handle);
    let writer = reader.clone();
    Bulk(
        move |buf: &mut [u8]| reader.read_bulk(input, buf, Duration::from_millis(100)),
        move |buf: &[u8]| writer.write_bulk(output, buf, Duration::from_millis(500)),
    )
}

struct Bulk<R, W>(R, W);
struct Input {
    pieces: mpsc::Receiver<io::Result<Vec<u8>>>,
    pending: Cursor<Vec<u8>>,
}
struct Output(mpsc::Sender<Request>);
struct Request {
    chunk: Chunk,
    done: oneshot::Sender<io::Result<()>>,
}

impl<R, W> Transport for Bulk<R, W>
where
    R: FnMut(&mut [u8]) -> rusb::Result<usize> + Send + 'static,
    W: FnMut(&[u8]) -> rusb::Result<usize> + Send + 'static,
{
    type Rx = Multiplexed<Input>;
    type Tx = Output;

    fn split(self) -> (Self::Rx, Self::Tx) {
        let Bulk(mut read, mut write) = self;
        let (incoming, pieces) = mpsc::channel(8);
        tokio::task::spawn_blocking(move || {
            let mut buf = vec![0; 64 * 1024];
            while !incoming.is_closed() {
                let piece = match read(&mut buf) {
                    Ok(0) => continue, // A zero-length USB packet is not EOF.
                    Ok(n) => Ok(buf[..n].to_vec()),
                    Err(e @ rusb::Error::Timeout) => {
                        tracing::trace!("USB bulk read idle: {e}");
                        continue;
                    }
                    Err(e) => Err(io::Error::other(e)),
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
            let mut scratch = vec![0u8; 16 * 1024];
            while let Some(request) = requests.blocking_recv() {
                let mut timeouts = 0u8;
                let result = write_frame(&request.chunk, &mut scratch, |bytes| loop {
                    if requests.is_closed() {
                        return Err(rusb::Error::Interrupted);
                    }
                    match write(bytes) {
                        Err(rusb::Error::Timeout) if timeouts < 9 => {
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
                    return;
                }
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

fn write_frame(
    chunk: &Chunk,
    scratch: &mut [u8],
    mut write: impl FnMut(&[u8]) -> rusb::Result<usize>,
) -> io::Result<()> {
    let header = frame::outer_head(chunk.channel, chunk.body.len());
    let total = header.len() + chunk.body.len();
    if total <= scratch.len() {
        scratch[..header.len()].copy_from_slice(&header);
        scratch[header.len()..total].copy_from_slice(&chunk.body);
        let mut bytes = &scratch[..total];
        while !bytes.is_empty() {
            let n = write(bytes).map_err(io::Error::other)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[n..];
        }
        return Ok(());
    }
    for mut bytes in [&header[..], &chunk.body] {
        while !bytes.is_empty() {
            let n = write(&bytes[..bytes.len().min(16 * 1024)]).map_err(io::Error::other)?;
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
