//! CarLife message adapters. Generated messages live in [crate::wire].
use crate::{now_playing::Track, wire};
use prost::{
    encoding::{decode_key, decode_length_delimiter, decode_varint, skip_field, WireType},
    Message,
};
use std::time::{SystemTime, UNIX_EPOCH};

/// `MSG_CMD_PROTOCOL_VERSION_MATCH_STATUS` — its single field, and the reply to
/// the car's opening version message.
pub fn protocol_version_match_status(match_status: i32) -> Vec<u8> {
    wire::VersionMatch {
        status: match_status,
        protocol_version: None,
    }
    .encode_to_vec()
}

/// There is one value, and the reference sends it.
pub const MATCH: i32 = 1;

/// The basic device fields in `MSG_CMD_MD_INFO`.
#[derive(Debug, Clone, Default)]
pub struct DeviceInfo {
    pub os: String,
    pub brand: String,
    pub model: String,
    pub release: String,
    pub sdk_int: i32,
    pub bt_address: String,
}

/// The identity advertised in MD_INFO and used to answer a v2 challenge.
/// Field mapping follows HeadSwap c531d54507fc512badfcce82034ef62d53f6cf6b,
/// `Handshake.kt` and `ProtocolHandshake.kt`.
#[derive(Debug, Clone, Default)]
pub struct MobileIdentity {
    pub device: DeviceInfo,
    pub sdk: String,
    pub manufacturer: String,
    pub carlife_version: String,
    pub carlife_type: i32,
}

impl MobileIdentity {
    pub fn encode(&self) -> Vec<u8> {
        wire::DeviceInfo {
            manufacturer: nonempty(&self.manufacturer),
            sdk: nonempty(&self.sdk),
            version_or_bt_name: nonempty(&self.carlife_version),
            carlife_type: Some(self.carlife_type),
            ..(&self.device).into()
        }
        .encode_to_vec()
    }
}

fn nonempty(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_owned())
}

impl From<&DeviceInfo> for wire::DeviceInfo {
    fn from(info: &DeviceInfo) -> Self {
        Self {
            os: nonempty(&info.os),
            brand: nonempty(&info.brand),
            model: nonempty(&info.model),
            release: nonempty(&info.release),
            sdk_int: (info.sdk_int != 0).then_some(info.sdk_int),
            bt_address: nonempty(&info.bt_address),
            ..Self::default()
        }
    }
}

/// What the car asks for and what we agree to, the same `CarlifeVideoEncoderInfo`
/// in both directions.
pub use wire::VideoEncoderInfo;

pub fn video_encoder_info(info: VideoEncoderInfo) -> Vec<u8> {
    info.encode_to_vec()
}

/// `MSG_CMD_MD_AUTHEN_RESPONSE` — the answer to the car's authentication
/// challenge, which is `carlife::auth`'s business to produce.
pub fn authen_response(encrypt_value: &str) -> Vec<u8> {
    wire::AuthenResponse {
        encrypt_value: nonempty(encrypt_value),
    }
    .encode_to_vec()
}

/// `MSG_CMD_MD_AUTHEN_RESULT`.
pub fn authen_result(authenticated: bool) -> Vec<u8> {
    wire::AuthenResult {
        authenticated: Some(authenticated),
    }
    .encode_to_vec()
}

/// `MSG_CMD_VIDEO_ENCODER_FRAME_RATE_CHANGE_DONE`.
pub fn frame_rate(rate: i32) -> Vec<u8> {
    wire::VideoFrameRate {
        frame_rate: Some(rate),
    }
    .encode_to_vec()
}

