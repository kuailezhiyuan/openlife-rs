//! The queues towards the car, and their sending halves.
//!
//! Five queues: pictures, music, a navigation prompt, the voice channel, and
//! what the phone is playing. A session takes its receiving halves and gives
//! them back when it ends, so a car unplugged and plugged back in finds them
//! where it left them. Between sessions nothing drains them, and the senders
//! drop rather than wait.
//!
//! Pictures have their own overflow and recovery rules. See `Video`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, watch, Notify};
use tokio::time::Instant;

use openlife_proto::media::{Media, Navi, Voice};
use openlife_proto::now_playing::NowPlaying;

/// How many items may wait for the car. Bounded and dropped past, so a session
/// that falls behind glitches instead of accumulating latency.
const BACKLOG: usize = 8;

// P2L @5b79a9d MEDIA_FRAMES: 28 × 4096 bytes at 48 kHz stereo PCM16.
const MEDIA_BACKLOG: usize = 28;

// Keep room for Ended and the next Format behind a full burst of PCM.
const PCM_CONTROL_SLOTS: usize = 2;

/// Which drops are reported: every hundredth. One line is what says the queue
/// is not keeping up — a line per frame says nothing a hundredth does not, and
/// buries everything beside it.
const REPORT_EVERY: u64 = 100;

/// One coded picture on its way to the car.
pub struct Frame {
    /// Annex-B access unit: the picture with the parameter sets a decoder needs
    /// to read it in front.
    pub data: Vec<u8>,
    /// Whether a decoder can start here. It is the one picture the queue keeps
    /// in preference to any number of the ones behind it, because they cannot
    /// be read without it.
    pub keyframe: bool,
}

/// Optional constraints in addition to the eight-picture backlog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoQueueLimits {
    /// Total queued payload bytes. One larger picture may stand alone.
    pub max_bytes: usize,
    /// Maximum time a picture may wait before being read.
    pub max_age: std::time::Duration,
}

/// A point-in-time view of the video queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct VideoQueueSnapshot {
    /// Pictures waiting to be read, excluding any already being sent.
    pub queued_frames: usize,
}

/// The result of submitting one picture to the video queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum VideoAdmission {
    /// The picture entered the queue, possibly displacing an older picture.
    Queued,
    /// The picture exceeded the queue budget or depended on a lost picture.
    Dropped,
    /// No reader held the queue, or its video timeline changed during submission.
    NoReader,
}

/// The pictures waiting for the car.
///
/// By default a full queue gives up its oldest delta and asks for a keyframe.
/// With `VideoQueueLimits`, an overflow or expiry discards the broken chain
/// and blocks dependent pictures until a fresh keyframe arrives.
///
/// A session empties the queue when it takes it, so a car plugged out and back
/// in does not inherit the last one's pictures.
pub struct Video {
    waiting: Mutex<Waiting>,
    /// Submissions delayed across a reconnect, source change or decoder reset
    /// cannot reach the new timeline. Changed under the queue lock.
    session: AtomicUsize,
    /// Whether the car has started its encoder, which is the only state in
    /// which it wants pictures. A phone streams as soon as CarPlay is up, and
    /// that is often before a car has said anything — the pictures it sends
    /// then are thrown away by the session, so a drop says nothing about the
    /// queue and is counted without a line.
    encoding: AtomicBool,
    /// Wakes the reader when a picture arrives.
    ready: Notify,
    /// How many times the queue has asked for a keyframe. A counter rather than
    /// a message: two drops in one burst are one request, and the session
    /// watching it is the one that knows whether there is a stream to ask on.
    asks: watch::Sender<u64>,
}

struct Waiting {
    /// Whether a session holds the queue: one car, one owner.
    taken: bool,
    frames: VecDeque<(Frame, Instant)>,
    queued_bytes: usize,
    limits: Option<VideoQueueLimits>,
    frame_limit: usize,
    needs_keyframe: bool,
    /// While set, the last dequeued picture and this many queued pictures
    /// precede the lost delta. Only a later IDR can repair it.
    before_loss: Option<usize>,
    /// Pictures dropped since the encoder started.
    dropped: u64,
}

impl Waiting {
    fn clear_chain(&mut self) {
        self.dropped += self.frames.len() as u64;
        self.frames.clear();
        self.queued_bytes = 0;
        self.before_loss = Some(0);
    }

