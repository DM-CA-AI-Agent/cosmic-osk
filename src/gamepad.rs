// SPDX-License-Identifier: GPL-3.0-only

//! Turns gamepad input into what the keyboard should do.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use futures::channel::mpsc::UnboundedSender;
use gilrs::{Axis, Button, Event, EventType, GamepadId};

use crate::keys::Direction;

/// How far a stick goes before it counts as a direction, and how far back before
/// it counts as centred again.
const AXIS_ON: f32 = 0.5;
const AXIS_OFF: f32 = 0.25;
const MOUSE_DEADZONE: f32 = 0.15;
/// Pointer and scroll speeds at full tilt, per second.
const POINTER_SPEED: f32 = 2000.0;
const SCROLL_SPEED: f32 = 1000.0;

#[derive(Debug, Eq, PartialEq)]
pub enum Command {
    Show,
    Hide,
    ToggleDock,
    Focus(Direction),
    PressFocused(bool),
    Click {
        right: bool,
        pressed: bool,
    },
    /// A button that a key in the layout answers to.
    Mapped(Button, bool),
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Tilt {
    #[default]
    Center,
    Negative,
    Positive,
}

#[derive(Default)]
struct Pad {
    axes: HashMap<Axis, Tilt>,
    buttons: HashSet<Button>,
    dx: f32,
    dy: f32,
    scrolling: bool,
}

#[derive(Default)]
pub struct Gamepads {
    pads: HashMap<GamepadId, Pad>,
    last_frame: Option<Instant>,
}

/// Movement to send since the last frame.
pub struct Movement {
    pub dx: f32,
    pub dy: f32,
    pub scrolling: bool,
}

impl Gamepads {
    /// `visible` is whether the keyboard is on screen; while it is not, only the
    /// gesture that shows it does anything.
    pub fn event(
        &mut self,
        id: GamepadId,
        event: EventType,
        visible: bool,
        shortcut: bool,
    ) -> Option<Command> {
        let pad = self.pads.entry(id).or_default();
        match event {
            EventType::ButtonPressed(button, _) => {
                pad.buttons.insert(button);
            }
            EventType::ButtonReleased(button, _) => {
                pad.buttons.remove(&button);
            }
            _ => {}
        }

        if !visible {
            let show = shortcut
                && pad.buttons.contains(&Button::Start)
                && pad.buttons.contains(&Button::Select);
            self.rest();
            return show.then_some(Command::Show);
        }

        match event {
            EventType::AxisChanged(axis, value, _) => {
                let last = pad.axes.get(&axis).copied().unwrap_or_default();
                let tilt = if value < -AXIS_ON {
                    Tilt::Negative
                } else if value > AXIS_ON {
                    Tilt::Positive
                } else if value > -AXIS_OFF && value < AXIS_OFF {
                    Tilt::Center
                } else {
                    last
                };
                pad.axes.insert(axis, tilt);
                let past_deadzone = if value.abs() > MOUSE_DEADZONE {
                    value - MOUSE_DEADZONE.copysign(value)
                } else {
                    0.0
                };
                match axis {
                    Axis::RightStickX => pad.dx = past_deadzone,
                    Axis::RightStickY => pad.dy = past_deadzone,
                    Axis::LeftStickX if last != tilt => {
                        return match tilt {
                            Tilt::Negative => Some(Command::Focus(Direction::Left)),
                            Tilt::Positive => Some(Command::Focus(Direction::Right)),
                            Tilt::Center => None,
                        };
                    }
                    Axis::LeftStickY if last != tilt => {
                        return match tilt {
                            Tilt::Negative => Some(Command::Focus(Direction::Down)),
                            Tilt::Positive => Some(Command::Focus(Direction::Up)),
                            Tilt::Center => None,
                        };
                    }
                    _ => {}
                }
                None
            }
            EventType::ButtonPressed(button, _) | EventType::ButtonReleased(button, _) => {
                let pressed = matches!(event, EventType::ButtonPressed(..));
                let focus = |direction| pressed.then_some(Command::Focus(direction));
                match button {
                    Button::DPadLeft => focus(Direction::Left),
                    Button::DPadRight => focus(Direction::Right),
                    Button::DPadUp => focus(Direction::Up),
                    Button::DPadDown => focus(Direction::Down),
                    Button::South => Some(Command::PressFocused(pressed)),
                    Button::East => pressed.then_some(Command::Hide),
                    Button::Select => pressed.then_some(Command::ToggleDock),
                    // Left click on R1 and right click on L1, on purpose.
                    Button::RightTrigger => Some(Command::Click {
                        right: false,
                        pressed,
                    }),
                    Button::LeftTrigger => Some(Command::Click {
                        right: true,
                        pressed,
                    }),
                    Button::RightThumb => {
                        if pressed {
                            pad.scrolling = !pad.scrolling;
                        }
                        None
                    }
                    other => Some(Command::Mapped(other, pressed)),
                }
            }
            _ => None,
        }
    }

    /// Forgets sticks and movement.
    pub fn rest(&mut self) {
        for pad in self.pads.values_mut() {
            pad.axes.clear();
            pad.dx = 0.0;
            pad.dy = 0.0;
            pad.scrolling = false;
        }
        self.last_frame = None;
    }

    pub fn is_moving(&self) -> bool {
        self.pads.values().any(|pad| pad.dx != 0.0 || pad.dy != 0.0)
    }

    pub fn frame(&mut self, now: Instant) -> Vec<Movement> {
        if !self.is_moving() {
            self.last_frame = None;
            return Vec::new();
        }
        let elapsed = now
            .saturating_duration_since(self.last_frame.unwrap_or(now))
            .as_secs_f32();
        self.last_frame = Some(now);
        self.pads
            .values()
            .filter(|pad| pad.dx != 0.0 || pad.dy != 0.0)
            .map(|pad| {
                let speed = if pad.scrolling {
                    SCROLL_SPEED
                } else {
                    POINTER_SPEED
                };
                Movement {
                    dx: pad.dx * elapsed * speed,
                    dy: -pad.dy * elapsed * speed,
                    scrolling: pad.scrolling,
                }
            })
            .collect()
    }
}

/// Reads gamepads on a thread of its own, as gilrs blocks.
pub fn listen(events: UnboundedSender<(GamepadId, EventType)>) {
    let spawned = std::thread::Builder::new()
        .name("gamepad".into())
        .spawn(move || {
            let mut gilrs = match gilrs::Gilrs::new() {
                Ok(gilrs) => gilrs,
                Err(err) => {
                    log::warn!("gamepads are not available: {err}");
                    return;
                }
            };
            while !events.is_closed() {
                while let Some(Event { id, event, .. }) = gilrs.next_event_blocking(None) {
                    if events.unbounded_send((id, event)).is_err() {
                        return;
                    }
                }
            }
        });
    if let Err(err) = spawned {
        log::warn!("gamepads are not available: {err}");
    }
}
