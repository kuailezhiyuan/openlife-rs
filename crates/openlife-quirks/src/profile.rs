use openlife_md::PolicyPatch;
use serde::{Deserialize, Serialize};

/// Stable identifier for a saved manual selection.
pub type ProfileId = String;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    Exact(String),
    Prefix(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub id: ProfileId,
    pub name: String,
    /// A profile with no channel rules is available for manual selection only.
    #[serde(default)]
    pub rules: Vec<Rule>,
    pub policy: PolicyPatch,
}
