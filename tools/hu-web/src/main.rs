use anyhow::{bail, ensure, Context, Result};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse},
    routing::get,
    Router,
};
use openlife_hu::{
    probe::{DialectSelection, ProbeAction, ProbeEvidence, ProbeProgress, RoundEnd},
    usb::{connect_with, connect_with_retry, ReconnectPolicy, UsbConfig},
    Command, Config, Event, HandshakeDialect,
};
use openlife_proto::{
    frame,
    names::ServiceType,
    proto::MobileIdentity,
    service::*,
    transport::{Receiver, Sender, Transport},
    Chunk, Field, Fields, InputEvent, PackedTouch, Point, PointAction, Pointer, TouchAction,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    io,
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, Mutex},
    time::timeout,
};

#[derive(Debug, PartialEq, Eq)]
enum Target {
    Usb {
        serial: Option<String>,
        allow_aoa_switch: bool,
        retry: bool,
        strict_auth: bool,
        trace: bool,
    },
    Tcp {
        ip: IpAddr,
        strict_auth: bool,
        trace: bool,
    },
    Discover {
        strict_auth: bool,
        trace: bool,
    },
}
#[derive(Deserialize)]
struct Version {
    version: String,
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Target> {
    let args: Vec<String> = args.into_iter().collect();
    let mut strict_auth = true;
    let mut trace = false;
    let filtered: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|&arg| match arg {
            "--lenient-auth" => {
                strict_auth = false;
                false
            }
            "--trace" => {
                trace = true;
                false
            }
            _ => true,
        })
        .collect();
    match filtered.first().copied() {
        Some("--usb") => {
            let mut serial = None;
            let mut allow_aoa_switch = false;
            let mut retry = false;
            for &arg in &filtered[1..] {
                match arg {
                    "--aoa" => allow_aoa_switch = true,
                    "--retry" => retry = true,
                    s if !s.starts_with('-') && !s.is_empty() && serial.is_none() => {
                        serial = Some(s.to_owned());
                        allow_aoa_switch = true;
                    }
                    _ => bail!(
                        "usage: openlife-hu-web (--usb [SERIAL] [--aoa] [--retry] | --host IP | --discover) [--lenient-auth] [--trace]"
                    ),
                }
            }
            Ok(Target::Usb {
                serial,
                allow_aoa_switch,
                retry,
                strict_auth,
                trace,
            })
        }
        Some("--host") if filtered.len() == 2 => Ok(Target::Tcp {
            ip: filtered[1].parse()?,
            strict_auth,
            trace,
        }),
        Some("--discover") if filtered.len() == 1 => Ok(Target::Discover { strict_auth, trace }),
        _ => bail!(
            "usage: openlife-hu-web (--usb [SERIAL] [--aoa] [--retry] | --host IP | --discover) [--lenient-auth] [--trace]"
        ),
    }
}

