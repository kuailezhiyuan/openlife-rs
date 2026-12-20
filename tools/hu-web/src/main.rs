mod timeline;

use anyhow::{bail, ensure, Context, Result};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse},
    routing::get,
    Router,
};
use openlife_hu::{
    probe::{DialectSelection, ProbeAction, ProbeEvidence, ProbeProgress, RoundEnd},
    BtFeatureConfig, Command, Config, Event, HandshakeDialect, TraceDirection, TraceEntry,
};
use openlife_proto::{
    names::module_state,
    proto::{self, MobileIdentity},
    service::*,
    transport::Transport,
    vehicle::{Gps, Speed, VehicleData},
    InputEvent, NextTurn, PackedTouch, Point, PointAction, Pointer, TouchAction,
};
use openlife_usb::host::{
    connect_with, connect_with_retry, ReconnectPolicy, UsbConfig, UsbLog, UsbLogLevel,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    io,
    net::{IpAddr, Ipv4Addr},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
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
    sample: Option<String>,
    transport: Option<String>,
    host: Option<String>,
}

#[derive(Clone)]
struct AppState {
    port: u16,
    target: Arc<Mutex<Target>>,
    timeline: Arc<Mutex<timeline::TimelineStore>>,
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
        None => Ok(Target::Usb {
            serial: None,
            allow_aoa_switch: true,
            retry: true,
            strict_auth,
            trace,
        }),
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
                        "usage: openlife-hu-web [--usb [SERIAL] [--aoa] [--retry] | --host IP | --discover] [--lenient-auth] [--trace]"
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
            "usage: openlife-hu-web [--usb [SERIAL] [--aoa] [--retry] | --host IP | --discover] [--lenient-auth] [--trace]"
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

fn resolve_target(base: &Target, transport: Option<&str>, host: Option<&str>) -> Result<Target> {
    let (serial, strict_auth, trace) = match base {
        Target::Usb {
            serial,
            strict_auth,
            trace,
            ..
        } => (serial.clone(), *strict_auth, *trace),
        Target::Tcp {
            strict_auth, trace, ..
        }
        | Target::Discover { strict_auth, trace } => (None, *strict_auth, *trace),
    };
    match transport {
        None => Ok(match base {
            Target::Usb {
                serial,
                allow_aoa_switch,
                retry,
                strict_auth,
                trace,
            } => Target::Usb {
                serial: serial.clone(),
                allow_aoa_switch: *allow_aoa_switch,
                retry: *retry,
                strict_auth: *strict_auth,
                trace: *trace,
            },
            Target::Tcp {
                ip,
                strict_auth,
                trace,
            } => Target::Tcp {
                ip: *ip,
                strict_auth: *strict_auth,
                trace: *trace,
            },
            Target::Discover { strict_auth, trace } => Target::Discover {
                strict_auth: *strict_auth,
                trace: *trace,
            },
        }),
        Some("usb-aoa") => Ok(Target::Usb {
            serial,
            allow_aoa_switch: true,
            retry: true,
            strict_auth,
            trace,
        }),
        Some("usb") => Ok(Target::Usb {
            serial,
            allow_aoa_switch: false,
            retry: false,
            strict_auth,
            trace,
        }),
        Some("discover") => Ok(Target::Discover { strict_auth, trace }),
        Some("tcp") => {
            let ip = host
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("请输入手机 IP")?
                .parse()
                .context("无效 IP 地址")?;
            Ok(Target::Tcp {
                ip,
                strict_auth,
                trace,
            })
        }
        Some(other) => bail!("unknown transport mode: {other}"),
    }
}

const DEFAULT_PORT: u16 = 8080;
const MAX_PORT_OFFSET: u16 = 19;

async fn bind_loopback(
    start_port: u16,
    max_offset: u16,
) -> io::Result<(tokio::net::TcpListener, u16)> {
    for offset in 0..=max_offset {
        let Some(port) = start_port.checked_add(offset) else {
            break;
        };
        match tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
            Ok(listener) => return Ok((listener, port)),
            Err(err) if err.kind() == io::ErrorKind::AddrInUse && offset < max_offset => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        format!("no free loopback port starting at {start_port}"),
    ))
}

