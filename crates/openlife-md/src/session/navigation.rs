//! Ordered navigation control for one connection.
use super::{Result, Sender, Session};
use crate::{
    frame, proto,
    service::{MODULE_STATUS, NEXT_TURN},
    NextTurn,
};
use mpsc::error::TrySendError;
use std::io;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationStatus {
    Idle,
    Running,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NavigationCommand {
    /// Independent of the head unit's turn-by-turn subscription.
    SetModule(NavigationStatus),
    /// Requires an uninterrupted active subscription through dispatch.
    SendTurn(NextTurn),
}

/// Subscription state captured by the single writer at transport acceptance.
/// A later START has a higher sequence even if the caller reads the receipt late.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavigationCommit {
    pub subscription: NavigationSubscription,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationResult {
    /// Accepted by the transport. This does not imply a peer acknowledgement.
    Applied(NavigationCommit),
    /// Initial module status has not yet been written. Retry after NavigationReady.
    NotReady,
    /// No active subscription, or a STOP invalidated this queued turn.
    NotSubscribed,
}

/// Effective turn-by-turn subscription for this connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NavigationSubscription {
    /// Starts at zero. Each accepted START or STOP advances it, including repeats.
    pub sequence: u64,
    pub active: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct State {
    ready: bool,
    subscription: NavigationSubscription,
    last_stop: u64,
}

/// An eight-command FIFO shared by clones, valid only for the connection that supplied
/// it via [Delegate::navigation](crate::link::Delegate::navigation). Use one
/// producer for a sequence of dependent commands. The legacy outlet is
/// independent and has no ordering guarantee relative to this queue.
/// Up to eight readable input frames take precedence over a waiting command.
/// A processed STOP invalidates queued turns. It cannot recall an ongoing write.
#[derive(Clone, Debug)]
pub struct NavigationControl {
    tx: mpsc::Sender<Request>,
    state: watch::Receiver<State>,
}

/// One queue slot. Dropping it unused releases capacity without submitting a command.
#[derive(Debug)]
pub struct NavigationPermit<'a> {
    control: &'a NavigationControl,
    slot: mpsc::Permit<'a, Request>,
}

/// A closed receipt means the session ended before acknowledging the request.
pub type NavigationReceipt = oneshot::Receiver<io::Result<NavigationResult>>;

/// Completion time and result for a confirmed module transition.
pub type NavigationModuleReceipt = oneshot::Receiver<(Instant, NavigationResult)>;

pub(super) enum Request {
    Ordinary {
        command: NavigationCommand,
        state: State,
        reply: oneshot::Sender<io::Result<NavigationResult>>,
    },
    ConfirmedModule {
        status: NavigationStatus,
        reply: oneshot::Sender<(Instant, NavigationResult)>,
    },
}

impl Request {
    fn into_command(self) -> NavigationCommand {
        match self {
            Self::Ordinary { command, .. } => command,
            Self::ConfirmedModule { status, .. } => NavigationCommand::SetModule(status),
        }
    }
}

impl NavigationPermit<'_> {
    /// Submit a module transition that must finish locally before another
    /// channel may depend on it. A failed write ends the session and closes
    /// this receipt. The subscription snapshot belongs to the submission.
    pub fn send_module_confirmed(
        self,
        status: NavigationStatus,
    ) -> io::Result<NavigationModuleReceipt> {
        let state = *self.control.state.borrow();
        if self.control.tx.is_closed() {
            return Err(disconnected());
        }
        let (reply, receipt) = oneshot::channel();
        if state.ready {
            self.slot.send(Request::ConfirmedModule { status, reply });
        } else {
            reply
                .send((Instant::now(), NavigationResult::NotReady))
                .expect("receipt still local");
        }
        Ok(receipt)
    }

    /// Submit without waiting, using readiness and subscription state at this call.
    /// A disconnected session returns `BrokenPipe`. Before initialization the
    /// receipt immediately reports [NavigationResult::NotReady].
    /// Dropping the receipt cannot retract a submitted command.
    pub fn send(self, command: NavigationCommand) -> io::Result<NavigationReceipt> {
        let state = *self.control.state.borrow();
        if self.control.tx.is_closed() {
            return Err(disconnected());
        }
        if !state.ready {
            return Ok(not_ready());
        }
        let (reply, receipt) = oneshot::channel();
        self.slot.send(Request::Ordinary {
            command,
            state,
            reply,
        });
        Ok(receipt)
    }
}

impl NavigationControl {
    /// Resolves on disconnect or cancellation, even before initialization.
    /// Like `VideoControl::closed()`, this waits until the session has returned
    /// all outlet feeds it acquired, so a replacement can reuse the outlet.
    pub async fn closed(&self) {
        self.tx.closed().await;
    }

    /// Last observed state. A closed connection has no active subscription.
    pub fn subscription(&self) -> NavigationSubscription {
        let mut sub = self.state.borrow().subscription;
        if self.tx.is_closed() {
            sub.active = false;
        }
        sub
    }

