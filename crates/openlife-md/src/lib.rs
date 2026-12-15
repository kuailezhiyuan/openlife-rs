//! CarLife mobile-device sessions. Use [session::run_transport] with an
//! existing connection and [Ports] to connect the application. On Linux,
//! the default `functionfs` feature also provides the gadget-owning `Md`.
pub mod channels;
pub mod link;
pub mod machine;
pub mod outlet;
pub mod report;

#[cfg(all(target_os = "linux", feature = "functionfs"))]
mod functionfs;
mod gps;
mod panel;
mod ports;
pub mod session;

#[cfg(all(target_os = "linux", feature = "functionfs"))]
pub use functionfs::Md;
pub use link::{SessionState, Subscriptions};
pub use openlife_proto::*;
pub use outlet::{VideoAdmission, VideoQueueLimits, VideoQueueSnapshot};
pub use panel::{Contact, PanelInput, TouchEvent, TouchPhase};
pub use ports::Ports;
pub use session::audio::{AssistantCommand, AudioCommand, VrStatus};
pub use session::behavior::{
    HostCommand, HostNavigation, KeyframeReason, NavigationStatus, RouteId, SessionAction,
    SessionBehavior, SessionEvent, SessionHandle, StandardBehavior, VideoEncoderState,
};
pub use session::call::{CallCommand, CallMode};
pub use session::handshake::{HandshakeEvent, HandshakeStep};
pub use session::video::VideoRecovery;