fn is_allowed_origin(origin: Option<&[u8]>, port: u16) -> bool {
    let Some(origin) = origin else {
        return false;
    };
    let loopback = format!("http://127.0.0.1:{port}");
    let localhost = format!("http://localhost:{port}");
    origin == loopback.as_bytes() || origin == localhost.as_bytes()
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let target = parse_args(std::env::args().skip(1))?;
    let (default_transport, default_host) = match &target {
        Target::Usb {
            allow_aoa_switch: true,
            ..
        } => ("usb-aoa", String::new()),
        Target::Usb { .. } => ("usb", String::new()),
        Target::Discover { .. } => ("discover", String::new()),
        Target::Tcp { ip, .. } => ("tcp", ip.to_string()),
    };
    let page = include_str!("../index.html")
        .replace("__DEFAULT_VERSION__", "auto")
        .replace("__DEFAULT_TRANSPORT__", default_transport)
        .replace("__DEFAULT_HOST__", &default_host);
    let (listener, port) = bind_loopback(DEFAULT_PORT, MAX_PORT_OFFSET).await?;
    let state = AppState {
        port,
        target: Arc::new(Mutex::new(target)),
        timeline: Arc::new(Mutex::new(timeline::TimelineStore::default())),
    };
    let app = Router::new()
        .route("/", get(move || async move { Html(page) }))
        .route("/ws", get(upgrade))
        .route("/timeline", get(export_timeline))
        .with_state(state);
    if port != DEFAULT_PORT {
        eprintln!("Port {DEFAULT_PORT} is in use; using http://127.0.0.1:{port}");
    }
    eprintln!("Open http://127.0.0.1:{port}");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn export_timeline(State(state): State<AppState>) -> impl IntoResponse {
    let store = state.timeline.lock().await;
    let body = serde_json::to_string_pretty(&*store).unwrap_or_else(|_| "{}".to_owned());
    (
        [
            (header::CONTENT_TYPE, "application/json; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"carlife-timeline.json\"",
            ),
        ],
        body,
    )
}

async fn upgrade(
    State(state): State<AppState>,
    Query(query): Query<Version>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    if !is_allowed_origin(headers.get("origin").map(|v| v.as_bytes()), state.port) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(profile) = parse_profile(query.version.as_str()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(sample) = parse_sample(query.sample.as_deref()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    ws.max_message_size(32 * 1024)
        .on_upgrade(move |mut socket| async move {
            let result = connect(&mut socket, &state, profile, sample, &query).await;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HuSample {
    Generic,
    Honda20772104,
}

fn parse_sample(sample: Option<&str>) -> Option<HuSample> {
    match sample {
        None | Some("generic") => Some(HuSample::Generic),
        Some("honda-20772104") => Some(HuSample::Honda20772104),
        _ => None,
    }
}

fn build_sample_config(
    sample: HuSample,
    version: (i32, i32),
    dialect: HandshakeDialect,
    features: Vec<(std::borrow::Cow<'static, str>, i32)>,
    is_usb: bool,
    strict_auth: bool,
    probe: Arc<ProbeProgress>,
) -> Config {
    let (base, bt_features) = match sample {
        HuSample::Generic => (
            Config::default(),
            Some(BtFeatureConfig {
                audio_support: false,
                name: "CarLife_PC".into(),
                mac: "00:11:22:33:44:55".into(),
            }),
        ),
        HuSample::Honda20772104 => (Config::honda_20772104_sample(), None),
    };
    Config {
        version,
        dialect,
        resume_usb: is_usb,
        strict_auth,
        features,
        bt_features,
        timeout: if is_usb {
            Duration::from_secs(20)
        } else {
            base.timeout
        },
        probe: Some(probe),
        ..base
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

async fn release_adb_server() {
    let _ = timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(|| {
            let _ = std::process::Command::new("adb")
                .arg("kill-server")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }),
    )
    .await;
}

async fn connect(
    ws: &mut WebSocket,
    state: &AppState,
    requested: RequestedProfile,
    sample: HuSample,
    query: &Version,
) -> Result<()> {
    let _guard = timeout(Duration::from_secs(2), state.target.lock())
        .await
        .context("设备被其他页面占用")?;
    let target = resolve_target(&_guard, query.transport.as_deref(), query.host.as_deref())?;
    let version_label = query.version.as_str();
    let timeline = &state.timeline;
    let (strict_auth, trace) = match &target {
        Target::Usb {
            strict_auth, trace, ..
        }
        | Target::Tcp {
            strict_auth, trace, ..
        }
        | Target::Discover { strict_auth, trace } => (*strict_auth, *trace),
    };
    let is_usb = matches!(target, Target::Usb { .. });
    let mut selection = match requested {
        RequestedProfile::Auto => DialectSelection::new(true, HandshakeDialect::CarWithEncrypted41),
        RequestedProfile::Fixed((_, dialect, _)) => DialectSelection::new(false, dialect),
    };
    let mut tried = vec![selection.current()];
    let mut rounds = 1u8;
    let progress = Arc::new(ProbeProgress::default());
    let mut session_id = 0u64;

    loop {
        session_id += 1;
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
        let (sample_name, notes) = match sample {
            HuSample::Generic => (
                "generic",
                "Generic HU (channel=20029999, OpenLife, 1280x720@30fps)",
            ),
            HuSample::Honda20772104 => (
                "honda-20772104",
                "Honda 20772104 sample (channel=20772104, version_name=1.1.0, empty brand/model, 1024x768@30fps, HU_DATA_SUBSCRIBE([0]) before HU_INFO; version/encryption/features adjusted per UI selector)",
            ),
        };
        {
            let mut store = timeline.lock().await;
            store.reset(timeline::TimelineMeta {
                session_id,
                clock: "monotonic_session_start_us",
                sample: sample_name.to_owned(),
                version: format!(
                    "{version_label} -> {}.{} ({dialect:?})",
                    version.0, version.1
                ),
                notes: notes.to_owned(),
                ended_at_us: None,
                dropped: 0,
            });
        }
        let (ui_log_tx, mut ui_log_rx) = mpsc::unbounded_channel::<Value>();
        let start_text = format!(
            "[*] 启动协议会话: {}.{} ({dialect:?}, sample={sample_name})",
            version.0, version.1
        );
        eprintln!("{start_text}");
        send_ui_log(
            ws,
            json!({ "log": { "text": start_text, "cls": "log-warn", "frequent": false } }),
        )
        .await;

        let (trace_tx, mut trace_rx) = mpsc::unbounded_channel();
        let timeline_clone = Arc::clone(timeline);
        let ui_log_for_trace = ui_log_tx.clone();
        let trace_task = tokio::spawn(async move {
            while let Some(entry) = trace_rx.recv().await {
                timeline_clone.lock().await.push(&entry);
                if let Some((msg, line)) = trace_log_json(&entry) {
                    if trace
                        && !matches!(
                            entry.service_type,
                            MD_INFO
                                | HU_INFO
                                | HU_AUTHEN_REQUEST
                                | MD_AUTHEN_RESPONSE
                                | HU_RSA_PUBLIC_KEY
                                | MD_AES_SEED
                        )
                    {
                        let preview = &entry.body[..entry.body.len().min(64)];
                        eprintln!(
                            "{line} ch={} ts={:?} body={preview:02x?}",
                            entry.channel, entry.timestamp_ms
                        );
                    } else {
                        eprintln!("{line}");
                    }
                    let _ = ui_log_for_trace.send(msg);
                }
            }
        });
        let (usb_log_tx, mut usb_log_rx) = mpsc::unbounded_channel::<UsbLog>();
        let ui_log_for_usb = ui_log_tx.clone();
        let usb_log_task = tokio::spawn(async move {
            while let Some(log) = usb_log_rx.recv().await {
                let (msg, line) = usb_log_json(&log);
                eprintln!("{line}");
                let _ = ui_log_for_usb.send(msg);
            }
        });
        let features = build_features(base_features, is_usb)
            .into_iter()
            .map(|(k, v)| (k.into(), v))
            .collect();
        let mut config = build_sample_config(
            sample,
            version,
            dialect,
            features,
            is_usb,
            strict_auth,
            Arc::clone(&progress),
        );
        config.trace = Some(trace_tx);
        let usb_cancel = Arc::new(AtomicBool::new(false));
        let mut ws_closed = false;
        let result = match &target {
            Target::Usb {
                serial,
                allow_aoa_switch,
                retry,
                ..
            } => {
                if *allow_aoa_switch {
                    let adb_text = "[*] 正在检查并释放 adb 占用的 Android USB 接口...";
                    eprintln!("{adb_text}");
                    send_ui_log(
                        ws,
                        json!({ "log": { "text": adb_text, "cls": "log-warn", "frequent": false } }),
                    )
                    .await;
                    release_adb_server().await;
                }
                let usb_config = UsbConfig {
                    serial: serial.clone(),
                    allow_aoa_switch: *allow_aoa_switch,
                    log: Some(usb_log_tx.clone()),
                    cancel: Some(Arc::clone(&usb_cancel)),
                    ..UsbConfig::default()
                };
                let transport = drive_transport(ws, &mut ui_log_rx, Some(&usb_cancel), async {
                    if *retry {
                        let policy = ReconnectPolicy {
                            max_attempts: Some(4),
                            ..ReconnectPolicy::default()
                        };
                        connect_with_retry(&policy, || connect_with(usb_config.clone())).await
                    } else {
                        connect_with(usb_config).await
                    }
                })
                .await?;
                drop(usb_log_tx);
                match transport {
                    None => {
                        ws_closed = true;
                        Ok(())
                    }
                    Some(Ok(transport)) => bridge(ws, transport, config, &mut ui_log_rx)
                        .await
                        .map_err(|err| (err, None)),
                    Some(Err(err)) => {
                        let err_text = format!("[-] USB 连接建立失败: {err:#}");
                        eprintln!("{err_text}");
                        send_ui_log(
                            ws,
                            json!({ "log": { "text": err_text, "cls": "log-err", "frequent": false } }),
                        )
                        .await;
                        Err((err, Some(RoundEnd::Transport)))
                    }
                }
            }
            Target::Tcp { ip, .. } => {
                drop(usb_log_tx);
                let tcp_text = format!("[*] 正在连接 TCP 手机端: {ip}...");
                eprintln!("{tcp_text}");
                send_ui_log(
                    ws,
                    json!({ "log": { "text": tcp_text, "cls": "log-warn", "frequent": false } }),
                )
                .await;
                connect_tcp(ws, &mut ui_log_rx, *ip, config, &mut ws_closed).await
            }
            Target::Discover { .. } => {
                drop(usb_log_tx);
                let disc_text = "[*] 正在等待 UDP 7999 局域网发现广播...";
                eprintln!("{disc_text}");
                send_ui_log(
                    ws,
                    json!({ "log": { "text": disc_text, "cls": "log-warn", "frequent": false } }),
                )
                .await;
                let discovered = drive_transport(ws, &mut ui_log_rx, None, async {
                    timeout(Duration::from_secs(10), discover_host())
                        .await
                        .context("no CarlifeHost beacon on UDP 7999")
                })
                .await?;
                match discovered {
                    None => {
                        ws_closed = true;
                        Ok(())
                    }
                    Some(Ok(Ok(ip))) => {
                        let found_text = format!("[+] 发现 CarLife 主机: {ip}，正在连接 TCP...");
                        eprintln!("{found_text}");
                        send_ui_log(
                            ws,
                            json!({ "log": { "text": found_text, "cls": "log-mod", "frequent": false } }),
                        )
                        .await;
                        connect_tcp(ws, &mut ui_log_rx, ip, config, &mut ws_closed).await
                    }
                    Some(Ok(Err(err))) => {
                        let err: anyhow::Error = err.into();
                        let err_text = format!("[-] UDP 7999 局域网发现失败: {err:#}");
                        eprintln!("{err_text}");
                        send_ui_log(
                            ws,
                            json!({ "log": { "text": err_text, "cls": "log-err", "frequent": false } }),
                        )
                        .await;
                        Err((err, Some(RoundEnd::Transport)))
                    }
                    Some(Err(err)) => {
                        let err_text = format!("[-] UDP 7999 局域网发现失败: {err:#}");
                        eprintln!("{err_text}");
                        send_ui_log(
                            ws,
                            json!({ "log": { "text": err_text, "cls": "log-err", "frequent": false } }),
                        )
                        .await;
                        Err((err, Some(RoundEnd::Transport)))
                    }
                }
            }
        };

        drop(ui_log_tx);
        let _ = usb_log_task.await;
        let _ = trace_task.await;
        if !ws_closed {
            drain_ui_logs(ws, &mut ui_log_rx).await;
        }
        {
            let mut store = timeline.lock().await;
            let ended_at_us = store.events.last().map(|e| e.last_us);
            store.finish(ended_at_us);
        }
        if ws_closed {
            return Ok(());
        }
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
                    let switch_text = format!(
                        "[!] 自动协商本轮结束 ({err:#})；{:.1}s 后切换 -> {}.{} ({:?})",
                        delay.as_secs_f32(),
                        selection.version().0,
                        selection.version().1,
                        selection.current(),
                    );
                    eprintln!("{switch_text}");
                    send_ui_log(
                        ws,
                        json!({ "log": { "text": switch_text, "cls": "log-warn", "frequent": false } }),
                    )
                    .await;
                    if !wait_or_ws_close(ws, delay).await? {
                        return Ok(());
                    }
                } else {
                    return Err(err);
                }
            }
        }
    }
}

async fn connect_tcp(
    ws: &mut WebSocket,
    ui_log_rx: &mut mpsc::UnboundedReceiver<Value>,
    ip: IpAddr,
    config: Config,
    ws_closed: &mut bool,
) -> std::result::Result<(), (anyhow::Error, Option<RoundEnd>)> {
    let transport = match drive_transport(
        ws,
        ui_log_rx,
        None,
        openlife_tcp::connect_staged(
            openlife_tcp::default_addresses(ip),
            Duration::from_secs(5),
            Duration::from_millis(100),
        ),
    )
    .await
    {
        Ok(t) => t,
        Err(err) => return Err((err, Some(RoundEnd::Transport))),
    };
    match transport {
        None => {
            *ws_closed = true;
            Ok(())
        }
        Some(Ok(transport)) => {
            let ready_text = format!("[+] TCP 7 通道已连接 ({ip})，启动协议握手状态机...");
            eprintln!("{ready_text}");
            send_ui_log(
                ws,
                json!({ "log": { "text": ready_text, "cls": "log-mod", "frequent": false } }),
            )
            .await;
            bridge(ws, transport, config, ui_log_rx)
                .await
                .map_err(|err| (err, None))
        }
        Some(Err(err)) => {
            let err: anyhow::Error = err.into();
            let err_text = format!("[-] TCP 连接建立失败 ({ip}): {err:#}");
            eprintln!("{err_text}");
            send_ui_log(
                ws,
                json!({ "log": { "text": err_text, "cls": "log-err", "frequent": false } }),
            )
            .await;
            Err((err, Some(RoundEnd::Transport)))
        }
    }
}

async fn send_ui_log(ws: &mut WebSocket, msg: Value) {
    let _ = timeout(
        Duration::from_secs(2),
        ws.send(Message::Text(msg.to_string().into())),
    )
    .await;
}

async fn drain_ui_logs(ws: &mut WebSocket, ui_log_rx: &mut mpsc::UnboundedReceiver<Value>) {
    while let Ok(msg) = ui_log_rx.try_recv() {
        send_ui_log(ws, msg).await;
    }
}

async fn drive_transport<F, Out>(
    ws: &mut WebSocket,
    ui_log_rx: &mut mpsc::UnboundedReceiver<Value>,
    cancel_flag: Option<&AtomicBool>,
    fut: F,
) -> Result<Option<Out>>
where
    F: std::future::Future<Output = Out>,
{
    tokio::pin!(fut);
    loop {
        tokio::select! {
            res = &mut fut => {
                drain_ui_logs(ws, ui_log_rx).await;
                return Ok(Some(res));
            }
            Some(msg) = ui_log_rx.recv() => {
                send_ui_log(ws, msg).await;
            }
            input = ws.recv() => {
                if matches!(input.transpose()?, None | Some(Message::Close(_))) {
                    if let Some(flag) = cancel_flag {
                        flag.store(true, Ordering::Release);
                    }
                    return Ok(None);
                }
            }
        }
    }
}

async fn wait_or_ws_close(ws: &mut WebSocket, delay: Duration) -> Result<bool> {
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => return Ok(true),
            input = ws.recv() => {
                if matches!(input.transpose()?, None | Some(Message::Close(_))) {
                    return Ok(false);
                }
            }
        }
    }
}

fn usb_log_json(log: &UsbLog) -> (Value, String) {
    let (prefix, cls) = match log.level {
        UsbLogLevel::Info => ("[*]", "log-warn"),
        UsbLogLevel::Success => ("[+]", "log-mod"),
        UsbLogLevel::Warn => ("[!]", "log-warn"),
        UsbLogLevel::Error => ("[-]", "log-err"),
    };
    let text = format!("{prefix} {}", log.message);
    (
        json!({ "log": { "text": text, "cls": cls, "frequent": false } }),
        text,
    )
}

fn is_frequent_log(service: u32) -> bool {
    matches!(
        service,
        MEDIA_PROGRESS_BAR
            | VIDEO_HEARTBEAT
            | TOUCH_ACTION
            | TOUCH_ACTION_BEGIN
            | TOUCH_ACTION_DOWN
            | TOUCH_ACTION_MOVE
            | TOUCH_ACTION_UP
            | TOUCH_POINTER_DOWN
            | TOUCH_POINTER_UP
            | TOUCH_OTHER_POINTER_UP
            | TOUCH_MULTI
    )
}

fn trace_log_json(entry: &TraceEntry) -> Option<(Value, String)> {
    if matches!(
        entry.service_type,
        VIDEO_DATA | VIDEO_HEARTBEAT | MEDIA_DATA | NAVI_TTS_DATA | VR_DATA | VR_MIC_DATA
    ) {
        return None;
    }

    let svc = timeline::service_label(entry.service_type);
    let id = entry.service_type;
    let arrow = match entry.direction {
        TraceDirection::Tx => "-> 发送:",
        TraceDirection::Rx => "<- 收到:",
    };
    let mut cls = match entry.direction {
        TraceDirection::Tx => "log-tx",
        TraceDirection::Rx => "log-rx",
    };
    let frequent = is_frequent_log(entry.service_type);

    let text = match entry.service_type {
        HU_PROTOCOL_VERSION => {
            let (maj, min) = proto::decode_protocol_version(&entry.body);
            format!("{arrow} {svc} v{maj}.{min} (ID: {id})")
        }
        MATCH_STATUS => {
            let status = proto::decode_protocol_version_match_status(&entry.body)
                .map_or("-".into(), |v| v.to_string());
            format!("{arrow} {svc} status={status} (ID: {id})")
        }
        HU_VIDEO_ENCODER_INIT | VIDEO_ENCODER_INIT_DONE => {
            let v = proto::decode_video_encoder_info(&entry.body);
            format!(
                "{arrow} {svc} ({}x{} @ {}fps) (ID: {id})",
                v.width, v.height, v.frame_rate
            )
        }
        HU_DATA_SUBSCRIBE | HU_DATA_SUBSCRIBE_START | HU_DATA_SUBSCRIBE_STOP => {
            let mods = proto::decode_data_subscribe(&entry.body);
            if mods.is_empty() {
                format!("{arrow} {svc} (ID: {id})")
            } else {
                format!("{arrow} {svc} modules={mods:?} (ID: {id})")
            }
        }
        DATA_SUBSCRIBE_DONE => {
            let items: Vec<String> = proto::decode_data_subscribe_support(&entry.body)
                .into_iter()
                .map(|(m, sup)| format!("模块{m}={}", sup.map_or("-".into(), |v| v.to_string())))
                .collect();
            if items.is_empty() {
                format!("{arrow} {svc} (ID: {id})")
            } else {
                format!("{arrow} {svc} [{}] (ID: {id})", items.join(", "))
            }
        }
        HU_AUTHEN_RESULT | MD_AUTHEN_RESULT => {
            let ok = proto::decode_authen_result(&entry.body).map_or("-".into(), |v| v.to_string());
            format!("{arrow} {svc} ok={ok} (ID: {id})")
        }
        MODULE_STATUS | VR_MODULE_STATUS => {
            let decoded = proto::decode_module_statuses(&entry.body);
            if decoded.is_empty() {
                format!("{arrow} {svc} (ID: {id})")
            } else {
                cls = "log-mod";
                let parts: Vec<String> = decoded
                    .into_iter()
                    .map(|(m, s)| {
                        format!(
                            "{}({})={}",
                            timeline::module_label(m),
                            m,
                            module_state(m, s)
                        )
                    })
                    .collect();
                format!("<- [模块状态] {} (ID: {id})", parts.join(" | "))
            }
        }
        NEXT_TURN => {
            if let Some(u) = NextTurn::decode_update(&entry.body) {
                cls = "log-mod";
                format!(
                    "<- [HUD] action={} turn={} road={} remain={}m (ID: {id})",
                    u.action,
                    u.next_turn.map_or("-".into(), |v| v.to_string()),
                    u.road_name.as_deref().unwrap_or(""),
                    u.remaining_distance.map_or("-".into(), |v| v.to_string()),
                )
            } else {
                format!("{arrow} {svc} (ID: {id})")
            }
        }
        ASSISTANT_GUIDE => {
            if let Some(a) = proto::decode_navi_assistant_info(&entry.body) {
                cls = "log-mod";
                format!(
                    "<- [巡航电子狗] action={} type={} remain={}m speed={}km/h (ID: {id})",
                    a.action, a.assistant_type, a.remain_distance, a.camera_speed
                )
            } else {
                format!("{arrow} {svc} (ID: {id})")
            }
        }
        MEDIA_PROGRESS_BAR => {
            if let Some(p) = proto::decode_media_progress_bar(&entry.body) {
                format!("<- 收到: {svc} {}s (ID: {id})", p.progress_ms / 1000)
            } else {
                format!("{arrow} {svc} (ID: {id})")
            }
        }
        _ => format!("{arrow} {svc} (ID: {id})"),
    };

    Some((
        json!({ "log": { "text": text, "cls": cls, "frequent": frequent } }),
        text,
    ))
}

async fn bridge(
    ws: &mut WebSocket,
    connection: impl Transport,
    config: Config,
    ui_log_rx: &mut mpsc::UnboundedReceiver<Value>,
) -> Result<()> {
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
            Some(log_msg) = ui_log_rx.recv() => {
                timeout(Duration::from_secs(2), ws.send(Message::Text(log_msg.to_string().into())))
                    .await
                    .context("browser stalled")??;
            }
            input=ws.recv()=>match input.transpose()? {
                None|Some(Message::Close(_))=>break,
                Some(Message::Text(text))=>{
                    let command = parse_ws_command(&text, size)?;
                    tx.try_send(command).context("queue command")?;
                }
                Some(Message::Binary(bin)) if bin.first() == Some(&5) && bin.len() > 1 => {
                    tx.try_send(Command::Raw {
                        service_type: VR_MIC_DATA,
                        body: bin[1..].to_vec(),
                    })
                    .context("queue mic audio")?;
                }
                Some(Message::Binary(_))=>bail!("expected JSON command or mic frame"),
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
                    Event::Control(msg) => Message::Text(control_event_json(&msg).to_string().into()),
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
            let values = proto::decode_audio_init(&msg.body).unwrap_or((0, 0, 0));
            let (rate, channels, bits) = values;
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
    Key {
        code: i32,
    },
    Control {
        action: String,
    },
    Tbt {
        action: String,
    },
    Vehicle {
        speed: Option<i32>,
        gear: Option<i32>,
        lat: Option<f64>,
        lon: Option<f64>,
    },
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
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
            WsControl::Tbt { action } => {
                let service_type = match action.as_str() {
                    "query" => HU_DATA_SUBSCRIBE,
                    "start" => HU_DATA_SUBSCRIBE_START,
                    "stop" => HU_DATA_SUBSCRIBE_STOP,
                    _ => bail!("unknown tbt action: {action}"),
                };
                Ok(Command::Raw {
                    service_type,
                    body: proto::data_subscribe(&[0]),
                })
            }
            WsControl::Vehicle {
                speed,
                gear,
                lat,
                lon,
            } => {
                if let Some(kmh) = speed {
                    ensure!((0..=350).contains(&kmh), "speed out of range: {kmh}");
                    return Ok(Command::Vehicle(VehicleData::Speed(Speed {
                        speed: kmh,
                        timestamp_ms: Some(unix_ms()),
                    })));
                }
                if let Some(g) = gear {
                    return Ok(Command::Gear(g));
                }
                if let (Some(lat), Some(lon)) = (lat, lon) {
                    ensure!(
                        (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon),
                        "invalid GPS coordinates"
                    );
                    return Ok(Command::Vehicle(VehicleData::Gps(Gps {
                        antenna_state: 1,
                        signal_quality: 100,
                        latitude: (lat * 1_000_000.0).round() as i32,
                        longitude: (lon * 1_000_000.0).round() as i32,
                        height: 100,
                        speed: 0,
                        heading: 0,
                        year: 2026,
                        month: 12,
                        day: 18,
                        hour: 8,
                        minute: 0,
                        second: 0,
                        fix: 1,
                        hdop: 10,
                        pdop: 10,
                        vdop: 10,
                        sats_used: 12,
                        sats_visible: 14,
                        hor_pos_error: 5,
                        vert_pos_error: 5,
                        north_speed: 0,
                        east_speed: 0,
                        vert_speed: 0,
                        timestamp_ms: Some(unix_ms()),
                    })));
                }
                bail!("empty vehicle telemetry command");
            }
        };
    }
    let event = touch(text, size.context("waiting for video format")?)?;
    Ok(Command::Input(event))
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
        let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
        out.push(TABLE[b0 >> 2] as char);
        out.push(TABLE[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[b2 & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

fn control_event_json(msg: &openlife_proto::Message) -> Value {
    let service_id = format!("{:#010x}", msg.service_type);
    let service = timeline::service_label(msg.service_type);
    let frequent = is_frequent_log(msg.service_type);

    let mut summary = service.clone();
    let mut hud = None;
    let mut assist = None;
    let mut media = None;
    let mut progress = None;
    let mut modules = None;

    match msg.service_type {
        NEXT_TURN => {
            if let Some(u) = NextTurn::decode_update(&msg.body) {
                summary = format!(
                    "HUD action={} turn={} road={} remain={}m",
                    u.action,
                    u.next_turn.map_or("-".into(), |v| v.to_string()),
                    u.road_name.as_deref().unwrap_or(""),
                    u.remaining_distance.map_or("-".into(), |v| v.to_string()),
                );
                hud = Some(json!({
                    "action": u.action,
                    "nextTurn": u.next_turn,
                    "roadName": u.road_name,
                    "totalDistance": u.total_distance,
                    "remainingDistance": u.remaining_distance,
                    "timeSeconds": u.time_seconds,
                    "iconBase64": u.icon.as_deref().filter(|b| !b.is_empty()).map(encode_base64),
                }));
            }
        }
        ASSISTANT_GUIDE => {
            if let Some(a) = proto::decode_navi_assistant_info(&msg.body) {
                summary = format!(
                    "电子狗 action={} type={} remain={}m speed={}km/h",
                    a.action, a.assistant_type, a.remain_distance, a.camera_speed
                );
                assist = Some(json!({
                    "action": a.action,
                    "assistantType": a.assistant_type,
                    "trafficSignType": a.traffic_sign_type,
                    "totalDistance": a.total_distance,
                    "remainDistance": a.remain_distance,
                    "cameraSpeed": a.camera_speed,
                }));
            }
        }
        MEDIA_INFO => {
            if let Some(list) = proto::decode_media_info(&msg.body) {
                if let Some(first) = list.into_iter().next() {
                    summary = format!(
                        "媒体: {} - {}",
                        first.song.as_deref().unwrap_or(""),
                        first.artist.as_deref().unwrap_or("")
                    );
                    media = Some(json!({
                        "source": first.source,
                        "song": first.song,
                        "artist": first.artist,
                        "album": first.album,
                        "duration": first.duration,
                        "albumArtBase64": first.album_art.as_deref().filter(|b| !b.is_empty()).map(encode_base64),
                    }));
                }
            }
        }
        MEDIA_PROGRESS_BAR => {
            if let Some(p) = proto::decode_media_progress_bar(&msg.body) {
                summary = format!("播放进度 {}s", p.progress_ms / 1000);
                progress = Some(json!({
                    "progressMs": p.progress_ms,
                    "lyric": p.lyric,
                }));
            }
        }
        MODULE_STATUS | VR_MODULE_STATUS => {
            let decoded = proto::decode_module_statuses(&msg.body);
            let entries: Vec<Value> = decoded
                .iter()
                .map(|&(module, state)| {
                    json!({
                        "module": module,
                        "moduleName": timeline::module_label(module),
                        "state": state,
                        "stateName": module_state(module, state),
                    })
                })
                .collect();
            let text_parts: Vec<String> = decoded
                .into_iter()
                .map(|(m, s)| format!("{}={}", timeline::module_label(m), module_state(m, s)))
                .collect();
            if !text_parts.is_empty() {
                summary = format!("模块状态: {}", text_parts.join(", "));
            }
            modules = Some(entries);
        }
        DATA_SUBSCRIBE_DONE => {
            let items: Vec<String> = proto::decode_data_subscribe_support(&msg.body)
                .into_iter()
                .map(|(m, sup)| format!("module({m})={sup:?}"))
                .collect();
            if !items.is_empty() {
                summary = format!("订阅能力: {}", items.join(", "));
            }
        }
        _ => {}
    }

    json!({
        "control": {
            "serviceId": service_id,
            "service": service,
            "frequent": frequent,
            "summary": summary,
            "hud": hud,
            "assist": assist,
            "media": media,
            "progress": progress,
            "modules": modules,
        }
    })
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
