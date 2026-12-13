//! CarLife mobile-device sessions. Use [session::run_transport] with an
//! existing connection and [Ports] to connect the application. On Linux,
//! the default `functionfs` feature also provides the gadget-owning `Md`.
pub mod channels;
pub mod link;
pub mod machine;
pub mod outlet;
pub mod policy;
pub mod report;

#[cfg(all(target_os = "linux", feature = "functionfs"))]
mod functionfs;
mod gps;
mod ports;
pub mod session;

#[cfg(all(target_os = "linux", feature = "functionfs"))]
pub use functionfs::Md;
pub use openlife_proto::*;
pub use outlet::{VideoAdmission, VideoQueueSnapshot};
pub use policy::{Override, Policy, PolicyPatch};
pub use ports::Ports;
pub use session::audio::{AudioCommand, AudioControl, AudioMode, AudioReceipt, VrStatus};
pub use session::navigation::{
    NavigationCommand, NavigationCommit, NavigationControl, NavigationModuleReceipt,
    NavigationPermit, NavigationReceipt, NavigationResult, NavigationStatus,
    NavigationSubscription,
};
pub use session::tts::{TtsEvent, TtsMode};
pub use session::video::{KeyframeHandling, KeyframeReason, VideoControl, VideoEvent, VideoState};
