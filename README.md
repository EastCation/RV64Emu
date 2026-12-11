# MoeRain RV64 Emu

A Windows-first RV64 whole-machine emulator in the spirit of 86Box: a
from-scratch RISC-V CPU core plus JIT, QEMU `virt`-compatible devices, and a
desktop GUI that can boot UEFI firmware, install Debian from the official
riscv64 netinst ISO, and run Rocky Linux 10 from an official riscv64 disk
image on its own virtual hard disk.

Board model: **MoeRain RV64 Emu**. The guest device tree is compatible with
`riscv-virtio`, so standard OpenSBI / EDK II / Debian payloads work unchanged.

## Highlights

- Custom RV64 JIT: basic-block translation to an internal IR, executed from a
  cache; one host thread per guest hart runs in parallel over shared RAM.
- ISA: RV64I + M + A + F + D + C, Zba/Zbb/Zbs, Zicntr/Zicsr/Zifencei,
  Sv39/Svadu, unaligned loads/stores, LR/SC and AMOs.
- Firmware: OpenSBI `fw_dynamic`, EDK II RiscVVirt (code + variable flash),
  UEFI Shell, GRUB and Linux EFI stub.
- Devices: UART 8250 with RX, PLIC, CLINT (per-hart `mtimecmp`/MSIP), Goldfish
  RTC, PCIe ECAM, virtio-gpu, virtio-blk, virtio-net (built-in libslirp NAT),
  PCI IDE, SATA AHCI, ATAPI CD-ROM, virtio keyboard/tablet.
- Storage: raw images and dynamic VHDs; read-only by default, with an explicit
  opt-in to persist guest writes.
- GUI: 86Box-style toolbar and status lights (Papirus icons), firmware/ISO/NAT
  dialogs, VHD creation, pause/resume, reset, power off, serial console and
  virtio display with scaling.

## Processors

| Model | Marketing name | ISA | Guest harts | Host JIT threads |
| --- | --- | --- | ---: | ---: |
| 0 | 房山·什刹海 (Fangshan-Shichahai) | RV64GC | 4 | 8 |
| 1 | 房山·琉璃河 (Fangshan-Liulihe) | RV64GC | 4 | 4 |
| 2 | 房山·韩村河 (Fangshan-Hancunhe) | RV64GC | 2 | 4 |
| 3 | 涿州·郦道元 (Zhuozhou-Lidaoyuan) | RV64IMAC | 2 | 2 |
| 4 | 涿州·东仙坡 (Zhuozhou-Dongxianpo) | RV64I | 1 | 1 |

`--cpu` accepts the index, the Chinese name, the Latin name, or a Latin prefix;
`--models` prints the table. The GUI exposes the same list as a drop-down.

## Building

```
set CARGO_TARGET_DIR=F:\RV64Work\target
set CARGO_HOME=F:\Cargo_Cache
cargo build --release
```

Windows only (the GUI and virtio-net use `windows-sys`). Rust 2024 edition.

## Running

GUI (double-click, or):

```
RV64Emu.exe --gui --memory 1024 --virtio-blk F:\RV64Work\run1\debian.vhd --virtio-write
```

The GUI picks OpenSBI/EDK II from the configured QEMU firmware folder (or the
built-in search path), attaches a virtio-gpu by default and starts at the
settings page; press the power button.

Machine settings are remembered: every change on the settings page (CPU model,
memory, disks, CD-ROM, write permissions, network, display adapter and the next
VHD size) is written to `%APPDATA%\MoeRain RV64 Emu\settings.ini` and restored
on the next argument-free launch, together with the firmware paths and the
selected disk image. A run that is started with explicit arguments does not
overwrite that file, and `--no-restore` starts from defaults without touching
it. `MOERAIN_SETTINGS=path` overrides the file location (used by the tests).

Headless serial boot:

```
RV64Emu.exe ^
  --opensbi F:\qemu\share\opensbi-riscv64-generic-fw_dynamic.bin ^
  --uefi F:\qemu\share\edk2-riscv-code.fd ^
  --uefi-vars F:\qemu\share\edk2-riscv-vars.fd ^
  --memory 1024 ^
  --virtio-blk F:\RV64Work\run1\debian.vhd --virtio-write --serial-stdin
```

