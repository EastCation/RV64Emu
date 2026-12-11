use std::error::Error;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::ahci::Ahci;
use crate::board::{
    Boot, Devices, FIRMWARE_LIMIT, Machine, VIRTIO_BLOCK_SLOT, VIRTIO_GPU_SLOT,
    VIRTIO_KEYBOARD_SLOT, VIRTIO_NET_SLOT, VIRTIO_TABLET_SLOT, payload_limit,
};
use crate::demo;
use crate::flash::{FLASH_BANK_SIZE, Flash};
use crate::fw_cfg::FwCfg;
use crate::ide::Ide;
use crate::virtio::Virtio;

pub(crate) const DEFAULT_STEPS: u64 = 10_000_000;
pub(crate) const PAYLOAD_MEMORY_MIB: usize = 128;
pub(crate) const UEFI_MEMORY_MIB: usize = 512;
pub(crate) const MAX_MEMORY_MIB: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DisplayAdapter {
    #[default]
    None,
    Virtio,
    RamFramebuffer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NetBackend {
    Off,
    /// Use `MOERAIN_SLIRP_DLL`, a DLL beside the executable, or the embedded
    /// libslirp build (in that order).
    Auto,
    Dll(PathBuf),
}

impl Default for NetBackend {
    fn default() -> Self {
        Self::Auto
    }
}

impl NetBackend {
    pub(crate) fn is_on(&self) -> bool {
        !matches!(self, Self::Off)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct VmConfig {
    pub(crate) payload: Option<PathBuf>,
    pub(crate) opensbi: Option<PathBuf>,
    pub(crate) uefi: Option<PathBuf>,
    pub(crate) uefi_vars: Option<PathBuf>,
    pub(crate) sata: Option<PathBuf>,
    pub(crate) sata_cd: Option<PathBuf>,
    pub(crate) sata_write: bool,
    pub(crate) ide_disk: Option<PathBuf>,
    pub(crate) ide_write: bool,
    pub(crate) virtio_disk: Option<PathBuf>,
    pub(crate) virtio_write: bool,
    pub(crate) net: NetBackend,
    pub(crate) display: DisplayAdapter,
    pub(crate) steps: Option<u64>,
    pub(crate) memory_mib: Option<usize>,
    pub(crate) cpu_model: usize,
    /// Host translation threads; `None` uses the selected model's spec.
    pub(crate) threads: Option<usize>,
}

impl VmConfig {
    pub(crate) fn machine<W: Write + Send>(
        &self,
        console: W,
        graphical_input: bool,
        firmware_vars: Option<Arc<[u8]>>,
    ) -> Result<(Machine<W>, Option<u64>), Box<dyn Error>> {
        let model = &crate::model::MODELS[self.cpu_model.min(crate::model::MODELS.len() - 1)];
        if self.sata_write && self.sata.is_none() {
            return Err(io::Error::other("--sata-write requires --sata").into());
        }
        if self.ide_write && self.ide_disk.is_none() {
            return Err(io::Error::other("--ide-write requires --ide").into());
        }
        if self.virtio_write && self.virtio_disk.is_none() {
            return Err(io::Error::other("--virtio-write requires --virtio-blk").into());
        }
        let default_memory = if self.uefi.is_some() {
            UEFI_MEMORY_MIB
        } else {
            PAYLOAD_MEMORY_MIB
        };
        let memory_size = self
            .memory_mib
            .unwrap_or(default_memory)
            .checked_mul(1024 * 1024)
            .ok_or_else(|| io::Error::other("requested RAM size exceeds the host address space"))?;
        let firmware = self
            .opensbi
            .as_deref()
            .map(|path| read_image(path, FIRMWARE_LIMIT))
            .transpose()?;
        let sata = self
            .sata
            .as_deref()
            .map(|path| Ahci::open(path, self.sata_write).map_err(|error| file_error(path, error)))
            .transpose()?;
        let sata_cd = self
            .sata_cd
            .as_deref()
            .map(|path| Ahci::open_cd(path).map_err(|error| file_error(path, error)))
            .transpose()?;
        let ide = self
            .ide_disk
            .as_deref()
            .map(|path| Ide::open(path, self.ide_write).map_err(|error| file_error(path, error)))
            .transpose()?;
        let ramfb = self.display == DisplayAdapter::RamFramebuffer;
        let mut devices = Devices {
            sata: [sata, sata_cd],
            ide,
            fw_cfg: (self.uefi.is_some() || ramfb)
                .then(|| FwCfg::new(ramfb, model.latin, model.cores, model.threads)),
            ..Devices::default()
        };
        if let Some(path) = &self.virtio_disk {
            devices.virtio[VIRTIO_BLOCK_SLOT] = Some(
                Virtio::open_block(path, self.virtio_write)
                    .map_err(|error| file_error(path, error))?,
            );
        }
        if let NetBackend::Auto = self.net {
            devices.virtio[VIRTIO_NET_SLOT] = Some(
                Virtio::open_net(None)
                    .map_err(|error| io::Error::new(error.kind(), format!("user-mode NAT: {error}")))?,
            );
        } else if let NetBackend::Dll(path) = &self.net {
            devices.virtio[VIRTIO_NET_SLOT] =
                Some(Virtio::open_net(Some(path)).map_err(|error| file_error(path, error))?);
        }
        if self.display == DisplayAdapter::Virtio {
            devices.virtio[VIRTIO_GPU_SLOT] = Some(Virtio::gpu());
            if graphical_input {
                devices.virtio[VIRTIO_KEYBOARD_SLOT] = Some(Virtio::input(false));
                devices.virtio[VIRTIO_TABLET_SLOT] = Some(Virtio::input(true));
            }
        }

        let boot = match (&self.uefi, &self.uefi_vars) {
            (Some(code), Some(vars)) if self.payload.is_none() => {
                let opensbi =
                    firmware.ok_or_else(|| io::Error::other("--uefi requires --opensbi"))?;
                let flash_code = read_image(code, FLASH_BANK_SIZE)?;
                let flash_vars = match firmware_vars {
                    Some(bytes) => bytes,
                    None => read_image(vars, FLASH_BANK_SIZE)?.into(),
                };
                let flash = Flash::new(flash_code, flash_vars)?;
                Boot::Uefi { opensbi, flash }
            }
            (None, None) => {
                let image = match &self.payload {
                    Some(path) => read_image(path, payload_limit(memory_size, firmware.is_some()))?,
                    None => demo::payload(devices.sata[0].is_some()),
                };
                Boot::Payload {
                    image,
                    opensbi: firmware,
                }
            }
            _ => {
                return Err(io::Error::other(
                    "use --uefi and --uefi-vars together without a raw payload",
                )
                .into());
            }
        };
        let budget = self
            .steps
            .or_else(|| matches!(boot, Boot::Payload { .. }).then_some(DEFAULT_STEPS));
        let threads = self
            .threads
            .unwrap_or(model.threads as usize)
            .clamp(1, 64);
        Ok((
            Machine::new(
                boot,
                memory_size,
                devices,
                console,
                model.latin,
                model.cores as usize,
                threads,
            )?,
            budget,
        ))
    }
}

fn read_image(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let result = (|| {
        let mut data = Vec::new();
        File::open(path)?
            .take(limit as u64 + 1)
            .read_to_end(&mut data)?;
        if data.is_empty() || data.len() > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("image must be between 1 and {limit} bytes"),
            ));
        }
        Ok(data)
    })();
    result.map_err(|error| file_error(path, error))
}

pub(crate) fn file_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}
