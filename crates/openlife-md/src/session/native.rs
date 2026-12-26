//! Temporary ownership of runtime messages. Only the session loop touches the wire.
use super::audio::{discard, AudioStep};
use super::behavior::{HostNavigation, SessionEvent, SessionHandle};
use super::writes::Pending;
use super::Session;
use crate::{frame, proto, service::*, Chunk};
use openlife_proto::transport::{Receiver, Sender, WriteStart};
use std::{
    fmt, io,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, OwnedRwLockWriteGuard, RwLock},
    time::Instant,
};

pub(super) const WRITE_LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq, Eq)]
pub enum NativeError {
    NotReady,
    Busy,
    Closed,
    Overflow,
    RecoveryFailed,
}

impl fmt::Display for NativeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotReady => "initial module report pending",
            Self::Busy => "audio or native session busy",
            Self::Closed => "CarLife session closed",
            Self::Overflow => "native receive queue full",
            Self::RecoveryFailed => "native cleanup failed",
        })
    }
}

impl std::error::Error for NativeError {}

/// An exclusive, temporary connection to the car's runtime channels.
/// Stop managed audio producers before acquiring. Keep using the regular
/// video outlet and input callbacks. Dropping this value also requests cleanup.
/// After reset the next owner can record on the same connection. Ch5 has
/// no source ID, so late samples arriving after a new START confirmation
/// cannot be distinguished from the new recording.
#[derive(Debug)]
pub struct NativeSession {
    rx: Rx,
    tx: Tx,
    released: oneshot::Receiver<Result<(), NativeError>>,
}

impl NativeSession {
    /// Borrow both directions at once. Drain replies while sending. Each
    /// chunk includes the inner header, without a USB envelope.
    pub fn io(&mut self) -> (&mut impl Receiver, &mut impl Sender) {
        (&mut self.rx, &mut self.tx)
    }

    /// Cancel queued frames, finish the in-flight write, then reset all audio
    /// lanes and report idle modules. The host owns the return to its waiting
    /// screen. Video negotiation and the car connection stay in place.
    /// Use send_confirmed for final frames that must reach the local writer.
    pub async fn release(self) -> Result<(), NativeError> {
        let disconnected = self.tx.queue.is_closed();
        drop((self.rx, self.tx));
        self.released.await.unwrap_or(Err(if disconnected {
            NativeError::Closed
        } else {
            NativeError::RecoveryFailed
        }))
    }
}

pub(super) type Request = oneshot::Sender<Result<NativeSession, NativeError>>;

pub(super) struct Grant {
    grant: Request,
    guard: OwnedRwLockWriteGuard<()>,
}

impl SessionHandle {
    /// Acquire after the initial module report. Calls cannot be preempted.
    /// Managed host commands are rejected until release completes.
    pub async fn acquire_native(&self) -> Result<NativeSession, NativeError> {
        if self.owner.try_read().is_err() {
            return Err(NativeError::Busy);
        }
        let (grant, result) = oneshot::channel();
        self.acquire.try_send(grant).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => NativeError::Busy,
            mpsc::error::TrySendError::Closed(_) => NativeError::Closed,
        })?;
        result.await.unwrap_or(Err(NativeError::Closed))
    }
}

// Only Tx holds a strong reference. END invalidates even buffered samples
// and a pending START. A later recording gets a fresh token.
type Incoming = (Chunk, Option<Weak<()>>);

#[derive(Debug)]
struct Rx(mpsc::Receiver<Incoming>);

impl Receiver for Rx {
    async fn recv(&mut self) -> io::Result<Option<Chunk>> {
        while let Some((chunk, recording)) = self.0.recv().await {
            if recording.is_none_or(|mic| mic.strong_count() != 0 && !self.0.is_closed()) {
                return Ok(Some(chunk));
            }
        }
        Ok(None)
    }
}

#[derive(Debug)]
struct Tx {
    queue: mpsc::Sender<Write>,
    recording: Option<Arc<()>>,
}

pub(super) struct Write {
    chunk: Chunk,
    service: u32,
    after: Written,
}

pub(super) type Written = (Weak<()>, Option<oneshot::Sender<()>>);

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "native session closed")
}

