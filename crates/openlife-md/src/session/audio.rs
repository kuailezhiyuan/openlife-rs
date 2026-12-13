//! Independent microphone, VR module and playback commands for one connection.
use super::{Result, Sender, Session};
use crate::{frame, link::Delegate, proto, service::*};
use openlife_proto::transport::WriteCompletion;
use std::io;
use tokio::sync::{mpsc, mpsc::error::TrySendError, oneshot};

/// Select the owner of voice playback and microphone control for this connection.
/// Music and navigation prompts continue to use the outlet in either mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioMode {
    /// The default. Opening the outlet voice player also starts recording.
    Legacy,
    /// Only [AudioControl] drives voice, even if all handles are later dropped.
    /// The transport must implement [Sender::send_confirmed].
    Controlled,
}

/// State reported on both the VR and command channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VrStatus {
    Idle,
    Running,
}

/// Each command affects only the named operation. The caller sequences
/// playback explicitly and can stop recording while the module stays running.
#[derive(Debug, PartialEq, Eq)]
pub enum AudioCommand {
    /// Enable [crate::link::Voice::mic] after MIC_RECOG_START is written.
    MicStart,
    /// Disable microphone delivery with MIC_RECORD_END.
    MicEnd,
    /// Write VR_MODULE_STATUS first, then MODULE_STATUS.
    SetVrModule(VrStatus),
    /// Announce a playback format without changing the microphone or module.
    VrInit { rate: u32, channels: u16 },
    /// Signed little-endian 16-bit PCM in the announced format.
    VrData { timestamp_ms: u32, data: Vec<u8> },
    /// Stop playback only.
    VrStop,
}

/// Eight ordered slots shared by all clones. Dispatch starts after MD_INFO.
/// Use one producer for dependent commands. Never wait inside a delegate callback.
#[derive(Clone, Debug)]
pub struct AudioControl {
    tx: mpsc::Sender<Request>,
}

/// Success confirms all local frame writes for this command, with no HU
/// acknowledgement required. A closed receipt means the session ended before
/// completion. A transport write error terminates the session.
pub type AudioReceipt = oneshot::Receiver<io::Result<()>>;

pub(super) struct Request {
    command: AudioCommand,
    reply: Reply,
}

pub(super) fn connect(delegate: &dyn Delegate) -> Option<mpsc::Receiver<Request>> {
    let (tx, rx) = mpsc::channel(8);
    match delegate.audio(AudioControl { tx }) {
        AudioMode::Legacy => None,
        AudioMode::Controlled => Some(rx),
    }
}

impl AudioControl {
    /// Submit without blocking. Full returns the command for retry. Closed
    /// returns it permanently for this connection. Dropping a receipt does
    /// not cancel a queued command.
    pub fn try_submit(
        &self,
        command: AudioCommand,
    ) -> Result<AudioReceipt, TrySendError<AudioCommand>> {
        let (reply, receipt) = oneshot::channel();
        self.tx
            .try_send(Request { command, reply })
            .map_err(|e| match e {
                TrySendError::Full(r) => TrySendError::Full(r.command),
                TrySendError::Closed(r) => TrySendError::Closed(r.command),
            })?;
        Ok(receipt)
    }

    /// Wait for capacity and local write completion. Disconnect returns
    /// BrokenPipe. Cancellation after admission cannot retract the command.
    pub async fn execute(&self, command: AudioCommand) -> io::Result<()> {
        let closed = || io::Error::new(io::ErrorKind::BrokenPipe, "audio session ended");
        let (reply, receipt) = oneshot::channel();
        self.tx
            .send(Request { command, reply })
            .await
            .map_err(|_| closed())?;
        receipt.await.map_err(|_| closed())?
    }

    /// Resolves on disconnect or cancellation, even before the handshake.
    pub async fn closed(&self) {
        self.tx.closed().await;
    }
}

type Reply = oneshot::Sender<io::Result<()>>;

enum AfterWrite {
    Finish,
    Mic(bool),
    ReportModule(i32),
}

pub(super) struct Pending {
    service: u32,
    done: WriteCompletion,
    reply: Reply,
    after: AfterWrite,
}

fn finish(reply: Reply, result: io::Result<()>) {
    if let Err(undelivered) = reply.send(result) {
        tracing::debug!(?undelivered, "audio caller dropped receipt");
    }
}

