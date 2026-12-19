//! Linux USB device backend built on `usb-gadget` (ConfigFS + FunctionFS + AIO).

mod bulk;
mod gadget;

pub use crate::aoa::Identity;
pub use bulk::Bulk;

use std::{
    io,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Result;
use tokio::sync::{mpsc, watch};
use usb_gadget::{
    function::custom::{
        CtrlReceiver, CtrlReq, Custom, Endpoint, EndpointDirection, Event as CustomEvent, Interface,
    },
    Class,
};

use crate::aoa::{self, AccessoryRequest, ACCESSORY_INTERFACE_CLASS};
use bulk::{rx_loop, tx_loop, Outbox, AHEAD};
use gadget::GadgetHost;

/// Wait briefly after completing `AOA_START` before unbinding so the host
/// observes the status stage before the device disconnects.
const SETTLE: Duration = Duration::from_millis(100);
/// Cooldown between forced reconnects triggered by repeated `AOA_START` requests.
const SWITCH_GAP: Duration = Duration::from_secs(30);
/// Replug cadence while the device is enumerated but no CarLife session has started.
const RETRY: Duration = Duration::from_secs(3);

enum Event {
    Enabled,
    Disabled,
}

/// Hooks for the device owner. Called from the control task, so never block.
pub trait Observer: Send + Sync + 'static {
    fn protocol(&self, version: u16);
    fn identify(&self, index: usize, value: String);
    fn enumerated(&self, active: bool);
    fn waiting_for_session(&self) -> bool;
}

/// Owns one `usb-gadget` FunctionFS accessory instance and its control/I/O tasks.
pub struct FunctionFs {
    gadget: Arc<GadgetHost>,
    events: mpsc::Receiver<Event>,
    observer: Arc<dyn Observer>,
    rx_attach: mpsc::Sender<mpsc::Sender<io::Result<Vec<u8>>>>,
    tx_attach: mpsc::Sender<Arc<Outbox>>,
    tasks: tokio::task::JoinSet<Result<()>>,
}

impl FunctionFs {
    pub fn open(
        identity: &Identity,
        mut replug: mpsc::Receiver<()>,
        observer: Arc<dyn Observer>,
    ) -> Result<Self> {
        let (ep_tx, ep_tx_dir) = EndpointDirection::device_to_host();
        let (ep_rx, ep_rx_dir) = EndpointDirection::host_to_device();
        let queue_len = AHEAD as u32;

        let mut builder = Custom::builder();
        builder.all_ctrl_recipient = true;
        builder = builder.with_interface(
            Interface::new(
                Class::vendor_specific(ACCESSORY_INTERFACE_CLASS[1], ACCESSORY_INTERFACE_CLASS[2]),
                "CarLife",
            )
            // Keep IN (DeviceToHost) first and OUT (HostToDevice) second:
            // head units match accessory endpoints by descriptor order.
            .with_endpoint(Endpoint::bulk(ep_tx_dir.with_queue_len(queue_len)))
            .with_endpoint(Endpoint::bulk(ep_rx_dir.with_queue_len(queue_len))),
        );
        let (custom, handle) = builder.build();

        let gadget = Arc::new(GadgetHost::open(identity, handle)?);
        tracing::info!("usb.accessory_mode state=on");
        tracing::info!("usb.waiting_for_host");

        let mut tasks = tokio::task::JoinSet::new();
        let (events_tx, events_rx) = mpsc::channel(16);
        let edges = Arc::new(Mutex::new(None::<Instant>));

        tasks.spawn(control_loop(
            gadget.clone(),
            custom,
            events_tx,
            observer.clone(),
            edges,
        ));

        let (rx_attach_tx, rx_attach_rx) = mpsc::channel(4);
        let (tx_attach_tx, tx_attach_rx) = mpsc::channel(4);
        tasks.spawn(rx_loop(ep_rx, rx_attach_rx));
        tasks.spawn(tx_loop(ep_tx, tx_attach_rx));

        let bus = gadget.clone();
        tasks.spawn(async move {
            while replug.recv().await.is_some() {
                tracing::info!("usb.replug action=disconnect");
                if let Err(e) = bus.replug().await {
                    tracing::error!("usb.replug_failed err={e:#}");
                }
            }
            Ok(())
        });

        let bouncing = gadget.clone();
        let state = observer.clone();
        tasks.spawn(async move {
            let mut tick = tokio::time::interval(RETRY);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if !state.waiting_for_session() {
                    continue;
                }
                tracing::info!("usb.replug reason=no_carlife_session");
                if let Err(e) = bouncing.replug().await {
                    tracing::error!("usb.replug_failed err={e:#}");
                }
            }
        });

        Ok(Self {
            gadget,
            events: events_rx,
            observer,
            rx_attach: rx_attach_tx,
            tx_attach: tx_attach_tx,
            tasks,
        })
    }

    pub fn controller(&self) -> &str {
        self.gadget.controller()
    }

    /// Wait for host enumeration and return a duplex bulk stream for one session.
    pub async fn accept(&mut self) -> Result<Option<Bulk>> {
        loop {
            tokio::select! {
                result = self.tasks.join_next(), if !self.tasks.is_empty() => {
                    result.expect("nonempty task set")??;
                }
                event = self.events.recv() => match event {
                    Some(Event::Enabled) => {
                        self.observer.enumerated(true);
                        let (pieces_tx, pieces_rx) = mpsc::channel(AHEAD);
                        let (closed_tx, closed_rx) = watch::channel(false);
                        let outbox = Arc::new(Outbox::new(closed_rx));
                        if self.rx_attach.send(pieces_tx).await.is_err()
                            || self.tx_attach.send(outbox.clone()).await.is_err()
                        {
                            return Ok(None);
                        }
                        tracing::info!(
                            "usb.enumerated action=start_session {}",
                            self.gadget.link()
                        );
                        return Ok(Some(Bulk::pair(pieces_rx, outbox, closed_tx)));
                    }
                    Some(Event::Disabled) => {
                        self.observer.enumerated(false);
                        tracing::info!("usb.host_gone");
                    }
                    None => return Ok(None),
                }
            }
        }
    }
}

