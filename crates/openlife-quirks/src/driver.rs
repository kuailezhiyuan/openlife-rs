//! Connection-local adapter for the pure navigation policy.
use crate::{
    policies::navigation::{Event, NavigationPolicy, RouteId},
    Matcher,
};
use openlife_md::{link, NavigationControl, NavigationReceipt, NavigationStatus, NextTurn};
use std::io;
use tokio::{
    sync::mpsc,
    time::{sleep_until, Instant},
};

/// Host inputs only. The driver owns command receipts, timers and lifecycle.
#[derive(Debug, Clone)]
pub enum NavigationInput {
    RouteStarted(RouteId),
    TurnChanged(RouteId, NextTurn),
    TurnHidden(RouteId),
    RouteEnded(RouteId),
    SourceChanged,
    ModuleChanged(NavigationStatus),
}

impl From<NavigationInput> for Event {
    fn from(input: NavigationInput) -> Self {
        use NavigationInput::*;
        match input {
            RouteStarted(id) => Self::RouteStarted(id),
            TurnChanged(id, turn) => Self::TurnChanged(id, turn),
            TurnHidden(id) => Self::TurnHidden(id),
            RouteEnded(id) => Self::RouteEnded(id),
            SourceChanged => Self::SourceChanged,
            ModuleChanged(status) => Self::ModuleChanged(status),
        }
    }
}

enum Message {
    Event(Event),
    Channel(Option<String>),
}

/// Nonblocking input for one driver. Drop every clone to stop the driver.
/// A successful send means admission to the mailbox, not transport acceptance.
#[derive(Clone, Debug)]
pub struct NavigationHandle(mpsc::UnboundedSender<Message>);

impl NavigationHandle {
    pub fn send(&self, input: NavigationInput) -> io::Result<()> {
        self.post(Message::Event(input.into()))
    }

    /// Forward [link::Delegate::event] here, without waiting on the MD writer.
    pub fn on_event(&self, event: &link::Event) -> io::Result<()> {
        if let Some(event) = Event::from_md(event) {
            self.post(Message::Event(event))?;
        }
        Ok(())
    }

    /// Forward [link::Delegate::channel_id] here when statistics arrive.
    pub fn channel_id(&self, channel: Option<&str>) -> io::Result<()> {
        self.post(Message::Channel(channel.map(str::to_owned)))
    }

    fn post(&self, message: Message) -> io::Result<()> {
        self.0
            .send(message)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "navigation driver stopped"))
    }
}

/// Run one instance per [link::Delegate::navigation] callback, in a separate
/// task. The matcher is a snapshot, including any manual profile selection.
///
/// ```no_run
/// use openlife_md::NavigationControl;
/// use openlife_quirks::{Matcher, NavigationDriver, NavigationHandle};
/// use tokio::task::JoinHandle;
///
/// fn start(control: NavigationControl, matcher: Matcher)
///     -> (NavigationHandle, JoinHandle<std::io::Result<()>>)
/// {
///     let (handle, driver) = NavigationDriver::new(control, matcher);
///     (handle, tokio::spawn(driver.run()))
/// }
/// ```
///
/// Enable navigation in [link::Delegate::subscriptions]. Forward events via
/// [NavigationHandle::on_event] and statistics via [NavigationHandle::channel_id].
/// Supervise the task outside those synchronous callbacks.
pub struct NavigationDriver {
    control: NavigationControl,
    matcher: Matcher,
    inbox: mpsc::UnboundedReceiver<Message>,
}

impl NavigationDriver {
    pub fn new(control: NavigationControl, matcher: Matcher) -> (NavigationHandle, Self) {
        // Callbacks cannot block the single writer or drop START/STOP edges.
        let (tx, inbox) = mpsc::unbounded_channel();
        (
            NavigationHandle(tx),
            Self {
                control,
                matcher,
                inbox,
            },
        )
    }

    /// Unmatched connections use ordinary module and turn commands without
    /// retriggering, replaying or delaying them. A late match applies in place.
    pub async fn run(self) -> io::Result<()> {
        let Self {
            control,
            matcher,
            mut inbox,
        } = self;
        let config = matcher.matched(None).and_then(|p| p.navigation);
        let mut policy = NavigationPolicy::for_profile(config);
        let origin = Instant::now();
        let mut reservation = None;
        let mut receipt: Option<NavigationReceipt> = None;
        'driver: loop {
            // Retain our place in the FIFO while the desired command changes.
            if policy.wants_slot() {
                reservation.get_or_insert_with(|| Box::pin(control.reserve()));
            } else {
                reservation = None;
            }
            let deadline = policy
                .next_deadline()
                .map(|offset| {
                    origin.checked_add(offset).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "navigation timeout exceeds the clock range",
                        )
                    })
                })
                .transpose()?;
            let mut permit = None;
            let mut first = None;
            tokio::select! {
                biased;
                _ = control.closed() => break,
                result = async { receipt.as_mut().unwrap().await }, if receipt.is_some() => {
                    receipt = None;
                    match result {
                        Ok(Ok(result)) => policy.update(origin.elapsed(), Event::Result(result)),
                        Err(_) => break, // Writer dropped the receipt on disconnect.
                        Ok(Err(error)) => return Err(error),
                    }
                }
                slot = async { reservation.as_mut().unwrap().await }, if reservation.is_some() => {
                    reservation = None;
                    match slot {
                        Ok(slot) => permit = Some(slot),
                        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => break,
                        Err(error) => return Err(error),
                    }
                }
                _ = async { sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {}
                message = inbox.recv() => match message {
                    Some(message) => first = Some(message),
                    None => break,
                },
            }

            // Include already queued cancellations before firing the timer or
            // using a slot. Bound each batch so a busy host cannot starve either.
            const INPUT_QUOTA: usize = 16;
            for _ in 0..INPUT_QUOTA {
                let message = match first.take().map_or_else(|| inbox.try_recv(), Ok) {
                    Ok(message) => message,
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => break 'driver,
                };
                match message {
                    Message::Event(event) => policy.update(origin.elapsed(), event),
                    Message::Channel(channel) => {
                        policy.configure(
                            matcher
                                .matched(channel.as_deref())
                                .and_then(|p| p.navigation),
                        );
                    }
                }
            }
            let now = origin.elapsed();
            if policy.next_deadline().is_some_and(|at| now >= at) {
                policy.update(now, Event::Tick);
            }
            if let Some(slot) = permit {
                if let Some(action) = policy.dispatch() {
                    receipt = match slot.send(action) {
                        Ok(rx) => Some(rx),
                        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => break,
                        Err(error) => return Err(error),
                    };
                }
            }
        }
        policy.update(origin.elapsed(), Event::Disconnected);
        Ok(())
    }
}