/// `MSG_MEDIA_INIT` — the media channel's `CarlifeMusicInit`, which is what the
/// PCM that follows is. All three fields are required by the phone's own schema,
/// so all three are written.
///
/// `MSG_NAVI_TTS_INIT` carries `CarlifeTTSInit`, which is the same three fields
/// under another name: a rate, a channel count and a sample width, and the car
/// sets a player up from them the same way. One function writes both.
///
/// Nothing else about either channel is negotiated, and the car sets a player up
/// from these two numbers alone, so how it reads them is the whole of it.
/// CarLife-Android-Vehicle's `AudioTrackManagerSingle` reads each one exactly one
/// way: `channelConfig` is the channel count, with 1 mono and 2 stereo; and
/// `sampleFormat` is the width of a sample in bits, with 8 meaning 8-bit and
/// anything else meaning 16 — which is why the width is written down rather than
/// a code. Both readings are still unconfirmed against a real car.
pub fn media_init(rate: u32, channels: u16) -> Vec<u8> {
    wire::AudioInit {
        sample_rate: rate as i32,
        channels: channels.into(),
        bits_per_sample: 16,
    }
    .encode_to_vec()
}

/// `MSG_CMD_MEDIA_PROGRESS_BAR` — where the panel's bar belongs in the song.
///
/// `CarlifeMediaProgressBar` is the position in milliseconds and an optional
/// line of lyric. The lyric is left out: the phone this side bridges has none,
/// and a field that says nothing is better absent than empty.
///
/// Milliseconds is what the phone's own app writes for every car but a handful
/// of Hyundai and Kia channels, which it divides down to seconds
/// (`MusicInfoSender.isSecondVehi`). This side has no such list and writes the
/// unit the schema names.
pub fn media_progress_bar(elapsed_ms: i32) -> Vec<u8> {
    wire::MediaProgressBar {
        elapsed_ms,
        lyric: None,
    }
    .encode_to_vec()
}

/// The largest cover the car's media message may carry.
///
/// The song and its cover travel in one command-channel message, whose body the
/// car caps at 40 KB. The reference app keeps a cover under 30 KB, re-compressing
/// it until it fits and falling back to a built-in placeholder when it will not.
/// This layer does not re-compress: the program makes a cover fit before it gets
/// here, and one that still does not is left out rather than sent as a message
/// the car cannot take.
pub const MAX_ARTWORK: usize = 30 * 1024;

/// `MSG_CMD_MEDIA_INFO` — what the car's panel is told about the song that is
/// playing. The guide calls this one "当前歌曲播放信息" and says the refresh is
/// "开始播放或者切换歌曲时" (guide §13.2).
///
/// `CarlifeMediaInfo` is nine fields and the guide calls every one of them
/// required, so all nine are written whether or not there is a value behind
/// them: the car's parser drops a body that is missing one, whole, and a song it
/// is not told about is not a song it shows.
///
/// `source` is not the app's name, however the field is described: the
/// reference app writes the moment the message was built there whenever its
/// music source gives it no URL to name instead (`MusicInfoSender`
/// `sendMusicInfoToVehicle`), and this bridge's music source is CarPlay, which
/// has no URL to give. The app is on the page, not on this wire. `songId` is the
/// same `"-1"`, for a music source with no id, and `playlistNum` and `mode` are
/// what a reference phone reports for a song playing out of no queue: no count,
/// and a playlist that repeats. `duration` goes as zero until the phone has
/// said it.
///
/// `duration` is in seconds, which is the unit the guide gives it, and
/// `albumArt` is the cover as the phone transferred it — a file, not a bitmap
/// this side drew. A song whose app sent none carries the field with nothing in
/// it, which is the body the phone itself sends when it has no picture for the
/// song: the field is required, so it is present either way, and an empty one is
/// a blank panel rather than a body the car drops.
pub fn media_info(track: &Track, album_art: &[u8], source: &str) -> Vec<u8> {
    wire::MediaInfo {
        source: source.into(),
        song: track.song.clone().unwrap_or_default(),
        artist: track.artist.clone().unwrap_or_default(),
        album: track.album.clone().unwrap_or_default(),
        album_art: album_art.to_vec(),
        duration: track.duration_s.unwrap_or(0),
        playlist_num: 0,
        song_id: SONG_ID_NONE.into(),
        mode: PLAYMODE_REPEATE_ALL,
    }
    .encode_to_vec()
}

