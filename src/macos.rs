//! macOS input injection via CoreGraphics events. Needs the Accessibility
//! permission (System Settings → Privacy & Security → Accessibility).

use crate::keymap::{self, FLAG_CAPS_LOCK, KVK_CAPS_LOCK, KeymapOptions};
use crate::proto::Msg;
use crate::receiver::Sink;
use anyhow::{Result, anyhow};
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::string::{CFString, CFStringRef};
use core_graphics::display::CGDisplay;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
    ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::{CGPoint, CGRect};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

const DOUBLE_CLICK_TIME: Duration = Duration::from_millis(500);
const DOUBLE_CLICK_DISTANCE: f64 = 5.0;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
}

/// Checks the Accessibility permission; if missing, macOS shows its dialog
/// that leads to the settings page with this binary already listed.
fn accessibility_trusted() -> bool {
    let key = unsafe { CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt) };
    let options = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::true_value())]);
    unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) }
}

pub struct Options {
    pub speed: f64,
    pub scroll_speed: f64,
    pub invert_scroll: bool,
    pub keymap: KeymapOptions,
}

struct LastClick {
    button: u32,
    at: Instant,
    pos: CGPoint,
    count: i64,
}

pub struct MacSink {
    opts: Options,
    source: CGEventSource,
    displays: Vec<CGRect>,
    /// Mac virtual key codes currently held down.
    keys: BTreeSet<u16>,
    caps_lock: bool,
    /// Mouse button numbers (0 = left, 1 = right, 2 = middle, …) held down.
    buttons: BTreeSet<u32>,
    last_click: Option<LastClick>,
    scroll_acc: (f64, f64),
}

fn button_number(evdev: u16) -> Option<u32> {
    Some(match evdev {
        0x110 => 0,         // BTN_LEFT
        0x111 => 1,         // BTN_RIGHT
        0x112 => 2,         // BTN_MIDDLE
        0x113 | 0x116 => 3, // BTN_SIDE, BTN_BACK
        0x114 | 0x115 => 4, // BTN_EXTRA, BTN_FORWARD
        _ => return None,
    })
}

fn cg_button(n: u32) -> CGMouseButton {
    match n {
        0 => CGMouseButton::Left,
        1 => CGMouseButton::Right,
        _ => CGMouseButton::Center,
    }
}

