use eframe::egui::{
    self, Align2, Color32, Event, EventFilter, FontData, FontDefinitions, FontFamily, FontId, Key,
    Modifiers, Pos2, Rect, Response, Sense, Stroke, StrokeKind, Ui, vec2,
};
use vt100::{Color, Parser};

use super::session::Session;

const ROWS: u16 = 25;
const COLS: u16 = 80;
const FONT_NAME: &str = "JetBrains Mono Nerd Font Mono";
const CJK_NAME: &str = "system CJK fallback";

/// Plain TrueType CJK fonts that are usually present on a Windows host. They
/// are loaded at runtime so the processor names (房山·什刹海 …) render instead
/// of showing empty boxes, without bundling a 10 MiB font in the repository.
const CJK_FONT_PATHS: &[&str] = &[
    "C:\\Windows\\Fonts\\simhei.ttf",
    "C:\\Windows\\Fonts\\Deng.ttf",
    "C:\\Windows\\Fonts\\simkai.ttf",
    "C:\\Windows\\Fonts\\simfang.ttf",
    "C:\\Windows\\Fonts\\NotoSansCJKsc-Regular.otf",
];
const BACKGROUND: Color32 = Color32::from_rgb(14, 19, 28);
const FOREGROUND: Color32 = Color32::from_rgb(218, 231, 223);

pub(super) struct Serial {
    parser: Parser,
    decoder: vte::Parser,
    character_sets: DecGraphics,
}

impl Default for Serial {
    fn default() -> Self {
        Self {
            parser: Parser::new(ROWS, COLS, 2000),
            decoder: vte::Parser::new(),
            character_sets: DecGraphics::default(),
        }
    }
}

impl Serial {
    pub(super) fn configure_font(ctx: &egui::Context) {
        let mut fonts = FontDefinitions::default();
        let data = FontData::from_static(include_bytes!(
            "../../assets/fonts/JetBrainsMonoNerdFontMono-Regular.ttf"
        ));
        fonts.font_data.insert(FONT_NAME.to_owned(), data.into());
        let mut terminal_fonts = fonts.families[&FontFamily::Monospace].clone();
        terminal_fonts.insert(0, FONT_NAME.to_owned());

        if let Some(bytes) = CJK_FONT_PATHS
            .iter()
            .find_map(|path| std::fs::read(path).ok())
        {
            fonts
                .font_data
                .insert(CJK_NAME.to_owned(), FontData::from_owned(bytes).into());
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                fonts
                    .families
                    .entry(family)
                    .or_default()
                    .push(CJK_NAME.to_owned());
            }
            terminal_fonts.push(CJK_NAME.to_owned());
        }