impl Tx {
    async fn submit(
        &mut self,
        chunk: Chunk,
        confirmed: Option<oneshot::Sender<()>>,
    ) -> io::Result<()> {
        frame::validate_inner(chunk.channel, &chunk.body)?;
        let service = frame::decode_ref(chunk.channel, &chunk.body)
            .unwrap()
            .service_type;
        // Connection setup, subscriptions and the video clock stay with MD.
        if !matches!(
            chunk.channel,
            frame::CMD | frame::MEDIA | frame::TTS | frame::VR
        ) || frame::from_car(service)
            || matches!(
                service,
                MATCH_STATUS
                    | MD_INFO
                    | MD_AUTHEN_RESPONSE
                    | MD_AUTHEN_RESULT
                    | MD_RSA_KEY_REQUEST
                    | MD_AES_SEED
                    | MD_ENCRYPT_READY
                    | MD_EXIT
                    | VIDEO_ENCODER_INIT_DONE
                    | VIDEO_ENCODER_FRAME_RATE_CHANGE_DONE
                    | VIDEO_ENCODER_JPEG_ACK
                    | VIDEO_HEARTBEAT
                    | CAR_DATA_SUBSCRIBE
                    | CAR_DATA_SUBSCRIBE_START
                    | CAR_DATA_SUBSCRIBE_STOP
                    | DATA_SUBSCRIBE_DONE
                    | GO_TO_FOREGROUND_RESPONSE
            )
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a mobile runtime frame",
            ));
        }
        // No await between changing microphone access and committing the frame.
        let permit = self.queue.reserve().await.map_err(|_| closed())?;
        if service == MIC_RECORD_END {
            self.recording = None;
        } else if matches!(service, MIC_RECOG_START | MIC_RECORD_WAKEUP_START) {
            self.recording.get_or_insert_default();
        }
        let mic = self
            .recording
            .as_ref()
            .map(Arc::downgrade)
            .unwrap_or_default();
        permit.send(Write {
            chunk,
            service,
            after: (mic, confirmed),
        });
        Ok(())
    }
}

impl Sender for Tx {
    async fn send(&mut self, chunk: Chunk) -> io::Result<()> {
        self.submit(chunk, None).await
    }

    async fn send_confirmed(&mut self, chunk: Chunk) -> io::Result<()> {
        self.start_confirmed(chunk).await?.wait().await
    }

    async fn start_confirmed(&mut self, chunk: Chunk) -> io::Result<WriteStart> {
        let (tx, rx) = oneshot::channel();
        self.submit(chunk, Some(tx)).await?;
        Ok(WriteStart::Pending(Box::pin(async move {
            rx.await.map_err(|_| closed())
        })))
    }
}

// Always leave the same baseline, including after an interrupted experiment.
// Each step runs through the normal confirmed writer before the next one.
const RESET: &[u32] = &[
    MIC_RECORD_END,
    VR_STOP,
    NAVI_TTS_END,
    MEDIA_STOP,
    VR_MODULE_STATUS,
    MODULE_STATUS,
];

#[derive(Default)]
pub(super) enum Phase {
    #[default]
    Managed,
    Preparing {
        grant: Grant,
        deadline: Instant,
    },
    Native(Native),
}

impl Phase {
    pub fn is_managed(&self) -> bool {
        matches!(self, Self::Managed)
    }

    pub fn is_native(&self) -> bool {
        matches!(self, Self::Native(_))
    }

    pub fn native_ref(&self) -> Option<&Native> {
        match self {
            Self::Native(native) => Some(native),
            _ => None,
        }
    }

    pub fn native_mut(&mut self) -> Option<&mut Native> {
        match self {
            Self::Native(native) => Some(native),
            _ => None,
        }
    }

    pub fn preparing_deadline(&self) -> Option<Instant> {
        match self {
            Self::Preparing { deadline, .. } => Some(*deadline),
            _ => None,
        }
    }

    pub async fn next_native(&mut self) -> Option<Write> {
        match self {
            Self::Native(native) => native.outbound.recv().await,
            _ => std::future::pending().await,
        }
    }
}

pub(super) struct Native {
    guard: OwnedRwLockWriteGuard<()>,
    // Dropped on overflow to revoke queued microphone samples immediately.
    inbound: Option<mpsc::Sender<Incoming>>,
    outbound: mpsc::Receiver<Write>,
    released: oneshot::Sender<Result<(), NativeError>>,
    recording: Weak<()>,
    reset: std::slice::Iter<'static, u32>,
}

impl Native {
    pub fn written(&mut self, (recording, confirmed): Written) {
        self.recording = recording;
        if let Some(reply) = confirmed {
            if reply.send(()).is_err() {
                tracing::debug!("carlife.native.confirmation_cancelled");
            }
        }
    }

    pub fn deliver(&mut self, chunk: Chunk) {
        let Some(inbound) = &self.inbound else { return };
        if inbound.is_closed() {
            return;
        }
        let recording = if chunk.channel == frame::VR
            && frame::decode_ref(chunk.channel, &chunk.body)
                .is_some_and(|m| m.service_type == VR_MIC_DATA)
        {
            if self.recording.strong_count() == 0 {
                return;
            }
            Some(self.recording.clone())
        } else {
            None
        };
        if let Err(error) = inbound.try_send((chunk, recording)) {
            tracing::warn!(%error, "carlife.native.delivery_failed");
            if matches!(error, mpsc::error::TrySendError::Full(_)) {
                self.inbound = None;
            }
            self.outbound.close();
        }
    }

    pub fn closing(&self) -> bool {
        self.inbound.as_ref().is_none_or(mpsc::Sender::is_closed)
    }
}

