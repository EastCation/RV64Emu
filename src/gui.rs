mod input;
mod media;
mod serial;
mod session;
mod settings;

use std::cell::RefCell;
use std::error::Error;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Button, Color32, Context, Layout, Rect, Sense, TextureHandle, Ui,
    ViewportCommand,
};
use rfd::{FileDialog, MessageDialog, MessageLevel};
use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
use windows_sys::Win32::UI::WindowsAndMessaging::MSG;
use winit::platform::windows::EventLoopBuilderExtWindows;

use crate::board::{Activity, BOARD_NAME, GuestExit};
use crate::display::Frame;
use crate::launch::{
    DisplayAdapter, MAX_MEMORY_MIB, NetBackend, PAYLOAD_MEMORY_MIB, UEFI_MEMORY_MIB, VmConfig,
};
use crate::model::MODELS;

use input::{Keyboard, Tablet};
use media::{create_vhd, disk_row, file_row, find_firmware, load_firmware_folder};
use serial::Serial;
use session::{Exit, Session};

pub(crate) fn run_default() -> Result<(), Box<dyn Error>> {
    // Explorer creates a private console for the CLI binary. Keep an existing shell attached.
    let mut processes = [0; 2];
    let own_console =
        unsafe { GetConsoleProcessList(processes.as_mut_ptr(), processes.len() as u32) } == 1;
    if own_console {
        unsafe { FreeConsole() };
    }
    let result = run(VmConfig::default(), false, true);
    if own_console && let Err(error) = &result {
        MessageDialog::new()
            .set_title(BOARD_NAME)
            .set_level(MessageLevel::Error)
            .set_description(error.to_string())
            .show();
    }
    result
}

pub(crate) fn run(mut config: VmConfig, demo: bool, restore: bool) -> Result<(), Box<dyn Error>> {
    let mut uefi = !demo && config.payload.is_none();
    let mut vhd_gib = 16;
    let mut restored = false;
    let mut saved_settings = None;
    if restore && !demo
        && let Some(saved) = settings::load()
    {
        config = saved.config;
        uefi = saved.uefi;
        vhd_gib = saved.vhd_gib;
        saved_settings = Some(settings::encode(&config, uefi, vhd_gib));
        restored = true;
    }
    if uefi && let Some([opensbi, code, vars]) = find_firmware() {
        config.opensbi.get_or_insert(opensbi);
        config.uefi.get_or_insert(code);
        config.uefi_vars.get_or_insert(vars);
    }
    // A restored "Serial only" selection must survive; only a fresh launch
    // defaults to the virtio GPU.
    if !restored && config.display == DisplayAdapter::None {
        config.display = DisplayAdapter::Virtio;
    }
    let settings_path = if restore && !demo {
        settings::path()
    } else {
        None
    };
    let persist = settings_path.is_some();
    let keyboard = Rc::new(RefCell::new(Keyboard::default()));
    let message_keyboard = Rc::clone(&keyboard);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1080.0, 760.0])
            .with_min_inner_size([790.0, 585.0]),
        event_loop_builder: Some(Box::new(move |builder| {
            builder.with_msg_hook(move |message| {
                // Winit passes a pointer to a live MSG for the duration of this callback.
                let msg = unsafe { &*message.cast::<MSG>() };
                message_keyboard.borrow_mut().message(msg)
            });
        })),
        ..Default::default()
    };
    // Nothing in the emulator asks to stay above other windows, but helper
    // scripts that drive the GUI leave a `WS_EX_TOPMOST` flag behind. Watch
    // from a background thread so a pinned window is released even while the
    // UI is idle and not repainting.
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(Duration::from_secs(1));
            detach_topmost();
        }
    });
    eframe::run_native(
        BOARD_NAME,
        options,
        Box::new(move |creation| {
            Serial::configure_font(&creation.egui_ctx);
            Ok(Box::new(App {
                autostart: std::env::var_os("MOERAIN_GUI_AUTOSTART").is_some(),
                keep_open: std::env::var_os("MOERAIN_GUI_KEEPOPEN").is_some(),
                persist,
                settings_path,
                saved_settings,
                settings_error: false,
                config,
                firmware_vars: None,
                uefi,
                keyboard,
                tablet: Tablet::default(),
                serial: Serial::default(),
                display_input: if uefi {
                    DisplayInput::Firmware
                } else {
                    DisplayInput::Virtio
                },
                zoom: None,
                session: None,
                power: Power::Off,
                tab: Tab::Settings,
                texture: None,
                large_display: false,
                notice: None,
                creating: None,
                confirm_close: false,
                vhd_gib,
                status_icons: None,
                activity: Activity::default(),
                disk_until: None,
                cd_until: None,
                net_until: None,
            }))
        }),
    )?;
    eprintln!("[gui] event loop returned; exiting");
    Ok(())
}

