use super::*;
use openlife_proto::frame::{Chunk, CMD, VEHICLE};
use openlife_tcp::{addresses, connect, Listeners};
use std::io;
use std::net::Ipv4Addr;
use tokio::sync::{mpsc, oneshot};

// The pipe observes admission order. Each confirmed frame has a separate
// gate representing its last byte reaching the local socket.
pub(super) type Gate = oneshot::Sender<io::Result<()>>;

pub(super) struct Gated<T>(pub(super) T, pub(super) mpsc::Sender<Gate>);

impl Transport for Gated<DuplexStream> {
    type Rx = Multiplexed<tokio::io::ReadHalf<DuplexStream>>;
    type Tx = Gated<Multiplexed<tokio::io::WriteHalf<DuplexStream>>>;

    fn split(self) -> (Self::Rx, Self::Tx) {
        let (rx, tx) = Multiplexed(self.0).split();
        (rx, Gated(tx, self.1))
    }
}

impl<T: Sender> Sender for Gated<T> {
    async fn send(&mut self, chunk: frame::Chunk) -> io::Result<()> {
        self.0.send(chunk).await
    }

    async fn send_confirmed(&mut self, chunk: frame::Chunk) -> io::Result<()> {
        self.start_confirmed(chunk).await?.wait().await
    }

    async fn start_confirmed(&mut self, chunk: frame::Chunk) -> io::Result<WriteStart> {
        let (gate, done) = oneshot::channel();
        self.send(chunk).await?;
        self.1.try_send(gate).unwrap();
        Ok(WriteStart::Pending(Box::pin(async move {
            done.await
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "gate dropped"))?
        })))
    }
}

pub(super) async fn gated_info(car: &mut Car, gates: &mut mpsc::Receiver<Gate>) -> Gate {
    car.greet(1).await;
    gates.recv().await.unwrap()
}

pub(super) async fn confirm_info(car: &mut Car, gate: Gate) {
    gate.send(Ok(())).unwrap();
    car.expect(MODULE_STATUS).await;
}

const LIMIT: Duration = Duration::from_secs(3);

