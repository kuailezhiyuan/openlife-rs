use super::*;
use futures_util::FutureExt;

/// Probe synchronously inside the wake, before Session::drop can finish.
pub(super) fn watch_feeds(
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
    // Register the waiter. Intermediate state changes can wake it before EOF.
    check.clone().wake();
    assert!(!check.checked.load(std::sync::atomic::Ordering::Relaxed));
    move || assert!(check.checked.load(std::sync::atomic::Ordering::Relaxed))
}