    // A consumed request does not reopen admission. Only a queued IDR puts
    // pictures after the loss, and only dequeuing it can cover that loss.
    fn awaiting_idr(&self) -> bool {
        self.before_loss == Some(self.frames.len())
    }

    // Expire before admission too, so a new IDR cannot be lost with a stale prefix.
    fn expire(&mut self, limits: VideoQueueLimits) -> bool {
        while let Some((frame, queued)) = self.frames.front() {
            if queued.elapsed() <= limits.max_age {
                break;
            }
            if !frame.data.is_empty() {
                let ask = !self.awaiting_idr();
                self.clear_chain();
                self.needs_keyframe |= ask;
                return ask;
            }
            self.pop();
            self.dropped += 1;
        }
        false
    }

    fn pop(&mut self) -> Option<Frame> {
        let (frame, _) = self.frames.pop_front()?;
        self.queued_bytes -= frame.data.len();
        self.before_loss = self.before_loss.and_then(|n| n.checked_sub(1));
        Some(frame)
    }

    fn admit(&mut self, frame: &Frame, limits: VideoQueueLimits) -> (VideoAdmission, bool) {
        let ask = self.expire(limits);
        if frame.data.is_empty() {
            if self.frames.len() == BACKLOG {
                self.dropped += 1;
                return (VideoAdmission::Dropped, ask);
            }
            // A heartbeat may pass while waiting, but cannot repair a lost picture.
            if self.awaiting_idr() {
                self.before_loss = Some(self.frames.len() + 1);
            }
            return (VideoAdmission::Queued, ask);
        }
        if frame.data.len() > self.frame_limit {
            tracing::warn!(
                bytes = frame.data.len(),
                cap = self.frame_limit,
                "carlife.video.frame_too_large"
            );
            let request = !self.awaiting_idr();
            self.before_loss = Some(self.frames.len());
            self.needs_keyframe |= request;
            self.dropped += 1;
            return (VideoAdmission::Dropped, request || ask);
        }
        let idr = frame.keyframe;
        if !idr && self.awaiting_idr() {
            self.dropped += 1;
            return (VideoAdmission::Dropped, ask);
        }

        let bytes = self.queued_bytes;
        if self.frames.len() >= BACKLOG
            || (bytes > 0 && bytes + frame.data.len() > limits.max_bytes)
        {
            // A lone large picture is still decodable when its suffix is lost.
            if !idr && self.frames.len() == 1 && bytes > limits.max_bytes {
                self.before_loss = Some(1);
            } else {
                self.clear_chain();
            }
            if !idr {
                self.needs_keyframe = true;
                self.dropped += 1;
                return (VideoAdmission::Dropped, true);
            }
        }
        if idr {
            self.needs_keyframe = false;
        }
        (VideoAdmission::Queued, false)
    }
}

impl Video {
    fn new() -> Self {
        Self {
            waiting: Mutex::new(Waiting {
                taken: false,
                frames: VecDeque::new(),
                queued_bytes: 0,
                limits: None,
                frame_limit: usize::MAX,
                needs_keyframe: false,
                before_loss: None,
                dropped: 0,
            }),
            session: AtomicUsize::new(0),
            encoding: AtomicBool::new(false),
            ready: Notify::new(),
            asks: watch::channel(0).0,
        }
    }

    fn waiting(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting.lock().expect("video queue lock poisoned")
    }

    /// Counts the queued pictures without consuming any of them.
    pub fn snapshot(&self) -> VideoQueueSnapshot {
        VideoQueueSnapshot {
            queued_frames: self.waiting().frames.len(),
        }
    }

    pub(crate) fn set_limits(&self, limits: Option<VideoQueueLimits>, frame_limit: usize) {
        let mut waiting = self.waiting();
        waiting.limits = limits;
        waiting.frame_limit = frame_limit;
    }