async fn control_loop(
    gadget: Arc<GadgetHost>,
    mut custom: Custom,
    events: mpsc::Sender<Event>,
    status: Arc<dyn Observer>,
    edges: Arc<Mutex<Option<Instant>>>,
) -> Result<()> {
    loop {
        loop {
            let event = match custom.try_event() {
                Ok(Some(event)) => event,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!("usb.control_read_failed err={e:#}");
                    return Ok(());
                }
            };
            match event {
                CustomEvent::Enable => {
                    if events.send(Event::Enabled).await.is_err() {
                        return Ok(());
                    }
                }
                CustomEvent::Disable => {
                    if events.send(Event::Disabled).await.is_err() {
                        return Ok(());
                    }
                }
                CustomEvent::SetupDeviceToHost(req) => {
                    let setup = setup_from_ctrl(req.ctrl_req());
                    received(&setup);
                    match setup.accessory() {
                        Some(AccessoryRequest::GetProtocol) => {
                            let reply = aoa::version_reply();
                            match req.send_async(&reply).await {
                                Ok(_) => {
                                    status.protocol(aoa::AOA_VERSION);
                                    exchange(&setup, format_args!("version={}", aoa::AOA_VERSION));
                                }
                                Err(e) => tracing::warn!("usb.control_unanswered err={e:#}"),
                            }
                        }
                        _ => {
                            if let Err(e) = req.halt() {
                                tracing::debug!("usb.control_stall err={e:#}");
                            }
                            exchange(&setup, format_args!("result=refused"));
                        }
                    }
                }
                CustomEvent::SetupHostToDevice(req) => {
                    let setup = setup_from_ctrl(req.ctrl_req());
                    received(&setup);
                    match setup.accessory() {
                        Some(AccessoryRequest::Identify { index }) => {
                            match recv_ctrl_data(req).await {
                                Ok(text) => {
                                    let text = String::from_utf8_lossy(&text).into_owned();
                                    exchange(&setup, format_args!("text={text:?}"));
                                    status.identify(index, text);
                                }
                                Err(e) => tracing::warn!("usb.control_unanswered err={e:#}"),
                            }
                        }
                        Some(AccessoryRequest::Start) => {
                            if let Err(e) = recv_ctrl_data(req).await {
                                tracing::warn!("usb.control_unanswered err={e:#}");
                                continue;
                            }
                            if !give_edge(&edges) {
                                exchange(&setup, format_args!("result=already_accessory"));
                                continue;
                            }
                            exchange(&setup, format_args!("result=already_accessory edge=replug"));
                            tokio::time::sleep(SETTLE).await;
                            if let Err(e) = gadget.replug().await {
                                tracing::error!("usb.replug_failed err={e:#}");
                            }
                        }
                        _ => {
                            let length = setup.length;
                            match recv_ctrl_data(req).await {
                                Ok(_) if length > 0 => {
                                    exchange(
                                        &setup,
                                        format_args!("result=ignored bytes_dropped={length}"),
                                    );
                                }
                                Ok(_) => exchange(&setup, format_args!("result=ignored")),
                                Err(e) => tracing::warn!("usb.control_unanswered err={e:#}"),
                            }
                        }
                    }
                }
                CustomEvent::Bind
                | CustomEvent::Unbind
                | CustomEvent::Suspend
                | CustomEvent::Resume => {
                    tracing::debug!("usb.control_event event={event:?}");
                }
                CustomEvent::Unknown(code) => tracing::debug!("usb.control_event event={code}"),
                _ => tracing::debug!("usb.control_event event={event:?}"),
            }
        }
        if let Err(e) = custom.wait_event().await {
            tracing::warn!("usb.control_read_failed err={e:#}");
            return Ok(());
        }
    }
}

fn setup_from_ctrl(req: &CtrlReq) -> aoa::Setup {
    aoa::Setup {
        request_type: req.request_type,
        request: req.request,
        value: req.value,
        index: req.index,
        length: req.length,
    }
}

/// Reads an OUT control transfer, passing a 1-byte scratch slice when empty so
/// Linux `f_fs` completes the 0-length status stage on `ep0`.
async fn recv_ctrl_data(req: CtrlReceiver<'_>) -> io::Result<Vec<u8>> {
    if req.is_empty() {
        let mut nothing = [0u8; 1];
        req.recv_async(&mut nothing).await.map(|_| Vec::new())
    } else {
        req.recv_all_async().await
    }
}

fn exchange(setup: &aoa::Setup, outcome: std::fmt::Arguments<'_>) {
    let name = match setup.direction() {
        "in" => "usb.msg.send",
        _ => "usb.msg.recv",
    };
    tracing::info!("{name} code={} {outcome}", setup.request);
}

fn received(setup: &aoa::Setup) {
    tracing::info!(
        "usb.msg.recv code={} type={:#04x} value={} index={} length={}",
        setup.request,
        setup.request_type,
        setup.value,
        setup.index,
        setup.length,
    );
}

fn give_edge(last: &Mutex<Option<Instant>>) -> bool {
    let mut slot = last.lock().expect("USB edge lock poisoned");
    let now = Instant::now();
    if slot.is_some_and(|at| now.duration_since(at) < SWITCH_GAP) {
        return false;
    }
    *slot = Some(now);
    true
}

#[cfg(test)]
#[path = "../tests/unit/functionfs.rs"]
mod tests;
