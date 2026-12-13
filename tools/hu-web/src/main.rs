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
use openlife_hu::{Command, Config, Event};
use openlife_proto::{
    service::*, transport::Transport, Field, Fields, InputEvent, PackedTouch, Point, PointAction,
    Pointer, TouchAction,
};
use serde::Deserialize;
use serde_json::json;
use std::{net::IpAddr, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, Mutex},
    time::timeout,
};

enum Target {
    Usb(Option<String>),
    Tcp(IpAddr),
}
#[derive(Deserialize)]
struct Version {
    version: String,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let target = match args.as_slice() {
        [flag] if flag == "--usb" => Target::Usb(None),
        [flag, serial] if flag == "--usb" && !serial.is_empty() => {
            Target::Usb(Some(serial.clone()))
        }
        [flag, ip] if flag == "--host" => Target::Tcp(ip.parse()?),
        _ => bail!("usage: openlife-hu-web --usb [SERIAL] | --host IP"),
    };
    let default = match target {
        Target::Usb(_) => "2.0",
        Target::Tcp(_) => "4.2",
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
    let version = match query.version.as_str() {
        "2.0" => (2, 0),
        "3.0" => (3, 0),
        "4.2" => (4, 2),
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    ws.max_message_size(4096)
        .on_upgrade(move |mut socket| async move {
            let result = connect(&mut socket, &target, version).await;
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

async fn connect(ws: &mut WebSocket, target: &Mutex<Target>, version: (i32, i32)) -> Result<()> {
    let target = timeout(Duration::from_secs(2), target.lock())
        .await
        .context("设备被其他页面占用")?;
    let config = Config {
        version,
        resume_usb: matches!(*target, Target::Usb(_)),
        features: &[("MULTI_TOUCH", 1), ("CONTENT_ENCRYPTION", 0)],
        ..Config::default()
    };
    eprintln!("Connecting {}.{}", version.0, version.1);
    match &*target {
        Target::Usb(serial) => {
            bridge(
                ws,
                openlife_hu::usb::connect(serial.as_deref()).await?,
                config,
            )
            .await
        }
        Target::Tcp(ip) => {
            bridge(
                ws,
                openlife_tcp::connect(openlife_tcp::default_addresses(*ip), Duration::from_secs(5))
                    .await?,
                config,
            )
            .await
        }
    }
}

async fn bridge(ws: &mut WebSocket, connection: impl Transport, config: Config<'_>) -> Result<()> {
    let (tx, rx) = mpsc::channel(64);
    let (events, mut incoming) = mpsc::channel(32);
    let (failed, mut errors) = tokio::sync::oneshot::channel();
    let mut failed = Some(failed);
    let hu = openlife_hu::run(connection, config, rx, move |e| {
        if let Err(err) = events.try_send(e) {
            if let Some(notify) = failed.take() {
                notify.send(err.to_string()).expect("bridge alive");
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
                    let event=touch(&text,size.context("waiting for video format")?)?;
                    tx.try_send(Command::Input(event)).context("queue touch")?;
                }
                Some(Message::Binary(_))=>bail!("expected touch JSON"),
                _=>(),
            },
            Some(event)=incoming.recv()=>{
                let msg=match event {
                    Event::Ready{video,..}=>{
                        eprintln!("Ready {video:?}");
                        size=Some((video.width,video.height));
                        Message::Text(json!({"ready":[video.width,video.height,video.frame_rate]}).to_string().into())
                    }
                    Event::Video{mut data,..}=>{data.insert(0,2);Message::Binary(data.into())}
                    Event::Audio(msg)=>match pcm(&mut audio,msg)?{Some(data)=>Message::Binary(data.into()),None=>continue},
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
    let format = &mut formats[usize::from(lane - 3)];
    let mut packet = vec![lane];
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