    fn push(&self, session: usize, frame: Frame) -> VideoAdmission {
        let (admission, previous, count, ask) = {
            let mut waiting = self.waiting();
            if !waiting.taken || self.session.load(Ordering::Relaxed) != session {
                return VideoAdmission::NoReader;
            }
            let previous = waiting.dropped;
            let (admission, ask) = if let Some(limits) = waiting.limits {
                waiting.admit(&frame, limits)
            } else if waiting.frames.len() >= BACKLOG {
                // The oldest picture that is not a keyframe. A queue holding
                // nothing else gives up its oldest keyframe, which no stream of
                // pictures does, but leaves the rule total.
                let oldest = waiting
                    .frames
                    .iter()
                    .position(|(frame, _)| !frame.keyframe)
                    .unwrap_or(0);
                let (lost, _) = waiting
                    .frames
                    .remove(oldest)
                    .expect("the index is one of the pictures");
                waiting.queued_bytes -= lost.data.len();
                if !lost.keyframe {
                    waiting.needs_keyframe = true;
                    waiting.before_loss = Some(oldest);
                } else if let Some(n) = &mut waiting.before_loss {
                    *n = n.saturating_sub(1);
                }
                waiting.dropped += 1;
                (VideoAdmission::Queued, !lost.keyframe)
            } else {
                (VideoAdmission::Queued, false)
            };
            if admission == VideoAdmission::Queued {
                waiting.queued_bytes += frame.data.len();
                waiting.frames.push_back((frame, Instant::now()));
            }
            (admission, previous, waiting.dropped, ask)
        };
        if admission == VideoAdmission::Queued {
            self.ready.notify_one();
        }
        if previous != count {
            self.report_drop(session, previous, count, ask);
        }
        admission
    }

    fn report_drop(&self, session: usize, previous: u64, count: u64, ask: bool) {
        if ask {
            // A new reader may have acquired the queue since we released the
            // lock. Do not wake that connection for the previous one's drop.
            self.asks.send_if_modified(|asks| {
                if self.session.load(Ordering::Relaxed) != session {
                    return false;
                }
                *asks = asks.wrapping_add(1);
                true
            });
        }
        // Said on every `REPORT_EVERY`-th drop, once the car has asked for
        // pictures: one of them is what says the queue is not keeping up, and
        // the rate is what says how badly. A stream that keeps arriving with
        // nowhere to go would otherwise print a line per frame — and a car
        // that is still being waited for is exactly that, every start.
        if count / REPORT_EVERY != previous / REPORT_EVERY && self.encoding.load(Ordering::Relaxed)
        {
            tracing::warn!("carlife.outlet_backlog_dropped channel=video dropped={count}");
        }
    }

    /// Says whether the car has started its encoder: the pictures are wanted
    /// only then, which is what decides whether a drop is worth a line.
    fn encoding(&self, running: bool) {
        if !running {
            self.encoding.store(false, Ordering::Relaxed);
            return;
        }
        if self.encoding.swap(true, Ordering::Relaxed) {
            return;
        }
        // What was counted before the car asked was counted for nobody: a line
        // says how far behind the car is, and that starts at nothing.
        self.waiting().dropped = 0;
    }

    pub(crate) fn discard_pending(&self) {
        let mut waiting = self.waiting();
        waiting.frames.clear();
        waiting.queued_bytes = 0;
        waiting.needs_keyframe = false;
        waiting.before_loss = None;
        self.session.fetch_add(1, Ordering::Relaxed);
    }

    fn generation(&self) -> usize {
        self.session.load(Ordering::Relaxed)
    }

    /// The next picture, if one is waiting.
    pub fn try_recv(&self) -> Option<Frame> {
        self.try_recv_tagged().map(|(_, frame)| frame)
    }

    fn try_recv_tagged(&self) -> Option<(usize, Frame)> {
        let mut waiting = self.waiting();
        let session = self.generation();
        let previous = waiting.dropped;
        let ask = waiting.limits.is_some_and(|limits| waiting.expire(limits));
        let frame = waiting.pop();
        let count = waiting.dropped;
        // Reconnect takes the watch lock before the queue lock.
        drop(waiting);
        if previous != count {
            self.report_drop(session, previous, count, ask);
        }
        Some((session, frame?))
    }

    /// The next picture, waiting for one if the queue is empty.
    pub async fn recv(&self) -> Frame {
        self.recv_tagged().await.1
    }

