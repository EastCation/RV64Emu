use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

use super::SECTOR_SIZE;

const SECTOR: usize = SECTOR_SIZE as usize;
const FOOTER_COOKIE: &[u8; 8] = b"conectix";
const VERSION: u32 = 0x0001_0000;
const UNUSED: u32 = u32::MAX;
// Enough entries for a 2 TiB VHD with 512 KiB blocks. Bound metadata allocations on open.
const MAX_TABLE_ENTRIES: u64 = 1 << 22;

pub(super) struct Vhd {
    file: File,
    size: u64,
    position: u64,
    footer: [u8; SECTOR],
    footer_offset: u64,
    table_offset: u64,
    allocation: Vec<u32>,
    block_size: usize,
    bitmap: Vec<u8>,
    bitmap_offset: Option<u64>,
    failed: bool,
}

impl Vhd {
    pub(super) fn has_cookie(file: &mut File, len: u64) -> io::Result<bool> {
        let Some(footer_offset) = len.checked_sub(SECTOR_SIZE) else {
            return Ok(false);
        };
        let mut cookie = [0; 8];
        read_at(file, footer_offset, &mut cookie)?;
        if &cookie == FOOTER_COOKIE {
            return Ok(true);
        }
        // Dynamic VHDs have a backup footer at the beginning. Detect a damaged image
        // by that copy too, so it can't be opened as raw and overwritten by the guest.
        read_at(file, 0, &mut cookie)?;
        Ok(&cookie == FOOTER_COOKIE)
    }