async fn send(tx: &mut impl Sender, channel: u32, service: u32, data: &[u8]) {
    tx.send(Chunk {
        channel,
        body: frame::encode(channel, service, 0, data),
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn tcp_handshake_vehicle_speed_and_disconnect() {
    tokio::time::timeout(LIMIT, async {
        let listener = Listeners::bind(addresses(Ipv4Addr::LOCALHOST.into(), [0; 7]))
            .await
            .unwrap();
        let addrs = listener.local_addresses().unwrap();
        let (device, peer) =
            tokio::try_join!(listener.accept(LIMIT), connect(addrs, LIMIT)).unwrap();
        let watched = Watched::default();
        let report = Arc::new(Report::new());
        let ports = ports(
            Arc::new(Outlet::new()),
            &watched,
            home(),
            report.clone(),
            no_location(),
        );
        let cfg = Machine::default();
        let hu = async {
            let (mut rx, mut tx) = peer.split();
            send(&mut tx, CMD, HU_PROTOCOL_VERSION, &[8, 3, 16, 0]).await;
            send(&mut tx, CMD, HU_STATISTIC_INFO, &statistics("20062100")).await;
            send(&mut tx, CMD, HU_INFO, &[]).await;
            for expected in [
                MATCH_STATUS,
                FOREGROUND,
                SCREEN_ON,
                MD_INFO,
                MD_AUTHEN_RESULT,
                FEATURE_CONFIG_REQUEST,
                CAR_DATA_SUBSCRIBE,
                MODULE_STATUS,
            ] {
                let answer = rx.recv().await.unwrap().unwrap();
                assert_eq!(answer.channel, CMD);
                assert_eq!(
                    frame::decode(CMD, &answer.body).unwrap().service_type,
                    expected
                );
            }
            send(&mut tx, VEHICLE, HU_CAR_VELOCITY, &speed(37)).await;
            while report.json(serde_json::Value::Null)["speed"] != 37 {
                tokio::task::yield_now().await;
            }
        };
        let (result, ()) = tokio::join!(run_transport(device, &cfg, None, &ports), hu);
        result.unwrap();
        assert_eq!(*watched.sessions.lock().unwrap(), [true, false]);
        assert!(report.json(serde_json::Value::Null)["speed"].is_null());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cancelling_an_open_session_returns_its_media_and_video_receivers() {
    let watched = Watched::default();
    let outlet = Arc::new(Outlet::new());
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let cfg = Machine::default();
    for _ in 0..2 {
        let (device, pipe) = tokio::io::duplex(64 * 1024);
        let mut car = Car { pipe };
        let running = run(device, &cfg, None, &ports);
        tokio::select! {
            result = running => panic!("premature disconnect: {result:?}"),
            _ = car.introduce("20062100") => {}
        }
        assert!(!ports.report.session_up());
        assert!(outlet.take_video().is_some());
        outlet.return_video();
        outlet.return_media(outlet.take_media().unwrap());
        outlet.return_navi(outlet.take_navi().unwrap());
        outlet.return_playing(outlet.take_playing().unwrap());
    }
    assert_eq!(
        *watched.sessions.lock().unwrap(),
        [true, false, true, false]
    );
}

#[tokio::test]
async fn incomplete_probe_ends_the_stream_instead_of_corrupting_the_next_message() {
    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let (device, mut peer) = tokio::io::duplex(frame::OUTER_HEAD);
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        run(device, &Machine::default(), None, &ports),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(error.is::<tokio::time::error::Elapsed>());
    assert_eq!(
        frame::read_chunk(&mut peer).await.unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
}

#[cfg(all(target_os = "linux", feature = "functionfs"))]
#[tokio::test]
async fn cancelled_accessory_can_be_reopened_without_yielding() {
    use std::os::{fd::OwnedFd, unix::net::UnixStream};
    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let machine = Machine::default();
    for _ in 0..2 {
        let (local, _peer) = UnixStream::pair().unwrap();
        let accessory = openlife_usb::Accessory::from_file(OwnedFd::from(local).into()).unwrap();
        let mut session = Box::pin(run_transport(accessory, &machine, None, &ports));
        assert!(futures_util::poll!(&mut session).is_pending());
        drop(session);
    }
}

#[tokio::test]
async fn tcp_call_freezes_the_profile_until_the_next_start_and_allows_muting() {
    use crate::{CallCommand as C, CallMode, HostCommand::Call};

    struct Routing {
        mode: CallMode,
        last: Option<CallMode>,
    }
    impl SessionBehavior for Routing {
        fn audio_profile(&self) -> crate::AudioProfile {
            crate::AudioProfile {
                call: self.mode,
                ..Default::default()
            }
        }
        fn call_changed(&mut self, mode: Option<CallMode>) {
            if mode.is_none() && self.last == Some(CallMode::Muted) {
                self.mode = CallMode::DownlinkOnly;
            }
            self.last = mode;
        }
        fn on_event(&mut self, _: std::time::Instant, event: SessionEvent) -> Vec<SessionAction> {
            match event {
                SessionEvent::ChannelId(Some(_)) => self.mode = CallMode::TtsMic,
                SessionEvent::TtsStarting => return vec![SessionAction::EmitTtsInit],
                _ => {}
            }
            Vec::new()
        }
    }
    // Different TCP sockets can arrive in either order. Check ordering within
    // each socket here. Gated tests cover cross-socket local write completion.
    async fn receive(rx: &mut impl Receiver, services: &[u32]) {
        let mut pending = services.to_vec();
        while !pending.is_empty() {
            let chunk = rx.recv().await.unwrap().unwrap();
            let frame = frame::decode(chunk.channel, &chunk.body).unwrap();
            let index = pending
                .iter()
                .position(|id| id >> 16 == chunk.channel)
                .unwrap();
            assert_eq!(frame.service_type, pending.remove(index));
        }
    }
    tokio::time::timeout(LIMIT, async {
        let listener = Listeners::bind(addresses(Ipv4Addr::LOCALHOST.into(), [0; 7]))
            .await
            .unwrap();
        let addrs = listener.local_addresses().unwrap();
        let (device, peer) =
            tokio::try_join!(listener.accept(LIMIT), connect(addrs, LIMIT)).unwrap();
        let watched = Watched {
            behavior: Some(Box::new(|| {
                Box::new(Routing {
                    mode: CallMode::MediaMic,
                    last: None,
                })
            })),
            ..Default::default()
        };
        let mic = Mic::new();
        let mut ports = ports(
            quiet(),
            &watched,
            home(),
            Arc::new(Report::new()),
            no_location(),
        );
        ports.voice = mic.clone();
        let machine = Machine::default();
        let hu = async {
            let (mut rx, mut tx) = peer.split();
            send(&mut tx, CMD, HU_PROTOCOL_VERSION, &[8, 3, 16, 0]).await;
            receive(&mut rx, &[MATCH_STATUS, FOREGROUND, SCREEN_ON, MD_INFO]).await;
            let session = watched.handle();
            let automatic = || {
                Call(C::Start {
                    muted: false,
                    microphone: true,
                })
            };
            session.send(automatic()).await.unwrap();
            receive(
                &mut rx,
                &[MODULE_STATUS, MODULE_STATUS, MEDIA_INIT, MIC_RECOG_START],
            )
            .await;
            send(&mut tx, CMD, HU_STATISTIC_INFO, &statistics("20062100")).await;
            receive(
                &mut rx,
                &[MD_AUTHEN_RESULT, FEATURE_CONFIG_REQUEST, CAR_DATA_SUBSCRIBE],
            )
            .await;
            session
                .send(Call(C::Pcm {
                    timestamp_ms: 20,
                    data: vec![1, 2, 3, 4],
                }))
                .await
                .unwrap();
            receive(&mut rx, &[MEDIA_DATA]).await;
            send(&mut tx, frame::VR, VR_MIC_DATA, &[9, 10]).await;
            assert_eq!(mic.next_block().await, [9, 10]);
            session.send(Call(C::End)).await.unwrap();
            receive(&mut rx, &[MIC_RECORD_END, MEDIA_STOP, MODULE_STATUS]).await;
            for command in [
                Call(C::Start {
                    muted: true,
                    microphone: true,
                }),
                Call(C::End),
                automatic(),
                Call(C::End),
            ] {
                session.send(command).await.unwrap();
            }
            receive(&mut rx, &[NAVI_TTS_INIT, NAVI_TTS_END]).await;
        };
        let (result, ()) = tokio::join!(run_transport(device, &machine, None, &ports), hu);
        result.unwrap();
    })
    .await
    .unwrap();
}