        fonts
            .families
            .insert(FontFamily::Name(FONT_NAME.into()), terminal_fonts);
        ctx.set_fonts(fonts);
    }

    pub(super) fn process(&mut self, bytes: &[u8]) {
        // vt100 handles the screen but leaves DEC line drawing untranslated, including
        // the borders in the Debian installer. Translate printable bytes only.
        let mut start = 0;
        for (index, byte) in bytes.iter().enumerate() {
            self.decoder
                .advance(&mut self.character_sets, std::slice::from_ref(byte));
            if let Some(glyph) = self.character_sets.glyph.take() {
                self.parser.process(&bytes[start..index]);
                self.parser
                    .process(glyph.encode_utf8(&mut [0; 4]).as_bytes());
                start = index + 1;
            }
        }
        self.parser.process(&bytes[start..]);
    }

    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        session: Option<&Session>,
    ) -> Result<(), &'static str> {
        ui.horizontal(|ui| {
            ui.strong("UART · 115200 baud");
            if ui.button("Copy screen").clicked() {
                ui.ctx().copy_text(self.parser.screen().contents());
            }
            if ui
                .add_enabled(
                    self.parser.screen().scrollback() > 0,
                    egui::Button::new("Live"),
                )
                .clicked()
            {
                self.parser.screen_mut().set_scrollback(0);
            }
        });
        ui.weak("Click to type. Scroll for history. Debian installer: Ctrl+A, then 1–4 switches screens.");

        let (_, rect) = ui.allocate_space(ui.available_size());
        let response = ui.interact(
            rect,
            ui.make_persistent_id("serial-terminal"),
            Sense::click(),
        );
        if response.hovered() {
            let wheel = ui.input(|input| input.raw_scroll_delta.y);
            if wheel.abs() >= 1.0 {
                let lines = (wheel.abs() / 16.0).ceil() * wheel.signum();
                let offset = self
                    .parser
                    .screen()
                    .scrollback()
                    .saturating_add_signed(lines as isize);
                self.parser.screen_mut().set_scrollback(offset);
            }
        }

        let sent = self.send_keys(ui, &response, session);
        self.paint(ui, rect, response.has_focus() && session.is_some());
        sent
    }

    pub(super) fn send_keys(
        &mut self,
        ui: &Ui,
        response: &Response,
        session: Option<&Session>,
    ) -> Result<(), &'static str> {
        let Some(session) = session else {
            response.surrender_focus();
            return Ok(());
        };
        if response.clicked_elsewhere() {
            response.surrender_focus();
        } else if response.clicked() {
            response.request_focus();
        }
        if !response.has_focus() {
            return Ok(());
        }
        ui.memory_mut(|memory| {
            memory.set_focus_lock_filter(
                response.id,
                EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            )
        });
        let screen = self.parser.screen();
        let bytes = ui.input(|input| {
            let mut bytes = Vec::new();
            for event in &input.events {
                serial_key(event, screen, &mut bytes);
            }
            bytes
        });
        if bytes.is_empty() {
            return Ok(());
        }
        self.parser.screen_mut().set_scrollback(0);
        session.serial(bytes)
    }

    fn paint(&self, ui: &Ui, rect: Rect, focused: bool) {
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 4, BACKGROUND);
        if focused {
            painter.rect_stroke(
                rect,
                4,
                Stroke::new(1.0, ui.visuals().selection.stroke.color),
                StrokeKind::Inside,
            );
        }
        let room = rect.shrink(12.0);
        let grid_cells = vec2(f32::from(COLS), f32::from(ROWS));
        let mut font = FontId::new(20.0, FontFamily::Name(FONT_NAME.into()));
        let (cell_size, grid_size) = loop {
            let glyph = painter.layout_no_wrap("M".to_owned(), font.clone(), FOREGROUND);
            let cell_size = glyph.size();
            let grid_size = cell_size * grid_cells;
            if grid_size.x <= room.width() && grid_size.y <= room.height() {
                break (cell_size, grid_size);
            }
            font.size -= 1.0;
            if font.size < 8.0 {
                return;
            }
        };
        let origin = room.min + (room.size() - grid_size) / 2.0;
        let screen = self.parser.screen();
        for row in 0..ROWS {
            for col in 0..COLS {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let pos = origin + cell_size * vec2(f32::from(col), f32::from(row));
                let width = if cell.is_wide() { 2.0 } else { 1.0 };
                let area = Rect::from_min_size(pos, cell_size * vec2(width, 1.0));
                let mut fg = color(cell.fgcolor(), FOREGROUND, cell.bold());
                let mut bg = color(cell.bgcolor(), BACKGROUND, false);
                if cell.inverse() {
                    std::mem::swap(&mut fg, &mut bg);
                }
                if bg != BACKGROUND {
                    painter.rect_filled(area, 0, bg);
                }
                if cell.has_contents() && cell.contents() != " " {
                    painter.text(pos, Align2::LEFT_TOP, cell.contents(), font.clone(), fg);
                }
                if cell.underline() {
                    painter.hline(area.x_range(), area.bottom() - 1.0, Stroke::new(1.0, fg));
                }
            }
        }
        if focused && !screen.hide_cursor() && screen.scrollback() == 0 {
            let (row, col) = screen.cursor_position();
            let cursor = origin + cell_size * vec2(f32::from(col.min(COLS - 1)), f32::from(row));
            painter.line_segment(
                [
                    Pos2::new(cursor.x, cursor.y + cell_size.y - 1.0),
                    Pos2::new(cursor.x + cell_size.x, cursor.y + cell_size.y - 1.0),
                ],
                Stroke::new(2.0, FOREGROUND),
            );
        }
    }
}

#[derive(Clone, Copy, Default)]
struct CharacterSets {
    graphics: [bool; 2],
    active: usize,
}

#[derive(Default)]
struct DecGraphics {
    current: CharacterSets,
    saved: CharacterSets,
    glyph: Option<char>,
}

impl vte::Perform for DecGraphics {
    fn print(&mut self, char: char) {
        const GRAPHICS: [char; 32] = [
            ' ', '◆', '▒', '␉', '␌', '␍', '␊', '°', '±', '␤', '␋', '┘', '┐', '┌', '└', '┼', '⎺',
            '⎻', '─', '⎼', '⎽', '├', '┤', '┴', '┬', '│', '≤', '≥', 'π', '≠', '£', '·',
        ];
        if self.current.graphics[self.current.active] && ('_'..='~').contains(&char) {
            self.glyph = Some(GRAPHICS[char as usize - '_' as usize]);
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x0e => self.current.active = 1,
            0x0f => self.current.active = 0,
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        if ignore {
            return;
        }
        match (intermediates, byte) {
            ([b'('], set) => self.current.graphics[0] = set == b'0',
            ([b')'], set) => self.current.graphics[1] = set == b'0',
            ([], b'7') => self.saved = self.current,
            ([], b'8') => self.current = self.saved,
            ([], b'c') => *self = Self::default(),
            _ => {}
        }
    }
}

fn serial_key(event: &Event, screen: &vt100::Screen, bytes: &mut Vec<u8>) {
    match event {
        Event::Text(text) | Event::Ime(egui::ImeEvent::Commit(text)) => bytes.extend(text.bytes()),
        Event::Paste(text) => {
            if screen.bracketed_paste() {
                bytes.extend_from_slice(b"\x1b[200~");
            }
            bytes.extend(
                text.replace("\r\n", "\n")
                    .bytes()
                    .map(|byte| if byte == b'\n' { b'\r' } else { byte }),
            );
            if screen.bracketed_paste() {
                bytes.extend_from_slice(b"\x1b[201~");
            }
        }
        Event::Copy => bytes.push(3), // Ctrl+C (host copying is done with Copy screen).
        Event::Cut => bytes.push(24),
        Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } => {
            if modifiers.ctrl
                && let Some(char) = control_key(*key)
            {
                bytes.push(char);
            } else if let Some(sequence) =
                key_sequence(*key, *modifiers, screen.application_cursor())
            {
                bytes.extend_from_slice(sequence);
            }
        }
        _ => {}
    }
}