    /// Wait for capacity only. Choose the command after the wait. FIFO order
    /// is determined by submission, not reservation. Cancelling this wait
    /// submits nothing. Disconnect returns `BrokenPipe`.
    /// Never wait for capacity or a receipt in a synchronous delegate callback.
    pub async fn reserve(&self) -> io::Result<NavigationPermit<'_>> {
        let slot = self.tx.reserve().await.map_err(|_| disconnected())?;
        Ok(NavigationPermit {
            control: self,
            slot,
        })
    }

    /// Submit without blocking. Full and Closed return the original command.
    /// Dropping the receipt does not cancel an enqueued command.
    pub fn try_submit(
        &self,
        command: NavigationCommand,
    ) -> std::result::Result<NavigationReceipt, TrySendError<NavigationCommand>> {
        let state = *self.state.borrow();
        if self.tx.is_closed() {
            return Err(TrySendError::Closed(command));
        }
        if !state.ready {
            return Ok(not_ready());
        }
        let (reply, receipt) = oneshot::channel();
        self.tx
            .try_send(Request::Ordinary {
                command,
                state,
                reply,
            })
            .map_err(|err| match err {
                TrySendError::Closed(r) => TrySendError::Closed(r.into_command()),
                TrySendError::Full(r) => TrySendError::Full(r.into_command()),
            })?;
        Ok(receipt)
    }

    /// Wait for queue capacity and the session's execution result. Never block
    /// the synchronous delegate callback on this future. Cancellation after
    /// admission does not retract the command.
    pub async fn execute(&self, command: NavigationCommand) -> io::Result<NavigationResult> {
        let state = *self.state.borrow();
        if self.tx.is_closed() {
            return Err(disconnected());
        }
        if !state.ready {
            return Ok(NavigationResult::NotReady);
        }
        let (reply, receipt) = oneshot::channel();
        self.tx
            .send(Request::Ordinary {
                command,
                state,
                reply,
            })
            .await
            .map_err(|_| disconnected())?;
        receipt.await.map_err(|_| disconnected())?
    }
}

fn not_ready() -> NavigationReceipt {
    let (reply, receipt) = oneshot::channel();
    reply
        .send(Ok(NavigationResult::NotReady))
        .expect("receipt still local");
    receipt
}

fn disconnected() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "navigation session ended")
}

pub(super) struct Control {
    state: watch::Sender<State>,
    rx: mpsc::Receiver<Request>,
}

impl Control {
    pub(super) fn new() -> (Self, NavigationControl) {
        let (tx, rx) = mpsc::channel(8);
        let (state, snapshot) = watch::channel(State::default());
        (
            Self { state, rx },
            NavigationControl {
                tx,
                state: snapshot,
            },
        )
    }

    pub(super) fn pending(&self) -> bool {
        !self.rx.is_empty()
    }

    pub(super) fn enabled(&self) -> bool {
        !self.rx.is_closed() || self.pending()
    }

    pub(super) async fn recv(&mut self) -> Option<Request> {
        self.rx.recv().await
    }

    pub(super) fn close(&mut self) {
        self.rx.close();
    }

    pub(super) fn ready(&self) {
        self.state.send_modify(|s| s.ready = true);
    }

    pub(super) fn update(&self, active: bool) -> NavigationSubscription {
        self.state.send_modify(|s| {
            s.subscription.sequence += 1;
            s.subscription.active = active;
            if !active {
                s.last_stop = s.subscription.sequence;
            }
        });
        self.state.borrow().subscription
    }

    fn commit(&self) -> NavigationResult {
        NavigationResult::Applied(NavigationCommit {
            subscription: self.state.borrow().subscription,
        })
    }

    fn accepts(&self, previous: State) -> bool {
        let now = self.state.borrow();
        previous.subscription.active
            && now.subscription.active
            && previous.last_stop == now.last_stop
    }
}

pub(super) type Pending = futures_util::future::BoxFuture<'static, Result<()>>;

fn module_body(status: NavigationStatus) -> Vec<u8> {
    let value = match status {
        NavigationStatus::Idle => proto::NAVI_IDLE,
        NavigationStatus::Running => proto::NAVI_RUNNING,
    };
    proto::module_status(proto::NAVI_MODULE, value)
}

impl<W: Sender> Session<'_, W> {
    pub(super) async fn navigate(&mut self, request: Request) -> Result<Option<Pending>> {
        let (command, state, reply) = match request {
            Request::Ordinary {
                command,
                state,
                reply,
            } => (command, state, reply),
            Request::ConfirmedModule { status, reply } => {
                let done = self
                    .writer
                    .start_confirmed(frame::Chunk {
                        channel: frame::CMD,
                        body: frame::encode(frame::CMD, MODULE_STATUS, 0, &module_body(status)),
                    })
                    .await?;
                // START can arrive after admission and before the writer
                // reports completion. Keep the sequence at admission.
                let commit = self.navigation.commit();
                return Ok(Some(Box::pin(async move {
                    done.await?;
                    if let Err(undelivered) = reply.send((Instant::now(), commit)) {
                        tracing::debug!(?undelivered, "navigation caller dropped write receipt");
                    }
                    Ok(())
                })));
            }
        };
        let result = match command {
            NavigationCommand::SetModule(status) => {
                self.send(MODULE_STATUS, &module_body(status)).await?;
                Ok(self.navigation.commit())
            }
            NavigationCommand::SendTurn(_) if !self.navigation.accepts(state) => {
                Ok(NavigationResult::NotSubscribed)
            }
            NavigationCommand::SendTurn(turn) => {
                let body = turn.encode();
                if body.len() > frame::max_body(frame::CMD) as usize {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "turn exceeds command channel limit",
                    ))
                } else {
                    self.send(NEXT_TURN, &body).await?;
                    Ok(self.navigation.commit())
                }
            }
        };
        if let Err(undelivered) = reply.send(result) {
            tracing::debug!(?undelivered, "navigation caller dropped receipt");
        }
        Ok(None)
    }
}

#[cfg(test)]
#[path = "../../tests/navigation/control.rs"]
mod tests;
