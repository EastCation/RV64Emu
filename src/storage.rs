mod vhd;

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use vhd::Vhd;

pub(crate) const SECTOR_SIZE: u64 = 512;

pub(crate) struct Image {
    backing: Backing,
    size: u64,
    block_size: u64,
    writable: bool,
}

enum Backing {
    Raw(File),
    Vhd(Box<Vhd>),
}

impl Image {
    pub(crate) fn open_disk(path: &Path, writable: bool) -> io::Result<Self> {
        let (mut file, size) = open_file(path, writable)?;
        let vhd_extension = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("vhd"));
        if vhd_extension || Vhd::has_cookie(&mut file, size)? {
            let vhd = Vhd::open(file, size)?;
            return Ok(Self {
                size: vhd.size(),
                backing: Backing::Vhd(Box::new(vhd)),
                block_size: SECTOR_SIZE,
                writable,
            });
        }
        Self::raw(file, size, SECTOR_SIZE, writable)
    }

    pub(crate) fn open_optical(path: &Path, block_size: u64) -> io::Result<Self> {
        let (file, size) = open_file(path, false)?;
        Self::raw(file, size, block_size, false)
    }

    fn raw(file: File, size: u64, block_size: u64, writable: bool) -> io::Result<Self> {
        if size == 0 || !size.is_multiple_of(block_size) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("media must be a nonempty raw image aligned to {block_size}-byte sectors"),
            ));
        }
        Ok(Self {
            backing: Backing::Raw(file),
            size,
            block_size,
            writable,
        })
    }

    pub(crate) fn blocks(&self) -> u64 {
        self.size / self.block_size
    }

    pub(crate) fn writable(&self) -> bool {
        self.writable
    }

    pub(crate) fn seek(&mut self, lba: u64, bytes: usize) -> Option<()> {
        let offset = lba.checked_mul(self.block_size)?;
        if offset.checked_add(bytes as u64)? > self.size {
            return None;
        }
        match &mut self.backing {
            Backing::Raw(file) => {
                file.seek(SeekFrom::Start(offset)).ok()?;
            }
            Backing::Vhd(vhd) => vhd.seek(offset),
        }
        Some(())
    }

    pub(crate) fn read(&mut self, bytes: &mut [u8]) -> io::Result<()> {
        match &mut self.backing {
            Backing::Raw(file) => file.read_exact(bytes),
            Backing::Vhd(vhd) => vhd.read(bytes),
        }
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "disk image is read-only",
            ));
        }
        match &mut self.backing {
            Backing::Raw(file) => file.write_all(bytes),
            Backing::Vhd(vhd) => vhd.write(bytes),
        }
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        if !self.writable {
            return Ok(());
        }
        match &mut self.backing {
            Backing::Raw(file) => file.sync_data(),
            Backing::Vhd(vhd) => vhd.flush(),
        }
    }
}

fn open_file(path: &Path, writable: bool) -> io::Result<(File, u64)> {
    let file = File::options().read(true).write(writable).open(path)?;
    if writable {
        file.try_lock()?;
    } else {
        file.try_lock_shared()?;
    }
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "media must be a regular file",
        ));
    }
    Ok((file, metadata.len()))
}
