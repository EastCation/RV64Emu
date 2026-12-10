use std::io::{self, Read};
use std::path::Path;

use crate::ata;
use crate::atapi::{self, Cdrom};
use crate::memory::{Ram, Width};
use crate::storage::{Image, SECTOR_SIZE};

pub(crate) const BAR_SIZE: u32 = 0x1000;
const PCI_MEMORY: u32 = 1 << 1;
const PCI_BUS_MASTER: u32 = 1 << 2;
const PCI_INTERRUPT_DISABLE: u32 = 1 << 10;
const PCI_INTERRUPT_STATUS: u32 = 1 << 19;

const GLOBAL_ENABLE: u32 = 1 << 31;
const GLOBAL_IRQ_ENABLE: u32 = 1 << 1;
const START: u32 = 1;
const FIS_ENABLE: u32 = 1 << 4;
const ATAPI: u32 = 1 << 24;
const D2H_IRQ: u32 = 1;
const PIO_SETUP_IRQ: u32 = 1 << 1;
const TASK_ERROR_IRQ: u32 = 1 << 30;
const TASK_READY: u32 = 0x50;
const TASK_ABORTED: u32 = 0x0451;

/// A single-port AHCI controller with synchronous commands and PCI INTx.
pub(crate) struct Ahci {
    media: Media,
    pci_command: u32,
    pci_interrupt_line: u8,
    bar: u32,
    global_control: u32,
    global_status: u32,
    port: Port,
}

enum Media {
    Disk(Image),
    Optical(Cdrom),
}

struct Port {
    list: u64,
    received_fis: u64,
    irq_status: u32,
    irq_enable: u32,
    command: u32,
    task_file: u32,
    sata_control: u32,
    issue: u32,
}

impl Default for Port {
    fn default() -> Self {
        Self {
            list: 0,
            received_fis: 0,
            irq_status: 0,
            irq_enable: 0,
            command: 0,
            task_file: TASK_READY,
            sata_control: 0,
            issue: 0,
        }
    }
}

impl Ahci {
    pub(crate) fn open(path: &Path, writable: bool) -> io::Result<Self> {
        Ok(Self::new(Media::Disk(Image::open_disk(path, writable)?)))
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        match &mut self.media {
            Media::Disk(image) => image.flush(),
            Media::Optical(_) => Ok(()),
        }
    }

    pub(crate) fn open_cd(path: &Path) -> io::Result<Self> {
        Ok(Self::new(Media::Optical(Cdrom::open(path)?)))
    }

    #[cfg(windows)]
    pub(crate) fn eject_cd(&mut self) {
        if let Media::Optical(cdrom) = &mut self.media {
            cdrom.eject();
        }
    }

    pub(crate) fn cd_ejected(&self) -> bool {
        matches!(&self.media, Media::Optical(cdrom) if !cdrom.has_media())
    }

    fn new(media: Media) -> Self {
        Self {
            media,
            pci_command: 0,
            pci_interrupt_line: 0,
            bar: 0,
            global_control: GLOBAL_ENABLE,
            global_status: 0,
            port: Port::default(),
        }
    }

    pub(crate) fn read_config(&self, offset: u64, width: Width) -> u64 {
        let value = match offset & !3 {
            // Local development PCI ID; AHCI is identified by its standard class code.
            0x00 => 0x0001_fefe,
            0x04 => {
                self.pci_command
                    | if self.interrupt_pending() {
                        PCI_INTERRUPT_STATUS
                    } else {
                        0
                    }
            }
            0x08 => 0x0106_0100,
            0x24 => self.bar,
            0x3c => 0x100 | u32::from(self.pci_interrupt_line),
            _ => 0,
        };
        let mask = u64::MAX >> (64 - width.bytes() * 8);
        u64::from(value >> ((offset & 3) * 8)) & mask
    }

    pub(crate) fn write_config(&mut self, offset: u64, width: Width, value: u64) {
        let shift = (offset & 3) * 8;
        let mask = (u32::MAX >> (32 - width.bytes() * 8)) << shift;
        let value = (value as u32) << shift;
        match offset & !3 {
            0x04 => {
                self.pci_command = ((self.pci_command & !mask) | (value & mask))
                    & (PCI_MEMORY | PCI_BUS_MASTER | PCI_INTERRUPT_DISABLE);
            }
            0x24 => self.bar = ((self.bar & !mask) | (value & mask)) & !(BAR_SIZE - 1),
            0x3c if mask & 0xff != 0 => self.pci_interrupt_line = value as u8,
            _ => {}
        }
    }

