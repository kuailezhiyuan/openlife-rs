use openlife_proto::{
    frame::{self, Chunk},
    proto, service as id, subscription,
    transport::{Multiplexed, Receiver, Sender, Transport, WriteStart},
    wire::{self, Message as _},
    Subscription,
};
use openlife_trace::{AudioPath, Diagnostics, Mode, Observer, Role};
use serde_json::{json, Value};
use std::{
    io,
    sync::{Arc, Mutex},
};

#[derive(Default)]
struct Data {
    logs: Vec<String>,
    raw: Vec<(&'static str, &'static str, u32, Vec<u8>)>,
    events: Vec<(&'static str, Value)>,
    controls: Vec<Vec<u8>>,
    mic: Vec<u8>,
    packets: Vec<(AudioPath, u32, usize)>,
    boundaries: Vec<&'static str>,
    probes: usize,
    touches: usize,
}
#[derive(Default, Clone)]
struct Sink(Arc<Mutex<Data>>);
impl Observer for Sink {
    fn debug_enabled(&self) -> bool {
        true
    }
    fn timeline_enabled(&self) -> bool {
        true
    }
    fn log(&self, line: &str) {
        self.0.lock().unwrap().logs.push(line.into());
    }
    fn raw_frame(&self, dir: &'static str, stage: &'static str, ch: u32, data: &[u8]) {
        self.0
            .lock()
            .unwrap()
            .raw
            .push((dir, stage, ch, data.to_vec()));
    }
    fn timeline(&self, _: &'static str, event: &'static str, fields: Value) {
        self.0.lock().unwrap().events.push((event, fields));
    }
    fn control(&self, _: &'static str, _: u32, data: &[u8]) {
        self.0.lock().unwrap().controls.push(data.to_vec());
    }
    fn touch(&self, _: u32, _: &[u8], _: Value) {
        self.0.lock().unwrap().touches += 1;
    }
    fn probe_running(&self) -> bool {
        true
    }
    fn probe_matches(&self, ts: u32, pcm: &[u8]) -> Option<String> {
        (ts == 20 && pcm == [1, 2]).then(|| "current".into())
    }
    fn probe_written(&self, id: &str) {
        assert_eq!(id, "current");
        self.0.lock().unwrap().probes += 1;
    }
    fn probe_pcm(&self, pcm: &[u8]) {
        self.0.lock().unwrap().mic.extend_from_slice(pcm);
    }
    fn audio_boundary(&self, _: AudioPath, reason: &'static str) {
        self.0.lock().unwrap().boundaries.push(reason);
    }
    fn audio_packet(&self, path: AudioPath, pts: u32, len: usize, _: &'static str) {
        self.0.lock().unwrap().packets.push((path, pts, len));
    }
}
fn packet(service: u32, pts: u32, body: &[u8]) -> Chunk {
    let channel = service >> 16;
    Chunk {
        channel,
        body: frame::encode(channel, service, pts, body),
    }
}

#[tokio::test]
async fn both_ends_agree_on_direction_and_preserve_raw_frames() {
    let (a, b) = tokio::io::duplex(8192);
    let md = Diagnostics::new(Role::Md);
    let hu = Diagnostics::new(Role::Hu);
    let m = Sink::default();
    let h = Sink::default();
    let (mut mr, mut mt) = md.wrap(Multiplexed(a), Mode::Usb, m.clone()).split();
    let (mut hr, mut ht) = hu.wrap(Multiplexed(b), Mode::Usb, h.clone()).split();
    let version = packet(id::HU_PROTOCOL_VERSION, 0, &[8, 2, 16, 0]);
    ht.send(version.clone()).await.unwrap();
    assert_eq!(mr.recv().await.unwrap().unwrap().body, version.body);
    let state = packet(id::MODULE_STATUS, 0, &proto::module_status(2, 0));
    mt.send(state.clone()).await.unwrap();
    assert_eq!(hr.recv().await.unwrap().unwrap().body, state.body);
    for (d, s, first, last) in [
        (&md, &m, "received", "submitted"),
        (&hu, &h, "submitted", "received"),
    ] {
        let data = s.0.lock().unwrap();
        assert_eq!(
            data.raw,
            [
                ("HU->MD", first, 1, version.body.clone()),
                ("MD->HU", last, 1, state.body.clone())
            ]
        );
        assert!(data.logs[0].contains("协议版本 2.0"));
        assert!(data.logs[1].contains("导航 NAVI=0"));
        assert_eq!(data.events[1].1["modules"], json!([[2, 0]]));
        assert_eq!(d.status(Mode::Usb)["tx_frames"], 1);
        assert_eq!(d.status(Mode::Usb)["rx_frames"], 1);
        let frames = &d.handshake().unwrap()["frames"];
        assert_eq!(frames[0]["direction"], "hu_to_md");
        assert_eq!(frames[1]["direction"], "md_to_hu");
    }
}

struct Fake;
impl Sender for Fake {
    async fn send(&mut self, _: Chunk) -> io::Result<()> {
        Ok(())
    }
    async fn send_confirmed(&mut self, c: Chunk) -> io::Result<()> {
        self.start_confirmed(c).await?.wait().await
    }
    async fn start_confirmed(&mut self, c: Chunk) -> io::Result<WriteStart> {
        Ok(WriteStart::Pending(Box::pin(async move {
            tokio::task::yield_now().await;
            if c.channel == frame::MEDIA {
                Err(io::ErrorKind::BrokenPipe.into())
            } else {
                Ok(())
            }
        })))
    }
}
#[tokio::test]
async fn queue_and_completion_differ_and_failed_probes_do_not_count() {
    let d = Diagnostics::new(Role::Md);
    let sink = Sink::default();
    let mut tx = d.wrap_sender(Fake, Mode::Tcp, sink.clone());
    let m = packet(id::MIC_RECORD_END, 0, &[]);
    tx.send(m.clone()).await.unwrap();
    let done = tx.start_confirmed(m).await.unwrap();
    assert_eq!(d.status(Mode::Tcp)["sent"], 1);
    done.wait().await.unwrap();
    tx.send(packet(id::MEDIA_DATA, 0, &[1, 2])).await.unwrap();
    tx.send(packet(id::MEDIA_DATA, 20, &[0, 0])).await.unwrap();
    assert_eq!(
        tx.send(packet(id::MEDIA_DATA, 20, &[1, 2]))
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::BrokenPipe
    );
    let data = sink.0.lock().unwrap();
    assert_eq!(data.events[0].1["stage"], "socket_queued");
    assert_eq!(data.events[1].1["stage"], "written");
    assert_eq!(data.probes, 0);
    assert_eq!(d.status(Mode::Tcp)["media_frames"], 2);
}

#[tokio::test]
async fn hud_logs_are_readable_and_filtered_progress_is_still_available() {
    let d = Diagnostics::new(Role::Md);
    let sink = Sink::default();
    let mut tx = d.wrap_sender(Fake, Mode::Usb, sink.clone());
    for (action, turn) in [(1, 7), (2, 9), (2, 10), (2, 11), (2, 12), (2, 24), (3, 24)] {
        let body = wire::NextTurn {
            action: Some(action),
            next_turn: Some(turn),
            road_name: Some("黄台南路".into()),
            remaining_distance: Some(730),
            total_distance: Some(730),
        }
        .encode_to_vec();
        tx.send(packet(id::NEXT_TURN, 0, &body)).await.unwrap();
    }
    tx.send(packet(id::MEDIA_PROGRESS_BAR, 0, &[8, 1]))
        .await
        .unwrap();
    tx.send(packet(id::VIDEO_HEARTBEAT, 0, &[])).await.unwrap();
    tx.send(packet(id::NAVI_TTS_INIT, 0, &proto::media_init(16000, 1)))
        .await
        .unwrap();
    let data = sink.0.lock().unwrap();
    assert_eq!(data.logs.len(), 8);
    for (line, label) in data.logs.iter().zip([
        "左转",
        "进入环岛",
        "驶出环岛",
        "靠左",
        "靠右",
        "到达目的地",
        "隐藏箭头",
        "16000 Hz",
    ]) {
        assert!(line.contains(label), "{line}");
    }
    assert!(data.logs[0].contains("黄台南路"));
    assert!(data.logs[0].contains("730m"));
    assert!(!data.logs[6].contains("结束"));
    assert_eq!(data.controls.last().unwrap(), &[8, 1]);
    assert_eq!(data.raw.len(), 10);
}

#[tokio::test]
async fn timeline_preserves_transitions_and_presence_even_for_long_lists() {
    let d = Diagnostics::new(Role::Md);
    let sink = Sink::default();
    let mut tx = d.wrap_sender(Fake, Mode::Usb, sink.clone());
    for value in [1, 2, 1, 2, 1] {
        tx.send(packet(
            id::MODULE_STATUS,
            0,
            &proto::module_status(2, value),
        ))
        .await
        .unwrap();
    }
    let entries = (0..33)
        .map(|i| Subscription {
            module: if i == 32 { 0 } else { 1 },
            frequency: None,
            supported: None,
        })
        .collect::<Vec<_>>();
    tx.send(packet(
        id::HU_DATA_SUBSCRIBE_START,
        0,
        &subscription::encode(&entries),
    ))
    .await
    .unwrap();
    tx.send(packet(id::NEXT_TURN, 0, &[8, 3, 16, 24, 40, 0]))
        .await
        .unwrap();
    for service in [id::MODULE_STATUS, id::NEXT_TURN] {
        tx.send(packet(service, 0, &[128])).await.unwrap();
    }
    let data = sink.0.lock().unwrap();
    let e = &data.events;
    assert_eq!(
        e.iter()
            .take(5)
            .map(|(_, v)| v["modules"][0][1].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [1, 2, 1, 2, 1]
    );
    assert_eq!(e[5].1["module_count"], 33);
    assert_eq!(e[5].1["modules_truncated"], true);
    assert_eq!(e[5].1["turn_by_turn"], true);
    assert_eq!(e[6].1["remaining_distance"], 0);
    assert!(e[6].1.get("total_distance").is_none());
    assert_eq!(e[7].1["decode_error"], true);
    assert_eq!(e[8].1["decode_error"], true);
}

#[tokio::test]
async fn microphone_excludes_padding_and_keys_do_not_evict_touch_samples() {
    let (a, b) = tokio::io::duplex(4096);
    let sink = Sink::default();
    let (mut rx, mut tx) = Diagnostics::new(Role::Md)
        .wrap(Multiplexed(a), Mode::Usb, sink.clone())
        .split();
    let (_reader, hu) = Multiplexed(b).split();
    let mut mic = packet(id::VR_MIC_DATA, 42, &[1; 640]);
    mic.body.extend([2, 3]);
    let mut writer = hu.0;
    for c in [
        mic,
        packet(id::TOUCH_HARD_KEY, 0, &[8, 33]),
        packet(id::TOUCH_ACTION, 0, &[]),
        packet(id::TOUCH_ACTION, 0, &[8, 0, 16, 0, 24, 0]),
    ] {
        frame::write_chunk(&mut writer, c.channel, &c.body)
            .await
            .unwrap();
        rx.recv().await.unwrap().unwrap();
    }
    tx.send(packet(id::MIC_RECOG_START, 0, &[])).await.unwrap();
    drop(
        tx.start_confirmed(packet(id::MEDIA_DATA, 20, &[1, 2]))
            .await
            .unwrap(),
    );
    let data = sink.0.lock().unwrap();
    assert_eq!(data.probes, 1);
    assert_eq!(data.mic, [1; 640]);
    assert_eq!(data.packets, [(AudioPath::Mic, 42, 640)]);
    assert_eq!(data.touches, 1);
    assert_eq!(data.boundaries, ["MIC_RECOG_START"]);
}
