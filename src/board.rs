use std::convert::Infallible;
use std::error::Error;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use vm_fdt::FdtWriter;
use vm_superio::{Trigger, serial};

use crate::ahci::Ahci;
use crate::cpu::Cpu;
#[cfg(windows)]
use crate::display::Frame;
use crate::flash::{FLASH_BANK_SIZE, FLASH_BASE, Flash, VARS_BASE};
use crate::fw_cfg::{self, FwCfg};
use crate::ide::Ide;
use crate::memory::{RAM_BASE, Ram, Width};
use crate::plic::{self, Plic};
use crate::rtc::Rtc;
#[cfg(windows)]
use crate::virtio::InputEvent;
use crate::virtio::Virtio;

pub(crate) const BOARD_NAME: &str = "MoeRain RV64 Emu";
pub(crate) const UART_BASE: u64 = 0x1000_0000;
pub(crate) const TEST_BASE: u64 = 0x0010_0000;
pub(crate) const PCI_MMIO_BASE: u64 = 0x4000_0000;
pub(crate) const PCI_AHCI_CONFIG: u64 = 0x3000_8000;
pub(crate) const FIRMWARE_LIMIT: usize = 0x20_0000;

const UART_CLOCK: u32 = 3_686_400;
const UART_IRQ: u32 = 10;
const RTC_BASE: u64 = 0x0010_1000;
const RTC_IRQ: u32 = 11;
const CLINT_BASE: u64 = 0x0200_0000;
const CLINT_SIZE: u64 = 0x1_0000;
const TIMEBASE_HZ: u32 = 10_000_000;
const PCI_IO_BASE: u64 = 0x0300_0000;
const PCI_IO_SIZE: u64 = 0x1_0000;
const PCI_ECAM_BASE: u64 = 0x3000_0000;
const PCI_ECAM_SIZE: u64 = 0x1000_0000;
const PCI_SLOT_STRIDE: u64 = 0x8000;
const PCI_MMIO_SIZE: u64 = 0x4000_0000;
const PCI_IRQ_BASE: u32 = 32;
const SATA_SLOT: usize = 1;
pub(crate) const VIRTIO_BLOCK_SLOT: usize = 3;
pub(crate) const VIRTIO_NET_SLOT: usize = 4;
pub(crate) const VIRTIO_GPU_SLOT: usize = 5;
pub(crate) const VIRTIO_KEYBOARD_SLOT: usize = 6;
pub(crate) const VIRTIO_TABLET_SLOT: usize = 7;
const IDE_SLOT: usize = 8;
const BOOT_REGION: usize = 0x1_0000;
const BOOT_INFO_SIZE: usize = 48;

pub(crate) fn payload_limit(memory_size: usize, with_opensbi: bool) -> usize {
    let firmware_space = if with_opensbi { FIRMWARE_LIMIT } else { 0 };
    memory_size.saturating_sub(BOOT_REGION + firmware_space)
}

pub(crate) enum Boot {
    Payload {
        image: Vec<u8>,
        opensbi: Option<Vec<u8>>,
    },
    Uefi {
        opensbi: Vec<u8>,
        flash: Flash,
    },
}

pub(crate) enum GuestExit {
    Shutdown(u16),
    Reboot,
}

/// Current device activity used by the status lights in the GUI.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Activity {
    pub(crate) disk: bool,
    pub(crate) cd: bool,
    pub(crate) net: bool,
}

#[derive(Default)]
pub(crate) struct Devices {
    pub(crate) sata: [Option<Ahci>; 2],
    pub(crate) virtio: [Option<Virtio>; VIRTIO_TABLET_SLOT + 1],
    pub(crate) ide: Option<Ide>,
    pub(crate) fw_cfg: Option<FwCfg>,
}

pub(crate) struct Machine<W: Write> {
    /// One entry per guest hardware thread. Without OpenSBI a raw payload only
    /// ever runs on hart 0, so the vector holds a single CPU.
    cpus: Vec<Cpu>,
    bus: Bus<W>,
    /// Stall watchdog state, kept across `advance` calls: the GUI enters
    /// `advance` once per frame, so per-call state would never accumulate
    /// enough silence to report anything.
    stall_writes: u64,
    stall_since: Instant,
    stall_dumps: u32,
    stall_next: Instant,
}

