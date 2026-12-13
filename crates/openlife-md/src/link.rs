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

    /// Synchronous observation only. Existing mapped commands still reach Input.
    fn event(&self, _event: Event) {}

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
