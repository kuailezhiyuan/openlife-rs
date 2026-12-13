//! Connection-local adapter for the pure navigation policy.
use crate::{
    policies::navigation::{Event, NavigationPolicy, RouteId},
    Matcher,
};
use openlife_md::{link, NavigationControl, NavigationStatus, NextTurn};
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
        let mut in_flight = None;
        loop {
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
            let event = tokio::select! {
                _ = control.closed() => break,
                result = async { in_flight.as_mut().unwrap().await }, if in_flight.is_some() => {
                    in_flight = None;
                    let result: io::Result<_> = result;
                    match result {
                        Ok(result) => Event::Result(result),
                        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => break,
                        Err(e) => return Err(e),
                    }
                }
                message = inbox.recv() => match message {
                    Some(Message::Event(event)) => event,
                    Some(Message::Channel(channel)) => {
                        let config = matcher.matched(channel.as_deref()).and_then(|p| p.navigation);
                        policy.configure(config);
                        Event::Tick
                    }
                    None => break,
                },
                _ = async { sleep_until(deadline.unwrap()).await }, if deadline.is_some() => Event::Tick,
            };
            if let Some(action) = policy.handle(origin.elapsed(), event).pop() {
                // Keep this same future across select rounds, including while
                // execute waits for queue capacity. Never resubmit on a wakeup.
                debug_assert!(in_flight.is_none());
                in_flight = Some(Box::pin(control.execute(action)));
            }
        }
        policy.handle(origin.elapsed(), Event::Disconnected);
        Ok(())
    }
}
