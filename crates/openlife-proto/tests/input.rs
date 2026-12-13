use openlife_proto::{InputEvent, ModuleControl, PackedTouch, Point};

#[test]
fn action_preserves_explicit_origin_and_rejects_partial_pairs() {
    let bytes = [8, 2, 16, 5, 24, 7, 32, 0, 40, 0];
    let event = InputEvent::decode(0x68001, &bytes).unwrap();
    assert!(matches!(
        event,
        InputEvent::Action {
            second: Some(Point { x: 0, y: 0 }),
            ..
        }
    ));
    assert_eq!(event.encode(), bytes);
    assert!(InputEvent::decode(0x68001, &bytes[..8]).is_none());
    assert!(matches!(
        InputEvent::decode(0x68001, &bytes[..6]),
        Some(InputEvent::Action { second: None, .. })
    ));
}
#[test]
fn coordinate_message_ids_remain_distinct() {
    for id in [2, 3, 4, 5, 6, 7, 10, 11, 12, 13] {
        let wire = [8, 10, 16, 20, 24, 30, 32, 40];
        let event = InputEvent::decode(0x68000 + id, &wire).unwrap();
        assert_eq!(event.service_type(), 0x68000 + id);
        assert_eq!(event.encode(), wire);
    }
}
#[test]
fn packed_records_preserve_pointer_ids_and_action_index() {
    let wire = [0, 0, 1, 5, 7, 1, 2, 3, 4, 31, 0, 0, 255, 255];
    let event = InputEvent::decode(0x6800e, &wire).unwrap();
    assert_eq!(event.encode(), wire);
    let InputEvent::Packed(p) = event else {
        panic!()
    };
    assert_eq!(p.action(), 261);
    assert_eq!(p.points()[0].x, 258);
    assert_eq!(p.points()[1].y, 65535);
    for (at, value) in [(2, 2), (3, 2), (9, 7), (4, 32), (3, 4)] {
        let mut bad = wire;
        bad[at] = value;
        assert!(PackedTouch::decode(&bad).is_none());
    }
    assert!(PackedTouch::decode(&wire[..13]).is_none());
    let mut ten = vec![0, 0, 0, 2];
    for id in 0..10 {
        ten.extend([id, 0, 1, 0, 2]);
    }
    assert_eq!(PackedTouch::decode(&ten).unwrap().encode(), ten);
    ten.extend([10, 0, 1, 0, 2]);
    assert!(PackedTouch::decode(&ten).is_none());
}
#[test]
fn voice_keys_and_control_are_independent() {
    for (code, start) in [(33, true), (34, false)] {
        let event = InputEvent::decode(0x68008, &[8, code]).unwrap();
        assert_eq!(event.voice_key(), Some(start));
        assert_eq!(event.encode(), [8, code]);
    }
    let control = ModuleControl::decode(&[8, 4, 16, 1]).unwrap();
    assert_eq!(
        control,
        ModuleControl {
            module: 4,
            state: 1
        }
    );
    assert_eq!(control.encode(), [8, 4, 16, 1]);
    assert!(ModuleControl::decode(&[8, 4]).is_none());
}
