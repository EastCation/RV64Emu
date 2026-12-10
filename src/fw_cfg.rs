#[cfg(windows)]
use crate::display::Frame;
use crate::memory::{Ram, Width};
use crate::ramfb::RamFramebuffer;
use crate::smbios::Smbios;

pub(crate) const BASE: u64 = 0x1010_0000;
pub(crate) const SIZE: u64 = 0x18;

const FILE_DIRECTORY: u16 = 0x19;
const SMBIOS_ANCHOR: u16 = 0x20;
const SMBIOS_TABLES: u16 = 0x21;
const RAMFB_FILE: u16 = 0x22;
const DMA_READ: u32 = 1 << 1;
const DMA_SKIP: u32 = 1 << 2;
const DMA_SELECT: u32 = 1 << 3;
const DMA_WRITE: u32 = 1 << 4;

/// QEMU's MMIO firmware configuration interface, as used by EDK II RiscVVirt.
pub(crate) struct FwCfg {
    directory: Vec<u8>,
    smbios: Smbios,
    ramfb: Option<RamFramebuffer>,
    selector: u16,
    position: usize,
    dma_high: u64,
}

impl FwCfg {
    pub(crate) fn new(has_ramfb: bool, cpu_name: &str, cores: u8, threads: u8) -> Self {
        let smbios = Smbios::new(cpu_name, cores, threads);
        let ramfb = has_ramfb.then(RamFramebuffer::default);
        let mut directory = (2 + u32::from(has_ramfb)).to_be_bytes().to_vec();
        add_file(
            &mut directory,
            SMBIOS_ANCHOR,
            "etc/smbios/smbios-anchor",
            &smbios.anchor,
        );
        add_file(
            &mut directory,
            SMBIOS_TABLES,
            "etc/smbios/smbios-tables",
            &smbios.tables,
        );
        if let Some(display) = &ramfb {
            add_file(&mut directory, RAMFB_FILE, "etc/ramfb", display.config());
        }
        Self {
            directory,
            smbios,
            ramfb,
            selector: 0,
            position: 0,
            dma_high: 0,
        }
    }

    pub(crate) fn read(&mut self, offset: u64, width: Width) -> u64 {
        match (offset, width) {
            (0, _) => {
                let mut bytes = [0; 8];
                self.read_data(&mut bytes[..width.bytes()]);
                u64::from_le_bytes(bytes)
            }
            (0x10, Width::Double) => u64::from_le_bytes(*b"QEMU CFG"),
            (0x10, Width::Word) => u64::from(u32::from_le_bytes(*b"QEMU")),
            (0x14, Width::Word) => u64::from(u32::from_le_bytes(*b" CFG")),
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u64, width: Width, value: u64, ram: &Ram) {
        match (offset, width) {
            (0x08, Width::Half) => self.select((value as u16).swap_bytes()),
            (0x10, Width::Double) => self.dma(value.swap_bytes(), ram),
            (0x10, Width::Word) => self.dma_high = u64::from((value as u32).swap_bytes()) << 32,
            (0x14, Width::Word) => {
                let address = self.dma_high | u64::from((value as u32).swap_bytes());
                self.dma(address, ram);
            }
            _ => {}
        }
    }

    fn select(&mut self, selector: u16) {
        self.selector = selector;
        self.position = 0;
    }

    fn read_data(&mut self, output: &mut [u8]) {
        let item: &[u8] = match self.selector {
            0 => b"QEMU",
            1 => &[3, 0, 0, 0], // Traditional I/O and DMA are available.
            FILE_DIRECTORY => &self.directory,
            SMBIOS_ANCHOR => &self.smbios.anchor,
            SMBIOS_TABLES => &self.smbios.tables,
            RAMFB_FILE => self.ramfb.as_ref().map_or(&[], RamFramebuffer::config),
            _ => &[],
        };
        let remaining = item.get(self.position..).unwrap_or_default();
        let size = output.len().min(remaining.len());
        output[..size].copy_from_slice(&remaining[..size]);
        output[size..].fill(0);
        self.position += size;
    }

    fn dma(&mut self, descriptor: u64, ram: &Ram) {
        self.dma_high = 0;
        let Some(request) = ram.slice(descriptor, 16) else {
            return;
        };
        let control = u32::from_be_bytes(request[..4].try_into().unwrap());
        let length = u32::from_be_bytes(request[4..8].try_into().unwrap()) as usize;
        let address = u64::from_be_bytes(request[8..16].try_into().unwrap());
        if control & DMA_SELECT != 0 {
            self.select((control >> 16) as u16);
        }
        let success = if control & DMA_READ != 0 {
            ram.slice_mut(address, length).is_some_and(|bytes| {
                self.read_data(bytes);
                true
            })
        } else if control & DMA_WRITE != 0 {
            let written = self.selector == RAMFB_FILE
                && self
                    .ramfb
                    .as_mut()
                    .zip(ram.slice(address, length))
                    .is_some_and(|(display, bytes)| display.write_config(self.position, bytes));
            if written {
                self.position += length;
            }
            written
        } else {
            if control & DMA_SKIP != 0 {
                self.position = self.position.saturating_add(length);
            }
            true
        };
        // Clear the command on completion or leave only the error bit set.
        ram.write(
            descriptor,
            Width::Word,
            u64::from(u32::from(!success).to_be()),
        );
    }

    #[cfg(windows)]
    pub(crate) fn take_frame(&mut self, ram: &Ram) -> Option<Frame> {
        self.ramfb.as_mut()?.take_frame(ram)
    }
}

fn add_file(directory: &mut Vec<u8>, selector: u16, name: &str, contents: &[u8]) {
    directory.extend_from_slice(&(contents.len() as u32).to_be_bytes());
    directory.extend_from_slice(&selector.to_be_bytes());
    directory.extend_from_slice(&[0; 2]); // Reserved field.
    directory.extend_from_slice(name.as_bytes());
    directory.resize(directory.len() + 56 - name.len(), 0);
}
