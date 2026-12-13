use std::{
    io,
    pin::Pin,
    task::{Context as TaskContext, Poll},
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::mpsc,
};

/// What the reading thread has handed over and nobody has taken yet.
pub(crate) struct Arrivals {
    pub(crate) pieces: mpsc::Receiver<io::Result<Vec<u8>>>,
    /// The piece being consumed, and how much of it has been.
    pub(crate) pending: Vec<u8>,
    pub(crate) at: usize,
}

impl AsyncRead for Arrivals {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        let room = buf.remaining();
        if room == 0 {
            return Poll::Ready(Ok(()));
        }
        // A caller reading a header asks for eight bytes, and the piece in hand
        // is a whole packet: the rest of it stays here for the read after.
        if me.at < me.pending.len() {
            let taken = room.min(me.pending.len() - me.at);
            buf.put_slice(&me.pending[me.at..me.at + taken]);
            me.at += taken;
            return Poll::Ready(Ok(()));
        }
        match me.pieces.poll_recv(cx) {
            Poll::Ready(Some(Ok(piece))) => {
                let taken = room.min(piece.len());
                buf.put_slice(&piece[..taken]);
                me.pending = piece;
                me.at = taken;
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Some(Err(e))) => Poll::Ready(Err(e)),
            // Nothing filled and nothing left: the end of the stream.
            Poll::Ready(None) => Poll::Ready(Ok(())),
            Poll::Pending => Poll::Pending,
        }
    }
}
