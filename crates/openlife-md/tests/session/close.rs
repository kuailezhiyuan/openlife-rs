use super::*;
use futures_util::FutureExt;

/// Probe synchronously inside the wake, before Session::drop can finish.
fn watch_feeds(
    outlet: Arc<Outlet>,
    closed: impl std::future::Future<Output = ()> + Send + 'static,
) -> impl FnOnce() {
    use std::task::{Context, Wake, Waker};

    struct OnClose {
        closed: Mutex<futures_util::future::BoxFuture<'static, ()>>,
        outlet: Arc<Outlet>,
        checked: std::sync::atomic::AtomicBool,
    }

    impl Wake for OnClose {
        fn wake(self: Arc<Self>) {
            let waker = Waker::from(self.clone());
            let mut closed = self.closed.lock().unwrap();
            if closed
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_ready()
            {
                let outlet = &self.outlet;
                let _video = outlet.take_video().expect("video returned before closed");
                outlet.return_media(outlet.take_media().unwrap());
                outlet.return_navi(outlet.take_navi().unwrap());
                outlet.return_voice(outlet.take_voice().unwrap());
                outlet.return_playing(outlet.take_playing().unwrap());
                outlet.return_video();
                self.checked
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    let check = Arc::new(OnClose {
        closed: Mutex::new(closed.boxed()),
        outlet,
        checked: Default::default(),
    });
    // Register the waiter before the session can end.
    check.clone().wake();
    assert!(!check.checked.load(std::sync::atomic::Ordering::Relaxed));
    move || assert!(check.checked.load(std::sync::atomic::Ordering::Relaxed))
}

#[tokio::test(start_paused = true)]
async fn closed_wakes_after_all_five_feeds_are_returned_on_eof_and_cancellation() {
    let watched = Watched::default();
    let outlet = Arc::new(Outlet::new());
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let settings = Machine::default();
    for greeted in [false, true] {
        for cancel in [false, true] {
            let (device, pipe) = tokio::io::duplex(65536);
            let mut session = Box::pin(run(device, &settings, None, &ports));
            assert!(futures_util::poll!(&mut session).is_pending());
            let handle = watched.handle();
            let clone = handle.clone();
            let assert_returned = watch_feeds(outlet.clone(), async move { clone.closed().await });
            let mut car = Car { pipe };
            if greeted {
                tokio::select! {
                    result = &mut session => panic!("premature disconnect: {result:?}"),
                    _ = car.introduce("20062100") => {}
                }
            }
            if cancel {
                drop(session);
            } else {
                drop(car);
                session.await.expect("clean EOF");
            }
            assert_returned();
            assert!(handle.closed().now_or_never().is_some());
        }
    }
    assert_eq!(
        *watched.sessions.lock().unwrap(),
        [true, false, true, false]
    );
}

#[tokio::test(start_paused = true)]
async fn cancelling_before_version_releases_blocked_senders_without_writing() {
    let watched = Watched::default();
    let ports = ports(
        Arc::new(Outlet::new()),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let settings = Machine::default();
    let (device, mut pipe) = tokio::io::duplex(65536);
    let mut session = Box::pin(run(device, &settings, None, &ports));
    assert!(futures_util::poll!(&mut session).is_pending());
    let handle = watched.handle();
    for _ in 0..8 {
        handle
            .try_send(HostCommand::Audio(crate::AudioCommand::MicStart))
            .unwrap();
    }
    let blocked = handle.send(HostCommand::Navigation(HostNavigation::SourceChanged));
    tokio::pin!(blocked);
    assert!(futures_util::poll!(&mut blocked).is_pending());
    drop(session);
    assert_eq!(
        blocked.await.unwrap_err().0,
        HostCommand::Navigation(HostNavigation::SourceChanged)
    );
    assert!(frame::read_chunk(&mut pipe).await.unwrap().is_none());
}
