//! ConPTY and SSH provide the byte streams. xterm.js in an isolated WebView2
//! owns the VT screen, glyph layout, keyboard/IME input, and scrollback.

use crate::{
    model::Appearance,
    transport::{Spawn, SshSession, TerminalEvent, TerminalInput},
    wallpaper::{TerminalWallpaper, TerminalWallpaperGeometry},
};
use anyhow::{Result, anyhow, bail};
use gtk::{gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    io::{Read, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    },
    thread,
    time::Duration,
};

#[path = "terminal_webview.rs"]
mod web;
use web::{FromPage, Options, Shortcut, ToPage, View};

const OUTPUT_QUEUE: usize = 256;
const INPUT_QUEUE: usize = 32;
const READ_CHUNK: usize = 16 * 1024;
const WEB_BATCH_BYTES: usize = 128 * 1024;
const MAX_INPUT_BYTES: usize = 256 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const READY_TIMEOUT: Duration = Duration::from_secs(20);

type SpawnCallback = Box<dyn FnOnce(std::result::Result<(), String>)>;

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

struct Inner {
    area: gtk::DrawingArea,
    content: gtk::Stack,
    error: gtk::Label,
    view: RefCell<Option<View>>,
    options: RefCell<Options>,
    data_dir: PathBuf,
    wallpaper: TerminalWallpaper,
    wallpaper_geometry: Cell<Option<TerminalWallpaperGeometry>>,
    layout_queued: Cell<bool>,
    ready_timer: RefCell<Option<glib::SourceId>>,
    ready: Cell<bool>,
    mounted: Cell<bool>,
    failed: Cell<bool>,
    size: Cell<(u16, u16)>,
    output: RefCell<Vec<u8>>,
    writing: Cell<bool>,
    osc7: RefCell<Option<String>>,
    pending_spawn: RefCell<Option<Spawn>>,
    events_tx: SyncSender<UiEvent>,
    events_rx: RefCell<Option<Receiver<UiEvent>>>,
    input_tx: RefCell<Option<SyncSender<InputMsg>>>,
    pending_resize: Cell<Option<(u16, u16)>>,
    killer: RefCell<Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>>,
    pid: Cell<Option<u32>>,
    spawn_cb: RefCell<Option<SpawnCallback>>,
    exit_cb: RefCell<Option<Box<dyn Fn(i32)>>>,
    exit_status: Cell<Option<i32>>,
    spawned: Cell<bool>,
    search: RefCell<String>,
}