    pub(crate) async fn recv_tagged(&self) -> (usize, Frame) {
        loop {
            // Registered before the queue is looked at, so a picture that
            // arrives in between is a wakeup rather than a wait.
            let ready = self.ready.notified();
            if let Some(tagged) = self.try_recv_tagged() {
                return tagged;
            }
            ready.await;
        }
    }

    // A watch wakeup can survive a source change after its frames are gone.
    pub(crate) fn take_keyframe_demand(&self) -> bool {
        std::mem::take(&mut self.waiting().needs_keyframe)
    }

    // No other picture is dequeued while an IDR write is pending.
    pub(crate) fn confirm_idr(&self, generation: usize) -> Option<bool> {
        let mut waiting = self.waiting();
        if self.generation() != generation {
            return None;
        }
        let covers_loss = waiting.before_loss.is_none();
        if covers_loss {
            waiting.needs_keyframe = false;
        }
        Some(covers_loss)
    }

    /// A request for a keyframe, for the session that can make one.
    fn requests(&self) -> watch::Receiver<u64> {
        self.asks.subscribe()
    }
}

// One Ch3 reader at a time. The public receiver carries plain Media, while
// the session needs the enqueue time alongside each packet, independent of PTS.
#[derive(Clone)]
enum MediaTarget {
    Direct(mpsc::Sender<Media>),
    Session(mpsc::Sender<(Instant, Media)>),
}

pub struct Outlet {
    video: Arc<Video>,
    media: Arc<Mutex<Option<MediaTarget>>>,
    navi_tx: mpsc::Sender<Navi>,
    navi_rx: Mutex<Option<mpsc::Receiver<Navi>>>,
    voice_tx: mpsc::Sender<Voice>,
    voice_rx: Mutex<Option<mpsc::Receiver<Voice>>>,
    playing_tx: mpsc::Sender<NowPlaying>,
    playing_rx: Mutex<Option<mpsc::Receiver<NowPlaying>>>,
    /// Whether the phone's screen stream is open, which decides what the car is
    /// shown and whether a keyframe can be asked for.
    stream_tx: watch::Sender<bool>,
    stream_rx: watch::Receiver<bool>,
}

impl Outlet {
    pub fn new() -> Self {
        let (navi_tx, navi_rx) = mpsc::channel(BACKLOG + PCM_CONTROL_SLOTS);
        let (voice_tx, voice_rx) = mpsc::channel(BACKLOG);
        let (playing_tx, playing_rx) = mpsc::channel(BACKLOG);
        let (stream_tx, stream_rx) = watch::channel(false);
        Self {
            video: Arc::new(Video::new()),
            media: Arc::default(),
            navi_tx,
            navi_rx: Mutex::new(Some(navi_rx)),
            voice_tx,
            voice_rx: Mutex::new(Some(voice_rx)),
            playing_tx,
            playing_rx: Mutex::new(Some(playing_rx)),
            stream_tx,
            stream_rx,
        }
    }

    /// The sender side, for whoever produces what the car reads.
    pub fn sink(&self) -> Arc<Sink> {
        Arc::new(Sink {
            video: self.video.clone(),
            media: self.media.clone(),
            navi: self.navi_tx.clone(),
            voice: self.voice_tx.clone(),
            playing: self.playing_tx.clone(),
            stream: self.stream_tx.clone(),
            no_video_reader: AtomicBool::new(false),
            no_media_reader: AtomicBool::new(false),
            media_behind: AtomicBool::new(false),
            no_navi_reader: AtomicBool::new(false),
            navi_behind: AtomicBool::new(false),
            no_voice_reader: AtomicBool::new(false),
            voice_behind: AtomicBool::new(false),
            playing_dropped: AtomicBool::new(false),
        })
    }

    pub(crate) fn video_generation(&self) -> usize {
        self.video.generation()
    }

    /// Whether the phone's screen stream is open.
    pub fn streaming(&self) -> watch::Receiver<bool> {
        self.stream_rx.clone()
    }

    /// One car, one owner: a second call gets nothing. A session starts on an
    /// empty queue, for the reason `Video` states, and with no encoder running:
    /// it is the car that starts one, and it has not said anything yet.
    pub fn take_video(&self) -> Option<Arc<Video>> {
        let mut waiting = self.video.waiting();
        if waiting.taken {
            return None;
        }
        self.video.encoding(false);
        waiting.frames.clear();
        waiting.queued_bytes = 0;
        waiting.limits = None;
        waiting.needs_keyframe = false;
        waiting.before_loss = None;
        waiting.taken = true;
        self.video.session.fetch_add(1, Ordering::Relaxed);
        Some(self.video.clone())
    }

