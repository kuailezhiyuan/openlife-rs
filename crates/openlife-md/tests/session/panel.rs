use super::*;
use crate::{TouchContact, TouchPhase, TouchPhase::*};
use futures_util::future::BoxFuture;
use std::io;

#[derive(Default)]
struct Panel {
    inputs: Mutex<Vec<PanelInput>>,
    presses: Mutex<Vec<Command>>,
}

impl Input for Panel {
    fn press(&self, command: Command) -> BoxFuture<'_, io::Result<()>> {
        self.presses.lock().unwrap().push(command);
        Box::pin(async { Ok(()) })
    }

    fn panel_input(&self, input: PanelInput) -> BoxFuture<'_, io::Result<()>> {
        self.inputs.lock().unwrap().push(input);
        Box::pin(async { Ok(()) })
    }
}

struct Filter;
impl SessionBehavior for Filter {
    fn accept_input(&mut self, _: std::time::Instant, event: &InputEvent) -> bool {
        !matches!(event, InputEvent::Key(KEY_HOME))
    }

    fn module_command(&self, control: proto::ModuleControl) -> Option<Command> {
        (control.module == proto::VR_MODULE).then_some(Command::Siri)
    }

    fn accept_module_command(&mut self, _: std::time::Instant, command: Command) -> bool {
        command != Command::Pause
    }

    fn on_event(&mut self, _: std::time::Instant, event: SessionEvent) -> Vec<SessionAction> {
        if matches!(event, SessionEvent::VideoKeyframeDemand(_)) {
            vec![SessionAction::RequestKeyframe]
        } else {
            Vec::new()
        }
    }
}