/// `PlayMode`. The phone has no such attribute, so what goes out is the mode a
/// reference phone reports while its queue plays on.
pub const PLAYMODE_REPEATE_ALL: i32 = 2;

/// What the reference app writes for `songId` when its music source gives no id.
/// The phone behind this bridge never gives one — see `crate::playing` — and a
/// field left out is a body the car drops rather than a song with no id.
pub const SONG_ID_NONE: &str = "-1";

/// What the reference app writes for `media_info`'s `source` when its music
/// source gives no URL: the moment the message was built, in milliseconds.
pub fn source_stamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string()
}

/// `MSG_CMD_MODULE_STATUS` — the state of this device's own modules, which the
/// car hears when it changes and not per message.
///
/// The body is `CarlifeModuleStatusList`: a count and that many
/// `CarlifeModuleStatus`, which is two required ints — which module, and what
/// state it is in. A change of one module's state is a list of one entry; what a
/// session opens with is the whole list at rest. The guide's `ModuleId` numbers
/// the phone's modules and `NaviState` the states navigation is in (guide §10.2,
/// table in the command-channel list).
pub fn module_status(module_id: i32, status_id: i32) -> Vec<u8> {
    module_statuses(&[(module_id, status_id)])
}

/// The same list, with one entry per module.
pub fn module_statuses(states: &[(i32, i32)]) -> Vec<u8> {
    wire::ModuleStatusList {
        count: states.len() as i32,
        entries: states
            .iter()
            .map(|&(module, state)| wire::ModuleStatus {
                module: Some(module),
                state: Some(state),
            })
            .collect(),
    }
    .encode_to_vec()
}

/// `CARLIFE_PHONE_MODULE_ID`: the module a call rings on. Nothing here answers
/// one, so its state is only ever the idle one — see `modules_at_rest`.
pub const PHONE_MODULE: i32 = 1;

/// `CARLIFE_NAVI_MODULE_ID`: the navigation module.
pub const NAVI_MODULE: i32 = 2;

/// `CARLIFE_MUSIC_MODULE_ID`: the module playing the song, whose state follows
/// whether the song is moving.
pub const MUSIC_MODULE: i32 = 3;

/// `CARLIFE_VR_MODULE_ID`: the assistant's module. Its running state is what
/// tells the car that the voice channel is live, which is what makes it hold
/// the music down for the length of a request.
pub const VR_MODULE: i32 = 4;

/// `VRStatus.RUNNING`: a request or a call is being carried. `MODULE_IDLE` is
/// the state it returns to, and the only other one this side reports.
pub const VR_RUNNING: i32 = 1;

/// `MusicState`. `IDLE` is a song that is not moving through its own time and
/// `RUNNING` one that is — the same distinction the car's own pause and play
/// messages carry.
pub const MUSIC_IDLE: i32 = 0;
pub const MUSIC_RUNNING: i32 = 1;

/// `NaviState.IDLE`: no active navigation.
pub const NAVI_IDLE: i32 = 0;

/// `NaviState.RUNNING`: navigation is active.
pub const NAVI_RUNNING: i32 = 1;

/// Explicit navigation stop (CarLife-Android-Vehicle NAVI_STATUS_STOP).
pub const NAVI_STOP: i32 = 2;

/// `PhoneState.IDLE` and `VRState.IDLE`: the state the two modules above are in
/// whenever this side has anything to say about them.
pub const MODULE_IDLE: i32 = 0;

/// The whole of what this device has to say about its own modules when a session
/// opens: the phone, the navigation, the song and the assistant, all four idle,
/// in one message rather than four.
///
/// The microphone is not in the list. Its state says where the voice is taken
/// from, and nothing here has a microphone of its own to report one for.
pub fn modules_at_rest() -> Vec<u8> {
    module_statuses(&[
        (PHONE_MODULE, MODULE_IDLE),
        (NAVI_MODULE, NAVI_IDLE),
        (MUSIC_MODULE, MUSIC_IDLE),
        (VR_MODULE, MODULE_IDLE),
    ])
}

