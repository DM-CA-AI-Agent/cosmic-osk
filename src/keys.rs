// SPDX-License-Identifier: GPL-3.0-only

//! What the keyboard does, apart from how it looks: which keys are held, where
//! the gamepad's highlight is, and how much room the keyboard needs.

use std::collections::{HashMap, HashSet};

use crate::layout::{KeyCode, KeyKind, Layout};

/// A change to send to the compositor: a key, and whether it went down.
pub type Stroke = (KeyCode, bool);

/// Extra height for the row of buttons above the keys.
pub const TOP_BAR: f32 = 40.0;

#[derive(Default)]
pub struct Keys {
    held: HashMap<KeyCode, KeyKind>,
    /// Modifiers latched until the next ordinary key.
    sticky: HashSet<KeyCode>,
}

impl Keys {
    pub fn is_held(&self, keycode: KeyCode) -> bool {
        self.held.contains_key(&keycode)
    }

    pub fn is_latched(&self, keycode: KeyCode) -> bool {
        self.sticky.contains(&keycode)
    }

    /// A key on screen went down or came up.
    pub fn key(&mut self, kind: KeyKind, keycode: KeyCode, pressed: bool) -> Vec<Stroke> {
        match kind {
            KeyKind::Mod { sticky: true, .. } => {
                // A latching modifier toggles on the way down and ignores the release.
                if !pressed {
                    return Vec::new();
                }
                let latch = !self.sticky.remove(&keycode);
                if latch {
                    self.sticky.insert(keycode);
                }
                vec![self.stroke(kind, keycode, latch)]
            }
            _ => {
                if !pressed && !self.is_held(keycode) {
                    return Vec::new();
                }
                let mut strokes = vec![self.stroke(kind, keycode, pressed)];
                // The latched modifiers have done their job once this key is
                // sent; on release there is nothing left to let go of.
                for modifier in self.sticky.drain().collect::<Vec<_>>() {
                    strokes.push(self.stroke(kind, modifier, false));
                }
                strokes
            }
        }
    }

    /// Lets go of the keys under a finger or button, keeping latched modifiers.
    pub fn release_momentary(&mut self) -> Vec<Stroke> {
        let momentary: Vec<_> = self
            .held
            .keys()
            .filter(|keycode| !self.sticky.contains(keycode))
            .copied()
            .collect();
        self.release(momentary)
    }

    /// Lets go of everything, for when the keyboard goes away. A modifier left
    /// down would otherwise apply to whatever the user types next.
    pub fn release_all(&mut self) -> Vec<Stroke> {
        self.sticky.clear();
        let held: Vec<_> = self.held.keys().copied().collect();
        self.release(held)
    }

    fn release(&mut self, keycodes: Vec<KeyCode>) -> Vec<Stroke> {
        keycodes
            .into_iter()
            .map(|keycode| {
                self.held.remove(&keycode);
                (keycode, false)
            })
            .collect()
    }

