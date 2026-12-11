mod ahci;
mod ata;
mod atapi;
mod board;
mod cpu;
mod demo;
mod diag;
mod display;
mod flash;
mod fw_cfg;
#[cfg(windows)]
mod gui;
mod ide;
mod launch;
mod memory;
mod model;
mod pci;
mod plic;
mod ramfb;
mod rtc;
mod smbios;
mod storage;
mod virtio;

use std::error::Error;
use std::ffi::OsString;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc::{Receiver, sync_channel};
use std::thread;

use board::{BOARD_NAME, GuestExit};
use launch::{DEFAULT_STEPS, DisplayAdapter, MAX_MEMORY_MIB, NetBackend, PAYLOAD_MEMORY_MIB, VmConfig};

fn main() -> ExitCode {
    if let Err(error) = run() {
        eprintln!("{BOARD_NAME}: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1).peekable();
    #[cfg(windows)]
    if args.peek().is_none() {
        return gui::run_default();
    }
    if args.peek().is_some_and(|arg| arg == "--models") {
        args.next();
        if args.next().is_some() {
            return Err(io::Error::other("--models does not take arguments").into());
        }
        println!("京南处理器家族 · {BOARD_NAME}");
        for model in &model::MODELS {
            println!(
                "  {} ({}) — {} · {} · {}",
                model.name,
                model.latin,
                model.cores_threads(),
                model.isa,
                model.position
            );
        }
        println!(
            "客机型号：{}",
            model::MODELS[model::DEFAULT_MODEL].latin
        );
        return Ok(());
    }

    let mut config = VmConfig::default();
    #[cfg(windows)]
    let mut gui = false;
    #[cfg(windows)]
    let mut no_restore = false;
    let mut demo = false;
    let mut serial_stdin = false;
    let mut positional = false;
    while let Some(arg) = args.next() {
        if !positional {
            match arg.to_str() {
                Some("--help" | "-h") => {
                    print_help();
                    return Ok(());
                }
                Some("--") => {
                    positional = true;
                    continue;
                }
                #[cfg(windows)]
                Some("--gui") => {
                    gui = true;
                    continue;
                }
                #[cfg(windows)]
                Some("--no-restore") => {
                    no_restore = true;
                    continue;
                }
                Some("--demo") => {
                    demo = true;
                    continue;
                }
                Some("--opensbi") => {
                    set_path(&mut config.opensbi, &mut args, "--opensbi")?;
                    continue;
                }
                Some("--uefi") => {
                    set_path(&mut config.uefi, &mut args, "--uefi")?;
                    continue;
                }
                Some("--uefi-vars") => {
                    set_path(&mut config.uefi_vars, &mut args, "--uefi-vars")?;
                    continue;
                }
                Some("--sata") => {
                    set_path(&mut config.sata, &mut args, "--sata")?;
                    continue;
                }
                Some("--sata-cd") => {
                    set_path(&mut config.sata_cd, &mut args, "--sata-cd")?;
                    continue;
                }
                Some("--sata-write") => {
                    config.sata_write = true;
                    continue;
                }
                Some("--ide") => {
                    set_path(&mut config.ide_disk, &mut args, "--ide")?;
                    continue;
                }
                Some("--ide-write") => {
                    config.ide_write = true;
                    continue;
                }
                Some("--virtio-blk") => {
                    set_path(&mut config.virtio_disk, &mut args, "--virtio-blk")?;
                    continue;
                }
                Some("--virtio-write") => {
                    config.virtio_write = true;
                    continue;
                }
                Some("--net") => {
                    // Both `--net` (built-in libslirp) and `--net path.dll`
                    // (explicit override) are accepted.
                    let explicit = args
                        .peek()
                        .and_then(|arg| arg.to_str())
                        .is_some_and(|value| value.to_ascii_lowercase().ends_with(".dll"));
                    config.net = if explicit {
                        NetBackend::Dll(PathBuf::from(
                            args.next().expect("peeked argument is present"),
                        ))
                    } else {
                        NetBackend::Auto
                    };
                    continue;
                }
                Some("--net-dll") => {
                    let mut path = None;
                    set_path(&mut path, &mut args, "--net-dll")?;
                    config.net = NetBackend::Dll(path.expect("set_path fills the option"));
                    continue;
                }
                Some("--no-net") => {
                    config.net = NetBackend::Off;
                    continue;
                }
                Some("--gpu" | "--ramfb") => {
                    let adapter = if arg == "--gpu" {
                        DisplayAdapter::Virtio
                    } else {
                        DisplayAdapter::RamFramebuffer
                    };
                    if config.display != DisplayAdapter::None && config.display != adapter {
                        return Err(io::Error::other("choose either --gpu or --ramfb").into());
                    }
                    config.display = adapter;
                    continue;
                }
                Some("--serial-stdin") => {
                    serial_stdin = true;
                    continue;
                }
                Some("--cpu") => {
                    let value = args
                        .next()
                        .and_then(|value| value.to_str().map(str::to_owned))
                        .ok_or_else(|| io::Error::other("--cpu requires a model name or index"))?;
                    config.cpu_model = model::find(&value).ok_or_else(|| {
                        io::Error::other(format!(
                            "unknown CPU model: {value} (try --models)"
                        ))
                    })?;
                    continue;
                }
                Some("--threads") => {
                    let value = args
                        .next()
                        .and_then(|value| value.to_str()?.parse::<usize>().ok())
                        .filter(|value| (1..=64).contains(value))
                        .ok_or_else(|| {
                            io::Error::other("--threads requires a count from 1 to 64")
                        })?;
                    config.threads = Some(value);
                    continue;
                }
                Some("--memory") => {
                    let value = args
                        .next()
                        .and_then(|value| value.to_str()?.parse::<usize>().ok())
                        .filter(|value| (PAYLOAD_MEMORY_MIB..=MAX_MEMORY_MIB).contains(value))
                        .ok_or_else(|| io::Error::other(format!("--memory requires a size in MiB ({PAYLOAD_MEMORY_MIB}–{MAX_MEMORY_MIB})")))?;
                    config.memory_mib = Some(value);
                    continue;
                }
                Some("--steps") => {
                    let value = args
                        .next()
                        .and_then(|value| value.to_str()?.parse::<u64>().ok())
                        .filter(|&value| value != 0)
                        .ok_or_else(|| io::Error::other("--steps requires a positive integer"))?;
                    config.steps = Some(value);
                    continue;
                }
                Some(flag) if flag.starts_with('-') => {
                    return Err(io::Error::other(format!("unknown option: {flag}")).into());
                }
                _ => {}
            }
        }
        if config.payload.replace(PathBuf::from(arg)).is_some() {
            return Err(io::Error::other("expected at most one raw guest payload").into());
        }
    }

    if demo && (config.payload.is_some() || config.uefi.is_some() || config.uefi_vars.is_some()) {
        return Err(
            io::Error::other("--demo cannot be combined with UEFI or a raw payload").into(),
        );
    }
    #[cfg(windows)]
    if gui {
        if serial_stdin {
            return Err(
                io::Error::other("use the GUI Serial tab instead of --serial-stdin").into(),
            );
        }
        let restore = !demo && !no_restore && config == VmConfig::default();
        return gui::run(config, demo, restore);
    }

    let (mut machine, mut budget) = config.machine(io::stdout(), false, None)?;
    let input = serial_stdin.then(read_serial_stdin).transpose()?;
    loop {
        let result = machine.run(budget, input.as_ref());
        let flushed = machine.flush_disks();
        let (exit, steps) = result?;
        flushed?;
        match exit {
            GuestExit::Shutdown(0) => return Ok(()),
            GuestExit::Shutdown(code) => {
                return Err(io::Error::other(format!("guest exited with status {code}")).into());
            }
            GuestExit::Reboot => {
                budget = budget.map(|remaining| remaining - steps);
                if budget == Some(0) {
                    return Err(machine.step_limit_error().into());
                }
                if machine.cd_ejected() {
                    config.sata_cd = None;
                }
                let vars = machine.firmware_vars();
                drop(machine);
                (machine, _) = config.machine(io::stdout(), false, vars)?;
            }
        }
    }
}

fn read_serial_stdin() -> io::Result<Receiver<u8>> {
    let (tx, rx) = sync_channel(1024);
    thread::Builder::new()
        .name("uart-stdin".into())
        .spawn(move || {
            let mut input = io::stdin().lock();
            let mut buffer = [0; 256];
            loop {
                let count = match input.read(&mut buffer) {
                    Ok(0) => return,
                    Ok(count) => count,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return,
                };
                for &byte in &buffer[..count] {
                    if tx.send(byte).is_err() {
                        return;
                    }
                }
            }
        })?;
    Ok(rx)
}

fn set_path(
    target: &mut Option<PathBuf>,
    args: &mut impl Iterator<Item = OsString>,
    flag: &str,
) -> io::Result<()> {
    let path = args
        .next()
        .filter(|arg| !arg.is_empty())
        .ok_or_else(|| io::Error::other(format!("{flag} requires a file path")))?;
    if target.replace(PathBuf::from(path)).is_some() {
        return Err(io::Error::other(format!(
            "{flag} may only be specified once"
        )));
    }
    Ok(())
}

fn print_help() {
    let default = &model::MODELS[model::DEFAULT_MODEL];
    println!("{BOARD_NAME} — {} ({})", default.name, default.latin);
    println!(
        "Usage: RV64Emu [--opensbi FW_DYNAMIC.bin] [options] [PAYLOAD.bin]\n\
         \x20      RV64Emu --opensbi FW_DYNAMIC.bin --uefi CODE.fd --uefi-vars VARS.fd [options]\n\
         \n\
         PAYLOAD.bin  Raw RV64 machine-mode payload at 0x80000000, or supervisor-mode\n\
         \x20            payload at 0x80200000 when booting through OpenSBI.\n\
         --uefi       Boot RiscVVirt EDK II from a 32 MiB code flash image.\n\
         --uefi-vars  Load a 32 MiB UEFI variable template; changes are kept in RAM.\n\
         --sata       Attach a read-only SATA AHCI disk (raw or dynamic VHD).\n\
         --sata-cd    Attach a read-only SATA ATAPI CD-ROM image (2048-byte sectors).\n\
         --sata-write Persist guest writes to the attached SATA image.\n\
         --ide        Attach a read-only native PCI IDE disk (PIO; raw or dynamic VHD).\n\
         --ide-write  Persist guest writes to the attached IDE image.\n\
         --virtio-blk Attach a read-only virtio PCI disk (raw or dynamic VHD).\n\
         --virtio-write  Persist guest writes to the attached virtio disk.\n\
         --net [DLL]  Attach virtio Ethernet with built-in user-mode NAT (no DLL needed;\n\
                      an explicit libslirp DLL path overrides the bundled build).\n\
         --net-dll DLL  Use a specific libslirp 4.9+ DLL for user-mode NAT.\n\
         --no-net     Leave the virtio Ethernet device detached (default: attached).\n\
         --no-restore Start with default settings instead of the last saved GUI machine.\n\
         --gpu        Attach a 2D virtio GPU for guest firmware and OS drivers.\n\
         --ramfb      Use the UEFI RAM framebuffer for guests that need a linear framebuffer.\n\
         --serial-stdin  Send standard input bytes to the guest UART.\n\
         --cpu MODEL  Select a Jingnan processor (name, Latin name or index; see --models).\n\
         --threads N  Host JIT translation threads (1–64; defaults to the CPU model).\n\
         --memory MIB Set RAM size ({PAYLOAD_MEMORY_MIB}–{MAX_MEMORY_MIB} MiB; UEFI defaults to {} MiB).\n\
         --steps      Limit CPU steps (raw payload: {DEFAULT_STEPS} by default; UEFI: unlimited).\n\
         --demo       Run the built-in UART and optional SATA guest from the command line.\n\
         --models     List the Jingnan CPU family.\n\
         \n\
         With no boot files, command-line mode runs the built-in guest.",
        launch::UEFI_MEMORY_MIB
    );
    #[cfg(windows)]
    println!("\nWindows: double-click RV64Emu.exe or use --gui [options] to open the desktop app.");
}
