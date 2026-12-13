//! A connection carries complete inner messages. Only the backend knows
//! whether channels share one byte stream or use independent sockets.

use crate::frame::{self, Chunk};
use std::{future::Future, io, pin::Pin};
use tokio::io::{self as aio, AsyncRead, AsyncWrite};

pub trait Transport {
    type Rx: Receiver;
    type Tx: Sender;

    fn split(self) -> (Self::Rx, Self::Tx);
}

pub trait Receiver: Send + 'static {
    /// None marks a clean disconnect. Discard the connection on error.
    fn recv(&mut self) -> impl Future<Output = io::Result<Option<Chunk>>> + Send;
}

/// Local completion of a frame already accepted in channel order. Dropping
/// this waiter cannot retract the write or leave a partial frame on a live lane.
pub type WriteCompletion = Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'static>>;

pub trait Sender: Send + 'static {
    /// Accept one complete inner message, in order within its channel.
    /// A saturated video lane may reject a whole frame with WouldBlock.
    fn send(&mut self, chunk: Chunk) -> impl Future<Output = io::Result<()>> + Send;

    /// Complete the local write of the entire frame, without waiting for a
    /// peer acknowledgement. Queue admission alone cannot satisfy this.
    /// Backends without this guarantee reject the frame without sending it.
    fn send_confirmed(&mut self, _chunk: Chunk) -> impl Future<Output = io::Result<()>> + Send {
        std::future::ready(Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "transport cannot confirm local frame writes",
        )))
    }

    /// Accept a confirmed write and release the sender while it finishes.
    /// Independent writers can return a pending completion. Serial backends
    /// finish inline so no other frame can interrupt the write.
    fn start_confirmed(
        &mut self,
        chunk: Chunk,
    ) -> impl Future<Output = io::Result<WriteCompletion>> + Send {
        async move {
            self.send_confirmed(chunk).await?;
            Ok(Box::pin(std::future::ready(Ok(()))) as WriteCompletion)
        }
    }
}

/// One duplex byte stream with the eight-byte USB channel envelope.
/// Also useful with tokio::io::duplex for in-memory peers.
pub struct Multiplexed<S>(pub S);

impl<S: AsyncRead + AsyncWrite + Send + Unpin + 'static> Transport for Multiplexed<S> {
    type Rx = Multiplexed<aio::ReadHalf<S>>;
    type Tx = Multiplexed<aio::WriteHalf<S>>;

    fn split(self) -> (Self::Rx, Self::Tx) {
        let (rx, tx) = aio::split(self.0);
        (Multiplexed(rx), Multiplexed(tx))
    }
}

impl<R: AsyncRead + Send + Unpin + 'static> Receiver for Multiplexed<R> {
    async fn recv(&mut self) -> io::Result<Option<Chunk>> {
        frame::read_chunk(&mut self.0).await
    }
}

impl<W: AsyncWrite + Send + Unpin + 'static> Sender for Multiplexed<W> {
    async fn send(&mut self, chunk: Chunk) -> io::Result<()> {
        frame::validate_inner(chunk.channel, &chunk.body)?;
        frame::write_chunk(&mut self.0, chunk.channel, &chunk.body).await
    }

    async fn send_confirmed(&mut self, chunk: Chunk) -> io::Result<()> {
        // write_chunk writes both parts and flushes the stream.
        self.send(chunk).await
    }
}
