use std::io;
use std::path::Path;

use crate::storage::Image;

pub(crate) const BLOCK_SIZE: u64 = 2048;

pub(crate) struct Cdrom {
    image: Option<Image>,
    sense: Sense,
    locked: bool,
    removal_event: bool,
}

pub(crate) enum Data {
    None,
    Reply(Vec<u8>),
    Read { lba: u32, len: usize },
}

#[derive(Clone, Copy, Default)]
struct Sense {
    key: u8,
    asc: u8,
    ascq: u8,
}

impl Sense {
    const UNSUPPORTED_COMMAND: Self = Self::new(5, 0x20);
    const BAD_LBA: Self = Self::new(5, 0x21);
    const BAD_FIELD: Self = Self::new(5, 0x24);
    const WRITE_PROTECTED: Self = Self::new(7, 0x27);
    const NO_MEDIUM: Self = Self::new(2, 0x3a);
    const REMOVAL_PREVENTED: Self = Self {
        key: 5,
        asc: 0x53,
        ascq: 2,
    };

    const fn new(key: u8, asc: u8) -> Self {
        Self { key, asc, ascq: 0 }
    }
}

impl Cdrom {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let image = Image::open_optical(path, BLOCK_SIZE)?;
        u32::try_from(image.blocks()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "ATAPI image exceeds the CD-ROM block address space",
            )
        })?;
        Ok(Self {
            image: Some(image),
            sense: Sense::default(),
            locked: false,
            removal_event: false,
        })
    }

    pub(crate) fn eject(&mut self) {
        self.removal_event |= self.image.take().is_some();
        self.locked = false;
    }

    pub(crate) fn has_media(&self) -> bool {
        self.image.is_some()
    }

    pub(crate) fn image(&mut self) -> Option<&mut Image> {
        self.image.as_mut()
    }

    fn blocks(&self) -> Result<u32, Sense> {
        self.image
            .as_ref()
            .map(|image| image.blocks() as u32)
            .ok_or(Sense::NO_MEDIUM)
    }

    pub(crate) fn command(&mut self, cdb: &[u8; 12], data_out: bool) -> Result<Data, u8> {
        let response = if data_out {
            Err(Sense::WRITE_PROTECTED)
        } else {
            self.respond(cdb)
        };
        response.map_err(|sense| {
            self.sense = sense;
            (sense.key << 4) | 4 // ATA ABRT plus the SCSI sense key.
        })
    }

    fn respond(&mut self, cdb: &[u8; 12]) -> Result<Data, Sense> {
        let reply = match cdb[0] {
            0x00 => {
                self.blocks()?;
                return Ok(Data::None);
            }
            0x1b => {
                if cdb[4] & 3 == 2 {
                    if self.locked && self.has_media() {
                        return Err(Sense::REMOVAL_PREVENTED);
                    }
                    self.eject();
                }
                return Ok(Data::None);
            }
            0x1e => {
                self.locked = cdb[4] & 1 != 0;
                return Ok(Data::None);
            }
            0x35 => return Ok(Data::None),
            0x03 => {
                let sense = std::mem::take(&mut self.sense);
                let mut response = vec![0; 18];
                response[0] = 0x70;
                response[2] = sense.key;
                response[7] = 10;
                response[12] = sense.asc;
                response[13] = sense.ascq;
                limit(response, cdb[4].into())
            }
            0x12 => inquiry(cdb)?,
            0x1a | 0x5a => mode_sense(cdb, self.locked)?,
            0x25 => {
                let mut response = Vec::from((self.blocks()? - 1).to_be_bytes());
                response.extend_from_slice(&(BLOCK_SIZE as u32).to_be_bytes());
                response
            }
            0x28 => return self.read(be32(cdb, 2), u32::from(be16(cdb, 7))),
            0xa8 => return self.read(be32(cdb, 2), be32(cdb, 6)),
            0x43 => self.read_toc(cdb)?,
            0x46 => configuration(cdb, self.has_media()),
            0x4a if cdb[1] & 1 != 0 => {
                let response = if cdb[4] & 0x10 == 0 {
                    vec![0, 2, 0x80, 0x10]
                } else {
                    let event = if be16(cdb, 7) >= 8 && std::mem::take(&mut self.removal_event) {
                        3 // Media removal.
                    } else {
                        0
                    };
                    let status = if self.has_media() { 2 } else { 1 };
                    vec![0, 6, 4, 0x10, event, status, 0, 0]
                };
                limit(response, be16(cdb, 7).into())
            }
            0x4a => return Err(Sense::BAD_FIELD),
            0x2a | 0xaa => return Err(Sense::WRITE_PROTECTED),
            _ => return Err(Sense::UNSUPPORTED_COMMAND),
        };
        Ok(Data::Reply(reply))
    }

    fn read(&self, lba: u32, count: u32) -> Result<Data, Sense> {
        let blocks = self.blocks()?;
        if count == 0 {
            return Ok(Data::None);
        }
        if lba.checked_add(count).is_none_or(|end| end > blocks) {
            return Err(Sense::BAD_LBA);
        }
        let len = usize::try_from(u64::from(count) * BLOCK_SIZE).map_err(|_| Sense::BAD_FIELD)?;
        Ok(Data::Read { lba, len })
    }

    fn read_toc(&self, cdb: &[u8; 12]) -> Result<Vec<u8>, Sense> {
        let blocks = self.blocks()?;
        let format = cdb[2] & 0xf;
        let start = cdb[6];
        let msf = cdb[1] & 2 != 0;
        if format > 1 || !matches!(start, 0 | 1 | 0xaa) {
            return Err(Sense::BAD_FIELD);
        }
        let mut response = vec![0, 0, 1, 1];
        if format == 1 || start != 0xaa {
            append_track(&mut response, 1, 0, msf);
        }
        if format == 0 {
            append_track(&mut response, 0xaa, blocks, msf);
        }
        let len = (response.len() - 2) as u16;
        response[..2].copy_from_slice(&len.to_be_bytes());
        Ok(limit(response, be16(cdb, 7).into()))
    }
}