    pub(super) fn open(mut file: File, len: u64) -> io::Result<Self> {
        let footer_offset = len
            .checked_sub(SECTOR_SIZE)
            .filter(|offset| offset.is_multiple_of(SECTOR_SIZE))
            .ok_or_else(|| invalid("invalid file length"))?;
        let mut footer = [0; SECTOR];
        read_at(&mut file, footer_offset, &mut footer)?;
        if &footer[..8] != FOOTER_COOKIE || be32(&footer, 12) != VERSION || !checksum(&footer, 64) {
            return Err(invalid("invalid footer"));
        }
        if be32(&footer, 60) != 3 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "only dynamic VHD is supported",
            ));
        }
        let size = be64(&footer, 48);
        if size == 0
            || !size.is_multiple_of(SECTOR_SIZE)
            || size / SECTOR_SIZE > u64::from(u32::MAX)
        {
            return Err(invalid("invalid virtual disk size"));
        }
        let mut header = [0; 1024];
        let header_offset = be64(&footer, 16);
        let header_end = header_offset
            .checked_add(header.len() as u64)
            .filter(|&end| {
                end <= footer_offset
                    && header_offset >= SECTOR_SIZE
                    && header_offset.is_multiple_of(SECTOR_SIZE)
            })
            .ok_or_else(|| invalid("invalid dynamic header offset"))?;
        read_at(&mut file, header_offset, &mut header)?;
        if &header[..8] != b"cxsparse" || be32(&header, 24) != VERSION || !checksum(&header, 36) {
            return Err(invalid("invalid dynamic header"));
        }
        let block_size = be32(&header, 32) as usize;
        if block_size < SECTOR || !block_size.is_power_of_two() {
            return Err(invalid("invalid block size"));
        }
        let bitmap_size = (block_size / SECTOR).div_ceil(8).next_multiple_of(SECTOR);
        let entries = u64::from(be32(&header, 28));
        if entries < size.div_ceil(block_size as u64) || entries > MAX_TABLE_ENTRIES {
            return Err(invalid("invalid block allocation table size"));
        }
        let table_offset = be64(&header, 16);
        let table_bytes = entries * 4;
        let table_end = table_offset
            .checked_add(table_bytes.next_multiple_of(SECTOR_SIZE))
            .filter(|&end| {
                end <= footer_offset
                    && table_offset >= header_end
                    && table_offset.is_multiple_of(SECTOR_SIZE)
            })
            .ok_or_else(|| invalid("invalid block allocation table offset"))?;
        let mut table = vec![0; table_bytes as usize];
        read_at(&mut file, table_offset, &mut table)?;
        let allocation: Vec<_> = table.chunks_exact(4).map(|entry| be32(entry, 0)).collect();
        let block_extent = bitmap_size as u64 + block_size as u64;
        let mut allocated: Vec<_> = allocation
            .iter()
            .copied()
            .filter(|&entry| entry != UNUSED)
            .collect();
        allocated.sort_unstable();
        let mut previous_end = table_end;
        for entry in allocated {
            let start = u64::from(entry) * SECTOR_SIZE;
            let end = start + block_extent;
            if start < previous_end || end > footer_offset {
                return Err(invalid(
                    "allocated blocks overlap metadata, each other, or the end of the file",
                ));
            }
            previous_end = end;
        }

        Ok(Self {
            file,
            size,
            position: 0,
            footer,
            footer_offset,
            table_offset,
            allocation,
            block_size,
            bitmap: vec![0; bitmap_size],
            bitmap_offset: None,
            failed: false,
        })
    }

    pub(super) fn size(&self) -> u64 {
        self.size
    }

    pub(super) fn seek(&mut self, offset: u64) {
        self.position = offset;
    }

    pub(super) fn read(&mut self, mut bytes: &mut [u8]) -> io::Result<()> {
        self.check_range(bytes.len())?;
        while !bytes.is_empty() {
            let (index, offset, count) = self.block_chunk(bytes.len());
            let (chunk, rest) = bytes.split_at_mut(count);
            let entry = self.allocation[index];
            if entry == UNUSED {
                chunk.fill(0);
            } else {
                self.read_block(u64::from(entry) * SECTOR_SIZE, offset, chunk)?;
            }
            self.position += count as u64;
            bytes = rest;
        }
        Ok(())
    }

    pub(super) fn write(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        self.check_range(bytes.len())?;
        while !bytes.is_empty() {
            let (index, offset, count) = self.block_chunk(bytes.len());
            let (chunk, rest) = bytes.split_at(count);
            let entry = self.allocation[index];
            if entry != UNUSED {
                self.write_block(u64::from(entry) * SECTOR_SIZE, offset, chunk)?;
            } else if chunk.iter().any(|&byte| byte != 0) {
                self.allocate_block(index, offset, chunk)?;
            }
            self.position += count as u64;
            bytes = rest;
        }
        Ok(())
    }

    pub(super) fn flush(&self) -> io::Result<()> {
        self.check_range(0)?;
        self.file.sync_data()
    }

    fn check_range(&self, bytes: usize) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other(
                "VHD is unavailable after an allocation rollback failed",
            ));
        }
        if bytes as u64 > self.size.saturating_sub(self.position) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "I/O past the virtual disk size",
            ));
        }
        Ok(())
    }

    fn block_chunk(&self, available: usize) -> (usize, usize, usize) {
        let index = (self.position / self.block_size as u64) as usize;
        let offset = (self.position % self.block_size as u64) as usize;
        (index, offset, (self.block_size - offset).min(available))
    }

    fn read_block(&mut self, start: u64, offset: usize, bytes: &mut [u8]) -> io::Result<()> {
        self.load_bitmap(start)?;
        let data = start + self.bitmap.len() as u64;
        let mut pos = offset;
        let end = offset + bytes.len();
        while pos < end {
            // Coalesce runs of present sectors into a single file read.
            let present = self.sector_present(pos / SECTOR);
            let mut next = ((pos / SECTOR + 1) * SECTOR).min(end);
            while next < end && self.sector_present(next / SECTOR) == present {
                next = (next + SECTOR).min(end);
            }
            let chunk = &mut bytes[pos - offset..next - offset];
            if present {
                read_at(&mut self.file, data + pos as u64, chunk)?;
            } else {
                chunk.fill(0);
            }
            pos = next;
        }
        Ok(())
    }

    fn write_block(&mut self, start: u64, offset: usize, bytes: &[u8]) -> io::Result<()> {
        self.load_bitmap(start)?;
        let data = start + self.bitmap.len() as u64;
        let end = offset + bytes.len();
        let first = offset / SECTOR;
        let last = (end - 1) / SECTOR;
        // A DMA segment can start or end inside a sector. Zero the unwritten parts
        // before marking a previously absent sector present.
        let zeros = [0; SECTOR];
        let prefix = offset % SECTOR;
        if prefix != 0 && !self.sector_present(first) {
            write_at(
                &mut self.file,
                data + (first * SECTOR) as u64,
                &zeros[..prefix],
            )?;
        }
        let suffix = end.next_multiple_of(SECTOR) - end;
        if suffix != 0 && !self.sector_present(last) {
            write_at(&mut self.file, data + end as u64, &zeros[..suffix])?;
        }
        write_at(&mut self.file, data + offset as u64, bytes)?;

        let mut changed = false;
        for sector in first..=last {
            let entry = &mut self.bitmap[sector / 8];
            let bit = 0x80 >> (sector % 8);
            changed |= *entry & bit == 0;
            *entry |= bit;
        }
        if changed {
            self.bitmap_offset = None;
            write_at(&mut self.file, start, &self.bitmap)?;
            self.bitmap_offset = Some(start);
        }
        Ok(())
    }

    fn load_bitmap(&mut self, start: u64) -> io::Result<()> {
        if self.bitmap_offset != Some(start) {
            self.bitmap_offset = None;
            read_at(&mut self.file, start, &mut self.bitmap)?;
            self.bitmap_offset = Some(start);
        }
        Ok(())
    }

    fn sector_present(&self, sector: usize) -> bool {
        self.bitmap[sector / 8] & (0x80 >> (sector % 8)) != 0
    }

    fn allocate_block(&mut self, index: usize, offset: usize, bytes: &[u8]) -> io::Result<()> {
        // Leave the old footer in place until the BAT entry is published. If allocation
        // runs out of host space, truncating to the old length restores the image.
        let start = self.footer_offset + SECTOR_SIZE;
        let entry = u32::try_from(start / SECTOR_SIZE)
            .ok()
            .filter(|&entry| entry != UNUSED)
            .ok_or_else(|| {
                io::Error::other("VHD file exceeds the block allocation table's address space")
            })?;
        let data = start + self.bitmap.len() as u64;
        let footer_offset = data + self.block_size as u64;
        self.bitmap_offset = None;
        // Growing the file zero-fills the new data range. It is safe to mark all
        // sectors present, which also matches the layout produced by QEMU.
        self.bitmap.fill(0xff);
        let append = write_at(&mut self.file, footer_offset, &self.footer)
            .and_then(|()| write_at(&mut self.file, start, &self.bitmap))
            .and_then(|()| write_at(&mut self.file, data + offset as u64, bytes));
        if let Err(error) = append {
            return self.rollback_growth(start, error);
        }

        let table_entry = self.table_offset + index as u64 * 4;
        if let Err(error) = write_at(&mut self.file, table_entry, &entry.to_be_bytes()) {
            // A short BAT write must be undone before truncating the new block.
            if let Err(restore) = write_at(&mut self.file, table_entry, &UNUSED.to_be_bytes()) {
                return self.rollback_failed(error, restore);
            }
            return self.rollback_growth(start, error);
        }
        self.allocation[index] = entry;
        self.footer_offset = footer_offset;
        self.bitmap_offset = Some(start);
        Ok(())
    }

    fn rollback_growth(&mut self, len: u64, error: io::Error) -> io::Result<()> {
        match self.file.set_len(len) {
            Ok(()) => Err(error),
            Err(restore) => self.rollback_failed(error, restore),
        }
    }

    fn rollback_failed(&mut self, error: io::Error, restore: io::Error) -> io::Result<()> {
        self.failed = true;
        Err(io::Error::other(format!(
            "VHD allocation failed: {error}; rollback failed: {restore}"
        )))
    }
}

fn read_at(file: &mut File, offset: u64, dest: &mut [u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(dest)
}

fn write_at(file: &mut File, offset: u64, data: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(data)
}

fn be32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn be64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_be_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn checksum(bytes: &[u8], offset: usize) -> bool {
    let sum = bytes[..offset]
        .iter()
        .chain(&bytes[offset + 4..])
        .map(|&byte| u32::from(byte))
        .sum::<u32>();
    be32(bytes, offset) == !sum
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("dynamic VHD: {reason}"))
}