    /// Start watching before the first new frame can publish a drop. A prior
    /// producer may already have checked its session inside send_if_modified.
    /// The read guard waits for that publication and prevents another until
    /// both the new session number and its subscription are in place.
    pub(crate) fn take_video_with_requests(&self) -> Option<(Arc<Video>, watch::Receiver<u64>)> {
        let _published = self.video.asks.borrow();
        let video = self.take_video()?;
        let requests = video.requests();
        Some((video, requests))
    }

    pub fn return_video(&self) {
        self.video.waiting().taken = false;
    }

    /// Says whether the car has started its encoder, which is when it wants
    /// pictures — and the only time a picture the queue gave up on is news.
    /// Said by the session, at the two messages that start and stop one.
    pub fn encoding(&self, running: bool) {
        self.video.encoding(running);
    }

    /// A request for a keyframe, for the session that can make one.
    pub fn keyframe_requests(&self) -> watch::Receiver<u64> {
        self.video.requests()
    }

    pub fn take_media(&self) -> Option<mpsc::Receiver<Media>> {
        self.claim_media(MediaTarget::Direct)
    }

    pub(crate) fn take_session_media(&self) -> Option<mpsc::Receiver<(Instant, Media)>> {
        self.claim_media(MediaTarget::Session)
    }

    fn claim_media<T>(
        &self,
        target: fn(mpsc::Sender<T>) -> MediaTarget,
    ) -> Option<mpsc::Receiver<T>> {
        let mut reader = self.media.lock().unwrap();
        if reader.is_some() {
            return None;
        }
        let (tx, rx) = mpsc::channel(MEDIA_BACKLOG + PCM_CONTROL_SLOTS);
        *reader = Some(target(tx));
        Some(rx)
    }

    pub fn return_media(&self, rx: mpsc::Receiver<Media>) {
        self.release_media(rx);
    }

    pub(crate) fn release_media<T>(&self, _rx: mpsc::Receiver<T>) {
        *self.media.lock().unwrap() = None;
    }

    pub fn take_navi(&self) -> Option<mpsc::Receiver<Navi>> {
        Some(emptied(self.navi_rx.lock().ok()?.take()?))
    }

    pub fn return_navi(&self, rx: mpsc::Receiver<Navi>) {
        if let Ok(mut guard) = self.navi_rx.lock() {
            *guard = Some(rx);
        }
    }

    pub fn take_voice(&self) -> Option<mpsc::Receiver<Voice>> {
        Some(emptied(self.voice_rx.lock().ok()?.take()?))
    }

    pub fn return_voice(&self, rx: mpsc::Receiver<Voice>) {
        if let Ok(mut guard) = self.voice_rx.lock() {
            *guard = Some(rx);
        }
    }

    pub fn take_playing(&self) -> Option<mpsc::Receiver<NowPlaying>> {
        Some(emptied(self.playing_rx.lock().ok()?.take()?))
    }

    pub fn return_playing(&self, rx: mpsc::Receiver<NowPlaying>) {
        if let Ok(mut guard) = self.playing_rx.lock() {
            *guard = Some(rx);
        }
    }
}

impl Default for Outlet {
    fn default() -> Self {
        Self::new()
    }
}

fn emptied<T>(mut rx: mpsc::Receiver<T>) -> mpsc::Receiver<T> {
    while rx.try_recv().is_ok() {}
    rx
}

/// Where the streams go when the car is the one reading them.
pub struct Sink {
    video: Arc<Video>,
    media: Arc<Mutex<Option<MediaTarget>>>,
    navi: mpsc::Sender<Navi>,
    voice: mpsc::Sender<Voice>,
    playing: mpsc::Sender<NowPlaying>,
    stream: watch::Sender<bool>,
    /// Each of these is said once. A stream that keeps arriving with nowhere to
    /// go would otherwise print a line per frame.
    no_video_reader: AtomicBool,
    no_media_reader: AtomicBool,
    media_behind: AtomicBool,
    no_navi_reader: AtomicBool,
    navi_behind: AtomicBool,
    no_voice_reader: AtomicBool,
    voice_behind: AtomicBool,
    playing_dropped: AtomicBool,
}