async fn replay(input: Arc<dyn Input>, drive: impl AsyncFnOnce(&mut Car)) -> Vec<Event> {
    let watched = Watched {
        behavior: Some(Box::new(|| Box::new(Filter))),
        ..Default::default()
    };
    let mut ports = ports(
        Arc::new(Outlet::new()),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    ports.input = input;
    let (device, pipe) = tokio::io::duplex(65536);
    let peer = async move {
        let mut car = Car { pipe };
        car.handshake_on("20062104", asked(), preset()).await;
        drive(&mut car).await;
        car.ask(&[0]).await;
    };
    let settings = Machine::default();
    let (result, ()) = tokio::join!(run(device, &settings, None, &ports), peer);
    result.unwrap();
    drop(ports);
    let mut events = watched.events.into_inner().unwrap();
    assert!(matches!(events.pop(), Some(Event::Subscription { .. })));
    events
}

impl Car {
    async fn input(&mut self, input: InputEvent) {
        self.send(input.service_type(), &input.encode()).await;
    }
}

#[tokio::test(start_paused = true)]
async fn filtered_keys_and_controls_stay_raw_and_keyframes_only_use_press() {
    let panel = Arc::new(Panel::default());
    let keys = [KEY_HOME, KEY_BACK, KEY_VR_START, KEY_VR_STOP];
    let controls = [
        control(proto::MUSIC_MODULE, proto::MUSIC_RUNNING),
        control(proto::MUSIC_MODULE, proto::MUSIC_IDLE),
        control(proto::VR_MODULE, 1),
    ];
    let raw = replay(panel.clone(), async |car| {
        car.start_the_encoder().await;
        for key in keys {
            car.input(InputEvent::Key(key)).await;
        }
        for control in controls {
            car.send(HU_MODULE_CONTROL, &control.encode()).await;
        }
    })
    .await;
    assert_eq!(
        raw,
        keys.map(|key| Event::Input(InputEvent::Key(key)))
            .into_iter()
            .chain(controls.map(Event::ModuleControl))
            .collect::<Vec<_>>()
    );
    assert_eq!(*panel.presses.lock().unwrap(), [Command::KeyFrame]);
    assert_eq!(
        *panel.inputs.lock().unwrap(),
        [
            PanelInput::Command(Command::Back),
            PanelInput::VoiceKey(true),
            PanelInput::VoiceKey(false),
            PanelInput::Command(Command::Play),
            PanelInput::Command(Command::Siri)
        ]
    );
}

fn contacts(panel: &Panel) -> Vec<Vec<(u8, TouchPhase, u16, u16)>> {
    panel
        .inputs
        .lock()
        .unwrap()
        .iter()
        .map(|input| {
            let PanelInput::Touch(touch) = input else {
                panic!("unexpected {input:?}")
            };
            touch
                .contacts()
                .iter()
                .map(|c| (c.id, c.phase, c.x, c.y))
                .collect()
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn two_fingers_keep_ids_explicit_zero_and_omitted_coordinates_across_formats() {
    let panel = Arc::new(Panel::default());
    let raw = replay(panel.clone(), async |car| {
        car.send(TOUCH_ACTION_BEGIN, &[8, 12, 16, 34]).await;
        car.send(TOUCH_POINTER_DOWN, &[8, 12, 16, 34, 24, 0, 32, 0])
            .await;
        car.send(TOUCH_ACTION, &[8, 2, 16, 12, 24, 34, 32, 80, 40, 90])
            .await;
        car.send(TOUCH_POINTER_UP, &[8, 12, 16, 34]).await;
        car.send(TOUCH_ACTION_MOVE, &[8, 81, 16, 91]).await;
        car.send(TOUCH_ACTION_UP, &[8, 82, 16, 92]).await;
        car.send(TOUCH_SINGLE_CLICK, &[8, 82, 16, 92]).await;
    })
    .await;
    assert_eq!(raw.len(), 7);
    assert_eq!(
        contacts(&panel),
        [
            vec![(0, Down, 12, 34)],
            vec![(0, Move, 12, 34), (1, Down, 0, 0)],
            vec![(0, Move, 12, 34), (1, Move, 80, 90)],
            vec![(0, Up, 12, 34), (1, Move, 80, 90)],
            vec![(1, Move, 81, 91)],
            vec![(1, Up, 82, 92)],
        ]
    );
    assert!(panel.presses.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn pause_and_reset_cancel_once_and_consume_the_physical_tail() {
    let panel = Arc::new(Panel::default());
    let a = Pointer {
        id: 31,
        x: 2048,
        y: 900,
    };
    let b = Pointer {
        id: 7,
        x: 30,
        y: 40,
    };
    let packed = |action, points| InputEvent::Packed(PackedTouch::new(action, points).unwrap());
    let raw = replay(panel.clone(), async |car| {
        car.input(packed(2, vec![a])).await;
        car.input(packed(0, vec![a])).await;
        car.input(packed(0x105, vec![a, b])).await;
        car.input(packed(2, vec![b])).await;
        car.send(HU_VIDEO_ENCODER_PAUSE, &[]).await;
        car.send(HU_VIDEO_ENCODER_PAUSE, &[]).await;
        car.input(packed(2, vec![a, b])).await;
        car.input(packed(0x106, vec![a, b])).await;
        car.input(packed(1, vec![a])).await;
        car.start_the_encoder().await;
        car.input(packed(0, vec![b])).await;
        car.send(HU_VIDEO_ENCODER_RESET, &[]).await;
        car.input(packed(2, vec![b])).await;
        car.input(packed(0, vec![b])).await;
        car.input(packed(1, vec![b])).await;
    })
    .await;
    assert_eq!(raw.len(), 11);
    assert_eq!(
        contacts(&panel),
        [
            vec![(31, Down, 1919, 719)],
            vec![(31, Move, 1919, 719), (7, Down, 30, 40)],
            vec![(31, Cancel, 1919, 719), (7, Cancel, 30, 40)],
            vec![(7, Down, 30, 40)],
            vec![(7, Cancel, 30, 40)],
            vec![(7, Down, 30, 40)],
            vec![(7, Up, 30, 40)],
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn press_only_host_keeps_the_last_tap_position_and_gets_one_siri_press() {
    #[derive(Default)]
    struct Legacy(Mutex<Vec<Command>>);
    impl Input for Legacy {
        fn press(&self, command: Command) -> BoxFuture<'_, io::Result<()>> {
            self.0.lock().unwrap().push(command);
            Box::pin(async { Ok(()) })
        }
    }
    let legacy = Arc::new(Legacy::default());
    replay(legacy.clone(), async |car| {
        car.send(TOUCH_ACTION, &[8, 0, 16, 12, 24, 34]).await;
        car.send(TOUCH_ACTION, &[8, 1, 16, 0, 24, 0]).await;
        car.input(InputEvent::Key(KEY_VR_START)).await;
        car.input(InputEvent::Key(KEY_VR_STOP)).await;
        car.send(
            HU_MODULE_CONTROL,
            &control(proto::MUSIC_MODULE, proto::MUSIC_RUNNING).encode(),
        )
        .await;
    })
    .await;
    let tap = |down| Command::Touch([TouchContact { down, x: 12, y: 34 }, TouchContact::default()]);
    assert_eq!(
        *legacy.0.lock().unwrap(),
        [tap(true), tap(false), Command::Siri, Command::Play]
    );
}
