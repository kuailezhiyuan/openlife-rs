//! Inbound head-unit message dispatch and peripheral decoders.

use std::fmt::Write as _;

use anyhow::Result;
use openlife_proto::input::*;
use openlife_proto::press::{Command, PHONE_DROP, PHONE_HOOK_SWITCH, PHONE_MUTE};
use openlife_proto::service::*;
use openlife_proto::transport::Sender;
use tokio::time::Instant;

use super::behavior::{KeyframeReason, SessionEvent, VideoEncoderState};
use super::gps;
use super::handshake::HandshakeEvent;
use super::panel::PanelInput;
use super::{clock, Encoder, Session, FALLBACK, MAX_FPS, MIN_FPS};
use crate::link::Event;
use crate::report::{Geometry, Physical, Statistic};
use crate::{frame, names, proto};
use openlife_proto::{
    vehicle::{Gps, Speed},
    wire, VehicleData,
};

fn decode_body<T: wire::Message + Default>(message: &frame::Message) -> Option<T> {
    T::decode(message.body.as_slice())
        .inspect_err(
            |error| tracing::warn!(service=message.service_type,%error,"invalid CarLife message"),
        )
        .ok()
}

/// A panel key as one of the commands the CarPlay side sends, or nothing when the
/// key is the car's own business.
///
/// A head unit is full of keys a phone has no use for — its radio, its
/// navigation, its own volume — and those are not mistakes to report: they are the
/// car's, and they stop here. A `move` key is one of the four directions a phone
/// has; a `selector` key is the knob's wheel, one tick each way, which is a
/// scroll rather than a direction.
pub(super) fn command_for(key: i32) -> Option<Command> {
    Some(match key {
        KEY_HOME | KEY_MAIN => Command::Home,
        KEY_BACK => Command::Back,
        KEY_OK => Command::Select,
        KEY_MOVE_LEFT => Command::Left,
        KEY_MOVE_RIGHT => Command::Right,
        KEY_MOVE_UP => Command::Up,
        KEY_MOVE_DOWN => Command::Down,
        KEY_SELECTOR_PREVIOUS => Command::Wheel(-1),
        KEY_SELECTOR_NEXT => Command::Wheel(1),
        KEY_SEEK_SUB => Command::Prev,
        KEY_SEEK_ADD => Command::Next,
        KEY_MEDIA_START => Command::Play,
        KEY_MEDIA_STOP => Command::Pause,
        KEY_VR_START => Command::Siri,
        KEY_PHONE_CALL => Command::Telephony(PHONE_HOOK_SWITCH),
        KEY_PHONE_END => Command::Telephony(PHONE_DROP),
        KEY_MUTE => Command::Telephony(PHONE_MUTE),
        _ => return None,
    })
}

/// Standard media controls take precedence over profile mappings.
pub(super) fn command_for_control(control: proto::ModuleControl) -> Option<Command> {
    match (control.module, control.state) {
        (proto::MUSIC_MODULE, proto::MUSIC_IDLE) => Some(Command::Pause),
        (proto::MUSIC_MODULE, proto::MUSIC_RUNNING) => Some(Command::Play),
        _ => None,
    }
}

/// What a control or a panel key became, as the log names it.
pub(super) fn action_name(command: Option<Command>) -> &'static str {
    match command {
        Some(Command::Play) => "play",
        Some(Command::Pause) => "pause",
        Some(Command::Next) => "next",
        Some(Command::Prev) => "prev",
        Some(Command::Home) => "home",
        Some(Command::Back) => "back",
        Some(Command::Select) => "select",
        Some(Command::Left) => "left",
        Some(Command::Right) => "right",
        Some(Command::Up) => "up",
        Some(Command::Down) => "down",
        Some(Command::Wheel(ticks)) if ticks < 0 => "wheel_prev",
        Some(Command::Wheel(_)) => "wheel_next",
        Some(Command::Siri) => "siri",
        Some(Command::Telephony(PHONE_HOOK_SWITCH)) => "call",
        Some(Command::Telephony(PHONE_DROP)) => "hang_up",
        Some(Command::Telephony(PHONE_MUTE)) => "mute",
        _ => "none",
    }
}

/// A list of CarLife data modules as indexed fields, `moduleID_0=0(turn_by_turn)`
/// and one more for each in the list.
///
/// The three messages of the family carry the same list, so one reader writes
/// them all.
pub(super) fn listed(modules: &[i32]) -> String {
    let mut out = String::new();
    for (index, module) in modules.iter().enumerate() {
        let _ = write!(
            out,
            " moduleID_{index}={module}({})",
            names::carlife_data(*module)
        );
    }
    out
}

