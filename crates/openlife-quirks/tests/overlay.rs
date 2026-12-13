use openlife_md::{Override, Policy, PolicyPatch};
use openlife_quirks::Matcher;

#[test]
fn withdrawing_each_layer_restores_the_next_limit() {
    let matcher = Matcher::default();
    let channel = Some("20772104");
    let empty = PolicyPatch::new();
    let host = empty
        .with_max_artwork_bytes(512)
        .with_max_artist_bytes(Override::Set(64));
    let runtime = empty
        .with_max_artwork_bytes(1024)
        .with_max_title_bytes(Override::Disabled);
    let resolve =
        |channel, host, runtime| Policy::resolve(matcher.resolve_patch(channel, host), runtime);

    let honda = Policy::default()
        .with_max_artwork_bytes(0)
        .with_max_title_bytes(Some(255))
        .with_max_artist_bytes(Some(255));
    let hosted = honda
        .with_max_artwork_bytes(512)
        .with_max_artist_bytes(Some(64));
    assert_eq!(
        resolve(channel, host, runtime),
        hosted
            .with_max_artwork_bytes(1024)
            .with_max_title_bytes(None)
    );
    assert_eq!(resolve(channel, host, empty), hosted);
    assert_eq!(resolve(channel, empty, empty), honda);
    assert_eq!(
        resolve(Some("20622111"), empty, empty),
        Policy::default().with_max_artwork_bytes(12_000)
    );
    assert_eq!(resolve(None, empty, empty), Policy::default());
}

#[test]
fn unmatched_channels_keep_the_host_patch_unresolved() {
    let matcher = Matcher::default();
    let host = PolicyPatch::new()
        .with_max_artwork_bytes(usize::MAX)
        .with_max_title_bytes(Override::Disabled);
    for channel in [None, Some("unknown")] {
        let patch = matcher.resolve_patch(channel, host);
        assert_eq!(patch, host);
        assert_eq!(
            Policy::resolve(patch, PolicyPatch::new()),
            Policy::default()
        );
    }
}
