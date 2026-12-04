//! Native Windows terminal: ConPTY (or the shared in-process SSH transport)
//! feeding a real VT parser, drawn and driven through GTK.
//!
//! The widget owns a VT screen (colors, cursor, alternate screen, scrollback,
//! mouse modes), handles keyboard/IME input, mouse drag selection and the
//! clipboard, and keeps every byte bound to the session that spawned it.
//! There is no log-viewer fallback and no second connection: a spawn either
//! uses its ConPTY child or the `SshSession` that was handed to it.

use crate::{
    model::Appearance,
    transport::{Spawn, SshSession, TerminalEvent, TerminalInput},
};
use anyhow::{Result, anyhow, bail};
use gtk::{gdk, glib, pango, prelude::*};
use std::{
    cell::{Cell, RefCell},
    io::{Read, Write},
    num::NonZeroU16,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        mpsc::{Receiver, SyncSender, TryRecvError, sync_channel},
    },
    thread,
    time::Duration,
};

const OUTPUT_QUEUE: usize = 256;
const INPUT_QUEUE: usize = 512;
const READ_CHUNK: usize = 16 * 1024;
const POLL_MS: u64 = 10;
const BLINK_MS: u64 = 500;
const MAX_EVENTS_PER_POLL: usize = 128;

const KEY_BACKSPACE: u32 = 0xff08;
const KEY_TAB: u32 = 0xff09;
const KEY_RETURN: u32 = 0xff0d;
const KEY_ESCAPE: u32 = 0xff1b;
const KEY_HOME: u32 = 0xff50;
const KEY_LEFT: u32 = 0xff51;
const KEY_UP: u32 = 0xff52;
const KEY_RIGHT: u32 = 0xff53;
const KEY_DOWN: u32 = 0xff54;
const KEY_PAGE_UP: u32 = 0xff55;
const KEY_PAGE_DOWN: u32 = 0xff56;
const KEY_END: u32 = 0xff57;
const KEY_INSERT: u32 = 0xff63;
const KEY_KP_ENTER: u32 = 0xff8d;
const KEY_F1: u32 = 0xffbe;
const KEY_F12: u32 = 0xffc9;
const KEY_DELETE: u32 = 0xffff;
const KEY_BACK_TAB: u32 = 0xfe20;

type SpawnCallback = Box<dyn FnOnce(std::result::Result<(), String>)>;

#[derive(Clone, Copy)]
struct Selection {
    anchor: (usize, u16),
    end: (usize, u16),
}

#[derive(Clone, Copy)]
struct SearchHit {
    row: usize,
    col: usize,
    len: usize,
}

#[derive(Default)]
struct SearchState {
    query: String,
    hits: Vec<SearchHit>,
    built: bool,
    cursor: Option<usize>,
}

enum InputMsg {
    Bytes(Vec<u8>),
    Resize { rows: u16, cols: u16 },
}

enum UiEvent {
    Output(Vec<u8>),
    Ready,
    Error(String),
    Exit(i32),
    Spawned(std::result::Result<(), String>),
    HostKey {
        host: String,
        fingerprint: String,
        answer: tokio::sync::oneshot::Sender<bool>,
    },
}

/// OSC 7 is emitted by many shells and by Windows Terminal shell integration.
/// Only the URI is kept; no host from it is ever used as a destination.
struct OscCallbacks {
    directory: Rc<RefCell<Option<String>>>,
}

impl vt100::Callbacks for OscCallbacks {
    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        if params.first().is_none_or(|id| *id != b"7") || params.len() < 2 {
            return;
        }
        let mut uri = Vec::new();
        for (i, part) in params[1..].iter().enumerate() {
            if i > 0 {
                uri.push(b';');
            }
            uri.extend_from_slice(part);
        }
        let Ok(uri) = String::from_utf8(uri) else {
            return;
        };
        if valid_osc7(&uri) {
            *self.directory.borrow_mut() = Some(uri);
        }
    }
}

struct Theme {
    palette: [gdk::RGBA; 16],
    fg: gdk::RGBA,
    bg: gdk::RGBA,
    cursor: gdk::RGBA,
    font: pango::FontDescription,
    scrollback: usize,
    cursor_blink: bool,
    cursor_shape: String,
    wallpaper_visible: bool,
    rules: Vec<(String, gdk::RGBA)>,
}

impl Theme {
    fn new(appearance: &Appearance, wallpaper_visible: bool) -> Self {
        let palette = if appearance.light {
            [
                "#3a3a3c", "#d70015", "#248a3d", "#b25000", "#0071e3", "#8944ab", "#0b7285",
                "#636366", "#8e8e93", "#ff3b30", "#34c759", "#ff9f0a", "#409cff", "#bf5af2",
                "#64d2ff", "#1d1d1f",
            ]
        } else {
            [
                "#3a3a3c", "#ff6961", "#32d74b", "#ffd60a", "#0a84ff", "#bf5af2", "#64d2ff",
                "#d1d1d6", "#8e8e93", "#ff453a", "#30d158", "#ff9f0a", "#64d2ff", "#da8fff",
                "#70d7ff", "#f5f5f7",
            ]
        }
        .map(rgba);
        let mut font = pango::FontDescription::new();
        font.set_family(appearance.font.trim());
        font.set_size(i32::from(appearance.font_size.clamp(8, 42)) * pango::SCALE);
        let rules = appearance
            .highlight_rules
            .iter()
            .filter(|rule| !rule.keyword.trim().is_empty())
            .map(|rule| {
                (
                    rule.keyword.to_lowercase(),
                    rgba(if rule.color.is_empty() {
                        "#ffb340"
                    } else {
                        &rule.color
                    }),
                )
            })
            .collect();
        Self {
            palette,
            fg: rgba(if appearance.light {
                "#1d1d1f"
            } else {
                "#f6f7f9"
            }),
            bg: rgba(if appearance.light {
                "#f5f5f7"
            } else {
                "#0e1014"
            }),
            cursor: rgba(if appearance.light {
                "#0071e3"
            } else {
                "#5aabff"
            }),
            font,
            scrollback: appearance.scrollback.clamp(100, 200_000) as usize,
            cursor_blink: appearance.cursor_blink,
            cursor_shape: appearance.cursor_shape.clone(),
            wallpaper_visible,
            rules,
        }
    }

    fn index(&self, index: u8) -> gdk::RGBA {
        match index {
            0..=15 => self.palette[index as usize].clone(),
            16..=231 => {
                let n = index - 16;
                let r = u16::from(n / 36) * 255 / 5;
                let g = u16::from((n % 36) / 6) * 255 / 5;
                let b = u16::from(n % 6) * 255 / 5;
                gdk::RGBA::new(
                    f64::from(r) / 255.0,
                    f64::from(g) / 255.0,
                    f64::from(b) / 255.0,
                    1.0,
                )
            }
            _ => {
                let v = 8 + 10 * (index - 232);
                let v = f64::from(v) / 255.0;
                gdk::RGBA::new(v, v, v, 1.0)
            }
        }
    }

    fn color(&self, color: vt100::Color, default: &gdk::RGBA) -> gdk::RGBA {
        match color {
            vt100::Color::Default => default.clone(),
            vt100::Color::Idx(index) => self.index(index),
            vt100::Color::Rgb(r, g, b) => gdk::RGBA::new(
                f64::from(r) / 255.0,
                f64::from(g) / 255.0,
                f64::from(b) / 255.0,
                1.0,
            ),
        }
    }

    fn cell_colors(&self, cell: &vt100::Cell) -> (gdk::RGBA, gdk::RGBA) {
        let mut fg = self.color(cell.fgcolor(), &self.fg);
        if cell.bold()
            && let vt100::Color::Idx(index) = cell.fgcolor()
            && index < 8
        {
            fg = self.palette[usize::from(index) + 8].clone();
        }
        let mut bg = self.color(cell.bgcolor(), &self.bg);
        if cell.inverse() {
            std::mem::swap(&mut fg, &mut bg);
        }
        (fg, bg)
    }
}