impl<W: Write + Send> Machine<W> {
    pub(crate) fn new(
        boot: Boot,
        memory_size: usize,
        devices: Devices,
        console: W,
        cpu_name: &'static str,
        harts: usize,
        threads: usize,
    ) -> Result<Self, Box<dyn Error>> {
        let boot_offset = memory_size
            .checked_sub(BOOT_REGION)
            .ok_or_else(|| io::Error::other("not enough RAM for the board boot data"))?;
        let dtb_address = RAM_BASE + boot_offset as u64;
        let boot_info_address = dtb_address + (BOOT_REGION - BOOT_INFO_SIZE) as u64;
        let ram = Ram::new(memory_size)?;
        let (entry, opensbi, flash) = match boot {
            Boot::Payload { image, opensbi } => {
                let skip = if opensbi.is_some() { FIRMWARE_LIMIT } else { 0 };
                if image.is_empty() || image.len() > payload_limit(memory_size, opensbi.is_some()) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid raw payload size",
                    )
                    .into());
                }
                let entry = RAM_BASE + skip as u64;
                ram.slice_mut(entry, image.len())
                    .unwrap()
                    .copy_from_slice(&image);
                (entry, opensbi, None)
            }
            Boot::Uefi { opensbi, flash } => (FLASH_BASE, Some(opensbi), Some(flash)),
        };
        let hart_count = if opensbi.is_some() {
            std::env::var("MOERAIN_HARTS")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .filter(|count| *count != 0)
                .unwrap_or(harts.max(1))
                .clamp(1, 64)
        } else {
            1
        };
        let fdt = device_tree(
            memory_size,
            flash.is_some(),
            devices.fw_cfg.is_some(),
            cpu_name,
            hart_count,
        )?;
        if fdt.len() > BOOT_REGION - BOOT_INFO_SIZE {
            return Err(
                io::Error::other("device tree is too large for the board boot region").into(),
            );
        }
        ram.slice_mut(dtb_address, fdt.len())
            .unwrap()
            .copy_from_slice(&fdt);

        let mut cpus = Vec::with_capacity(hart_count);
        if let Some(image) = &opensbi {
            if image.is_empty() || image.len() > FIRMWARE_LIMIT {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid OpenSBI image size",
                )
                .into());
            }
            ram.slice_mut(RAM_BASE, image.len())
                .unwrap()
                .copy_from_slice(image.as_slice());
            // OpenSBI FW_DYNAMIC v2: magic, version, entry, S-mode, options, boot hart.
            let words = [0x4942_534f_u64, 2, entry, 1, 0, 0];
            for (index, word) in words.into_iter().enumerate() {
                ram.write(boot_info_address + 8 * index as u64, Width::Double, word)
                    .unwrap();
            }
        }
        for hart in 0..hart_count {
            let mut cpu = Cpu::new(RAM_BASE);
            cpu.set_hart(hart);
            // Hart 0 owns the translation pool; other harts translate on demand
            // so a four-hart model does not spawn dozens of host threads.
            cpu.set_jit_threads(if hart == 0 { threads } else { 1 });
            cpu.registers[10] = hart as u64;
            cpu.registers[11] = dtb_address;
            if opensbi.is_some() {
                cpu.registers[12] = boot_info_address;
            }
            cpus.push(cpu);
        }

        let timer = Clint::new(flash.is_some(), hart_count, Arc::new(AtomicU64::new(0)));
        let wake = Arc::clone(&timer.wake);
        let stop = Arc::new(AtomicBool::new(false));
        Ok(Self {
            cpus,
            bus: Bus {
                ram,
                flash: Mutex::new(flash),
                core: Mutex::new(BusCore {
                    serial: serial::Serial::new(SerialTrigger, console),
                    devices,
                    timer,
                    plic: Plic::new(hart_count),
                    rtc: Rtc::default(),
                    exit: None,
                    console_error: None,
                    stop: Arc::clone(&stop),
                    uart_writes: 0,
                    uart_reads: 0,
                    uart_thr: 0,
                }),
                stop,
                idle_harts: AtomicUsize::new(0),
                live_harts: AtomicUsize::new(hart_count),
                wake,
                traces: (0..hart_count).map(|_| HartTrace::new()).collect(),
            },
            stall_writes: 0,
            stall_since: Instant::now(),
            stall_dumps: 0,
            stall_next: Instant::now(),
        })
    }

    pub(crate) fn run(
        &mut self,
        budget: Option<u64>,
        serial_input: Option<&Receiver<u8>>,
    ) -> Result<(GuestExit, u64), Box<dyn Error>> {
        // Advance in slices so console input arriving during a long boot is
        // picked up (the serial reader thread feeds a channel).
        const SLICE: u64 = 16_000_000;
        // Diagnostic knob: bound each slice by wall time to emulate the GUI's
        // scheduling. Not set during normal headless runs.
        let slice_budget = std::env::var("MOERAIN_SLICE_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|millis| *millis != 0)
            .map(Duration::from_millis);
        let mut executed = 0u64;
        loop {
            let limit = budget.map(|budget| budget - executed).unwrap_or(u64::MAX);
            if limit == 0 {
                return Err(self.step_limit_error().into());
            }
            let slice = limit.min(SLICE);
            match self.advance(
                slice,
                serial_input.map(Receiver::try_iter),
                true,
                slice_budget,
            )? {
                Some((exit, steps)) => return Ok((exit, executed + steps)),
                None => {
                    executed += slice;
                    if budget == Some(executed) {
                        return Err(self.step_limit_error().into());
                    }
                }
            }
        }
    }

    pub(crate) fn step_limit_error(&self) -> io::Error {
        let pcs: Vec<String> = self
            .cpus
            .iter()
            .map(|cpu| format!("h{}={:#x}", cpu.hart, cpu.pc))
            .collect();
        io::Error::other(format!("step limit reached at {}", pcs.join(", ")))
    }

    // The GUI runs in batches that are multiples of the device polling interval.
    // `continuous` keeps a hart parked across the whole batch instead of
    // returning the moment it idles: the headless loop wants all harts to be
    // parked at the same instant so guest time can be fast-forwarded, and it
    // avoids respawning the hart threads dozens of times per second.
    pub(crate) fn advance(
        &mut self,
        steps: u64,
        serial_input: Option<impl Iterator<Item = u8>>,
        continuous: bool,
        wall_budget: Option<Duration>,
    ) -> Result<Option<(GuestExit, u64)>, Box<dyn Error>> {
        self.bus.stop.store(false, Ordering::Relaxed);
        self.bus.idle_harts.store(0, Ordering::SeqCst);
        self.bus.live_harts.store(self.cpus.len(), Ordering::SeqCst);
        // Drain available console input on the calling thread; hart threads
        // then hand the bytes to the UART under the device lock.
        let serial_input = Mutex::new(serial_input.map(|input| input.collect::<Vec<_>>()));
        let trace = crate::diag::smp_trace();
        let trace_ipi = crate::diag::ipi_trace();
        let multi_hart = self.cpus.len() > 1;
        let instruction_clock = self.bus.instruction_clock();
        // Shared retired-instruction counter for a continuous batch: idle harts
        // must not burn the budget, and the batch ends once every hart is idle
        // or the work quota is met.
        let work = AtomicU64::new(0);
        // Optional wall-clock slice. The GUI uses this to run the same
        // continuous execution model as the headless loop while still
        // returning to the event loop regularly.
        let deadline = wall_budget.map(|budget| Instant::now() + budget);
        let out_of_time = move || deadline.is_some_and(|deadline| Instant::now() >= deadline);
        // How many consecutive idle rounds a hart tolerates before handing the
        // batch back. The GUI uses a small limit so it can return to the event
        // loop soon, but not one round: respawning the hart threads every few
        // microseconds would burn host CPU while the guest sits at an idle
        // login prompt.
        const IDLE_LIMIT: u32 = 64;
        const GUI_IDLE_LIMIT: u32 = 8;
        // 256 quanta of 4096 instructions each: ~1M instructions, roughly 75
        // network polls per second at full interpreter speed.
        const NET_QUANTA: u32 = 256;
        let idle_limit = if continuous {
            IDLE_LIMIT
        } else {
            GUI_IDLE_LIMIT
        };
        // Optional hang watchdog: when the guest console has been silent for
        // this long, describe every hart. A frozen systemd and a hart spinning
        // in guest code look identical from the outside otherwise. State lives
        // on `Machine` because `advance` returns once per frame in the GUI.
        if let Some(limit) = crate::diag::stall_seconds().map(Duration::from_secs) {
            let now = Instant::now();
            let writes = self.bus.console_writes();
            if writes != self.stall_writes {
                self.stall_writes = writes;
                self.stall_since = now;
                self.stall_dumps = 0;
            } else if now >= self.stall_next && self.stall_dumps < 8 {
                let silent = now.duration_since(self.stall_since);
                if silent >= limit {
                    self.stall_dumps += 1;
                    self.stall_next = now + limit;
                    self.bus.dump_stall(silent);
                }
            }
        }
        let trace_on = crate::diag::stall_seconds().is_some();

        // Bring wall-clock devices up to date before the harts start.
        self.poll_devices(&serial_input);

        let cpus = std::mem::take(&mut self.cpus);
        let idle_ticks = self.bus.idle_ticks();
        let bus = &self.bus;
        let mut returned: Vec<(usize, Cpu)> = Vec::with_capacity(cpus.len());
        let mut total = 0u64;
        std::thread::scope(|scope| {
            let handles: Vec<_> = cpus
                .into_iter()
                .map(|cpu| {
                    let hart = cpu.hart;
                    let cpu = HartCpu(cpu);
                    let serial_input = &serial_input;
                    let work = &work;
                    scope.spawn(move || -> Result<(usize, HartCpu, u64), String> {
                        let mut cpu = cpu;
                        let mut executed = 0u64;
                        let mut idle_rounds = 0u32;
                        let mut since_sample = 0u32;
                        let mut since_net = 0u32;
                        let mut trace_bucket = i64::MIN;
                        while !bus.should_stop() {
                            if trace_on {
                                bus.publish_trace(hart, &cpu.0, executed);
                            }
                            if out_of_time() {
                                break;
                            }
                            if continuous {
                                if work.load(Ordering::Relaxed) >= steps {
                                    break;
                                }
                            } else if executed >= steps {
                                break;
                            }
                            let parked_irq = if multi_hart && cpu.0.idle() {
                                Some(bus.interrupts(hart))
                            } else {
                                None
                            };
                            if parked_irq == Some(0) {
                                // Stay parked (counted) across the whole wait so
                                // an all-parked fast-forward can still trigger,
                                // while cheaply polling for a software kick. This
                                // keeps an IPI such as an SBI HSM start from
                                // waiting for the next batch boundary.
                                bus.park_hart();
                                let mut gave_up = false;
                                let mut tick = 0u32;
                                loop {
                                    if out_of_time() {
                                        gave_up = true;
                                        break;
                                    }
                                    if bus.wake_pending(hart) {
                                        break;
                                    }
                                    let all_parked = bus.all_parked();
                                    if all_parked {
                                        bus.sample_wall();
                                        if hart == 0 {
                                            feed_serial(bus, serial_input);
                                            // Only hart 0 fast-forwards so the
                                            // clock advances once, not once per
                                            // parked hart.
                                            std::thread::sleep(Duration::from_micros(
                                                (200 / bus.time_scale()).max(10),
                                            ));
                                            if idle_ticks != 0 {
                                                bus.skip_idle(idle_ticks);
                                            }
                                        } else {
                                            std::thread::sleep(Duration::from_micros(200));
                                        }
                                    } else {
                                        std::thread::sleep(Duration::from_micros(50));
                                    }
                                    tick = tick.wrapping_add(1);
                                    // Also pick up timer/PLIC wake-ups now and
                                    // then without hammering the device lock.
                                    if all_parked || tick % 10 == 0 {
                                        if bus.interrupts(hart) != 0 {
                                            break;
                                        }
                                    }
                                    if all_parked {
                                        idle_rounds += 1;
                                        if idle_rounds > idle_limit {
                                            gave_up = true;
                                            break;
                                        }
                                    } else {
                                        idle_rounds = 0;
                                    }
                                }
                                bus.unpark_hart();
                                if gave_up {
                                    break;
                                }
                                idle_rounds = 0;
                                continue;
                            }
                            if let Some(irq) = parked_irq {
                                if trace_ipi && irq & 0x8 != 0 {
                                    eprintln!(
                                        "[ipi] h{hart} wake MSIP t={:.3}s",
                                        bus.guest_seconds()
                                    );
                                }
                            }
                            idle_rounds = 0;
                            const HART_QUANTUM: u64 = 0x1000;
                            let chunk = if continuous {
                                HART_QUANTUM
                            } else {
                                HART_QUANTUM.min(steps - executed)
                            };
                            match cpu.0.execute_blocks(bus, chunk) {
                                Ok(count) => {
                                    if instruction_clock {
                                        bus.advance_instructions(count);
                                    }
                                    executed += count;
                                    work.fetch_add(count, Ordering::Relaxed);
                                }
                                Err(trap) => {
                                    bus.request_stop();
                                    return Err(format!(
                                        "h{hart} trapped at pc={:#x} cause={:#x} value={:#x}",
                                        trap.pc, trap.cause, trap.value
                                    ));
                                }
                            }
                            // The device mutex is the main cross-hart
                            // bottleneck; sampling the wall clock every eighth
                            // quantum keeps timers accurate without hammering it.
                            since_sample += 1;
                            if since_sample >= 8 || !continuous {
                                since_sample = 0;
                                bus.sample_wall();
                                if trace {
                                    let bucket = (bus.guest_seconds() / 5.0) as i64;
                                    if bucket != trace_bucket {
                                        trace_bucket = bucket;
                                        bus.print_trace(&cpu.0, executed);
                                    }
                                }
                            }
                            if hart == 0 {
                                feed_serial(bus, serial_input);
                                // Poll the virtio-net backend every ~1M
                                // instructions. Polling only at batch
                                // boundaries would leave the slirp sockets
                                // unserviced for a whole 16M-instruction slice,
                                // which caps TCP throughput at a few tens of
                                // KB/s during installs.
                                since_net += 1;
                                if since_net >= NET_QUANTA {
                                    since_net = 0;
                                    bus.poll_net();
                                }
                            }
                            if bus.has_pending_exit() {
                                bus.request_stop();
                            }
                        }
                        if trace {
                            bus.print_trace(&cpu.0, executed);
                            bus.print_slow(&cpu.0);
                        }
                        bus.retire_hart();
                        Ok((hart, cpu, executed))
                    })
                })
                .collect();
            for handle in handles {
                match handle.join() {
                    Ok(Ok((hart, cpu, executed))) => {
                        total += executed;
                        returned.push((hart, cpu.0));
                    }
                    Ok(Err(message)) => {
                        // Collected after all threads stop.
                        eprintln!("[smp] {message}");
                    }
                    Err(_) => {
                        eprintln!("[smp] hart thread panicked");
                    }
                }
            }
        });
        returned.sort_by_key(|(hart, _)| *hart);
        self.cpus = returned.into_iter().map(|(_, cpu)| cpu).collect();

        let mut core = self.bus.core.lock().unwrap();
        if let Some(error) = core.console_error.take() {
            return Err(error.into());
        }
        // Flush console bytes every batch so redirected stdout (line buffered)
        // exposes a prompt that does not end in a newline.
        core.serial.writer_mut().flush()?;
        if let Some(exit) = core.exit.take() {
            drop(core);
            return Ok(Some((exit, total)));
        }
        drop(core);
        Ok(None)
    }

    fn poll_devices(&self, serial_input: &Mutex<Option<Vec<u8>>>) {
        self.bus.sample_wall();
        feed_serial(&self.bus, serial_input);
        if let Some(net) = &mut self
            .bus
            .core
            .lock()
            .unwrap()
            .devices
            .virtio[VIRTIO_NET_SLOT]
        {
            net.poll(&self.bus.ram);
        }
        self.bus.update_pci_irqs();
    }

    #[cfg(windows)]
    pub(crate) fn take_frame(&mut self) -> Option<Frame> {
        {
            let mut core = self.bus.core.lock().unwrap();
            if let Some(frame) = core
                .devices
                .fw_cfg
                .as_mut()
                .and_then(|fw_cfg| fw_cfg.take_frame(&self.bus.ram))
            {
                return Some(frame);
            }
        }
        self.bus.core.lock().unwrap().devices.virtio[VIRTIO_GPU_SLOT]
            .as_mut()?
            .take_frame()
    }

    #[cfg(windows)]
    pub(crate) fn console_mut(&mut self) -> &mut W {
        self.bus.core.get_mut().unwrap().serial.writer_mut()
    }

    #[cfg(windows)]
    pub(crate) fn pause_clock(&mut self, paused: bool) {
        let timer = &mut self.bus.core.lock().unwrap().timer;
        if paused {
            timer.sample();
        } else {
            timer.set_time(timer.time);
        }
    }

    #[cfg(windows)]
    pub(crate) fn input_events(&mut self, tablet: bool, events: &[InputEvent]) {
        let slot = if tablet {
            VIRTIO_TABLET_SLOT
        } else {
            VIRTIO_KEYBOARD_SLOT
        };
        let mut core = self.bus.core.lock().unwrap();
        if let Some(input) = &mut core.devices.virtio[slot] {
            input.input_events(events, &self.bus.ram);
            core.update_pci_irqs();
        }
    }

    pub(crate) fn firmware_vars(&self) -> Option<Arc<[u8]>> {
        self.bus
            .flash
            .lock()
            .unwrap()
            .as_ref()
            .map(Flash::variables)
    }

    #[cfg(windows)]
    pub(crate) fn eject_cd(&mut self) {
        if let Some(cdrom) = &mut self.bus.core.lock().unwrap().devices.sata[1] {
            cdrom.eject_cd();
        }
    }

    pub(crate) fn cd_ejected(&self) -> bool {
        self.bus.core.lock().unwrap().devices.sata[1]
            .as_ref()
            .is_some_and(Ahci::cd_ejected)
    }

    pub(crate) fn activity(&self) -> Activity {
        let core = self.bus.core.lock().unwrap();
        let devices = &core.devices;
        Activity {
            disk: devices.sata[0].as_ref().is_some_and(Ahci::irq)
                || devices.ide.as_ref().is_some_and(Ide::irq)
                || devices.virtio[VIRTIO_BLOCK_SLOT]
                    .as_ref()
                    .is_some_and(Virtio::irq),
            cd: devices.sata[1].as_ref().is_some_and(Ahci::irq),
            net: devices.virtio[VIRTIO_NET_SLOT]
                .as_ref()
                .is_some_and(Virtio::irq),
        }
    }

    pub(crate) fn flush_disks(&mut self) -> io::Result<()> {
        let mut core = self.bus.core.lock().unwrap();
        let sata = core.devices.sata[0]
            .as_mut()
            .map_or(Ok(()), Ahci::flush);
        let virtio = core.devices.virtio[VIRTIO_BLOCK_SLOT]
            .as_mut()
            .map_or(Ok(()), Virtio::flush);
        let ide = core.devices.ide.as_mut().map_or(Ok(()), Ide::flush);
        sata.and(virtio).and(ide)
    }
}

