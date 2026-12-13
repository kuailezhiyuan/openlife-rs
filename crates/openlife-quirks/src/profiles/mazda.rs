use crate::{Profile, Rule};
use openlife_md::PolicyPatch;

pub(super) fn profile() -> Profile {
    Profile::new("mazda-20622111", "Mazda (20622111)")
        .with_rules(vec![Rule::Exact("20622111".into())])
        // HeadSwap c531d545, ADR 0009. MEDIA_INFO artwork uses decimal bytes.
        // See SOURCES.md for the separate video limit and regression cases.
        .with_policy(PolicyPatch::new().with_max_artwork_bytes(12_000))
}
