use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use super::queue::Chain;
use super::slirp::{MAX_FRAME_SIZE, Slirp};
use crate::memory::Ram;

const HEADER_SIZE: usize = 12; // Modern virtio, including num_buffers.
const MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

pub(super) struct Net {
    backend: Slirp,
    next_poll: Instant,
}

impl Net {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            backend: Slirp::open(path)?,
            next_poll: Instant::now(),
        })
    }

    pub(super) fn open_auto() -> io::Result<Self> {
        Ok(Self {
            backend: Slirp::open_auto()?,
            next_poll: Instant::now(),
        })
    }

    pub(super) const FEATURES: u64 = (1 << 5) | (1 << 16); // MAC address and link status.

    pub(super) fn config(&self) -> [u8; 8] {
        let mut config = [0; 8];
        config[..6].copy_from_slice(&MAC);
        config[6] = 1; // VIRTIO_NET_S_LINK_UP.
        config
    }

    pub(super) fn reset(&mut self) {
        self.backend.frames().clear();
    }

    pub(super) fn poll(&mut self) {
        let now = Instant::now();
        if now >= self.next_poll {
            self.next_poll = now + Duration::from_millis(2);
            self.backend.poll();
        }
    }

    pub(super) fn ready(&mut self, queue: u16) -> bool {
        queue != 0 || !self.backend.frames().is_empty()
    }

    pub(super) fn request(&mut self, queue: u16, chain: &Chain, ram: &Ram) -> u32 {
        if queue == 0 {
            return self.receive(chain, ram).unwrap_or(0);
        }
        self.transmit(chain, ram);
        0
    }

    fn receive(&mut self, chain: &Chain, ram: &Ram) -> Option<u32> {
        let frames = self.backend.frames();
        let frame = frames.front()?;
        let bytes = HEADER_SIZE + frame.len();
        if chain.readable() != 0 || chain.writable() < bytes {
            return None;
        }
        let mut header = [0; HEADER_SIZE];
        header[10] = 1;
        chain.write(ram, 0, &header)?;
        chain.write(ram, HEADER_SIZE, frame)?;
        frames.pop_front();
        Some(bytes as u32)
    }

    fn transmit(&mut self, chain: &Chain, ram: &Ram) -> Option<()> {
        let bytes = chain.readable().checked_sub(HEADER_SIZE)?;
        if !(14..=MAX_FRAME_SIZE).contains(&bytes) || chain.writable() != 0 {
            return None;
        }
        let mut frame = [0; MAX_FRAME_SIZE];
        let frame = &mut frame[..bytes];
        chain.read(ram, HEADER_SIZE, frame)?;
        self.backend.transmit(frame);
        Some(())
    }
}