impl Inner {
    fn schedule_layout(self: &Rc<Self>) {
        if self.layout_queued.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade() {
                inner.layout_queued.set(false);
                if let Err(error) = inner.sync_view() {
                    inner.fail(format!("{error:#}"));
                }
            }
        });
    }

    fn sync_view(self: &Rc<Self>) -> Result<()> {
        if self.failed.get() || !self.area.is_realized() {
            return Ok(());
        }
        if !self.mounted.replace(true) {
            let weak = Rc::downgrade(self);
            let options = self.options.borrow().clone();
            let view = View::new(
                &self.area,
                std::path::absolute(&self.data_dir)?,
                &options,
                move |message| {
                    if let Some(inner) = weak.upgrade() {
                        inner.handle_message(message);
                    }
                },
            )?;
            if !self.area.is_realized() {
                return Ok(());
            }
            self.view.replace(Some(view));
        }
        let mapped = self.area.is_mapped();
        let view = self.view.borrow();
        let Some(view) = view.as_ref() else {
            return Ok(());
        };
        view.update_geometry(mapped)?;
        if mapped && self.ready.get() {
            self.update_wallpaper(view)?;
        }
        if !self.ready.get() && self.ready_timer.borrow().is_none() {
            let weak = Rc::downgrade(self);
            let timer = glib::timeout_add_local_once(READY_TIMEOUT, move || {
                if let Some(inner) = weak.upgrade() {
                    inner.ready_timer.take();
                    if !inner.ready.get() {
                        inner.fail("终端界面启动超时。请检查 WebView2 Runtime。".into());
                    }
                }
            });
            self.ready_timer.replace(Some(timer));
        }
        Ok(())
    }

    fn update_wallpaper(&self, view: &View) -> Result<()> {
        let geometry = self.wallpaper.geometry(&self.area);
        if geometry != self.wallpaper_geometry.get() {
            view.update_wallpaper(geometry, |revision| self.wallpaper.png(revision))?;
            self.wallpaper_geometry.set(geometry);
        }
        Ok(())
    }

    fn cancel_ready_timer(&self) {
        if let Some(timer) = self.ready_timer.take() {
            timer.remove();
        }
    }

    fn fail(&self, message: String) {
        if self.failed.replace(true) {
            return;
        }
        self.cancel_ready_timer();
        self.ready.set(false);
        self.view.take();
        self.pending_spawn.take();
        self.events_rx.take();
        self.stop_input();
        self.error.set_text(&message);
        self.content.set_visible_child_name("error");
        if self.spawn_cb.borrow().is_some() {
            self.resolve_spawn(Err(message));
        } else {
            self.finish_session(1);
        }
    }

    fn stop_input(&self) {
        self.input_tx.take();
        self.pending_resize.take();
        if let Some(mut killer) = self.killer.take() {
            let _ = killer.kill();
        }
    }

    fn focus(&self) {
        if self.ready.get()
            && self.area.is_mapped()
            && self
                .area
                .toplevel()
                .and_then(|widget| widget.downcast::<gtk::Window>().ok())
                .is_some_and(|window| window.is_active())
            && let Some(view) = self.view.borrow().as_ref()
        {
            view.focus();
        }
    }

    fn post(&self, message: ToPage<'_>) -> Result<()> {
        if let Some(view) = self.view.borrow().as_ref()
            && self.ready.get()
        {
            view.post(message)?;
        }
        Ok(())
    }

    fn send_to_view(&self, message: ToPage<'_>) {
        if let Err(error) = self.post(message) {
            self.fail(format!("终端界面通信失败：{error:#}"));
        }
    }

    fn sync_options(&self) {
        let result = self.post(ToPage::Settings(&self.options.borrow()));
        if let Err(error) = result {
            self.fail(format!("终端界面通信失败：{error:#}"));
        }
    }

    fn handle_message(self: &Rc<Self>, message: FromPage) {
        if self.failed.get() || self.view.borrow().is_none() {
            return;
        }
        match message {
            FromPage::Ready { rows, cols } if !self.ready.get() => {
                if !valid_dimensions(rows, cols) {
                    return;
                }
                self.size.set((rows, cols));
                self.ready.set(true);
                self.cancel_ready_timer();
                self.sync_options();
                self.schedule_layout();
                if self.area.is_focus() {
                    self.focus();
                }
                self.start_pending();
            }
            FromPage::Failed { message } => self.fail(format!("终端页面初始化失败：{message}")),
            _ if !self.ready.get() => (),
            FromPage::Ready { .. } => (),
            FromPage::Resize { rows, cols } => self.resize(rows, cols),
            FromPage::Data { text } => self.input(text.into_bytes()),
            FromPage::Binary { data } => self.input(glib::base64_decode(&data)),
            FromPage::Directory { uri } if valid_osc7(&uri) => {
                self.osc7.replace(Some(uri));
            }
            FromPage::Directory { .. } => (),
            FromPage::Clipboard { text } => {
                if !text.is_empty() && !text.contains('\0') && self.area.is_mapped() {
                    let clipboard = gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD);
                    clipboard.set_text(&text);
                    clipboard.store();
                }
            }
            FromPage::Shortcut {
                action: Shortcut::Paste,
            } => self.paste(),
            FromPage::Shortcut { action } => self.activate_shortcut(action),
            FromPage::Drained => self.writing.set(false),
        }
    }

    fn activate_shortcut(&self, action: Shortcut) {
        if !self.area.is_mapped() {
            return;
        }
        let Some(window) = self
            .area
            .toplevel()
            .and_then(|widget| widget.downcast::<gtk::ApplicationWindow>().ok())
        else {
            return;
        };
        // Let GTK receive keyboard input for actions that open an entry.
        if matches!(action, Shortcut::Find | Shortcut::NewConnection)
            && let Some(view) = self.view.borrow().as_ref()
        {
            view.focus_parent();
        }
        window.activate_action(action.name(), None);
    }

    fn paste(self: &Rc<Self>) {
        if !self.area.is_mapped() || !self.options.borrow().enabled {
            return;
        }
        let weak = Rc::downgrade(self);
        gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD).request_text(move |_, text| {
            if let (Some(inner), Some(text)) = (weak.upgrade(), text)
                && inner.area.is_mapped()
                && inner.options.borrow().enabled
            {
                if text.len() > MAX_INPUT_BYTES {
                    inner.notice("\r\n粘贴内容超过 256 KiB，未发送。\r\n");
                    return;
                }
                let text = clean_paste(text);
                if !text.is_empty() {
                    inner.send_to_view(ToPage::Paste { text: &text });
                    inner.focus();
                }
            }
        });
    }

    fn input(&self, bytes: Vec<u8>) {
        if bytes.is_empty() || !self.options.borrow().enabled {
            return;
        }
        if bytes.len() > MAX_INPUT_BYTES {
            self.notice("\r\n终端输入超过 256 KiB，未发送。\r\n");
            return;
        }
        let input = self.input_tx.borrow();
        if let Some(input) = input.as_ref()
            && let Err(TrySendError::Full(_)) = input.try_send(InputMsg::Bytes(bytes))
            && self.output.borrow().len() < WEB_BATCH_BYTES
        {
            self.notice("\r\n终端输入队列已满，本次输入未发送。\r\n");
        }
    }

    fn resize(&self, rows: u16, cols: u16) {
        if valid_dimensions(rows, cols) && self.size.replace((rows, cols)) != (rows, cols) {
            self.pending_resize.set(Some((rows, cols)));
            self.flush_resize();
        }
    }

    fn flush_resize(&self) {
        let Some((rows, cols)) = self.pending_resize.get() else {
            return;
        };
        if let Some(input) = self.input_tx.borrow().as_ref()
            && let Err(TrySendError::Full(_)) = input.try_send(InputMsg::Resize { rows, cols })
        {
            return;
        }
        self.pending_resize.take();
    }

    fn notice(&self, text: &str) {
        if !self.failed.get() {
            let mut output = self.output.borrow_mut();
            for character in text
                .chars()
                .filter(|c| !c.is_control() || matches!(c, '\r' | '\n'))
            {
                output.extend_from_slice(character.encode_utf8(&mut [0; 4]).as_bytes());
            }
        }
    }

    fn poll_events(&self) {
        self.flush_resize();
        if self.failed.get() || !self.ready.get() || self.writing.get() {
            return;
        }
        // Leave further reads in the bounded transport channel until xterm.js
        // acknowledges this batch. The browser never queues unbounded output.
        for _ in 0..128 {
            if self.output.borrow().len() >= WEB_BATCH_BYTES {
                break;
            }
            let event = self
                .events_rx
                .borrow()
                .as_ref()
                .and_then(|rx| rx.try_recv().ok());
            let Some(event) = event else { break };
            self.handle_event(event);
        }
        let mut output = self.output.borrow_mut();
        if !output.is_empty() {
            let data = glib::base64_encode(&output);
            output.clear();
            drop(output);
            self.writing.set(true);
            self.send_to_view(ToPage::Output { data: &data });
        }
    }

    fn handle_event(&self, event: UiEvent) {
        match event {
            UiEvent::Output(bytes) => self.output.borrow_mut().extend(bytes),
            UiEvent::Ready => self.resolve_spawn(Ok(())),
            UiEvent::Spawned(result) => self.resolve_spawn(result),
            UiEvent::Error(message) => {
                if self.spawn_cb.borrow().is_some() {
                    self.resolve_spawn(Err(message));
                } else {
                    self.notice(&format!("\r\n{message}\r\n"));
                }
            }
            UiEvent::Exit(status) => self.finish_session(status),
            UiEvent::HostKey {
                host,
                fingerprint,
                answer,
            } => {
                self.confirm_host_key(&host, &fingerprint, answer);
            }
        }
    }

    fn finish_session(&self, status: i32) {
        if self.exit_status.get().is_none() {
            self.exit_status.set(Some(status));
            self.input_tx.take();
            self.resolve_spawn(Err(format!("会话已退出（{status}）")));
            if let Some(callback) = self.exit_cb.take() {
                callback(status);
            }
        }
    }

    fn resolve_spawn(&self, result: std::result::Result<(), String>) {
        if let Some(callback) = self.spawn_cb.take() {
            callback(result);
        }
    }

    fn confirm_host_key(
        &self,
        host: &str,
        fingerprint: &str,
        answer: tokio::sync::oneshot::Sender<bool>,
    ) {
        let parent = self
            .area
            .toplevel()
            .and_then(|widget| widget.downcast::<gtk::Window>().ok());
        let body = format!(
            "主机：{host}\n指纹：{fingerprint}\n\n只有在你确认此指纹属于该主机时才继续连接。\
             拒绝会立即结束本次会话，不会回退到其他连接方式。"
        );
        let trusted = crate::ui::confirm_action(
            parent.as_ref(),
            "确认 SSH 主机密钥",
            &body,
            "拒绝",
            "信任并继续",
            false,
        );
        let _ = answer.send(trusted);
    }

    fn start_pending(&self) {
        if !self.ready.get() {
            return;
        }
        let Some(spawn) = self.pending_spawn.take() else {
            return;
        };
        let result = if let Some(ssh) = spawn.ssh.clone() {
            self.spawn_ssh(ssh)
        } else {
            self.spawn_local(spawn)
        };
        if let Err(error) = result {
            self.stop_input();
            self.resolve_spawn(Err(format!("{error:#}")));
        }
    }

    fn spawn_local(&self, spawn: Spawn) -> Result<()> {
        let (rows, cols) = self.size.get();
        let pty_system = portable_pty::native_pty_system();
        let pair = pty_system
            .openpty(pty_size(rows, cols))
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
        self.killer.replace(Some(child.clone_killer()));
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
        let events = self.events_tx.clone();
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
        self.pid.set(pid);
        self.input_tx.replace(Some(input_tx));
        self.resolve_spawn(Ok(()));
        Ok(())
    }

    fn spawn_ssh(&self, ssh: Arc<SshSession>) -> Result<()> {
        let (rows, cols) = self.size.get();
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
        self.input_tx.replace(Some(input_tx));
        let events = self.events_tx.clone();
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
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.cancel_ready_timer();
        self.view.take();
        self.stop_input();
    }
}