fn inquiry(cdb: &[u8; 12]) -> Result<Vec<u8>, Sense> {
    if cdb[2] != 0 {
        return Err(Sense::BAD_FIELD);
    }
    let response = if cdb[1] & 1 != 0 {
        vec![5, 0, 0, 1, 0] // Supported VPD pages; only page zero.
    } else {
        let mut response = vec![5, 0x80, 5, 2, 31, 0, 0, 0];
        response.extend_from_slice(b"MoeRain SATA CD-ROM     1.0 ");
        response
    };
    Ok(limit(response, cdb[4].into()))
}

fn mode_sense(cdb: &[u8; 12], locked: bool) -> Result<Vec<u8>, Sense> {
    let page = cdb[2] & 0x3f;
    if cdb[2] >> 6 != 0 || !matches!(page, 0x2a | 0x3f) {
        return Err(Sense::BAD_FIELD);
    }
    let ten = cdb[0] == 0x5a;
    let mut response = vec![0; if ten { 8 } else { 4 }];
    let mut capabilities = [0; 20];
    capabilities[0] = 0x2a;
    capabilities[1] = 18;
    capabilities[6] = 0x29 | (u8::from(locked) << 1); // Tray, eject and medium lock.
    capabilities[8..10].copy_from_slice(&7056u16.to_be_bytes());
    capabilities[14..16].copy_from_slice(&7056u16.to_be_bytes());
    response.extend_from_slice(&capabilities);
    if ten {
        let len = (response.len() - 2) as u16;
        response[..2].copy_from_slice(&len.to_be_bytes());
        response[3] = 0x80;
        Ok(limit(response, be16(cdb, 7).into()))
    } else {
        response[0] = (response.len() - 1) as u8;
        response[2] = 0x80;
        Ok(limit(response, cdb[4].into()))
    }
}

fn configuration(cdb: &[u8; 12], has_media: bool) -> Vec<u8> {
    let current = if has_media { 8 } else { 0 }; // CD-ROM or no current profile.
    let mut response = vec![0, 0, 0, 4, 0, 0, 0, current];
    if be16(cdb, 2) == 0 {
        response.extend_from_slice(&[0, 0, 3, 4, 0, 8, u8::from(has_media), 0]);
        response[3] = 12;
    }
    limit(response, be16(cdb, 7).into())
}

fn append_track(response: &mut Vec<u8>, track: u8, lba: u32, msf: bool) {
    response.extend_from_slice(&[0, 0x14, track, 0]);
    let position = if msf {
        let frame = u64::from(lba) + 150;
        [
            0,
            (frame / 4500) as u8,
            (frame / 75 % 60) as u8,
            (frame % 75) as u8,
        ]
    } else {
        lba.to_be_bytes()
    };
    response.extend_from_slice(&position);
}

fn limit(mut response: Vec<u8>, allocation: usize) -> Vec<u8> {
    response.truncate(allocation);
    response
}

fn be16(cdb: &[u8; 12], offset: usize) -> u16 {
    u16::from_be_bytes(cdb[offset..offset + 2].try_into().unwrap())
}

fn be32(cdb: &[u8; 12], offset: usize) -> u32 {
    u32::from_be_bytes(cdb[offset..offset + 4].try_into().unwrap())
}