impl Sink {
    fn send<T>(
        queue: &mpsc::Sender<T>,
        item: T,
        keep_free: usize,
        channel: &str,
        no_reader: &AtomicBool,
        behind: &AtomicBool,
    ) {
        match queue.try_reserve() {
            Ok(permit) if queue.capacity() >= keep_free => permit.send(item),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                if !no_reader.swap(true, Ordering::Relaxed) {
                    tracing::warn!("carlife.outlet_dropped channel={channel} reason=no_reader");
                }
            }
            Ok(_) | Err(mpsc::error::TrySendError::Full(_)) => {
                if !behind.swap(true, Ordering::Relaxed) {
                    tracing::warn!("carlife.outlet_backlog_dropped channel={channel}");
                }
            }
        }
    }

    /// One access unit, annex-B, and whether a decoder can start at it.
    pub fn video(&self, data: Vec<u8>, keyframe: bool) {
        self.submit_video(data, keyframe);
    }

    /// Submits an Annex-B access unit and reports whether it entered the queue.
    /// Admission does not guarantee delivery to the car.
    pub fn submit_video(&self, data: Vec<u8>, keyframe: bool) -> VideoAdmission {
        let session = self.video.generation();
        let admission = self.video.push(session, Frame { data, keyframe });
        // Nothing holds the queue while no car has a session, which is the
        // normal order now: the phone is asked to start before a car turns up,
        // and its pictures have nowhere to go until a session takes the queue.
        // Queueing them would fill it and report a drop per picture, for a car
        // that is not there; the session asks for a keyframe when it starts.
        if admission == VideoAdmission::NoReader
            && !self.no_video_reader.swap(true, Ordering::Relaxed)
        {
            tracing::debug!("carlife.outlet_dropped channel=video reason=no_car");
        }
        admission
    }

    pub fn media(&self, item: Media) {
        let keep_free = match item {
            Media::Pcm { .. } => PCM_CONTROL_SLOTS,
            Media::Format { .. } | Media::Ended => 0,
        };
        let guard = self.media.lock().unwrap();
        match guard.as_ref() {
            Some(MediaTarget::Session(tx)) => Self::send(
                tx,
                (Instant::now(), item),
                keep_free,
                "media",
                &self.no_media_reader,
                &self.media_behind,
            ),
            Some(MediaTarget::Direct(tx)) => Self::send(
                tx,
                item,
                keep_free,
                "media",
                &self.no_media_reader,
                &self.media_behind,
            ),
            None => {
                if !self.no_media_reader.swap(true, Ordering::Relaxed) {
                    tracing::debug!("carlife.outlet_dropped channel=media reason=no_car");
                }
            }
        }
    }

    pub fn navi(&self, item: Navi) {
        let keep_free = match item {
            Navi::Pcm { .. } => PCM_CONTROL_SLOTS,
            Navi::Format { .. } | Navi::Ended => 0,
        };
        Self::send(
            &self.navi,
            item,
            keep_free,
            "navi",
            &self.no_navi_reader,
            &self.navi_behind,
        );
    }

    pub fn voice(&self, item: Voice) {
        Self::send(
            &self.voice,
            item,
            0,
            "voice",
            &self.no_voice_reader,
            &self.voice_behind,
        );
    }

    /// A record rather than a flow: what a car that is not reading did not hear
    /// is stale, so both ways of having nowhere to go are one line.
    pub fn playing(&self, item: NowPlaying) {
        if self.playing.try_send(item).is_err()
            && !self.playing_dropped.swap(true, Ordering::Relaxed)
        {
            tracing::warn!("carlife.media_dropped reason=no_reader");
        }
    }

    pub fn stream(&self, open: bool) {
        // Clear the previous source before publishing the change. A close and
        // reopen can coalesce into a single watch notification.
        self.stream.send_if_modified(|current| {
            if *current == open {
                return false;
            }
            self.video.discard_pending();
            *current = open;
            true
        });
    }
}

#[cfg(test)]
#[path = "../tests/video/outlet.rs"]
mod tests;
