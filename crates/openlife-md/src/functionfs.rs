//! Compatibility entry point for the built-in Linux FunctionFS backend.
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{machine::Machine, report::Report, session, Ports};
use anyhow::Result;
use openlife_proto::{auth, transport::Multiplexed};
use openlife_usb::{FunctionFs, Identity, Observer};
use tokio::sync::mpsc;

impl Observer for Report {
    fn protocol(&self, version: u16) {
        self.with(|s| s.carlife.aoa_version = Some(version));
    }

    fn identify(&self, index: usize, value: String) {
        self.with(|s| {
            if let Some(slot) = s.carlife.asked.get_mut(index) {
                *slot = Some(value);
            }
        });
    }

    fn enumerated(&self, active: bool) {
        self.with(|s| s.carlife.usb.enumerated = Some(active));
    }

    fn waiting_for_session(&self) -> bool {
        self.usb_enumerated() && !self.session_up()
    }
}

/// The CarLife half, ready to present itself to a head unit.
///
/// Built by the program and run in a task of its own: what it does is answer a
/// car, and the car decides when that is.
pub struct Md<'a> {
    settings: &'a Machine,
    ports: &'a Ports<'a>,
    replug: mpsc::Receiver<()>,
    /// The key the car's challenge is answered with, parsed by the program.
    ///
    /// Once rather than per session: it is one key, and a car plugged out and
    /// back in finds what the session before it had. `None` is a caller that
    /// holds no key it could read, which leaves the car unauthenticated rather
    /// than failed — the challenge is skipped, the head unit asks again in half
    /// a minute, and the streams run either way.
    auth: Option<auth::Signer>,
}

impl<'a> Md<'a> {
    pub fn new(
        settings: &'a Machine,
        ports: &'a Ports<'a>,
        replug: mpsc::Receiver<()>,
        auth: Option<auth::Signer>,
    ) -> Self {
        Self {
            settings,
            ports,
            replug,
            auth,
        }
    }

    /// Runs one CarLife session after another over the device this program
    /// composed.
    ///
    /// The device stays up for the life of the process, so a session that ends
    /// leaves it ready for the next head unit rather than needing to be rebuilt.
    pub async fn serve(self) -> Result<()> {
        let Self {
            settings,
            ports,
            replug,
            auth,
        } = self;
        let identity = Identity::accessory(&settings.name, &settings.vendor);
        let mut gadget = FunctionFs::open(&identity, replug, ports.report.clone())?;
        ports.report.with(|s| {
            s.carlife.usb.controller = Some(gadget.controller().to_owned());
            s.carlife.usb.enumerated = Some(false);
        });
        describe_identity(&ports.report, &identity);
        while let Some(pair) = gadget.accept().await? {
            let mut settings = settings.clone();
            settings.screen = ports.delegate.screen_chosen();
            settings.physical = ports.delegate.physical();
            if let Err(e) = session::serve(
                Multiplexed(pair),
                &settings,
                auth.clone(),
                ports,
                Some(adopt_clock),
            )
            .await
            {
                if off_bus(&e) {
                    tracing::debug!("usb.session_disconnected err={e:#}");
                } else {
                    tracing::warn!("usb.session_failed err={e:#}");
                }
            }
        }
        Ok(())
    }
}

/// Whether a session ended because the device left the bus.
///
/// FunctionFS answers every transfer on an endpoint that is no longer active with
/// `ESHUTDOWN`, whether the host went away or the gadget was unbound for a
/// replug; there is no third way to get it. So this is the pipe ending, not a
/// fault in it.
fn off_bus(e: &anyhow::Error) -> bool {
    e.root_cause()
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.raw_os_error() == Some(libc::ESHUTDOWN))
}

/// Reported once, where the device is put on the bus: it has one form, and a
/// head unit reads it off the wire before this program has heard from it.
fn describe_identity(status: &Report, identity: &Identity) {
    status.with(|s| {
        s.carlife.accessory = true;
        s.carlife.usb.vid = Some(identity.vid);
        s.carlife.usb.pid = Some(identity.pid);
        s.carlife.usb.manufacturer = Some(identity.manufacturer.clone());
        s.carlife.usb.product = Some(identity.product.clone());
        s.carlife.usb.serial = Some(identity.serial.clone());
    });
}

/// Whether the wall clock has been set from the car's stamp yet.
///
/// One is all there is: the board has no battery-backed clock, so it boots at
/// 1970, and every report after the first carries the same clock read a second
/// later rather than a better one.
static CLOCK_TAKEN: AtomicBool = AtomicBool::new(false);

/// What a stamp has to fall inside to be taken for a date, in milliseconds:
/// 2020-01-01 to 2100-01-01. A car that has not set its own clock sends
/// something near the epoch, and setting this board's clock there would date
/// every file it writes for the rest of the run.
const STAMP_FLOOR_MS: u64 = 1_577_836_800_000;
const STAMP_CEILING_MS: u64 = 4_102_444_800_000;

/// Sets the wall clock from a stamp the car put on one of its reports.
///
/// The first usable stamp is taken and the rest are ignored — the car repeats
/// the same time once a second, and there is nothing to correct it against. A
/// failure is reported once and not repeated: without the privilege to set the
/// clock it fails every second the car reports.
fn adopt_clock(epoch_ms: u64) {
    if !(STAMP_FLOOR_MS..=STAMP_CEILING_MS).contains(&epoch_ms)
        || CLOCK_TAKEN.swap(true, Ordering::Relaxed)
    {
        return;
    }
    // `as _` rather than `libc::time_t`: the alias is deprecated, and the
    // struct's own field is what the width comes from.
    let at = libc::timespec {
        tv_sec: (epoch_ms / 1_000) as _,
        tv_nsec: (epoch_ms % 1_000 * 1_000_000) as _,
    };
    // SAFETY: `at` is this function's own, and `CLOCK_REALTIME` is the clock
    // `clock_settime` is defined for.
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &at) } == 0 {
        tracing::info!(
            "carlife.clock.adopted source=car clock={}",
            session::clock(epoch_ms)
        );
    } else {
        let e = std::io::Error::last_os_error();
        tracing::warn!(
            "carlife.clock.adopt_failed clock={} err={e}",
            session::clock(epoch_ms)
        );
    }
}