fn control_key(key: Key) -> Option<u8> {
    match key {
        Key::Space => Some(0),
        Key::OpenBracket => Some(27),
        Key::Backslash => Some(28),
        Key::CloseBracket => Some(29),
        Key::Num6 => Some(30),
        Key::Minus => Some(31),
        _ => match key.name().as_bytes() {
            [letter @ b'A'..=b'Z'] => Some(letter - b'A' + 1),
            _ => None,
        },
    }
}

fn key_sequence(key: Key, modifiers: Modifiers, application: bool) -> Option<&'static [u8]> {
    Some(match key {
        Key::ArrowUp if application => b"\x1bOA",
        Key::ArrowDown if application => b"\x1bOB",
        Key::ArrowRight if application => b"\x1bOC",
        Key::ArrowLeft if application => b"\x1bOD",
        Key::ArrowUp => b"\x1b[A",
        Key::ArrowDown => b"\x1b[B",
        Key::ArrowRight => b"\x1b[C",
        Key::ArrowLeft => b"\x1b[D",
        Key::Home => b"\x1b[H",
        Key::End => b"\x1b[F",
        Key::Insert => b"\x1b[2~",
        Key::Delete => b"\x1b[3~",
        Key::PageUp => b"\x1b[5~",
        Key::PageDown => b"\x1b[6~",
        Key::Backspace => b"\x7f",
        Key::Tab if modifiers.shift => b"\x1b[Z",
        Key::Tab => b"\t",
        Key::Escape => b"\x1b",
        Key::Enter => b"\r",
        Key::F1 => b"\x1bOP",
        Key::F2 => b"\x1bOQ",
        Key::F3 => b"\x1bOR",
        Key::F4 => b"\x1bOS",
        Key::F5 => b"\x1b[15~",
        Key::F6 => b"\x1b[17~",
        Key::F7 => b"\x1b[18~",
        Key::F8 => b"\x1b[19~",
        Key::F9 => b"\x1b[20~",
        Key::F10 => b"\x1b[21~",
        Key::F11 => b"\x1b[23~",
        Key::F12 => b"\x1b[24~",
        _ => return None,
    })
}

fn color(value: Color, default: Color32, bold: bool) -> Color32 {
    const PALETTE: [u32; 16] = [
        0x141922, 0xd35660, 0x72c48b, 0xdcb963, 0x659af2, 0xc085ec, 0x5cc6cd, 0xdce3e9, 0x6d7785,
        0xff7980, 0x9fe6ac, 0xffda89, 0x91b7ff, 0xe2a8ff, 0x82e4eb, 0xfafafa,
    ];
    match value {
        Color::Default => default,
        Color::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
        Color::Idx(idx @ 0..=15) => {
            let index = if bold && idx < 8 { idx + 8 } else { idx };
            let packed = PALETTE[usize::from(index)];
            Color32::from_rgb((packed >> 16) as u8, (packed >> 8) as u8, packed as u8)
        }
        Color::Idx(idx @ 16..=231) => {
            const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let index = usize::from(idx - 16);
            Color32::from_rgb(
                LEVELS[index / 36],
                LEVELS[(index / 6) % 6],
                LEVELS[index % 6],
            )
        }
        Color::Idx(idx) => Color32::from_gray(8 + (idx - 232) * 10),
    }
}

#[cfg(test)]
mod tests {
    use super::Serial;

    #[test]
    fn renders_dec_graphics_and_keeps_ansi_controls() {
        let mut serial = Serial::default();
        serial.process(b"\x1b(");
        serial.process(b"0lq\x1b[31mk\x1b(B text\r\n\x1b)0\x0ex\x0f x");

        let screen = serial.parser.screen();
        assert_eq!(screen.contents(), "┌─┐ text\n│ x");
        assert_eq!(screen.cell(0, 2).unwrap().fgcolor(), vt100::Color::Idx(1));
    }
}
