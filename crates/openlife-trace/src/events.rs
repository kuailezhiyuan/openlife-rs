use crate::{AudioPath, Diagnostics, Observer};
use openlife_proto::{
    frame::{self, Chunk},
    service as id, subscription, wire,
    wire::Message as _,
    InputEvent, Message, ModuleControl, ServiceType,
};
use serde_json::json;

pub(crate) struct Record {
    md_to_hu: bool,
    control: Option<Message>,
    touch: Option<Message>,
    audio: Option<StreamHeader>,
    pub probe: Option<String>,
}
impl Record {
    pub fn new(c: &Chunk, md_to_hu: bool, tx: bool, o: &dyn Observer) -> Self {
        let mut r = Self {
            md_to_hu,
            control: None,
            touch: None,
            audio: None,
            probe: None,
        };
        o.raw_frame(
            r.direction(),
            if tx { "submitted" } else { "received" },
            c.channel,
            &c.body,
        );
        match c.channel {
            frame::CMD => r.control = frame::decode(c.channel, &c.body),
            frame::TOUCH if o.debug_enabled() => r.touch = frame::decode(c.channel, &c.body),
            frame::MEDIA | frame::TTS | frame::VR | frame::VIDEO
                if c.channel != frame::VIDEO || (o.debug_enabled() && o.include_frequent()) =>
            {
                if let Some(m) = frame::decode_ref(c.channel, &c.body) {
                    let pts = m.timestamp_ms.expect("media frame timestamp");
                    if o.probe_running() {
                        match (c.channel, m.service_type, tx) {
                            (frame::VR, id::VR_MIC_DATA, false) => o.probe_pcm(m.body),
                            (frame::MEDIA, id::MEDIA_DATA, true) => {
                                r.probe = o.probe_matches(pts, m.body)
                            }
                            _ => {}
                        }
                    }
                    if o.timeline_enabled() || o.debug_enabled() {
                        r.audio = Some(StreamHeader::new(m, pts));
                    }
                }
            }
            _ => {}
        }
        r
    }
    fn direction(&self) -> &'static str {
        if self.md_to_hu {
            "MD->HU"
        } else {
            "HU->MD"
        }
    }
    pub fn emit(self, d: &Diagnostics, o: &dyn Observer, stage: &'static str) {
        let dir = self.direction();
        if let Some(m) = self.control {
            d.sample.observe(self.md_to_hu, &m);
            if o.debug_enabled() {
                o.control(dir, m.service_type, &m.body);
            }
            if o.timeline_enabled() || o.debug_enabled() {
                control(o, &m, dir, stage);
            }
        }
        if let Some(m) = self.touch {
            match InputEvent::decode(m.service_type, &m.body) {
                Some(InputEvent::Key(key)) => log(
                    o,
                    dir,
                    stage,
                    m.service_type,
                    m.body.len(),
                    &format!("[车机按键] {key}"),
                ),
                Some(value) => o.touch(
                    m.service_type,
                    &m.body,
                    json!({"input":format!("{value:?}")}),
                ),
                None => log(o, dir, stage, m.service_type, m.body.len(), "触控解析失败"),
            }
        }
        if let Some(h) = self.audio {
            h.observe(o, dir, stage);
        }
    }
}

fn log(o: &dyn Observer, dir: &str, stage: &str, id: u32, len: usize, summary: &str) {
    let label = match stage {
        "received" => "接收",
        "socket_queued" => "已入队",
        _ => "已写出",
    };
    o.log(&format!(
        "[{dir} {label}] {summary} {} · {len} B",
        ServiceType(id)
    ));
}