    pub(crate) fn irq(&self) -> bool {
        self.pci_command & PCI_INTERRUPT_DISABLE == 0 && self.interrupt_pending()
    }

    fn interrupt_pending(&self) -> bool {
        self.global_control & GLOBAL_IRQ_ENABLE != 0 && self.global_status != 0
    }

    pub(crate) fn mmio_offset(&self, address: u64) -> Option<u32> {
        if self.pci_command & PCI_MEMORY == 0 {
            return None;
        }
        let offset = address.checked_sub(u64::from(self.bar))?;
        (offset < u64::from(BAR_SIZE)).then_some(offset as u32)
    }

    pub(crate) fn read_register(&self, offset: u32) -> u32 {
        match offset {
            0x00 => (1 << 31) | (1 << 20), // 64-bit DMA, Gen 1, one slot, one port.
            0x04 => self.global_control,
            0x08 => self.global_status,
            0x0c => 1,
            0x10 => 0x0001_0300,
            0x100 => self.port.list as u32,
            0x104 => (self.port.list >> 32) as u32,
            0x108 => self.port.received_fis as u32,
            0x10c => (self.port.received_fis >> 32) as u32,
            0x110 => self.port.irq_status,
            0x114 => self.port.irq_enable,
            0x118 => {
                self.port.command
                    | (u32::from(self.port.command & START != 0) << 15)
                    | (u32::from(self.port.command & FIS_ENABLE != 0) << 14)
            }
            0x120 => self.port.task_file,
            0x124 => self.signature(),
            0x128 if self.port.sata_control & 0xf == 0 => 0x113,
            0x12c => self.port.sata_control,
            0x138 => self.port.issue,
            _ => 0,
        }
    }

    pub(crate) fn write_register(&mut self, offset: u32, value: u32, ram: &Ram) {
        match offset {
            0x04 if value & 1 != 0 => {
                self.global_control = GLOBAL_ENABLE;
                self.global_status = 0;
                self.port = Port::default();
            }
            0x04 => self.global_control = GLOBAL_ENABLE | (value & GLOBAL_IRQ_ENABLE),
            0x08 => self.global_status &= !(value & 1),
            0x100 if self.port.command & START == 0 => {
                self.port.list = (self.port.list & !0xffff_ffff) | u64::from(value & !0x3ff);
            }
            0x104 if self.port.command & START == 0 => {
                self.port.list = u64::from(value) << 32 | (self.port.list & 0xffff_ffff);
            }
            0x108 if self.port.command & FIS_ENABLE == 0 => {
                self.port.received_fis =
                    (self.port.received_fis & !0xffff_ffff) | u64::from(value & !0xff);
            }
            0x10c if self.port.command & FIS_ENABLE == 0 => {
                self.port.received_fis =
                    u64::from(value) << 32 | (self.port.received_fis & 0xffff_ffff);
            }
            0x110 => self.port.irq_status &= !value,
            0x114 => self.port.irq_enable = value & (D2H_IRQ | PIO_SETUP_IRQ | TASK_ERROR_IRQ),
            0x118 => self.port.command = value & (START | FIS_ENABLE | ATAPI),
            0x12c => {
                self.port.sata_control = value & 0xfff;
                if value & 0xf == 1 {
                    self.port.issue = 0;
                    self.port.task_file = TASK_READY;
                }
            }
            0x138 => self.port.issue |= value,
            _ => {}
        }
        if self.port.irq_status & self.port.irq_enable != 0 {
            self.global_status |= 1;
        }
        if matches!(offset, 0x118 | 0x12c | 0x138)
            && self.port.issue != 0
            && self.port.command & (START | FIS_ENABLE) == START | FIS_ENABLE
            && self.port.sata_control & 0xf == 0
        {
            self.complete_command(ram);
        }
    }

    fn signature(&self) -> u32 {
        match self.media {
            Media::Disk(_) => 0x0000_0101,
            Media::Optical(_) => 0xeb14_0101,
        }
    }