pub struct Terminal {
    widget: gtk::Box,
    inner: Rc<Inner>,
}

impl Terminal {
    pub fn new(appearance: &Appearance, wallpaper: TerminalWallpaper, data_dir: PathBuf) -> Self {
        let area = gtk::DrawingArea::new();
        area.set_has_window(true);
        area.set_can_focus(true);
        area.set_hexpand(true);
        area.set_vexpand(true);
        let content = gtk::Stack::new();
        let error = gtk::Label::new(None);
        error.set_line_wrap(true);
        error.set_selectable(true);
        error.set_margin_start(24);
        error.set_margin_end(24);
        content.add_named(&area, "terminal");
        content.add_named(&error, "error");
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.style_context().add_class("terminal-surface");
        widget.pack_start(&content, true, true, 0);
        let (events_tx, events_rx) = sync_channel(OUTPUT_QUEUE);
        let inner = Rc::new(Inner {
            area: area.clone(),
            content,
            error,
            view: RefCell::new(None),
            options: RefCell::new(Options::new(appearance, true)),
            data_dir,
            wallpaper,
            wallpaper_geometry: Cell::new(None),
            layout_queued: Cell::new(false),
            ready_timer: RefCell::new(None),
            ready: Cell::new(false),
            mounted: Cell::new(false),
            failed: Cell::new(false),
            size: Cell::new((24, 80)),
            output: RefCell::new(Vec::new()),
            writing: Cell::new(false),
            osc7: RefCell::new(None),
            pending_spawn: RefCell::new(None),
            events_tx,
            events_rx: RefCell::new(Some(events_rx)),
            input_tx: RefCell::new(None),
            pending_resize: Cell::new(None),
            killer: RefCell::new(None),
            pid: Cell::new(None),
            spawn_cb: RefCell::new(None),
            exit_cb: RefCell::new(None),
            exit_status: Cell::new(None),
            spawned: Cell::new(false),
            search: RefCell::new(String::new()),
        });
        let weak = Rc::downgrade(&inner);
        area.connect_realize(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.schedule_layout();
            }
        });
        let weak = Rc::downgrade(&inner);
        area.connect_map(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.schedule_layout();
            }
        });
        let weak = Rc::downgrade(&inner);
        area.connect_size_allocate(move |_, _| {
            if let Some(inner) = weak.upgrade() {
                inner.schedule_layout();
            }
        });
        let weak = Rc::downgrade(&inner);
        area.connect_scale_factor_notify(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.schedule_layout();
            }
        });
        let weak = Rc::downgrade(&inner);
        area.connect_unmap(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.schedule_layout();
            }
        });
        let weak = Rc::downgrade(&inner);
        area.connect_unrealize(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.cancel_ready_timer();
                inner.view.take();
            }
        });
        let weak = Rc::downgrade(&inner);
        glib::timeout_add_local(POLL_INTERVAL, move || {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            inner.poll_events();
            glib::ControlFlow::Continue
        });
        Self { widget, inner }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.widget
    }

    pub fn focus(&self) {
        self.inner.area.grab_focus();
        self.inner.focus();
    }

    pub fn apply(&self, appearance: &Appearance) {
        let options = Options::new(appearance, self.inner.options.borrow().enabled);
        if *self.inner.options.borrow() != options {
            self.inner.options.replace(options);
            self.inner.sync_options();
        }
        self.inner.schedule_layout();
    }

    pub fn spawn(
        &self,
        spawn: Spawn,
        callback: impl FnOnce(std::result::Result<(), String>) + 'static,
    ) -> Result<()> {
        if self.inner.spawned.replace(true) {
            bail!("终端已启动");
        }
        if self.inner.failed.get() {
            bail!("{}", self.inner.error.text());
        }
        self.inner.spawn_cb.replace(Some(Box::new(callback)));
        self.inner.pending_spawn.replace(Some(spawn));
        self.inner.start_pending();
        self.inner.schedule_layout();
        Ok(())
    }

    pub fn on_exit(&self, callback: impl Fn(i32) + 'static) {
        if let Some(status) = self.inner.exit_status.get() {
            callback(status);
        } else {
            self.inner.exit_cb.replace(Some(Box::new(callback)));
        }
    }

    pub fn remote_directory(&self) -> Option<PathBuf> {
        osc7_posix_path(self.inner.osc7.borrow().as_deref()?)
    }

    pub fn local_cwd(&self) -> Option<PathBuf> {
        let pid = self.inner.pid.get()?;
        if let Some(path) = self
            .inner
            .osc7
            .borrow()
            .as_deref()
            .and_then(osc7_local_path)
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
        self.inner.options.borrow_mut().enabled = enabled;
        self.inner.sync_options();
    }

    pub fn copy(&self) {
        self.inner.send_to_view(ToPage::Copy);
    }

    pub fn paste(&self) {
        self.inner.paste();
    }

    pub fn set_search(&self, text: &str) {
        self.inner.search.replace(text.to_owned());
        self.inner.send_to_view(ToPage::Search {
            text,
            backward: None,
        });
    }

    pub fn find(&self, backward: bool) {
        let text = self.inner.search.borrow();
        if !text.is_empty() {
            self.inner.send_to_view(ToPage::Search {
                text: &text,
                backward: Some(backward),
            });
        }
    }
}

