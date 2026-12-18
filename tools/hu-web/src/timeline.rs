use openlife_hu::{TraceDirection, TraceEntry};
use openlife_proto::{
    input::{KEY_VR_START, KEY_VR_STOP},
    names::{module_state, ServiceType},
    proto,
    service::*,
    InputEvent, NextTurn,
};
use serde::Serialize;
use serde_json::{json, Value};

const MAX_TIMELINE_EVENTS: usize = 10_000;

#[derive(Debug, Clone, Serialize)]
pub struct TimelineMeta {
    pub session_id: u64,
    pub clock: &'static str,
    pub sample: String,
    pub version: String,
    pub notes: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at_us: Option<u64>,
    pub dropped: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimelineEvent {
    pub seq: u64,
    pub dir: &'static str,
    pub at_us: u64,
    pub last_us: u64,
    pub ch: u32,
    pub service_id: String,
    pub service: String,
    pub len: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub packet_pos: Option<&'static str>,
    pub count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<StreamSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fields: Option<Value>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct StreamSummary {
    pub first_len: usize,
    pub last_len: usize,
    pub min_len: usize,
    pub max_len: usize,
    pub total_bytes: usize,
}

#[derive(Debug, Default, Serialize)]
pub struct TimelineStore {
    pub meta: Option<TimelineMeta>,
    pub events: Vec<TimelineEvent>,
    #[serde(skip)]
    next_seq: u64,
    #[serde(skip)]
    active_voice_burst: Option<(usize, u32)>,
}

impl TimelineStore {
    pub fn reset(&mut self, mut meta: TimelineMeta) {
        meta.dropped = 0;
        meta.ended_at_us = None;
        self.meta = Some(meta);
        self.events.clear();
        self.next_seq = 0;
        self.active_voice_burst = None;
    }

    pub fn finish(&mut self, ended_at_us: Option<u64>) {
        self.close_voice_burst();
        if let Some(meta) = &mut self.meta {
            meta.ended_at_us = ended_at_us;
        }
    }

    fn close_voice_burst(&mut self) {
        if let Some((last_idx, _)) = self.active_voice_burst.take() {
            if let Some(ev) = self.events.get_mut(last_idx) {
                ev.packet_pos = Some(match ev.packet_pos {
                    Some("first") => "single",
                    _ => "last",
                });
            }
        }
    }

    pub fn push(&mut self, entry: &TraceEntry) {
        self.next_seq += 1;
        let seq = self.next_seq;
        let dir = match entry.direction {
            TraceDirection::Tx => "TX",
            TraceDirection::Rx => "RX",
        };
        if let Some(meta) = &mut self.meta {
            meta.ended_at_us = Some(entry.at_us);
        }

        // Ch4 TTS & Ch5 VR data: record every packet (at_us, timestamp_ms, len, dir)
        // and mark first/last/single boundaries for rapid-switch and mid-prompt exit analysis.
        if is_voice_data(entry.service_type) {
            if let Some((prev_idx, prev_svc)) = self.active_voice_burst {
                if prev_svc != entry.service_type {
                    self.close_voice_burst();
                } else {
                    if self.events.len() >= MAX_TIMELINE_EVENTS {
                        if let Some(meta) = &mut self.meta {
                            meta.dropped += 1;
                        }
                        return;
                    }
                    let idx = self.events.len();
                    self.events.push(TimelineEvent {
                        seq,
                        dir,
                        at_us: entry.at_us,
                        last_us: entry.at_us,
                        ch: entry.channel,
                        service_id: format!("{:#010x}", entry.service_type),
                        service: service_label(entry.service_type),
                        len: entry.body.len(),
                        timestamp_ms: entry.timestamp_ms,
                        packet_pos: None,
                        count: 1,
                        stream: None,
                        fields: None,
                    });
                    self.active_voice_burst = Some((idx, entry.service_type));
                    let _ = prev_idx;
                    return;
                }
            }
            if self.events.len() >= MAX_TIMELINE_EVENTS {
                if let Some(meta) = &mut self.meta {
                    meta.dropped += 1;
                }
                return;
            }
            let idx = self.events.len();
            self.events.push(TimelineEvent {
                seq,
                dir,
                at_us: entry.at_us,
                last_us: entry.at_us,
                ch: entry.channel,
                service_id: format!("{:#010x}", entry.service_type),
                service: service_label(entry.service_type),
                len: entry.body.len(),
                timestamp_ms: entry.timestamp_ms,
                packet_pos: Some("first"),
                count: 1,
                stream: None,
                fields: None,
            });
            self.active_voice_burst = Some((idx, entry.service_type));
            return;
        }

        self.close_voice_burst();

        if is_coalesced_stream_data(entry.service_type) {
            if let Some(last) = self.events.last_mut() {
                if last.dir == dir
                    && last.ch == entry.channel
                    && last.service_id == format!("{:#010x}", entry.service_type)
                {
                    if let Some(stream) = &mut last.stream {
                        last.last_us = entry.at_us;
                        last.count += 1;
                        stream.last_len = entry.body.len();
                        stream.min_len = stream.min_len.min(entry.body.len());
                        stream.max_len = stream.max_len.max(entry.body.len());
                        stream.total_bytes += entry.body.len();
                        last.len = stream.total_bytes;
                        return;
                    }
                }
            }
            if self.events.len() >= MAX_TIMELINE_EVENTS {
                if let Some(meta) = &mut self.meta {
                    meta.dropped += 1;
                }
                return;
            }
            self.events.push(TimelineEvent {
                seq,
                dir,
                at_us: entry.at_us,
                last_us: entry.at_us,
                ch: entry.channel,
                service_id: format!("{:#010x}", entry.service_type),
                service: service_label(entry.service_type),
                len: entry.body.len(),
                timestamp_ms: entry.timestamp_ms,
                packet_pos: None,
                count: 1,
                stream: Some(StreamSummary {
                    first_len: entry.body.len(),
                    last_len: entry.body.len(),
                    min_len: entry.body.len(),
                    max_len: entry.body.len(),
                    total_bytes: entry.body.len(),
                }),
                fields: None,
            });
            return;
        }

        if self.events.len() >= MAX_TIMELINE_EVENTS {
            if let Some(meta) = &mut self.meta {
                meta.dropped += 1;
            }
            return;
        }
        self.events.push(TimelineEvent {
            seq,
            dir,
            at_us: entry.at_us,
            last_us: entry.at_us,
            ch: entry.channel,
            service_id: format!("{:#010x}", entry.service_type),
            service: service_label(entry.service_type),
            len: entry.body.len(),
            timestamp_ms: entry.timestamp_ms,
            packet_pos: None,
            count: 1,
            stream: None,
            fields: decode_fields(entry.service_type, &entry.body),
        });
    }
}

pub(crate) fn module_label(module: i32) -> &'static str {
    match module {
        1 => "phone",
        2 => "navi",
        3 => "music",
        4 => "vr",
        5 => "connect",
        6 => "mic",
        _ => "unknown",
    }
}

fn is_voice_data(service_type: u32) -> bool {
    matches!(service_type, NAVI_TTS_DATA | VR_DATA | VR_MIC_DATA)
}

fn is_coalesced_stream_data(service_type: u32) -> bool {
    matches!(service_type, VIDEO_DATA | MEDIA_DATA)
}

pub(crate) fn service_label(service_type: u32) -> String {
    let full = ServiceType(service_type).to_string();
    full.split_once('(')
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .unwrap_or(&full)
        .to_owned()
}

pub fn decode_fields(service_type: u32, body: &[u8]) -> Option<Value> {
    match service_type {
        // Redact phone/device identities and auth/encryption secrets by default.
        MD_INFO | HU_INFO | HU_AUTHEN_REQUEST | MD_AUTHEN_RESPONSE | HU_RSA_PUBLIC_KEY
        | MD_AES_SEED => Some(json!({ "redacted": true })),
        HU_PROTOCOL_VERSION => {
            let (major, minor) = proto::decode_protocol_version(body);
            Some(json!({ "major": major, "minor": minor }))
        }
        MATCH_STATUS => Some(json!({
            "match_status": proto::decode_protocol_version_match_status(body)
        })),
        HU_STATISTIC_INFO => {
            let stat = proto::decode_statistic_info(body);
            Some(json!({
                "channel": stat.channel,
                "version_name": stat.version_name,
                "version_code": stat.version_code,
            }))
        }
        HU_FEATURE_CONFIG_RESPONSE | FEATURE_CONFIG_REQUEST => {
            let list = proto::decode_feature_config_list(body);
            let pairs: Vec<Value> = list
                .features
                .into_iter()
                .map(|(k, v)| json!({ "key": k, "value": v }))
                .collect();
            Some(json!({ "features": pairs }))
        }
        HU_VIDEO_ENCODER_INIT | VIDEO_ENCODER_INIT_DONE => {
            let v = proto::decode_video_encoder_info(body);
            Some(json!({
                "width": v.width,
                "height": v.height,
                "frame_rate": v.frame_rate,
            }))
        }
        HU_AUTHEN_RESULT | MD_AUTHEN_RESULT => Some(json!({
            "authenticated": proto::decode_authen_result(body)
        })),
        HU_DATA_SUBSCRIBE | HU_DATA_SUBSCRIBE_START | HU_DATA_SUBSCRIBE_STOP => Some(json!({
            "modules": proto::decode_data_subscribe(body)
        })),
        DATA_SUBSCRIBE_DONE => {
            let entries: Vec<Value> = proto::decode_data_subscribe_support(body)
                .into_iter()
                .map(|(module, supported)| json!({ "module": module, "supported": supported }))
                .collect();
            Some(json!({ "modules": entries }))
        }
        NEXT_TURN => NextTurn::decode_update(body).map(|u| {
            json!({
                "action": u.action,
                "action_name": match u.action {
                    1 => "show",
                    2 => "update",
                    3 => "hide",
                    _ => "unknown",
                },
                "next_turn": u.next_turn,
                "road_name": u.road_name,
                "total_distance": u.total_distance,
                "remaining_distance": u.remaining_distance,
                "time_seconds": u.time_seconds,
                "icon_bytes": u.icon.map(|b| b.len()),
            })
        }),
        MODULE_STATUS | VR_MODULE_STATUS => {
            let entries: Vec<Value> = proto::decode_module_statuses(body)
                .into_iter()
                .map(|(module, state)| {
                    json!({
                        "module": module,
                        "module_name": module_label(module),
                        "state": state,
                        "state_name": module_state(module, state),
                    })
                })
                .collect();
            Some(json!({ "modules": entries }))
        }
        HU_MODULE_CONTROL => {
            let c = proto::decode_module_control(body);
            Some(json!({
                "module": c.module,
                "module_name": module_label(c.module),
                "state": c.state,
                "state_name": module_state(c.module, c.state),
            }))
        }
        HU_CAR_VELOCITY => {
            let s = proto::decode_car_speed(body);
            Some(json!({ "speed_kmh": s.speed }))
        }
        HU_CAR_DATA_GEAR => proto::decode_gear_info(body).map(|gear| json!({ "gear": gear })),
        HU_CAR_GPS => {
            let g = proto::decode_car_gps(body);
            Some(json!({
                "antenna_state": g.antenna_state,
                "latitude": g.latitude,
                "longitude": g.longitude,
                "speed": g.speed,
            }))
        }
        TOUCH_HARD_KEY => match InputEvent::decode(TOUCH_HARD_KEY, body) {
            Some(InputEvent::Key(code)) => Some(json!({
                "keycode": code,
                "key_name": match code {
                    KEY_VR_START => "KEY_VR_START",
                    KEY_VR_STOP => "KEY_VR_STOP",
                    _ => "KEY_OTHER",
                }
            })),
            _ => None,
        },
        MEDIA_INIT | NAVI_TTS_INIT | VR_INIT => {
            proto::decode_audio_init(body).map(|(sample_rate, channels, bits)| {
                json!({
                    "sample_rate": sample_rate,
                    "channels": channels,
                    "bits": bits,
                })
            })
        }
        MEDIA_INFO => proto::decode_media_info(body).map(|list| {
            let items: Vec<Value> = list
                .into_iter()
                .map(|m| {
                    json!({
                        "source": m.source,
                        "song": m.song,
                        "artist": m.artist,
                        "album": m.album,
                        "duration": m.duration,
                        "album_art_bytes": m.album_art.map(|b| b.len()),
                    })
                })
                .collect();
            json!({ "items": items })
        }),
        MEDIA_PROGRESS_BAR => proto::decode_media_progress_bar(body).map(|p| {
            json!({
                "progress_ms": p.progress_ms,
                "lyric": p.lyric,
            })
        }),
        MIC_RECORD_WAKEUP_START
        | MIC_RECORD_END
        | MIC_RECOG_START
        | MIC_RECORD_PREPARE_START
        | HU_MIC_RECORD_PREPARE_DONE
        | MIC_SOUND_EFFECT_START
        | HU_MIC_SOUND_EFFECT_DONE
        | NAVI_TTS_END
        | NAVI_TTS_INTERRUPT
        | NAVI_TTS_FEED_END
        | NAVI_TTS_DONE
        | VR_STOP
        | VR_AUDIO_INTERRUPT
        | VR_AUDIO_FEED_END
        | VR_AUDIO_DONE
        | MEDIA_STOP
        | MEDIA_PAUSE
        | MEDIA_RESUME_PLAY
        | HU_VIDEO_ENCODER_START
        | HU_VIDEO_ENCODER_PAUSE
        | HU_VIDEO_ENCODER_RESET
        | HU_MD_AUTH_RESULT_ACK
        | HU_AES_ACK
        | MD_ENCRYPT_READY => Some(json!({ "marker": service_label(service_type) })),
        _ => None,
    }
}