/// `MSG_CMD_CARLIFE_DATA_SUBSCRIBE_DONE` — this device's answer to the car's
/// question about the data it can subscribe to.
///
/// `CarlifeSubscribeMobileCarLifeInfoList` is a count and that many
/// `{moduleID, supportFlag}` entries, and the answer carries one entry per
/// module the car asked about. `frequency` is left out: the car sets the rate
/// for the data it subscribes to, and nothing here produces a rate of its own.
pub fn data_subscribe_done(modules: &[(i32, bool)]) -> Vec<u8> {
    crate::subscription::encode_entries(modules.iter().map(|&(module, supported)| {
        crate::Subscription {
            module,
            supported: Some(supported),
            frequency: None,
        }
    }))
}

/// `MSG_CMD_CAR_DATA_SUBSCRIBE_START` — this device asking the car to start
/// reporting one module of its own data.
///
/// The body is a bare `CarlifeVehicleInfo` and not the list the same family's
/// answer carries: that is what the phone sends, and the head unit's own parser
/// reads it as one entry (`CarLife-Android-Vehicle`'s `CarlifeActivity`).
/// `frequency` is 0 for the same reason — it is what the phone sends, and the
/// reference head unit reads it as "on every change".
pub fn car_data_subscribe_start(module: i32, flag: i32, frequency: i32) -> Vec<u8> {
    wire::VehicleInfo {
        module,
        flag: Some(flag),
        frequency: Some(frequency),
        support_flag: None,
    }
    .encode_to_vec()
}

/// `ModuleID.CAR_DATA_GPS`: the car's own position, which is the one module this
/// bridge does anything with. The other five — speed, gyroscope, acceleration,
/// gear, oil — are read by the phone's own navigation and are left alone.
pub const CAR_DATA_GPS: i32 = 0;

/// `ModuleID.CAR_DATA_VELOCITY`: the same answer's second module. It is asked for
/// as well, because the phone asks: this car reports it unasked, and one that
/// reports only what it was asked for would otherwise never send a speed.
pub const CAR_DATA_VELOCITY: i32 = 1;

// --------------------------------------------------------- what comes down ---

/// The car's `MSG_CMD_MODULE_CONTROL`: which of this device's modules it wants
/// changed, and to what state. The two fields are the same pair
/// `MSG_CMD_MODULE_STATUS` reports in, read as a request rather than as news.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModuleControl {
    pub module: i32,
    pub state: i32,
}

impl ModuleControl {
    /// A control command contains one pair, unlike the status list.
    pub fn encode(self) -> Vec<u8> {
        wire::ModuleStatus {
            module: Some(self.module),
            state: Some(self.state),
        }
        .encode_to_vec()
    }

    pub fn decode(body: &[u8]) -> Option<Self> {
        let msg = wire::ModuleStatus::decode(body).ok()?;
        Some(Self {
            module: msg.module?,
            state: msg.state?,
        })
    }
}

/// Require exactly one major and one minor before accepting a handshake.
/// Unknown fields are allowed, but the entire message must decode.
pub fn checked_protocol_version(mut body: &[u8]) -> Option<(i32, i32)> {
    let (mut major, mut minor) = (None, None);
    while !body.is_empty() {
        let (tag, kind) = decode_key(&mut body).ok()?;
        match (tag, kind) {
            (1, WireType::Varint) if major.is_none() => {
                major = Some(i32::try_from(decode_varint(&mut body).ok()?).ok()?)
            }
            (2, WireType::Varint) if minor.is_none() => {
                minor = Some(i32::try_from(decode_varint(&mut body).ok()?).ok()?)
            }
            (1 | 2, _) => return None,
            _ => skip_field(kind, tag, &mut body, Default::default()).ok()?,
        }
    }
    Some((major.filter(|n| *n > 0)?, minor?))
}

