# MoeRain RV64 Emu

A Windows-first RV64 whole-machine emulator in the spirit of 86Box: a
from-scratch RISC-V CPU core plus JIT, QEMU `virt`-compatible devices, and a
desktop GUI that can boot UEFI firmware, install Debian from the official
riscv64 netinst ISO, and run the installed system from its own disk.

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
  RTC, PCIe ECAM, virtio-gpu, virtio-blk, virtio-net (Windows libslirp),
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

Headless serial boot:

```
RV64Emu.exe ^
  --opensbi F:\qemu\share\opensbi-riscv64-generic-fw_dynamic.bin ^
  --uefi F:\qemu\share\edk2-riscv-code.fd ^
  --uefi-vars F:\qemu\share\edk2-riscv-vars.fd ^
  --memory 1024 ^
  --virtio-blk F:\RV64Work\run1\debian.vhd --virtio-write --serial-stdin
```

See `RV64Emu.exe --help` for SATA/IDE/CD-ROM, `--net <libslirp.dll>`, `--gpu`,
`--ramfb`, `--cpu`, `--threads` and `--steps`.

## Diagnostic environment variables

Opt-in, off by default:

- `MOERAIN_HARTS=N` — override the guest hart count (1–64) for SMP tests.
  1–4 harts boot normally; counts above 4 are still experimental and currently
  stall early in Linux bring-up.
- `MOERAIN_SMP_TRACE=1` — print per-hart PC/step buckets every 5 guest seconds.
- `MOERAIN_IPI_TRACE=1` — log CLINT MSIP writes, SBI HSM calls and wake-ups.
- `MOERAIN_TIME_SCALE=N` — speed up the guest wall clock (diagnostics only; can
  produce false RCU/watchdog stalls).
- `MOERAIN_SLICE_MS=N` — bound each headless execution slice by wall time
  (used to reproduce the GUI's scheduling in a serial capture).

## Validation (2026-12-10)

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

The model table above lists guest harts and host JIT threads separately. The
guest sees real parallel harts (up to 4 in the shipping models); SMT is not
emulated, so an "8T" part maps its thread count to JIT block-translation
workers rather than extra guest harts.

virtio-net with the Windows libslirp DLL also works in the guest: DHCP leases
`10.0.2.15/24`, the default route is `10.0.2.2`, DNS is `10.0.2.3`, and both
the gateway and `1.1.1.1` respond to ping.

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
- Temporary experiment images, benchmarks and logs live under `F:\RV64Work`.
