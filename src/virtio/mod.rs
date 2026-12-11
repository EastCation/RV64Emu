mod block;
mod gpu;
mod input;
#[cfg(windows)]
mod net;

mod queue;
#[cfg(windows)]
mod slirp;

use std::io;
use std::path::Path;

#[cfg(windows)]
use crate::display::Frame;
use crate::memory::{Ram, Width};
use crate::pci::{Bar, Config};

use block::Block;
use gpu::Gpu;
use input::Input;
#[cfg(windows)]
pub(crate) use input::{ABS_MAX, InputEvent};
#[cfg(windows)]
use net::Net;
use queue::{Chain, MAX_SIZE, Queue};

const BAR_SIZE: u32 = 0x1000;
const COMMON: u32 = 0;
const COMMON_LEN: usize = 56;
const NOTIFY: u32 = 0x80;
const ISR: u32 = 0x100;
const DEVICE: u32 = 0x200;
const VERSION_1: u64 = 1 << 32;
const DRIVER_OK: u8 = 4;
const FEATURES_OK: u8 = 8;
const NEEDS_RESET: u8 = 64;
const FAILED: u8 = 128;

pub(crate) struct Virtio {
    pci: Config,
    device: Device,
    queues: Vec<Queue>,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    status: u8,
    isr: u8,
    queue_select: u16,
}

enum Device {
    Block(Block),
    Gpu(Gpu),
    Input(Input),
    #[cfg(windows)]
    Net(Net),
}

impl Device {
    fn features(&self) -> u64 {
        VERSION_1
            | match self {
                Self::Block(block) => block.features(),
                Self::Gpu(_) => 0,
                Self::Input(_) => 0,
                #[cfg(windows)]
                Self::Net(_) => Net::FEATURES,
            }
    }

    fn config(&self, offset: usize, width: Width) -> u64 {
        match self {
            Self::Block(block) => read_bytes(&block.config(), offset, width),
            Self::Gpu(gpu) => read_bytes(&gpu.config(), offset, width),
            Self::Input(input) => read_bytes(&input.config(), offset, width),
            #[cfg(windows)]
            Self::Net(net) => read_bytes(&net.config(), offset, width),
        }
    }

    fn request(&mut self, queue: u16, chain: &Chain, ram: &Ram) -> u32 {
        match self {
            Self::Block(block) => block.request(chain, ram),
            Self::Gpu(gpu) => gpu.request(queue, chain, ram),
            Self::Input(input) => input.request(queue, chain, ram),
            #[cfg(windows)]
            Self::Net(net) => net.request(queue, chain, ram),
        }
    }

    fn ready(&mut self, queue: u16) -> bool {
        match self {
            Self::Input(input) => input.ready(queue),
            #[cfg(windows)]
            Self::Net(net) => net.ready(queue),
            _ => true,
        }
    }
}

impl Virtio {
    pub(crate) fn open_block(path: &Path, writable: bool) -> io::Result<Self> {
        let device = Device::Block(Block::open(path, writable)?);
        Ok(Self::new(device, 2, 0x0100_0001, 1, 8))
    }

    pub(crate) fn gpu() -> Self {
        Self::new(Device::Gpu(Gpu::default()), 16, 0x0380_0001, 2, 16)
    }

    pub(crate) fn input(tablet: bool) -> Self {
        Self::new(Device::Input(Input::new(tablet)), 18, 0x0980_0001, 2, 136)
    }

    #[cfg(windows)]
    pub(crate) fn input_events(&mut self, events: &[InputEvent], ram: &Ram) {
        if self.status & DRIVER_OK != 0
            && let Device::Input(input) = &mut self.device
        {
            input.enqueue(events);
            self.process(0, ram);
        }
    }

    #[cfg(windows)]
    pub(crate) fn take_frame(&mut self) -> Option<Frame> {
        match &mut self.device {
            Device::Gpu(gpu) => gpu.take_frame(),
            _ => None,
        }
    }

    #[cfg(windows)]
    pub(crate) fn flush(&mut self) -> io::Result<()> {
        match &mut self.device {
            Device::Block(block) => block.flush(),
            _ => Ok(()),
        }
    }

    #[cfg(windows)]
    pub(crate) fn open_net(path: Option<&Path>) -> io::Result<Self> {
        let net = match path {
            Some(path) => Net::open(path)?,
            None => Net::open_auto()?,
        };
        Ok(Self::new(Device::Net(net), 1, 0x0200_0001, 2, 8))
    }