/// A single UTF-8 `randomValue` from `MSG_CMD_HU_AUTHEN_REQUEST`.
pub fn decode_authen_request(mut body: &[u8]) -> Option<&str> {
    let mut challenge = None;
    while !body.is_empty() {
        let (tag, kind) = decode_key(&mut body).ok()?;
        if tag != 1 {
            skip_field(kind, tag, &mut body, Default::default()).ok()?;
            continue;
        }
        if challenge.is_some() || kind != WireType::LengthDelimited {
            return None;
        }
        let len = decode_length_delimiter(&mut body).ok()?;
        challenge = Some(std::str::from_utf8(body.split_off(..len)?).ok()?);
    }
    challenge
}

/// The car's verdict from `MSG_CMD_HU_AUTHEN_RESULT`.
pub fn decode_authen_result(body: &[u8]) -> Option<bool> {
    wire::AuthenResult::decode(body).ok()?.authenticated
}

pub fn decode_error_code(body: &[u8]) -> Option<String> {
    wire::ErrorCode::decode(body).ok()?.error_code
}

pub fn decode_gear(body: &[u8]) -> Option<i32> {
    wire::GearInfo::decode(body).ok()?.gear
}

/// `MSG_CMD_CAR_GPS`: the car's position, in the units the message is defined in.
///
/// Every field is `required` in the car's own schema, so a body that stops early
/// is a body holding zeroes, and that is how it is read. The units are the
/// guide's: coordinates in a millionth of a degree, height in a tenth of a metre,
/// speed in a hundredth of a kilometre an hour, and heading in a tenth of a
/// degree. Nothing here is converted; the page turns them into degrees and
/// metres, and so would anything that hands the fix on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CarGps {
    /// 1 while the receiver has a fix. A car with none sends `-1`, which is the
    /// unsigned field's `0xFFFF_FFFF`.
    pub antenna_state: i32,
    pub latitude: i32,
    pub longitude: i32,
    pub height: i32,
    pub speed: u32,
    pub heading: u32,
    /// Metres, and the two the receiver is least likely to fill.
    pub hor_pos_error: u32,
    pub vert_pos_error: u32,
    /// The date and time of the fix, in UTC — a GPS receiver reports UTC, and
    /// nothing in the message names a zone.
    pub year: i32,
    pub month: i32,
    pub day: i32,
    pub hour: i32,
    pub minute: i32,
    pub second: i32,
    /// The same instant in milliseconds since the epoch, which is the field the
    /// phone's own consumer reads.
    pub timestamp_ms: u64,
}

impl From<wire::Gps> for CarGps {
    fn from(msg: wire::Gps) -> Self {
        CarGps {
            antenna_state: msg.antenna_state() as i32,
            latitude: msg.latitude(),
            longitude: msg.longitude(),
            height: msg.height(),
            speed: msg.speed() as u32,
            heading: msg.heading() as u32,
            hor_pos_error: msg.hor_pos_error() as u32,
            vert_pos_error: msg.vert_pos_error() as u32,
            year: msg.year() as i32,
            month: msg.month() as i32,
            day: msg.day() as i32,
            hour: msg.hour() as i32,
            minute: msg.minute() as i32,
            second: msg.second() as i32,
            timestamp_ms: msg.timestamp_ms(),
        }
    }
}

/// `MSG_CMD_TOUCH_ACTION`: one finger, moving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchAction {
    /// 0 down, 1 up, 2 move.
    pub action: i32,
    pub x: i32,
    pub y: i32,
}

/// `MSG_CMD_VIDEO_ENCODER_FRAME_RATE_CHANGE`.
pub fn decode_frame_rate(body: &[u8]) -> Option<i32> {
    wire::VideoFrameRate::decode(body).ok()?.frame_rate
}
