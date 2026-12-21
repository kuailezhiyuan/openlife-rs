//! Independent microphone, VR module and playback writes on the session FIFO.
/// Explicit assistant intent from the host. A wake key alone never selects a direction.
/// Start an explicit turn before requesting capture or playback.
#[derive(Debug, PartialEq, Eq)]
pub enum AssistantCommand {
    /// Freeze the configured mode for a new turn.
    Start { microphone: bool },
    /// Change capture demand during an explicit turn.
    Microphone(bool),
    /// In half-duplex modes, release capture and wait for the first PCM
    /// before opening playback. A reply can start without prior capture.
    Reply,
    /// Begin a TTS reply at a specific sample rate in Hz.
    ReplyAt { rate: u32 },
    /// Mono PCM16LE at 16 kHz or the rate given to ReplyAt.
    /// The timestamp is relative to the reply.
    Data { timestamp_ms: u32, data: Vec<u8> },
    /// Stop only this reply. An explicit turn may contain several replies.
    /// Ch4 holds for 1500 ms and half-duplex Ch5 for 2000 ms.
    ReplyEnded,
    /// Complete a turn naturally, including any pending playback tail.
    /// A new Start can reuse the turn or interrupt playback for capture.
    Finish,
    /// Cancel the current turn immediately, including any playback tail.
    End,
}

/// VR module state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VrStatus {
    Idle,
    Running,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MicOwner {
    Voice,
    Call,
}