/// Clears `WS_EX_TOPMOST` on the emulator's own top-level windows.
///
/// Nothing in the emulator ever asks to stay above other windows, but helper
/// scripts that drive the GUI (`SetWindowPos(hwnd, HWND_TOPMOST, ...)`) leave
/// the flag behind. Checking periodically keeps the window a normal one that
/// other applications can cover.
#[cfg(windows)]
fn detach_topmost() {
    use std::sync::atomic::{AtomicU32, Ordering};

    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GWL_EXSTYLE, GetWindowLongW, GetWindowThreadProcessId, IsWindowVisible,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, WS_EX_TOPMOST,
    };
    use windows_sys::core::BOOL;

    /// `HWND_NOTOPMOST`: drop the flag, keep the current position in the band.
    const HWND_NOTOPMOST: isize = -2;

    static PID: AtomicU32 = AtomicU32::new(0);
    PID.store(std::process::id(), Ordering::Relaxed);

    unsafe extern "system" fn visit(hwnd: HWND, _: LPARAM) -> BOOL {
        let mut owner = 0u32;
        // SAFETY: `owner` is a valid out-parameter for this call.
        unsafe { GetWindowThreadProcessId(hwnd, &mut owner) };
        // SAFETY: `hwnd` comes from the enumeration and is still valid here.
        if owner != PID.load(Ordering::Relaxed) || unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }
        // SAFETY: as above; `GWL_EXSTYLE` reads a 32-bit style word.
        let style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        if style & WS_EX_TOPMOST != 0 {
            // SAFETY: `HWND_NOTOPMOST` with only size/position/activation
            // suppressed is the documented way to leave the topmost band.
            unsafe {
                SetWindowPos(
                    hwnd,
                    HWND_NOTOPMOST as HWND,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
        1
    }

    // SAFETY: the callback only touches the enumerated window handles.
    unsafe { EnumWindows(Some(visit), 0) };
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Tab {
    Display,
    Serial,
    Settings,
}

impl Tab {
    fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "display" => Some(Self::Display),
            "serial" => Some(Self::Serial),
            "settings" => Some(Self::Settings),
            _ => None,
        }
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Power {
    Off,
    Starting,
    Running,
    Paused,
    Stopping(AfterStop),
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum AfterStop {
    StayOff,
    Restart,
    Close,
}

#[derive(PartialEq, Eq)]
enum DisplayInput {
    Firmware,
    Virtio,
}

#[derive(Clone, Copy)]
enum DiskBus {
    Sata,
    Virtio,
    Ide,
}

struct App {
    /// Whether to press "Power on" automatically on the first frame. The
    /// harness sets `MOERAIN_GUI_AUTOSTART=1` so an install can run without
    /// synthesising mouse clicks into the window.
    autostart: bool,
    /// Ignore window close requests while a guest is running. Long scripted
    /// installs use this so an accidental click on the title-bar X cannot throw
    /// away an hour of guest work; the Power off button still stops the guest.
    keep_open: bool,
    /// Save machine settings after every change and restore them on the next
    /// normal (argument-free) launch.
    persist: bool,
    settings_path: Option<PathBuf>,
    saved_settings: Option<String>,
    settings_error: bool,
    config: VmConfig,
    firmware_vars: Option<Arc<[u8]>>,
    uefi: bool,
    session: Option<Session>,
    power: Power,
    tab: Tab,
    keyboard: Rc<RefCell<Keyboard>>,
    tablet: Tablet,
    serial: Serial,
    display_input: DisplayInput,
    /// Guest framebuffer zoom in percent; `None` fits the window.
    zoom: Option<u16>,
    texture: Option<TextureHandle>,
    large_display: bool,
    notice: Option<(String, bool)>,
    creating: Option<DiskBus>,
    confirm_close: bool,
    vhd_gib: u32,
    status_icons: Option<StatusIcons>,
    activity: Activity,
    disk_until: Option<Instant>,
    cd_until: Option<Instant>,
    net_until: Option<Instant>,
}

struct StatusIcons {
    cpu: TextureHandle,
    disk: TextureHandle,
    dvd: TextureHandle,
    net: TextureHandle,
    display: TextureHandle,
}

impl StatusIcons {
    fn load(ctx: &Context) -> Self {
        fn icon(ctx: &Context, name: &str, bytes: &[u8]) -> TextureHandle {
            let image = image::load_from_memory(bytes)
                .expect("the built-in Papirus icon is valid PNG")
                .to_rgba8();
            let size = [image.width() as usize, image.height() as usize];
            let pixels = egui::ColorImage::from_rgba_unmultiplied(size, image.as_raw());
            ctx.load_texture(name, pixels, egui::TextureOptions::LINEAR)
        }
        Self {
            cpu: icon(ctx, "papirus-cpu", include_bytes!("../assets/papirus/cpu.png")),
            disk: icon(
                ctx,
                "papirus-disk",
                include_bytes!("../assets/papirus/drive-harddisk.png"),
            ),
            dvd: icon(
                ctx,
                "papirus-dvd",
                include_bytes!("../assets/papirus/media-optical.png"),
            ),
            net: icon(
                ctx,
                "papirus-net",
                include_bytes!("../assets/papirus/network-wired.png"),
            ),
            display: icon(
                ctx,
                "papirus-display",
                include_bytes!("../assets/papirus/video-television.png"),
            ),
        }
    }
}

impl App {
    fn start(&mut self) {
        let mut config = self.config.clone();
        if self.uefi {
            if config.opensbi.is_none() || config.uefi.is_none() || config.uefi_vars.is_none() {
                self.tab = Tab::Settings;
                self.error("Choose OpenSBI and both EDK II flash images before powering on.");
                return;
            }
            config.payload = None;
        } else {
            config.uefi = None;
            config.uefi_vars = None;
        }
        match Session::spawn(config, self.firmware_vars.clone()) {
            Ok(session) => {
                self.session = Some(session);
                self.power = Power::Starting;
                self.texture = None;
                self.large_display = false;
                self.serial = Serial::default();
                let display = self.config.display;
                self.display_input = if self.uefi || display == DisplayAdapter::RamFramebuffer {
                    DisplayInput::Firmware
                } else {
                    DisplayInput::Virtio
                };
                self.notice = None;
                if display == DisplayAdapter::RamFramebuffer
                    || (self.uefi
                        && display == DisplayAdapter::Virtio
                        && self.config.sata_cd.is_some()
                        && std::env::var_os("MOERAIN_SERIAL_IN").is_none())
                {
                    self.tab = Tab::Display;
                } else if self.tab == Tab::Settings || display == DisplayAdapter::None {
                    self.tab = Tab::Serial;
                }
                if let Some(tab) = std::env::var("MOERAIN_GUI_TAB")
                    .ok()
                    .and_then(|name| Tab::from_name(&name))
                {
                    self.tab = tab;
                }
            }
            Err(error) => self.error(error.to_string()),
        }
    }

    fn stop(&mut self, after: AfterStop) {
        self.release_input();
        if let Some(session) = &self.session {
            session.stop();
            self.power = Power::Stopping(after);
        }
    }

    fn toggle_pause(&mut self) {
        self.release_input();
        if let Some(session) = &self.session {
            let pause = self.power == Power::Running;
            session.pause(pause);
            self.power = if pause { Power::Paused } else { Power::Running };
        }
    }

    fn release_input(&mut self) {
        if let Some(session) = &self.session {
            self.keyboard.borrow_mut().release(session);
            self.tablet.release(session);
        }
    }

    fn poll_session(&mut self, ctx: &Context) {
        let Some(session) = &self.session else {
            return;
        };
        let finished = session.finished();
        let output = session.output();
        self.note_activity(output.activity);
        if output.started && self.power == Power::Starting {
            self.power = Power::Running;
        }
        if output.cd_ejected && self.config.sata_cd.take().is_some() {
            self.notice = Some(("The guest ejected the CD-ROM.".into(), false));
        }
        if output.serial_overflow {
            self.serial = Serial::default();
            self.serial.process(b"[Serial output skipped]\r\n");
        }
        self.serial.process(&output.serial);
        if let Some(frame) = output.frame {
            self.update_frame(ctx, frame);
        }
        if finished {
            self.release_input();
            let previous = std::mem::replace(&mut self.power, Power::Off);
            let stopped = match self.session.take().unwrap().join() {
                Ok(stopped) => stopped,
                Err(error) => {
                    if previous == Power::Starting {
                        self.tab = Tab::Settings;
                    }
                    self.error(error);
                    return;
                }
            };
            if let Some(vars) = stopped.firmware_vars {
                self.firmware_vars = Some(vars);
            }
            match (stopped.exit, previous) {
                (_, Power::Stopping(AfterStop::Restart)) => self.start(),
                (_, Power::Stopping(AfterStop::Close)) => {
                    ctx.send_viewport_cmd(ViewportCommand::Close)
                }
                (Exit::PowerOff, _) | (_, Power::Stopping(AfterStop::StayOff)) => {
                    self.texture = None;
                    self.large_display = false;
                }
                (Exit::Guest(GuestExit::Reboot), _) => self.start(),
                (Exit::Guest(GuestExit::Shutdown(0)), _) => {
                    self.notice = Some(("Guest shut down.".into(), false));
                }
                (Exit::Guest(GuestExit::Shutdown(code)), _) => {
                    self.error(format!("Guest exited with status {code}."))
                }
            }
        }
    }

    fn update_frame(&mut self, ctx: &Context, frame: Frame) {
        let max_side = ctx.input(|input| input.max_texture_side);
        self.large_display = frame.width > max_side || frame.height > max_side;
        if frame.width == 0 || self.large_display {
            self.texture = None;
            return;
        }
        let image =
            egui::ColorImage::from_rgba_unmultiplied([frame.width, frame.height], &frame.rgba);
        if let Some(texture) = &mut self.texture {
            texture.set(image, egui::TextureOptions::NEAREST);
        } else {
            self.texture =
                Some(ctx.load_texture("guest-scanout", image, egui::TextureOptions::NEAREST));
        }
    }

    fn error(&mut self, message: impl Into<String>) {
        self.notice = Some((message.into(), true));
    }

    fn ensure_icons(&mut self, ctx: &Context) {
        if self.status_icons.is_none() {
            self.status_icons = Some(StatusIcons::load(ctx));
        }
    }

    fn note_activity(&mut self, activity: Activity) {
        if activity == self.activity {
            return;
        }
        let now = Instant::now();
        let hold = Duration::from_millis(260);
        if activity.disk && !self.activity.disk {
            self.disk_until = Some(now + hold);
        }
        if activity.cd && !self.activity.cd {
            self.cd_until = Some(now + hold);
        }
        if activity.net && !self.activity.net {
            self.net_until = Some(now + hold);
        }
        self.activity = activity;
    }

    fn status_lights(&mut self, ui: &mut Ui) {
        let Some(icons) = self.status_icons.as_ref() else {
            return;
        };
        let now = Instant::now();
        let running = matches!(self.power, Power::Running | Power::Paused);
        let disk_attached = self.config.sata.is_some()
            || self.config.ide_disk.is_some()
            || self.config.virtio_disk.is_some();
        let media_attached = self.config.sata_cd.is_some();
        let net_attached = self.config.net.is_on();
        let display_attached = self.config.display != DisplayAdapter::None;

        let disk_lit = disk_attached
            && (self.activity.disk || self.disk_until.is_some_and(|until| until > now));
        let media_lit = media_attached
            && (self.activity.cd || self.cd_until.is_some_and(|until| until > now));
        let net_lit = net_attached
            && (self.activity.net || self.net_until.is_some_and(|until| until > now));
        let display_lit = display_attached && self.texture.is_some() && running;

        ui.spacing_mut().item_spacing.x = 2.0;
        // Right-to-left layout: the first item is the rightmost.
        status_light(ui, &icons.cpu, true, running, "处理器 / CPU");
        status_light(
            ui,
            &icons.display,
            display_attached,
            display_lit,
            "显示输出 / Display",
        );
        status_light(ui, &icons.net, net_attached, net_lit, "网络 / Network");
        status_light(ui, &icons.dvd, media_attached, media_lit, "光盘 / DVD");
        status_light(ui, &icons.disk, disk_attached, disk_lit, "硬盘 / Disk");
    }

    fn controls(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.heading(BOARD_NAME);
            ui.separator();
            if ui
                .add_enabled(self.power == Power::Off, Button::new("Power on"))
                .clicked()
            {
                self.start();
            }
            let running = matches!(self.power, Power::Running | Power::Paused);
            let pause = if self.power == Power::Paused {
                "Resume"
            } else {
                "Pause"
            };
            if ui.add_enabled(running, Button::new(pause)).clicked() {
                self.toggle_pause();
            }
            if ui
                .add_enabled(running, Button::new("Reset"))
                .on_hover_text("Restart the guest from firmware")
                .clicked()
            {
                self.stop(AfterStop::Restart);
            }
            let can_stop = matches!(self.power, Power::Starting | Power::Running | Power::Paused);
            if ui
                .add_enabled(can_stop, Button::new("Power off"))
                .on_hover_text("Stop the guest immediately")
                .clicked()
            {
                self.stop(AfterStop::StayOff);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (color, state) = match self.power {
                    Power::Off => (Color32::GRAY, "Powered off"),
                    Power::Starting => (Color32::LIGHT_BLUE, "Starting"),
                    Power::Running => (Color32::LIGHT_GREEN, "Running"),
                    Power::Paused => (Color32::YELLOW, "Paused"),
                    Power::Stopping(AfterStop::Restart) => (Color32::LIGHT_BLUE, "Resetting"),
                    Power::Stopping(_) => (Color32::LIGHT_BLUE, "Powering off"),
                };
                ui.colored_label(color, state);
            });
        });
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Display, "Display");
            ui.selectable_value(&mut self.tab, Tab::Serial, "Serial");
            ui.selectable_value(&mut self.tab, Tab::Settings, "Machine settings");
            if self.config.sata_cd.is_some()
                && matches!(self.power, Power::Running | Power::Paused)
                && let Some(session) = &self.session
                && ui
                    .button("Eject CD-ROM")
                    .on_hover_text("Remove the ISO from the running machine and its next boot.")
                    .clicked()
            {
                session.eject_cd();
                self.config.sata_cd = None;
                self.notice = Some(("CD-ROM ejected.".into(), false));
            }
        });
    }

    fn display(&mut self, ui: &mut Ui) {
        let Some(texture) = self.texture.clone() else {
            self.release_input();
            let text = if self.large_display {
                "The guest resolution is too large for the host display renderer."
            } else if self.power == Power::Off {
                "Power on the machine to see the guest display."
            } else if self.config.display == DisplayAdapter::None {
                "The graphics adapter is disabled. Use the Serial tab."
            } else {
                "Waiting for the guest display. Firmware can be operated from the Serial tab."
            };
            let (rect, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
            ui.painter().rect_filled(rect, 4, Color32::from_gray(9));
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                text,
                egui::TextStyle::Body.resolve(ui.style()),
                Color32::LIGHT_GRAY,
            );
            return;
        };
        ui.horizontal(|ui| {
            let [width, height] = texture.size();
            let adapter = if self.config.display == DisplayAdapter::RamFramebuffer {
                "RAM framebuffer"
            } else {
                "virtio-gpu"
            };
            ui.strong(format!("{adapter} · {width} × {height}"));
            ui.separator();
            if self.config.display == DisplayAdapter::Virtio {
                ui.selectable_value(
                    &mut self.display_input,
                    DisplayInput::Firmware,
                    "Firmware keyboard",
                )
                .on_hover_text("Send keys over the serial port for UEFI and boot menus.");
                ui.selectable_value(
                    &mut self.display_input,
                    DisplayInput::Virtio,
                    "Virtio input",
                )
                .on_hover_text("Send keyboard and pointer input to virtio-input drivers.");
            }
            ui.separator();
            ui.weak(match self.display_input {
                DisplayInput::Firmware => "Click the display to type via UART.",
                DisplayInput::Virtio if self.keyboard.borrow().captured() => {
                    "Ctrl+Alt+F12 releases the keyboard."
                }
                DisplayInput::Virtio => "Click the display to capture the keyboard.",
            });
            ui.separator();
            ui.label("Zoom");
            let selected = self
                .zoom
                .map_or_else(|| "Fit".to_owned(), |percent| format!("{percent}%"));
            egui::ComboBox::from_id_salt("display-zoom")
                .selected_text(selected)
                .width(72.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.zoom, None, "Fit to window");
                    for percent in [50u16, 75, 100, 125, 150, 200, 300] {
                        ui.selectable_value(&mut self.zoom, Some(percent), format!("{percent}%"));
                    }
                })
                .response
                .on_hover_text("Use scrollbars when the guest is larger than the window.");
        });
        let available = ui.available_size();
        let natural = texture.size_vec2();
        let fit = (available.x / natural.x).min(available.y / natural.y);
        let scale = self.zoom.map_or(fit, |percent| percent as f32 / 100.0);
        if scale <= 0.0 {
            return;
        }
        let drawn = natural * scale;
        let content = egui::vec2(drawn.x.max(available.x), drawn.y.max(available.y));
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let (area, _) = ui.allocate_exact_size(content, Sense::hover());
                let rect = Rect::from_center_size(area.center(), drawn);
                ui.painter().rect_filled(area, 4, Color32::from_gray(9));
                ui.painter().image(
                    texture.id(),
                    rect,
                    Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
                let response = ui.interact(
                    rect,
                    ui.make_persistent_id("guest-display"),
                    Sense::click_and_drag(),
                );
                if self.power != Power::Running || self.confirm_close {
                    response.surrender_focus();
                    self.release_input();
                } else if self.display_input == DisplayInput::Firmware {
                    self.release_input();
                    if let Err(error) = self.serial.send_keys(ui, &response, self.session.as_ref())
                    {
                        self.error(error);
                    }
                    if response.has_focus() {
                        ui.painter().rect_stroke(
                            rect,
                            0,
                            egui::Stroke::new(1.0, ui.visuals().selection.stroke.color),
                            egui::StrokeKind::Inside,
                        );
                    }
                } else if let Some(session) = &self.session {
                    self.keyboard.borrow_mut().capture(&response, session);
                    self.tablet.update(ui, &response, session);
                }
            });
    }

    fn settings(&mut self, ui: &mut Ui, parent: &eframe::Frame) {
        if self.power != Power::Off {
            ui.weak("Power off the machine to change its hardware or media.");
        } else if self.persist {
            ui.weak("Machine settings are saved and restored on the next launch.");
        }
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.add_enabled_ui(self.power == Power::Off, |ui| {
                ui.heading("Processor");
                ui.horizontal(|ui| {
                    ui.label("Model");
                    let index = self.config.cpu_model.min(MODELS.len() - 1);
                    egui::ComboBox::from_id_salt("cpu-model")
                        .selected_text(MODELS[index].name)
                        .width(190.0)
                        .show_ui(ui, |ui| {
                            for (choice, candidate) in MODELS.iter().enumerate() {
                                ui.selectable_value(
                                    &mut self.config.cpu_model,
                                    choice,
                                    candidate.label(),
                                );
                            }
                        })
                        .response
                        .on_hover_text(
                            "The processor model also selects the number of host JIT threads.",
                        );
                    let index = self.config.cpu_model.min(MODELS.len() - 1);
                    ui.weak(MODELS[index].detail());
                });
                ui.horizontal(|ui| {
                    let index = self.config.cpu_model.min(MODELS.len() - 1);
                    let model_threads = usize::from(MODELS[index].threads);
                    let mut threads = self.config.threads.unwrap_or(model_threads);
                    ui.label("Host JIT threads");
                    if ui
                        .add(egui::DragValue::new(&mut threads).range(1..=64))
                        .changed()
                    {
                        self.config.threads = Some(threads);
                    }
                    if self.config.threads.is_some() && ui.button("Model default").clicked() {
                        self.config.threads = None;
                    }
                    ui.weak("Block translation and prefetch workers.");
                });
                ui.separator();
                ui.heading("Boot and memory");
                ui.horizontal(|ui| {
                    ui.radio_value(&mut self.uefi, true, "UEFI");
                    ui.radio_value(&mut self.uefi, false, "Raw payload / built-in demo");
                    let default = if self.uefi {
                        UEFI_MEMORY_MIB
                    } else {
                        PAYLOAD_MEMORY_MIB
                    };
                    let mut ram = self.config.memory_mib.unwrap_or(default);
                    ui.label("RAM");
                    if ui
                        .add(
                            egui::DragValue::new(&mut ram)
                                .range(PAYLOAD_MEMORY_MIB..=MAX_MEMORY_MIB)
                                .suffix(" MiB")
                                .speed(16),
                        )
                        .changed()
                    {
                        self.config.memory_mib = Some(ram);
                    }
                });
                if self.uefi {
                    let old_vars_path = self.config.uefi_vars.clone();
                    let mut changed = false;
                    if ui.button("Firmware folder…").clicked()
                        && let Some(dir) = FileDialog::new()
                            .set_parent(parent)
                            .set_title("QEMU firmware folder")
                            .pick_folder()
                    {
                        match load_firmware_folder(&mut self.config, &dir) {
                            Ok(()) => changed = true,
                            Err(error) => self.error(error),
                        }
                    }
                    changed |= file_row(
                        ui,
                        parent,
                        "OpenSBI FW_DYNAMIC",
                        &mut self.config.opensbi,
                        ("Firmware", &["bin"]),
                    );
                    changed |= file_row(
                        ui,
                        parent,
                        "EDK II code flash",
                        &mut self.config.uefi,
                        ("Flash images", &["fd", "bin"]),
                    );
                    changed |= file_row(
                        ui,
                        parent,
                        "EDK II variables",
                        &mut self.config.uefi_vars,
                        ("Flash images", &["fd", "bin"]),
                    );
                    if changed {
                        self.notice = None;
                    }
                    if self.config.uefi_vars != old_vars_path {
                        self.firmware_vars = None;
                    }
                } else {
                    file_row(
                        ui,
                        parent,
                        "OpenSBI (optional)",
                        &mut self.config.opensbi,
                        ("Firmware", &["bin"]),
                    );
                    file_row(
                        ui,
                        parent,
                        "Raw payload",
                        &mut self.config.payload,
                        ("Payload", &["bin"]),
                    );
                    ui.weak(
                        "With no payload selected, the built-in guest prints a message to Serial.",
                    );
                }
                ui.separator();
                ui.heading("Storage");
                file_row(
                    ui,
                    parent,
                    "SATA CD-ROM",
                    &mut self.config.sata_cd,
                    ("ISO images", &["iso"]),
                );
                if disk_row(
                    ui,
                    parent,
                    "SATA AHCI disk",
                    &mut self.config.sata,
                    &mut self.config.sata_write,
                ) {
                    self.creating = Some(DiskBus::Sata);
                }
                if disk_row(
                    ui,
                    parent,
                    "Virtio disk",
                    &mut self.config.virtio_disk,
                    &mut self.config.virtio_write,
                ) {
                    self.creating = Some(DiskBus::Virtio);
                }
                if disk_row(
                    ui,
                    parent,
                    "PCI IDE disk",
                    &mut self.config.ide_disk,
                    &mut self.config.ide_write,
                ) {
                    self.creating = Some(DiskBus::Ide);
                }
                ui.separator();
                ui.heading("Network and display");
                let mut nat = self.config.net.is_on();
                if ui
                    .checkbox(&mut nat, "User-mode NAT (built-in libslirp)")
                    .on_hover_text(
                        "No external backend is needed. Set MOERAIN_SLIRP_DLL or place \
                         libslirp-0.dll beside the executable to override the bundled build.",
                    )
                    .changed()
                {
                    self.config.net = if nat {
                        NetBackend::Auto
                    } else {
                        NetBackend::Off
                    };
                }
                ui.weak("DHCP 10.0.2.15/24 · gateway 10.0.2.2 · DNS 10.0.2.3");
                if let NetBackend::Dll(path) = &self.config.net {
                    ui.weak(format!("using {}", path.display()));
                }
                ui.horizontal(|ui| {
                    ui.label("Display");
                    ui.radio_value(
                        &mut self.config.display,
                        DisplayAdapter::Virtio,
                        "Virtio GPU and input",
                    );
                    ui.radio_value(
                        &mut self.config.display,
                        DisplayAdapter::RamFramebuffer,
                        "RAM framebuffer",
                    )
                    .on_hover_text("Use the UEFI framebuffer for guests such as LiberNT.");
                    ui.radio_value(
                        &mut self.config.display,
                        DisplayAdapter::None,
                        "Serial only",
                    );
                });
            });
        });
    }

    fn new_disk(&mut self, ctx: &Context, parent: &eframe::Frame) {
        let Some(bus) = self.creating else {
            return;
        };
        let modal = egui::Modal::new(egui::Id::new("new-vhd")).show(ctx, |ui| {
            ui.heading("New dynamic VHD");
            ui.label("The file grows as the guest writes to it.");
            ui.horizontal(|ui| {
                ui.label("Virtual capacity");
                ui.add(
                    egui::DragValue::new(&mut self.vhd_gib)
                        .range(1..=2040)
                        .suffix(" GiB"),
                );
            });
            ui.horizontal(|ui| {
                let create = ui.button("Choose file…").clicked();
                if ui.button("Cancel").clicked() {
                    ui.close();
                }
                create
            })
            .inner
        });
        if modal.should_close() {
            self.creating = None;
        }
        if modal.inner
            && let Some(mut path) = FileDialog::new()
                .set_parent(parent)
                .set_title("Create dynamic VHD")
                .set_file_name("moerain.vhd")
                .add_filter("Dynamic VHD", &["vhd"])
                .save_file()
        {
            if path.extension().is_none() {
                path.set_extension("vhd");
            }
            match create_vhd(&path, self.vhd_gib) {
                Ok(()) => {
                    let (disk, writable) = match bus {
                        DiskBus::Sata => (&mut self.config.sata, &mut self.config.sata_write),
                        DiskBus::Virtio => {
                            (&mut self.config.virtio_disk, &mut self.config.virtio_write)
                        }
                        DiskBus::Ide => (&mut self.config.ide_disk, &mut self.config.ide_write),
                    };
                    *disk = Some(path);
                    *writable = false;
                    self.notice = Some((
                        "VHD created and attached. Enable guest writes to install to it.".into(),
                        false,
                    ));
                }
                Err(error) => self.error(error.to_string()),
            }
            self.creating = None;
        }
    }

    fn show_close_confirmation(&mut self, ctx: &Context) {
        let running = self.session.is_some();
        let modal = egui::Modal::new(egui::Id::new("confirm-close")).show(ctx, |ui| {
            ui.heading(format!("Close {BOARD_NAME}?"));
            if running {
                ui.label("The guest will be powered off immediately.");
            }
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    ui.close();
                }
                ui.button(if running {
                    "Power off and close"
                } else {
                    "Close"
                })
                .clicked()
            })
            .inner
        });
        if modal.inner {
            self.confirm_close = false;
            if running {
                self.stop(AfterStop::Close);
            } else {
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
        } else if modal.should_close() {
            self.confirm_close = false;
        }
    }

    /// Write the machine settings only when they differ from the last saved
    /// state. Scripted `--gui` runs opt out so they cannot clobber the user's
    /// last interactive configuration.
    fn persist_if_changed(&mut self) {
        if !self.persist {
            return;
        }
        let text = settings::encode(&self.config, self.uefi, self.vhd_gib);
        if self.saved_settings.as_deref() == Some(text.as_str()) {
            return;
        }
        let Some(path) = &self.settings_path else {
            self.persist = false;
            return;
        };
        match settings::save(path, &text) {
            Ok(()) => {
                self.saved_settings = Some(text);
                self.settings_error = false;
            }
            Err(error) if !self.settings_error => {
                self.settings_error = true;
                self.error(format!(
                    "Could not save settings to {}: {error}",
                    path.display()
                ));
            }
            Err(_) => {}
        }
    }
}

