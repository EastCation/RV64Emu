use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Default)]
pub(crate) struct Rtc {
    offset: u64,
    time_high: u32,
    alarm: u64,
    armed: bool,
    irq_pending: bool,
    irq_enabled: bool,
}

impl Rtc {
    pub(crate) fn read(&mut self, register: u64) -> u32 {
        match register {
            0x00 => {
                let now = self.now();
                self.time_high = (now >> 32) as u32;
                now as u32
            }
            0x04 => self.time_high,
            0x08 => self.alarm as u32,
            0x0c => (self.alarm >> 32) as u32,
            0x10 => u32::from(self.irq_enabled),
            0x18 => u32::from(self.armed),
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, register: u64, value: u32) {
        match register {
            0x00 | 0x04 => {
                let now = self.now();
                let updated = replace_word(now, value, (register * 8) as u32);
                self.offset = self.offset.wrapping_add(updated.wrapping_sub(now));
            }
            0x08 => {
                self.alarm = replace_word(self.alarm, value, 0);
                self.armed = true;
            }
            0x0c => self.alarm = replace_word(self.alarm, value, 32),
            0x10 => self.irq_enabled = value & 1 != 0,
            0x14 => self.armed = false,
            0x1c => self.irq_pending = false,
            _ => {}
        }
    }

    pub(crate) fn irq(&mut self) -> bool {
        if self.armed && self.now() >= self.alarm {
            self.armed = false;
            self.irq_pending = true;
        }
        self.irq_enabled && self.irq_pending
    }

    fn now(&self) -> u64 {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        (elapsed.as_nanos() as u64).wrapping_add(self.offset)
    }
}

fn replace_word(original: u64, word: u32, shift: u32) -> u64 {
    (original & !(u64::from(u32::MAX) << shift)) | (u64::from(word) << shift)
}
