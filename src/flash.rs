use std::io;
use std::sync::Arc;

use crate::memory::Width;

pub(crate) const FLASH_BASE: u64 = 0x2000_0000;
pub(crate) const FLASH_BANK_SIZE: usize = 32 * 1024 * 1024;
pub(crate) const VARS_BASE: u64 = FLASH_BASE + FLASH_BANK_SIZE as u64;

const ERASE_SIZE: usize = 256 * 1024;
const BUFFER_WORDS: usize = 32;
const READY: u8 = 0x80;
const PROGRAM_ERROR: u8 = 0x10;
const ERASE_ERROR: u8 = 0x20;

pub(crate) struct Flash {
    code: Vec<u8>,
    vars: Arc<[u8]>,
    command: Command,
    status: u8,
    buffer: [u32; BUFFER_WORDS],
}

#[derive(Clone, Copy)]
enum Command {
    ReadArray,
    ReadId,
    Status,
    Program,
    Erase(usize),
    Lock,
    BufferCount(usize),
    BufferData {
        start: usize,
        count: usize,
        written: usize,
    },
}

impl Flash {
    pub(crate) fn new(code: Vec<u8>, vars: Arc<[u8]>) -> io::Result<Self> {
        if code.len() != FLASH_BANK_SIZE || vars.len() != FLASH_BANK_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "UEFI code and variable flash images must each be 32 MiB",
            ));
        }
        Ok(Self {
            code,
            vars,
            command: Command::ReadArray,
            status: READY,
            buffer: [0; BUFFER_WORDS],
        })
    }

    pub(crate) fn variables(&self) -> Arc<[u8]> {
        Arc::clone(&self.vars)
    }

    pub(crate) fn fetch(&self, address: u64) -> Option<u16> {
        let offset = bank_offset(address, FLASH_BASE)?;
        Some(u16::from_le_bytes(
            self.code.get(offset..offset + 2)?.try_into().ok()?,
        ))
    }

    /// Read-only 4 KiB page from the code bank, for the block translator.
    pub(crate) fn code_page(&self, address: u64) -> Option<&[u8]> {
        let offset = bank_offset(address, FLASH_BASE)?;
        if offset % crate::memory::PAGE_SIZE != 0 {
            return None;
        }
        self.code
            .get(offset..offset + crate::memory::PAGE_SIZE)
    }

    pub(crate) fn read(&self, address: u64, width: Width) -> Option<u64> {
        if let Some(offset) = bank_offset(address, FLASH_BASE) {
            return read_array(&self.code, offset, width);
        }
        let offset = bank_offset(address, VARS_BASE)?;
        if matches!(self.command, Command::ReadArray) {
            return read_array(&self.vars, offset, width);
        }
        let low = self.response(offset);
        if width == Width::Double {
            return Some(u64::from(low) | (u64::from(self.response(offset + 4)) << 32));
        }
        let mask = u32::MAX >> (32 - width.bytes() * 8);
        Some(u64::from((low >> ((offset % 4) * 8)) & mask))
    }

    fn response(&self, offset: usize) -> u32 {
        let data = if matches!(self.command, Command::ReadId) {
            match (offset % ERASE_SIZE) / 4 {
                0 => 0x89,
                1 => 0x18,
                _ => 0,
            }
        } else {
            self.status
        };
        u32::from(data) * 0x0001_0001
    }

    pub(crate) fn write(&mut self, address: u64, width: Width, value: u64) -> Option<()> {
        let offset = bank_offset(address, VARS_BASE)?;
        if width != Width::Word || !width.aligned(address) {
            return None;
        }
        // EDK II drives two parallel 16-bit StrataFlash parts through 32-bit accesses.
        let opcode = value as u8;
        self.command = match self.command {
            Command::Program => {
                self.program(offset, value as u32);
                Command::Status
            }
            Command::Erase(block) => {
                if opcode == 0xd0 && offset / ERASE_SIZE == block / ERASE_SIZE {
                    Arc::make_mut(&mut self.vars)[block..block + ERASE_SIZE].fill(0xff);
                } else {
                    self.status |= ERASE_ERROR;
                }
                Command::Status
            }
            Command::Lock if matches!(opcode, 0x01 | 0xd0) => Command::Status,
            Command::BufferCount(start) => {
                let count = usize::from(value as u16) + 1;
                if count <= BUFFER_WORDS
                    && offset == start
                    && start.is_multiple_of(BUFFER_WORDS * 4)
                {
                    Command::BufferData {
                        start,
                        count,
                        written: 0,
                    }
                } else {
                    self.status |= PROGRAM_ERROR;
                    Command::Status
                }
            }
            Command::BufferData {
                start,
                count,
                written,
            } => {
                if written < count && offset == start + written * 4 {
                    self.buffer[written] = value as u32;
                    Command::BufferData {
                        start,
                        count,
                        written: written + 1,
                    }
                } else {
                    if written == count && opcode == 0xd0 {
                        for index in 0..count {
                            self.program(start + index * 4, self.buffer[index]);
                        }
                    } else {
                        self.status |= PROGRAM_ERROR;
                    }
                    Command::Status
                }
            }
            _ => match opcode {
                0xff => Command::ReadArray,
                0x90 => Command::ReadId,
                0x10 | 0x40 => Command::Program,
                0x20 => Command::Erase(offset & !(ERASE_SIZE - 1)),
                0x60 => Command::Lock,
                0xe8 => Command::BufferCount(offset),
                0x50 => {
                    self.status = READY;
                    Command::Status
                }
                _ => Command::Status,
            },
        };
        Some(())
    }

    fn program(&mut self, offset: usize, value: u32) {
        for (byte, data) in Arc::make_mut(&mut self.vars)[offset..offset + 4]
            .iter_mut()
            .zip(value.to_le_bytes())
        {
            *byte &= data;
        }
    }
}

fn bank_offset(address: u64, base: u64) -> Option<usize> {
    let offset = address.checked_sub(base)?;
    (offset < FLASH_BANK_SIZE as u64).then_some(offset as usize)
}

fn read_array(bank: &[u8], offset: usize, width: Width) -> Option<u64> {
    let mut bytes = [0; 8];
    bytes[..width.bytes()].copy_from_slice(bank.get(offset..offset + width.bytes())?);
    Some(u64::from_le_bytes(bytes))
}
