use std::env;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use eframe::Frame;
use eframe::egui::{self, Ui};
use rfd::FileDialog;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS};
use windows_sys::Win32::Storage::Vhd::{
    CREATE_VIRTUAL_DISK_FLAG_NONE, CREATE_VIRTUAL_DISK_PARAMETERS,
    CREATE_VIRTUAL_DISK_PARAMETERS_0, CREATE_VIRTUAL_DISK_PARAMETERS_0_0,
    CREATE_VIRTUAL_DISK_VERSION_1, CreateVirtualDisk, VIRTUAL_DISK_ACCESS_CREATE,
    VIRTUAL_STORAGE_TYPE, VIRTUAL_STORAGE_TYPE_DEVICE_VHD, VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
};

use crate::launch::{VmConfig, file_error};

const OPENSBI: &str = "opensbi-riscv64-generic-fw_dynamic.bin";
const CODE: &str = "edk2-riscv-code.fd";
const VARS: &str = "edk2-riscv-vars.fd";

pub(super) fn find_firmware() -> Option<[PathBuf; 3]> {
    let local = env::current_dir().ok();
    let exe = env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_owned));
    let path = env::var_os("PATH").unwrap_or_default();
    let qemu_dirs =
        env::split_paths(&path).filter(|dir| dir.join("qemu-system-riscv64.exe").is_file());
    local
        .into_iter()
        .chain(exe)
        .chain(qemu_dirs)
        .find_map(|dir| firmware_in(&dir))
}

pub(super) fn load_firmware_folder(config: &mut VmConfig, dir: &Path) -> Result<(), String> {
    let Some([opensbi, code, vars]) = firmware_in(dir) else {
        return Err(format!(
            "The folder does not contain {OPENSBI}, {CODE}, and {VARS}."
        ));
    };
    config.opensbi = Some(opensbi);
    config.uefi = Some(code);
    config.uefi_vars = Some(vars);
    Ok(())
}

fn firmware_in(dir: &Path) -> Option<[PathBuf; 3]> {
    for folder in [dir.to_owned(), dir.join("share")] {
        let files = [OPENSBI, CODE, VARS].map(|name| folder.join(name));
        if files.iter().all(|path| path.is_file()) {
            return Some(files);
        }
    }
    None
}

pub(super) fn file_row(
    ui: &mut Ui,
    parent: &Frame,
    label: &str,
    path: &mut Option<PathBuf>,
    filter: (&str, &[&str]),
) -> bool {
    ui.horizontal(|ui| {
        ui.add_sized(
            [132.0, 23.0],
            egui::Label::new(label).truncate().halign(egui::Align::Min),
        );
        let mut changed = false;
        if ui.button("Browse…").clicked() {
            let mut dialog = FileDialog::new()
                .set_parent(parent)
                .set_title(label)
                .add_filter(filter.0, filter.1)
                .add_filter("All files", &["*"]);
            if let Some(directory) = path.as_deref().and_then(Path::parent) {
                dialog = dialog.set_directory(directory);
            }
            if let Some(picked) = dialog.pick_file() {
                changed = path.as_ref() != Some(&picked);
                *path = Some(picked);
            }
        }
        if ui
            .add_enabled(path.is_some(), egui::Button::new("Remove"))
            .clicked()
        {
            *path = None;
            changed = true;
        }
        let name = path
            .as_ref()
            .map_or_else(|| "None".into(), |path| path.to_string_lossy());
        ui.add_sized(
            [ui.available_width(), 23.0],
            egui::Label::new(name.as_ref())
                .truncate()
                .halign(egui::Align::Min),
        )
        .on_hover_text(name.as_ref());
        changed
    })
    .inner
}

pub(super) fn disk_row(
    ui: &mut Ui,
    parent: &Frame,
    label: &str,
    path: &mut Option<PathBuf>,
    writable: &mut bool,
) -> bool {
    if file_row(
        ui,
        parent,
        label,
        path,
        ("Disk images", &["vhd", "img", "raw", "bin"]),
    ) {
        *writable = false;
    }
    ui.horizontal(|ui| {
        ui.add_space(132.0 + ui.spacing().item_spacing.x);
        ui.add_enabled(
            path.is_some(),
            egui::Checkbox::new(writable, "Allow guest writes"),
        );
        ui.button("New dynamic VHD…").clicked()
    })
    .inner
}

pub(super) fn create_vhd(path: &Path, gib: u32) -> io::Result<()> {
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("vhd"))
    {
        return Err(io::Error::other(
            "Use the .vhd extension for a dynamic VHD.",
        ));
    }
    if path.try_exists()? {
        return Err(file_error(
            path,
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a file already exists at this path",
            ),
        ));
    }
    let storage = VIRTUAL_STORAGE_TYPE {
        DeviceId: VIRTUAL_STORAGE_TYPE_DEVICE_VHD,
        VendorId: VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let params = CREATE_VIRTUAL_DISK_PARAMETERS {
        Version: CREATE_VIRTUAL_DISK_VERSION_1,
        Anonymous: CREATE_VIRTUAL_DISK_PARAMETERS_0 {
            Version1: CREATE_VIRTUAL_DISK_PARAMETERS_0_0 {
                MaximumSize: u64::from(gib) << 30,
                ..Default::default()
            },
        },
    };
    let mut handle = null_mut();
    // All pointers are valid for this synchronous call; the disk is never mounted on the host.
    let result = unsafe {
        CreateVirtualDisk(
            &storage,
            wide.as_ptr(),
            VIRTUAL_DISK_ACCESS_CREATE,
            null_mut(),
            CREATE_VIRTUAL_DISK_FLAG_NONE,
            0,
            &params,
            null(),
            &mut handle,
        )
    };
    if result != ERROR_SUCCESS {
        return Err(file_error(
            path,
            io::Error::from_raw_os_error(result as i32),
        ));
    }
    unsafe { CloseHandle(handle) };
    Ok(())
}