    fn complete_command(&mut self, ram: &Ram) {
        let fb = self.port.received_fis;
        let fis_enabled = self.pci_command & PCI_BUS_MASTER != 0 && ram.slice(fb, 0x100).is_some();
        let signature = self.signature().to_le_bytes();
        let mut pending = self.port.issue;
        let mut last_status = TASK_READY;
        let mut irq = 0;
        while pending != 0 {
            let tag = pending.trailing_zeros();
            pending &= !(1 << tag);
            self.port.issue &= !(1 << tag);
            let header = self.port.list.wrapping_add(u64::from(tag) * 32);
            let completion = if fis_enabled {
                self.execute_command(ram, header)
            } else {
                None
            };
            let (status, mut completion_irq) = match completion {
                None => (TASK_ABORTED, TASK_ERROR_IRQ),
                Some(Completion::Packet(error)) if error != 0 => {
                    (0x51 | u32::from(error) << 8, TASK_ERROR_IRQ)
                }
                _ => (TASK_READY, 0),
            };
            last_status = status;
            if fis_enabled {
                let received = ram.slice_mut(fb, 0x100).unwrap();
                if let Some(Completion::PioRead) = completion {
                    let fis = &mut received[0x20..0x34];
                    fis.fill(0);
                    fis[..4].copy_from_slice(&[0x5f, 0x60, 0x58, 0]);
                    fis[15] = TASK_READY as u8;
                    fis[16..18].copy_from_slice(&(SECTOR_SIZE as u16).to_le_bytes());
                    completion_irq |= PIO_SETUP_IRQ;
                }
                let fis = &mut received[0x40..0x54];
                fis.fill(0);
                fis[..4].copy_from_slice(&[0x34, 0x40, status as u8, (status >> 8) as u8]);
                match completion {
                    Some(Completion::Reset) => {
                        fis[4..7].copy_from_slice(&signature[1..]);
                        fis[12] = signature[0];
                    }
                    Some(Completion::Packet(_)) => fis[12] = 3, // Command complete: C/D and I/O.
                    _ => {}
                }
                completion_irq |= D2H_IRQ;
            }
            irq |= completion_irq;
        }
        self.port.task_file = last_status;
        self.port.irq_status |= irq;
        if self.port.irq_status & self.port.irq_enable != 0 {
            self.global_status |= 1;
        }
    }

    fn execute_command(&mut self, ram: &Ram, header: u64) -> Option<Completion> {
        let flags = ram.read(header, Width::Word)? as u32;
        let prdbc = header.checked_add(4)?;
        ram.write(prdbc, Width::Word, 0)?;
        let table = ram.read(header.checked_add(8)?, Width::Double)?;
        let fis_len = flags & 0x1f;
        if !(5..=16).contains(&fis_len) || table & 127 != 0 {
            return None;
        }
        let fis: [u8; 20] = ram.slice(table, 20)?.try_into().ok()?;
        if fis[0] != 0x27 || fis[1] & 0x7f != 0 {
            return None;
        }
        if fis[1] == 0 {
            return Some(Completion::Reset);
        }
        let packet = flags & 0x20 != 0;
        if packet != (fis[2] == 0xa0) {
            return None;
        }

        let descriptors = Descriptors {
            address: table.checked_add(0x80)?,
            count: flags >> 16,
            transferred: prdbc,
        };
        let host_to_disk = flags & 0x40 != 0;
        let completion = match (&mut self.media, fis[2], host_to_disk) {
            (Media::Disk(_), 0xec, false) | (Media::Optical(_), 0xa1, false) => {
                let identify = self.identify();
                let mut source = identify.as_slice();
                descriptors.transfer(ram, identify.len(), |data| source.read_exact(data))?;
                Completion::PioRead
            }
            (Media::Optical(_), 0x08, false) => Completion::Reset,
            (Media::Optical(cdrom), 0xa0, _) => {
                let cdb = ram.slice(table.checked_add(0x40)?, 12)?.try_into().ok()?;
                Self::packet_command(cdrom, ram, &descriptors, &cdb, host_to_disk)?
            }
            (Media::Disk(image), 0x20 | 0x24 | 0x25 | 0xc8, false) => {
                let bytes = Self::seek_range(image, &fis)?;
                descriptors.transfer(ram, bytes, |data| image.read(data))?;
                if matches!(fis[2], 0x20 | 0x24) {
                    Completion::PioRead
                } else {
                    Completion::Register
                }
            }
            (Media::Disk(image), 0x30 | 0x34 | 0x35 | 0xca, true) if image.writable() => {
                let bytes = Self::seek_range(image, &fis)?;
                descriptors.transfer(ram, bytes, |data| image.write(data))?;
                Completion::Register
            }
            (_, 0xef, false) if fis[3] == 0x03 => Completion::Register, // Set transfer mode.
            (Media::Disk(image), 0xe7 | 0xea, false) => {
                image.flush().ok()?;
                Completion::Register
            }
            _ => return None,
        };
        Some(completion)
    }

