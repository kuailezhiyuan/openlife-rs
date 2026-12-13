use super::*;
use tokio::sync::mpsc;
use tokio::time::Instant;

struct Presses(mpsc::UnboundedSender<Instant>);

impl Input for Presses {
    fn press(&self, command: Command) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        assert_eq!(command, Command::KeyFrame);
        self.0.send(Instant::now()).unwrap();
        Box::pin(async { Ok(()) })
    }
}

fn picture(bytes: usize, idr: bool) -> Vec<u8> {
    let mut body = vec![0x88; bytes];
    if idr {
        body[..15].copy_from_slice(&[0, 0, 0, 1, 0x67, 0, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65]);
    } else {
        body[..5].copy_from_slice(&[0, 0, 0, 1, 0x41]);
    }
    body
}

async fn start(hu: &mut DuplexStream, channel: &str) {
    send(hu, HU_PROTOCOL_VERSION, &[8, 2, 16, 0]).await;
    for service in [MATCH_STATUS, FOREGROUND, SCREEN_ON, MD_INFO] {
        expect(hu, service).await;
    }
    let mut stats = Vec::new();
    proto::put_str(&mut stats, 4, channel);
    send(hu, HU_STATISTIC_INFO, &stats).await;
    for service in [
        MD_AUTHEN_RESULT,
        FEATURE_CONFIG_REQUEST,
        CAR_DATA_SUBSCRIBE,
        MODULE_STATUS,
    ] {
        expect(hu, service).await;
    }
    send(hu, HU_VIDEO_ENCODER_INIT, &[]).await;
    expect(hu, VIDEO_ENCODER_INIT_DONE).await;
    expect(hu, FOREGROUND).await;
    send(hu, HU_VIDEO_ENCODER_START, &[]).await;
}

#[tokio::test(start_paused = true)]
async fn complete_access_units_obey_the_selected_limit_and_reconnect_starts_fresh() {
    let (tx, mut requests) = mpsc::unbounded_channel();
    let ports = Ports {
        delegate: &Host,
        input: Arc::new(Presses(tx)),
        location: Arc::new(Host),
        voice: Arc::new(Host),
        home: Default::default(),
        outlet: Default::default(),
        report: Default::default(),
    };
    let machine = Machine::default();
    let sink = ports.outlet.sink();
    sink.stream(true);
    for channel in ["20772104", "20062100"] {
        let (device, mut hu) = tokio::io::duplex(65536);
        let replay = async {
            start(&mut hu, channel).await;
            let started = requests.recv().await.unwrap();
            if channel == "20772104" {
                for idr in [false, true] {
                    for over in [580_001, 600 * 1024 + 1] {
                        let prefix = picture(580_000, idr);
                        sink.video(prefix.clone(), idr);
                        sink.video(picture(over, idr), idr);
                        sink.video(vec![1], false);
                        sink.video(vec![], false);
                        sink.video(vec![2], false);
                        sink.video(picture(580_000, true), true);
                        sink.video(vec![3], false);
                        assert!(expect(&mut hu, VIDEO_DATA).await == prefix);
                        assert!(expect(&mut hu, VIDEO_DATA).await.is_empty());
                        assert!(expect(&mut hu, VIDEO_DATA).await == picture(580_000, true));
                        assert_eq!(expect(&mut hu, VIDEO_DATA).await, [3]);
                    }
                }
                // An ordinary refresh keeps delta frames flowing. A subsequent
                // oversize picture changes the same retry into required recovery.
                expect(&mut hu, VIDEO_HEARTBEAT).await;
                expect(&mut hu, VIDEO_HEARTBEAT).await;
                assert_eq!(
                    requests.recv().await.unwrap() - started,
                    Duration::from_secs(2)
                );
                sink.video(vec![4], false);
                assert_eq!(expect(&mut hu, VIDEO_DATA).await, [4]);
                sink.video(picture(580_001, false), false);
                sink.video(vec![5], false);
                expect(&mut hu, VIDEO_HEARTBEAT).await;
                assert_eq!(
                    requests.recv().await.unwrap() - started,
                    Duration::from_millis(3500)
                );
            } else {
                for idr in [false, true] {
                    let body = picture(580_001, idr);
                    sink.video(body.clone(), idr);
                    assert!(expect(&mut hu, VIDEO_DATA).await == body);
                }
                for _ in 0..3 {
                    expect(&mut hu, VIDEO_HEARTBEAT).await;
                }
                assert!(requests.is_empty());
            }
            drop(hu);
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(6), async {
            tokio::join!(session::run(device, &machine, None, &ports), replay)
        })
        .await
        .expect("video replay timed out");
        result.unwrap();
    }
}
