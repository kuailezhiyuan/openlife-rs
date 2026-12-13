//! Optional profiles for OpenLife MD. The matcher resolves static media
//! overrides. Hosts can instantiate a separate [navigation controller](policies::navigation::NavigationPolicy)
//! for each connection whose profile enables it.

mod driver;
mod matcher;
pub mod policies;
mod profile;
mod profiles;

pub use driver::{NavigationDriver, NavigationHandle, NavigationInput};
pub use matcher::{MatchError, Matcher};
pub use profile::{NavigationConfig, Profile, ProfileId, Rule};
