use std::io;
use std::path::Path;

use crate::ata;
use crate::memory::Width;
use crate::pci::{Bar, Config};
use crate::storage::{Image, SECTOR_SIZE};

const READY: u8 = 0x50;
const BUSY: u8 = 0x80;
const DATA_REQUEST: u8 = 0x08;
const ERROR: u8 = 0x01;
const ABORT: u8 = 0x04;
const BAD_ADDRESS: u8 = 0x10;
const IO_ERROR: u8 = 0x40;
const DEVICE_SLAVE: u8 = 0x10;
const DEVICE_LBA: u8 = 0x40;
const INTERRUPT_MASK: u8 = 0x02;
const SOFTWARE_RESET: u8 = 0x04;
const HIGH_ORDER: u8 = 0x80;

/// A native PCI IDE controller with one PIO disk on the primary channel.
pub(crate) struct Ide {
    pci: Config,
    image: Image,
    error: u8,
    features: u8,
    // Each write shifts the prior byte into the high-order LBA48 task file.
    task: [u16; 4],
    device: u8,
    control: u8,
    status: u8,
    pending_irq: bool,
    transfer: Transfer,
    buffer: [u8; SECTOR_SIZE as usize],
    position: usize,
}

#[derive(Clone, Copy)]
enum Transfer {
    Idle,
    Identify,
    Read(u32),
    Write(u32),
}

impl Ide {
    pub(crate) fn open(path: &Path, writable: bool) -> io::Result<Self> {
        // Both channels are native mode; the secondary channel has no attached drives.
        let mut pci = Config::new(0xfefe, 2, 0x0101_0500, 0);
        for (index, size) in [8, 4, 8, 4].into_iter().enumerate() {
            pci.set_bar(index, Bar::io(size));
        }
        let mut controller = Self {
            pci,
            image: Image::open_disk(path, writable)?,
            error: 0,
            features: 0,
            task: [0; 4],
            device: 0,
            control: 0,
            status: 0,
            pending_irq: false,
            transfer: Transfer::Idle,
            buffer: [0; SECTOR_SIZE as usize],
            position: 0,
        };
        controller.reset();
        Ok(controller)
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.image.flush()
    }

    pub(crate) fn read_config(&self, offset: u64, width: Width) -> u64 {
        self.pci.read(offset, width, self.interrupt_pending())
    }

    pub(crate) fn write_config(&mut self, offset: u64, width: Width, value: u64) {
        self.pci.write(offset, width, value);
    }

    pub(crate) fn irq(&self) -> bool {
        self.pci.interrupt_enabled() && self.interrupt_pending()
    }

    fn interrupt_pending(&self) -> bool {
        self.pending_irq && self.control & INTERRUPT_MASK == 0
    }

    fn io_register(&self, port: u64) -> Option<(usize, u32)> {
        (0..4).find_map(|bar| Some((bar, self.pci.bar_offset(bar, port, true)?)))
    }

    pub(crate) fn read_io(&mut self, port: u64, width: Width) -> Option<u64> {
        let (bar, register) = self.io_register(port)?;
        if bar >= 2 {
            return Some(0);
        }
        if bar == 0 && register == 7 && width == Width::Byte {
            self.pending_irq = false; // Reading alternate status does not acknowledge INTRQ.
        }
        if self.device & DEVICE_SLAVE != 0 {
            return Some(0);
        }
        Some(match (bar, register, width) {
            (0, 0, Width::Half) => u64::from(self.read_word()),
            (0, 0, Width::Word) => u64::from(self.read_word()) | u64::from(self.read_word()) << 16,
            (0, 1, Width::Byte) => u64::from(self.error),
            (0, 2..=5, Width::Byte) => {
                let value = self.task[register as usize - 2];
                let shift = if self.control & HIGH_ORDER == 0 { 0 } else { 8 };
                u64::from((value >> shift) as u8)
            }
            (0, 6, Width::Byte) => u64::from(self.device),
            (0, 7, Width::Byte) | (1, 2, Width::Byte) => u64::from(self.status),
            _ => u64::MAX >> (64 - width.bytes() * 8),
        })
    }

    pub(crate) fn write_io(&mut self, port: u64, width: Width, value: u64) -> Option<()> {
        let (bar, register) = self.io_register(port)?;
        if bar == 1 && register == 2 && width == Width::Byte {
            self.set_control(value as u8);
        } else if bar == 0 && self.control & SOFTWARE_RESET == 0 {
            match (register, width) {
                (6, Width::Byte) => self.device = value as u8 | 0xa0,
                _ if self.device & DEVICE_SLAVE != 0 => {}
                (0, Width::Half) => self.write_word(value as u16),
                (0, Width::Word) => {
                    self.write_word(value as u16);
                    self.write_word((value >> 16) as u16);
                }
                (1, Width::Byte) => self.features = value as u8,
                (2..=5, Width::Byte) => {
                    let task = &mut self.task[register as usize - 2];
                    *task = (*task << 8) | u16::from(value as u8);
                }
                (7, Width::Byte) => self.command(value as u8),
                _ => {}
            }
        }
        Some(())
    }