impl<W: Sender> Session<'_, W> {
    pub(super) async fn prepare_native(
        &mut self,
        grant: Request,
        owner: &Arc<RwLock<()>>,
    ) -> anyhow::Result<()> {
        if grant.is_closed() {
            return Ok(());
        }
        // Keep call controls available even while an acquisition is queued.
        let guard = if !self.phase.is_managed() || self.audio.call_active() {
            None
        } else {
            owner.clone().try_write_owned().ok()
        };
        let error = if !self.phase.is_managed() {
            NativeError::Busy
        } else if !self.up || self.modules_due.is_some() || self.writes.greeting.is_some() {
            NativeError::NotReady
        } else if !self.host_rx.is_empty() || !self.audio_ready() || self.writes.module.is_some() {
            NativeError::Busy
        } else if let Some(guard) = guard {
            // Enter Preparing first so every teardown write (hide card, NAVI=0,
            // MEDIA_STOP, MusicIdle, TTS_END) shares the single 5s handoff budget.
            let deadline = Instant::now() + WRITE_LIMIT;
            self.phase = Phase::Preparing {
                grant: Grant { grant, guard },
                deadline,
            };
            if self.audio.permits_navi() {
                self.close_navi();
            }
            self.host_command(None).await?;
            self.stop_music_for_takeover();
            if std::mem::take(&mut self.music_running) {
                self.audio.queue.push_back(AudioStep::MusicIdle);
            }
            self.navi_format = None;
            self.track = Default::default();
            self.art = None;
            self.art_dirty = false;
            self.playhead = None;
            self.progress_sent = None;
            self.status.song_cleared();
            self.status.with(|s| s.carlife.media = None);
            self.dispatch(SessionEvent::Host(HostNavigation::SourceChanged))
                .await?;
            return Ok(());
        } else {
            NativeError::Busy
        };
        drop(guard);
        if grant.send(Err(error)).is_err() {
            tracing::debug!("carlife.native.request_cancelled");
        }
        Ok(())
    }

    pub(super) async fn advance_phase(&mut self) -> anyhow::Result<()> {
        if self.phase.is_managed() {
            return self.advance_audio().await;
        }
        if let Some(deadline) = self.phase.preparing_deadline() {
            tokio::time::timeout_at(deadline, self.advance_audio())
                .await
                .map_err(|_| anyhow::anyhow!("drain audio for native session timed out"))??;
            if self.audio_ready() && self.writes.module.is_none() && self.writes.media.is_none() {
                let Phase::Preparing { grant, .. } = std::mem::take(&mut self.phase) else {
                    unreachable!();
                };
                self.grant_native(grant);
            }
        }
        if self.writes.native.is_none() && self.phase.native_ref().is_some_and(Native::closing) {
            self.clean_native().await?;
        }
        Ok(())
    }

    fn discard_managed(&mut self) {
        let feeds = self.feeds.as_mut().unwrap();
        discard(&mut feeds.media);
        discard(&mut feeds.playing);
        feeds.navi.lock().unwrap().discard();
    }

    fn grant_native(&mut self, request: Grant) {
        self.discard_managed();
        let (inbound, rx) = mpsc::channel(16);
        let (tx, outbound) = mpsc::channel(8);
        let (released, done) = oneshot::channel();
        let session = NativeSession {
            rx: Rx(rx),
            tx: Tx {
                queue: tx,
                recording: None,
            },
            released: done,
        };
        if request.grant.send(Ok(session)).is_ok() {
            self.phase = Phase::Native(Native {
                guard: request.guard,
                inbound: Some(inbound),
                outbound,
                released,
                recording: Weak::new(),
                reset: RESET.iter(),
            });
        } else {
            tracing::debug!("carlife.native.request_cancelled");
        }
    }

    pub(super) async fn native_write(&mut self, write: Write) -> anyhow::Result<()> {
        match self.start_confirmed_chunk(write.chunk).await? {
            (_, WriteStart::Done) => {
                self.phase.native_mut().unwrap().written(write.after);
            }
            (deadline, WriteStart::Pending(done)) => {
                self.writes.native =
                    Some(Pending::new_at(write.service, deadline, done, write.after));
            }
        }
        Ok(())
    }

    async fn clean_native(&mut self) -> anyhow::Result<()> {
        while let Some(&service) = self.phase.native_mut().unwrap().reset.next() {
            let body = match service {
                VR_MODULE_STATUS => proto::module_status(proto::VR_MODULE, proto::MODULE_IDLE),
                MODULE_STATUS => proto::modules_at_rest(),
                _ => Vec::new(),
            };
            let pending = self
                .start_write(service, 0, &body, Written::default())
                .await?;
            if pending.is_some() {
                self.writes.native = pending;
                return Ok(());
            }
        }
        let Phase::Native(native) = std::mem::take(&mut self.phase) else {
            unreachable!("cleanup only runs in native phase");
        };
        self.discard_managed();
        drop(native.guard);
        let result = if native.inbound.is_none() {
            Err(NativeError::Overflow)
        } else {
            Ok(())
        };
        if native.released.send(result).is_err() {
            tracing::debug!("carlife.native.owner_dropped");
        }
        Ok(())
    }
}
