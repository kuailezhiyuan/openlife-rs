use crate::{Profile, Rule};
use openlife_md::PolicyPatch;

pub(super) fn profile() -> Profile {
    Profile::new("mazda-20622111", "Mazda (20622111)")
        .with_rules(vec![Rule::Exact("20622111".into())])
        // HeadSwap c531d545, docs/adr/0009-usb-write-chunking-16k.md (MEDIA_INFO).
        .with_policy(PolicyPatch::new().with_max_artwork_bytes(12_000))
}
