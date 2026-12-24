//! What the CarLife half needs from the program it runs in, and what it tells it.
//!
//! The host implements all of it. Nothing here knows how the other half of the
//! bridge works.

use std::io;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use tokio::sync::Notify;

use crate::machine::{ChannelEntry, ScreenOverride};
use crate::outlet::Outlet;
use crate::report::Report;
use openlife_proto::press::Command;

/// Where the car's touch and panel keys go. The receiver is the CarPlay half,
/// so a key pressed in the car arrives at the phone by the road any other key
/// would.
pub trait Input: Send + Sync {
    /// Keyframe requests always use this method.
    fn press(&self, command: Command) -> BoxFuture<'_, io::Result<()>>;

    /// The HU requests that the CarLife music source become active or inactive.
    /// Override to handle source changes separately from physical play/pause keys.
    /// Each accepted request is delivered once, including repeats.
    fn music_source(&self, active: bool) -> BoxFuture<'_, io::Result<()>> {
        let command = if active {
            Command::Play
        } else {
            Command::Pause
        };
        self.panel_input(crate::PanelInput::Command(command))
    }

    /// Called once per accepted panel input. Override to receive all pointer IDs,
    /// phases and voice key releases. The default forwards representable commands
    /// to `press` using the two legacy touch slots (IDs 0 and 1).
    fn panel_input(&self, input: crate::PanelInput) -> BoxFuture<'_, io::Result<()>> {
        use crate::PanelInput;
        let command = match input {
            PanelInput::Command(command) => Some(command),
            PanelInput::VoiceKey(true) => Some(Command::Siri),
            PanelInput::VoiceKey(false) => None,
            PanelInput::Touch(touch) => touch.command(),
        };
        match command {
            Some(command) => self.press(command),
            None => Box::pin(async { Ok(()) }),
        }
    }
}

/// Data sources the host explicitly offers for HU subscriptions. With both
/// disabled, existing unsolicited now-playing updates remain unchanged.
#[derive(Default, Clone, Copy, Debug)]
pub struct Subscriptions {
    pub navigation: bool,
    pub media: bool,
}

/// Raw protocol observations from the head unit.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Input(crate::InputEvent),
    ModuleControl(crate::ModuleControl),
    Vehicle {
        channel: u32,
        timestamp_ms: Option<u32>,
        data: crate::VehicleData,
    },
    Subscription {
        service: u32,
        entries: Vec<crate::Subscription>,
    },
}

impl Event {
    /// A start or stop request for turn-by-turn navigation. Queries do not change it.
    pub fn tbt_subscription(&self) -> Option<bool> {
        let Self::Subscription { service, entries } = self else {
            return None;
        };
        let active = match *service {
            crate::service::HU_DATA_SUBSCRIBE_START => true,
            crate::service::HU_DATA_SUBSCRIBE_STOP => false,
            _ => return None,
        };
        entries
            .iter()
            .any(|e| e.module == crate::subscription::TURN_BY_TURN)
            .then_some(active)
    }
}

/// Session-level facts a host may use to arbitrate its other media paths.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionState {
    /// The HU wants video, even when waiting for a fresh keyframe.
    pub video_active: bool,
    /// Capture enabled after the local microphone control write completes.
    pub microphone_active: bool,
    /// From the first buffered prompt sample through the local end write.
    pub prompt_active: bool,
}

/// What the host is told as the session runs.
pub trait Delegate: Send + Sync {
    /// Read once per connection, before the head unit identifies itself.
    /// The advertised brand, model and textual SDK also enter the MD5 response.
    fn mobile_identity(&self, machine: &crate::machine::Machine) -> crate::proto::MobileIdentity {
        crate::proto::MobileIdentity {
            device: crate::proto::DeviceInfo {
                os: "Android".into(),
                brand: machine.name.clone(),
                model: machine.name.clone(),
                release: "10".into(),
                sdk_int: 29,
                bt_address: machine.bt_address.clone(),
            },
            manufacturer: machine.vendor.clone(),
            sdk: "29".into(),
            carlife_version: "8.9.0".into(),
            carlife_type: 1,
        }
    }

    /// Construct fresh state for each connection.
    fn behavior(&self) -> Box<dyn crate::SessionBehavior> {
        Box::new(crate::StandardBehavior::default())
    }

