use openlife_proto::{NextTurn, TurnDetail};

const BASE: [u8; 10] = [8, 2, 16, 7, 26, 0, 32, 40, 40, 9];
#[test]
fn field_six_is_selected_by_caller() {
    let time = [&BASE[..], &[48, 12]].concat();
    let icon = [&BASE[..], &[50, 2, 255, 0]].concat();
    let a = NextTurn::decode_time(&time).unwrap();
    let b = NextTurn::decode_icon(&icon).unwrap();
    assert_eq!(a.detail, TurnDetail::TimeSeconds(12));
    assert_eq!(b.detail, TurnDetail::Icon(vec![255, 0]));
    assert_eq!(a.encode(), time);
    assert_eq!(b.encode(), icon);
    assert!(NextTurn::decode_icon(&time).is_none());
    assert!(NextTurn::decode_time(&icon).is_none());
    for dual in [
        [&time[..], &icon[10..]].concat(),
        [&icon[..], &time[10..]].concat(),
    ] {
        assert_eq!(NextTurn::decode_time(&dual), Some(a.clone()));
        assert_eq!(NextTurn::decode_icon(&dual), Some(b.clone()));
    }
}
#[test]
fn required_fields_and_bounds() {
    for bad in [
        &BASE[..],
        &[8, 1, 16, 2, 32, 1, 40, 1, 48, 0],
        &[8, 1, 16, 2, 26, 1, 255, 32, 1, 40, 1, 48, 0],
    ] {
        assert!(NextTurn::decode_time(bad).is_none());
    }
    assert!(NextTurn::decode_icon(&[&BASE[..], &[50, 3, 1]].concat()).is_none());
}
