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
    /// TtsHalfDuplex keeps Ch4 available for 1500 ms after this command.
    ReplyEnded,
    /// Complete a turn naturally. MD releases Ch4 after its 1500 ms hold.
    /// A new Start can resume the player or interrupt it for capture.
    Finish,
    /// Cancel the current turn immediately, including any Ch4 tail.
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