    /// Called before the handshake. Replace any previous handle. Never block
    /// this callback waiting for capacity or for the writer to make progress.
    fn connected(&self, _session: crate::SessionHandle) {}

    /// Synchronous observation, including raw input filtered by the behavior.
    fn event(&self, _event: Event) {}

    /// Raw gear code on CMD or VEHICLE, with the original frame timestamp if present.
    fn gear(&self, _gear: i32, _channel: u32, _timestamp_ms: Option<u32>) {}

    /// Called synchronously on change from an initially idle state. Return promptly.
    /// Clear session state on `session(false)` without waiting for a final snapshot.
    fn state_changed(&self, _state: SessionState) {}

    /// The selected format is available when Start is accepted, before the
    /// first playback write. None releases the host after the final local write.
    /// On non-muted takeover, call_changed(Some(mode)) precedes assistant_changed(None).
    /// The latter follows assistant teardown and precedes the call player INIT.
    /// Clear on session(false) too, as a disconnect can interrupt any write.
    fn call_changed(&self, _mode: Option<crate::CallMode>) {}

    /// Explicit turn selection and confirmed local state. None follows the
    /// last release write. On disconnect clear state in session(false).
    fn assistant_changed(&self, _state: Option<crate::AssistantState>) {}

    /// Called after local VR release writes complete, including VR_AUDIO_INTERRUPT
    /// after natural half-duplex Ch5 playback. A single assistant turn can
    /// release capture and playback separately. See assistant_changed for turn end.
    fn voice_released(&self) {}

    /// `true` once the car has been given our device information, `false` when
    /// the session ends for any reason. This is what opens and closes the
    /// CarPlay half.
    fn session(&self, up: bool);

    /// The size the car asked to be rendered at.
    fn screen_named(&self, width: u32, height: u32, fps: u32);

    /// The channel number the car reported, which `/info` answers from: a head
    /// unit that names itself gets the icon and label of the make it belongs to.
    fn channel_id(&self, channel: Option<&str>);

    /// The screen the operator picked, read again for each session because the
    /// page can change it while the program runs.
    fn screen_chosen(&self) -> ScreenOverride;

    /// What the channel table says about the screen behind this channel number.
    fn channel_entry(&self, channel: Option<&str>) -> ChannelEntry;

    /// The panel the page's physical size is worked out over, read again for
    /// each session like the screen: the diagonal and the percent it is scaled
    /// by. The default is the one a machine with no settings file has.
    fn physical(&self) -> crate::machine::Physical {
        crate::machine::Physical::default()
    }
}

/// Where the car's position goes, as a block of NMEA sentences: either a fix or
/// the sentences that withdraw one. The phone reads it as its own location.
pub trait Location: Send + Sync {
    fn fix(&self, nmea: &str);
}

/// Everything a session needs from the program it runs in.
pub struct Ports<'a> {
    /// Where the car's touch and panel keys go.
    pub input: Arc<dyn Input>,
    /// What the host is told as the session runs.
    pub delegate: &'a dyn Delegate,
    /// Fires when the phone's icon for us is tapped: on the phone that icon
    /// stands for the car's own interface, so the car is asked to show it.
    pub home: Arc<Notify>,
    /// The queues towards the car: what the other half produces and a session
    /// drains for as long as it runs.
    pub outlet: Arc<Outlet>,
    /// Where the session reports, for the page.
    pub report: Arc<Report>,
    /// Where the car's position goes, for the phone to read.
    pub location: Arc<dyn Location>,
    /// Where the car's microphone goes. The VR channel is the only one that runs
    /// both ways, so this is the only audio the car produces.
    pub voice: Arc<dyn Voice>,
}

/// The car's microphone, on its way to the phone.
///
/// One direction only, and synchronous: the samples arrive on the session's own
/// reader, which must not be held up by an encoder or by a socket. What the
/// phone asked for — a coding, a rate, a packet size — is not this side's to
/// know; it was told at the stream's SETUP.
///
/// Use [crate::HostCommand::Microphone] for standalone capture. During a
/// turn or call use [crate::AssistantCommand::Microphone] or
/// [crate::CallCommand::Microphone]. Delivery starts after the local
/// capture request completes and stops when the recorder is released.
pub trait Voice: Send + Sync {
    /// One block of the car's microphone, 16 kHz mono signed 16-bit
    /// little-endian, exactly as the VR channel carried it.
    fn mic(&self, pcm: &[u8]);
}