/// A `Cpu` is owned by exactly one hart thread at a time. Its JIT cache uses
/// `Rc`, which is fine because no two threads ever share the same hart.
struct HartCpu(Cpu);

// SAFETY: the value is moved to one thread and moved back when it finishes;
// there is never aliasing between harts.
unsafe impl Send for HartCpu {}

fn feed_serial<W: Write + Send>(bus: &Bus<W>, input: &Mutex<Option<Vec<u8>>>) {
    let mut guard = input.lock().unwrap();
    if let Some(bytes) = guard.as_mut()
        && !bytes.is_empty()
    {
        // Keep whatever does not fit in the guest's receive FIFO; pasting a
        // long command must not silently lose its tail.
        let mut pending = bytes.iter().copied();
        let consumed = bus.receive_serial(&mut pending);
        if consumed != 0 {
            bytes.drain(..consumed.min(bytes.len()));
        }
    }
}

/// Per-hart snapshot published at every quantum so `dump_stall` can describe a
/// guest without stopping the hart threads.
struct HartTrace {
    pc: AtomicU64,
    steps: AtomicU64,
    privilege: AtomicU64,
    satp: AtomicU64,
    mie: AtomicU64,
    idle: AtomicU64,
}

impl HartTrace {
    fn new() -> Self {
        Self {
            pc: AtomicU64::new(0),
            steps: AtomicU64::new(0),
            privilege: AtomicU64::new(0),
            satp: AtomicU64::new(0),
            mie: AtomicU64::new(0),
            idle: AtomicU64::new(0),
        }
    }
}