    fn stroke(&mut self, kind: KeyKind, keycode: KeyCode, pressed: bool) -> Stroke {
        if pressed {
            self.held.insert(keycode, kind);
        } else {
            self.held.remove(&keycode);
        }
        (keycode, pressed)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// Row and column of a key.
pub type Position = (usize, usize);

/// Where the highlight goes from `from`. Left and right wrap; up and down pick
/// the key that shares the most width, and stop at the edges.
pub fn move_focus(layout: &Layout, from: Option<Position>, direction: Direction) -> Position {
    let (row_i, col_i) = from
        .filter(|&(row, col)| layout.rows.get(row).is_some_and(|keys| col < keys.len()))
        .unwrap_or_default();
    let Some(row) = layout.rows.get(row_i).filter(|row| !row.is_empty()) else {
        return (0, 0);
    };
    match direction {
        Direction::Left => (row_i, (col_i + row.len() - 1) % row.len()),
        Direction::Right => (row_i, (col_i + 1) % row.len()),
        Direction::Up | Direction::Down => {
            let next_i = if direction == Direction::Up {
                row_i.saturating_sub(1)
            } else {
                row_i + 1
            };
            let left: f32 = row[..col_i].iter().map(|key| key.width).sum();
            let right = left + row[col_i].width;
            let mut x = 0.0;
            let mut best = None;
            let mut best_overlap = 0.0;
            for (col, key) in layout.rows.get(next_i).into_iter().flatten().enumerate() {
                let overlap = (x + key.width).min(right) - x.max(left);
                if overlap > best_overlap {
                    best_overlap = overlap;
                    best = Some(col);
                }
                x += key.width;
            }
            best.map_or((row_i, col_i), |col| (next_i, col))
        }
    }
}

/// The room the largest of the user's layouts needs, as width and height.
pub fn surface_size(layouts: &[Layout], key_size: f32, padding: f32) -> (f32, f32) {
    let mut width: f32 = 0.0;
    let mut height: f32 = 0.0;
    for layout in layouts {
        height = height.max((key_size + padding) * layout.rows.len() as f32);
        for row in &layout.rows {
            let row_width = row
                .iter()
                .map(|key| key.width * key_size + if key.spacer { 3.0 } else { 1.0 } * padding)
                .sum();
            width = width.max(row_width);
        }
    }
    (width, height + TOP_BAR)
}

/// How much to narrow keys `width` wide so that they fit on the screen.
pub fn fit(width: f32, screen: f32) -> f32 {
    // Before the surface is configured the screen has no width.
    if screen <= 0.0 || width <= 0.0 {
        return 1.0;
    }
    ((screen - 16.0) / width).clamp(0.1, 1.0)
}

/// Keeps a floating keyboard of `size` on a screen of `screen`.
pub fn clamp(origin: (f32, f32), size: (f32, f32), screen: (f32, f32)) -> (f32, f32) {
    (
        origin.0.min(screen.0 - size.0).max(0.0),
        origin.1.min(screen.1 - size.1).max(0.0),
    )
}

#[cfg(test)]
mod tests {
    use xkbcommon::xkb;

    use super::*;
    use crate::layout::{Key, KeyLevel};

    const SHIFT: KeyKind = KeyKind::Mod {
        name: "Shift",
        sticky: true,
    };
    const CAPS: KeyKind = KeyKind::Mod {
        name: "Lock",
        sticky: false,
    };

    fn code(n: u32) -> KeyCode {
        KeyCode(xkb::Keycode::new(n))
    }

    fn row(widths: &[f32]) -> Vec<Key> {
        widths
            .iter()
            .map(|&width| Key {
                levels: vec![KeyLevel::for_name("k")],
                width,
                keycode: None,
                gamepad_mapping: None,
                spacer: false,
            })
            .collect()
    }

    #[test]
    fn ordinary_key_goes_down_and_up() {
        let mut keys = Keys::default();
        assert_eq!(
            keys.key(KeyKind::Normal, code(38), true),
            [(code(38), true)]
        );
        assert!(keys.is_held(code(38)));
        assert_eq!(
            keys.key(KeyKind::Normal, code(38), false),
            [(code(38), false)]
        );
        assert!(!keys.is_held(code(38)));
        // A second release, as after the pointer left the key, sends nothing.
        assert!(keys.key(KeyKind::Normal, code(38), false).is_empty());
    }

    #[test]
    fn shift_latches_until_the_next_key() {
        let mut keys = Keys::default();
        assert_eq!(keys.key(SHIFT, code(50), true), [(code(50), true)]);
        assert!(keys.key(SHIFT, code(50), false).is_empty());
        assert!(keys.is_latched(code(50)));
        assert_eq!(
            keys.key(KeyKind::Normal, code(38), true),
            [(code(38), true), (code(50), false)]
        );
        assert!(!keys.is_latched(code(50)));
    }

    #[test]
    fn pressing_shift_again_unlatches_it() {
        let mut keys = Keys::default();
        keys.key(SHIFT, code(50), true);
        assert_eq!(keys.key(SHIFT, code(50), true), [(code(50), false)]);
        assert!(!keys.is_latched(code(50)));
    }

    #[test]
    fn caps_lock_is_an_ordinary_press() {
        let mut keys = Keys::default();
        assert_eq!(keys.key(CAPS, code(66), true), [(code(66), true)]);
        assert_eq!(keys.key(CAPS, code(66), false), [(code(66), false)]);
    }

    #[test]
    fn hiding_releases_latched_modifiers_too() {
        let mut keys = Keys::default();
        keys.key(SHIFT, code(50), true);
        keys.key(KeyKind::Normal, code(38), false);
        assert!(keys.release_momentary().is_empty());
        assert_eq!(keys.release_all(), [(code(50), false)]);
        assert!(!keys.is_latched(code(50)));
    }

    #[test]
    fn focus_wraps_sideways_and_follows_width_vertically() {
        let layout = Layout {
            rows: vec![row(&[1.0, 1.0, 2.0]), row(&[2.5, 1.5])],
        };
        assert_eq!(move_focus(&layout, Some((0, 0)), Direction::Left), (0, 2));
        assert_eq!(move_focus(&layout, Some((0, 2)), Direction::Right), (0, 0));
        assert_eq!(move_focus(&layout, Some((0, 2)), Direction::Down), (1, 1));
        assert_eq!(move_focus(&layout, Some((1, 0)), Direction::Up), (0, 0));
        assert_eq!(move_focus(&layout, Some((1, 0)), Direction::Down), (1, 0));
        // A highlight left over from a larger layout starts again.
        assert_eq!(move_focus(&layout, Some((5, 5)), Direction::Right), (0, 1));
    }

    #[test]
    fn surface_fits_the_widest_row() {
        let layouts = [Layout {
            rows: vec![row(&[1.0, 1.0]), row(&[3.0])],
        }];
        assert_eq!(surface_size(&layouts, 10.0, 2.0), (32.0, 24.0 + TOP_BAR));
    }

    #[test]
    fn wide_keyboards_are_narrowed_to_fit() {
        assert_eq!(fit(800.0, 1280.0), 1.0);
        assert_eq!(fit(1280.0, 656.0), 0.5);
        assert_eq!(fit(1280.0, 0.0), 1.0);
    }

    #[test]
    fn floating_keyboard_stays_on_screen() {
        assert_eq!(
            clamp((-5.0, 900.0), (100.0, 50.0), (800.0, 600.0)),
            (0.0, 550.0)
        );
        assert_eq!(clamp((10.0, 10.0), (900.0, 50.0), (800.0, 600.0)).0, 0.0);
    }
}
