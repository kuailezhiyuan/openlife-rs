//! Optional head-unit profiles for the mobile-device policy callback.
//! Each lookup combines one profile with the host patch. The MD session
//! applies runtime updates and protocol limits.

mod matcher;
mod profile;
mod profiles;

pub use matcher::{MatchError, Matcher};
pub use profile::{Profile, ProfileId, Rule};