pub(crate) struct Bus<W: Write> {
    pub(crate) ram: Ram,
    flash: Mutex<Option<Flash>>,
    /// Everything that is not plain RAM lives behind one mutex. MMIO is rare
    /// compared with instruction fetches, so this keeps harts truly parallel
    /// without modelling device concurrency per register.
    core: Mutex<BusCore<W>>,
    /// Set by any hart when the guest exits; other harts stop promptly. Shared
    /// with the device core so a register write can raise it without taking a
    /// second lock on the busy path.
    stop: Arc<AtomicBool>,
    /// Number of harts currently parked in their WFI idle loop. Guest time is
    /// only fast-forwarded when this reaches the number of live harts, so a
    /// running hart never sees the clock jump behind its back.
    idle_harts: AtomicUsize,
    /// Harts still taking part in the current batch. Idle harts may retire from
    /// a batch early, and the fast-forward decision must only count the ones
    /// that are still around.
    live_harts: AtomicUsize,
    /// Per-hart wake bits. A parked hart polls this (a single atomic load, no
    /// device lock) so an IPI such as an SBI HSM start is observed promptly.
    wake: Arc<AtomicU64>,
    /// Per-hart state snapshots, only written when the stall diagnostics are on.
    traces: Vec<HartTrace>,
}

// SAFETY: `ram` is a fixed shared allocation with atomic page generations,
// `flash` is read-only after construction, and all mutable device state lives
// inside the `Mutex`. `W` is only touched while the mutex is held.
unsafe impl<W: Write + Send> Sync for Bus<W> {}
unsafe impl<W: Write + Send> Send for Bus<W> {}

struct BusCore<W: Write> {
    serial: serial::Serial<SerialTrigger, serial::NoEvents, W>,
    devices: Devices,
    timer: Clint,
    plic: Plic,
    rtc: Rtc,
    exit: Option<GuestExit>,
    console_error: Option<io::Error>,
    /// Mirrors `Bus::stop`; set alongside `exit`/`console_error` so the hart
    /// loops can observe it without locking the core mutex.
    stop: Arc<AtomicBool>,
    uart_writes: u64,
    uart_reads: u64,
    uart_thr: u64,
}

impl<W: Write> BusCore<W> {
    fn update_pci_irqs(&mut self) {
        let mut levels = [false; 4];
        for (index, sata) in self.devices.sata.iter().enumerate() {
            levels[(SATA_SLOT + index) % levels.len()] |= sata.as_ref().is_some_and(Ahci::irq);
        }
        for (slot, device) in self.devices.virtio.iter().enumerate() {
            levels[slot % levels.len()] |= device.as_ref().is_some_and(Virtio::irq);
        }
        levels[IDE_SLOT % levels.len()] |= self.devices.ide.as_ref().is_some_and(Ide::irq);
        for (pin, level) in levels.into_iter().enumerate() {
            self.plic.set_level(PCI_IRQ_BASE + pin as u32, level);
        }
    }

    fn receive_serial(&mut self, input: &mut impl Iterator<Item = u8>) -> usize {
        let mut bytes = [0; 64];
        let capacity = self.serial.fifo_capacity().min(bytes.len());
        let mut count = 0;
        for byte in input.take(capacity) {
            bytes[count] = byte;
            count += 1;
        }
        if count != 0 {
            self.serial
                .enqueue_raw_bytes(&bytes[..count])
                .expect("UART FIFO capacity was checked");
            self.update_serial_irq();
        }
        count
    }

    fn serial_irq_reason(&self) -> u8 {
        let state = self.serial.state();
        if state.interrupt_enable & 0x01 != 0 && state.line_status & 0x01 != 0 {
            0x04 // Receive data; stays pending until the FIFO is drained.
        } else if state.interrupt_enable & 0x02 != 0 && state.interrupt_identification & 0x02 != 0 {
            0x02 // Transmitter empty; acknowledged by reading IIR.
        } else {
            0x01
        }
    }

    fn update_serial_irq(&mut self) {
        self.plic.set_level(UART_IRQ, self.serial_irq_reason() != 1);
    }

    fn read_serial(&mut self, register: u8) -> u8 {
        self.uart_reads += 1;
        if register == 2 {
            let reason = self.serial_irq_reason();
            if reason == 2 {
                self.serial.read(register);
                self.update_serial_irq();
            }
            return 0xc0 | reason;
        }
        let value = self.serial.read(register);
        if register == 0 {
            self.update_serial_irq();
        }
        value
    }

    #[cold]
    #[inline(never)]
    fn read_device(&mut self, _ram: &Ram, address: u64, width: Width) -> Option<u64> {
        if width == Width::Byte && (UART_BASE..UART_BASE + 8).contains(&address) {
            return Some(u64::from(self.read_serial((address - UART_BASE) as u8)));
        }
        if (fw_cfg::BASE..fw_cfg::BASE + fw_cfg::SIZE).contains(&address) {
            return Some(
                self.devices
                    .fw_cfg
                    .as_mut()?
                    .read(address - fw_cfg::BASE, width),
            );
        }
        if address == TEST_BASE && matches!(width, Width::Half | Width::Word) {
            return Some(0);
        }
        if (CLINT_BASE..CLINT_BASE + CLINT_SIZE).contains(&address) {
            return self.timer.read(address - CLINT_BASE, width);
        }
        if (PCI_IO_BASE..PCI_IO_BASE + PCI_IO_SIZE).contains(&address) {
            if let Some(ide) = &mut self.devices.ide
                && let Some(value) = ide.read_io(address - PCI_IO_BASE, width)
            {
                self.update_pci_irqs();
                return Some(value);
            }
            return Some(u64::MAX >> (64 - width.bytes() * 8));
        }
        if width == Width::Word && (plic::BASE..plic::BASE + plic::SIZE).contains(&address) {
            return Some(u64::from(self.plic.read(address - plic::BASE)));
        }
        if width == Width::Word && (RTC_BASE..RTC_BASE + 0x1000).contains(&address) {
            self.plic.set_level(RTC_IRQ, self.rtc.irq());
            return Some(u64::from(self.rtc.read(address - RTC_BASE)));
        }
        if width != Width::Double
            && (PCI_ECAM_BASE..PCI_ECAM_BASE + PCI_ECAM_SIZE).contains(&address)
        {
            if let Some((slot, offset)) = pci_config(address) {
                if let Some(sata) = self
                    .devices
                    .sata
                    .get(slot.wrapping_sub(SATA_SLOT))
                    .and_then(Option::as_ref)
                {
                    return Some(sata.read_config(offset, width));
                }
                if slot == IDE_SLOT
                    && let Some(ide) = &self.devices.ide
                {
                    return Some(ide.read_config(offset, width));
                }
                if let Some(Some(device)) = self.devices.virtio.get(slot) {
                    return Some(device.read_config(offset, width));
                }
            }
            return Some(u64::MAX >> (64 - width.bytes() * 8));
        }
        if (PCI_MMIO_BASE..PCI_MMIO_BASE + PCI_MMIO_SIZE).contains(&address) {
            if width == Width::Word
                && let Some(value) = self.devices.sata.iter().flatten().find_map(|sata| {
                    Some(u64::from(sata.read_register(sata.mmio_offset(address)?)))
                })
            {
                return Some(value);
            }
            for device in self.devices.virtio.iter_mut().flatten() {
                if let Some(offset) = device.mmio_offset(address) {
                    let value = device.read(offset, width);
                    self.update_pci_irqs();
                    return Some(value);
                }
            }
        }
        None
    }

