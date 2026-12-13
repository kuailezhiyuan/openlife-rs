use openlife_md::{InputEvent, Point, SessionBehavior, SessionEvent::ChannelId, TouchAction};
use openlife_profiles::ProfileBehavior;
use std::time::{Duration, Instant};

fn touch(action: i32, x: i32) -> InputEvent {
    InputEvent::Action {
        touch: TouchAction { action, x, y: 47 },
        second: None,
    }
}

#[test]
fn only_filter_held_single_down_within_the_original_window() {
    let mut behavior = ProfileBehavior::new(Default::default());
    let now = Instant::now();
    let down = touch(0, 247);
    let honda = ChannelId(Some("20772104".into()));
    assert!(behavior.accept_input(now, &down));
    assert!(behavior.accept_input(now, &down));
    behavior.on_event(now, honda.clone());
    assert!(behavior.accept_input(now, &down));
    behavior.on_event(now, honda.clone());
    assert!(!behavior.accept_input(now + Duration::from_millis(150), &down));
    let later = now + Duration::from_millis(151);
    assert!(behavior.accept_input(later, &down));
    assert!(behavior.accept_input(later, &touch(0, 248)));
    assert!(behavior.accept_input(later, &down));
    assert!(behavior.accept_input(later, &InputEvent::Key(34)));
    assert!(behavior.accept_input(later, &touch(2, 248)));
    for release in [
        touch(1, 248),
        touch(1, 247),
        touch(3, 247),
        InputEvent::Action {
            touch: TouchAction {
                action: 0,
                x: 247,
                y: 47,
            },
            second: Some(Point { x: 48, y: 73 }),
        },
    ] {
        assert!(behavior.accept_input(later, &release));
        assert!(behavior.accept_input(later, &down));
    }
    behavior.on_event(later, ChannelId(None));
    assert!(behavior.accept_input(later, &down));
    behavior.on_event(later, honda);
    assert!(behavior.accept_input(later, &down));
}
