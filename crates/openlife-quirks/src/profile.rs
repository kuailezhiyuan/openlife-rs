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

/// Static settings only. Each connection owns its own navigation state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavigationConfig {
    /// If the module is already running, announce Idle before a new route.
    pub retrigger_on_new_route: bool,
    /// Maximum wait for a fresh START while an old subscription remains active.
    pub stale_subscription_timeout_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Profile {
    pub id: ProfileId,
    pub name: String,
    /// A profile with no channel rules is available for manual selection only.
    #[serde(default)]
    pub rules: Vec<Rule>,
    pub policy: PolicyPatch,
    /// None leaves navigation entirely under host control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub navigation: Option<NavigationConfig>,
}

impl Profile {
    /// A manual-only profile with no overrides.
    pub fn new(id: impl Into<ProfileId>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            rules: Vec::new(),
            policy: PolicyPatch::new(),
            navigation: None,
        }
    }

    pub fn with_rules(mut self, rules: Vec<Rule>) -> Self {
        self.rules = rules;
        self
    }

    pub fn with_policy(mut self, policy: PolicyPatch) -> Self {
        self.policy = policy;
        self
    }

    pub fn with_navigation(mut self, config: NavigationConfig) -> Self {
        self.navigation = Some(config);
        self
    }
}
