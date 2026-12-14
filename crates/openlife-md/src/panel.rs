//! CatPlay P2L touch adapter, based on Carlife_on_box d9397d90 TouchFrame.java
//! and the official HU f9522db3 CarlifeTouch{Action,SinglePoint}Proto.proto.
use crate::{session::clamped, Command, InputEvent, Point, PointAction, TouchContact};
use anyhow::{bail, ensure, Context, Result};

/// Input after the session behavior has filtered the original report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelInput {
    Touch(TouchEvent),
    /// A physical voice key, true on press and false on release.
    VoiceKey(bool),
    /// Other mapped keys and semantic module controls.
    Command(Command),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    Move,
    #[default]
    Up,
    Cancel,
}

/// A stable pointer ID and its position in negotiated canvas pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Contact {
    pub id: u8,
    pub x: u16,
    pub y: u16,
    pub phase: TouchPhase,
}

impl Contact {
    pub fn pressed(self) -> bool {
        matches!(self.phase, TouchPhase::Down | TouchPhase::Move)
    }
}

/// One touch report, including contacts released in this report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TouchEvent {
    contacts: [Contact; 10],
    count: usize,
    // The original press sink completes taps at the last measured position.
    legacy_release: Option<(u16, u16)>,
}

impl TouchEvent {
    pub fn contacts(&self) -> &[Contact] {
        &self.contacts[..self.count]
    }

    fn find(&self, id: u8) -> Option<&Contact> {
        self.contacts().iter().find(|point| point.id == id)
    }

    fn push(&mut self, contact: Contact) {
        self.contacts[self.count] = contact;
        self.count += 1;
    }

    pub(crate) fn command(&self) -> Option<Command> {
        let mut slots = [TouchContact::default(); crate::press::TOUCH_SLOTS];
        let mut mapped = false;
        for contact in self.contacts() {
            if let Some(slot) = slots.get_mut(usize::from(contact.id)) {
                mapped = true;
                *slot = TouchContact {
                    down: contact.pressed(),
                    x: contact.x,
                    y: contact.y,
                };
            }
        }
        if let Some((x, y)) = self.legacy_release {
            (slots[0].x, slots[0].y) = (x, y);
        }
        mapped.then_some(Command::Touch(slots))
    }
}

#[derive(Default)]
pub(crate) struct TouchParser {
    // Legacy packets can omit IDs and the remaining finger's coordinates.
    active: TouchEvent,
    cancelled: bool,
}

impl TouchParser {
    pub(crate) fn cancel(&mut self) -> Option<TouchEvent> {
        if self.cancelled || self.active.count == 0 {
            return None;
        }
        self.cancelled = true;
        let mut event = self.active;
        for contact in &mut event.contacts[..event.count] {
            contact.phase = TouchPhase::Cancel;
        }
        Some(event)
    }

    pub(crate) fn map(
        &mut self,
        event: &InputEvent,
        canvas: (u32, u32),
    ) -> Result<Option<TouchEvent>> {
        let mut points = TouchEvent::default();
        let action = if let InputEvent::Packed(packet) = event {
            // PackedTouch already validates the action, index and up to ten unique IDs.
            for point in packet.points() {
                let (x, y) = clamped(point.x.into(), point.y.into(), canvas);
                points.push(Contact {
                    id: point.id,
                    x,
                    y,
                    phase: TouchPhase::Move,
                });
            }
            packet.action()
        } else {
            let (action, first, second) = match event {
                InputEvent::Action { touch, second } => (
                    touch.action as u32,
                    Point {
                        x: touch.x,
                        y: touch.y,
                    },
                    second,
                ),
                InputEvent::Point {
                    action,
                    first,
                    second,
                } => (
                    match action {
                        PointAction::Begin | PointAction::Down => 0,
                        PointAction::Up => 1,
                        PointAction::Move => 2,
                        PointAction::PointerDown => 0x105,
                        PointAction::PointerUp => 6,
                        PointAction::OtherPointerUp => 0x106,
                        // Discrete gestures do not describe a contact stream.
                        _ => return Ok(None),
                    },
                    *first,
                    second,
                ),
                InputEvent::Packed(_) | InputEvent::Key(_) => unreachable!(),
            };
            let index = (action >> 8) as usize;
            let mut ids = [0, 1];
            let count = match action {
                0 => 1,
                5 | 0x105 => {
                    ensure!(
                        self.active.count == 1,
                        "CarLife pointer-down requires one active contact"
                    );
                    let old = self.active.contacts[0].id;
                    ensure!(
                        old <= 1,
                        "CarLife legacy pointer-down cannot reuse a packed pointer ID"
                    );
                    ids[index] = 1 - old;
                    ids[1 - index] = old;
                    2
                }
                1 | 2 | 3 | 6 | 0x106 => {
                    ensure!(
                        (1..=2).contains(&self.active.count),
                        "CarLife legacy touch has no matching active contacts"
                    );
                    for (index, contact) in self.active.contacts().iter().enumerate() {
                        ids[index] = contact.id;
                    }
                    if matches!(action, 6 | 0x106) {
                        ensure!(
                            self.active.count == 2,
                            "CarLife pointer-up requires two contacts"
                        );
                    }
                    self.active.count
                }
                _ => bail!("unsupported CarLife touch action {action:#x}"),
            };
            let (x, y) = clamped(first.x, first.y, canvas);
            points.push(Contact {
                id: ids[0],
                x,
                y,
                phase: TouchPhase::Move,
            });
            if count == 2 {
                let (x, y) = match second {
                    Some(p) => clamped(p.x, p.y, canvas),
                    None => {
                        let previous = self
                            .active
                            .find(ids[1])
                            .context("CarLife second pointer has no coordinates or history")?;
                        (previous.x, previous.y)
                    }
                };
                points.push(Contact {
                    id: ids[1],
                    x,
                    y,
                    phase: TouchPhase::Move,
                });
            }
            if matches!(event, InputEvent::Action { .. }) && matches!(action, 1 | 3) {
                points.legacy_release = self.active.find(0).map(|c| (c.x, c.y));
            }
            action
        };
        let masked = action & 255;
        let pointer = (action >> 8) as usize;
        // A packed MOVE must never create DOWN on its own.
        if matches!(event, InputEvent::Packed(_)) && !matches!(masked, 0 | 5) {
            ensure!(
                points
                    .contacts()
                    .iter()
                    .all(|point| self.active.find(point.id).is_some())
                    && (masked != 2 || points.count == self.active.count),
                "CarLife packed touch has no matching active contacts"
            );
        }
        if masked == 5 {
            ensure!(
                self.active.count != 0,
                "CarLife pointer-down without an active gesture"
            );
        }
        let released_id = (masked == 6).then(|| points.contacts[pointer].id);
        if matches!(masked, 1 | 3 | 6) {
            for contact in self.active.contacts() {
                if points.find(contact.id).is_none() {
                    points.push(*contact);
                }
            }
        }
        let mut active = TouchEvent::default();
        for contact in &mut points.contacts[..points.count] {
            contact.phase = if masked == 0 {
                TouchPhase::Down
            } else if masked == 3 {
                TouchPhase::Cancel
            } else if masked == 1 || Some(contact.id) == released_id {
                TouchPhase::Up
            } else if self.active.find(contact.id).is_some() {
                TouchPhase::Move
            } else {
                TouchPhase::Down
            };
            if contact.pressed() {
                active.push(*contact);
            }
        }
        self.active = active;
        if self.cancelled && masked != 0 {
            self.cancelled = self.active.count != 0;
            return Ok(None);
        }
        self.cancelled = false;
        Ok(Some(points))
    }
}