    fn packet_command(
        cdrom: &mut Cdrom,
        ram: &Ram,
        descriptors: &Descriptors,
        cdb: &[u8; 12],
        host_to_disk: bool,
    ) -> Option<Completion> {
        match cdrom.command(cdb, host_to_disk) {
            Ok(atapi::Data::None) => {}
            Ok(atapi::Data::Reply(data)) => {
                let mut reply = data.as_slice();
                descriptors.transfer(ram, data.len(), |bytes| reply.read_exact(bytes))?;
            }
            Ok(atapi::Data::Read { lba, len }) => {
                let image = cdrom.image()?;
                image.seek(lba.into(), len)?;
                descriptors.transfer(ram, len, |bytes| image.read(bytes))?;
            }
            Err(error) => return Some(Completion::Packet(error)),
        }
        Some(Completion::Packet(0))
    }

    fn seek_range(image: &mut Image, fis: &[u8; 20]) -> Option<usize> {
        if fis[7] & 0x40 == 0 {
            return None;
        }
        let (lba, count) = sector_range(fis);
        let bytes = (count * SECTOR_SIZE) as usize;
        image.seek(lba, bytes)?;
        Some(bytes)
    }

    fn identify(&self) -> [u8; 512] {
        match &self.media {
            Media::Disk(image) => ata::identify(b"MoeRain SATA Disk", Some(image.blocks()), true),
            Media::Optical(_) => ata::identify(b"MoeRain SATA CD-ROM", None, true),
        }
    }
}

enum Completion {
    Register,
    PioRead,
    Reset,
    Packet(u8),
}

fn sector_range(fis: &[u8; 20]) -> (u64, u64) {
    let low = u64::from_le_bytes([fis[4], fis[5], fis[6], 0, 0, 0, 0, 0]);
    if matches!(fis[2], 0x24 | 0x25 | 0x34 | 0x35) {
        let high = u64::from_le_bytes([0, 0, 0, fis[8], fis[9], fis[10], 0, 0]);
        let count = u16::from_le_bytes([fis[12], fis[13]]);
        (
            low | high,
            if count == 0 { 65536 } else { u64::from(count) },
        )
    } else {
        let high = u64::from(fis[7] & 0xf) << 24;
        (
            low | high,
            if fis[12] == 0 {
                256
            } else {
                u64::from(fis[12])
            },
        )
    }
}

struct Descriptors {
    address: u64,
    count: u32,
    transferred: u64,
}

impl Descriptors {
    fn segments(&self, ram: &Ram, mut remaining: usize) -> Option<Vec<(u64, usize)>> {
        let mut segments = Vec::new();
        for index in 0..self.count {
            let entry = self.address.checked_add(u64::from(index) * 16)?;
            let target = ram.read(entry, Width::Double)?;
            let count = (ram.read(entry.checked_add(12)?, Width::Word)? & 0x3f_ffff) + 1;
            if target & 1 != 0 || count & 1 != 0 {
                return None;
            }
            let length = (count as usize).min(remaining);
            ram.slice(target, length)?;
            segments.push((target, length));
            remaining -= length;
            if remaining == 0 {
                return Some(segments);
            }
        }
        None
    }

    fn transfer(
        &self,
        ram: &Ram,
        bytes: usize,
        mut copy: impl FnMut(&mut [u8]) -> io::Result<()>,
    ) -> Option<()> {
        if bytes == 0 {
            return Some(());
        }
        // Resolve every guest address before starting disk I/O, including scatter/gather writes.
        let segments = self.segments(ram, bytes)?;
        let mut transferred = 0;
        for (target, length) in segments {
            copy(ram.slice_mut(target, length)?).ok()?;
            transferred += length;
            ram.write(self.transferred, Width::Word, transferred as u64)?;
        }
        Some(())
    }
}
