//! Optional transport tracing for either endpoint. No session or UI dependencies.
//! Detailed control callbacks and explicit handshake exports contain raw identifiers.
mod events;
mod sample;
mod transport;

use openlife_proto::transport::{Sender, Transport};
use serde_json::Value;
use std::sync::Arc;
use transport::{Observed, Stats};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Md,
    Hu,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Usb,
    Tcp,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioPath {
    Tts,
    Vr,
    Mic,
}

/// Synchronous callbacks on the transport task. Keep these nonblocking.
/// Directions describe the protocol endpoints even when observing from the HU.
pub trait Observer: Send + Sync + 'static {
    fn log(&self, _line: &str) {}
    fn include_frequent(&self) -> bool {
        false
    }
    /// Borrow a complete inner frame before submission or immediately after receipt.
    /// Includes media. Implement only when raw capture is explicitly requested.
    fn raw_frame(
        &self,
        _direction: &'static str,
        _stage: &'static str,
        _channel: u32,
        _bytes: &[u8],
    ) {
    }
    fn timeline_enabled(&self) -> bool {
        false
    }
    fn debug_enabled(&self) -> bool {
        false
    }
    fn timeline(&self, _direction: &'static str, _event: &'static str, _fields: Value) {}
    fn audio_packet(&self, _path: AudioPath, _pts_ms: u32, _bytes: usize, _stage: &'static str) {}
    fn audio_boundary(&self, _path: AudioPath, _reason: &'static str) {}
    fn control(&self, _direction: &'static str, _id: u32, _payload: &[u8]) {}
    fn touch(&self, _id: u32, _payload: &[u8], _parsed: Value) {}
    fn probe_running(&self) -> bool {
        false
    }
    /// Match the active probe's timestamp and tone before requiring a local write.
    fn probe_matches(&self, _timestamp_ms: u32, _pcm: &[u8]) -> Option<String> {
        None
    }
    /// Count only when this ID still matches the active probe.
    fn probe_written(&self, _probe_id: &str) {}
    /// Probe only. No microphone payload is retained by the tracer.
    fn probe_pcm(&self, _pcm: &[u8]) {}
}

#[derive(Clone)]
pub struct Diagnostics {
    role: Role,
    stats: Arc<Stats>,
    sample: Arc<sample::Handshake>,
}
impl Diagnostics {
    pub fn new(role: Role) -> Self {
        Self {
            role,
            stats: Arc::default(),
            sample: Arc::default(),
        }
    }
    pub fn status(&self, mode: Mode) -> Value {
        self.stats.status(mode)
    }
    /// The raw, bounded control transcript is for explicit export only.
    pub fn handshake(&self) -> Option<Value> {
        self.sample.export()
    }
    pub fn reset_handshake(&self) {
        self.sample.reset();
    }
    pub fn wrap<T: Transport>(
        &self,
        inner: T,
        mode: Mode,
        observer: impl Observer,
    ) -> impl Transport {
        Observed::new(inner, self.clone(), mode, observer)
    }
    pub fn wrap_sender<T: Sender>(
        &self,
        inner: T,
        mode: Mode,
        observer: impl Observer,
    ) -> impl Sender {
        Observed::new(inner, self.clone(), mode, observer)
    }
}