struct Inner {
    area: gtk::DrawingArea,
    adjustment: gtk::Adjustment,
    im: gtk::IMMulticontext,
    parser: RefCell<vt100::Parser<OscCallbacks>>,
    osc7: Rc<RefCell<Option<String>>>,
    theme: RefCell<Theme>,
    scrollback_cap: Cell<usize>,
    size: Cell<(u16, u16)>,
    events_tx: SyncSender<UiEvent>,
    events_rx: RefCell<Receiver<UiEvent>>,
    input_tx: RefCell<Option<SyncSender<InputMsg>>>,
    killer: RefCell<Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>>,
    pid: Cell<Option<u32>>,
    spawn_cb: RefCell<Option<SpawnCallback>>,
    exit_cb: RefCell<Option<Box<dyn Fn(i32)>>>,
    exit_status: Cell<Option<i32>>,
    input_enabled: Cell<bool>,
    spawned: Cell<bool>,
    updating_adjustment: Cell<bool>,
    selection: RefCell<Option<Selection>>,
    dragging: Cell<bool>,
    mouse_button: Cell<Option<u8>>,
    cursor_on: Cell<bool>,
    search: RefCell<SearchState>,
    lines: RefCell<Option<Rc<Vec<String>>>>,
}

impl Inner {
    fn padding(&self) -> gtk::Border {
        self.area.style_context().padding(gtk::StateFlags::NORMAL)
    }

    fn cell_metrics(&self, font: &pango::FontDescription) -> (f64, f64) {
        let context = self.area.create_pango_context();
        let metrics = context.metrics(Some(font), None);
        let width = f64::from(metrics.approximate_char_width()) / f64::from(pango::SCALE);
        let height = f64::from(metrics.ascent() + metrics.descent()) / f64::from(pango::SCALE);
        (width.max(1.0), height.max(1.0))
    }

    fn allocate(&self) {
        let padding = self.padding();
        let theme = self.theme.borrow();
        let (cw, ch) = self.cell_metrics(&theme.font);
        drop(theme);
        let width = f64::from(self.area.allocated_width())
            - f64::from(padding.left)
            - f64::from(padding.right);
        let height = f64::from(self.area.allocated_height())
            - f64::from(padding.top)
            - f64::from(padding.bottom);
        let cols = (width.max(cw) / cw).floor().clamp(1.0, f64::from(u16::MAX)) as u16;
        let rows = (height.max(ch) / ch)
            .floor()
            .clamp(1.0, f64::from(u16::MAX)) as u16;
        if self.size.get() == (rows, cols) {
            return;
        }
        self.size.set((rows, cols));
        {
            let mut parser = self.parser.borrow_mut();
            parser.screen_mut().set_size(nz(rows), nz(cols));
        }
        {
            let mut search = self.search.borrow_mut();
            search.built = false;
            search.hits.clear();
            search.cursor = None;
        }
        *self.lines.borrow_mut() = None;
        self.resize_peer(rows, cols);
        self.update_adjustment();
        self.area.queue_draw();
    }

    fn resize_peer(&self, rows: u16, cols: u16) {
        if let Some(input) = self.input_tx.borrow().as_ref() {
            let _ = input.send(InputMsg::Resize { rows, cols });
        }
    }

    fn update_adjustment(&self) {
        if self.updating_adjustment.get() {
            return;
        }
        self.updating_adjustment.set(true);
        let (rows, scrolled, len) = {
            let parser = self.parser.borrow();
            let screen = parser.screen();
            (dims(screen).0, screen.scrollback(), screen.scrollback_len())
        };
        let value = len.saturating_sub(scrolled) as f64;
        self.adjustment.set_upper((len + usize::from(rows)) as f64);
        self.adjustment.set_page_size(f64::from(rows));
        self.adjustment.set_step_increment(1.0);
        self.adjustment
            .set_page_increment(f64::from(rows.saturating_sub(1).max(1)));
        self.adjustment.set_value(value);
        self.updating_adjustment.set(false);
    }

    fn scroll_changed(&self) {
        if self.updating_adjustment.get() {
            return;
        }
        let len = {
            let parser = self.parser.borrow();
            parser.screen().scrollback_len()
        };
        let value = self.adjustment.value().max(0.0);
        let offset = (len as f64 - value).round().max(0.0) as usize;
        let offset = offset.min(len);
        {
            let mut parser = self.parser.borrow_mut();
            parser.screen_mut().set_scrollback(offset);
        }
        self.area.queue_draw();
    }

    fn snap_bottom(&self) {
        let was_scrolled = {
            let mut parser = self.parser.borrow_mut();
            let scrolled = parser.screen().scrollback() != 0;
            if scrolled {
                parser.screen_mut().set_scrollback(0);
            }
            scrolled
        };
        if was_scrolled {
            self.update_adjustment();
            self.area.queue_draw();
        }
    }

    fn feed(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut parser = self.parser.borrow_mut();
        let (old_len, offset) = {
            let screen = parser.screen();
            (screen.scrollback_len(), screen.scrollback())
        };
        parser.process(bytes);
        let new_len = parser.screen().scrollback_len();
        if offset > 0 && new_len > old_len {
            parser
                .screen_mut()
                .set_scrollback(offset + new_len - old_len);
        }
        drop(parser);
        *self.lines.borrow_mut() = None;
        if !self.search.borrow().query.is_empty() {
            let mut search = self.search.borrow_mut();
            search.built = false;
            search.hits.clear();
            search.cursor = None;
        }
    }

    fn notice(&self, text: &str) {
        let visible: String = text
            .chars()
            .filter(|&character| !character.is_control() || character == '\n' || character == '\r')
            .collect();
        self.feed(visible.as_bytes());
        self.update_adjustment();
        self.area.queue_draw();
    }

    fn poll_events(&self) {
        let mut batch = Vec::new();
        {
            let receiver = self.events_rx.borrow();
            while batch.len() < MAX_EVENTS_PER_POLL {
                match receiver.try_recv() {
                    Ok(event) => batch.push(event),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => break,
                }
            }
        }
        if batch.is_empty() {
            return;
        }
        for event in batch {
            self.handle_event(event);
        }
        self.update_adjustment();
        self.area.queue_draw();
    }

    fn handle_event(&self, event: UiEvent) {
        match event {
            UiEvent::Output(bytes) => self.feed(&bytes),
            UiEvent::Ready => self.resolve_spawn(Ok(())),
            UiEvent::Spawned(result) => {
                if let Err(message) = &result {
                    self.resolve_spawn(Err(message.clone()));
                } else if self.spawn_cb.borrow().is_some() {
                    self.resolve_spawn(Ok(()));
                }
            }
            UiEvent::Error(message) => {
                if self.spawn_cb.borrow().is_some() {
                    self.resolve_spawn(Err(message));
                } else {
                    self.notice(&format!("\r\n{message}\r\n"));
                }
            }
            UiEvent::Exit(status) => {
                if self.spawn_cb.borrow().is_some() {
                    self.resolve_spawn(Err(format!("会话已退出（{status}）")));
                }
                if self.exit_status.get().is_none() {
                    self.exit_status.set(Some(status));
                    self.input_tx.borrow_mut().take();
                    let callback = self.exit_cb.borrow_mut().take();
                    if let Some(callback) = callback {
                        callback(status);
                    }
                }
            }
            UiEvent::HostKey {
                host,
                fingerprint,
                answer,
            } => self.confirm_host_key(&host, &fingerprint, answer),
        }
    }

    fn resolve_spawn(&self, result: std::result::Result<(), String>) {
        let callback = self.spawn_cb.borrow_mut().take();
        if let Some(callback) = callback {
            callback(result);
        }
    }

