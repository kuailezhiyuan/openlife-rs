//! The Linux accessory driver may sleep in read/write even with O_NONBLOCK.
//! Use a non-restarting signal directed solely to the owning I/O thread.
use std::{
    io, mem,
    os::unix::thread::JoinHandleExt,
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

static RESERVED: AtomicBool = AtomicBool::new(false);
extern "C" fn wake(_: libc::c_int) {}

/// An accessory is exclusive. Never replace an application's signal handler.
pub(crate) struct Interrupt(libc::sigaction);

impl Interrupt {
    pub fn reserve() -> io::Result<Arc<Self>> {
        if RESERVED.swap(true, Ordering::AcqRel) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "accessory already open",
            ));
        }
        Self::install()
            .map(Arc::new)
            .inspect_err(|_| RESERVED.store(false, Ordering::Release))
    }

    fn install() -> io::Result<Self> {
        // SAFETY: sigaction initializes previous. The handler uses no state
        // and omits SA_RESTART so a blocked syscall returns Interrupted.
        unsafe {
            let mut previous = mem::zeroed();
            if libc::sigaction(libc::SIGUSR1, ptr::null(), &mut previous) < 0 {
                return Err(io::Error::last_os_error());
            }
            if previous.sa_sigaction != libc::SIG_DFL {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "accessory needs an unused SIGUSR1",
                ));
            }
            let mut action: libc::sigaction = mem::zeroed();
            action.sa_sigaction = wake as *const () as usize;
            if libc::sigemptyset(&mut action.sa_mask) < 0
                || libc::sigaction(libc::SIGUSR1, &action, ptr::null_mut()) < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(previous))
        }
    }
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        // SAFETY: both joinable threads have exited before the last reference drops.
        if unsafe { libc::sigaction(libc::SIGUSR1, &self.0, ptr::null_mut()) } < 0 {
            tracing::error!("restore accessory SIGUSR1: {}", io::Error::last_os_error());
        }
        RESERVED.store(false, Ordering::Release);
    }
}

pub(crate) struct Worker {
    handle: Option<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    _interrupt: Arc<Interrupt>,
}

impl Worker {
    pub fn spawn(
        name: &str,
        interrupt: Arc<Interrupt>,
        run: impl FnOnce(&AtomicBool) + Send + 'static,
    ) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let (ready, wait) = std::sync::mpsc::sync_channel(1);
        let handle = thread::Builder::new().name(name.into()).spawn(move || {
            let result = unblock();
            let ok = result.is_ok();
            if let Err(e) = ready.send(result) {
                tracing::error!("accessory startup channel closed: {e:?}");
                return;
            }
            if ok {
                run(&flag);
            }
        })?;
        let worker = Self {
            handle: Some(handle),
            stop,
            _interrupt: interrupt,
        };
        wait.recv().map_err(io::Error::other)??;
        Ok(worker)
    }
}

fn unblock() -> io::Result<()> {
    // SAFETY: the initialized mask is used only by this worker.
    unsafe {
        let mut mask = mem::zeroed();
        if libc::sigemptyset(&mut mask) < 0 || libc::sigaddset(&mut mask, libc::SIGUSR1) < 0 {
            return Err(io::Error::last_os_error());
        }
        let error = libc::pthread_sigmask(libc::SIG_UNBLOCK, &mask, ptr::null_mut());
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
    }
    Ok(())
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let handle = self.handle.take().unwrap();
        // Rust exposes the native handle as an integer on Linux. libc models
        // pthread_t as a pointer on musl and an unsigned long on glibc.
        let thread_id = handle.as_pthread_t() as libc::pthread_t;
        // Repeat to cover a signal delivered between the stop check and read.
        while !handle.is_finished() {
            // SAFETY: the join handle still owns the pthread.
            let rc = unsafe { libc::pthread_kill(thread_id, libc::SIGUSR1) };
            if rc != 0 {
                tracing::warn!(
                    "interrupt accessory I/O: {}",
                    io::Error::from_raw_os_error(rc)
                );
            }
            thread::sleep(Duration::from_millis(1));
        }
        if let Err(panic) = handle.join() {
            tracing::error!("accessory worker panicked: {panic:?}");
        }
    }
}
