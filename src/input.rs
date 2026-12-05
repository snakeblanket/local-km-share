//! Platform-neutral input types shared by the platform layer and the state machines.

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

/// Raw event reported by the global hook. Key codes are Windows virtual-key codes.
#[derive(Clone, Copy, Debug)]
pub enum RawEvent {
    Move { x: i32, y: i32, dx: i32, dy: i32 },
    /// Wheel movement in 1/120 notch units (Windows WHEEL_DELTA convention).
    Scroll { sx: i32, sy: i32 },
    Button { button: Button, down: bool },
    Key { vk: u16, down: bool },
}

/// Receives hooked events. Return `true` to swallow the event (block it locally).
/// Called on the hook thread, so it must return quickly.
pub trait HookHandler: Send + Sync {
    fn on_event(&self, ev: &RawEvent) -> bool;

    /// True while all local keyboard input must be blocked, including keys the backend
    /// cannot translate into a `RawEvent` (they would otherwise leak to the local machine).
    /// Unused on Windows, where every key already arrives as a `RawEvent`.
    #[cfg_attr(windows, allow(dead_code))]
    fn capturing(&self) -> bool {
        false
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
#[serde(rename_all = "lowercase")]
#[value(rename_all = "lower")]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub fn opposite(self) -> Edge {
        match self {
            Edge::Left => Edge::Right,
            Edge::Right => Edge::Left,
            Edge::Top => Edge::Bottom,
            Edge::Bottom => Edge::Top,
        }
    }
}

/// A display in global desktop coordinates (may be negative left of / above the main one).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn right(&self) -> i32 {
        self.x + self.w - 1
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.h - 1
    }
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x <= self.right() && y >= self.y && y <= self.bottom()
    }
    pub fn clamp(&self, x: i32, y: i32) -> (i32, i32) {
        (x.clamp(self.x, self.right()), y.clamp(self.y, self.bottom()))
    }
    /// Squared distance from a point to this rect (0 inside).
    fn dist2(&self, x: i32, y: i32) -> i64 {
        let (cx, cy) = self.clamp(x, y);
        let (dx, dy) = ((x - cx) as i64, (y - cy) as i64);
        dx * dx + dy * dy
    }
}

/// All displays of this machine. The other machine sits beyond `edge` of the whole
/// desktop (the union of the displays), so the cursor moves freely between local displays.
#[derive(Clone, Debug)]
pub struct Desktop {
    pub screens: Vec<Rect>,
    pub bounds: Rect,
}

impl Desktop {
    pub fn new(mut screens: Vec<Rect>) -> Desktop {
        screens.retain(|r| r.w > 0 && r.h > 0);
        if screens.is_empty() {
            screens.push(Rect { x: 0, y: 0, w: 1920, h: 1080 });
        }
        let x0 = screens.iter().map(|r| r.x).min().unwrap();
        let y0 = screens.iter().map(|r| r.y).min().unwrap();
        let x1 = screens.iter().map(|r| r.right()).max().unwrap();
        let y1 = screens.iter().map(|r| r.bottom()).max().unwrap();
        let bounds = Rect { x: x0, y: y0, w: x1 - x0 + 1, h: y1 - y0 + 1 };
        Desktop { screens, bounds }
    }

    /// True when `(x, y)` is on `edge` of the whole desktop.
    pub fn at(&self, edge: Edge, x: i32, y: i32) -> bool {
        let b = &self.bounds;
        match edge {
            Edge::Left => x <= b.x,
            Edge::Right => x >= b.right(),
            Edge::Top => y <= b.y,
            Edge::Bottom => y >= b.bottom(),
        }
    }

    /// Position along `edge` as a 0.0..=1.0 ratio of the whole desktop's extent.
    pub fn ratio(&self, edge: Edge, x: i32, y: i32) -> f32 {
        let b = &self.bounds;
        let r = match edge {
            Edge::Left | Edge::Right => (y - b.y) as f32 / (b.h - 1).max(1) as f32,
            Edge::Top | Edge::Bottom => (x - b.x) as f32 / (b.w - 1).max(1) as f32,
        };
        r.clamp(0.0, 1.0)
    }