/// One VMware-style indicator: grey when the device is not attached, dim when
/// idle, bright with a soft glow while the guest is using it.
fn status_light(ui: &mut Ui, texture: &TextureHandle, attached: bool, lit: bool, tooltip: &str) {
    let size = egui::vec2(18.0, 18.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
    let dark = ui.visuals().dark_mode;
    let tint = if !attached {
        if dark {
            egui::Color32::from_gray(55)
        } else {
            egui::Color32::from_gray(200)
        }
    } else if lit {
        egui::Color32::WHITE
    } else if dark {
        egui::Color32::from_gray(125)
    } else {
        egui::Color32::from_gray(150)
    };
    if attached && lit {
        let glow = egui::Color32::from_rgba_unmultiplied(96, 205, 128, 46);
        ui.painter().circle_filled(rect.center(), size.x * 0.85, glow);
    }
    egui::Image::from_texture(egui::load::SizedTexture::new(texture.id(), size))
        .tint(tint)
        .paint_at(ui, rect);
    response.on_hover_text(tooltip);
}

impl eframe::App for App {
    fn update(&mut self, ctx: &Context, parent: &mut eframe::Frame) {
        if std::mem::take(&mut self.autostart) && self.power == Power::Off {
            self.start();
        }
        if ctx.input(|input| input.viewport().close_requested())
            && (self.session.is_some() || self.confirm_close)
        {
            eprintln!("[gui] close requested; session={}", self.session.is_some());
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            if self.keep_open && self.session.is_some() {
                self.notice = Some((
                    "Close ignored: scripted run in progress. Use Power off to stop.".into(),
                    false,
                ));
            } else if self.power != Power::Stopping(AfterStop::Close) {
                self.confirm_close = true;
                self.release_input();
            }
        }
        self.poll_session(ctx);
        self.ensure_icons(ctx);
        egui::TopBottomPanel::top("machine-controls").show(ctx, |ui| {
            ui.add_enabled_ui(!self.confirm_close, |ui| self.controls(ui));
        });
        egui::TopBottomPanel::bottom("machine-status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if let Some((message, error)) = &self.notice {
                    let color = if *error {
                        ui.visuals().error_fg_color
                    } else {
                        ui.visuals().text_color()
                    };
                    ui.colored_label(color, message);
                }
                let model = &MODELS[self.config.cpu_model.min(MODELS.len() - 1)];
                ui.weak(format!("{BOARD_NAME} · {} ({})", model.name, model.latin));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.status_lights(ui);
                });
            });
        });
        if self.tab != Tab::Display {
            self.release_input();
        }
        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            Tab::Display => self.display(ui),
            Tab::Serial => {
                if self.texture.is_some() && self.uefi && self.power == Power::Running {
                    ui.weak("If the boot menu is on Display, use Firmware keyboard there.");
                }
                let input = self
                    .session
                    .as_ref()
                    .filter(|_| self.power == Power::Running && !self.confirm_close);
                if let Err(error) = self.serial.show(ui, input) {
                    self.error(error);
                }
            }
            Tab::Settings => self.settings(ui, parent),
        });
        self.new_disk(ctx, parent);
        if self.confirm_close {
            self.show_close_confirmation(ctx);
        }
        if self.session.is_some() {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
        self.persist_if_changed();
    }
}

impl Drop for App {
    fn drop(&mut self) {
        eprintln!("[gui] app is being dropped (window closing)");
        if let Some(session) = self.session.take() {
            session.stop();
            let _ = session.join();
        }
    }
}
