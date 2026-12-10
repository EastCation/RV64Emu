use std::collections::VecDeque;

use super::queue::Chain;
use crate::memory::Ram;

pub(crate) const ABS_MAX: u32 = 32_767;

#[derive(Clone, Copy)]
pub(crate) struct InputEvent(u16, u16, u32);

impl InputEvent {
    pub(crate) fn key(code: u16, pressed: bool) -> Self {
        Self(1, code, u32::from(pressed))
    }

    pub(crate) fn absolute(axis: u16, position: u32) -> Self {
        Self(3, axis, position.min(ABS_MAX))
    }

    pub(crate) fn wheel(delta: i32) -> Self {
        Self(2, 8, delta as u32)
    }

    pub(crate) const SYNC: Self = Self(0, 0, 0);

    fn bytes(self) -> [u8; 8] {
        let mut bytes = [0; 8];
        bytes[..2].copy_from_slice(&self.0.to_le_bytes());
        bytes[2..4].copy_from_slice(&self.1.to_le_bytes());
        bytes[4..].copy_from_slice(&self.2.to_le_bytes());
        bytes
    }
}

pub(super) struct Input {
    tablet: bool,
    select: u8,
    subselect: u8,
    events: VecDeque<InputEvent>,
}

impl Input {
    pub(super) fn new(tablet: bool) -> Self {
        Self {
            tablet,
            select: 0,
            subselect: 0,
            events: VecDeque::new(),
        }
    }

    pub(super) fn reset(&mut self) {
        self.select = 0;
        self.subselect = 0;
        self.events.clear();
    }

    pub(super) fn ready(&self, queue: u16) -> bool {
        queue != 0 || !self.events.is_empty()
    }

    pub(super) fn enqueue(&mut self, events: &[InputEvent]) {
        if self.events.len() + events.len() <= 256 {
            self.events.extend(events.iter().copied());
        }
    }

    pub(super) fn request(&mut self, queue: u16, chain: &Chain, ram: &Ram) -> u32 {
        if queue != 0 || chain.readable() != 0 {
            return 0;
        }
        if let Some(event) = self.events.front()
            && chain.write(ram, 0, &event.bytes()).is_some()
        {
            self.events.pop_front();
            return 8;
        }
        0
    }

    pub(super) fn select(&mut self, offset: u32, value: u8) {
        match offset {
            0 => self.select = value,
            1 => self.subselect = value,
            _ => {}
        }
    }

    pub(super) fn config(&self) -> [u8; 136] {
        let mut config = [0; 136];
        config[0] = self.select;
        config[1] = self.subselect;
        let data = &mut config[8..];
        config[2] = match (self.select, self.subselect, self.tablet) {
            (1, 0, tablet) => {
                let name: &[u8] = if tablet {
                    b"MoeRain Tablet"
                } else {
                    b"MoeRain Keyboard"
                };
                data[..name.len()].copy_from_slice(name);
                name.len() as u8
            }
            (3, 0, _) => {
                data[..8].copy_from_slice(&[6, 0, 0xf4, 0x1a, 0x52, 0x10, 1, 0]);
                8
            }
            (0x10, 0, true) => {
                data[0] = 1; // INPUT_PROP_POINTER.
                1
            }
            (0x11, 1, false) => {
                data[..11].fill(0xff); // The standard alphanumeric and numeric keypad keys.
                data[0] &= !1;
                for code in [
                    88, 96, 97, 98, 99, 100, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 119,
                    125, 126, 127,
                ] {
                    set_bit(data, code);
                }
                16
            }
            (0x11, 1, true) => {
                for code in [272, 273, 274] {
                    set_bit(data, code);
                }
                35
            }
            (0x11, 2, true) => {
                set_bit(data, 8); // REL_WHEEL.
                2
            }
            (0x11, 3, true) => {
                data[0] = 3; // ABS_X and ABS_Y.
                1
            }
            (0x11, 0x11, false) => {
                data[0] = 7; // Num Lock, Caps Lock, Scroll Lock LEDs.
                1
            }
            (0x12, 0 | 1, true) => {
                data[4..8].copy_from_slice(&ABS_MAX.to_le_bytes());
                20
            }
            _ => 0,
        };
        config
    }
}

fn set_bit(bitmap: &mut [u8], code: usize) {
    bitmap[code / 8] |= 1 << (code % 8);
}