/// Bytes as one run of lowercase hex, which is the shape a protobuf decoder is
/// fed and the shape a person reads a frame's head out of.
pub(super) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

impl<W: Sender> Session<'_, W> {
    /// The bytes of a frame this code could not read, as the one line that says
    /// so.
    ///
    /// Every other line says what the car meant in the protocol's own words.
    /// This one says what it sent instead, for a type with no arm of its own and
    /// for a channel nothing here reads, so that a message nobody has words for
    /// is still something to work from. Only the first few dozen bytes of it:
    /// enough to see where the head ends and the body starts, and a session that
    /// is running is one of sixty frames a second.
    fn unknown(&self, chunk: &frame::Chunk, service_type: Option<u32>, reason: &str) {
        const SHOWN: usize = 64;
        // The head is taken off when it parses, so that what the line calls the
        // body is what a decoder is fed rather than the header in front of it.
        let decoded = frame::decode(chunk.channel, &chunk.body);
        let body = decoded
            .as_ref()
            .map_or(&chunk.body[..], |message| &message.body[..]);
        let body = hex(&body[..body.len().min(SHOWN)]);
        match service_type {
            Some(service_type) => tracing::debug!(
                "carlife.msg.recv_unknown channel={} service_type={} bytes={} body={body} \
                 reason={reason}",
                chunk.channel,
                names::ServiceType(service_type),
                chunk.body.len()
            ),
            None => tracing::debug!(
                "carlife.msg.recv_unknown channel={} bytes={} body={body} reason={reason}",
                chunk.channel,
                chunk.body.len()
            ),
        }
    }

    /// One message from the car.
    pub(super) async fn handle(&mut self, chunk: frame::Chunk) -> Result<()> {
        if let Some(native) = &mut self.native {
            if matches!(chunk.channel, frame::MEDIA | frame::TTS | frame::VR) {
                frame::validate_inner(chunk.channel, &chunk.body)?;
                native.deliver(chunk);
                return Ok(());
            }
        }
        if !matches!(chunk.channel, frame::CMD | frame::VEHICLE) {
            self.other_channel(chunk).await;
            return Ok(());
        }
        let Some(message) = frame::decode(chunk.channel, &chunk.body) else {
            tracing::warn!(
                "carlife.command_dropped channel={} reason=decode_failed bytes={} body={}",
                chunk.channel,
                chunk.body.len(),
                hex(&chunk.body)
            );
            return Ok(());
        };
        if chunk.channel == frame::VEHICLE && !is_vehicle_data(message.service_type) {
            self.unknown(&chunk, Some(message.service_type), "unhandled_vehicle_data");
            return Ok(());
        }
        if !frame::from_car(message.service_type) {
            self.unknown(&chunk, Some(message.service_type), "direction_bit_clear");
            return Ok(());
        }

        if let Some(native) = &mut self.native {
            match message.service_type {
                HU_MODULE_CONTROL
                | HU_PAUSE_MEDIA
                | HU_MIC_RECORD_PREPARE_DONE
                | HU_MIC_SOUND_EFFECT_DONE
                | HU_STATE_CHANGE_DONE
                | HU_LAUNCH_MODE_NORMAL
                | HU_LAUNCH_MODE_PHONE
                | HU_LAUNCH_MODE_MAP
                | HU_LAUNCH_MODE_MUSIC => {
                    native.deliver(chunk);
                    return Ok(());
                }
                HU_FEATURE_CONFIG_RESPONSE | HU_ERROR_CODE => native.deliver(chunk.clone()),
                _ => {}
            }
        }
        let report_vehicle = |data: Option<VehicleData>| {
            if let Some(data) = data {
                self.ports.delegate.event(Event::Vehicle {
                    channel: chunk.channel,
                    timestamp_ms: message.timestamp_ms,
                    data,
                });
            } else {
                tracing::warn!(service = message.service_type, "incomplete vehicle event");
            }
        };
        match message.service_type {
            HU_GEAR_INFO | HU_CAR_DATA_GEAR => match proto::decode_gear(&message.body) {
                Some(gear) => self
                    .ports
                    .delegate
                    .gear(gear, chunk.channel, message.timestamp_ms),
                None => tracing::warn!(service = message.service_type, "invalid gear report"),
            },
            HU_CAR_GYROSCOPE | HU_CAR_ACCELERATION | HU_CAR_OIL => {
                report_vehicle(VehicleData::decode(message.service_type, &message.body))
            }
            HU_PROTOCOL_VERSION => {
                self.handshake(HandshakeEvent::Version {
                    body: &message.body,
                    previous: self.car_version,
                })
                .await?
            }
            HU_INFO => {
                let Some(info) = decode_body::<wire::DeviceInfo>(&message) else {
                    return Ok(());
                };
                tracing::info!(
                    "carlife.msg.recv service_type={} os={:?} manufacturer={:?} model={:?} \
                     release={:?} btaddress={:?} btname={:?}",
                    names::ServiceType(HU_INFO),
                    info.os(),
                    info.manufacturer(),
                    info.model(),
                    info.release(),
                    info.bt_address(),
                    info.version_or_bt_name()
                );
                self.handshake(HandshakeEvent::HuInfo {
                    version: self.car_version,
                })
                .await?;
            }
            HU_STATISTIC_INFO => {
                let Some(info) = decode_body::<wire::StatisticsInfo>(&message) else {
                    return Ok(());
                };
                // `connect_time` is reported as-is: the field is an int32 and
                // neither the guide nor the head-unit library says in what unit.
                tracing::info!(
                    "carlife.msg.recv service_type={} cuid={:?} versionName={:?} \
                     versionCode={} channel={:?} connectCount={} connectSuccessCount={} \
                     connectTime={}",
                    names::ServiceType(HU_STATISTIC_INFO),
                    info.cuid,
                    info.version_name,
                    info.version_code,
                    info.channel,
                    info.connect_count,
                    info.connect_success_count,
                    info.connect_time
                );
                self.status.with(|s| {
                    s.carlife.statistic = Some(Statistic {
                        cuid: info.cuid,
                        version_name: info.version_name,
                        version_code: info.version_code,
                        channel: info.channel.clone(),
                        connect_count: info.connect_count,
                        connect_success_count: info.connect_success_count,
                        connect_time: info.connect_time,
                    });
                });
                // `/info` is answered from this: the channel picks the icon and
                // the label the phone shows for us.
                self.ports.delegate.channel_id(Some(&info.channel));
                // What the table says about this car's panel. The number arrives
                // here and nowhere else, so it is read here: the size is what
                // stands in for the one the car will name. Nothing is reported
                // from it — `INIT_DONE` is where the screen is settled, and it is
                // settled in one place.
                self.channel_entry = self.ports.delegate.channel_entry(Some(&info.channel));
                if let Some(preset) = self.channel_entry.preset {
                    tracing::info!(
                        "carlife.panel_preset width={} height={} frameRate={} source=channel_map",
                        preset.width,
                        preset.height,
                        preset.fps
                    );
                }
                self.car_channel = Some(info.channel);
                self.handshake(HandshakeEvent::Statistics { online: self.up })
                    .await?;
                self.dispatch(SessionEvent::ChannelId(self.car_channel.clone()))
                    .await?;
                self.configure_video_queue();
            }
            HU_FEATURE_CONFIG_RESPONSE => {
                let Some(list) = decode_body::<wire::FeatureConfigList>(&message) else {
                    return Ok(());
                };
                let configs: Vec<_> = list
                    .entries
                    .into_iter()
                    .filter_map(|item| Some((item.key?, item.value?)))
                    .collect();
                // One line for the answer, with the car's own keys: the message
                // is a map, and a map read a key per line is a message nobody
                // can see the shape of.
                let mut said = format!(
                    "carlife.msg.recv service_type={} cnt={}",
                    names::ServiceType(HU_FEATURE_CONFIG_RESPONSE),
                    configs.len()
                );
                for (key, value) in &configs {
                    let _ = write!(said, " {key}={value}");
                }
                tracing::info!("{said}");
                self.behavior.feature_configs(&configs);
                self.status.with(|s| s.carlife.features = configs);
            }
            // The car's answer to the question asked as the session opened: the
            // modules it can report. Two of them are asked to start — the
            // position, which this bridge hands to the phone, and the speed,
            // which nothing here consumes. The other four are the phone's own
            // navigation's business and nothing here reads them.
            HU_CAR_DATA_SUBSCRIBE_DONE => {
                let Some(list) = decode_body::<wire::VehicleInfoList>(&message) else {
                    return Ok(());
                };
                let offered = list.entries;
                // What is asked for back: the position when the car named a
                // datum this side can hand on, the speed whether or not it did —
                // nothing here consumes the speed, but a car that reports only
                // what it was asked for would send none at all, and this is the
                // ask a phone makes.
                let gps = offered
                    .iter()
                    .find(|info| info.module == proto::CAR_DATA_GPS);
                let asked = gps.is_none_or(|info| matches!(info.flag(), 1 | 2));
                let mut said = format!(
                    "carlife.msg.recv service_type={} cnt={}",
                    names::ServiceType(HU_CAR_DATA_SUBSCRIBE_DONE),
                    offered.len()
                );
                for (index, info) in offered.iter().enumerate() {
                    let _ = write!(
                        said,
                        " moduleID_{index}={}({})",
                        info.module,
                        names::car_data(info.module)
                    );
                    // The flag is a coordinate system on the position module and
                    // an opaque one everywhere else, so it is only named there.
                    if info.module == proto::CAR_DATA_GPS {
                        let _ = write!(
                            said,
                            " flag_{index}={}({})",
                            info.flag(),
                            names::coordinate_system(info.flag())
                        );
                    } else {
                        let _ = write!(said, " flag_{index}={}", info.flag());
                    }
                    let _ = write!(said, " frequency_{index}={}", info.frequency());
                }
                if asked {
                    tracing::info!("{said} action=subscribe");
                } else {
                    // A phone only takes a GPS module in one of the two datums it
                    // knows, so a car naming a third is not asked for the reports
                    // it would refuse anyway.
                    tracing::warn!("{said} action=none reason=coordinate_system");
                }
                // What every report after this one is in: 1 is WGS84, 2 is the
                // datum Chinese maps are drawn in.
                if let Some(info) = gps.filter(|info| matches!(info.flag(), 1 | 2)) {
                    self.gcj02 = info.flag() == 2;
                    let body = proto::car_data_subscribe_start(proto::CAR_DATA_GPS, info.flag(), 0);
                    self.send(CAR_DATA_SUBSCRIBE_START, &body).await?;
                }
                // The speed's flag is not a coordinate system, so it is only
                // handed back as it came.
                if let Some(info) = offered
                    .iter()
                    .find(|info| info.module == proto::CAR_DATA_VELOCITY)
                {
                    let body =
                        proto::car_data_subscribe_start(proto::CAR_DATA_VELOCITY, info.flag(), 0);
                    self.send(CAR_DATA_SUBSCRIBE_START, &body).await?;
                }
            }
            // The car's own speed, which it reports on its own clock rather than
            // on a request. Nothing here acts on the number, so it is a line only
            // when it is the first one; the stamp on it is the only real time
            // this board ever hears, so that is acted on — see `adopt_clock`.
            HU_CAR_VELOCITY => {
                let Some(speed) = decode_body::<wire::Speed>(&message) else {
                    return Ok(());
                };
                report_vehicle(Speed::from_wire(speed).map(VehicleData::Speed));
                self.status.with(|s| s.carlife.speed = Some(speed.speed()));
                if !self.speed_seen {
                    self.speed_seen = true;
                    tracing::info!(
                        "carlife.msg.recv service_type={} speed={} timeStamp={}",
                        names::ServiceType(HU_CAR_VELOCITY),
                        speed.speed(),
                        clock(speed.timestamp_ms())
                    );
                }
                if let Some(set_clock) = self.set_clock {
                    set_clock(speed.timestamp_ms());
                }
            }
            // The car's position, at the rate it reports at. Two consumers: the
            // page, and the phone, which takes a fix only as NMEA sentences and
            // only while it has asked for them.
            HU_CAR_GPS => {
                let Some(gps) = decode_body::<wire::Gps>(&message) else {
                    return Ok(());
                };
                report_vehicle(Gps::from_wire(gps).map(VehicleData::Gps));
                let fix = proto::CarGps::from(gps);
                let latitude = f64::from(fix.latitude) / 1e6;
                let longitude = f64::from(fix.longitude) / 1e6;
                if !self.position_seen {
                    self.position_seen = true;
                    tracing::info!(
                        "carlife.msg.recv service_type={} antennaState={} latitude={latitude:.6} \
                         longitude={longitude:.6} timeStamp={}",
                        names::ServiceType(HU_CAR_GPS),
                        fix.antenna_state,
                        clock(fix.timestamp_ms)
                    );
                }
                let report = untimed(fix);
                if self.last_fix != Some(report) {
                    self.last_fix = Some(report);
                    tracing::debug!(
                        "carlife.msg.recv service_type={} antennaState={} latitude={latitude:.6} \
                         longitude={longitude:.6} height={} speed={} heading={} \
                         horPosError={} timeStamp={}",
                        names::ServiceType(HU_CAR_GPS),
                        fix.antenna_state,
                        fix.height,
                        fix.speed,
                        fix.heading,
                        fix.hor_pos_error,
                        clock(fix.timestamp_ms)
                    );
                }
                self.hand_to_phone(&fix);
                self.status.with(|s| s.carlife.gps = Some(fix));
            }
            HU_AUTHEN_REQUEST => self.answer(&message.body).await?,
            HU_AUTHEN_RESULT => {
                let Some(passed) = proto::decode_authen_result(&message.body) else {
                    tracing::warn!("carlife.auth.invalid_result reason=missing_or_invalid_field");
                    return Ok(());
                };
                self.status.with(|s| s.carlife.accepted = Some(passed));
                tracing::info!(passed, "carlife.auth.head_unit_verdict");
            }
            HU_VIDEO_ENCODER_INIT => {
                let Some(asked) = decode_body::<wire::VideoEncoderInfo>(&message) else {
                    return Ok(());
                };
                // Repeated INIT asks for the negotiated format again.
                if let Some(current) = self.init_format {
                    return self
                        .send(VIDEO_ENCODER_INIT_DONE, &proto::video_encoder_info(current))
                        .await;
                }
                // What the car names, clamped into what this side can produce.
                let (fallback_width, fallback_height, fallback_fps) = FALLBACK;
                let named = proto::VideoEncoderInfo {
                    width: if asked.width > 0 {
                        asked.width
                    } else {
                        fallback_width
                    },
                    height: if asked.height > 0 {
                        asked.height
                    } else {
                        fallback_height
                    },
                    frame_rate: match asked.frame_rate {
                        MIN_FPS..=MAX_FPS => asked.frame_rate,
                        _ => fallback_fps,
                    },
                };
                let (in_force, size_source, rate_source) = self.screen_in_place_of(named);
                tracing::info!(
                    "carlife.msg.recv service_type={} width={} height={} frameRate={} \
                     served_width={} served_height={} served_frameRate={} source={} rate_source={}",
                    names::ServiceType(HU_VIDEO_ENCODER_INIT),
                    asked.width,
                    asked.height,
                    asked.frame_rate,
                    in_force.width,
                    in_force.height,
                    in_force.frame_rate,
                    size_source,
                    rate_source
                );
                self.init_format = Some(in_force);
                self.current_fps = in_force.frame_rate;
                // The panel is the car's, so its physical size is worked out
                // here, from the size the phone is actually asked for, the
                // diagonal the operator set and the percent it is scaled by:
                // the same number the CarPlay half reports to the phone.
                // Nothing in the protocol carries a size.
                let (width_mm, height_mm) = self
                    .settings
                    .physical
                    .millimetres(in_force.width as u32, in_force.height as u32);
                let physical = Physical {
                    width_mm,
                    height_mm,
                    scale: self.settings.physical.scale,
                };
                self.status.with(|s| {
                    s.carlife.requested = Some(Geometry {
                        width: asked.width,
                        height: asked.height,
                        fps: asked.frame_rate,
                    });
                    s.carlife.agreed = Some(Geometry {
                        width: in_force.width,
                        height: in_force.height,
                        fps: in_force.frame_rate,
                    });
                    s.carlife.physical = Some(physical);
                    s.carlife.frame_rate = Some(in_force.frame_rate);
                });
                let body = proto::video_encoder_info(in_force);
                self.send(VIDEO_ENCODER_INIT_DONE, &body).await?;
                self.send(FOREGROUND, &[]).await?;
                // The channel is what the car decodes and what the phone draws,
                // so this is the size the other half is told: the two halves
                // meet here.
                self.ports.delegate.screen_named(
                    in_force.width as u32,
                    in_force.height as u32,
                    in_force.frame_rate as u32,
                );
            }
            HU_VIDEO_ENCODER_START => {
                tracing::info!(
                    "carlife.msg.recv service_type={}",
                    names::ServiceType(HU_VIDEO_ENCODER_START)
                );
                self.start_video().await?;
            }
            HU_VIDEO_ENCODER_PAUSE | HU_VIDEO_ENCODER_RESET => {
                tracing::info!(
                    "carlife.msg.recv service_type={}",
                    names::ServiceType(message.service_type)
                );
                if let Some(touch) = self.touch.cancel() {
                    self.send_panel_input(PanelInput::Touch(touch)).await;
                }
                self.reset_video_timeline();
                let reset = message.service_type == HU_VIDEO_ENCODER_RESET;
                self.awaiting_idr = reset
                    && matches!(self.encoder, Encoder::Playing(_))
                    && self.init_format.is_some()
                    && self.car_version.is_some_and(|(major, _)| major >= 2);
                if !self.awaiting_idr {
                    // A PAUSE before the initial START cannot authorize a resume.
                    self.encoder = if !reset
                        && self.init_format.is_some()
                        && !matches!(self.encoder, Encoder::Stopped)
                    {
                        Encoder::Paused(Instant::now())
                    } else {
                        Encoder::Stopped
                    };
                    self.status.with(|s| s.carlife.encoding = false);
                    self.ports.outlet.encoding(false);
                    self.notify_state_changed();
                }
                let state = if reset {
                    VideoEncoderState::Reset
                } else {
                    VideoEncoderState::Paused
                };
                self.dispatch(SessionEvent::VideoEncoder(state)).await?;
                if self.awaiting_idr {
                    self.request_keyframe(KeyframeReason::EncoderReset).await?;
                }
            }
            HU_VIDEO_ENCODER_FRAME_RATE_CHANGE => {
                let Some(asked) = proto::decode_frame_rate(&message.body) else {
                    tracing::warn!("carlife.video.invalid_rate reason=missing_or_invalid_field");
                    return Ok(());
                };
                // Only a car that nothing else has a rate for changes its own: the
                // file's rate and a preset's are what the phone renders at, and
                // another would leave the car pacing a picture it never sends.
                let fixed =
                    self.settings.screen.fps.is_some() || self.channel_entry.preset.is_some();
                let accepted = match asked {
                    MIN_FPS..=MAX_FPS if !fixed => asked,
                    _ => self.current_fps,
                };
                tracing::info!(
                    "carlife.msg.recv service_type={} frameRate={asked} served_frameRate={accepted}",
                    names::ServiceType(HU_VIDEO_ENCODER_FRAME_RATE_CHANGE)
                );
                self.current_fps = accepted;
                self.status.with(|s| {
                    if let Some(agreed) = s.carlife.agreed.as_mut() {
                        agreed.fps = accepted;
                    }
                    s.carlife.frame_rate = Some(accepted);
                });
                let body = proto::frame_rate(accepted);
                self.send(VIDEO_ENCODER_FRAME_RATE_CHANGE_DONE, &body)
                    .await?;
                // The size is unchanged, and the rate is the channel's pacing
                // rather than anything the phone produces, so the CarPlay side is
                // not told: it would cost a session for a number it ignores.
            }
            HU_GO_TO_FOREGROUND | HU_VEHICLE_FOREGROUND => {
                tracing::debug!(
                    "carlife.msg.recv service_type={}",
                    names::ServiceType(message.service_type)
                );
                if message.service_type == HU_GO_TO_FOREGROUND {
                    self.send(GO_TO_FOREGROUND_RESPONSE, &[]).await?;
                }
                if self.init_format.is_some() && self.behavior.recover_video_on_foreground() {
                    match self.encoder {
                        Encoder::Stopped => {}
                        Encoder::Paused(_) => self.start_video().await?,
                        Encoder::Playing(_) => {
                            self.request_keyframe(KeyframeReason::EncoderStart).await?
                        }
                    }
                }
            }
            HU_DATA_SUBSCRIBE | HU_DATA_SUBSCRIBE_START | HU_DATA_SUBSCRIBE_STOP => {
                self.subscription(message.service_type, &message.body)
                    .await?;
            }
            HU_MODULE_CONTROL => {
                let Some(control) = proto::ModuleControl::decode(&message.body) else {
                    tracing::warn!("malformed module control");
                    return Ok(());
                };
                self.ports.delegate.event(Event::ModuleControl(control));
                let music = command_for_control(control);
                let music_idle = music.is_some() && !self.behavior.carlife_music();
                let command = music
                    .or_else(|| self.behavior.module_command(control))
                    .filter(|&cmd| {
                        !music_idle
                            && self
                                .behavior
                                .accept_module_command(Instant::now().into_std(), cmd)
                    });
                tracing::info!(
                    "carlife.msg.recv service_type={} moduleID={}({}) statusID={}({}) action={}",
                    names::ServiceType(HU_MODULE_CONTROL),
                    control.module,
                    names::module(control.module),
                    control.state,
                    names::module_state(control.module, control.state),
                    action_name(command),
                );
                if music_idle {
                    return self.report_music(proto::MUSIC_IDLE).await;
                }
                let Some(command) = command else {
                    return Ok(());
                };
                if music.is_some() {
                    let active = command == Command::Play;
                    if let Err(error) = self.ports.input.music_source(active).await {
                        tracing::warn!(?error, active, "carlife.music_source_failed");
                    }
                } else {
                    self.send_panel_input(PanelInput::Command(command)).await;
                }
            }
            HU_ERROR_CODE => {
                let code = proto::decode_error_code(&message.body);
                tracing::warn!(
                    error_code = ?code,
                    "carlife.msg.recv service_type={} bytes={}",
                    names::ServiceType(HU_ERROR_CODE),
                    message.body.len()
                );
                self.status.with(|s| {
                    s.carlife.error_bytes = Some(message.body.len());
                    s.carlife.error_code = code;
                });
            }
            other => self.unknown(&chunk, Some(other), "unhandled"),
        }
        Ok(())
    }

    /// One fix, handed to the phone's half of the bridge.
    ///
    /// What the phone does with the sentences is its own business — it asks for
    /// the ones it wants, and LIVI writes out only those. A car that reports no
    /// fix has nothing to hand over and is told apart from one whose clock is
    /// unset: the first is a position the phone may already hold and has to give
    /// up, the second leaves the phone to its own position rather than to a
    /// made-up one, and there is nothing to say.
    fn hand_to_phone(&mut self, fix: &proto::CarGps) {
        if fix.antenna_state != 1 {
            self.take_back_from_phone();
            return;
        }
        let Some(block) = gps::sentences(fix, self.gcj02) else {
            return;
        };
        self.push_location(&block);
        self.handed = Some(*fix);
        if !self.delivered {
            self.delivered = true;
            tracing::info!("carlife.car_gps_handed sentences={}", block.lines().count());
        }
    }

    /// The car's fix, gone: the phone is told so, once.
    ///
    /// Only ever said after a fix went out — a phone given nothing has nothing
    /// to give up. Where the car has gone altogether, the caller is the end of
    /// the session, and the phone outlives it: CarPlay here is wireless, and
    /// what it keeps of a car that has driven off is the last place it was told.
    pub(super) fn take_back_from_phone(&mut self) {
        let Some(at) = self.handed.take() else {
            return;
        };
        // What went out had a clock, so the sentences that take it back have one.
        if let Some(block) = gps::no_fix(&at) {
            self.push_location(&block);
            tracing::info!("carlife.car_gps_withdrawn");
        }
    }

    /// The one way to the phone: the block of sentences, as it stands.
    fn push_location(&self, block: &str) {
        self.location.fix(block);
    }

    /// A chunk on any channel but the command channel.
    ///
    /// Two of the other five carry anything: the car's input, and its
    /// microphone — the only audio that travels in this direction, on the one
    /// channel that carries speech both ways. The microphone is handed on as it
    /// arrived; what to do with it is the program's, and it is the program that
    /// knows what coding the phone asked for.
    async fn other_channel(&mut self, chunk: frame::Chunk) {
        if chunk.channel == frame::VR {
            self.car_microphone(chunk).await;
            return;
        }
        if chunk.channel != frame::TOUCH {
            self.unknown(&chunk, None, "channel_unread");
            return;
        }
        let Some(message) = frame::decode(frame::TOUCH, &chunk.body) else {
            tracing::warn!(
                "carlife.command_dropped channel=touch reason=decode_failed bytes={} body={}",
                chunk.body.len(),
                hex(&chunk.body)
            );
            return;
        };
        let Some(event) = InputEvent::decode(message.service_type, &message.body) else {
            self.unknown(
                &chunk,
                Some(message.service_type),
                "invalid_or_unknown_input",
            );
            return;
        };
        let input = if self
            .behavior
            .accept_input(Instant::now().into_std(), &event)
        {
            self.panel_input(&event)
        } else {
            None
        };
        self.ports.delegate.event(Event::Input(event));
        if let Some(input) = input {
            self.send_panel_input(input).await;
        }
    }

    fn panel_input(&mut self, event: &InputEvent) -> Option<PanelInput> {
        if let InputEvent::Key(key) = event {
            let wake_on_vr_stop = *key == KEY_VR_STOP && self.behavior.wake_on_vr_stop();
            let command = if wake_on_vr_stop {
                Some(Command::Siri)
            } else {
                command_for(*key)
            };
            tracing::info!(
                "carlife.msg.recv service_type={} keycode={:#04x}({}) action={}",
                names::ServiceType(TOUCH_HARD_KEY),
                key,
                names::keycode(*key),
                action_name(command)
            );
            if wake_on_vr_stop {
                return Some(PanelInput::Command(Command::Siri));
            }
            return event
                .voice_key()
                .map(PanelInput::VoiceKey)
                .or_else(|| command.map(PanelInput::Command));
        }
        match self.touch.map(event, self.canvas()) {
            Ok(touch) => touch.map(PanelInput::Touch),
            Err(error) => {
                tracing::warn!(?error, ?event, "carlife.touch_rejected");
                None
            }
        }
    }

    async fn send_panel_input(&mut self, input: PanelInput) {
        if let Err(error) = self.ports.input.panel_input(input).await {
            tracing::warn!(?error, ?input, "carlife.input_send_failed");
        }
    }

    /// One block of the car's microphone, from the channel speech also comes
    /// down.
    ///
    /// Raw 16 kHz mono PCM with no protobuf around it — the guide is explicit
    /// that the voice channel takes its data unframed, and the car's library
    /// writes a header and then the samples — so there is nothing to parse and
    /// nothing to interpret here.
    async fn car_microphone(&mut self, chunk: frame::Chunk) {
        let Some(message) = frame::decode(frame::VR, &chunk.body) else {
            tracing::warn!(
                "carlife.voice_dropped channel=vr reason=decode_failed bytes={} body={}",
                chunk.body.len(),
                hex(&chunk.body)
            );
            return;
        };
        if message.service_type != VR_MIC_DATA {
            self.unknown(&chunk, Some(message.service_type), "unhandled");
            return;
        }
        if self.recording != Some(self.mic_owner()) {
            // The previous recorder may still be sending while its MIC_END
            // is blocked. Never deliver those samples to the new call.
            tracing::trace!("carlife.mic_dropped reason=not_recording");
            return;
        }
        self.ports.voice.mic(&message.body);
    }

    /// A fixed profile size takes precedence over settings, the channel table
    /// and the car. Frame rate is negotiated independently.
    fn screen_in_place_of(
        &self,
        named: proto::VideoEncoderInfo,
    ) -> (proto::VideoEncoderInfo, &'static str, &'static str) {
        let table = self.channel_entry.preset;
        let resolution = self
            .behavior
            .fixed_video_size()
            .map(|r| (r.width as i32, r.height as i32, "profile"))
            .or_else(|| {
                self.settings
                    .screen
                    .size
                    .map(|r| (r.width as i32, r.height as i32, "config"))
            })
            .or_else(|| table.map(|p| (p.width as i32, p.height as i32, "channel_map")))
            .unwrap_or((named.width, named.height, "car"));
        let fps = self
            .settings
            .screen
            .fps
            .map(|fps| (fps as i32, "config"))
            .or_else(|| table.map(|p| (p.fps as i32, "channel_map")))
            .unwrap_or((named.frame_rate, "car"));
        (
            proto::VideoEncoderInfo {
                width: resolution.0,
                height: resolution.1,
                frame_rate: fps.0,
            },
            resolution.2,
            fps.1,
        )
    }

    /// The size the picture is drawn at, which is the size the car was answered
    /// with: one field, with nothing left to choose between.
    fn canvas(&self) -> (u32, u32) {
        self.init_format
            .map_or((u32::from(u16::MAX), u32::from(u16::MAX)), |screen| {
                (screen.width.max(1) as u32, screen.height.max(1) as u32)
            })
    }
}

/// The fix as it is compared between reports: the clock fields cleared, because
/// a car that has not moved reports the same position with a later timestamp,
/// and only a change in what it says about the position is worth a line.
pub(super) fn untimed(fix: proto::CarGps) -> proto::CarGps {
    proto::CarGps {
        year: 0,
        month: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        timestamp_ms: 0,
        ..fix
    }
}