// A failed write may have left a partial frame. Report it to the caller and
// return the original error to terminate the session before the next command.
fn failed(reply: Reply, service: u32, error: io::Error) -> anyhow::Error {
    let operation = format!("write audio {service:#010x}");
    finish(
        reply,
        Err(io::Error::new(
            error.kind(),
            format!("{operation}: {error}"),
        )),
    );
    anyhow::Error::new(error).context(operation)
}

impl Pending {
    async fn start(
        writer: &mut impl Sender,
        reply: Reply,
        service: u32,
        timestamp_ms: u32,
        body: &[u8],
        after: AfterWrite,
    ) -> Result<Self> {
        let channel = service >> 16;
        let chunk = frame::Chunk {
            channel,
            body: frame::encode(channel, service, timestamp_ms, body),
        };
        match writer.start_confirmed(chunk).await {
            Ok(done) => Ok(Self {
                service,
                done,
                reply,
                after,
            }),
            Err(error) => Err(failed(reply, service, error)),
        }
    }

    // Borrow the owned completion across select rounds. Only consume the
    // request when its writer has returned a final result.
    pub(super) async fn wait(slot: &mut Option<Self>) -> Result<Self> {
        let Some(write) = slot else {
            return std::future::pending().await;
        };
        let result = write.done.as_mut().await;
        let write = slot.take().expect("completed audio write");
        match result {
            Ok(()) => Ok(write),
            Err(error) => Err(failed(write.reply, write.service, error)),
        }
    }
}

impl<W: Sender> Session<'_, W> {
    pub(super) async fn audio_command(&mut self, request: Request) -> Result<Option<Pending>> {
        use AudioCommand::*;
        let Request { command, reply } = request;
        let invalid = match &command {
            VrData { data, .. } if data.len() > frame::max_body(frame::VR) as usize => {
                Some("PCM exceeds VR channel limit")
            }
            VrInit { rate, channels }
                if *rate == 0 || *rate > i32::MAX as u32 || *channels == 0 =>
            {
                Some("invalid VR playback format")
            }
            _ => None,
        };
        if let Some(reason) = invalid {
            finish(
                reply,
                Err(io::Error::new(io::ErrorKind::InvalidInput, reason)),
            );
            return Ok(None);
        }
        let (service, timestamp_ms, body, after) = match command {
            MicStart => (MIC_RECOG_START, 0, vec![], AfterWrite::Mic(true)),
            MicEnd => (MIC_RECORD_END, 0, vec![], AfterWrite::Mic(false)),
            SetVrModule(status) => {
                let state = match status {
                    VrStatus::Idle => proto::MODULE_IDLE,
                    VrStatus::Running => proto::VR_RUNNING,
                };
                (
                    VR_MODULE_STATUS,
                    0,
                    proto::module_status(proto::VR_MODULE, state),
                    AfterWrite::ReportModule(state),
                )
            }
            VrInit { rate, channels } => (
                VR_INIT,
                0,
                proto::media_init(rate, channels),
                AfterWrite::Finish,
            ),
            VrData { timestamp_ms, data } => (VR_DATA, timestamp_ms, data, AfterWrite::Finish),
            VrStop => (VR_STOP, 0, vec![], AfterWrite::Finish),
        };
        Pending::start(&mut self.writer, reply, service, timestamp_ms, &body, after)
            .await
            .map(Some)
    }

    pub(super) async fn audio_written(&mut self, write: Pending) -> Result<Option<Pending>> {
        match write.after {
            AfterWrite::Mic(on) => self.mic_recording = on,
            AfterWrite::ReportModule(state) => {
                let body = proto::module_status(proto::VR_MODULE, state);
                let next = Pending::start(
                    &mut self.writer,
                    write.reply,
                    MODULE_STATUS,
                    0,
                    &body,
                    AfterWrite::Finish,
                )
                .await?;
                // Any snapshot queued now follows this status in the CMD FIFO.
                // Keep the receipt pending until the second write succeeds.
                self.vr_module = state;
                return Ok(Some(next));
            }
            AfterWrite::Finish => {}
        }
        finish(write.reply, Ok(()));
        Ok(None)
    }
}