async fn discover_host() -> io::Result<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 7999)).await?;
    let mut packet = [0; 12];
    loop {
        let (n, source) = socket.recv_from(&mut packet).await?;
        if &packet[..n] == b"CarlifeHost" {
            return Ok(source.ip());
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let target = parse_args(std::env::args().skip(1))?;
    let default = match target {
        Target::Usb { .. } => "2.0",
        Target::Tcp { .. } | Target::Discover { .. } => "4.2",
    };
    let page = include_str!("../index.html").replace("__DEFAULT_VERSION__", default);
    let app = Router::new()
        .route("/", get(move || async move { Html(page) }))
        .route("/ws", get(upgrade))
        .with_state(Arc::new(Mutex::new(target)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:8080").await?;
    eprintln!("Open http://127.0.0.1:8080");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn upgrade(
    State(target): State<Arc<Mutex<Target>>>,
    Query(query): Query<Version>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    if !matches!(
        headers.get("origin").map(|v| v.as_bytes()),
        Some(b"http://127.0.0.1:8080" | b"http://localhost:8080")
    ) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(profile) = parse_profile(query.version.as_str()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    ws.max_message_size(4096)
        .on_upgrade(move |mut socket| async move {
            let result = connect(&mut socket, &target, profile).await;
            if let Err(e) = result {
                eprintln!("HU session: {e:#}");
                if let Err(send) = socket
                    .send(Message::Text(
                        json!({"error":format!("{e:#}")}).to_string().into(),
                    ))
                    .await
                {
                    eprintln!("send session error: {send}");
                }
            }
        })
}

type Profile = ((i32, i32), HandshakeDialect, &'static [(&'static str, i32)]);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestedProfile {
    Auto,
    Fixed(Profile),
}

const PLAIN_FEATURES: &[(&str, i32)] = &[("MULTI_TOUCH", 1), ("CONTENT_ENCRYPTION", 0)];
const ENCRYPTED_FEATURES: &[(&str, i32)] = &[("MULTI_TOUCH", 1), ("CONTENT_ENCRYPTION", 1)];

fn parse_profile(version: &str) -> Option<RequestedProfile> {
    match version {
        "auto" => Some(RequestedProfile::Auto),
        "2.0" => Some(RequestedProfile::Fixed((
            (2, 0),
            HandshakeDialect::Standard,
            PLAIN_FEATURES,
        ))),
        "3.0" => Some(RequestedProfile::Fixed((
            (3, 0),
            HandshakeDialect::Standard,
            PLAIN_FEATURES,
        ))),
        "3.0-plain" => Some(RequestedProfile::Fixed((
            (3, 0),
            HandshakeDialect::SystemPlain30,
            PLAIN_FEATURES,
        ))),
        "3.2" => Some(RequestedProfile::Fixed((
            (3, 2),
            HandshakeDialect::SystemPlain32,
            PLAIN_FEATURES,
        ))),
        "4.1" => Some(RequestedProfile::Fixed((
            (4, 1),
            HandshakeDialect::CarWithEncrypted41,
            ENCRYPTED_FEATURES,
        ))),
        "4.2" => Some(RequestedProfile::Fixed((
            (4, 2),
            HandshakeDialect::Standard,
            PLAIN_FEATURES,
        ))),
        _ => None,
    }
}

fn build_features(base: &'static [(&'static str, i32)], is_usb: bool) -> Vec<(&'static str, i32)> {
    let mut features = base.to_vec();
    features.push(("I_FRAME_INTERVAL", 300));
    if is_usb {
        features.push(("USB_MTU", 16384));
        features.push(("CONNECT_TYPE", 2));
    } else {
        features.push(("CONNECT_TYPE", 5));
    }
    features
}

const MAX_AUTO_PROBE_ROUNDS: u8 = 6;

fn next_auto_probe_delay(
    selection: &mut DialectSelection,
    tried: &mut Vec<HandshakeDialect>,
    rounds: &mut u8,
    evidence: ProbeEvidence,
    cause: RoundEnd,
) -> Option<Duration> {
    if cause == RoundEnd::Transport || evidence.video_sync || *rounds >= MAX_AUTO_PROBE_ROUNDS {
        return None;
    }
    match selection.on_round_ended(evidence, cause) {
        ProbeAction::Retry {
            delay,
            switched: true,
        } if !tried.contains(&selection.current()) => {
            *rounds += 1;
            tried.push(selection.current());
            Some(delay)
        }
        ProbeAction::Retry {
            delay,
            switched: false,
        } => {
            *rounds += 1;
            Some(delay)
        }
        _ => None,
    }
}

async fn connect(
    ws: &mut WebSocket,
    target: &Mutex<Target>,
    requested: RequestedProfile,
) -> Result<()> {
    let target = timeout(Duration::from_secs(2), target.lock())
        .await
        .context("设备被其他页面占用")?;
    let (strict_auth, trace) = match &*target {
        Target::Usb {
            strict_auth, trace, ..
        }
        | Target::Tcp {
            strict_auth, trace, ..
        }
        | Target::Discover { strict_auth, trace } => (*strict_auth, *trace),
    };
    let is_usb = matches!(*target, Target::Usb { .. });
    let mut selection = match requested {
        RequestedProfile::Auto => DialectSelection::new(true, HandshakeDialect::CarWithEncrypted41),
        RequestedProfile::Fixed((_, dialect, _)) => DialectSelection::new(false, dialect),
    };
    let mut tried = vec![selection.current()];
    let mut rounds = 1u8;
    let progress = Arc::new(ProbeProgress::default());

    loop {
        progress.reset();
        let (version, dialect, base_features) = match requested {
            RequestedProfile::Auto => (
                selection.version(),
                selection.current(),
                if selection.content_encryption() {
                    ENCRYPTED_FEATURES
                } else {
                    PLAIN_FEATURES
                },
            ),
            RequestedProfile::Fixed(profile) => profile,
        };
        let features = build_features(base_features, is_usb)
            .into_iter()
            .map(|(k, v)| (k.into(), v))
            .collect();
        let config = Config {
            version,
            dialect,
            resume_usb: is_usb,
            strict_auth,
            features,
            timeout: if is_usb {
                Duration::from_secs(20)
            } else {
                Config::default().timeout
            },
            probe: Some(Arc::clone(&progress)),
            ..Config::default()
        };
        eprintln!("Connecting {}.{} ({dialect:?})", version.0, version.1);
        let result = match &*target {
            Target::Usb {
                serial,
                allow_aoa_switch,
                retry,
                ..
            } => {
                let usb_config = UsbConfig {
                    serial: serial.clone(),
                    allow_aoa_switch: *allow_aoa_switch,
                    ..UsbConfig::default()
                };
                let transport = if *retry {
                    let policy = ReconnectPolicy {
                        max_attempts: Some(15),
                        ..ReconnectPolicy::default()
                    };
                    connect_with_retry(&policy, || connect_with(usb_config.clone())).await
                } else {
                    connect_with(usb_config).await
                };
                match transport {
                    Ok(transport) => bridge(ws, TracingTransport::new(transport, trace), config)
                        .await
                        .map_err(|err| (err, None)),
                    Err(err) => Err((err, Some(RoundEnd::Transport))),
                }
            }
            Target::Tcp { ip, .. } => {
                match openlife_tcp::connect(
                    openlife_tcp::default_addresses(*ip),
                    Duration::from_secs(5),
                )
                .await
                {
                    Ok(transport) => bridge(ws, TracingTransport::new(transport, trace), config)
                        .await
                        .map_err(|err| (err, None)),
                    Err(err) => Err((err.into(), Some(RoundEnd::Transport))),
                }
            }
            Target::Discover { .. } => {
                let discovered = timeout(Duration::from_secs(10), discover_host())
                    .await
                    .context("no CarlifeHost beacon on UDP 7999");
                match discovered {
                    Ok(Ok(ip)) => {
                        eprintln!("Discovered CarLife host at {ip}");
                        match openlife_tcp::connect(
                            openlife_tcp::default_addresses(ip),
                            Duration::from_secs(5),
                        )
                        .await
                        {
                            Ok(transport) => {
                                bridge(ws, TracingTransport::new(transport, trace), config)
                                    .await
                                    .map_err(|err| (err, None))
                            }
                            Err(err) => Err((err.into(), Some(RoundEnd::Transport))),
                        }
                    }
                    Ok(Err(err)) => Err((err.into(), Some(RoundEnd::Transport))),
                    Err(err) => Err((err, Some(RoundEnd::Transport))),
                }
            }
        };

        match result {
            Ok(()) => return Ok(()),
            Err((err, transport_cause)) => {
                let evidence = progress.evidence();
                let cause = transport_cause.unwrap_or(if evidence.started {
                    RoundEnd::VideoStartup
                } else {
                    RoundEnd::Command
                });
                if let Some(delay) =
                    next_auto_probe_delay(&mut selection, &mut tried, &mut rounds, evidence, cause)
                {
                    eprintln!(
                        "Auto dialect probe round ended ({err:#}); switching in {:.1}s -> {}.{} ({:?})",
                        delay.as_secs_f32(),
                        selection.version().0,
                        selection.version().1,
                        selection.current(),
                    );
                    tokio::time::sleep(delay).await;
                } else {
                    return Err(err);
                }
            }
        }
    }
}

struct TracingTransport<T> {
    inner: T,
    enabled: bool,
}

impl<T> TracingTransport<T> {
    fn new(inner: T, enabled: bool) -> Self {
        Self { inner, enabled }
    }
}

struct TracingRx<R> {
    inner: R,
    enabled: bool,
}

struct TracingTx<S> {
    inner: S,
    enabled: bool,
}

impl<T: Transport> Transport for TracingTransport<T> {
    type Rx = TracingRx<T::Rx>;
    type Tx = TracingTx<T::Tx>;

    fn split(self) -> (Self::Rx, Self::Tx) {
        let (rx, tx) = self.inner.split();
        (
            TracingRx {
                inner: rx,
                enabled: self.enabled,
            },
            TracingTx {
                inner: tx,
                enabled: self.enabled,
            },
        )
    }
}

impl<R: Receiver> Receiver for TracingRx<R> {
    async fn recv(&mut self) -> io::Result<Option<Chunk>> {
        let res = self.inner.recv().await;
        if self.enabled {
            if let Ok(Some(ref chunk)) = res {
                if let Some(msg) = frame::decode(chunk.channel, &chunk.body) {
                    if !matches!(
                        msg.service_type,
                        VIDEO_DATA
                            | VIDEO_HEARTBEAT
                            | MEDIA_DATA
                            | NAVI_TTS_DATA
                            | VR_DATA
                            | VR_MIC_DATA
                    ) {
                        let preview = &msg.body[..msg.body.len().min(64)];
                        eprintln!(
                            "[RX] ch={} svc={} len={} ts={:?} body={preview:02x?}",
                            chunk.channel,
                            ServiceType(msg.service_type),
                            msg.body.len(),
                            msg.timestamp_ms,
                        );
                    }
                }
            }
        }
        res
    }
}

impl<S: Sender> Sender for TracingTx<S> {
    async fn send(&mut self, chunk: Chunk) -> io::Result<()> {
        if self.enabled {
            if let Some(msg) = frame::decode(chunk.channel, &chunk.body) {
                if msg.service_type != VIDEO_HEARTBEAT {
                    eprintln!(
                        "[TX] ch={} svc={} len={}",
                        chunk.channel,
                        ServiceType(msg.service_type),
                        msg.body.len()
                    );
                }
            }
        }
        self.inner.send(chunk).await
    }

    async fn send_confirmed(&mut self, chunk: Chunk) -> io::Result<()> {
        if self.enabled {
            if let Some(msg) = frame::decode(chunk.channel, &chunk.body) {
                if msg.service_type != VIDEO_HEARTBEAT {
                    eprintln!(
                        "[TX_CONFIRMED] ch={} svc={} len={}",
                        chunk.channel,
                        ServiceType(msg.service_type),
                        msg.body.len()
                    );
                }
            }
        }
        self.inner.send_confirmed(chunk).await
    }
}

async fn bridge(ws: &mut WebSocket, connection: impl Transport, config: Config) -> Result<()> {
    let (tx, rx) = mpsc::channel(64);
    let (events, mut incoming) = mpsc::channel(32);
    let (failed, mut errors) = tokio::sync::oneshot::channel();
    let mut failed = Some(failed);
    let hu = openlife_hu::run(connection, config, rx, move |e| {
        if let Err(err) = events.try_send(e) {
            if let Some(notify) = failed.take() {
                let _ = notify.send(err.to_string());
            }
        }
    });
    tokio::pin!(hu);
    let mut audio = [(0, 0); 3];
    let mut size = None;
    loop {
        tokio::select! {
            result=&mut hu=>return result,
            Ok(error)=&mut errors=>bail!("browser output queue: {error}"),
            input=ws.recv()=>match input.transpose()? {
                None|Some(Message::Close(_))=>break,
                Some(Message::Text(text))=>{
                    let command = parse_ws_command(&text, size)?;
                    tx.try_send(command).context("queue command")?;
                }
                Some(Message::Binary(_))=>bail!("expected JSON command"),
                _=>(),
            },
            Some(event)=incoming.recv()=>{
                let msg=match event {
                    Event::Ready{mobile, video}=>{
                        eprintln!("Ready {video:?} {mobile:?}");
                        size=Some((video.width,video.height));
                        Message::Text(ready_json(&mobile, video.width, video.height, video.frame_rate).into())
                    }
                    Event::Video{data,..}=>{
                        let mut packet = Vec::with_capacity(1 + data.len());
                        packet.push(2);
                        packet.extend_from_slice(&data);
                        Message::Binary(packet.into())
                    }
                    Event::Audio(msg)=>{
                        let prev = audio;
                        let payload = pcm(&mut audio, msg)?;
                        if audio != prev {
                            let summary = audio_summary(&audio);
                            timeout(Duration::from_secs(2), ws.send(Message::Text(json!({"audio":summary}).to_string().into())))
                                .await
                                .context("browser stalled")??;
                        }
                        match payload {
                            Some(data)=>Message::Binary(data.into()),
                            None=>continue,
                        }
                    }
                    Event::Control(_)=>continue,
                };
                timeout(Duration::from_secs(2),ws.send(msg)).await.context("browser stalled")??;
            }
        }
    }
    if size.is_some() {
        tx.try_send(Command::Pause).context("pause on disconnect")?;
        drop(tx);
        timeout(Duration::from_secs(2), hu)
            .await
            .context("stop HU")??;
    }
    Ok(())
}

fn pcm(formats: &mut [(u32, u8); 3], msg: openlife_proto::Message) -> Result<Option<Vec<u8>>> {
    let lane = (msg.service_type >> 16) as u8;
    let Some(format) = lane
        .checked_sub(3)
        .and_then(|i| formats.get_mut(usize::from(i)))
    else {
        return Ok(None);
    };
    let mut packet = Vec::with_capacity(6 + msg.body.len());
    packet.push(lane);
    match msg.service_type {
        MEDIA_INIT | NAVI_TTS_INIT | VR_INIT => {
            let mut fields = Fields::new(&msg.body);
            let mut values = [0; 3];
            while let Some(field) = fields.next_field() {
                if let Field::Varint {
                    number: number @ 1..=3,
                    value,
                } = field
                {
                    values[number as usize - 1] = value;
                }
            }
            let [rate, channels, bits] = values;
            ensure!(
                (8000..=96000).contains(&rate) && matches!(channels, 1 | 2) && bits == 16,
                "unsupported PCM {values:?}"
            );
            *format = (rate as u32, channels as u8);
            return Ok(None);
        }
        NAVI_TTS_END => {
            // The last prompt samples may still be scheduled in Web Audio.
            *format = (0, 0);
            return Ok(None);
        }
        MEDIA_STOP | VR_STOP => *format = (0, 0),
        MEDIA_PAUSE => return Ok(Some(vec![lane, 0, 0, 0, 0, 0])),
        MEDIA_DATA if format.0 == 0 => return Ok(None),
        MEDIA_DATA | NAVI_TTS_DATA | VR_DATA => {
            ensure!(format.0 != 0, "PCM without format on {lane}")
        }
        _ => return Ok(None),
    }
    packet.extend(format.0.to_be_bytes());
    packet.push(format.1);
    if format.0 != 0 {
        packet.extend(msg.body);
    }
    Ok(Some(packet))
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum WsControl {
    Key { code: i32 },
    Control { action: String },
}

fn parse_ws_command(text: &str, size: Option<(i32, i32)>) -> Result<Command> {
    if let Ok(ctrl) = serde_json::from_str::<WsControl>(text) {
        return match ctrl {
            WsControl::Key { code } => Ok(Command::Input(InputEvent::Key(code))),
            WsControl::Control { action } => match action.as_str() {
                "pause" => Ok(Command::Pause),
                "resume" => Ok(Command::Resume),
                _ => bail!("unknown control action: {action}"),
            },
        };
    }
    let event = touch(text, size.context("waiting for video format")?)?;
    Ok(Command::Input(event))
}

fn ready_json(mobile: &MobileIdentity, width: i32, height: i32, frame_rate: i32) -> String {
    json!({
        "ready": [width, height, frame_rate],
        "mobile": {
            "brand": mobile.device.brand,
            "model": mobile.device.model,
            "os": mobile.device.os,
            "manufacturer": mobile.manufacturer,
            "carlifeVersion": mobile.carlife_version,
        }
    })
    .to_string()
}

fn audio_summary(formats: &[(u32, u8); 3]) -> String {
    let names = ["MEDIA", "TTS", "VR"];
    let active: Vec<String> = formats
        .iter()
        .zip(names)
        .filter(|((rate, _), _)| *rate > 0)
        .map(|((rate, ch), name)| format!("{name} {}kHz/{}ch", *rate as f32 / 1000.0, ch))
        .collect();
    if active.is_empty() {
        "音频空闲".into()
    } else {
        active.join(" · ")
    }
}

#[derive(Deserialize)]
struct Touch {
    mode: String,
    action: u32,
    points: Vec<(u8, u16, u16)>,
}
fn touch(text: &str, (w, h): (i32, i32)) -> Result<InputEvent> {
    let Touch {
        mode,
        action,
        points,
    } = serde_json::from_str(text)?;
    ensure!(
        points
            .iter()
            .all(|&(_, x, y)| i32::from(x) < w && i32::from(y) < h),
        "outside video"
    );
    let point = |&(_, x, y): &(u8, u16, u16)| Point {
        x: x.into(),
        y: y.into(),
    };
    let first = point(points.first().context("empty touch")?);
    let second = points.get(1).map(point);
    if mode == "gesture" {
        ensure!(points.len() == 1, "expected one gesture point");
        let action = match action {
            5 => PointAction::Click,
            6 => PointAction::DoubleClick,
            7 => PointAction::LongPress,
            _ => bail!("invalid gesture"),
        };
        return Ok(InputEvent::Point {
            action,
            first,
            second,
        });
    }
    ensure!(mode == "action3" || points.len() <= 2, "too many contacts");
    let packed = PackedTouch::new(
        action,
        points
            .into_iter()
            .map(|(id, x, y)| Pointer { id, x, y })
            .collect(),
    )
    .context("invalid pointer action")?;
    Ok(match mode.as_str() {
        "action3" => InputEvent::Packed(packed),
        "action" => InputEvent::Action {
            touch: TouchAction {
                action: action as i32,
                x: first.x,
                y: first.y,
            },
            second,
        },
        "legacy" => InputEvent::Point {
            first,
            second,
            action: match action {
                0 => PointAction::Down,
                1 => PointAction::Up,
                2 => PointAction::Move,
                0x105 => PointAction::PointerDown,
                6 => PointAction::PointerUp,
                0x106 => PointAction::OtherPointerUp,
                _ => bail!("invalid legacy action"),
            },
        },
        _ => bail!("unknown touch mode"),
    })
}

#[cfg(test)]
mod tests;