impl MacSink {
    pub fn new(opts: Options) -> Result<MacSink> {
        if !accessibility_trusted() {
            eprintln!(
                "warning: no Accessibility permission, input will be ignored.\n\
                 Allow this program (or your terminal) under System Settings → \
                 Privacy & Security → Accessibility, then restart it."
            );
        }
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| anyhow!("CGEventSourceCreate failed"))?;
        let mut sink = MacSink {
            opts,
            source,
            displays: Vec::new(),
            keys: BTreeSet::new(),
            caps_lock: false,
            buttons: BTreeSet::new(),
            last_click: None,
            scroll_acc: (0.0, 0.0),
        };
        sink.refresh_displays();
        Ok(sink)
    }

    fn refresh_displays(&mut self) {
        self.displays = CGDisplay::active_displays()
            .unwrap_or_default()
            .into_iter()
            .map(|id| CGDisplay::new(id).bounds())
            .collect();
    }

    fn flags(&self) -> CGEventFlags {
        let mut bits = self
            .keys
            .iter()
            .filter_map(|&k| keymap::modifier_flags(k))
            .fold(0, |a, b| a | b);
        if self.caps_lock {
            bits |= FLAG_CAPS_LOCK;
        }
        CGEventFlags::from_bits_retain(bits)
    }

    fn cursor(&self) -> CGPoint {
        CGEvent::new(self.source.clone())
            .map(|e| e.location())
            .unwrap_or(CGPoint::new(0.0, 0.0))
    }

    /// Keeps the cursor on some display: the one the target lies on, else
    /// the one it came from (so it slides along edges).
    fn clamp(&self, from: CGPoint, to: CGPoint) -> CGPoint {
        let inside = |r: &CGRect, p: CGPoint| {
            p.x >= r.origin.x
                && p.y >= r.origin.y
                && p.x < r.origin.x + r.size.width
                && p.y < r.origin.y + r.size.height
        };
        if self.displays.iter().any(|r| inside(r, to)) {
            return to;
        }
        let Some(r) = self
            .displays
            .iter()
            .find(|r| inside(r, from))
            .or(self.displays.first())
        else {
            return to;
        };
        CGPoint::new(
            to.x.clamp(r.origin.x, r.origin.x + r.size.width - 1.0),
            to.y.clamp(r.origin.y, r.origin.y + r.size.height - 1.0),
        )
    }

    fn post(&self, event: Result<CGEvent, ()>) {
        match event {
            Ok(e) => e.post(CGEventTapLocation::HID),
            Err(()) => eprintln!("failed to create event"),
        }
    }

    fn mouse_event(&self, ty: CGEventType, pos: CGPoint, button: u32) -> Result<CGEvent, ()> {
        let e = CGEvent::new_mouse_event(self.source.clone(), ty, pos, cg_button(button))?;
        e.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, button as i64);
        e.set_flags(self.flags());
        Ok(e)
    }

    fn motion(&mut self, dx: i32, dy: i32) {
        let from = self.cursor();
        let to = self.clamp(
            from,
            CGPoint::new(
                from.x + dx as f64 * self.opts.speed,
                from.y + dy as f64 * self.opts.speed,
            ),
        );
        let (ty, button) = match self.buttons.first() {
            Some(0) => (CGEventType::LeftMouseDragged, 0),
            Some(1) => (CGEventType::RightMouseDragged, 1),
            Some(&n) => (CGEventType::OtherMouseDragged, n),
            None => (CGEventType::MouseMoved, 0),
        };
        let event = self.mouse_event(ty, to, button).inspect(|e| {
            e.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, dx as i64);
            e.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, dy as i64);
        });
        self.post(event);
    }

    fn button(&mut self, n: u32, pressed: bool) {
        let pos = self.cursor();
        if pressed {
            if !self.buttons.insert(n) {
                return;
            }
            let count = match &self.last_click {
                Some(c)
                    if c.button == n
                        && c.at.elapsed() < DOUBLE_CLICK_TIME
                        && (c.pos.x - pos.x).abs() < DOUBLE_CLICK_DISTANCE
                        && (c.pos.y - pos.y).abs() < DOUBLE_CLICK_DISTANCE =>
                {
                    c.count + 1
                }
                _ => 1,
            };
            self.last_click = Some(LastClick {
                button: n,
                at: Instant::now(),
                pos,
                count,
            });
        } else if !self.buttons.remove(&n) {
            return;
        }
        let count = self.last_click.as_ref().map_or(1, |c| c.count);
        let ty = match (n, pressed) {
            (0, true) => CGEventType::LeftMouseDown,
            (0, false) => CGEventType::LeftMouseUp,
            (1, true) => CGEventType::RightMouseDown,
            (1, false) => CGEventType::RightMouseUp,
            (_, true) => CGEventType::OtherMouseDown,
            (_, false) => CGEventType::OtherMouseUp,
        };
        let event = self.mouse_event(ty, pos, n).inspect(|e| {
            e.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, count);
        });
        self.post(event);
    }

    fn scroll(&mut self, v: i32, h: i32) {
        let sign = if self.opts.invert_scroll { -1.0 } else { 1.0 };
        let per_unit = self.opts.scroll_speed / 120.0 * sign;
        self.scroll_acc.0 += v as f64 * per_unit;
        // evdev: positive = right; CoreGraphics wheel 2: positive = left.
        self.scroll_acc.1 -= h as f64 * per_unit;
        let lines = (self.scroll_acc.0.trunc(), self.scroll_acc.1.trunc());
        if lines == (0.0, 0.0) {
            return;
        }
        self.scroll_acc.0 -= lines.0;
        self.scroll_acc.1 -= lines.1;
        let event = CGEvent::new_scroll_event(
            self.source.clone(),
            ScrollEventUnit::LINE,
            2,
            lines.0 as i32,
            lines.1 as i32,
            0,
        )
        .inspect(|e| e.set_flags(self.flags()));
        self.post(event);
    }

    fn key(&mut self, code: u16, state: u8) {
        let Some(kvk) = keymap::evdev_to_mac(code, &self.opts.keymap) else {
            return;
        };
        if kvk == KVK_CAPS_LOCK {
            if state == 1 {
                self.caps_lock = !self.caps_lock;
                self.flags_changed(kvk);
            }
            return;
        }
        if keymap::modifier_flags(kvk).is_some() {
            let changed = match state {
                0 => self.keys.remove(&kvk),
                1 => self.keys.insert(kvk),
                _ => false,
            };
            if changed {
                self.flags_changed(kvk);
            }
            return;
        }
        let down = state != 0;
        if down {
            self.keys.insert(kvk);
        } else if !self.keys.remove(&kvk) {
            return;
        }
        let event = CGEvent::new_keyboard_event(self.source.clone(), kvk, down).inspect(|e| {
            e.set_flags(self.flags());
            if state == 2 {
                e.set_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT, 1);
            }
        });
        self.post(event);
    }

    fn flags_changed(&self, kvk: u16) {
        let event = CGEvent::new_keyboard_event(self.source.clone(), kvk, true).inspect(|e| {
            e.set_type(CGEventType::FlagsChanged);
            e.set_flags(self.flags());
        });
        self.post(event);
    }
}

impl Sink for MacSink {
    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Ping => {}
            Msg::Enter => self.refresh_displays(),
            Msg::Leave => self.release_all(),
            Msg::Motion { dx, dy } => self.motion(dx, dy),
            Msg::Button { code, pressed } => {
                if let Some(n) = button_number(code) {
                    self.button(n, pressed);
                }
            }
            Msg::Key { code, state } => self.key(code, state),
            Msg::Scroll { v, h } => self.scroll(v, h),
        }
    }

    fn release_all(&mut self) {
        for n in self.buttons.clone() {
            self.button(n, false);
        }
        // Ordinary keys first, so modifiers still apply to their key-ups.
        let (mods, keys): (Vec<u16>, Vec<u16>) = self
            .keys
            .iter()
            .partition(|&&k| keymap::modifier_flags(k).is_some());
        for kvk in keys.into_iter().chain(mods) {
            let down_before = self.keys.remove(&kvk);
            if !down_before {
                continue;
            }
            if keymap::modifier_flags(kvk).is_some() {
                self.flags_changed(kvk);
            } else {
                let event = CGEvent::new_keyboard_event(self.source.clone(), kvk, false)
                    .inspect(|e| e.set_flags(self.flags()));
                self.post(event);
            }
        }
        self.scroll_acc = (0.0, 0.0);
    }
}
