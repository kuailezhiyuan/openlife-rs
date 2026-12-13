use crate::{NavigationConfig, Profile, Rule};
use openlife_md::{Override, PolicyPatch};

pub(super) fn profile() -> Profile {
    Profile::new("honda-20772104", "Honda Civic (20772104)")
        .with_rules(vec![Rule::Exact("20772104".into())])
        .with_policy(
            PolicyPatch::new()
                .with_max_artwork_bytes(0)
                .with_max_title_bytes(Override::Set(255))
                .with_max_artist_bytes(Override::Set(255)),
        )
        .with_navigation(NavigationConfig {
            retrigger_on_new_route: true,
            stale_subscription_timeout_ms: 1_500,
        })
}
