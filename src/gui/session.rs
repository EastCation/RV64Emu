use std::collections::VecDeque;
use std::error::Error;
use std::io;
use std::sync::mpsc::{Receiver, Sender, SyncSender, TryRecvError, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::board::{Activity, GuestExit, Machine};
use crate::display::Frame;
use crate::launch::VmConfig;
use crate::virtio::InputEvent;

// Each `Machine::advance` call starts (and joins) one host thread per guest
// hart, so the batch must be large enough to amortise thread creation. The
// wall-clock slice below normally ends a batch long before this instruction
// cap; the cap only protects against a runaway guest.
const STEP_BATCH: u64 = 0x100_0000;
// Upper bound on one batch. Large enough that thread creation is noise, small
// enough that pause/stop and display updates stay responsive (~12 fps).
const SLICE: Duration = Duration::from_millis(80);
const FRAME_INTERVAL: Duration = Duration::from_millis(33);
const SERIAL_BACKLOG: usize = 512 * 1024;
const MAX_SERIAL_WRITE: usize = 8 * 1024;

pub(super) struct Session {
    commands: Sender<Command>,
    uart: SyncSender<Vec<u8>>,
    output: Arc<Mutex<Output>>,
    thread: JoinHandle<Result<Stopped, String>>,
}

enum Command {
    Pause(bool),
    Stop,
    EjectCd,
    Input {
        tablet: bool,
        events: Vec<InputEvent>,
    },
}

pub(super) enum Exit {
    PowerOff,
    Guest(GuestExit),
}

pub(super) struct Stopped {
    pub(super) exit: Exit,
    pub(super) firmware_vars: Option<Arc<[u8]>>,
}

#[derive(Default)]
pub(super) struct Output {
    pub(super) started: bool,
    pub(super) cd_ejected: bool,
    pub(super) frame: Option<Frame>,
    pub(super) serial: Vec<u8>,
    pub(super) serial_overflow: bool,
    pub(super) activity: Activity,
}

impl Session {
    pub(super) fn spawn(config: VmConfig, firmware_vars: Option<Arc<[u8]>>) -> io::Result<Self> {
        let (commands, command_rx) = channel();
        let (uart, uart_rx) = sync_channel(32);
        let output = Arc::new(Mutex::new(Output::default()));
        let worker_output = Arc::clone(&output);
        let thread = thread::Builder::new()
            .name("rv64-guest".into())
            .spawn(move || {
                let (mut machine, budget) = config
                    .machine(Vec::new(), true, firmware_vars)
                    .map_err(|error| error.to_string())?;
                worker_output.lock().unwrap().started = true;
                let result = run(&mut machine, budget, &command_rx, &uart_rx, &worker_output);
                publish(&mut machine, &worker_output);
                let flushed = machine.flush_disks();
                result
                    .and_then(|exit| {
                        flushed.map(|()| exit).map_err(|error| {
                            io::Error::other(format!("Could not flush the guest disks: {error}"))
                                .into()
                        })
                    })
                    .map(|exit| Stopped {
                        exit,
                        firmware_vars: machine.firmware_vars(),
                    })
                    .map_err(|error| error.to_string())
            })?;
        Ok(Self {
            commands,
            uart,
            output,
            thread,
        })
    }

    pub(super) fn pause(&self, pause: bool) {
        let _ = self.commands.send(Command::Pause(pause));
    }

    pub(super) fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }

    pub(super) fn eject_cd(&self) {
        let _ = self.commands.send(Command::EjectCd);
    }

    pub(super) fn input(&self, tablet: bool, events: Vec<InputEvent>) {
        if !events.is_empty() {
            let _ = self.commands.send(Command::Input { tablet, events });
        }
    }

    pub(super) fn serial(&self, bytes: Vec<u8>) -> Result<(), &'static str> {
        if bytes.len() > MAX_SERIAL_WRITE {
            return Err("Send at most 8 KiB of serial input at a time.");
        }
        if !bytes.is_empty() && self.uart.try_send(bytes).is_err() {
            return Err("The serial input queue is unavailable or full.");
        }
        Ok(())
    }

    pub(super) fn output(&self) -> Output {
        let mut output = self.output.lock().unwrap();
        Output {
            started: output.started,
            cd_ejected: std::mem::take(&mut output.cd_ejected),
            frame: output.frame.take(),
            serial: std::mem::take(&mut output.serial),
            serial_overflow: std::mem::take(&mut output.serial_overflow),
            // Activity is latched until read so a rising edge cannot be missed.
            activity: std::mem::take(&mut output.activity),
        }
    }

    pub(super) fn finished(&self) -> bool {
        self.thread.is_finished()
    }

    pub(super) fn join(self) -> Result<Stopped, String> {
        self.thread
            .join()
            .map_err(|_| "VM worker stopped unexpectedly".to_owned())?
    }
}

