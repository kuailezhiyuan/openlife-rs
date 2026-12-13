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
        self.start_confirmed(chunk).await?.await
    }

    async fn start_confirmed(&mut self, chunk: frame::Chunk) -> io::Result<WriteCompletion> {
        let (gate, done) = oneshot::channel();
        self.send(chunk).await?;
        self.1.try_send(gate).unwrap();
        Ok(Box::pin(async move { done.await.unwrap() }))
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
        outlet.return_voice(outlet.take_voice().unwrap());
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