See `RV64Emu.exe --help` for SATA/IDE/CD-ROM, `--net [DLL]`, `--no-net`, `--gpu`,
`--ramfb`, `--cpu`, `--threads`, `--steps` and `--no-restore`.

### User-mode networking

Networking is on by default: the GUI shows a checked **User-mode NAT (built-in
libslirp)** box and a command-line run attaches virtio-net unless `--no-net` is
given. libslirp and its GLib dependencies are embedded in the executable and
unpacked to `%LOCALAPPDATA%\MoeRain RV64 Emu\slirp\` on first use, so no QEMU
installation or DLL picker is needed. The guest gets `10.0.2.15/24`, gateway
`10.0.2.2` and DNS `10.0.2.3`.

To use a different libslirp build, set `MOERAIN_SLIRP_DLL` or put
`libslirp-0.dll` (with its dependency DLLs) beside `RV64Emu.exe`; `--net
path\to\libslirp-0.dll` and `--net-dll` also override the bundled copy. The
bundled libraries and their licences are documented in `assets/slirp/NOTICE.txt`.

## Diagnostic environment variables

Opt-in, off by default:

- `MOERAIN_HARTS=N` — override the guest hart count (1–64) for SMP tests.
  1–4 harts boot normally; counts above 4 are still experimental and currently
  stall early in Linux bring-up.
- `MOERAIN_SMP_TRACE=1` — print per-hart PC/step buckets every 5 guest seconds.
- `MOERAIN_IPI_TRACE=1` — log CLINT MSIP writes, SBI HSM calls and wake-ups.
- `MOERAIN_TIME_SCALE=N` — speed up the guest wall clock (diagnostics only; can
  produce false RCU/watchdog stalls).
- `MOERAIN_TIME_DIV=N` — stretch guest monotonic time to `1/N` of the host clock.
  Only useful with slow guests: single-threaded startup work (systemd
  generators, `udev`, anaconda) then gets N times more host time before its own
  deadlines expire, at the cost of a proportionally longer run.
- `MOERAIN_IDLE_SKIP=N` — how many times faster than real time the guest clock
  runs while every hart is parked (default 5). Set to 1 when guest-side timeouts
  must see roughly real time; the Rocky installer aborts its own boot when a
  systemd generator overruns a fixed budget, and fast-forwarded idle time makes
  that budget fire early.
- `MOERAIN_STALL_DUMP=S` — after S seconds without console output, print each
  hart's PC, privilege, `satp`, `mie`, idle flag and retired count, plus the
  CLINT time/compare registers. Distinguishes a genuinely idle guest from a
  guest spinning on an interrupt that never arrives.
- `MOERAIN_STALL_LOG=path` — append those stall reports to a file as well, for
  when the GUI owns and detaches the process console.
- `MOERAIN_GUI_AUTOSTART=1` — start the guest on the first frame instead of
  waiting for the Power on button. Used by the scripted installer runs.
- `MOERAIN_GUI_TAB=display|serial|settings` — choose the tab shown when the
  guest starts; clicking another tab works as usual. Handy for unattended
  screenshots of the virtio-gpu output.
- `MOERAIN_SLICE_MS=N` — bound each headless execution slice by wall time
  (used to reproduce the GUI's scheduling in a serial capture).

## Validation (2026-12-10/11)

Host: AMD Ryzen 7 8845H (8C/16T), 32 GiB RAM, Windows.
Guest: Debian GNU/Linux 13 (trixie) riscv64, installed from the official
`debian-13.8.0-riscv64-netinst.iso` onto a writable dynamic VHD via virtio-blk.

| Guest harts | Frontend | Login prompt (wall clock) |
| ---: | --- | ---: |
| 1 | serial | ~208 s |
| 2 | serial | ~231 s |
| 4 | serial | ~270 s |
| 4 | GUI, 80 ms slices | ~200 s |

The 60-second target was not met; the JIT currently retires roughly 75 M
instructions/s on this host. Boot times are best-effort and continue to be a
performance work item. SMP bring-up is correct: Debian reports 2 and 4 harts
online, `nproc` matches, and `lscpu` shows `On-line CPU(s) list: 0-3` for the
four-hart model.

GUI acceptance was repeated with only `debian.vhd` attached (no ISO, no
network): the virtio-gpu display reached the `moerain-debian login:` prompt in
about 200 s and stayed responsive; the serial log of the same configuration
contains no kernel warnings. A GUI run attaches virtio-gpu by default and each
execution slice is capped at 80 ms of wall time so pause/reset/power-off react
promptly.

### Rocky Linux 10 (riscv64)

Rocky's riscv64 kernel and official disk images run here as well. Acceptance
used `Rocky-10-GenericCloud-Base.latest.riscv64.qcow2` (SHA-256
`203c47f73f9faaf13e8f05f92d26b5aecdacbb621c49cdb38c20a060a25646f3`),
converted to a 10 GiB dynamic VHD with `qemu-img convert -O vpc` and attached
as the only disk (SATA, writable, four harts, 4 GiB RAM):

| Step | Result |
| --- | --- |
| Firmware | EDK II loads `\EFI\BOOT\BOOTRISCV64.EFI`; GRUB 2.12 shows the Rocky menu |
| Kernel | `6.12.0-264.16.1.el10_3.riscv64`, `Machine model: MoeRain RV64 Emu` |
| Console | `ttyS0` 16550A at `0x10000000`; virtio-gpu `drmfb` drives `tty0` |
| Root | `/dev/sda3` (XFS) mounted from the image's own partition table |
| Login | `moerain login:`; `uname -m` = `riscv64`, `nproc` = 4 |
| EFI | `/boot/efi/EFI/BOOT/bootriscv64.efi` and `grub.cfg` |

The GUI reached the login prompt in about 16 minutes at `MOERAIN_TIME_DIV=2`,
logged in as root and printed `Rocky Linux release 10.3 (Red Quartz)` with
`/dev/sda3` mounted on `/`. A cloud image expects a metadata service, so the
disk was prepared offline first: root password, a `serial-getty@ttyS0` and the
existing `getty@tty1`, a hostname, cloud-init disabled, and `console=tty0
enforcing=0` added to the BLS entries. That only edits files on the mounted
XFS/FAT volumes; the riscv64 userland is never executed outside the emulator.

The model table above lists guest harts and host JIT threads separately. The
guest sees real parallel harts (up to 4 in the shipping models); SMT is not
emulated, so an "8T" part maps its thread count to JIT block-translation
workers rather than extra guest harts.

virtio-net with the built-in libslirp backend also works in the guest. A GUI
boot with no `--net` argument brought up `enp0s4` via DHCP at `10.0.2.15/24`
with default route `10.0.2.2` and DNS `10.0.2.3`; `ping 10.0.2.2`,
`ping 1.1.1.1`, `getent hosts example.com` and an HTTP request to
`example.com` (status 200) all succeeded. The network light in the status bar
is lit while it is attached.

`/proc/cpuinfo` exposes the custom part through `uarch`, e.g.

```
uarch : Fangshan-Shichahai
```

and `fastfetch` displays `CPU: Fangshan-Shichahai rv64gc`.

## Notes

- Guest writes are never persisted unless the matching `*-write` flag (or the
  GUI "Allow guest writes" checkbox) is set.
- The Debian installed kernel does not print to the serial console by default;
  use the GUI display, or a kernel with `console=ttyS0` for serial capture.
- Stock Rocky riscv64 cloud images set `GRUB_TERMINAL_OUTPUT="gfxterm"`. GRUB's
  graphical terminal currently fails during its early heap allocation under
  this EDK II build, so the image boots once `/boot/grub2/grub.cfg` and
  `/etc/default/grub` use the `console` terminal instead.
- Temporary experiment images, benchmarks and logs live under `F:\RV64Work`.
