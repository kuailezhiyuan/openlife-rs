//! CarLife control input. See 674809/carlife f9522db3, CommonParams.java,
//! TouchListenerManager.java and CarlifeTouch{Action,SinglePoint}Proto.proto.
mod packed;
use crate::{
    proto::{put_int, Reader, TouchAction},
    service::*,
};
pub use packed::{PackedTouch, Pointer};

pub const KEY_HOME: i32 = 0x0000_0001;
pub const KEY_PHONE_CALL: i32 = 0x0000_0002;
pub const KEY_PHONE_END: i32 = 0x0000_0003;
pub const KEY_SELECTOR_NEXT: i32 = 0x0000_0006;
pub const KEY_SELECTOR_PREVIOUS: i32 = 0x0000_0007;
pub const KEY_BACK: i32 = 0x0000_000E;
pub const KEY_SEEK_SUB: i32 = 0x0000_000F;
pub const KEY_SEEK_ADD: i32 = 0x0000_0010;
pub const KEY_MUTE: i32 = 0x0000_0013;
pub const KEY_OK: i32 = 0x0000_0014;
pub const KEY_MOVE_LEFT: i32 = 0x0000_0015;
pub const KEY_MOVE_RIGHT: i32 = 0x0000_0016;
pub const KEY_MOVE_UP: i32 = 0x0000_0017;
pub const KEY_MOVE_DOWN: i32 = 0x0000_0018;
pub const KEY_MAIN: i32 = 0x0000_001E;
pub const KEY_MEDIA_START: i32 = 0x0000_001F;
pub const KEY_MEDIA_STOP: i32 = 0x0000_0020;
pub const KEY_VR_START: i32 = 0x0000_0021;

pub const KEY_VR_STOP: i32 = 0x22;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointAction {
    Begin,
    Down,
    Up,
    Move,
    Click,
    DoubleClick,
    LongPress,
    PointerDown,
    PointerUp,
    OtherPointerUp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Point {
    fn optional(fields: &Reader<'_>, at: u32) -> Option<Option<Self>> {
        match (fields.int(at), fields.int(at + 1)) {
            (None, None) => Some(None),
            (Some(x), Some(y)) => Some(Some(Self { x, y })),
            _ => None,
        }
    }

    fn write(self, body: &mut Vec<u8>, at: u32) {
        put_int(body, at, self.x);
        put_int(body, at + 1, self.y);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    Action {
        touch: TouchAction,
        second: Option<Point>,
    },
    Point {
        action: PointAction,
        first: Point,
        second: Option<Point>,
    },
    Packed(PackedTouch),
    Key(i32),
}

impl InputEvent {
    pub fn decode(service: u32, body: &[u8]) -> Option<Self> {
        if service == TOUCH_MULTI {
            return PackedTouch::decode(body).map(Self::Packed);
        }
        let fields = Reader::parse(body)?;
        let action = match service {
            TOUCH_ACTION => {
                return Some(Self::Action {
                    touch: TouchAction {
                        action: fields.int(1)?,
                        x: fields.int(2)?,
                        y: fields.int(3)?,
                    },
                    second: Point::optional(&fields, 4)?,
                })
            }
            TOUCH_HARD_KEY => return Some(Self::Key(fields.int(1)?)),
            TOUCH_ACTION_BEGIN => PointAction::Begin,
            TOUCH_ACTION_DOWN => PointAction::Down,
            TOUCH_ACTION_UP => PointAction::Up,
            TOUCH_ACTION_MOVE => PointAction::Move,
            TOUCH_SINGLE_CLICK => PointAction::Click,
            TOUCH_DOUBLE_CLICK => PointAction::DoubleClick,
            TOUCH_POINTER_DOWN => PointAction::PointerDown,
            TOUCH_POINTER_UP => PointAction::PointerUp,
            TOUCH_OTHER_POINTER_UP => PointAction::OtherPointerUp,
            TOUCH_LONG_PRESS => PointAction::LongPress,
            _ => return None,
        };
        Some(Self::Point {
            action,
            first: Point {
                x: fields.int(1)?,
                y: fields.int(2)?,
            },
            second: Point::optional(&fields, 3)?,
        })
    }

    pub fn service_type(&self) -> u32 {
        match self {
            Self::Key(_) => TOUCH_HARD_KEY,
            Self::Packed(_) => TOUCH_MULTI,
            Self::Action { .. } => TOUCH_ACTION,
            Self::Point { action, .. } => match action {
                PointAction::Begin => TOUCH_ACTION_BEGIN,
                PointAction::Down => TOUCH_ACTION_DOWN,
                PointAction::Up => TOUCH_ACTION_UP,
                PointAction::Move => TOUCH_ACTION_MOVE,
                PointAction::Click => TOUCH_SINGLE_CLICK,
                PointAction::DoubleClick => TOUCH_DOUBLE_CLICK,
                PointAction::PointerDown => TOUCH_POINTER_DOWN,
                PointAction::PointerUp => TOUCH_POINTER_UP,
                PointAction::OtherPointerUp => TOUCH_OTHER_POINTER_UP,
                PointAction::LongPress => TOUCH_LONG_PRESS,
            },
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut body = Vec::new();
        match *self {
            Self::Packed(ref p) => return p.encode(),
            Self::Action { touch, second } => {
                put_int(&mut body, 1, touch.action);
                put_int(&mut body, 2, touch.x);
                put_int(&mut body, 3, touch.y);
                if let Some(point) = second {
                    point.write(&mut body, 4);
                }
            }
            Self::Point { first, second, .. } => {
                first.write(&mut body, 1);
                if let Some(point) = second {
                    point.write(&mut body, 3);
                }
            }
            Self::Key(key) => put_int(&mut body, 1, key),
        }
        body
    }

    pub fn voice_key(&self) -> Option<bool> {
        match self {
            Self::Key(KEY_VR_START) => Some(true),
            Self::Key(KEY_VR_STOP) => Some(false),
            _ => None,
        }
    }
}
