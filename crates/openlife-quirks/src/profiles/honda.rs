use crate::{Profile, Rule};
use openlife_md::{Override, PolicyPatch};

pub(super) fn profile() -> Profile {
    Profile {
        id: "honda-20772104".into(),
        name: "Honda Civic (20772104)".into(),
        rules: vec![Rule::Exact("20772104".into())],
        policy: PolicyPatch::new()
            .with_max_artwork_bytes(0)
            .with_max_title_bytes(Override::Set(255))
            .with_max_artist_bytes(Override::Set(255)),
    }
}
