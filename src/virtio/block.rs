use std::io;
use std::path::Path;

use super::queue::Chain;
use crate::memory::Ram;
use crate::storage::{Image, SECTOR_SIZE};

pub(super) struct Block(Image);

impl Block {
    pub(super) fn open(path: &Path, writable: bool) -> io::Result<Self> {
        Ok(Self(Image::open_disk(path, writable)?))
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }

    pub(super) fn features(&self) -> u64 {
        let read_only = u64::from(!self.0.writable()) << 5;
        read_only | (1 << 9) // VIRTIO_BLK_F_FLUSH.
    }

    pub(super) fn config(&self) -> [u8; 8] {
        self.0.blocks().to_le_bytes()
    }

    pub(super) fn request(&mut self, chain: &Chain, ram: &Ram) -> u32 {
        const OK: u8 = 0;
        const IO_ERROR: u8 = 1;
        const UNSUPPORTED: u8 = 2;
        const ID: &[u8; 20] = b"MoeRain VirtIO Disk\0";

        let Some(status_offset) = chain.writable().checked_sub(1) else {
            return 0;
        };
        let mut header = [0; 16];
        let mut written = 0;
        let status = if chain.read(ram, 0, &mut header).is_some() {
            let command = u32::from_le_bytes(header[..4].try_into().unwrap());
            let lba = u64::from_le_bytes(header[8..].try_into().unwrap());
            let outgoing = chain.readable() - header.len();
            match command {
                0 if outgoing == 0 => {
                    let result = self.read(chain, ram, lba, status_offset);
                    if let Some(bytes) = result {
                        written = bytes;
                    }
                    if result.is_some() { OK } else { IO_ERROR }
                }
                1 if status_offset == 0 => {
                    if self.write(chain, ram, lba, outgoing).is_some() {
                        OK
                    } else {
                        IO_ERROR
                    }
                }
                4 if outgoing == 0 && status_offset == 0 => {
                    if self.flush().is_ok() {
                        OK
                    } else {
                        IO_ERROR
                    }
                }
                8 if outgoing == 0 && status_offset >= ID.len() => {
                    if chain.write(ram, 0, ID).is_some() {
                        written = ID.len() as u32;
                        OK
                    } else {
                        IO_ERROR
                    }
                }
                0 | 1 | 4 | 8 => IO_ERROR,
                _ => UNSUPPORTED,
            }
        } else {
            IO_ERROR
        };
        if chain.write(ram, status_offset, &[status]).is_some() {
            written + 1
        } else {
            0
        }
    }

    fn read(&mut self, chain: &Chain, ram: &Ram, lba: u64, bytes: usize) -> Option<u32> {
        let used = u32::try_from(bytes).ok()?;
        if !bytes.is_multiple_of(SECTOR_SIZE as usize) {
            return None;
        }
        self.0.seek(lba, bytes)?;
        chain.write_with(ram, 0, bytes, |buffer| self.0.read(buffer).ok())?;
        Some(used)
    }

    fn write(&mut self, chain: &Chain, ram: &Ram, lba: u64, bytes: usize) -> Option<()> {
        if !self.0.writable() || !bytes.is_multiple_of(SECTOR_SIZE as usize) {
            return None;
        }
        self.0.seek(lba, bytes)?;
        chain.read_with(ram, 16, bytes, |buffer| self.0.write(buffer).ok())
    }
}
