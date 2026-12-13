use openlife_proto::{subscription::*, Subscription};
#[test]
fn optional_values_and_order_are_preserved() {
    let wire = [8, 2, 18, 2, 8, 9, 18, 6, 8, 2, 16, 0, 24, 0];
    let entries = decode(&wire).unwrap();
    assert_eq!(
        entries,
        [
            Subscription {
                module: 9,
                supported: None,
                frequency: None
            },
            Subscription {
                module: MEDIA,
                supported: Some(false),
                frequency: Some(0)
            }
        ]
    );
    assert_eq!(encode(&entries), wire);
}
#[test]
fn reject_partial_lists() {
    for wire in [
        &[8, 2, 18, 2, 8, 0][..],
        &[8, 1, 18, 0],
        &[8, 0, 18, 2, 8, 1],
        &[8, 1, 18, 2, 8, 1, 128],
    ] {
        assert!(decode(wire).is_none());
    }
}