    fn confirm_host_key(
        &self,
        host: &str,
        fingerprint: &str,
        answer: tokio::sync::oneshot::Sender<bool>,
    ) {
        let parent: Option<gtk::Window> = self
            .area
            .toplevel()
            .and_then(|widget| widget.downcast::<gtk::Window>().ok());
        let dialog = gtk::MessageDialog::new(
            parent.as_ref(),
            gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
            gtk::MessageType::Question,
            gtk::ButtonsType::None,
            "确认 SSH 主机密钥",
        );
        dialog.style_context().add_class("misaki");
        dialog.set_secondary_text(Some(&format!(
            "主机：{host}\n指纹：{fingerprint}\n\n只有在你确认此指纹属于该主机时才继续连接。\
             拒绝会立即结束本次会话，不会回退到其他连接方式。"
        )));
        dialog.add_button("拒绝", gtk::ResponseType::No);
        dialog.add_button("信任并继续", gtk::ResponseType::Yes);
        dialog.set_default_response(gtk::ResponseType::No);
        dialog.set_modal(true);
        let response = dialog.run();
        dialog.close();
        let _ = answer.send(response == gtk::ResponseType::Yes);
    }

    fn input(&self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        if let Some(input) = self.input_tx.borrow().as_ref() {
            let _ = input.send(InputMsg::Bytes(bytes));
        }
    }