    /// Cursor position for a ratio along `edge`, on a display that touches that edge and
    /// `inset` pixels inward.
    pub fn place(&self, edge: Edge, ratio: f32, inset: i32) -> (i32, i32) {
        let b = &self.bounds;
        let ratio = ratio.clamp(0.0, 1.0);
        let along_y = b.y + (ratio * (b.h - 1).max(1) as f32) as i32;
        let along_x = b.x + (ratio * (b.w - 1).max(1) as f32) as i32;
        let (tx, ty) = match edge {
            Edge::Left => (b.x, along_y),
            Edge::Right => (b.right(), along_y),
            Edge::Top => (along_x, b.y),
            Edge::Bottom => (along_x, b.bottom()),
        };
        let touches = |r: &Rect| match edge {
            Edge::Left => r.x == b.x,
            Edge::Right => r.right() == b.right(),
            Edge::Top => r.y == b.y,
            Edge::Bottom => r.bottom() == b.bottom(),
        };
        let s = self
            .screens
            .iter()
            .filter(|r| touches(r))
            .min_by_key(|r| r.dist2(tx, ty))
            .copied()
            .unwrap_or(*b);
        let (x, y) = s.clamp(tx, ty);
        let inset_x = inset.min(s.w / 2);
        let inset_y = inset.min(s.h / 2);
        match edge {
            Edge::Left => (x + inset_x, y),
            Edge::Right => (x - inset_x, y),
            Edge::Top => (x, y + inset_y),
            Edge::Bottom => (x, y - inset_y),
        }
    }

    /// Moves a point by (dx, dy): free across displays, clamped to the current display
    /// where there is no display to move onto.
    pub fn step(&self, from: (i32, i32), dx: i32, dy: i32) -> (i32, i32) {
        let (tx, ty) = (from.0 + dx, from.1 + dy);
        if self.screens.iter().any(|r| r.contains(tx, ty)) {
            return (tx, ty);
        }
        let cur = self
            .screens
            .iter()
            .min_by_key(|r| r.dist2(from.0, from.1))
            .copied()
            .unwrap_or(self.bounds);
        cur.clamp(tx, ty)
    }
}

/// Tracks Ctrl/Alt/Shift state from Windows VK codes for the failsafe hotkey.
pub const MOD_CTRL: u8 = 1;
pub const MOD_ALT: u8 = 2;
pub const MOD_SHIFT: u8 = 4;
pub const VK_Q: u16 = 0x51;

pub fn modifier_bit(vk: u16) -> u8 {
    match vk {
        0x11 | 0xA2 | 0xA3 => MOD_CTRL,
        0x12 | 0xA4 | 0xA5 => MOD_ALT,
        0x10 | 0xA0 | 0xA1 => MOD_SHIFT,
        _ => 0,
    }
}

/// Updates the modifier bitmask for a key event and returns it.
pub fn update_mods(mods: u8, vk: u16, down: bool) -> u8 {
    let bit = modifier_bit(vk);
    if down {
        mods | bit
    } else {
        mods & !bit
    }
}

pub fn is_failsafe(mods: u8, vk: u16, down: bool) -> bool {
    down && vk == VK_Q && mods == (MOD_CTRL | MOD_ALT | MOD_SHIFT)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MacBook (1680x1050) left of a main 1920x1080 display, like the user's setup.
    fn two_displays() -> Desktop {
        Desktop::new(vec![
            Rect { x: 0, y: 0, w: 1920, h: 1080 },
            Rect { x: -1680, y: 0, w: 1680, h: 1050 },
        ])
    }

    #[test]
    fn single_display_edges() {
        let d = Desktop::new(vec![Rect { x: 0, y: 0, w: 1920, h: 1080 }]);
        let (x, y) = d.place(Edge::Left, 0.5, 16);
        assert_eq!(x, 16);
        assert!((d.ratio(Edge::Left, x, y) - 0.5).abs() < 0.01);
        assert!(d.at(Edge::Right, 1919, 10));
        assert!(!d.at(Edge::Right, 1918, 10));
    }

    #[test]
    fn multi_display_moves_and_edges() {
        let d = two_displays();
        assert_eq!(d.bounds, Rect { x: -1680, y: 0, w: 3600, h: 1080 });
        // Crossing from the main display onto the MacBook is allowed.
        assert_eq!(d.step((5, 500), -100, 0), (-95, 500));
        // Below the MacBook (y 1050..1079) there is no display: clamp.
        assert_eq!(d.step((-100, 1040), 0, 30), (-100, 1049));
        // Only the outer right edge is the crossing edge.
        assert!(!d.at(Edge::Right, -1, 10));
        assert!(d.at(Edge::Right, 1919, 10));
        assert!(d.at(Edge::Left, -1680, 10));
        // Entering from the right lands on the main display, from the left on the MacBook.
        let (x, _) = d.place(Edge::Right, 0.5, 16);
        assert_eq!(x, 1919 - 16);
        let (x, y) = d.place(Edge::Left, 1.0, 16);
        assert_eq!((x, y), (-1680 + 16, 1049));
    }

    #[test]
    fn failsafe_detection() {
        let mut m = 0;
        m = update_mods(m, 0xA2, true);
        m = update_mods(m, 0xA4, true);
        m = update_mods(m, 0xA0, true);
        assert!(is_failsafe(m, VK_Q, true));
        m = update_mods(m, 0xA0, false);
        assert!(!is_failsafe(m, VK_Q, true));
    }
}
