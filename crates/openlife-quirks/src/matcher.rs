use crate::{profiles, Profile, ProfileId, Rule};
use openlife_md::PolicyPatch;
use std::{collections::HashSet, fmt};

#[derive(Debug, PartialEq, Eq)]
pub enum MatchError {
    EmptyPrefix,
    DuplicateId(ProfileId),
    DuplicateChannel(String),
    DuplicatePrefix(String),
    UnknownProfile(ProfileId),
}

impl fmt::Display for MatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPrefix => f.write_str("channel prefix cannot be empty"),
            Self::DuplicateId(id) => write!(f, "duplicate profile ID {id:?}"),
            Self::DuplicateChannel(channel) => write!(f, "duplicate channel {channel:?}"),
            Self::DuplicatePrefix(prefix) => write!(f, "duplicate channel prefix {prefix:?}"),
            Self::UnknownProfile(id) => write!(f, "unknown profile ID {id:?}"),
        }
    }
}

impl std::error::Error for MatchError {}

/// A registry and optional manual selection. Channel lookups have no side effects.
#[derive(Clone, Debug)]
pub struct Matcher {
    profiles: Vec<Profile>,
    manual: Option<usize>,
}

impl Default for Matcher {
    fn default() -> Self {
        let mut matcher = Self::empty();
        for profile in profiles::builtins() {
            matcher.register(profile).expect("invalid built-in profile");
        }
        matcher
    }
}

impl Matcher {
    /// Start without the built-in profiles.
    pub fn empty() -> Self {
        Self {
            profiles: Vec::new(),
            manual: None,
        }
    }

    pub fn profiles(&self) -> &[Profile] {
        &self.profiles
    }

    /// Reject conflicting rules before adding any part of the profile.
    pub fn register(&mut self, profile: Profile) -> Result<(), MatchError> {
        if self.profiles.iter().any(|p| p.id == profile.id) {
            return Err(MatchError::DuplicateId(profile.id));
        }

        let mut seen: HashSet<_> = self.profiles.iter().flat_map(|p| &p.rules).collect();
        for rule in &profile.rules {
            if matches!(rule, Rule::Prefix(prefix) if prefix.is_empty()) {
                return Err(MatchError::EmptyPrefix);
            }
            if !seen.insert(rule) {
                return Err(match rule {
                    Rule::Exact(channel) => MatchError::DuplicateChannel(channel.clone()),
                    Rule::Prefix(prefix) => MatchError::DuplicatePrefix(prefix.clone()),
                });
            }
        }
        self.profiles.push(profile);
        Ok(())
    }

    /// Pin a profile by ID, or pass `None` to restore automatic matching.
    pub fn set_manual(&mut self, id: Option<&str>) -> Result<(), MatchError> {
        self.manual = match id {
            Some(id) => Some(
                self.profiles
                    .iter()
                    .position(|p| p.id == id)
                    .ok_or_else(|| MatchError::UnknownProfile(id.into()))?,
            ),
            None => None,
        };
        Ok(())
    }

    /// Prefer manual selection, then exact channel, then the longest prefix.
    pub fn matched(&self, channel: Option<&str>) -> Option<&Profile> {
        if let Some(index) = self.manual {
            return Some(&self.profiles[index]);
        }

        let channel = channel?;
        let mut longest = 0;
        let mut best = None;
        for profile in &self.profiles {
            for rule in &profile.rules {
                match rule {
                    Rule::Exact(id) if channel == id => return Some(profile),
                    Rule::Prefix(prefix)
                        if prefix.len() > longest && channel.starts_with(prefix) =>
                    {
                        longest = prefix.len();
                        best = Some(profile);
                    }
                    _ => {}
                }
            }
        }
        best
    }

    /// Host overrides take precedence over the selected profile, field by field.
    pub fn resolve_patch(&self, channel: Option<&str>, host_patch: PolicyPatch) -> PolicyPatch {
        self.matched(channel)
            .map_or(host_patch, |profile| profile.policy.overlay(host_patch))
    }
}
