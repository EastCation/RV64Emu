use std::collections::BTreeSet;

use eframe::egui::{self, Event, PointerButton, Pos2, Rect, Response, Ui};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MSG, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::virtio::{ABS_MAX, InputEvent};

use super::session::Session;

#[derive(Default)]
pub(super) struct Keyboard {
    captured: bool,
    release_requested: bool,
    keys: BTreeSet<u16>,
    events: Vec<InputEvent>,
}

impl Keyboard {
    pub(super) fn message(&mut self, msg: &MSG) -> bool {
        if !self.captured {
            return false;
        }
        let pressed = match msg.message {
            WM_KEYDOWN | WM_SYSKEYDOWN => true,
            WM_KEYUP | WM_SYSKEYUP => false,
            _ => return false,
        };
        let Some(code) = key_code(msg) else {
            return true;
        };
        // Keep the host release shortcut available while the guest owns the keyboard.
        if pressed
            && code == 88
            && (self.keys.contains(&29) || self.keys.contains(&97))
            && (self.keys.contains(&56) || self.keys.contains(&100))
        {
            self.captured = false;
            self.release_requested = true;
            return true;
        }
        let changed = if pressed {
            self.keys.insert(code)
        } else {
            self.keys.remove(&code)
        };
        if changed {
            self.events
                .extend([InputEvent::key(code, pressed), InputEvent::SYNC]);
            // Windows can report Pause as a press without a release.
            if code == 119 && pressed {
                self.keys.remove(&code);
                self.events
                    .extend([InputEvent::key(code, false), InputEvent::SYNC]);
            }
        }
        true
    }

    pub(super) fn capture(&mut self, response: &Response, session: &Session) {
        if std::mem::take(&mut self.release_requested) || response.clicked_elsewhere() {
            response.surrender_focus();
        }
        if response.clicked() {
            response.request_focus();
        }
        self.captured = response.has_focus();
        if !self.captured {
            self.release(session);
        } else {
            session.input(false, std::mem::take(&mut self.events));
        }
    }

    pub(super) fn release(&mut self, session: &Session) {
        self.captured = false;
        self.release_requested = false;
        for code in std::mem::take(&mut self.keys) {
            self.events
                .extend([InputEvent::key(code, false), InputEvent::SYNC]);
        }
        session.input(false, std::mem::take(&mut self.events));
    }

    pub(super) fn captured(&self) -> bool {
        self.captured
    }
}

// Windows reports PC set-1 scan codes. Most nonextended codes are also evdev codes.
fn key_code(msg: &MSG) -> Option<u16> {
    match msg.wParam {
        0x13 => return Some(119), // VK_PAUSE
        0x2c => return Some(99),  // VK_SNAPSHOT
        0x90 => return Some(69),  // VK_NUMLOCK
        _ => {}
    }
    let scan = ((msg.lParam as u32 >> 16) & 0x1ff) as u16;
    Some(match scan {
        0x01..=0x53 | 0x56..=0x58 => scan,
        0x11c => 96,  // Keypad Enter
        0x11d => 97,  // Right Ctrl
        0x135 => 98,  // Keypad slash
        0x138 => 100, // Right Alt
        0x147 => 102, // Home
        0x148 => 103, // Up
        0x149 => 104, // Page Up
        0x14b => 105, // Left
        0x14d => 106, // Right
        0x14f => 107, // End
        0x150 => 108, // Down
        0x151 => 109, // Page Down
        0x152 => 110, // Insert
        0x153 => 111, // Delete
        0x15b => 125, // Left Windows
        0x15c => 126, // Right Windows
        0x15d => 127, // Menu
        _ => return None,
    })
}

#[derive(Default)]
pub(super) struct Tablet {
    buttons: [bool; 3],
}

impl Tablet {
    pub(super) fn update(&mut self, ui: &Ui, response: &Response, session: &Session) {
        if !ui.input(|input| input.focused) {
            self.release(session);
            return;
        }
        let mut events = Vec::new();
        ui.input(|input| {
            for event in &input.events {
                match *event {
                    Event::PointerMoved(pos)
                        if response.rect.contains(pos) || self.buttons.contains(&true) =>
                    {
                        events.extend(position(response.rect, pos));
                        events.push(InputEvent::SYNC);
                    }
                    Event::PointerButton {
                        pos,
                        button,
                        pressed,
                        ..
                    } => {
                        let index = match button {
                            PointerButton::Primary => 0,
                            PointerButton::Secondary => 1,
                            PointerButton::Middle => 2,
                            _ => continue,
                        };
                        if pressed != self.buttons[index]
                            && (!pressed || response.rect.contains(pos))
                        {
                            self.buttons[index] = pressed;
                            events.extend(position(response.rect, pos));
                            events.extend([
                                InputEvent::key(272 + index as u16, pressed),
                                InputEvent::SYNC,
                            ]);
                        }
                    }
                    Event::MouseWheel { unit, delta, .. }
                        if response.hovered() && delta.y != 0.0 =>
                    {
                        let lines = match unit {
                            egui::MouseWheelUnit::Point => delta.y / 40.0,
                            egui::MouseWheelUnit::Line | egui::MouseWheelUnit::Page => delta.y,
                        };
                        let steps = lines.abs().round().max(1.0) * lines.signum();
                        events.extend([InputEvent::wheel(steps as i32), InputEvent::SYNC]);
                    }
                    _ => {}
                }
            }
        });
        session.input(true, events);
    }

    pub(super) fn release(&mut self, session: &Session) {
        let mut events = Vec::new();
        for (index, pressed) in self.buttons.iter_mut().enumerate() {
            if std::mem::take(pressed) {
                events.extend([InputEvent::key(272 + index as u16, false), InputEvent::SYNC]);
            }
        }
        session.input(true, events);
    }
}

fn position(rect: Rect, pos: Pos2) -> [InputEvent; 2] {
    let x = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
    let y = ((pos.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
    [
        InputEvent::absolute(0, (x * ABS_MAX as f32).round() as u32),
        InputEvent::absolute(1, (y * ABS_MAX as f32).round() as u32),
    ]
}