    fn set_control(&mut self, value: u8) {
        let old = std::mem::replace(&mut self.control, value);
        if value & SOFTWARE_RESET != 0 {
            self.status = BUSY;
            self.pending_irq = false;
        } else if old & SOFTWARE_RESET != 0 {
            self.reset();
        }
    }

    fn reset(&mut self) {
        self.task = [1, 1, 0, 0];
        self.device = 0xa0;
        self.features = 0;
        self.error = 1; // Passed device diagnostics.
        self.status = READY;
        self.pending_irq = false;
        self.transfer = Transfer::Idle;
    }

    fn command(&mut self, opcode: u8) {
        self.pending_irq = false;
        self.error = 0;
        self.position = 0;
        self.transfer = Transfer::Idle;
        match opcode {
            0xec => {
                self.buffer = ata::identify(b"MoeRain IDE Disk", Some(self.image.blocks()), false);
                self.transfer = Transfer::Identify;
                self.status = READY | DATA_REQUEST;
                self.pending_irq = true;
            }
            0x20 | 0x24 | 0x30 | 0x34 | 0x40 | 0x42 => self.sectors(opcode),
            0xe7 | 0xea => {
                let result = self.flush();
                self.finish(if result.is_ok() { 0 } else { IO_ERROR });
            }
            0xef if self.features == 0x03 && matches!(self.task[0] as u8, 0 | 1 | 8..=12) => {
                self.finish(0); // Set PIO transfer mode.
            }
            0x90 => {
                self.reset();
                self.pending_irq = true;
            }
            _ => self.finish(ABORT),
        }
    }

    fn sectors(&mut self, opcode: u8) {
        let extended = matches!(opcode, 0x24 | 0x34 | 0x42);
        let writing = matches!(opcode, 0x30 | 0x34);
        if self.device & DEVICE_LBA == 0 || (writing && !self.image.writable()) {
            self.finish(ABORT);
            return;
        }
        let [count, low, mid, high] = self.task;
        let mut lba =
            u64::from(low as u8) | u64::from(mid as u8) << 8 | u64::from(high as u8) << 16;
        let count = if extended {
            lba |=
                u64::from(low >> 8) << 24 | u64::from(mid >> 8) << 32 | u64::from(high >> 8) << 40;
            if count == 0 { 65_536 } else { u32::from(count) }
        } else {
            lba |= u64::from(self.device & 0x0f) << 24;
            if count as u8 == 0 {
                256
            } else {
                u32::from(count as u8)
            }
        };
        if self
            .image
            .seek(lba, count as usize * SECTOR_SIZE as usize)
            .is_none()
        {
            self.finish(BAD_ADDRESS);
            return;
        }
        match opcode {
            0x40 | 0x42 => self.finish(0),
            _ if writing => {
                self.transfer = Transfer::Write(count);
                self.status = READY | DATA_REQUEST; // First write sector is requested without IRQ.
            }
            _ => self.prepare_read(count),
        }
    }

    fn prepare_read(&mut self, count: u32) {
        if self.image.read(&mut self.buffer).is_ok() {
            self.transfer = Transfer::Read(count);
            self.position = 0;
            self.status = READY | DATA_REQUEST;
            self.pending_irq = true;
        } else {
            self.finish(IO_ERROR);
        }
    }

    fn read_word(&mut self) -> u16 {
        if !matches!(self.transfer, Transfer::Identify | Transfer::Read(_)) {
            return 0;
        }
        let result = u16::from_le_bytes(
            self.buffer[self.position..self.position + 2]
                .try_into()
                .unwrap(),
        );
        self.position += 2;
        if self.position == self.buffer.len() {
            if let Transfer::Read(count @ 2..) = self.transfer {
                self.prepare_read(count - 1);
            } else {
                // The final read completed with the interrupt that announced this data.
                self.transfer = Transfer::Idle;
                self.status = READY;
            }
        }
        result
    }

    fn write_word(&mut self, word: u16) {
        let Transfer::Write(count) = self.transfer else {
            return;
        };
        self.buffer[self.position..self.position + 2].copy_from_slice(&word.to_le_bytes());
        self.position += 2;
        if self.position == self.buffer.len() {
            if self.image.write(&self.buffer).is_err() {
                self.finish(IO_ERROR);
            } else if count == 1 {
                self.finish(0);
            } else {
                self.transfer = Transfer::Write(count - 1);
                self.position = 0;
                self.pending_irq = true;
            }
        }
    }

    fn finish(&mut self, error: u8) {
        self.error = error;
        self.transfer = Transfer::Idle;
        self.status = READY | if error == 0 { 0 } else { ERROR };
        self.pending_irq = true;
    }
}
