#[cfg(windows)]
use crate::display::Frame;
#[cfg(windows)]
use crate::memory::Ram;

const CONFIG_SIZE: usize = 28;

/// Linear scanout configured by EDK II through the `etc/ramfb` fw_cfg file.
#[derive(Default)]
pub(crate) struct RamFramebuffer {
    config: [u8; CONFIG_SIZE],
    #[cfg(windows)]
    last_pixels: Vec<u8>,
}

impl RamFramebuffer {
    pub(crate) fn config(&self) -> &[u8] {
        &self.config
    }

    pub(crate) fn write_config(&mut self, offset: usize, bytes: &[u8]) -> bool {
        let Some(end) = offset.checked_add(bytes.len()) else {
            return false;
        };
        let Some(target) = self.config.get_mut(offset..end) else {
            return false;
        };
        target.copy_from_slice(bytes);
        #[cfg(windows)]
        self.last_pixels.clear();
        true
    }

    #[cfg(windows)]
    pub(crate) fn take_frame(&mut self, ram: &Ram) -> Option<Frame> {
        let config = &self.config;
        let address = u64::from_be_bytes(config[..8].try_into().unwrap());
        let width = be32(config, 16) as usize;
        let height = be32(config, 20) as usize;
        let stride = be32(config, 24) as usize;
        if be32(config, 8) != u32::from_le_bytes(*b"XR24")
            || !(1..=4096).contains(&width)
            || !(1..=4096).contains(&height)
        {
            return None;
        }
        let stride = if stride == 0 { width * 4 } else { stride };
        if !(width * 4..=4096 * 4).contains(&stride) {
            return None;
        }
        let pixels = ram.slice(address, stride * height)?;
        if self.last_pixels == pixels {
            return None;
        }
        self.last_pixels.clear();
        self.last_pixels.extend_from_slice(pixels);
        let mut rgba = Vec::with_capacity(width * height * 4);
        for row in pixels.chunks_exact(stride) {
            for pixel in row[..width * 4].chunks_exact(4) {
                rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
            }
        }
        Some(Frame {
            width,
            height,
            rgba,
        })
    }
}

#[cfg(windows)]
fn be32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}
