use openlife_md::{Override, PolicyPatch};
use openlife_quirks::{MatchError, Matcher, Profile, Rule};

fn profile(id: &str, rules: Vec<Rule>) -> Profile {
    Profile::new(id, format!("Test HU {id}")).with_rules(rules)
}

#[test]
fn builtins_are_exact_only() {
    let matcher = Matcher::default();
    assert_eq!(matcher.profiles().len(), 2);

    let honda = matcher.matched(Some("20772104")).unwrap();
    assert_eq!(honda.id, "honda-20772104");
    assert_eq!(
        honda.policy,
        PolicyPatch::new()
            .with_max_artwork_bytes(0)
            .with_max_title_bytes(Override::Set(255))
            .with_max_artist_bytes(Override::Set(255))
    );
    let mazda = matcher.matched(Some("20622111")).unwrap();
    assert_eq!(mazda.id, "mazda-20622111");
    assert_eq!(
        mazda.policy,
        PolicyPatch::new().with_max_artwork_bytes(12_000)
    );

    for channel in [
        None,
        Some(""),
        Some("207721040"),
        Some("206221110"),
        Some("2077210"),
    ] {
        assert_eq!(matcher.matched(channel), None);
    }
}

#[test]
fn exact_then_longest_prefix_regardless_of_registration_order() {
    let short = profile("short", vec![Rule::Prefix("demo".into())]);
    let long = profile("long", vec![Rule::Prefix("demo-1".into())]);
    let exact = profile("exact", vec![Rule::Exact("demo-1".into())]);
    for profiles in [
        [short.clone(), long.clone(), exact.clone()],
        [exact, long, short],
    ] {
        let mut matcher = Matcher::empty();
        for p in profiles {
            matcher.register(p).unwrap();
        }
        for (channel, expected) in [
            ("demo-1", "exact"),
            ("demo-10", "long"),
            ("demo-2", "short"),
        ] {
            assert_eq!(matcher.matched(Some(channel)).unwrap().id, expected);
        }
        assert_eq!(matcher.matched(Some("pre-demo")), None);
    }
}

#[test]
fn manual_selection_survives_unknown_ids_and_can_be_cleared() {
    let mut matcher = Matcher::default();
    matcher.register(profile("custom", vec![])).unwrap();
    matcher.set_manual(Some("custom")).unwrap();
    assert_eq!(
        matcher.set_manual(Some("missing")),
        Err(MatchError::UnknownProfile("missing".into()))
    );
    for channel in [None, Some("20772104"), Some("unknown")] {
        assert_eq!(matcher.matched(channel).unwrap().id, "custom");
    }
    assert_eq!(
        matcher.resolve_patch(Some("20772104"), PolicyPatch::new()),
        PolicyPatch::new()
    );
    matcher.set_manual(None).unwrap();
    assert_eq!(matcher.matched(None), None);
    assert_eq!(
        matcher.matched(Some("20772104")).unwrap().id,
        "honda-20772104"
    );
}

#[test]
fn rejected_registrations_leave_the_registry_unchanged() {
    let mut matcher = Matcher::empty();
    let exact = Rule::Exact("demo".into());
    let prefix = Rule::Prefix("test".into());
    let original = profile("first", vec![exact.clone(), prefix.clone()]);
    matcher.register(original.clone()).unwrap();
    assert_eq!(
        matcher.register(profile("first", vec![])),
        Err(MatchError::DuplicateId("first".into()))
    );
    assert_eq!(
        matcher.register(profile("second", vec![Rule::Prefix(String::new())])),
        Err(MatchError::EmptyPrefix)
    );
    for (rule, error) in [
        (exact, MatchError::DuplicateChannel("demo".into())),
        (prefix, MatchError::DuplicatePrefix("test".into())),
    ] {
        let fresh = Rule::Exact("fresh".into());
        assert_eq!(
            matcher.register(profile("second", vec![fresh, rule.clone()])),
            Err(error)
        );
        assert_eq!(matcher.matched(Some("fresh")), None);
        assert!(Matcher::empty()
            .register(profile("both", vec![rule.clone(), rule]))
            .is_err());
    }
    assert_eq!(matcher.profiles(), &[original]);
}

#[test]
fn serde_preserves_custom_rules_and_sparse_policy() {
    let json = serde_json::json!({
        "id": "demo", "name": "Demo HU",
        "rules": [{"exact": "example"}, {"prefix": "demo-"}],
        "policy": {"max_title_bytes": null, "max_artist_bytes": 0}
    });
    let profile: Profile = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&profile).unwrap(), json);
    let mut matcher = Matcher::default();
    matcher.register(profile).unwrap();
    for channel in ["demo-1", "example"] {
        assert_eq!(
            matcher.resolve_patch(Some(channel), PolicyPatch::new()),
            PolicyPatch::new()
                .with_max_title_bytes(Override::Disabled)
                .with_max_artist_bytes(Override::Set(0))
        );
    }
}

#[test]
fn navigation_settings_round_trip_without_session_state() {
    use openlife_quirks::NavigationConfig;
    let config = NavigationConfig {
        retrigger_on_new_route: true,
        stale_subscription_timeout_ms: 1_500,
    };
    let matcher = Matcher::default();
    let honda = matcher.matched(Some("20772104")).unwrap();
    assert_eq!(honda.navigation, Some(config));
    let encoded = serde_json::to_value(honda).unwrap();
    assert_eq!(
        encoded["navigation"],
        serde_json::json!({
            "retrigger_on_new_route": true,
            "stale_subscription_timeout_ms": 1500
        })
    );
    assert_eq!(serde_json::from_value::<Profile>(encoded).unwrap(), *honda);
    let custom = Profile::new("demo", "Demo");
    assert_eq!(custom.navigation, None);
    assert_eq!(custom.with_navigation(config).navigation, Some(config));
}

#[test]
fn video_recovery_is_opt_in_and_serializes_only_static_timings() {
    use openlife_quirks::VideoRecoveryConfig;
    let matcher = Matcher::default();
    let honda = matcher.matched(Some("20772104")).unwrap();
    assert_eq!(honda.video_recovery, VideoRecoveryConfig::new(2000, 1500));
    let json = serde_json::to_value(honda).unwrap();
    assert_eq!(
        json["video_recovery"],
        serde_json::json!({
            "refresh_after_ms": 2000,
            "min_request_interval_ms": 1500
        })
    );
    assert_eq!(serde_json::from_value::<Profile>(json).unwrap(), *honda);
    for channel in [None, Some("20622111"), Some("207721040"), Some("unknown")] {
        assert!(matcher
            .matched(channel)
            .and_then(|p| p.video_recovery)
            .is_none());
    }
    let custom = Profile::new("custom", "Custom");
    assert!(serde_json::to_value(&custom)
        .unwrap()
        .get("video_recovery")
        .is_none());
    let config = VideoRecoveryConfig::new(900, 300).unwrap();
    assert_eq!(
        custom.with_video_recovery(config).video_recovery,
        Some(config)
    );
}

#[test]
fn zero_video_intervals_cannot_create_an_immediate_retry_loop() {
    use openlife_quirks::VideoRecoveryConfig;
    for (refresh, retry) in [(0, 10), (10, 0)] {
        assert!(VideoRecoveryConfig::new(refresh, retry).is_none());
        assert!(
            serde_json::from_value::<VideoRecoveryConfig>(serde_json::json!({
                "refresh_after_ms": refresh,
                "min_request_interval_ms": retry
            }))
            .is_err()
        );
    }
}
