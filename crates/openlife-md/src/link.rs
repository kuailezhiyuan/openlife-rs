//! What the CarLife half needs from the program it runs in, and what it tells it.
//!
//! The host implements all of it. Nothing here knows how the other half of the
//! bridge works.

use std::io;

use futures_util::future::BoxFuture;

use crate::channels::ChannelEntry;
use crate::machine::ScreenOverride;
use openlife_proto::press::Command;

/// Where the car's touch and panel keys go. The receiver is the CarPlay half,
/// so a key pressed in the car arrives at the phone by the road any other key
/// would.
pub trait Input: Send + Sync {
    fn press(&self, command: Command) -> BoxFuture<'_, io::Result<()>>;
}

/// Data sources the host explicitly offers for HU subscriptions. With both
/// disabled, existing unsolicited now-playing updates remain unchanged.
#[derive(Default, Clone, Copy, Debug)]
pub struct Subscriptions {
    pub navigation: bool,
    pub media: bool,
}

/// Protocol observations and connection-local navigation notifications.
/// Since 0.1.0, exhaustive matches must also handle the two navigation variants.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Initial module states have been accepted by the transport.
    NavigationReady,
    /// One accepted turn-by-turn START or STOP, including repeated requests.
    NavigationSubscription(crate::NavigationSubscription),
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

    /// Host defaults for this connection. The channel is unknown until
    /// the head unit sends its statistics. Matching rules belong to the host.
    fn policy_override(&self, _channel: Option<&str>) -> crate::policy::PolicyPatch {
        crate::policy::PolicyPatch::default()
    }

    /// Called once per connection. Each value replaces the entire runtime
    /// patch. Closing the sender retains the last snapshot for this session.
    fn policy_updates(&self) -> Option<tokio::sync::watch::Receiver<crate::policy::PolicyPatch>> {
        None
    }

    /// Called once when a connection acquires the video queue, before handshake.
    /// Keep the handle to observe state. Return [crate::KeyframeHandling::External]
    /// to schedule requests outside MD. Do not block this synchronous callback.
    /// Connections without a video reader receive no handle.
    fn video(&self, _control: crate::VideoControl) -> crate::KeyframeHandling {
        crate::KeyframeHandling::Builtin
    }

    /// Called once per connection before the handshake. Retain the handle
    /// and return [crate::AudioMode::Controlled] to replace outlet voice control.
    /// Use [crate::AudioControl::try_submit] here and await receipts elsewhere.
    fn audio(&self, _control: crate::AudioControl) -> crate::AudioMode {
        crate::AudioMode::Legacy
    }

    /// Forward prompt boundaries to an optional coordinator. Never wait here.
    /// Only Ch4 pauses while the coordinator decides how to start this prompt.
    /// The default plays immediately without requesting write confirmations.
    fn tts(&self, event: crate::TtsEvent) -> io::Result<()> {
        if let crate::TtsEvent::Starting(reply) = event {
            reply
                .send(crate::TtsMode::Direct)
                .expect("local TTS receiver");
        }
        Ok(())
    }

    /// Each call begins a new connection. Replace the previous controller and
    /// its session state. A disconnect before initialization does not trigger
    /// `session(false)` but still resolves [crate::NavigationControl::closed].
    /// Retain the handle to opt into commands and events. To offer turn-by-turn
    /// data, also enable navigation in [Self::subscriptions].
    fn navigation(&self, _control: crate::NavigationControl) {}

    /// Runs synchronously inside the single writer loop. Never block on queue
    /// capacity or wait for a navigation result here: doing so deadlocks the
    /// writer. Forward events to a separate task or use nonblocking
    /// [crate::NavigationControl::try_submit] and await the receipt elsewhere.
    /// Existing mapped commands still reach Input::press.
    fn event(&self, _event: Event) {}
    /// Read once per connection.
    fn subscriptions(&self) -> Subscriptions {
        Subscriptions::default()
    }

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

/// The car's microphone, on its way to the phone.
///
/// One direction only, and synchronous: the samples arrive on the session's own
/// reader, which must not be held up by an encoder or by a socket. What the
/// phone asked for — a coding, a rate, a packet size — is not this side's to
/// know; it was told at the stream's SETUP.
///
/// By default the microphone follows outlet voice playback. In controlled
/// mode [crate::AudioCommand::MicStart] and [crate::AudioCommand::MicEnd]
/// independently delimit microphone delivery.
pub trait Voice: Send + Sync {
    /// One block of the car's microphone, 16 kHz mono signed 16-bit
    /// little-endian, exactly as the VR channel carried it.
    fn mic(&self, pcm: &[u8]);
}
