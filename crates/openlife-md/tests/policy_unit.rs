use openlife_md::{Override, Policy, PolicyPatch, MAX_ARTWORK};

#[test]
fn snapshots_inherit_and_revert_without_retaining_overrides() {
    let empty = PolicyPatch::default();
    let host = PolicyPatch::new().with_max_artwork_bytes(512);
    let disabled = PolicyPatch::new().with_max_artwork_bytes(0);
    assert_eq!(Policy::default().max_artwork_bytes, MAX_ARTWORK);
    assert_eq!(Policy::resolve(empty, empty), Policy::default());
    assert_eq!(Policy::resolve(host, disabled).max_artwork_bytes, 0);
    assert_eq!(Policy::resolve(host, empty).max_artwork_bytes, 512);
    assert_eq!(Policy::resolve(disabled, host).max_artwork_bytes, 512);
}

#[test]
fn both_layers_are_bounded_by_the_protocol_budget() {
    let huge = PolicyPatch::new().with_max_artwork_bytes(usize::MAX);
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

#[test]
fn text_overrides_round_trip_as_omitted_null_or_integer() {
    use serde_json::json;
    for (value, state) in [
        (json!({}), Override::Inherit),
        (json!({"max_title_bytes": null}), Override::Disabled),
        (json!({"max_title_bytes": 0}), Override::Set(0)),
        (json!({"max_title_bytes": 255}), Override::Set(255)),
    ] {
        let patch: PolicyPatch = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(patch.max_title_bytes, state);
        assert_eq!(patch.max_artist_bytes, Override::Inherit);
        assert_eq!(serde_json::to_value(patch).unwrap(), value);
    }
    let patch = PolicyPatch::new().with_max_artist_bytes(Override::Disabled);
    assert_eq!(
        serde_json::to_value(patch).unwrap(),
        json!({"max_artist_bytes":null})
    );
    let policy = Policy::new()
        .with_max_title_bytes(Some(0))
        .with_max_artist_bytes(None);
    let json = serde_json::to_value(policy).unwrap();
    assert_eq!(serde_json::from_value::<Policy>(json).unwrap(), policy);
}

#[test]
fn disabling_one_limit_does_not_remove_other_fields() {
    let host = PolicyPatch::new()
        .with_max_title_bytes(Override::Set(9))
        .with_max_artist_bytes(Override::Set(3));
    let reset = PolicyPatch::new().with_max_title_bytes(Override::Disabled);
    let runtime = host.overlay(reset);
    assert_eq!(runtime.max_title_bytes, Override::Disabled);
    assert_eq!(
        Policy::resolve(host, reset),
        Policy::new().with_max_artist_bytes(Some(3))
    );
    assert_eq!(
        Policy::resolve(host, PolicyPatch::new()).max_title_bytes,
        Some(9)
    );
}
