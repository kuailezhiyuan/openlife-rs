//! Session limits supplied by the application. Each update is a full snapshot.
use openlife_proto::MAX_ARTWORK;
use serde::{Deserialize, Serialize};

/// Effective limits for a single mobile-device session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "PolicyPatch")]
pub struct Policy {
    /// Maximum cover size in bytes. Zero disables nonempty artwork.
    pub max_artwork_bytes: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            max_artwork_bytes: MAX_ARTWORK,
        }
    }
}

/// A missing or null field inherits the value from the layer below.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PolicyPatch {
    pub max_artwork_bytes: Option<usize>,
}

impl Policy {
    /// Resolve both layers afresh so removing an override restores its default.
    pub fn resolve(host: PolicyPatch, runtime: PolicyPatch) -> Self {
        Self {
            max_artwork_bytes: runtime
                .max_artwork_bytes
                .or(host.max_artwork_bytes)
                .unwrap_or_else(|| Self::default().max_artwork_bytes)
                .min(MAX_ARTWORK),
        }
    }
}

impl From<PolicyPatch> for Policy {
    fn from(patch: PolicyPatch) -> Self {
        Self::resolve(patch, PolicyPatch::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_inherit_and_revert_without_retaining_overrides() {
        let empty = PolicyPatch::default();
        let host = PolicyPatch {
            max_artwork_bytes: Some(512),
        };
        let disabled = PolicyPatch {
            max_artwork_bytes: Some(0),
        };
        assert_eq!(Policy::default().max_artwork_bytes, MAX_ARTWORK);
        assert_eq!(Policy::resolve(empty, empty), Policy::default());
        assert_eq!(Policy::resolve(host, disabled).max_artwork_bytes, 0);
        assert_eq!(Policy::resolve(host, empty).max_artwork_bytes, 512);
        assert_eq!(Policy::resolve(disabled, host).max_artwork_bytes, 512);
    }

    #[test]
    fn both_layers_are_bounded_by_the_protocol_budget() {
        let huge = PolicyPatch {
            max_artwork_bytes: Some(usize::MAX),
        };
        let empty = PolicyPatch::default();
        assert_eq!(Policy::resolve(huge, empty).max_artwork_bytes, MAX_ARTWORK);
        assert_eq!(Policy::resolve(empty, huge).max_artwork_bytes, MAX_ARTWORK);
    }

    #[test]
    fn json_distinguishes_inheritance_from_zero() {
        for json in ["{}", r#"{"max_artwork_bytes":null}"#] {
            assert_eq!(
                serde_json::from_str::<PolicyPatch>(json).unwrap(),
                PolicyPatch::default()
            );
        }
        let patch: PolicyPatch = serde_json::from_str(r#"{"max_artwork_bytes":0}"#).unwrap();
        assert_eq!(patch.max_artwork_bytes, Some(0));
        assert_eq!(serde_json::to_value(patch).unwrap()["max_artwork_bytes"], 0);
        let policy: Policy = serde_json::from_str(r#"{"max_artwork_bytes":99999}"#).unwrap();
        assert_eq!(policy.max_artwork_bytes, MAX_ARTWORK);
        assert!(serde_json::from_str::<PolicyPatch>(r#"{"max_artwork_bytes":-1}"#).is_err());
    }
}