    fn key_press(&self, event: &gdk::EventKey, im: &gtk::IMMulticontext) -> glib::Propagation {
        if !self.input_enabled.get() {
            return glib::Propagation::Proceed;
        }
        if im.filter_keypress(event) {
            return glib::Propagation::Stop;
        }
        let state = event.state();
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
        let alt = state.contains(gdk::ModifierType::MOD1_MASK);
        let key = event.keyval();
        let application_cursor = self.parser.borrow().screen().application_cursor();
        if let Some(bytes) =
            encode_key(*key, key.to_unicode(), ctrl, shift, alt, application_cursor)
        {
            self.snap_bottom();
            self.input(bytes);
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    }

    fn wants_mouse(&self) -> bool {
        if !self.input_enabled.get() {
            return false;
        }
        let parser = self.parser.borrow();
        let screen = parser.screen();
        screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None
            && screen.mouse_protocol_encoding() == vt100::MouseProtocolEncoding::Sgr
    }

    fn cell_at(&self, x: f64, y: f64) -> Option<(u16, u16)> {
        let (rows, cols) = self.size.get();
        if rows == 0 || cols == 0 {
            return None;
        }
        let padding = self.padding();
        let theme = self.theme.borrow();
        let (cw, ch) = self.cell_metrics(&theme.font);
        drop(theme);
        let col = ((x - f64::from(padding.left)) / cw).floor();
        let row = ((y - f64::from(padding.top)) / ch).floor();
        if !col.is_finite() || !row.is_finite() || col < 0.0 || row < 0.0 {
            return None;
        }
        let col = (col as u16).min(cols - 1);
        let row = (row as u16).min(rows - 1);
        Some((row, col))
    }

    fn absolute_row(&self, row: u16) -> usize {
        let parser = self.parser.borrow();
        let screen = parser.screen();
        screen.scrollback_len().saturating_sub(screen.scrollback()) + usize::from(row)
    }

    fn start_selection(&self, row: u16, col: u16) {
        let absolute = self.absolute_row(row);
        let mut selection = self.selection.borrow_mut();
        *selection = Some(Selection {
            anchor: (absolute, col),
            end: (absolute, col),
        });
        self.dragging.set(true);
    }

    fn extend_selection(&self, row: u16, col: u16) {
        let absolute = self.absolute_row(row);
        let mut selection = self.selection.borrow_mut();
        if let Some(selection) = selection.as_mut() {
            selection.end = (absolute, col);
        }
    }

    fn select_word(&self, row: u16, col: u16) {
        let (cols, text) = {
            let parser = self.parser.borrow();
            let screen = parser.screen();
            let cols = dims(screen).1;
            (cols, visible_row_text(screen, row, cols))
        };
        if cols == 0 {
            return;
        }
        let chars: Vec<char> = text.chars().collect();
        let at = usize::from(col).min(chars.len().saturating_sub(1));
        let word = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
        let mut start = at;
        while start > 0 && word(chars.get(start - 1).copied().unwrap_or(' ')) {
            start -= 1;
        }
        let mut end = at;
        while end + 1 < chars.len() && word(chars.get(end + 1).copied().unwrap_or(' ')) {
            end += 1;
        }
        let absolute = self.absolute_row(row);
        *self.selection.borrow_mut() = Some(Selection {
            anchor: (absolute, start as u16),
            end: (absolute, end as u16),
        });
        self.dragging.set(false);
        self.area.queue_draw();
    }

    fn select_line(&self, row: u16) {
        let cols = self.size.get().1;
        let absolute = self.absolute_row(row);
        *self.selection.borrow_mut() = Some(Selection {
            anchor: (absolute, 0),
            end: (absolute, cols.saturating_sub(1)),
        });
        self.dragging.set(false);
        self.area.queue_draw();
    }

    fn report_mouse(
        &self,
        button: u8,
        press: bool,
        motion: bool,
        row: u16,
        col: u16,
        state: gdk::ModifierType,
    ) {
        if !self.wants_mouse() {
            return;
        }
        let mut code = u32::from(button);
        if motion {
            code += 32;
        }
        if state.contains(gdk::ModifierType::SHIFT_MASK) {
            code += 4;
        }
        if state.contains(gdk::ModifierType::MOD1_MASK) {
            code += 8;
        }
        if state.contains(gdk::ModifierType::CONTROL_MASK) {
            code += 16;
        }
        let ending = if press { 'M' } else { 'm' };
        let sequence = format!(
            "\x1b[<{};{};{}{ending}",
            code,
            u32::from(col) + 1,
            u32::from(row) + 1
        );
        self.input(sequence.into_bytes());
    }

    fn button_pressed(&self, event: &gdk::EventButton) -> glib::Propagation {
        if event.button() != 1 {
            return glib::Propagation::Proceed;
        }
        self.area.grab_focus();
        let (x, y) = event.position();
        let Some((row, col)) = self.cell_at(x, y) else {
            return glib::Propagation::Stop;
        };
        let shift = event.state().contains(gdk::ModifierType::SHIFT_MASK);
        if self.wants_mouse() && !shift {
            self.report_mouse(0, true, false, row, col, event.state());
            self.mouse_button.set(Some(0));
            return glib::Propagation::Stop;
        }
        match event.event_type() {
            gdk::EventType::DoubleButtonPress => self.select_word(row, col),
            gdk::EventType::TripleButtonPress => self.select_line(row),
            _ => {
                let extending = shift.then(|| *self.selection.borrow()).flatten();
                if let Some(selection) = extending {
                    let absolute = self.absolute_row(row);
                    *self.selection.borrow_mut() = Some(Selection {
                        anchor: selection.anchor,
                        end: (absolute, col),
                    });
                    self.dragging.set(false);
                    self.area.queue_draw();
                } else {
                    *self.selection.borrow_mut() = None;
                    self.start_selection(row, col);
                }
            }
        }
        glib::Propagation::Stop
    }

    fn button_released(&self, event: &gdk::EventButton) -> glib::Propagation {
        if event.button() != 1 {
            return glib::Propagation::Proceed;
        }
        if let Some(button) = self.mouse_button.take() {
            if let Some((row, col)) = self.cell_at(event.position().0, event.position().1) {
                self.report_mouse(button, false, false, row, col, event.state());
            }
            return glib::Propagation::Stop;
        }
        if self.dragging.get() {
            self.dragging.set(false);
            let selection = *self.selection.borrow();
            if let Some(selection) = selection
                && selection.anchor == selection.end
            {
                *self.selection.borrow_mut() = None;
                self.area.queue_draw();
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    }

    fn mouse_moved(&self, event: &gdk::EventMotion) -> glib::Propagation {
        if let Some(button) = self.mouse_button.get() {
            if let Some((row, col)) = self.cell_at(event.position().0, event.position().1) {
                let mode = {
                    let parser = self.parser.borrow();
                    parser.screen().mouse_protocol_mode()
                };
                if mode != vt100::MouseProtocolMode::Press {
                    self.report_mouse(button, true, true, row, col, event.state());
                }
            }
            return glib::Propagation::Stop;
        }
        if self.dragging.get() {
            if let Some((row, col)) = self.cell_at(event.position().0, event.position().1) {
                self.extend_selection(row, col);
                self.area.queue_draw();
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    }

    fn scroll(&self, event: &gdk::EventScroll) -> glib::Propagation {
        let (row, col) = self
            .cell_at(event.position().0, event.position().1)
            .unwrap_or((0, 0));
        let shift = event.state().contains(gdk::ModifierType::SHIFT_MASK);
        if self.wants_mouse() && !shift {
            let (button, press) = match event.direction() {
                gdk::ScrollDirection::Up => (64, true),
                gdk::ScrollDirection::Down => (65, true),
                _ => (0, false),
            };
            if press {
                self.report_mouse(button, true, false, row, col, event.state());
            }
            return glib::Propagation::Stop;
        }
        let delta = event.delta().1;
        let step = match event.direction() {
            gdk::ScrollDirection::Up => -3.0,
            gdk::ScrollDirection::Down => 3.0,
            gdk::ScrollDirection::Smooth if delta.abs() > f64::EPSILON => delta * 3.0,
            _ => 0.0,
        };
        if step.abs() > f64::EPSILON {
            self.adjustment.set_value(self.adjustment.value() + step);
        }
        glib::Propagation::Stop
    }

    fn draw(&self, cr: &gtk::cairo::Context) -> glib::Propagation {
        let theme = self.theme.borrow();
        let parser = self.parser.borrow();
        let screen = parser.screen();
        let (rows, cols) = dims(screen);
        let padding = self.padding();
        let (cw, ch) = self.cell_metrics(&theme.font);
        let width = f64::from(self.area.allocated_width());
        let height = f64::from(self.area.allocated_height());
        if !theme.wallpaper_visible {
            cr.set_source_rgba(theme.bg.red(), theme.bg.green(), theme.bg.blue(), 1.0);
            cr.rectangle(0.0, 0.0, width, height);
            let _ = cr.fill();
        }
        let _ = cr.save();
        cr.rectangle(
            f64::from(padding.left),
            f64::from(padding.top),
            f64::from(cols) * cw,
            f64::from(rows) * ch,
        );
        cr.clip();

        let top = screen.scrollback_len().saturating_sub(screen.scrollback());
        let selection = *self.selection.borrow();
        let ordered = selection.and_then(ordered_selection);
        let search = self.search.borrow();

        let layout = self.area.create_pango_layout(None);
        layout.set_font_description(Some(&theme.font));

        for row in 0..rows {
            let absolute = top + usize::from(row);
            let row_text = visible_row_text(screen, row, cols);
            let lower = row_text.to_lowercase();
            let mut spans: Vec<(usize, usize)> = Vec::new();
            for (keyword, _) in &theme.rules {
                collect_spans(&lower, keyword, &mut spans);
            }
            if search.built {
                for hit in &search.hits {
                    if hit.row == absolute {
                        spans.push((hit.col, hit.len));
                    }
                }
            }
            for col in 0..cols {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                let (fg, bg) = theme.cell_colors(cell);
                let selected = ordered.is_some_and(|(start, end)| {
                    let absolute = top + usize::from(row);
                    absolute >= start.0
                        && absolute <= end.0
                        && (absolute > start.0 || col >= start.1)
                        && (absolute < end.0 || col <= end.1)
                });
                if selected || cell.bgcolor() != vt100::Color::Default || cell.inverse() {
                    let color = if selected {
                        gdk::RGBA::new(0.29, 0.56, 1.0, 0.28)
                    } else {
                        bg
                    };
                    cr.set_source_rgba(color.red(), color.green(), color.blue(), color.alpha());
                    cr.rectangle(
                        f64::from(padding.left) + f64::from(col) * cw,
                        f64::from(padding.top) + f64::from(row) * ch,
                        cw,
                        ch,
                    );
                    let _ = cr.fill();
                }
                let _ = fg;
            }
            for (column, span) in spans {
                let x = f64::from(padding.left) + column as f64 * cw;
                let y = f64::from(padding.top) + f64::from(row) * ch;
                let width = span as f64 * cw;
                highlight(cr, x, y, width, ch, &gdk::RGBA::new(1.0, 0.72, 0.25, 0.24));
            }
            for col in 0..cols {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() || !cell.has_contents() {
                    continue;
                }
                let (fg, _) = theme.cell_colors(cell);
                let alpha = if cell.dim() { 0.62 } else { fg.alpha() };
                cr.set_source_rgba(fg.red(), fg.green(), fg.blue(), alpha);
                layout.set_text(cell.contents());
                let (_, text_height) = layout.pixel_size();
                let y = f64::from(padding.top)
                    + f64::from(row) * ch
                    + ((ch - f64::from(text_height)) / 2.0).max(0.0);
                cr.move_to(f64::from(padding.left) + f64::from(col) * cw, y);
                pangocairo::functions::show_layout(cr, &layout);
                if cell.underline() {
                    let x = f64::from(padding.left) + f64::from(col) * cw;
                    let underline =
                        f64::from(padding.top) + f64::from(row + 1) * ch - (ch * 0.12).max(1.0);
                    cr.set_source_rgba(fg.red(), fg.green(), fg.blue(), alpha);
                    cr.rectangle(x, underline, cw, (ch * 0.08).max(1.0));
                    let _ = cr.fill();
                }
            }
        }

        let (cursor_row, cursor_col) = screen.cursor_position();
        let live = screen.scrollback() == 0 && !screen.hide_cursor();
        if live && (!theme.cursor_blink || self.cursor_on.get()) {
            let x = f64::from(padding.left) + f64::from(cursor_col) * cw;
            let y = f64::from(padding.top) + f64::from(cursor_row) * ch;
            cr.set_source_rgba(
                theme.cursor.red(),
                theme.cursor.green(),
                theme.cursor.blue(),
                0.82,
            );
            match theme.cursor_shape.as_str() {
                "bar" => {
                    cr.rectangle(x, y, (cw * 0.12).max(1.0), ch);
                    let _ = cr.fill();
                }
                "underline" => {
                    cr.rectangle(x, y + ch - (ch * 0.12).max(1.0), cw, (ch * 0.12).max(1.0));
                    let _ = cr.fill();
                }
                _ => {
                    cr.rectangle(x, y, cw, ch);
                    let _ = cr.fill();
                }
            }
        }

        let (preedit, _, _) = self.im.preedit_string();
        if live && !preedit.is_empty() {
            let x = f64::from(padding.left) + f64::from(cursor_col) * cw;
            let y = f64::from(padding.top) + f64::from(cursor_row) * ch;
            cr.set_source_rgba(0.29, 0.56, 1.0, 0.30);
            cr.rectangle(x, y, cw * 4.0, ch);
            let _ = cr.fill();
            cr.set_source_rgba(theme.fg.red(), theme.fg.green(), theme.fg.blue(), 1.0);
            layout.set_text(&preedit);
            cr.move_to(x, y);
            pangocairo::functions::show_layout(cr, &layout);
        }

        let _ = cr.restore();
        glib::Propagation::Proceed
    }

    fn buffer_lines(&self) -> Rc<Vec<String>> {
        if let Some(lines) = self.lines.borrow().clone() {
            return lines;
        }
        let mut parser = self.parser.borrow_mut();
        let (rows, cols, len, original) = {
            let screen = parser.screen();
            let (rows, cols) = dims(screen);
            (rows, cols, screen.scrollback_len(), screen.scrollback())
        };
        let total = len + usize::from(rows);
        let mut lines = vec![String::new(); total];
        let mut filled = vec![false; total];
        if rows > 0 && cols > 0 {
            let mut offset = 0usize;
            loop {
                parser.screen_mut().set_scrollback(offset);
                let top = len.saturating_sub(offset);
                {
                    let screen = parser.screen();
                    for (row, text) in screen.rows(0, cols).enumerate() {
                        let absolute = top + row;
                        if absolute >= total {
                            continue;
                        }
                        if !filled[absolute] {
                            filled[absolute] = true;
                            lines[absolute] = text;
                        }
                    }
                }
                if offset >= len {
                    break;
                }
                let next = (offset + usize::from(rows)).min(len);
                if next == offset {
                    break;
                }
                offset = next;
            }
        }
        parser.screen_mut().set_scrollback(original);
        drop(parser);
        let lines = Rc::new(lines);
        *self.lines.borrow_mut() = Some(lines.clone());
        lines
    }

    fn selected_text(&self) -> Option<String> {
        let selection = (*self.selection.borrow())?;
        let (start, end) = ordered_selection(selection)?;
        let lines = self.buffer_lines();
        if lines.is_empty() {
            return None;
        }
        let last = lines.len() - 1;
        let start_row = start.0.min(last);
        let end_row = end.0.min(last);
        let mut text = String::new();
        for absolute in start_row..=end_row {
            let chars: Vec<char> = lines[absolute].chars().collect();
            let from = if absolute == start_row {
                usize::from(start.1).min(chars.len())
            } else {
                0
            };
            let to = if absolute == end_row {
                (usize::from(end.1) + 1).min(chars.len())
            } else {
                chars.len()
            };
            if from < to {
                text.extend(&chars[from..to]);
            }
            if absolute < end_row {
                text.push('\n');
            }
        }
        (!text.is_empty()).then_some(text)
    }

    fn scan_hits(&self, query: &str) -> Vec<SearchHit> {
        let Some(needle) = lower_query(query) else {
            return Vec::new();
        };
        let mut hits = Vec::new();
        for (row, line) in self.buffer_lines().iter().enumerate() {
            let lower = line.to_lowercase();
            let mut start = 0usize;
            while let Some(found) = lower[start..].find(&needle) {
                let byte = start + found;
                let col = lower[..byte].chars().count();
                hits.push(SearchHit {
                    row,
                    col,
                    len: needle.chars().count(),
                });
                start = byte + needle.len().max(1);
                if start >= lower.len() {
                    break;
                }
            }
        }
        hits.sort_by_key(|hit| (hit.row, hit.col));
        hits
    }

    fn ensure_search_hits(&self) {
        if self.search.borrow().built {
            return;
        }
        let query = self.search.borrow().query.clone();
        let hits = self.scan_hits(&query);
        let mut search = self.search.borrow_mut();
        search.hits = hits;
        search.built = true;
        search.cursor = None;
    }

    fn scroll_to_abs(&self, absolute: usize) {
        let (rows, len, original) = {
            let parser = self.parser.borrow();
            let screen = parser.screen();
            (dims(screen).0, screen.scrollback_len(), screen.scrollback())
        };
        let absolute = absolute.min(len + usize::from(rows).saturating_sub(1));
        let offset = if absolute < len { len - absolute } else { 0 };
        if offset != original {
            let mut parser = self.parser.borrow_mut();
            parser.screen_mut().set_scrollback(offset);
        }
        self.update_adjustment();
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(mut killer) = self.killer.borrow_mut().take() {
            let _ = killer.kill();
        }
        self.input_tx.borrow_mut().take();
    }
}

pub struct Terminal {
    widget: gtk::Box,
    inner: Rc<Inner>,
}

impl Terminal {
    pub fn new(appearance: &Appearance, wallpaper_visible: bool) -> Self {
        let theme = Theme::new(appearance, wallpaper_visible);
        let osc7 = Rc::new(RefCell::new(None));
        let (events_tx, events_rx) = sync_channel(OUTPUT_QUEUE);

        let area = gtk::DrawingArea::new();
        area.set_hexpand(true);
        area.set_vexpand(true);
        area.set_can_focus(true);
        area.add_events(
            gdk::EventMask::BUTTON_PRESS_MASK
                | gdk::EventMask::BUTTON_RELEASE_MASK
                | gdk::EventMask::POINTER_MOTION_MASK
                | gdk::EventMask::SCROLL_MASK
                | gdk::EventMask::SMOOTH_SCROLL_MASK
                | gdk::EventMask::KEY_PRESS_MASK
                | gdk::EventMask::KEY_RELEASE_MASK
                | gdk::EventMask::FOCUS_CHANGE_MASK
                | gdk::EventMask::ENTER_NOTIFY_MASK
                | gdk::EventMask::LEAVE_NOTIFY_MASK,
        );
        area.style_context().add_class("terminal");

        let adjustment = gtk::Adjustment::new(0.0, 0.0, 24.0, 1.0, 12.0, 24.0);
        let scrollbar = gtk::Scrollbar::new(gtk::Orientation::Vertical, Some(&adjustment));
        scrollbar.set_focus_on_click(false);

        let widget = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        widget.style_context().add_class("terminal-surface");
        widget.pack_start(&area, true, true, 0);
        widget.pack_start(&scrollbar, false, false, 0);

        let im = gtk::IMMulticontext::new();
        let parser = vt100::Parser::new_with_callbacks(
            nz(24),
            nz(80),
            theme.scrollback,
            OscCallbacks {
                directory: osc7.clone(),
            },
        );
        let scrollback_cap = theme.scrollback;
        let inner = Rc::new(Inner {
            area: area.clone(),
            adjustment: adjustment.clone(),
            im: im.clone(),
            parser: RefCell::new(parser),
            osc7,
            theme: RefCell::new(theme),
            scrollback_cap: Cell::new(scrollback_cap),
            size: Cell::new((24, 80)),
            events_tx,
            events_rx: RefCell::new(events_rx),
            input_tx: RefCell::new(None),
            killer: RefCell::new(None),
            pid: Cell::new(None),
            spawn_cb: RefCell::new(None),
            exit_cb: RefCell::new(None),
            exit_status: Cell::new(None),
            input_enabled: Cell::new(true),
            spawned: Cell::new(false),
            updating_adjustment: Cell::new(false),
            selection: RefCell::new(None),
            dragging: Cell::new(false),
            mouse_button: Cell::new(None),
            cursor_on: Cell::new(true),
            search: RefCell::new(SearchState::default()),
            lines: RefCell::new(None),
        });

        {
            let weak = Rc::downgrade(&inner);
            area.connect_draw(move |_, cr| match weak.upgrade() {
                Some(inner) => inner.draw(cr),
                None => glib::Propagation::Proceed,
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            area.connect_size_allocate(move |_, _| {
                if let Some(inner) = weak.upgrade() {
                    inner.allocate();
                }
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            let im = im.clone();
            area.connect_key_press_event(move |_, event| match weak.upgrade() {
                Some(inner) => inner.key_press(event, &im),
                None => glib::Propagation::Proceed,
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            area.connect_button_press_event(move |_, event| match weak.upgrade() {
                Some(inner) => inner.button_pressed(event),
                None => glib::Propagation::Proceed,
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            area.connect_button_release_event(move |_, event| match weak.upgrade() {
                Some(inner) => inner.button_released(event),
                None => glib::Propagation::Proceed,
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            area.connect_motion_notify_event(move |_, event| match weak.upgrade() {
                Some(inner) => inner.mouse_moved(event),
                None => glib::Propagation::Proceed,
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            area.connect_scroll_event(move |_, event| match weak.upgrade() {
                Some(inner) => inner.scroll(event),
                None => glib::Propagation::Proceed,
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            let im = im.clone();
            area.connect_realize(move |area| {
                im.set_client_window(area.window().as_ref());
                if let Some(inner) = weak.upgrade() {
                    inner.allocate();
                }
            });
        }
        {
            let im = im.clone();
            area.connect_focus_in_event(move |_, _| {
                im.focus_in();
                glib::Propagation::Proceed
            });
        }
        {
            let im = im.clone();
            area.connect_focus_out_event(move |_, _| {
                im.focus_out();
                glib::Propagation::Proceed
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            im.connect_commit(move |_, text| {
                if let Some(inner) = weak.upgrade()
                    && inner.input_enabled.get()
                {
                    inner.input(text.as_bytes().to_vec());
                }
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            im.connect_preedit_changed(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.cursor_on.set(true);
                    inner.area.queue_draw();
                }
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            adjustment.connect_value_changed(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.scroll_changed();
                }
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            glib::timeout_add_local(Duration::from_millis(POLL_MS), move || {
                let Some(inner) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                inner.poll_events();
                glib::ControlFlow::Continue
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            glib::timeout_add_local(Duration::from_millis(BLINK_MS), move || {
                let Some(inner) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                inner.cursor_on.set(!inner.cursor_on.get());
                if inner.area.has_focus() {
                    inner.area.queue_draw();
                }
                glib::ControlFlow::Continue
            });
        }

        inner.update_adjustment();
        Self { widget, inner }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.widget
    }

    pub fn focus(&self) {
        self.inner.area.grab_focus();
    }

    pub fn apply(&self, appearance: &Appearance, wallpaper_visible: bool) {
        let theme = Theme::new(appearance, wallpaper_visible);
        let scrollback = theme.scrollback;
        *self.inner.theme.borrow_mut() = theme;
        if scrollback != self.inner.scrollback_cap.get() {
            self.inner.scrollback_cap.set(scrollback);
            let (rows, cols) = self.inner.size.get();
            let osc7 = self.inner.osc7.clone();
            *self.inner.parser.borrow_mut() = vt100::Parser::new_with_callbacks(
                nz(rows),
                nz(cols),
                scrollback,
                OscCallbacks { directory: osc7 },
            );
            let mut search = self.inner.search.borrow_mut();
            search.built = false;
            search.hits.clear();
            search.cursor = None;
            *self.inner.selection.borrow_mut() = None;
            *self.inner.lines.borrow_mut() = None;
        }
        self.inner.allocate();
        self.inner.update_adjustment();
        self.inner.area.queue_draw();
    }

    pub fn spawn(
        &self,
        spawn: Spawn,
        cb: impl FnOnce(std::result::Result<(), String>) + 'static,
    ) -> Result<()> {
        if self.inner.spawned.replace(true) {
            bail!("终端已启动");
        }
        *self.inner.spawn_cb.borrow_mut() = Some(Box::new(cb));
        let ssh = spawn.ssh.clone();
        let result = match ssh {
            Some(ssh) => self.spawn_ssh(ssh),
            None => self.spawn_local(spawn),
        };
        if let Err(error) = &result {
            self.inner.spawn_cb.borrow_mut().take();
            self.inner.spawned.set(false);
            self.inner.input_tx.borrow_mut().take();
            if let Some(mut killer) = self.inner.killer.borrow_mut().take() {
                let _ = killer.kill();
            }
            return Err(anyhow!("{error:#}"));
        }
        Ok(())
    }

    fn spawn_local(&self, spawn: Spawn) -> Result<()> {
        let (rows, cols) = self.inner.size.get();
        let (cw, ch) = {
            let theme = self.inner.theme.borrow();
            self.inner.cell_metrics(&theme.font)
        };
        let pty_system = portable_pty::native_pty_system();
        let pair = pty_system
            .openpty(portable_pty::PtySize {
                rows,
                cols,
                pixel_width: cw.round().clamp(1.0, f64::from(u16::MAX)) as u16,
                pixel_height: ch.round().clamp(1.0, f64::from(u16::MAX)) as u16,
            })
            .map_err(|error| anyhow!("无法创建 ConPTY：{error:#}"))?;
        let mut command = if spawn.argv.is_empty() {
            portable_pty::CommandBuilder::new_default_prog()
        } else {
            portable_pty::CommandBuilder::from_argv(spawn.argv.clone())
        };
        if !spawn.cwd.as_os_str().is_empty() {
            command.cwd(spawn.cwd.clone());
        }
        for (key, value) in &spawn.env {
            command.env(key, value);
        }
        let child = pair
            .slave
            .spawn_command(command)
            .map_err(|error| anyhow!("无法启动终端进程：{error:#}"))?;
        let killer = child.clone_killer();
        *self.inner.killer.borrow_mut() = Some(killer);
        let pid = child.process_id();
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|error| anyhow!("无法读取终端输出：{error:#}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|error| anyhow!("无法写入终端：{error:#}"))?;
        let master = pair.master;
        let events = self.inner.events_tx.clone();
        let reader_events = events.clone();
        thread::Builder::new()
            .name("miter-conpty-read".into())
            .spawn(move || {
                let mut buffer = [0u8; READ_CHUNK];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => {
                            if reader_events
                                .send(UiEvent::Output(buffer[..count].to_vec()))
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })
            .map_err(|error| anyhow!("无法启动终端读取线程：{error}"))?;
        thread::Builder::new()
            .name("miter-conpty-wait".into())
            .spawn(move || {
                let mut child = child;
                let status = child
                    .wait()
                    .map(|status| status.exit_code() as i32)
                    .unwrap_or(1);
                let _ = events.send(UiEvent::Exit(status));
            })
            .map_err(|error| anyhow!("无法启动终端等待线程：{error}"))?;
        let (input_tx, input_rx) = sync_channel(INPUT_QUEUE);
        thread::Builder::new()
            .name("miter-conpty-write".into())
            .spawn(move || local_writer(master, writer, input_rx))
            .map_err(|error| anyhow!("无法启动终端写入线程：{error}"))?;
        self.inner.pid.set(pid);
        *self.inner.input_tx.borrow_mut() = Some(input_tx);
        self.inner.size.set((rows, cols));
        let _ = self.inner.events_tx.send(UiEvent::Spawned(Ok(())));
        Ok(())
    }

    fn spawn_ssh(&self, ssh: Arc<SshSession>) -> Result<()> {
        let (rows, cols) = self.inner.size.get();
        let (terminal_tx, terminal_rx) = tokio::sync::mpsc::channel::<TerminalInput>(INPUT_QUEUE);
        let (input_tx, input_rx) = sync_channel(INPUT_QUEUE);
        thread::Builder::new()
            .name("miter-ssh-input".into())
            .spawn(move || {
                while let Ok(message) = input_rx.recv() {
                    let input = match message {
                        InputMsg::Bytes(bytes) => TerminalInput::Bytes(bytes),
                        InputMsg::Resize { rows, cols } => TerminalInput::Resize { rows, cols },
                    };
                    if terminal_tx.blocking_send(input).is_err() {
                        return;
                    }
                }
            })
            .map_err(|error| anyhow!("无法启动 SSH 输入线程：{error}"))?;
        *self.inner.input_tx.borrow_mut() = Some(input_tx);
        let events = self.inner.events_tx.clone();
        let callback_events = events.clone();
        thread::Builder::new()
            .name("miter-ssh-terminal".into())
            .spawn(move || {
                let result = ssh.start_terminal(rows, cols, terminal_rx, move |event| {
                    callback_events.send(ui_event(event)).is_ok()
                });
                let result = result.map_err(|error| format!("{error:#}"));
                let _ = events.send(UiEvent::Spawned(result));
            })
            .map_err(|error| anyhow!("无法启动 SSH 会话线程：{error}"))?;
        Ok(())
    }

    pub fn on_exit(&self, cb: impl Fn(i32) + 'static) {
        if let Some(status) = self.inner.exit_status.get() {
            cb(status);
            return;
        }
        *self.inner.exit_cb.borrow_mut() = Some(Box::new(cb));
    }

    pub fn directory_uri(&self) -> Option<String> {
        self.inner.osc7.borrow().clone()
    }

    /// Decode the terminal-reported OSC 7 working directory.  The authority is
    /// ignored, exactly as VTE does, so a hostname is never used as a target.
    pub fn remote_directory(&self) -> Option<PathBuf> {
        osc7_posix_path(&self.directory_uri()?)
    }

    pub fn local_cwd(&self) -> Option<PathBuf> {
        // An SSH terminal never reports a local process directory.  Its OSC 7
        // path is remote and is exposed only through `remote_directory`.
        let pid = self.inner.pid.get()?;
        if let Some(path) = self.directory_uri().and_then(|uri| osc7_local_path(&uri))
            && path.is_dir()
        {
            return Some(path);
        }
        let pid = sysinfo::Pid::from_u32(pid);
        let mut system = sysinfo::System::new();
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::Some(&[pid]),
            true,
            sysinfo::ProcessRefreshKind::nothing().with_cwd(sysinfo::UpdateKind::Always),
        );
        system
            .process(pid)
            .and_then(|process| process.cwd())
            .filter(|path| path.is_dir())
            .map(Path::to_path_buf)
    }

    pub fn send(&self, text: &str) {
        self.inner.input(text.as_bytes().to_vec());
    }

    pub fn notice(&self, text: &str) {
        self.inner.notice(text);
    }

    pub fn set_input(&self, enabled: bool) {
        self.inner.input_enabled.set(enabled);
        if !enabled {
            self.inner.im.reset();
        }
    }

    pub fn copy(&self) {
        let Some(text) = self.inner.selected_text() else {
            return;
        };
        let clipboard = gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD);
        clipboard.set_text(&text);
        clipboard.store();
        let primary = gtk::Clipboard::get(&gdk::SELECTION_PRIMARY);
        primary.set_text(&text);
        primary.store();
    }

    pub fn paste(&self) {
        if !self.inner.input_enabled.get() {
            return;
        }
        let clipboard = gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD);
        let Some(text) = clipboard.wait_for_text() else {
            return;
        };
        let mut clean = String::with_capacity(text.len());
        let mut previous_cr = false;
        for character in text.chars() {
            match character {
                '\r' => {
                    clean.push('\r');
                    previous_cr = true;
                }
                '\n' => {
                    if !previous_cr {
                        clean.push('\r');
                    }
                    previous_cr = false;
                }
                '\t' => clean.push('\t'),
                c if c.is_control() => {}
                c => {
                    clean.push(c);
                    previous_cr = false;
                }
            }
        }
        if clean.is_empty() {
            return;
        }
        self.inner.snap_bottom();
        let bracketed = self.inner.parser.borrow().screen().bracketed_paste();
        if bracketed {
            self.inner.input(b"\x1b[200~".to_vec());
            self.inner.input(clean.into_bytes());
            self.inner.input(b"\x1b[201~".to_vec());
        } else {
            self.inner.input(clean.into_bytes());
        }
    }

    pub fn select_all(&self) {
        let (rows, cols) = {
            let parser = self.inner.parser.borrow();
            dims(parser.screen())
        };
        if rows == 0 || cols == 0 {
            return;
        }
        let total = {
            let parser = self.inner.parser.borrow();
            let screen = parser.screen();
            screen.scrollback_len() + usize::from(dims(screen).0)
        };
        *self.inner.selection.borrow_mut() = Some(Selection {
            anchor: (0, 0),
            end: (total.saturating_sub(1), cols - 1),
        });
        self.inner.area.queue_draw();
    }

    pub fn set_search(&self, text: &str) -> bool {
        let mut search = self.inner.search.borrow_mut();
        if search.query != text {
            search.query = text.to_string();
            search.hits.clear();
            search.built = false;
            search.cursor = None;
            drop(search);
            self.inner.area.queue_draw();
        }
        true
    }

    pub fn find(&self, backward: bool) -> bool {
        if self.inner.search.borrow().query.is_empty() {
            return false;
        }
        self.inner.ensure_search_hits();
        let view_top = {
            let parser = self.inner.parser.borrow();
            let screen = parser.screen();
            screen.scrollback_len().saturating_sub(screen.scrollback())
        };
        let next = {
            let mut search = self.inner.search.borrow_mut();
            let total = search.hits.len();
            if total == 0 {
                search.cursor = None;
                return false;
            }
            let next = match (search.cursor, backward) {
                (None, false) => search
                    .hits
                    .partition_point(|hit| hit.row < view_top)
                    .min(total - 1),
                (None, true) => search
                    .hits
                    .partition_point(|hit| hit.row <= view_top)
                    .saturating_sub(1),
                (Some(current), false) => (current + 1) % total,
                (Some(current), true) => (current + total - 1) % total,
            };
            search.cursor = Some(next);
            next
        };
        let hit = self.inner.search.borrow().hits[next];
        self.inner.scroll_to_abs(hit.row);
        let cols = {
            let parser = self.inner.parser.borrow();
            dims(parser.screen()).1
        };
        if cols == 0 {
            return false;
        }
        let end = (hit.col + hit.len)
            .saturating_sub(1)
            .min(usize::from(cols - 1)) as u16;
        *self.inner.selection.borrow_mut() = Some(Selection {
            anchor: (hit.row, hit.col as u16),
            end: (hit.row, end),
        });
        self.inner.area.queue_draw();
        true
    }
}

fn local_writer(
    master: Box<dyn portable_pty::MasterPty + Send>,
    mut writer: Box<dyn Write + Send>,
    input: Receiver<InputMsg>,
) {
    for message in input {
        match message {
            InputMsg::Bytes(bytes) => {
                if writer
                    .write_all(&bytes)
                    .and_then(|_| writer.flush())
                    .is_err()
                {
                    break;
                }
            }
            InputMsg::Resize { rows, cols } => {
                let _ = master.resize(portable_pty::PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                });
            }
        }
    }
}

fn ui_event(event: TerminalEvent) -> UiEvent {
    match event {
        TerminalEvent::Ready => UiEvent::Ready,
        TerminalEvent::Output(bytes) => UiEvent::Output(bytes),
        TerminalEvent::Error(message) => UiEvent::Error(message),
        TerminalEvent::Exit(status) => UiEvent::Exit(status),
        TerminalEvent::ConfirmHostKey {
            host,
            fingerprint,
            answer,
        } => UiEvent::HostKey {
            host,
            fingerprint,
            answer,
        },
    }
}

fn nz(value: u16) -> NonZeroU16 {
    NonZeroU16::new(value.max(1)).expect("terminal dimensions are non-zero")
}

fn dims(screen: &vt100::Screen) -> (u16, u16) {
    let (rows, cols) = screen.size();
    (rows.get(), cols.get())
}

fn encode_key(
    key: u32,
    unicode: Option<char>,
    ctrl: bool,
    shift: bool,
    alt: bool,
    application_cursor: bool,
) -> Option<Vec<u8>> {
    let modifier = 1 + u8::from(shift) + (u8::from(alt) << 1) + (u8::from(ctrl) << 2);
    let alt_prefix = |bytes: &mut Vec<u8>| {
        if alt {
            bytes.insert(0, 0x1b);
        }
    };
    match key {
        KEY_RETURN | KEY_KP_ENTER => {
            let mut bytes = vec![b'\r'];
            alt_prefix(&mut bytes);
            Some(bytes)
        }
        KEY_BACKSPACE => Some(vec![0x7f]),
        KEY_TAB => Some(if shift {
            b"\x1b[Z".to_vec()
        } else {
            vec![b'\t']
        }),
        KEY_BACK_TAB => Some(b"\x1b[Z".to_vec()),
        KEY_ESCAPE => Some(vec![0x1b]),
        KEY_LEFT | KEY_RIGHT | KEY_UP | KEY_DOWN => {
            let code = match key {
                KEY_LEFT => 'D',
                KEY_RIGHT => 'C',
                KEY_UP => 'A',
                _ => 'B',
            };
            Some(csi_key(
                code,
                modifier,
                application_cursor,
                ctrl || shift || alt,
            ))
        }
        KEY_HOME | KEY_END => {
            let code = if key == KEY_HOME { 'H' } else { 'F' };
            Some(csi_key(
                code,
                modifier,
                application_cursor,
                ctrl || shift || alt,
            ))
        }
        KEY_INSERT => Some(tilde_key(2, modifier)),
        KEY_DELETE => Some(tilde_key(3, modifier)),
        KEY_PAGE_UP => Some(tilde_key(5, modifier)),
        KEY_PAGE_DOWN => Some(tilde_key(6, modifier)),
        KEY_F1..=KEY_F12 => {
            let index = key - KEY_F1;
            let modified = ctrl || shift || alt;
            if index < 4 {
                let code = char::from(b'P' + index as u8);
                if modified {
                    return Some(format!("\x1b[1;{modifier}{code}").into_bytes());
                }
                return Some(format!("\x1bO{code}").into_bytes());
            }
            let number = [15, 17, 18, 19, 20, 21, 23, 24][(index - 4) as usize];
            Some(tilde_key(number, modifier))
        }
        _ => {
            if ctrl && alt {
                return unicode
                    .filter(|character| !character.is_control())
                    .map(|character| character.to_string().into_bytes());
            }
            if ctrl {
                let control = control_byte(key, unicode);
                if let Some(byte) = control {
                    return Some(vec![byte]);
                }
            }
            let character = unicode.filter(|character| !character.is_control())?;
            let mut bytes = character.to_string().into_bytes();
            alt_prefix(&mut bytes);
            Some(bytes)
        }
    }
}

fn csi_key(code: char, modifier: u8, application_cursor: bool, modified: bool) -> Vec<u8> {
    if !modified {
        if application_cursor {
            return format!("\x1bO{code}").into_bytes();
        }
        return format!("\x1b[{code}").into_bytes();
    }
    format!("\x1b[1;{modifier}{code}").into_bytes()
}

fn tilde_key(number: u8, modifier: u8) -> Vec<u8> {
    if modifier <= 1 {
        format!("\x1b[{number}~").into_bytes()
    } else {
        format!("\x1b[{number};{modifier}~").into_bytes()
    }
}

fn control_byte(key: u32, unicode: Option<char>) -> Option<u8> {
    if key == u32::from(b' ') || key == u32::from(b'@') || key == u32::from(b'2') {
        return Some(0);
    }
    if key == u32::from(b'?') {
        return Some(0x7f);
    }
    if let Some(character) = unicode {
        let character = character as u32;
        if character < 0x80 {
            let character = (character as u8).to_ascii_lowercase();
            if character.is_ascii_lowercase() {
                return Some(character - b'a' + 1);
            }
            return match character {
                b'[' => Some(0x1b),
                b'\\' => Some(0x1c),
                b']' => Some(0x1d),
                b'^' => Some(0x1e),
                b'_' => Some(0x1f),
                _ => None,
            };
        }
    }
    match key {
        0x40 => Some(0),
        0x5b => Some(0x1b),
        0x5c => Some(0x1c),
        0x5d => Some(0x1d),
        0x5e => Some(0x1e),
        0x5f => Some(0x1f),
        _ => None,
    }
}

fn ordered_selection(selection: Selection) -> Option<((usize, u16), (usize, u16))> {
    if selection.anchor == selection.end {
        return None;
    }
    Some(if selection.anchor <= selection.end {
        (selection.anchor, selection.end)
    } else {
        (selection.end, selection.anchor)
    })
}

fn visible_row_text(screen: &vt100::Screen, row: u16, cols: u16) -> String {
    let mut text = String::new();
    if cols == 0 {
        return text;
    }
    for col in 0..cols {
        let Some(cell) = screen.cell(row, col) else {
            continue;
        };
        if cell.is_wide_continuation() {
            continue;
        }
        if cell.has_contents() {
            text.push_str(cell.contents());
        } else {
            text.push(' ');
        }
    }
    text.trim_end_matches(' ').to_string()
}

fn collect_spans(lower: &str, keyword: &str, spans: &mut Vec<(usize, usize)>) {
    if keyword.is_empty() {
        return;
    }
    let mut start = 0usize;
    while let Some(found) = lower[start..].find(keyword) {
        let byte = start + found;
        spans.push((lower[..byte].chars().count(), keyword.chars().count()));
        start = byte + keyword.len().max(1);
        if start >= lower.len() {
            break;
        }
    }
}

fn highlight(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, color: &gdk::RGBA) {
    let radius = 3.0;
    cr.new_sub_path();
    cr.arc(
        x + w - radius,
        y + radius,
        radius,
        -std::f64::consts::FRAC_PI_2,
        0.0,
    );
    cr.arc(
        x + w - radius,
        y + h - radius,
        radius,
        0.0,
        std::f64::consts::FRAC_PI_2,
    );
    cr.arc(
        x + radius,
        y + h - radius,
        radius,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI,
    );
    cr.arc(
        x + radius,
        y + radius,
        radius,
        std::f64::consts::PI,
        1.5 * std::f64::consts::PI,
    );
    cr.close_path();
    cr.set_source_rgba(color.red(), color.green(), color.blue(), color.alpha());
    let _ = cr.fill();
}

fn rgba(text: &str) -> gdk::RGBA {
    gdk::RGBA::parse(text).unwrap_or_else(|_| gdk::RGBA::parse("#ffb340").expect("internal colour"))
}

fn lower_query(query: &str) -> Option<String> {
    (!query.is_empty()).then(|| query.to_lowercase())
}

fn valid_osc7(uri: &str) -> bool {
    if uri.is_empty() || uri.contains('\0') || !uri.starts_with("file://") {
        return false;
    }
    let Ok(url) = url::Url::parse(uri) else {
        return false;
    };
    url.scheme() == "file" && url.query().is_none() && url.fragment().is_none()
}

/// OSC 7 paths are always remote POSIX paths, independent of the local OS.
fn osc7_posix_path(uri: &str) -> Option<PathBuf> {
    if !uri.starts_with("file://") {
        return None;
    }
    let url = url::Url::parse(uri).ok()?;
    if url.scheme() != "file" || url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let decoded = percent_decode(url.path())?;
    if !decoded.starts_with('/') || decoded.contains('\0') {
        return None;
    }
    Some(PathBuf::from(decoded))
}

fn osc7_local_path(uri: &str) -> Option<PathBuf> {
    if !uri.starts_with("file://") {
        return None;
    }
    let url = url::Url::parse(uri).ok()?;
    if url.scheme() != "file" || url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let path = url.path();
    if path.is_empty() {
        return None;
    }
    let rebuilt = url::Url::parse(&format!("file://{path}")).ok()?;
    rebuilt
        .to_file_path()
        .ok()
        .filter(|path| path.is_absolute())
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = *bytes.get(index + 1)?;
            let low = *bytes.get(index + 2)?;
            let high = (high as char).to_digit(16)?;
            let low = (low as char).to_digit(16)?;
            decoded.push((high * 16 + low) as u8);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc7_decodes_remote_paths_without_the_host() {
        assert_eq!(
            osc7_posix_path("file://server/srv/my%20files"),
            Some(PathBuf::from("/srv/my files"))
        );
        assert_eq!(
            osc7_posix_path("file:///srv/%23notes"),
            Some(PathBuf::from("/srv/#notes"))
        );
        assert!(osc7_posix_path("https://server/srv").is_none());
        assert!(osc7_posix_path("file://server/srv?x").is_none());
        assert!(osc7_posix_path("file:relative").is_none());
    }

    #[test]
    fn control_keys_match_xterm() {
        assert_eq!(control_byte(u32::from(b'A'), Some('A')), Some(1));
        assert_eq!(control_byte(u32::from(b'@'), Some('@')), Some(0));
        assert_eq!(control_byte(u32::from(b' '), Some(' ')), Some(0));
        assert_eq!(control_byte(u32::from(b'?'), Some('?')), Some(0x7f));
    }

    #[test]
    fn percent_decoding_is_strict() {
        assert_eq!(percent_decode("/a%20b").as_deref(), Some("/a b"));
        assert!(percent_decode("/a%2").is_none());
        assert!(percent_decode("/a%zz").is_none());
    }
}