fn valid_dimensions(rows: u16, cols: u16) -> bool {
    // ConPTY accepts signed 16-bit dimensions; avoid a zero-sized or
    // unbounded terminal even if the embedded page sends invalid geometry.
    (1..=1000).contains(&rows) && (2..=2000).contains(&cols)
}

fn pty_size(rows: u16, cols: u16) -> portable_pty::PtySize {
    portable_pty::PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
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
                let _ = master.resize(pty_size(rows, cols));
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

fn clean_paste(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut previous_cr = false;
    for character in text.chars() {
        match character {
            '\r' => clean.push('\r'),
            '\n' => {
                if !previous_cr {
                    clean.push('\r');
                }
            }
            '\t' => clean.push('\t'),
            c if c.is_control() => continue,
            c => clean.push(c),
        }
        previous_cr = character == '\r';
    }
    clean
}

fn valid_osc7(uri: &str) -> bool {
    uri.len() <= 32 * 1024
        && uri.starts_with("file://")
        && !uri.chars().any(char::is_control)
        && url::Url::parse(uri).is_ok_and(|url| {
            url.scheme() == "file" && url.query().is_none() && url.fragment().is_none()
        })
}

/// OSC 7 paths are always remote POSIX paths, independent of the local OS.
fn osc7_posix_path(uri: &str) -> Option<PathBuf> {
    if !valid_osc7(uri) {
        return None;
    }
    let url = url::Url::parse(uri).ok()?;
    let decoded = percent_decode(url.path())?;
    if !decoded.starts_with('/') || decoded.contains('\0') {
        return None;
    }
    Some(PathBuf::from(decoded))
}

fn osc7_local_path(uri: &str) -> Option<PathBuf> {
    if !valid_osc7(uri) {
        return None;
    }
    let url = url::Url::parse(uri).ok()?;
    let path = url.path();
    if path.is_empty() {
        return None;
    }
    let rebuilt = url::Url::parse(&format!("file://{path}")).ok()?;
    rebuilt.to_file_path().ok().filter(|path| {
        use std::path::{Component, Prefix};
        path.is_absolute()
            && matches!(path.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    })
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = (*bytes.get(index + 1)? as char).to_digit(16)?;
            let low = (*bytes.get(index + 2)? as char).to_digit(16)?;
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
    fn percent_decoding_is_strict() {
        assert_eq!(percent_decode("/a%20b").as_deref(), Some("/a b"));
        assert!(percent_decode("/a%2").is_none());
        assert!(percent_decode("/a%zz").is_none());
    }

    #[test]
    fn paste_preserves_unicode_and_cannot_end_bracketed_paste() {
        assert_eq!(
            clean_paste("中文\r\nnext\n\t\x1b[201~\x08\u{9b}"),
            "中文\rnext\r\t[201~"
        );
    }
}