    #[cold]
    #[inline(never)]
    fn write_device(&mut self, ram: &Ram, address: u64, width: Width, value: u64) -> Option<()> {
        if width == Width::Byte && (UART_BASE..UART_BASE + 8).contains(&address) {
            let register = (address - UART_BASE) as u8;
            self.uart_writes += 1;
            if register == 0 {
                self.uart_thr += 1;
            }
            if let Err(serial::Error::IOError(error)) = self.serial.write(register, value as u8) {
                self.console_error = Some(error);
                self.stop.store(true, Ordering::Relaxed);
            }
            if register <= 1 {
                self.update_serial_irq();
            }
            return Some(());
        }
        if (fw_cfg::BASE..fw_cfg::BASE + fw_cfg::SIZE).contains(&address) {
            self.devices.fw_cfg.as_mut()?.write(
                address - fw_cfg::BASE,
                width,
                value,
                ram,
            );
            return Some(());
        }
        if address == TEST_BASE && matches!(width, Width::Half | Width::Word) {
            match value as u16 {
                0x5555 => self.exit = Some(GuestExit::Shutdown(0)),
                0x3333 => self.exit = Some(GuestExit::Shutdown(((value >> 16) as u16).max(1))),
                0x7777 => self.exit = Some(GuestExit::Reboot),
                _ => {}
            }
            if self.exit.is_some() {
                self.stop.store(true, Ordering::Relaxed);
            }
            return Some(());
        }
        if (CLINT_BASE..CLINT_BASE + CLINT_SIZE).contains(&address) {
            return self.timer.write(address - CLINT_BASE, width, value);
        }
        if (PCI_IO_BASE..PCI_IO_BASE + PCI_IO_SIZE).contains(&address) {
            if let Some(ide) = &mut self.devices.ide
                && ide.write_io(address - PCI_IO_BASE, width, value).is_some()
            {
                self.update_pci_irqs();
            }
            return Some(());
        }
        if width == Width::Word && (plic::BASE..plic::BASE + plic::SIZE).contains(&address) {
            self.plic.write(address - plic::BASE, value as u32);
            return Some(());
        }
        if width == Width::Word && (RTC_BASE..RTC_BASE + 0x1000).contains(&address) {
            self.rtc.write(address - RTC_BASE, value as u32);
            self.plic.set_level(RTC_IRQ, self.rtc.irq());
            return Some(());
        }
        if width != Width::Double
            && (PCI_ECAM_BASE..PCI_ECAM_BASE + PCI_ECAM_SIZE).contains(&address)
        {
            if let Some((slot, offset)) = pci_config(address) {
                if let Some(sata) = self
                    .devices
                    .sata
                    .get_mut(slot.wrapping_sub(SATA_SLOT))
                    .and_then(Option::as_mut)
                {
                    sata.write_config(offset, width, value);
                } else if slot == IDE_SLOT
                    && let Some(ide) = &mut self.devices.ide
                {
                    ide.write_config(offset, width, value);
                } else if let Some(Some(device)) = self.devices.virtio.get_mut(slot) {
                    device.write_config(offset, width, value);
                }
                self.update_pci_irqs();
            }
            return Some(());
        }
        if (PCI_MMIO_BASE..PCI_MMIO_BASE + PCI_MMIO_SIZE).contains(&address) {
            if width == Width::Word {
                for sata in self.devices.sata.iter_mut().flatten() {
                    let Some(offset) = sata.mmio_offset(address) else {
                        continue;
                    };
                    sata.write_register(offset, value as u32, ram);
                    self.update_pci_irqs();
                    return Some(());
                }
            }
            for device in self.devices.virtio.iter_mut().flatten() {
                if let Some(offset) = device.mmio_offset(address) {
                    device.write(offset, width, value, ram);
                    self.update_pci_irqs();
                    return Some(());
                }
            }
        }
        None
    }

}

impl<W: Write + Send> Bus<W> {
    /// Read from guest memory, then from MMIO. The RAM path takes no lock so
    /// harts can execute in parallel; device registers are serialized.
    #[inline]
    pub(crate) fn read(&self, address: u64, width: Width) -> Option<u64> {
        if let Some(value) = self.ram.read(address, width) {
            return Some(value);
        }
        if (FLASH_BASE..VARS_BASE + FLASH_BANK_SIZE as u64).contains(&address) {
            return self.flash.lock().unwrap().as_ref()?.read(address, width);
        }
        self.core
            .lock()
            .unwrap()
            .read_device(&self.ram, address, width)
    }

    /// Service the virtio-net backend from inside a running batch. Polling
    /// only at batch boundaries would leave the slirp sockets unserviced for a
    /// whole 16M-instruction slice, which caps TCP throughput at a few tens of
    /// KB/s during installs.
    pub(crate) fn poll_net(&self) {
        {
            let mut core = self.core.lock().unwrap();
            if let Some(net) = core.devices.virtio[VIRTIO_NET_SLOT].as_mut() {
                net.poll(&self.ram);
            }
        }
        self.core.lock().unwrap().update_pci_irqs();
    }

    #[inline]
    pub(crate) fn write(&self, address: u64, width: Width, value: u64) -> Option<()> {
        if self.ram.write(address, width, value).is_some() {
            return Some(());
        }
        if (VARS_BASE..VARS_BASE + FLASH_BANK_SIZE as u64).contains(&address) {
            return self
                .flash
                .lock()
                .unwrap()
                .as_mut()?
                .write(address, width, value);
        }
        self.core
            .lock()
            .unwrap()
            .write_device(&self.ram, address, width, value)
    }

    pub(crate) fn fetch_half(&self, address: u64) -> Option<u16> {
        self.ram
            .read(address, Width::Half)
            .map(|data| data as u16)
            .or_else(|| self.flash.lock().unwrap().as_ref()?.fetch(address))
    }

    /// Copies a firmware page for translation. Flash is never self-modifying, so
    /// blocks translated from it need no generation invalidation.
    pub(crate) fn code_page(&self, address: u64) -> Option<Vec<u8>> {
        self.flash
            .lock()
            .unwrap()
            .as_ref()?
            .code_page(address)
            .map(<[u8]>::to_vec)
    }

    pub(crate) fn time(&self) -> u64 {
        self.core.lock().unwrap().timer.now()
    }