fn run(
    machine: &mut Machine<Vec<u8>>,
    mut budget: Option<u64>,
    commands: &Receiver<Command>,
    uart: &Receiver<Vec<u8>>,
    output: &Mutex<Output>,
) -> Result<Exit, Box<dyn Error>> {
    let mut paused = false;
    let mut serial = VecDeque::new();
    let mut last_frame = Instant::now();
    loop {
        let command = if paused {
            commands.recv().map_err(|_| TryRecvError::Disconnected)
        } else {
            commands.try_recv()
        };
        match command {
            Ok(Command::Stop) | Err(TryRecvError::Disconnected) => return Ok(Exit::PowerOff),
            Ok(Command::Pause(value)) => {
                if paused != value {
                    machine.pause_clock(value);
                }
                paused = value;
                publish(machine, output);
                continue;
            }
            Ok(Command::EjectCd) => {
                machine.eject_cd();
                continue;
            }
            Ok(Command::Input { tablet, events }) => {
                machine.input_events(tablet, &events);
                continue;
            }
            Err(TryRecvError::Empty) => {}
        }

        if serial.is_empty()
            && let Ok(bytes) = uart.try_recv()
        {
            serial.extend(bytes);
        }
        let steps = budget.unwrap_or(STEP_BATCH).min(STEP_BATCH);
        // Run the same continuous execution model as the headless loop, but
        // bound each slice by wall time so pause/stop, input and display
        // publication stay responsive.
        if let Some((exit, _)) = machine.advance(
            steps,
            Some(std::iter::from_fn(|| serial.pop_front())),
            true,
            Some(SLICE),
        )? {
            return Ok(Exit::Guest(exit));
        }
        if let Some(remaining) = &mut budget {
            *remaining -= steps;
            if *remaining == 0 {
                return Err(machine.step_limit_error().into());
            }
        }
        if last_frame.elapsed() >= FRAME_INTERVAL {
            publish(machine, output);
            last_frame = Instant::now();
        }
    }
}

fn publish(machine: &mut Machine<Vec<u8>>, shared: &Mutex<Output>) {
    let frame = machine.take_frame();
    let cd_ejected = machine.cd_ejected();
    let activity = machine.activity();
    let serial = machine.console_mut();
    let mut output = shared.lock().unwrap();
    let changed = (activity.disk && !output.activity.disk)
        || (activity.cd && !output.activity.cd)
        || (activity.net && !output.activity.net);
    output.activity.disk |= activity.disk;
    output.activity.cd |= activity.cd;
    output.activity.net |= activity.net;
    if frame.is_none() && serial.is_empty() && !cd_ejected && !changed {
        return;
    }
    output.cd_ejected |= cd_ejected;
    if frame.is_some() {
        output.frame = frame;
    }
    output.serial.append(serial);
    let excess = output.serial.len().saturating_sub(SERIAL_BACKLOG);
    if excess > 0 {
        output.serial.drain(..excess);
        output.serial_overflow = true;
    }
}
