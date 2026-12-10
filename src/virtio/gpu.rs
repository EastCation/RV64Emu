use std::collections::HashMap;

use super::queue::Chain;
use crate::display::Frame;
use crate::memory::Ram;

const HEADER: usize = 24;
const DISPLAY_INFO: usize = HEADER + 16 * 24;
const OK: u32 = 0x1100;
const UNSPECIFIED: u32 = 0x1200;
const OUT_OF_MEMORY: u32 = 0x1201;
const INVALID_SCANOUT: u32 = 0x1202;
const INVALID_RESOURCE: u32 = 0x1203;
const INVALID_PARAMETER: u32 = 0x1205;
const MAX_MEMORY: usize = 128 * 1024 * 1024;
const MAX_BACKING_ENTRIES: usize = 65_536;

#[derive(Default)]
pub(super) struct Gpu {
    resources: HashMap<u32, Resource>,
    scanout: Option<(u32, Rect)>,
    cursor: Cursor,
    changed: bool,
}

struct Resource {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
    format: Format,
    backing: Vec<Backing>,
}

struct Backing {
    address: u64,
    start: usize,
    end: usize,
}

#[derive(Default)]
struct Cursor {
    x: i64,
    y: i64,
    hot_x: i64,
    hot_y: i64,
    resource: u32,
}

#[derive(Clone, Copy)]
struct Rect {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

impl Rect {
    fn read(bytes: &[u8]) -> Self {
        Self {
            x: word(bytes, 0) as usize,
            y: word(bytes, 4) as usize,
            width: word(bytes, 8) as usize,
            height: word(bytes, 12) as usize,
        }
    }

    fn fits(self, resource: &Resource) -> bool {
        self.width != 0
            && self.height != 0
            && self
                .x
                .checked_add(self.width)
                .is_some_and(|end| end <= resource.width)
            && self
                .y
                .checked_add(self.height)
                .is_some_and(|end| end <= resource.height)
    }
}

#[derive(Clone, Copy)]
struct Format {
    rgb: [usize; 3],
    alpha: Option<usize>,
}

impl Format {
    fn from_code(code: u32) -> Option<Self> {
        let (rgb, alpha) = match code {
            1 => ([2, 1, 0], Some(3)), // B8G8R8A8
            2 => ([2, 1, 0], None),
            3 => ([1, 2, 3], Some(0)), // A8R8G8B8
            4 => ([1, 2, 3], None),
            67 => ([0, 1, 2], Some(3)), // R8G8B8A8
            68 => ([3, 2, 1], None),    // X8B8G8R8
            121 => ([3, 2, 1], Some(0)),
            134 => ([0, 1, 2], None),
            _ => return None,
        };
        Some(Self { rgb, alpha })
    }
}

impl Gpu {
    pub(super) fn config(&self) -> [u8; 16] {
        let mut config = [0; 16];
        config[8] = 1; // One scanout; no 3D capsets.
        config
    }

    pub(super) fn reset(&mut self) {
        self.resources.clear();
        self.scanout = None;
        self.cursor = Cursor::default();
        self.changed = true;
    }

    pub(super) fn request(&mut self, queue: u16, chain: &Chain, ram: &Ram) -> u32 {
        let mut header = [0; HEADER];
        if chain.read(ram, 0, &mut header).is_none() {
            return 0;
        }
        let command = word(&header, 0);
        if queue == 1 {
            self.cursor_command(command, chain, ram);
            return 0;
        }
        if chain.writable() < HEADER {
            return 0;
        }
        let mut reply = [0; DISPLAY_INFO];
        let (code, bytes) = if command == 0x0100 && chain.writable() >= DISPLAY_INFO {
            reply[HEADER + 8..HEADER + 12].copy_from_slice(&800u32.to_le_bytes());
            reply[HEADER + 12..HEADER + 16].copy_from_slice(&600u32.to_le_bytes());
            reply[HEADER + 16] = 1; // Scanout enabled.
            (0x1101, DISPLAY_INFO)
        } else {
            let result = self.control(command, chain, ram);
            (result.err().unwrap_or(OK), HEADER)
        };
        reply[..4].copy_from_slice(&code.to_le_bytes());
        if header[4] & 1 != 0 {
            reply[4] = 1;
            reply[8..16].copy_from_slice(&header[8..16]);
        }
        chain
            .write(ram, 0, &reply[..bytes])
            .map_or(0, |()| bytes as u32)
    }