    /// The guest requested a shutdown/reboot or the console failed mid-block.
    pub(crate) fn should_stop(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub(crate) fn interrupts(&self, hart: usize) -> u64 {
        self.core.lock().unwrap().interrupts(hart)
    }

    fn update_pci_irqs(&self) {
        self.core.lock().unwrap().update_pci_irqs();
    }

    fn receive_serial(&self, input: &mut impl Iterator<Item = u8>) -> usize {
        self.core.lock().unwrap().receive_serial(input)
    }

    /// Mark the machine stopped so other harts leave their loops promptly.
    fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Park `hart` and report whether every live hart is now parked. Only in
    /// that state may the caller move guest time forward.
    fn park_hart(&self) -> bool {
        self.idle_harts.fetch_add(1, Ordering::SeqCst) + 1 >= self.live_harts.load(Ordering::SeqCst)
    }

    fn unpark_hart(&self) {
        self.idle_harts.fetch_sub(1, Ordering::SeqCst);
    }

    /// Whether every live hart in the current batch is parked. The calling hart
    /// must already be counted as parked.
    fn all_parked(&self) -> bool {
        self.idle_harts.load(Ordering::SeqCst) >= self.live_harts.load(Ordering::SeqCst)
    }

    /// Consume a pending software-interrupt wake for `hart`.
    fn wake_pending(&self, hart: usize) -> bool {
        if hart >= 64 {
            return false;
        }
        let bit = 1u64 << hart;
        self.wake.fetch_and(!bit, Ordering::SeqCst) & bit != 0
    }

    /// Remove a hart from the current batch so it no longer blocks the
    /// all-parked fast-forward test.
    fn retire_hart(&self) {
        self.live_harts.fetch_sub(1, Ordering::SeqCst);
    }

    fn sample_wall(&self) {
        let mut core = self.core.lock().unwrap();
        core.timer.sample();
        let irq = core.rtc.irq();
        core.plic.set_level(RTC_IRQ, irq);
    }

    fn advance_instructions(&self, count: u64) {
        self.core
            .lock()
            .unwrap()
            .timer
            .advance_instructions(count);
    }

    fn time_scale(&self) -> u64 {
        self.core.lock().unwrap().timer.time_scale()
    }

    fn skip_idle(&self, ticks: u64) {
        self.core.lock().unwrap().timer.skip_idle(ticks);
    }

    fn idle_ticks(&self) -> u64 {
        // The parked loop sleeps for one poll period and then jumps the guest
        // clock by N-1 more periods, so an idle guest sees time pass N times
        // faster than wall time. `idle_skip` is that N; 1 means real time.
        const POLL_MICROS: u64 = 200;
        let poll = TIMEBASE_HZ as u64 * POLL_MICROS / 1_000_000;
        let idle_skip = self.core.lock().unwrap().timer.idle_skip();
        poll.saturating_mul(idle_skip.saturating_sub(1))
    }

    fn has_pending_exit(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Whether the guest clock is driven by retired instructions (deterministic
    /// tests) rather than the host wall clock.
    fn instruction_clock(&self) -> bool {
        self.core.lock().unwrap().timer.instruction_tick != 0
    }

    pub(crate) fn guest_seconds(&self) -> f64 {
        self.core.lock().unwrap().timer.now() as f64 / TIMEBASE_HZ as f64
    }

    fn publish_trace(&self, hart: usize, cpu: &Cpu, executed: u64) {
        let Some(trace) = self.traces.get(hart) else {
            return;
        };
        let (pc, privilege, satp, mie, idle) = cpu.snapshot();
        trace.pc.store(pc, Ordering::Relaxed);
        trace.steps.store(executed, Ordering::Relaxed);
        trace.privilege.store(privilege, Ordering::Relaxed);
        trace.satp.store(satp, Ordering::Relaxed);
        trace.mie.store(mie, Ordering::Relaxed);
        trace.idle.store(u64::from(idle), Ordering::Relaxed);
    }

    fn console_writes(&self) -> u64 {
        self.core.lock().unwrap().uart_writes
    }

    /// Describe the guest after `silent` of console inactivity: hart states and
    /// timer registers, so a guest that is merely idle can be told from one that
    /// is spinning or waiting on an interrupt that never arrives.
    fn dump_stall(&self, silent: Duration) {
        let core = self.core.lock().unwrap();
        let time = core.timer.now();
        let compares: Vec<String> = core
            .timer
            .compare
            .iter()
            .map(|compare| format!("{:.3}", *compare as f64 / TIMEBASE_HZ as f64))
            .collect();
        let mut lines: Vec<String> = Vec::with_capacity(1 + self.traces.len());
        lines.push(format!(
            "[stall] console silent {:.1}s: t={:.3}s mtimecmp=[{}] parked={}/{} writes={}",
            silent.as_secs_f64(),
            time as f64 / TIMEBASE_HZ as f64,
            compares.join(","),
            self.idle_harts.load(Ordering::SeqCst),
            self.live_harts.load(Ordering::SeqCst),
            core.uart_writes,
        ));
        for (hart, trace) in self.traces.iter().enumerate() {
            let privilege = match trace.privilege.load(Ordering::Relaxed) {
                0 => 'u',
                1 => 's',
                _ => 'm',
            };
            lines.push(format!(
                "[stall]  h{hart} pc={:#x} priv={privilege} satp={:#x} mie={:#x} idle={} ran={}",
                trace.pc.load(Ordering::Relaxed),
                trace.satp.load(Ordering::Relaxed),
                trace.mie.load(Ordering::Relaxed),
                trace.idle.load(Ordering::Relaxed),
                trace.steps.load(Ordering::Relaxed),
            ));
        }
        drop(core);
        // stderr disappears when the GUI detaches from its console, so also
        // append to the file named by `MOERAIN_STALL_LOG` when it is set.
        let mut log = crate::diag::stall_log().and_then(|path| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()
        });
        for line in lines {
            eprintln!("{line}");
            if let Some(file) = log.as_mut() {
                use std::io::Write as _;
                let _ = writeln!(file, "{line}");
            }
        }
    }

    fn print_trace(&self, cpu: &Cpu, executed: u64) {
        let core = self.core.lock().unwrap();
        eprintln!(
            "[smp] h{} ran={} t={:.1}s uart_wr={} uart_rd={} thr={} pc={:#x} idle={} slow={} blk={} ops={} comp={} tlb={}",
            cpu.hart,
            executed,
            core.timer.now() as f64 / TIMEBASE_HZ as f64,
            core.uart_writes,
            core.uart_reads,
            core.uart_thr,
            cpu.pc,
            cpu.idle(),
            cpu.stat_slow,
            cpu.stat_blocks,
            cpu.stat_ops,
            cpu.stat_compiles,
            cpu.stat_tlb_miss
        );
    }

    fn print_slow(&self, cpu: &Cpu) {
        let mut slow: Vec<(usize, u64)> = cpu
            .slow_opcode
            .iter()
            .enumerate()
            .filter_map(|(opcode, count)| (*count != 0).then_some((opcode, *count)))
            .collect();
        slow.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        let slow: Vec<String> = slow
            .iter()
            .take(8)
            .map(|(opcode, count)| format!("{opcode:#04x}={count}"))
            .collect();
        eprintln!("[slow] h{} {}", cpu.hart, slow.join(" "));
    }
}

impl<W: Write> BusCore<W> {
    pub(crate) fn interrupts(&self, hart: usize) -> u64 {
        (u64::from(self.timer.software_irq(hart)) << 3)
            | (u64::from(self.timer.timer_pending(hart)) << 7)
            | self.plic.interrupts(hart)
    }
}

fn pci_config(address: u64) -> Option<(usize, u64)> {
    let offset = address - PCI_ECAM_BASE;
    let slot = offset / PCI_SLOT_STRIDE;
    let function_offset = offset % PCI_SLOT_STRIDE;
    (slot <= IDE_SLOT as u64 && function_offset < 0x1000)
        .then_some((slot as usize, function_offset))
}

struct SerialTrigger;

impl Trigger for SerialTrigger {
    type E = Infallible;

    fn trigger(&self) -> Result<(), Self::E> {
        Ok(())
    }
}

struct Clint {
    time: u64,
    /// Per-hart `mtimecmp` registers at 0x4000 + 8 * hart.
    compare: Vec<u64>,
    /// Per-hart machine software interrupt bits at 4 * hart.
    software_irq: Vec<bool>,
    epoch: Option<(Instant, u64)>,
    instruction_tick: u64,
    /// Guest time runs this many times faster than the host wall clock. The
    /// goldfish RTC keeps the civil date on the host clock, while CLINT drives
    /// timers and sleeps, so a slow interpreter can still boot a guest with
    /// long calibration/probe delays in well under a minute.
    time_scale: u64,
    /// Wall-clock nanoseconds per guest tick. `MOERAIN_TIME_DIV` stretches
    /// guest monotonic time so single-threaded startup code (systemd
    /// generators, `udev` timeouts) gets proportionally more host time,
    /// which a slow interpreter needs; sleeps are unaffected because idle
    /// fast-forward still jumps the clock.
    time_div: u64,
    /// How many times faster than wall time the guest clock runs while every
    /// hart is parked (1 = real time). `MOERAIN_IDLE_SKIP` lowers it for
    /// timeouts that must see real time: the Rocky installer aborts if a
    /// systemd generator overruns its fixed budget and a jumping clock fires
    /// that budget early.
    idle_skip: u64,
    /// Shared with `Bus`: per-hart wake bits set when a software interrupt is
    /// raised, so a parked hart wakes without taking the device lock.
    wake: Arc<AtomicU64>,
    /// Guest time of the most recent software interrupt. Inter-processor
    /// handshakes (SMP bring-up, TLB shootdown) must see the clock advance in
    /// step with real progress, so idle fast-forward is suppressed for a short
    /// window after an IPI; otherwise a "CPU failed to come online" timeout can
    /// expire before the target hart has run.
    last_ipi: Option<u64>,
}

impl Clint {
    fn new(realtime: bool, harts: usize, wake: Arc<AtomicU64>) -> Self {
        let harts = harts.max(1);
        let time_scale = if realtime {
            std::env::var("MOERAIN_TIME_SCALE")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|scale| *scale != 0)
                .unwrap_or(1)
        } else {
            1
        };
        let time_div = if realtime {
            std::env::var("MOERAIN_TIME_DIV")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|div| *div != 0)
                .unwrap_or(1)
        } else {
            1
        };
        let idle_skip = if realtime {
            std::env::var("MOERAIN_IDLE_SKIP")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|skip| *skip != 0)
                .unwrap_or(5)
        } else {
            5
        };
        Self {
            time: 0,
            compare: vec![u64::MAX; harts],
            software_irq: vec![false; harts],
            epoch: realtime.then(|| (Instant::now(), 0)),
            // Raw payloads keep their deterministic instruction clock. With UEFI the CLINT
            // runs at the advertised frequency, independent of the interpreter's speed.
            instruction_tick: u64::from(!realtime),
            time_scale,
            time_div,
            idle_skip,
            wake,
            last_ipi: None,
        }
    }

    fn software_irq(&self, hart: usize) -> bool {
        self.software_irq.get(hart).copied().unwrap_or(false)
    }

    fn timer_pending(&self, hart: usize) -> bool {
        self.compare
            .get(hart)
            .is_some_and(|compare| self.time >= *compare)
    }

    fn now(&self) -> u64 {
        const NANOS_PER_TICK: u128 = 1_000_000_000 / TIMEBASE_HZ as u128;
        self.epoch.map_or(self.time, |(start, initial)| {
            let ticks = (start.elapsed().as_nanos() / NANOS_PER_TICK / u128::from(self.time_div))
                as u64;
            initial.wrapping_add(ticks.wrapping_mul(self.time_scale))
        })
    }

    fn time_scale(&self) -> u64 {
        self.time_scale
    }

    fn idle_skip(&self) -> u64 {
        self.idle_skip
    }

    /// Fast-forward guest time while every hart is parked. Sleeps and timed
    /// probes then complete in a fraction of the wall time they would take if
    /// the idle loop simply waited for the host clock.
    fn skip_idle(&mut self, ticks: u64) {
        // Do not jump the clock while an inter-processor interrupt is in
        // flight: guest code is waiting for a peer hart to react in real
        // time, and a fast-forwarded clock would expire its timeout first.
        if let Some(last) = self.last_ipi {
            if self.time.wrapping_sub(last) < TIMEBASE_HZ as u64 {
                return;
            }
        }
        let now = self.now();
        let target = now.wrapping_add(ticks);
        self.time = target;
        self.epoch = Some((Instant::now(), target));
    }

    fn sample(&mut self) {
        self.time = self.now();
    }

    fn advance_instructions(&mut self, count: u64) {
        if self.instruction_tick != 0 {
            self.time = self
                .time
                .wrapping_add(self.instruction_tick.wrapping_mul(count));
        }
    }

    fn set_time(&mut self, time: u64) {
        self.time = time;
        if self.epoch.is_some() {
            self.epoch = Some((Instant::now(), time));
        }
    }

    fn read(&self, offset: u64, width: Width) -> Option<u64> {
        let harts = self.compare.len() as u64;
        // MSIP: one 32-bit register per hart.
        if width == Width::Word && offset < 4 * harts {
            let hart = (offset / 4) as usize;
            return Some(u64::from(self.software_irq[hart]));
        }
        // mtimecmp: one 64-bit register (or two 32-bit halves) per hart.
        if (0x4000..0x4000 + 8 * harts).contains(&offset) {
            let index = offset - 0x4000;
            let hart = (index / 8) as usize;
            let compare = self.compare[hart];
            return match (index % 8, width) {
                (0, Width::Double) => Some(compare),
                (0, Width::Word) => Some(compare & 0xffff_ffff),
                (4, Width::Word) => Some(compare >> 32),
                _ => None,
            };
        }
        let value = match (offset, width) {
            (0xbff8, Width::Double) => self.time,
            (0xbff8, Width::Word) => self.time & 0xffff_ffff,
            (0xbffc, Width::Word) => self.time >> 32,
            (_, Width::Word | Width::Double) => 0,
            _ => return None,
        };
        Some(value)
    }

    fn write(&mut self, offset: u64, width: Width, value: u64) -> Option<()> {
        let harts = self.compare.len() as u64;
        if offset < 0x4000 && crate::diag::ipi_trace() {
            eprintln!("[clint] write off={offset:#x} w={width:?} v={value:#x}");
        }
        if width == Width::Word && offset < 4 * harts {
            let hart = (offset / 4) as usize;
            if crate::diag::ipi_trace() {
                eprintln!("[ipi] msip->h{hart} value={} t={}", value & 1, self.time);
            }
            self.software_irq[hart] = value & 1 != 0;
            if value & 1 != 0 {
                self.wake.fetch_or(1u64 << hart, Ordering::SeqCst);
                self.last_ipi = Some(self.time);
            }
            return Some(());
        }
        if (0x4000..0x4000 + 8 * harts).contains(&offset) {
            let index = offset - 0x4000;
            let hart = (index / 8) as usize;
            let compare = &mut self.compare[hart];
            match (index % 8, width) {
                (0, Width::Double) => *compare = value,
                (0, Width::Word) => *compare = (*compare & !0xffff_ffff) | (value & 0xffff_ffff),
                (4, Width::Word) => *compare = (*compare & 0xffff_ffff) | (value << 32),
                _ => return None,
            }
            return Some(());
        }
        match (offset, width) {
            (0xbff8, Width::Double) => self.set_time(value),
            (0xbff8, Width::Word) => {
                self.set_time((self.now() & !0xffff_ffff) | (value & 0xffff_ffff))
            }
            (0xbffc, Width::Word) => self.set_time((self.now() & 0xffff_ffff) | (value << 32)),
            (_, Width::Word | Width::Double) => {}
            _ => return None,
        }
        Some(())
    }
}

