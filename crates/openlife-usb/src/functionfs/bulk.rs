//! Async duplex bulk endpoint bridge (`AsyncRead + AsyncWrite`) over `usb-gadget` AIO.

use std::{
    collections::VecDeque,
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context as TaskContext, Poll, Waker},
};

use anyhow::Result;
use bytes::{Bytes, BytesMut};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{mpsc, watch, Notify},
};
use usb_gadget::function::custom::{EndpointReceiver, EndpointSender};

use crate::arrivals::Arrivals;

/// Transfer buffer size matching `adbd`'s 16 KiB FunctionFS bulk read limit.
const READ_SIZE: usize = 16 * 1024;
/// AIO queue depth per bulk endpoint to keep packets from dropping between reads.
pub(super) const AHEAD: usize = 8;
/// Maximum queued outbound buffers waiting for `tx_loop` AIO submission.
pub(super) const OUTBOX_LIMIT: usize = 16;

pub struct Bulk {
    from_car: Arrivals,
    to_car: Arc<Outbox>,
    _closed_tx: watch::Sender<bool>,
}

impl Bulk {
    pub(super) fn pair(
        pieces: mpsc::Receiver<io::Result<Vec<u8>>>,
        outbox: Arc<Outbox>,
        closed_tx: watch::Sender<bool>,
    ) -> Self {
        Self {
            from_car: Arrivals {
                pieces,
                pending: Vec::new(),
                at: 0,
            },
            to_car: outbox,
            _closed_tx: closed_tx,
        }
    }
}

impl Drop for Bulk {
    fn drop(&mut self) {
        {
            let mut state = self.to_car.state.lock().expect("USB outbox lock poisoned");
            state.closed = true;
        }
        let _ = self._closed_tx.send(true);
        self.to_car.notify.notify_one();
    }
}

impl AsyncRead for Bulk {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().from_car).poll_read(cx, buf)
    }
}

impl AsyncWrite for Bulk {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let outbox = &self.get_mut().to_car;
        let mut state = outbox.state.lock().expect("USB outbox lock poisoned");
        if let Some(err) = state.error.as_ref() {
            return Poll::Ready(Err(clone_io_error(err)));
        }
        if state.closed {
            return Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if state.queued.len() < OUTBOX_LIMIT {
            state.queued.push_back(Bytes::copy_from_slice(buf));
            drop(state);
            outbox.notify.notify_one();
            return Poll::Ready(Ok(buf.len()));
        }
        state.space_waker = Some(cx.waker().clone());
        Poll::Pending
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        let outbox = &self.get_mut().to_car;
        let mut state = outbox.state.lock().expect("USB outbox lock poisoned");
        if let Some(err) = state.error.as_ref() {
            return Poll::Ready(Err(clone_io_error(err)));
        }
        if state.queued.is_empty() && !state.in_flight {
            return Poll::Ready(Ok(()));
        }
        state.flush_requested = true;
        state.flush_waker = Some(cx.waker().clone());
        drop(state);
        outbox.notify.notify_one();
        Poll::Pending
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

pub(super) struct OutboxState {
    pub(super) queued: VecDeque<Bytes>,
    pub(super) in_flight: bool,
    pub(super) flush_requested: bool,
    pub(super) error: Option<io::Error>,
    pub(super) space_waker: Option<Waker>,
    pub(super) flush_waker: Option<Waker>,
    pub(super) closed: bool,
}

pub(super) struct Outbox {
    pub(super) state: Mutex<OutboxState>,
    pub(super) notify: Notify,
    pub(super) closed_rx: watch::Receiver<bool>,
}

impl Outbox {
    pub(super) fn new(closed_rx: watch::Receiver<bool>) -> Self {
        Self {
            state: Mutex::new(OutboxState {
                queued: VecDeque::new(),
                in_flight: false,
                flush_requested: false,
                error: None,
                space_waker: None,
                flush_waker: None,
                closed: false,
            }),
            notify: Notify::new(),
            closed_rx,
        }
    }

    pub(super) fn fail(&self, err: io::Error) {
        let mut state = self.state.lock().expect("USB outbox lock poisoned");
        state.error = Some(err);
        state.in_flight = false;
        state.flush_requested = false;
        if let Some(waker) = state.space_waker.take() {
            waker.wake();
        }
        if let Some(waker) = state.flush_waker.take() {
            waker.wake();
        }
    }
}

fn clone_io_error(err: &io::Error) -> io::Error {
    match err.raw_os_error() {
        Some(code) => io::Error::from_raw_os_error(code),
        None => io::Error::new(err.kind(), err.to_string()),
    }
}

pub(super) async fn wait_closed(closed: &mut watch::Receiver<bool>) {
    while !*closed.borrow() {
        if closed.changed().await.is_err() {
            return;
        }
    }
}

pub(super) async fn rx_loop(
    mut ep_rx: EndpointReceiver,
    mut attach: mpsc::Receiver<mpsc::Sender<io::Result<Vec<u8>>>>,
) -> Result<()> {
    while let Some(tx) = attach.recv().await {
        let _ = ep_rx.cancel();
        'session: loop {
            while ep_rx.is_ready() {
                if let Err(e) = ep_rx.try_recv(BytesMut::with_capacity(READ_SIZE)) {
                    let _ = tx.send(Err(e)).await;
                    break 'session;
                }
            }
            let next = tokio::select! {
                _ = tx.closed() => break 'session,
                res = ep_rx.fetch_async() => res,
            };
            match next {
                Ok(Some(buf)) if buf.is_empty() => break 'session,
                Ok(Some(buf)) => {
                    // Refill the kernel queue before waking the downstream consumer.
                    while ep_rx.is_ready() {
                        if let Err(e) = ep_rx.try_recv(BytesMut::with_capacity(READ_SIZE)) {
                            let _ = tx.send(Ok(buf.to_vec())).await;
                            let _ = tx.send(Err(e)).await;
                            break 'session;
                        }
                    }
                    tokio::select! {
                        _ = tx.closed() => break 'session,
                        sent = tx.send(Ok(buf.to_vec())) => {
                            if sent.is_err() {
                                break 'session;
                            }
                        }
                    }
                }
                Ok(None) => break 'session,
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    break 'session;
                }
            }
        }
        let _ = ep_rx.cancel();
    }
    Ok(())
}