    fn control(&mut self, command: u32, chain: &Chain, ram: &Ram) -> Result<(), u32> {
        match command {
            0x0101 => self.create(&params::<16>(chain, ram)?),
            0x0102 => {
                let id = word(&params::<8>(chain, ram)?, 0);
                self.resources.remove(&id).ok_or(INVALID_RESOURCE)?;
                if self.scanout.is_some_and(|(active, _)| active == id) {
                    self.scanout = None;
                }
                if self.cursor.resource == id {
                    self.cursor.resource = 0;
                }
                self.changed = true;
                Ok(())
            }
            0x0103 => self.set_scanout(&params::<24>(chain, ram)?),
            0x0104 => {
                let args = params::<24>(chain, ram)?;
                let id = word(&args, 16);
                let resource = self.resources.get(&id).ok_or(INVALID_RESOURCE)?;
                if !Rect::read(&args).fits(resource) {
                    return Err(INVALID_PARAMETER);
                }
                self.changed |= self.scanout.is_some_and(|(active, _)| active == id)
                    || self.cursor.resource == id;
                Ok(())
            }
            0x0105 => {
                let args = params::<32>(chain, ram)?;
                let resource = self
                    .resources
                    .get_mut(&word(&args, 24))
                    .ok_or(INVALID_RESOURCE)?;
                let offset = u64::from_le_bytes(args[16..24].try_into().unwrap());
                resource.transfer(Rect::read(&args), offset, ram)
            }
            0x0106 => self.attach(chain, ram),
            0x0107 => {
                let id = word(&params::<8>(chain, ram)?, 0);
                self.resources
                    .get_mut(&id)
                    .ok_or(INVALID_RESOURCE)?
                    .backing
                    .clear();
                Ok(())
            }
            _ => Err(UNSPECIFIED),
        }
    }

    fn create(&mut self, args: &[u8; 16]) -> Result<(), u32> {
        let id = word(args, 0);
        let format = Format::from_code(word(args, 4)).ok_or(INVALID_PARAMETER)?;
        let width = word(args, 8) as usize;
        let height = word(args, 12) as usize;
        if id == 0 || self.resources.contains_key(&id) || width == 0 || height == 0 {
            return Err(INVALID_PARAMETER);
        }
        let bytes = width
            .checked_mul(height)
            .and_then(|count| count.checked_mul(4))
            .ok_or(OUT_OF_MEMORY)?;
        let allocated = self
            .resources
            .values()
            .map(|resource| resource.pixels.len())
            .sum::<usize>();
        if bytes > MAX_MEMORY - allocated || self.resources.len() == 1024 {
            return Err(OUT_OF_MEMORY);
        }
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(bytes).map_err(|_| OUT_OF_MEMORY)?;
        pixels.resize(bytes, 0);
        self.resources.insert(
            id,
            Resource {
                width,
                height,
                pixels,
                format,
                backing: Vec::new(),
            },
        );
        Ok(())
    }

    fn set_scanout(&mut self, args: &[u8; 24]) -> Result<(), u32> {
        if word(args, 16) != 0 {
            return Err(INVALID_SCANOUT);
        }
        let id = word(args, 20);
        if id == 0 {
            self.scanout = None;
        } else {
            let rect = Rect::read(args);
            if !rect.fits(self.resources.get(&id).ok_or(INVALID_RESOURCE)?) {
                return Err(INVALID_PARAMETER);
            }
            self.scanout = Some((id, rect));
        }
        self.changed = true;
        Ok(())
    }

    fn attach(&mut self, chain: &Chain, ram: &Ram) -> Result<(), u32> {
        let args = params::<8>(chain, ram)?;
        let resource = self
            .resources
            .get_mut(&word(&args, 0))
            .ok_or(INVALID_RESOURCE)?;
        let entries = word(&args, 4) as usize;
        if entries == 0
            || entries > MAX_BACKING_ENTRIES
            || chain.readable() < HEADER + 8 + entries * 16
        {
            return Err(INVALID_PARAMETER);
        }
        let mut backing = Vec::with_capacity(entries);
        let mut start = 0usize;
        for i in 0..entries {
            let mut entry = [0; 16];
            chain
                .read(ram, HEADER + 8 + i * 16, &mut entry)
                .ok_or(INVALID_PARAMETER)?;
            let address = u64::from_le_bytes(entry[..8].try_into().unwrap());
            let len = word(&entry, 8) as usize;
            if len == 0 || ram.slice(address, len).is_none() {
                return Err(INVALID_PARAMETER);
            }
            let end = start.checked_add(len).ok_or(INVALID_PARAMETER)?;
            backing.push(Backing {
                address,
                start,
                end,
            });
            start = end;
        }
        if start < resource.pixels.len() {
            return Err(INVALID_PARAMETER);
        }
        resource.backing = backing;
        Ok(())
    }