/// Bootloader entropy seed for `/chosen/rng-seed`.
///
/// The value only has to be unpredictable enough that the kernel has not seen
/// it before: any fresh seed makes `add_bootloader_randomness` credit the
/// pool and initialise the CRNG before userspace starts. It is mixed from the
/// wall clock, process id, a stack address and a counter, then stretched with
/// SplitMix64.
fn boot_seed() -> [u8; 64] {
    use std::time::{SystemTime, UNIX_EPOCH};

    let mut state = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15)
        ^ u64::from(std::process::id()).rotate_left(17);
    state ^= (&state as *const u64 as u64).rotate_left(33);
    let mut seed = [0u8; 64];
    for chunk in seed.chunks_mut(8) {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = state;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^= value >> 31;
        chunk.copy_from_slice(&value.to_le_bytes());
    }
    seed
}

fn device_tree(
    memory_size: usize,
    has_flash: bool,
    has_fw_cfg: bool,
    cpu_name: &'static str,
    harts: usize,
) -> Result<Vec<u8>, vm_fdt::Error> {
    let harts = harts.max(1);
    // Phandle layout: one interrupt controller per hart, then the PLIC and the
    // test/poweroff syscon. Keeping them distinct matters now that several CPU
    // nodes reference their own interrupt controllers.
    let plic_phandle = harts as u32 + 1;
    let test_phandle = harts as u32 + 2;
    const SERIAL_PATH: &str = "/soc/serial@10000000";

    let mut tree = FdtWriter::new()?;
    let root = tree.begin_node("")?;
    tree.property_u32("#address-cells", 2)?;
    tree.property_u32("#size-cells", 2)?;
    tree.property_string("model", BOARD_NAME)?;
    // The last entry is what fastfetch reads as the SoC/CPU name on RISC-V
    // (it picks the last "vendor,model" pair from the root compatible list).
    tree.property_string_list(
        "compatible",
        vec![
            "moerain,rv64-emu".into(),
            "riscv-virtio".into(),
            format!("moerain,{cpu_name}"),
        ],
    )?;

    let chosen = tree.begin_node("chosen")?;
    tree.property_string("stdout-path", SERIAL_PATH)?;
    // Hand the kernel a bootloader entropy seed, like QEMU's `rng-seed`. A
    // deterministic emulator otherwise boots with almost no entropy, and the
    // first blocking `getrandom()` caller never returns — Rocky's flatpak
    // environment generator hangs there and takes systemd startup with it.
    let seed = boot_seed();
    tree.property("rng-seed", &seed)?;
    tree.property_u64(
        "kaslr-seed",
        u64::from_le_bytes(seed[..8].try_into().unwrap()),
    )?;
    tree.end_node(chosen)?;
    let memory = tree.begin_node("memory@80000000")?;
    tree.property_string("device_type", "memory")?;
    tree.property_array_u64("reg", &[RAM_BASE, memory_size as u64])?;
    tree.end_node(memory)?;

    let cpus = tree.begin_node("cpus")?;
    tree.property_u32("#address-cells", 1)?;
    tree.property_u32("#size-cells", 0)?;
    tree.property_u32("timebase-frequency", TIMEBASE_HZ)?;
    for hart in 0..harts {
        let name = format!("cpu@{hart}");
        let cpu = tree.begin_node(&name)?;
        tree.property_string("device_type", "cpu")?;
        // The kernel prints `uarch: <first compatible>` in /proc/cpuinfo when
        // the CPU node is compatible with something other than plain "riscv"
        // (see arch/riscv/kernel/cpu.c). Keep "riscv" in the list so the hart
        // is still recognised, and put the bare model name first so fastfetch
        // and similar tools show it without a vendor prefix.
        tree.property_string_list(
            "compatible",
            vec![cpu_name.to_owned(), "riscv".into()],
        )?;
        tree.property_string("model", cpu_name)?;
        tree.property_string("status", "okay")?;
        tree.property_u32("reg", hart as u32)?;
        tree.property_string("mmu-type", "riscv,sv39")?;
        tree.property_string(
            "riscv,isa",
            "rv64imafdc_zba_zbb_zbs_zicntr_zicsr_zifencei_svadu",
        )?;
        tree.property_string("riscv,isa-base", "rv64i")?;
        tree.property_string_list(
            "riscv,isa-extensions",
            [
                "i", "m", "a", "f", "d", "c", "zba", "zbb", "zbs", "zicntr", "zicsr",
                "zifencei", "svadu",
            ]
            .map(str::to_owned)
            .to_vec(),
        )?;
        let intc = tree.begin_node("interrupt-controller")?;
        tree.property_u32("#interrupt-cells", 1)?;
        tree.property_null("interrupt-controller")?;
        tree.property_string("compatible", "riscv,cpu-intc")?;
        tree.property_phandle(hart as u32 + 1)?;
        tree.end_node(intc)?;
        tree.end_node(cpu)?;
    }
    tree.end_node(cpus)?;

    let soc = tree.begin_node("soc")?;
    tree.property_u32("#address-cells", 2)?;
    tree.property_u32("#size-cells", 2)?;
    tree.property_string("compatible", "simple-bus")?;
    tree.property_null("ranges")?;

    let uart = tree.begin_node("serial@10000000")?;
    tree.property_string("compatible", "ns16550a")?;
    tree.property_array_u64("reg", &[UART_BASE, 8])?;
    tree.property_u32("clock-frequency", UART_CLOCK)?;
    tree.property_u32("current-speed", 115_200)?;
    tree.property_u32("interrupt-parent", plic_phandle)?;
    tree.property_u32("interrupts", UART_IRQ)?;
    tree.end_node(uart)?;

    if has_fw_cfg {
        let fw_cfg = tree.begin_node("fw-cfg@10100000")?;
        tree.property_string("compatible", "qemu,fw-cfg-mmio")?;
        tree.property_array_u64("reg", &[fw_cfg::BASE, fw_cfg::SIZE])?;
        tree.property_null("dma-coherent")?;
        tree.end_node(fw_cfg)?;
    }

    let clint = tree.begin_node("clint@2000000")?;
    tree.property_string_list(
        "compatible",
        vec!["sifive,clint0".into(), "riscv,clint0".into()],
    )?;
    tree.property_array_u64("reg", &[CLINT_BASE, CLINT_SIZE])?;
    let mut clint_interrupts = Vec::new();
    for hart in 0..harts {
        clint_interrupts.extend([hart as u32 + 1, 3, hart as u32 + 1, 7]);
    }
    tree.property_array_u32("interrupts-extended", &clint_interrupts)?;
    tree.end_node(clint)?;

    let plic = tree.begin_node("plic@c000000")?;
    tree.property_string_list(
        "compatible",
        vec!["sifive,plic-1.0.0".into(), "riscv,plic0".into()],
    )?;
    tree.property_u32("#address-cells", 0)?;
    tree.property_u32("#interrupt-cells", 1)?;
    tree.property_null("interrupt-controller")?;
    tree.property_array_u64("reg", &[plic::BASE, plic::SIZE])?;
    tree.property_u32("riscv,ndev", plic::SOURCES)?;
    let mut plic_interrupts = Vec::new();
    for hart in 0..harts {
        plic_interrupts.extend([hart as u32 + 1, 11, hart as u32 + 1, 9]);
    }
    tree.property_array_u32("interrupts-extended", &plic_interrupts)?;
    tree.property_phandle(plic_phandle)?;
    tree.end_node(plic)?;

    let rtc = tree.begin_node("rtc@101000")?;
    tree.property_string("compatible", "google,goldfish-rtc")?;
    tree.property_array_u64("reg", &[RTC_BASE, 0x1000])?;
    tree.property_u32("interrupt-parent", plic_phandle)?;
    tree.property_u32("interrupts", RTC_IRQ)?;
    tree.end_node(rtc)?;

    let test = tree.begin_node("test@100000")?;
    tree.property_string_list("compatible", vec!["sifive,test1".into(), "syscon".into()])?;
    // OpenSBI maps this syscon as a protected region; use the virt board's 4 KiB window.
    tree.property_array_u64("reg", &[TEST_BASE, 0x1000])?;
    tree.property_phandle(test_phandle)?;
    tree.end_node(test)?;

    if has_flash {
        let flash = tree.begin_node("flash@20000000")?;
        tree.property_string("compatible", "cfi-flash")?;
        tree.property_array_u64(
            "reg",
            &[
                FLASH_BASE,
                FLASH_BANK_SIZE as u64,
                VARS_BASE,
                FLASH_BANK_SIZE as u64,
            ],
        )?;
        tree.property_u32("bank-width", 4)?;
        tree.end_node(flash)?;
    }

    let pci = tree.begin_node("pcie@30000000")?;
    tree.property_string("compatible", "pci-host-ecam-generic")?;
    tree.property_string("device_type", "pci")?;
    tree.property_u32("#address-cells", 3)?;
    tree.property_u32("#size-cells", 2)?;
    tree.property_u32("#interrupt-cells", 1)?;
    tree.property_array_u64("reg", &[PCI_ECAM_BASE, PCI_ECAM_SIZE])?;
    tree.property_array_u32("bus-range", &[0, 255])?;
    tree.property_array_u32(
        "ranges",
        &[
            0x0100_0000,
            0,
            0,
            0,
            PCI_IO_BASE as u32,
            0,
            PCI_IO_SIZE as u32,
            0x0200_0000,
            0,
            PCI_MMIO_BASE as u32,
            0,
            PCI_MMIO_BASE as u32,
            0,
            PCI_MMIO_SIZE as u32,
        ],
    )?;
    let mut interrupt_map = Vec::new();
    for slot in 0..4 {
        for pin in 0..4 {
            let source = PCI_IRQ_BASE + (slot + pin) % 4;
            interrupt_map.extend([slot << 11, 0, 0, pin + 1, plic_phandle, source]);
        }
    }
    tree.property_array_u32("interrupt-map-mask", &[0x1800, 0, 0, 7])?;
    tree.property_array_u32("interrupt-map", &interrupt_map)?;
    tree.property_null("dma-coherent")?;
    tree.end_node(pci)?;
    tree.end_node(soc)?;

    let poweroff = tree.begin_node("poweroff")?;
    tree.property_string("compatible", "syscon-poweroff")?;
    tree.property_u32("regmap", test_phandle)?;
    tree.property_u32("offset", 0)?;
    tree.property_u32("value", 0x5555)?;
    tree.end_node(poweroff)?;

    let reboot = tree.begin_node("reboot")?;
    tree.property_string("compatible", "syscon-reboot")?;
    tree.property_u32("regmap", test_phandle)?;
    tree.property_u32("offset", 0)?;
    tree.property_u32("value", 0x7777)?;
    tree.end_node(reboot)?;

    tree.end_node(root)?;
    tree.finish()
}
