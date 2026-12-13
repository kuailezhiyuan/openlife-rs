use crate::{Profile, Rule};
use openlife_md::PolicyPatch;

pub(super) fn profile() -> Profile {
    Profile {
        id: "mazda-20622111".into(),
        name: "Mazda (20622111)".into(),
        rules: vec![Rule::Exact("20622111".into())],
        // HeadSwap c531d545, docs/adr/0009-usb-write-chunking-16k.md (MEDIA_INFO).
        policy: PolicyPatch::new().with_max_artwork_bytes(12_000),
    }
}