fn module_name(module: i32, state: i32) -> String {
    let name = match module {
        1 => "电话 PHONE",
        2 => "导航 NAVI",
        3 => "音乐 MUSIC",
        4 => "语音 VR",
        5 => "连接 CONNECT",
        6 => "麦克风 MIC",
        8 => "巡航 EDOG",
        9 => "巡航伴随",
        _ => return format!("模块 {module}={state}"),
    };
    let value = match (module, state) {
        (2, 2) => "停止",
        (2, 1) => "开始导航",
        (1, 1) => "来电",
        (1, 2) => "通话中",
        (3, 1) => "播放中",
        (4, 2) => "不支持麦克风",
        (4, 3) => "阻塞空闲",
        (4, 4) => "就绪",
        (6, 0) => "车机麦克风",
        (6, 1) => "手机麦克风",
        (6, 2) => "不支持",
        (6, 3) => "左声道 AES",
        (6, 4) => "右声道 AES",
        (_, 0) => "空闲",
        (_, 1) => "运行中",
        _ => "未知状态",
    };
    format!("{name}={state}（{value}）")
}
fn turn_name(code: i32) -> &'static str {
    match code {
        1 => "直行",
        2 => "右前方转弯",
        3 => "右转",
        4 => "右后方转弯",
        5 | 16 => "掉头",
        6 => "左后方转弯",
        7 => "左转",
        8 => "左前方转弯",
        9 => "进入环岛",
        10 => "驶出环岛",
        11 => "靠左",
        12 => "靠右",
        24 => "到达目的地",
        _ => "未知转向",
    }
}
fn control(d: &dyn Observer, m: &Message, direction: &'static str, stage: &'static str) {
    if m.service_type == id::MEDIA_PROGRESS_BAR && !d.include_frequent() {
        return;
    }
    let service = m.service_type;
    let mut fields = json!({"id":service,"stage":stage});
    let mut summary = String::new();
    let event = match service {
        id::MODULE_STATUS => {
            match wire::ModuleStatusList::decode(m.body.as_slice()) {
                Ok(list) => {
                    let states = list
                        .entries
                        .into_iter()
                        .filter_map(|pair| Some([pair.module?, pair.state?]))
                        .collect::<Vec<_>>();
                    if d.debug_enabled() {
                        summary = format!(
                            "[模块状态] {}",
                            states
                                .iter()
                                .map(|[m, s]| module_name(*m, *s))
                                .collect::<Vec<_>>()
                                .join(" | ")
                        );
                    }
                    fields["modules"] = json!(states);
                }
                Err(error) => {
                    tracing::warn!("decode MODULE_STATUS timeline anchor: {error:?}");
                    fields["decode_error"] = json!(true);
                }
            }
            "MODULE_STATUS"
        }
        id::HU_MODULE_CONTROL => {
            if let Some(pair) = ModuleControl::decode(&m.body) {
                summary = format!("[模块控制] {}", module_name(pair.module, pair.state));
                fields["control"] = json!([pair.module, pair.state]);
            } else {
                fields["decode_error"] = json!(true);
            }
            "HU_MODULE_CONTROL"
        }
        id::HU_DATA_SUBSCRIBE_START | id::HU_DATA_SUBSCRIBE_STOP | id::HU_DATA_SUBSCRIBE => {
            if let Some(v) = subscription::decode(&m.body) {
                if d.debug_enabled() {
                    let action = match service {
                        id::HU_DATA_SUBSCRIBE_START => "开始订阅",
                        id::HU_DATA_SUBSCRIBE_STOP => "停止订阅",
                        _ => "查询订阅",
                    };
                    let labels = v
                        .iter()
                        .take(32)
                        .map(|s| match s.module {
                            subscription::TURN_BY_TURN => "导航转向 TBT".into(),
                            subscription::ASSISTANT_GUIDE => "巡航提示".into(),
                            subscription::MEDIA => "媒体".into(),
                            n => format!("模块 {n}"),
                        })
                        .collect::<Vec<_>>();
                    summary = format!("[{action}] {}", labels.join(" | "));
                }
                fields["module_count"] = json!(v.len());
                fields["modules_truncated"] = json!(v.len() > 32);
                fields["turn_by_turn"] =
                    json!(v.iter().any(|s| s.module == subscription::TURN_BY_TURN));
                fields["modules"] = json!(v.iter().take(32).map(|s| s.module).collect::<Vec<_>>());
            } else {
                fields["decode_error"] = json!(true);
            }
            match service {
                id::HU_DATA_SUBSCRIBE_START => "HU_DATA_SUBSCRIBE_START",
                id::HU_DATA_SUBSCRIBE_STOP => "HU_DATA_SUBSCRIBE_STOP",
                _ => "HU_DATA_SUBSCRIBE",
            }
        }
        id::NEXT_TURN => {
            match wire::NextTurn::decode(m.body.as_slice()) {
                Ok(turn) => {
                    if d.debug_enabled() {
                        summary = if turn.action == Some(3) {
                            format!("[HUD] 隐藏箭头 (action=3, turn={})", turn.next_turn())
                        } else {
                            format!("[HUD 导航转向] {}m 后 {} ➔ 进入 {:?} (总长: {}m, action={}, turn={})",turn.remaining_distance(),turn_name(turn.next_turn()),turn.road_name(),turn.total_distance(),turn.action(),turn.next_turn())
                        };
                    }

                    for (name, value) in [
                        ("action", turn.action),
                        ("turn", turn.next_turn),
                        ("total_distance", turn.total_distance),
                        ("remaining_distance", turn.remaining_distance),
                    ] {
                        if let Some(value) = value {
                            fields[name] = json!(value);
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!("decode NEXT_TURN timeline anchor: {error:?}");
                    fields["decode_error"] = json!(true);
                }
            }
            "NEXT_TURN"
        }
        id::MIC_RECOG_START => {
            summary = "开麦".into();
            if d.timeline_enabled() {
                d.audio_boundary(AudioPath::Mic, "MIC_RECOG_START");
            }
            "MIC_RECOG_START"
        }
        id::MIC_RECORD_END => {
            summary = "关麦".into();
            if d.timeline_enabled() {
                d.audio_boundary(AudioPath::Mic, "MIC_RECORD_END");
            }
            "MIC_RECORD_END"
        }
        id::HU_PROTOCOL_VERSION => {
            if let Some((major, minor)) = openlife_proto::proto::checked_protocol_version(&m.body) {
                summary = format!("[握手] 协议版本 {major}.{minor}");
            } else {
                fields["decode_error"] = json!(true);
            }
            "HU_PROTOCOL_VERSION"
        }
        _ => "",
    };
    if d.debug_enabled() {
        if fields.get("decode_error").is_some() {
            summary = "解析失败".into();
        }
        if summary.is_empty() {
            summary = match describe(m) {
                Ok(line) => line,
                Err(error) => format!("解析失败（{error}）"),
            };
        }
        log(d, direction, stage, service, m.body.len(), &summary);
    }
    if !event.is_empty() && d.timeline_enabled() {
        d.timeline(direction, event, fields);
    }
}

fn describe(m: &Message) -> Result<String, String> {
    let body = m.body.as_slice();
    Ok(match m.service_type {
        id::HU_INFO | id::MD_INFO => {
            let v = wire::DeviceInfo::decode(body).map_err(|e| e.to_string())?;
            format!(
                "[设备] {:?} {:?} {:?} {:?}",
                v.manufacturer(),
                v.model(),
                v.os(),
                v.release()
            )
        }
        id::HU_VIDEO_ENCODER_INIT | id::VIDEO_ENCODER_INIT_DONE => {
            let v = wire::VideoEncoderInfo::decode(body).map_err(|e| e.to_string())?;
            format!("[视频] {}×{} @ {} fps", v.width, v.height, v.frame_rate)
        }
        id::HU_STATISTIC_INFO => {
            let v = wire::StatisticsInfo::decode(body).map_err(|e| e.to_string())?;
            format!("[车机] 渠道 {:?}，版本 {:?}", v.channel, v.version_name)
        }
        id::MATCH_STATUS => {
            let v = wire::VersionMatch::decode(body).map_err(|e| e.to_string())?;
            format!("[握手] 版本匹配结果 {}", v.status)
        }
        id::HU_AUTHEN_RESULT | id::MD_AUTHEN_RESULT => {
            match openlife_proto::proto::decode_authen_result(body) {
                Some(true) => "[鉴权] 通过".into(),
                Some(false) => "[鉴权] 失败".into(),
                None => "鉴权结果缺失或无效".into(),
            }
        }
        id::ASSISTANT_GUIDE => {
            let v = wire::AssistantGuide::decode(body).map_err(|e| e.to_string())?;
            format!(
                "[巡航提示] 限速 {} km/h，剩余 {}m，类型 {}，标志 {}",
                v.camera_speed, v.remaining_distance, v.assistant_type, v.traffic_sign_type
            )
        }
        id::HU_VIDEO_ENCODER_START => "开始视频".into(),
        id::HU_VIDEO_ENCODER_PAUSE => "暂停视频".into(),
        id::HU_VIDEO_ENCODER_RESET => "重置视频".into(),
        _ => String::new(),
    })
}

// The transport owns the payload. Retain just its framing metadata across await.
struct StreamHeader {
    id: u32,
    pts: u32,
    bytes: usize,
    format: Option<wire::AudioInit>,
}
impl StreamHeader {
    fn new(m: frame::MessageRef<'_>, pts: u32) -> Self {
        let id = m.service_type;
        let format = match id {
            id::MEDIA_INIT | id::NAVI_TTS_INIT | id::VR_INIT => wire::AudioInit::decode(m.body)
                .inspect_err(|error| tracing::warn!(id,%error,"invalid audio format"))
                .ok(),
            _ => None,
        };
        Self {
            id,
            format,
            pts,
            bytes: m.body.len(),
        }
    }
    pub fn observe(self, d: &dyn Observer, direction: &'static str, stage: &'static str) {
        use AudioPath::*;
        if d.debug_enabled()
            && (!matches!(
                self.id,
                id::MEDIA_DATA | id::VR_MIC_DATA | id::VR_DATA | id::NAVI_TTS_DATA | id::VIDEO_DATA
            ) || d.include_frequent())
        {
            let label = match self.id {
                id::MEDIA_INIT => "音乐开始",
                id::MEDIA_STOP => "音乐停止",
                id::MEDIA_PAUSE => "音乐暂停",
                id::MEDIA_RESUME_PLAY => "音乐恢复",
                id::NAVI_TTS_INIT => "播报开始",
                id::NAVI_TTS_END => "播报结束",
                id::VR_INIT => "语音播放开始",
                id::VR_STOP => "语音播放结束",
                _ => "数据",
            };
            let summary = match self.format {
                Some(v) => format!(
                    "[{label}] {} Hz，{} 声道，{} bit",
                    v.sample_rate, v.channels, v.bits_per_sample
                ),
                None => format!("[{label}] PTS={}ms", self.pts),
            };
            log(d, direction, stage, self.id, self.bytes, &summary);
        }
        if !d.timeline_enabled() {
            return;
        }
        let (path, event) = match self.id {
            id::NAVI_TTS_INIT => (Tts, "NAVI_TTS_INIT"),
            id::NAVI_TTS_END => (Tts, "NAVI_TTS_END"),
            id::VR_INIT => (Vr, "VR_INIT"),
            id::VR_STOP => (Vr, "VR_STOP"),
            id::NAVI_TTS_DATA => return d.audio_packet(Tts, self.pts, self.bytes, stage),
            id::VR_DATA => return d.audio_packet(Vr, self.pts, self.bytes, stage),
            id::VR_MIC_DATA => return d.audio_packet(Mic, self.pts, self.bytes, stage),
            _ => return,
        };
        d.audio_boundary(path, event);
        d.timeline(direction, event, json!({"stage":stage,"id":self.id}));
    }
}
