use crate::memory::Width;

const IO_ENABLE: u16 = 1;
const MEMORY_ENABLE: u16 = 1 << 1;
const BUS_MASTER: u16 = 1 << 2;
const INTERRUPT_DISABLE: u16 = 1 << 10;
const INTERRUPT_STATUS: u32 = 1 << 19;
const CAPABILITIES: u32 = 1 << 20;

#[derive(Clone, Copy)]
pub(crate) struct Bar {
    size: u32,
    address: u32,
    io: bool,
}

impl Bar {
    pub(crate) const fn memory(size: u32) -> Self {
        Self {
            size,
            address: 0,
            io: false,
        }
    }

    pub(crate) const fn io(size: u32) -> Self {
        Self {
            size,
            address: 0,
            io: true,
        }
    }
}

pub(crate) struct Config {
    header: [u8; 256],
    bars: [Option<Bar>; 6],
    command: u16,
    line: u8,
}

impl Config {
    pub(crate) fn new(vendor: u16, device: u16, class_revision: u32, subsystem: u32) -> Self {
        let mut header = [0; 256];
        header[0..2].copy_from_slice(&vendor.to_le_bytes());
        header[2..4].copy_from_slice(&device.to_le_bytes());
        header[8..12].copy_from_slice(&class_revision.to_le_bytes());
        header[0x2c..0x30].copy_from_slice(&subsystem.to_le_bytes());
        header[0x3d] = 1; // INTA.
        Self {
            header,
            bars: [None; 6],
            command: 0,
            line: 0,
        }
    }

    pub(crate) fn set_bar(&mut self, index: usize, bar: Bar) {
        self.bars[index] = Some(bar);
    }

    pub(crate) fn capabilities(&mut self, bytes: &[u8]) {
        self.header[0x34] = 0x40;
        self.header[0x40..0x40 + bytes.len()].copy_from_slice(bytes);
    }

    pub(crate) fn read(&self, offset: u64, width: Width, irq: bool) -> u64 {
        let word = match offset & !3 {
            4 => {
                let mut value = u32::from(self.command);
                if self.header[0x34] != 0 {
                    value |= CAPABILITIES;
                }
                if irq {
                    value |= INTERRUPT_STATUS;
                }
                value
            }
            0x10..=0x24 => {
                self.bars[bar_index(offset)].map_or(0, |bar| bar.address | u32::from(bar.io))
            }
            0x3c => u32::from(self.line) | (u32::from(self.header[0x3d]) << 8),
            aligned => self
                .header
                .get(aligned as usize..aligned as usize + 4)
                .map_or(0, |bytes| u32::from_le_bytes(bytes.try_into().unwrap())),
        };
        let shift = (offset & 3) * 8;
        u64::from((word >> shift) & field_mask(width))
    }

    pub(crate) fn write(&mut self, offset: u64, width: Width, value: u64) {
        let shift = (offset & 3) * 8;
        let mask = field_mask(width) << shift;
        let value = ((value as u32) << shift) & mask;
        match offset & !3 {
            4 => {
                self.command = ((self.command & !(mask as u16)) | value as u16)
                    & (IO_ENABLE | MEMORY_ENABLE | BUS_MASTER | INTERRUPT_DISABLE);
            }
            0x10..=0x24 => {
                if let Some(bar) = &mut self.bars[bar_index(offset)] {
                    bar.address = ((bar.address & !mask) | value) & !(bar.size - 1);
                }
            }
            0x3c if mask & 0xff != 0 => self.line = value as u8,
            _ => {}
        }
    }

    pub(crate) fn bar_offset(&self, index: usize, address: u64, io: bool) -> Option<u32> {
        let bar = self.bars[index]?;
        let enable = if io { IO_ENABLE } else { MEMORY_ENABLE };
        if bar.io != io || self.command & enable == 0 {
            return None;
        }
        let offset = address.checked_sub(u64::from(bar.address))?;
        (offset < u64::from(bar.size)).then_some(offset as u32)
    }

    pub(crate) fn bus_master(&self) -> bool {
        self.command & BUS_MASTER != 0
    }

    pub(crate) fn interrupt_enabled(&self) -> bool {
        self.command & INTERRUPT_DISABLE == 0
    }
}

fn bar_index(offset: u64) -> usize {
    ((offset - 0x10) / 4) as usize
}

fn field_mask(width: Width) -> u32 {
    u32::MAX >> (32 - width.bytes() * 8)
}