pub(super) async fn tx_loop(
    mut ep_tx: EndpointSender,
    mut attach: mpsc::Receiver<Arc<Outbox>>,
) -> Result<()> {
    while let Some(outbox) = attach.recv().await {
        let _ = ep_tx.cancel();
        let mut closed = outbox.closed_rx.clone();
        'session: loop {
            let next = {
                let mut state = outbox.state.lock().expect("USB outbox lock poisoned");
                if state.closed {
                    break 'session;
                }
                if let Some(chunk) = state.queued.pop_front() {
                    state.in_flight = true;
                    if let Some(waker) = state.space_waker.take() {
                        waker.wake();
                    }
                    Ok(Some(chunk))
                } else if state.flush_requested {
                    Ok(None)
                } else {
                    Err(())
                }
            };

            match next {
                Ok(Some(chunk)) => {
                    let res = tokio::select! {
                        _ = wait_closed(&mut closed) => break 'session,
                        res = ep_tx.send_async(chunk) => res,
                    };
                    if let Err(e) = res {
                        outbox.fail(e);
                        break 'session;
                    }
                }
                Ok(None) => {
                    let res = tokio::select! {
                        _ = wait_closed(&mut closed) => break 'session,
                        res = ep_tx.flush_async() => res,
                    };
                    match res {
                        Ok(()) => {
                            let mut state = outbox.state.lock().expect("USB outbox lock poisoned");
                            if state.queued.is_empty() {
                                state.in_flight = false;
                                state.flush_requested = false;
                                if let Some(waker) = state.flush_waker.take() {
                                    waker.wake();
                                }
                            }
                        }
                        Err(e) => {
                            outbox.fail(e);
                            break 'session;
                        }
                    }
                }
                Err(()) => {
                    tokio::select! {
                        _ = wait_closed(&mut closed) => break 'session,
                        _ = outbox.notify.notified() => {}
                    }
                }
            }
        }
        let _ = ep_tx.cancel();
    }
    Ok(())
}
