use super::*;
use crate::SessionEvent::{Tick, TtsEnded, TtsStarting};
use std::time::Instant as Deadline;

struct DelayedPrompt {
    deadline: Option<Deadline>,
    events: Arc<Mutex<Vec<SessionEvent>>>,
}

impl SessionBehavior for DelayedPrompt {
    fn on_event(&mut self, now: Deadline, event: SessionEvent) -> Vec<SessionAction> {
        let actions = match event {
            TtsStarting => {
                assert!(self
                    .deadline
                    .replace(now + Duration::from_millis(100))
                    .is_none());
                vec![SessionAction::SetNaviModule(
                    crate::NavigationStatus::Running,
                )]
            }
            Tick { .. } => {
                assert!(now >= self.deadline.take().unwrap());
                vec![SessionAction::EmitTtsInit]
            }
            TtsEnded => vec![SessionAction::SetNaviModule(crate::NavigationStatus::Idle)],
            _ => return Vec::new(),
        };
        self.events.lock().unwrap().push(event);
        actions
    }

    fn next_deadline(&self) -> Option<Deadline> {
        self.deadline
    }
}

#[tokio::test(start_paused = true)]
async fn delayed_init_holds_the_first_pcm_and_explicit_end_or_silence_closes_once() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let watched = Watched {
        behavior: Some(Box::new(move || {
            Box::new(DelayedPrompt {
                deadline: None,
                events: observed.clone(),
            })
        })),
        ..Default::default()
    };
    let ports = ports(
        Arc::new(Outlet::new()),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let sink = ports.outlet.sink();
    let (device, pipe) = tokio::io::duplex(65536);
    let settings = Machine::default();
    let peer = async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        sink.navi(Navi::Format {
            rate: 24000,
            channels: 1,
        });
        for explicit in [true, false] {
            let start = Instant::now();
            for n in [1, 2] {
                sink.navi(Navi::Pcm {
                    timestamp_ms: n,
                    data: vec![n as u8, 0],
                });
            }
            if explicit {
                sink.navi(Navi::Ended);
            }
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(proto::NAVI_MODULE, proto::NAVI_RUNNING)
            );
            car.ask(&[0]).await;
            car.expect_silence(Duration::from_millis(99)).await;
            assert_eq!(
                car.expect(NAVI_TTS_INIT).await.body,
                proto::media_init(24000, 1)
            );
            assert_eq!(start.elapsed(), Duration::from_millis(100));
            for n in [1, 2] {
                let pcm = car.expect(NAVI_TTS_DATA).await;
                assert_eq!(pcm.timestamp_ms, Some(n));
                assert_eq!(pcm.body, [n as u8, 0]);
            }
            car.expect(NAVI_TTS_END).await;
            assert_eq!(
                start.elapsed(),
                Duration::from_millis(if explicit { 100 } else { 800 })
            );
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(proto::NAVI_MODULE, proto::NAVI_IDLE)
            );
            sink.navi(Navi::Ended);
            car.expect_silence(Duration::from_millis(10)).await;
        }
    };
    let (result, ()) = tokio::join!(run(device, &settings, None, &ports), peer);
    result.unwrap();
    assert_eq!(
        *events.lock().unwrap(),
        [
            TtsStarting,
            Tick {
                video_queue_empty: true
            },
            TtsEnded,
            TtsStarting,
            Tick {
                video_queue_empty: true
            },
            TtsEnded,
        ]
    );
}
