use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

use crate::launch::{DisplayAdapter, MAX_MEMORY_MIB, NetBackend, PAYLOAD_MEMORY_MIB, VmConfig};
use crate::model::MODELS;

/// The part of the GUI state that is restored on the next normal launch.
pub(crate) struct Restored {
    pub(crate) config: VmConfig,
    pub(crate) uefi: bool,
    pub(crate) vhd_gib: u32,
}

/// `%APPDATA%\MoeRain RV64 Emu\settings.ini`, or `MOERAIN_SETTINGS` for tests.
pub(crate) fn path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("MOERAIN_SETTINGS") {
        return (!path.is_empty()).then(|| PathBuf::from(path));
    }
    let base = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .map(PathBuf::from)?;
    Some(base.join("MoeRain RV64 Emu").join("settings.ini"))
}

pub(crate) fn load() -> Option<Restored> {
    let text = std::fs::read_to_string(path()?).ok()?;
    Some(parse(&text))
}

pub(crate) fn save(path: &Path, text: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, path)
}

pub(crate) fn encode(config: &VmConfig, uefi: bool, vhd_gib: u32) -> String {
    let mut out = String::new();
    out.push_str("version=1\n");
    let _ = writeln!(out, "cpu_model={}", config.cpu_model);
    let _ = writeln!(
        out,
        "threads={}",
        config.threads.map(|value| value.to_string()).unwrap_or_default()
    );
    let _ = writeln!(
        out,
        "memory_mib={}",
        config
            .memory_mib
            .map(|value| value.to_string())
            .unwrap_or_default()
    );
    let _ = writeln!(out, "uefi={}", u8::from(uefi));
    let _ = writeln!(out, "vhd_gib={vhd_gib}");

    for (key, value) in [
        ("payload", &config.payload),
        ("opensbi", &config.opensbi),
        ("uefi_code", &config.uefi),
        ("uefi_vars", &config.uefi_vars),
    ] {
        let _ = writeln!(out, "{key}={}", path_value(value));
    }

    let _ = writeln!(out, "sata={}", path_value(&config.sata));
    let _ = writeln!(out, "sata_write={}", u8::from(config.sata_write));
    let _ = writeln!(out, "sata_cd={}", path_value(&config.sata_cd));
    let _ = writeln!(out, "virtio_disk={}", path_value(&config.virtio_disk));
    let _ = writeln!(out, "virtio_write={}", u8::from(config.virtio_write));
    let _ = writeln!(out, "ide_disk={}", path_value(&config.ide_disk));
    let _ = writeln!(out, "ide_write={}", u8::from(config.ide_write));

    match &config.net {
        NetBackend::Off => out.push_str("net=off\n"),
        NetBackend::Auto => out.push_str("net=auto\n"),
        NetBackend::Dll(path) => {
            out.push_str("net=dll\n");
            let _ = writeln!(out, "net_dll={}", path.to_string_lossy());
        }
    }
    let display = match config.display {
        DisplayAdapter::None => "none",
        DisplayAdapter::Virtio => "virtio",
        DisplayAdapter::RamFramebuffer => "ramfb",
    };
    let _ = writeln!(out, "display={display}");
    out
}

fn parse(text: &str) -> Restored {
    let mut config = VmConfig::default();
    // A settings file that omits the display line should still start with the
    // virtio adapter, matching a fresh GUI launch.
    config.display = DisplayAdapter::Virtio;
    let mut uefi = true;
    let mut vhd_gib = 16;
    let mut net_kind = None;
    let mut net_dll = None;

    for line in text.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "cpu_model" => config.cpu_model = value.parse().unwrap_or(0),
            "threads" => config.threads = value.parse().ok(),
            "memory_mib" => config.memory_mib = value.parse().ok(),
            "uefi" => uefi = value != "0",
            "vhd_gib" => vhd_gib = value.parse().unwrap_or(16).clamp(1, 2040),
            "payload" => config.payload = parse_path(value),
            "opensbi" => config.opensbi = parse_path(value),
            "uefi_code" => config.uefi = parse_path(value),
            "uefi_vars" => config.uefi_vars = parse_path(value),
            "sata" => config.sata = parse_path(value),
            "sata_write" => config.sata_write = value != "0",
            "sata_cd" => config.sata_cd = parse_path(value),
            "virtio_disk" => config.virtio_disk = parse_path(value),
            "virtio_write" => config.virtio_write = value != "0",
            "ide_disk" => config.ide_disk = parse_path(value),
            "ide_write" => config.ide_write = value != "0",
            "net" => net_kind = Some(value.to_owned()),
            "net_dll" => net_dll = parse_path(value),
            "display" => {
                config.display = match value {
                    "none" => DisplayAdapter::None,
                    "ramfb" => DisplayAdapter::RamFramebuffer,
                    _ => DisplayAdapter::Virtio,
                };
            }
            _ => {}
        }
    }

    config.cpu_model = config.cpu_model.min(MODELS.len() - 1);
    if let Some(memory) = config.memory_mib {
        config.memory_mib = Some(memory.clamp(PAYLOAD_MEMORY_MIB, MAX_MEMORY_MIB));
    }
    if let Some(threads) = config.threads {
        config.threads = Some(threads.clamp(1, 64));
    }
    config.net = match net_kind.as_deref() {
        Some("off") => NetBackend::Off,
        Some("dll") => net_dll.map_or(NetBackend::Auto, NetBackend::Dll),
        _ => NetBackend::Auto,
    };

    Restored {
        config,
        uefi,
        vhd_gib,
    }
}

fn parse_path(value: &str) -> Option<PathBuf> {
    (!value.is_empty()).then(|| PathBuf::from(value))
}

fn path_value(path: &Option<PathBuf>) -> String {
    path.as_ref()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip() {
        let mut config = VmConfig::default();
        config.cpu_model = 3;
        config.threads = Some(6);
        config.memory_mib = Some(2048);
        config.opensbi = Some(PathBuf::from(r"F:\qemu\share\opensbi.bin"));
        config.uefi = Some(PathBuf::from(r"F:\qemu\share\edk2-code.fd"));
        config.uefi_vars = Some(PathBuf::from(r"F:\qemu\share\edk2-vars.fd"));
        config.sata = Some(PathBuf::from(r"F:\disks\a=b.vhd"));
        config.sata_write = true;
        config.sata_cd = Some(PathBuf::from(r"F:\iso\rocky.iso"));
        config.virtio_disk = Some(PathBuf::from(r"F:\disks\virtio.vhd"));
        config.virtio_write = true;
        config.ide_disk = Some(PathBuf::from(r"F:\disks\ide.img"));
        config.net = NetBackend::Dll(PathBuf::from(r"F:\qemu\libslirp-0.dll"));
        config.display = DisplayAdapter::RamFramebuffer;

        let text = encode(&config, false, 32);
        let restored = parse(&text);
        assert_eq!(restored.config, config);
        assert!(!restored.uefi);
        assert_eq!(restored.vhd_gib, 32);
    }

    #[test]
    fn serial_only_and_network_off_survive() {
        let mut config = VmConfig::default();
        config.display = DisplayAdapter::None;
        config.net = NetBackend::Off;
        let restored = parse(&encode(&config, true, 8));
        assert_eq!(restored.config.display, DisplayAdapter::None);
        assert_eq!(restored.config.net, NetBackend::Off);
        assert!(restored.uefi);
        assert_eq!(restored.vhd_gib, 8);
    }
}