    fn cursor_command(&mut self, command: u32, chain: &Chain, ram: &Ram) {
        let Ok(args) = params::<32>(chain, ram) else {
            return;
        };
        if !matches!(command, 0x0300 | 0x0301) || word(&args, 0) != 0 {
            return;
        }
        self.cursor.x = i64::from(word(&args, 4));
        self.cursor.y = i64::from(word(&args, 8));
        if command == 0x0300 {
            self.cursor.resource = word(&args, 16);
            self.cursor.hot_x = i64::from(word(&args, 20));
            self.cursor.hot_y = i64::from(word(&args, 24));
        }
        self.changed = true;
    }

    pub(super) fn take_frame(&mut self) -> Option<Frame> {
        if !std::mem::take(&mut self.changed) {
            return None;
        }
        let Some((id, rect)) = self.scanout else {
            return Some(Frame::default());
        };
        let resource = &self.resources[&id];
        let [r, g, b] = resource.format.rgb;
        // A full conversion runs for every flushed console frame, so write
        // directly into a pre-sized buffer instead of appending per pixel.
        let mut rgba = vec![0u8; rect.width * rect.height * 4];
        for y in 0..rect.height {
            let row = ((rect.y + y) * resource.width + rect.x) * 4;
            let source = &resource.pixels[row..row + rect.width * 4];
            let destination = &mut rgba[y * rect.width * 4..(y + 1) * rect.width * 4];
            for (pixel, target) in source
                .chunks_exact(4)
                .zip(destination.chunks_exact_mut(4))
            {
                target[0] = pixel[r];
                target[1] = pixel[g];
                target[2] = pixel[b];
                target[3] = 255;
            }
        }
        let mut frame = Frame {
            width: rect.width,
            height: rect.height,
            rgba,
        };
        if let Some(cursor) = self.resources.get(&self.cursor.resource)
            && cursor.width == 64
            && cursor.height == 64
        {
            self.draw_cursor(cursor, &mut frame);
        }
        Some(frame)
    }

    fn draw_cursor(&self, cursor: &Resource, frame: &mut Frame) {
        let left = self.cursor.x - self.cursor.hot_x;
        let top = self.cursor.y - self.cursor.hot_y;
        for y in 0..64 {
            for x in 0..64 {
                let (target_x, target_y) = (left + x, top + y);
                if !(0..frame.width as i64).contains(&target_x)
                    || !(0..frame.height as i64).contains(&target_y)
                {
                    continue;
                }
                let source = ((y * 64 + x) * 4) as usize;
                let target = (target_y as usize * frame.width + target_x as usize) * 4;
                let pixel = &cursor.pixels[source..source + 4];
                let alpha = cursor
                    .format
                    .alpha
                    .map_or(255, |index| u16::from(pixel[index]));
                for (channel, source_index) in cursor.format.rgb.into_iter().enumerate() {
                    let out = &mut frame.rgba[target + channel];
                    *out = ((u16::from(pixel[source_index]) * alpha
                        + u16::from(*out) * (255 - alpha))
                        / 255) as u8;
                }
            }
        }
    }
}

impl Resource {
    fn transfer(&mut self, rect: Rect, offset: u64, ram: &Ram) -> Result<(), u32> {
        if !rect.fits(self) {
            return Err(INVALID_PARAMETER);
        }
        let stride = self.width * 4;
        let offset = usize::try_from(offset).map_err(|_| INVALID_PARAMETER)?;
        let bytes = rect.width * 4;
        let end = offset
            .checked_add((rect.height - 1) * stride + bytes)
            .ok_or(INVALID_PARAMETER)?;
        if self.backing.last().is_none_or(|entry| end > entry.end) {
            return Err(INVALID_PARAMETER);
        }
        for row in 0..rect.height {
            let source = offset + row * stride;
            let target = (rect.y + row) * stride + rect.x * 4;
            let mut output = &mut self.pixels[target..target + bytes];
            let index = self.backing.partition_point(|entry| entry.end <= source);
            let mut pos = source;
            for entry in &self.backing[index..] {
                let len = (entry.end - pos).min(output.len());
                let address = entry.address + (pos - entry.start) as u64;
                let (head, tail) = output.split_at_mut(len);
                head.copy_from_slice(ram.slice(address, len).unwrap());
                output = tail;
                pos += len;
                if output.is_empty() {
                    break;
                }
            }
        }
        Ok(())
    }
}

fn params<const N: usize>(chain: &Chain, ram: &Ram) -> Result<[u8; N], u32> {
    let mut args = [0; N];
    chain
        .read(ram, HEADER, &mut args)
        .ok_or(INVALID_PARAMETER)?;
    Ok(args)
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}