    #[cfg(not(windows))]
    pub(crate) fn open_net(_: Option<&Path>) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the libslirp network backend requires Windows",
        ))
    }

    pub(crate) fn poll(&mut self, _ram: &Ram) {
        #[cfg(windows)]
        if let Device::Net(net) = &mut self.device {
            net.poll();
            self.process(0, _ram);
        }
    }

    fn new(device: Device, id: u16, class_revision: u32, queues: u16, config_len: u32) -> Self {
        const VENDOR: u16 = 0x1af4;
        let pci_id = 0x1040 + id;
        let mut pci = Config::new(
            VENDOR,
            pci_id,
            class_revision,
            (u32::from(0x40 + id) << 16) | u32::from(VENDOR),
        );
        pci.set_bar(0, Bar::memory(BAR_SIZE));

        let mut caps = Vec::with_capacity(68);
        append_cap(&mut caps, 0x50, 16, 1, COMMON, COMMON_LEN as u32);
        append_cap(&mut caps, 0x64, 20, 2, NOTIFY, u32::from(queues) * 4);
        caps.extend_from_slice(&4u32.to_le_bytes()); // Queue notify address multiplier.
        append_cap(&mut caps, 0x74, 16, 3, ISR, 1);
        append_cap(&mut caps, 0, 16, 4, DEVICE, config_len);
        pci.capabilities(&caps);

        Self {
            pci,
            device,
            queues: (0..queues).map(|_| Queue::default()).collect(),
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            status: 0,
            isr: 0,
            queue_select: 0,
        }
    }

    pub(crate) fn read_config(&self, offset: u64, width: Width) -> u64 {
        self.pci.read(offset, width, self.isr != 0)
    }

    pub(crate) fn write_config(&mut self, offset: u64, width: Width, value: u64) {
        self.pci.write(offset, width, value);
    }

    pub(crate) fn mmio_offset(&self, address: u64) -> Option<u32> {
        self.pci.bar_offset(0, address, false)
    }

    pub(crate) fn irq(&self) -> bool {
        self.isr != 0 && self.pci.interrupt_enabled()
    }

    pub(crate) fn read(&mut self, offset: u32, width: Width) -> u64 {
        match offset {
            0..=55 => read_bytes(&self.common_config(), offset as usize, width),
            ISR => u64::from(std::mem::take(&mut self.isr)),
            DEVICE.. => self.device.config((offset - DEVICE) as usize, width),
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, width: Width, value: u64, ram: &Ram) {
        match (offset, width) {
            (0, Width::Word) => self.device_feature_select = value as u32,
            (8, Width::Word) => self.driver_feature_select = value as u32,
            (12, Width::Word)
                if self.status & FEATURES_OK == 0 && self.driver_feature_select < 2 =>
            {
                let shift = 32 * self.driver_feature_select;
                let mask = u64::from(u32::MAX) << shift;
                self.driver_features =
                    (self.driver_features & !mask) | (u64::from(value as u32) << shift);
            }
            (20, Width::Byte) => self.set_status(value as u8),
            (22, Width::Half) => self.queue_select = value as u16,
            (NOTIFY..=0xff, Width::Half | Width::Word) if offset.is_multiple_of(4) => {
                let queue = ((offset - NOTIFY) / 4) as u16;
                if value as u16 == queue {
                    self.process(queue, ram);
                }
            }
            (24..=55, _) => {
                if let Some(queue) = self.queues.get_mut(usize::from(self.queue_select))
                    && !queue.enabled
                {
                    match (offset, width) {
                        (24, Width::Half) if value <= u64::from(MAX_SIZE) => {
                            queue.size = value as u16
                        }
                        (28, Width::Half) if value == 1 => queue.enable(ram),
                        (32 | 36, _) => {
                            address_write(&mut queue.descriptors, offset - 32, width, value)
                        }
                        (40 | 44, _) => {
                            address_write(&mut queue.available, offset - 40, width, value)
                        }
                        (48 | 52, _) => address_write(&mut queue.used, offset - 48, width, value),
                        _ => {}
                    }
                }
            }
            (DEVICE..=0x201, Width::Byte) => {
                if let Device::Input(input) = &mut self.device {
                    input.select(offset - DEVICE, value as u8);
                }
            }
            _ => {}
        }
    }

    fn set_status(&mut self, status: u8) {
        if status == 0 {
            self.status = 0;
            self.isr = 0;
            self.device_feature_select = 0;
            self.driver_feature_select = 0;
            self.driver_features = 0;
            self.queue_select = 0;
            self.queues.fill_with(Queue::default);
            match &mut self.device {
                Device::Gpu(gpu) => gpu.reset(),
                Device::Input(input) => input.reset(),
                #[cfg(windows)]
                Device::Net(net) => net.reset(),
                Device::Block(_) => {}
            }
            return;
        }
        self.status = status | (self.status & NEEDS_RESET);
        if self.driver_features & !self.device.features() != 0
            || self.driver_features & VERSION_1 == 0
        {
            self.status &= !FEATURES_OK;
        }
    }

    fn common_config(&self) -> [u8; COMMON_LEN] {
        let mut config = [0; COMMON_LEN];
        let offered = feature_word(self.device.features(), self.device_feature_select);
        let negotiated = feature_word(self.driver_features, self.driver_feature_select);
        config[0..4].copy_from_slice(&self.device_feature_select.to_le_bytes());
        config[4..8].copy_from_slice(&offered.to_le_bytes());
        config[8..12].copy_from_slice(&self.driver_feature_select.to_le_bytes());
        config[12..16].copy_from_slice(&negotiated.to_le_bytes());
        config[16..18].fill(0xff); // No MSI-X vectors; use PCI INTx.
        config[18..20].copy_from_slice(&(self.queues.len() as u16).to_le_bytes());
        config[20] = self.status;
        config[22..24].copy_from_slice(&self.queue_select.to_le_bytes());
        config[26..28].fill(0xff);
        if let Some(queue) = self.queues.get(usize::from(self.queue_select)) {
            config[24..26].copy_from_slice(&queue.size.to_le_bytes());
            config[28] = u8::from(queue.enabled);
            config[30..32].copy_from_slice(&self.queue_select.to_le_bytes());
            config[32..40].copy_from_slice(&queue.descriptors.to_le_bytes());
            config[40..48].copy_from_slice(&queue.available.to_le_bytes());
            config[48..56].copy_from_slice(&queue.used.to_le_bytes());
        }
        config
    }

    fn process(&mut self, index: u16, ram: &Ram) {
        if self.status & (FEATURES_OK | DRIVER_OK | NEEDS_RESET | FAILED) != FEATURES_OK | DRIVER_OK
            || !self.pci.bus_master()
        {
            return;
        }
        let Some(queue) = self
            .queues
            .get_mut(usize::from(index))
            .filter(|queue| queue.enabled)
        else {
            return;
        };
        let Some(pending) = queue.pending(ram) else {
            self.status |= NEEDS_RESET;
            self.isr |= 2;
            return;
        };
        for _ in 0..pending {
            if !self.device.ready(index) {
                break;
            }
            let (head, chain) = queue.pop(ram);
            let written = chain.map_or(0, |chain| self.device.request(index, &chain, ram));
            if queue.complete(ram, head, written) {
                self.isr |= 1;
            }
        }
    }
}

fn append_cap(caps: &mut Vec<u8>, next: u8, length: u8, kind: u8, offset: u32, size: u32) {
    caps.extend_from_slice(&[9, next, length, kind, 0, 0, 0, 0]);
    caps.extend_from_slice(&offset.to_le_bytes());
    caps.extend_from_slice(&size.to_le_bytes());
}

fn feature_word(bits: u64, index: u32) -> u32 {
    if index < 2 {
        (bits >> (32 * index)) as u32
    } else {
        0
    }
}

fn address_write(address: &mut u64, offset: u32, width: Width, value: u64) {
    match (offset, width) {
        (0, Width::Double) => *address = value,
        (0, Width::Word) => *address = (*address & !0xffff_ffff) | u64::from(value as u32),
        (4, Width::Word) => *address = (*address & 0xffff_ffff) | (value << 32),
        _ => {}
    }
}

fn read_bytes(bytes: &[u8], offset: usize, width: Width) -> u64 {
    let mut value = [0; 8];
    if let Some(data) = bytes.get(offset..) {
        let len = data.len().min(width.bytes());
        value[..len].copy_from_slice(&data[..len]);
    }
    u64::from_le_bytes(value)
}
