//! Graphical local/SFTP/FTP file pane.
//!
//! Two independent browsers share one notebook: the local machine and the session
//! endpoint. All filesystem work runs on a small tokio runtime; results come back to the
//! GTK main loop through a glib channel. Listings carry a generation number so a slow
//! response for an old directory can never overwrite a newer navigation.

use crate::file_backend::{self, Entry, FileBackend, FileError};
use crate::transport::{self, Endpoint};
use crate::ui;
use gtk::{glib, pango, prelude::*};
use std::{
    cell::{Cell, RefCell},
    cmp::Ordering,
    path::{Component, Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, runtime::Handle};

const FOLLOW_WAITING: &str =
    "无法读取此 SSH 会话的目录。若远端不支持读取 Shell 工作目录，请启用 OSC 7。";
const FOLLOW_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortMode {
    Name,
    Size,
}

/// Messages produced by background work and consumed on the GTK main thread.
enum Msg {
    Loaded {
        seq: u64,
        result: Result<(PathBuf, Vec<Entry>), FileError>,
    },
    EditLoaded {
        path: PathBuf,
        result: Result<String, FileError>,
    },
    OpDone {
        text: String,
        error: bool,
        reload: bool,
    },
    UploadChecked {
        dir: PathBuf,
        files: Vec<PathBuf>,
        conflicts: Vec<String>,
    },
    DownloadChecked {
        dir: PathBuf,
        files: Vec<Entry>,
        conflicts: Vec<String>,
    },
    RenameConflict {
        dir: PathBuf,
        from: PathBuf,
        name: String,
    },
}

struct Browser {
    window: gtk::ApplicationWindow,
    backend: FileBackend,
    is_local: bool,
    handle: Handle,
    sender: glib::Sender<Msg>,

    root: gtk::Box,
    crumbs: gtk::Box,
    path_entry: gtk::Entry,
    up: gtk::Button,
    refresh: gtk::Button,
    eye: gtk::Button,
    bookmark: gtk::Button,
    tree: gtk::TreeView,
    store: gtk::ListStore,
    banner: gtk::Label,
    status: gtk::Label,
    search: gtk::SearchEntry,
    hidden: gtk::CheckButton,
    mkdir: gtk::Button,
    rename: gtk::Button,
    delete: gtk::Button,
    open: Option<gtk::Button>,
    upload: Option<gtk::Button>,
    upload_folder: Option<gtk::Button>,
    download: Option<gtk::Button>,
    new_file: Option<gtk::Button>,
    edit_file: Option<gtk::Button>,
    actions: Vec<gtk::Button>,
    followed_path: RefCell<Option<PathBuf>>,
    follow_generation: Cell<u64>,
    follow_probe_at: Cell<Option<Instant>>,
    follow_probe_pending: Cell<bool>,
    follow_button: Option<gtk::CheckButton>,
    follow_hint: gtk::Label,
    select_all: gtk::CheckButton,
    check_renderer: gtk::CellRendererToggle,
    name_header: gtk::Button,
    size_header: gtk::Button,
    ignore_selection: Cell<bool>,

    current: RefCell<PathBuf>,
    entries: RefCell<Vec<Entry>>,
    visible: RefCell<Vec<Entry>>,
    show_hidden: Cell<bool>,
    sort_mode: Cell<SortMode>,
    filter: RefCell<String>,
    seq: Cell<u64>,
    busy: Cell<bool>,
    listed: Cell<bool>,
}

impl Browser {
    fn new(
        window: &gtk::ApplicationWindow,
        backend: FileBackend,
        start: PathBuf,
        show_hidden: bool,
        handle: Handle,
        is_local: bool,
        follow_available: bool,
    ) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.set_vexpand(true);
        root.set_hexpand(true);
        ui::bounds(&root, 8, 12, 10);
        // Path bar ---------------------------------------------------------
        let path_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        ui::class(&path_bar, "path-bar");
        let crumb_scroll =
            gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        crumb_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
        crumb_scroll.set_hexpand(true);
        crumb_scroll.set_size_request(-1, 30);
        let crumbs = gtk::Box::new(gtk::Orientation::Horizontal, 1);
        crumb_scroll.add(&crumbs);
        let bookmark = ui::lucide_button("bookmark", "复制当前路径");
        bookmark.set_tooltip_text(Some("复制当前路径"));
        let edit_path = ui::lucide_button("pencil", "输入目录路径");
        edit_path.set_tooltip_text(Some("输入目录路径"));
        path_bar.pack_start(&crumb_scroll, true, true, 0);
        path_bar.pack_end(&bookmark, false, false, 0);
        path_bar.pack_end(&edit_path, false, false, 0);

        let path_entry = gtk::Entry::new();
        path_entry.set_width_chars(15);
        path_entry.set_hexpand(true);
        path_entry.set_placeholder_text(Some("输入目录路径后按回车"));
        path_entry.set_no_show_all(true);
        path_entry.hide();
        {
            let entry = path_entry.clone();
            edit_path.connect_clicked(move |_| {
                let visible = !gtk::prelude::WidgetExt::is_visible(&entry);
                entry.set_visible(visible);
                if visible {
                    entry.grab_focus();
                }
            });
        }

        // Toolbar ----------------------------------------------------------
        let hidden = gtk::CheckButton::new();
        hidden.set_active(show_hidden);
        hidden.set_no_show_all(true);
        hidden.set_tooltip_text(Some("显示隐藏文件"));
        let tools = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        ui::class(&tools, "file-tools");
        let tools_scroll =
            gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        tools_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
        tools_scroll.set_overlay_scrolling(true);
        tools_scroll.set_propagate_natural_width(false);
        tools_scroll.set_min_content_width(0);
        tools_scroll.add(&tools);
        let up = ui::lucide_button("arrow-up", "返回上一级目录");
        let refresh = ui::lucide_button("refresh-cw", "重新读取当前目录");
        let eye = ui::lucide_button("eye", "显示或隐藏隐藏文件");
        ui::class(&eye, "file-toggle");
        let rule = gtk::Separator::new(gtk::Orientation::Vertical);
        ui::class(&rule, "file-divider");
        let mkdir = ui::lucide_button("folder-plus", "在当前目录新建文件夹");
        let rename = ui::lucide_button("pencil", "重命名所选项目");
        let delete = ui::lucide_button("trash-2", "删除所选项目");
        ui::class(&delete, "file-delete");
        tools.pack_start(&up, false, false, 0);
        tools.pack_start(&refresh, false, false, 0);
        tools.pack_start(&eye, false, false, 0);
        tools.pack_start(&rule, false, false, 0);
        tools.pack_start(&mkdir, false, false, 0);
        tools.pack_start(&rename, false, false, 0);
        let mut actions = vec![
            up.clone(),
            refresh.clone(),
            mkdir.clone(),
            rename.clone(),
            delete.clone(),
        ];

        let mut open = None;
        let mut upload = None;
        let mut upload_folder = None;
        let mut download = None;
        let mut follow_button = None;
        let follow_hint = ui::text("", "file-follow-hint");
        follow_hint.set_line_wrap(true);
        follow_hint.set_line_wrap_mode(pango::WrapMode::WordChar);
        follow_hint.set_max_width_chars(48);
        follow_hint.set_xalign(0.0);
        follow_hint.set_no_show_all(true);
        follow_hint.hide();
        if is_local {
            let button = ui::lucide_button("file", "用系统默认程序打开");
            tools.pack_start(&button, false, false, 0);
            actions.push(button.clone());
            open = Some(button);
        } else {
            let up_button = ui::lucide_button("upload", "上传本机文件到当前目录");
            let down_button = ui::lucide_button("download", "下载所选文件或文件夹到本机目录");
            tools.pack_start(&up_button, false, false, 0);
            tools.pack_start(&down_button, false, false, 0);
            actions.push(up_button.clone());
            actions.push(down_button.clone());
            upload = Some(up_button);
            download = Some(down_button);
            if backend.supports_folders() {
                let button = ui::lucide_button("folder", "上传文件夹");
                tools.pack_start(&button, false, false, 0);
                actions.push(button.clone());
                upload_folder = Some(button);
            }
            if follow_available {
                let toggle = gtk::CheckButton::with_label("目录跟随");
                toggle.set_focus_on_click(false);
                toggle.set_active(false);
                ui::class(&toggle, "file-follow");
                toggle
                    .set_tooltip_text(Some("跟随终端通过 OSC 7 报告的当前目录（仅本次打开有效）"));
                if let Some(accessible) = toggle.accessible() {
                    accessible.set_name("目录跟随");
                }
                follow_button = Some(toggle);
            }
        }
        let (new_file, edit_file) = if backend.supports_editor() {
            let new = ui::lucide_button("file", "新建文本文件");
            let edit = ui::lucide_button("pencil", "编辑文件");
            tools.pack_start(&new, false, false, 0);
            tools.pack_start(&edit, false, false, 0);
            actions.extend([new.clone(), edit.clone()]);
            (Some(new), Some(edit))
        } else {
            (None, None)
        };
        tools.pack_end(&delete, false, false, 0);

        // Column header ----------------------------------------------------
        let columns = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        ui::class(&columns, "file-columns");
        let select_all = gtk::CheckButton::new();
        select_all.set_focus_on_click(false);
        select_all.set_tooltip_text(Some("全选"));
        ui::class(&select_all, "file-select-all");
        let name_header = gtk::Button::with_label("名称 ↑");
        name_header.set_focus_on_click(false);
        ui::class(&name_header, "file-sort");
        name_header.set_tooltip_text(Some("按名称排序"));
        let search = gtk::SearchEntry::new();
        search.set_width_chars(18);
        search.set_placeholder_text(Some("筛选当前目录"));
        let search_button = ui::lucide_button("search", "搜索当前目录");
        let popover = gtk::Popover::new(Some(&search_button));
        let popover_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        ui::bounds(&popover_box, 8, 8, 8);
        popover_box.add(&search);
        popover.add(&popover_box);
        popover_box.show_all();
        let popup = popover.clone();
        search_button.connect_clicked(move |_| popup.popup());
        let size_header = gtk::Button::with_label("大小 ⇅");
        size_header.set_focus_on_click(false);
        ui::class(&size_header, "file-sort");
        size_header.set_tooltip_text(Some("按大小排序"));
        columns.pack_start(&select_all, false, false, 0);
        columns.pack_start(&name_header, false, false, 0);
        columns.pack_start(&search_button, false, false, 0);
        columns.pack_end(&size_header, false, false, 0);

        let banner = gtk::Label::new(None);
        banner.set_xalign(0.0);
        banner.set_line_wrap(true);
        banner.set_line_wrap_mode(pango::WrapMode::WordChar);
        banner.set_selectable(true);
        banner.set_no_show_all(true);
        ui::class(&banner, "danger");
        banner.hide();

        let store = gtk::ListStore::new(&[
            glib::Type::BOOL,
            gtk::gdk_pixbuf::Pixbuf::static_type(),
            glib::Type::STRING,
            glib::Type::STRING,
        ]);
        let tree = gtk::TreeView::with_model(&store);
        tree.set_headers_visible(false);
        tree.set_enable_search(false);
        tree.set_activate_on_single_click(false);
        tree.selection().set_mode(gtk::SelectionMode::Multiple);
        ui::class(&tree, "file-list");

        let check_renderer = gtk::CellRendererToggle::new();
        check_renderer.set_activatable(true);
        check_renderer.set_property("xpad", 6u32);
        let check_column = gtk::TreeViewColumn::new();
        check_column.set_sizing(gtk::TreeViewColumnSizing::Fixed);
        check_column.set_fixed_width(34);
        gtk::prelude::TreeViewColumnExt::pack_start(&check_column, &check_renderer, false);
        gtk::prelude::TreeViewColumnExt::add_attribute(&check_column, &check_renderer, "active", 0);
        tree.append_column(&check_column);

        let name_column = gtk::TreeViewColumn::new();
        name_column.set_expand(true);
        name_column.set_resizable(true);
        let icon_renderer = gtk::CellRendererPixbuf::new();
        icon_renderer.set_property("xpad", 4u32);
        icon_renderer.set_property("ypad", 5u32);
        let name_renderer = gtk::CellRendererText::new();
        name_renderer.set_property("ellipsize", pango::EllipsizeMode::End);
        name_renderer.set_property("xpad", 4u32);
        name_renderer.set_property("ypad", 7u32);
        gtk::prelude::TreeViewColumnExt::pack_start(&name_column, &icon_renderer, false);
        gtk::prelude::TreeViewColumnExt::add_attribute(&name_column, &icon_renderer, "pixbuf", 1);
        gtk::prelude::TreeViewColumnExt::pack_start(&name_column, &name_renderer, true);
        gtk::prelude::TreeViewColumnExt::add_attribute(&name_column, &name_renderer, "text", 2);
        tree.append_column(&name_column);

        let size_column = gtk::TreeViewColumn::new();
        size_column.set_sizing(gtk::TreeViewColumnSizing::Fixed);
        size_column.set_fixed_width(78);
        let size_renderer = gtk::CellRendererText::new();
        size_renderer.set_property("xalign", 1.0_f32);
        size_renderer.set_property("xpad", 8u32);
        size_renderer.set_property("ypad", 7u32);
        gtk::prelude::TreeViewColumnExt::pack_start(&size_column, &size_renderer, true);
        gtk::prelude::TreeViewColumnExt::add_attribute(&size_column, &size_renderer, "text", 3);
        tree.append_column(&size_column);

        let scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        scroll.set_vexpand(true);
        scroll.add(&tree);

        let status = gtk::Label::new(Some(""));
        status.set_xalign(0.0);
        ui::class(&status, "file-status");
        status.set_ellipsize(pango::EllipsizeMode::End);
        status.set_max_width_chars(44);

        root.pack_start(&path_bar, false, false, 0);
        root.pack_start(&path_entry, false, false, 0);
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        toolbar.pack_start(&tools_scroll, true, true, 0);
        if let Some(toggle) = &follow_button {
            toolbar.pack_end(toggle, false, false, 0);
        }
        root.pack_start(&toolbar, false, false, 0);
        if follow_available {
            root.pack_start(&follow_hint, false, false, 0);
        }
        root.pack_start(&columns, false, false, 0);
        root.pack_start(&banner, false, false, 0);
        root.pack_start(&scroll, true, true, 0);
        root.pack_start(&status, false, false, 0);

        // GTK 3's channel wakes the main context when a worker has a result.
        #[allow(deprecated)]
        let (sender, receiver) = glib::MainContext::channel::<Msg>(glib::Priority::DEFAULT_IDLE);
        let browser = Rc::new(Self {
            window: window.clone(),
            backend,
            is_local,
            handle,
            sender,
            root,
            crumbs,
            path_entry,
            up,
            refresh,
            eye,
            bookmark,
            tree,
            store,
            banner,
            status,
            search,
            hidden,
            mkdir,
            rename,
            delete,
            open,
            upload,
            upload_folder,
            download,
            new_file,
            edit_file,
            actions,
            followed_path: RefCell::new(None),
            follow_generation: Cell::new(0),
            follow_probe_at: Cell::new(None),
            follow_probe_pending: Cell::new(false),
            follow_button,
            follow_hint,
            select_all,
            check_renderer,
            name_header,
            size_header,
            ignore_selection: Cell::new(false),
            current: RefCell::new(start),
            entries: RefCell::new(Vec::new()),
            visible: RefCell::new(Vec::new()),
            show_hidden: Cell::new(show_hidden),
            sort_mode: Cell::new(SortMode::Name),
            filter: RefCell::new(String::new()),
            seq: Cell::new(0),
            busy: Cell::new(false),
            listed: Cell::new(false),
        });
        Self::wire(&browser);
        let weak = Rc::downgrade(&browser);
        receiver.attach(None, move |message| match weak.upgrade() {
            Some(browser) => {
                browser.handle_msg(message);
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
        browser.start();
        browser
    }

    fn wire(browser: &Rc<Self>) {
        wire_click(&browser.up, browser, |browser| {
            browser.go_up();
        });
        wire_click(&browser.refresh, browser, |browser| {
            browser.reload();
        });
        {
            let weak = Rc::downgrade(browser);
            browser.path_entry.connect_activate(move |entry| {
                if let Some(browser) = weak.upgrade() {
                    browser.navigate_from_entry(&entry.text());
                }
            });
        }
        {
            let weak = Rc::downgrade(browser);
            browser.hidden.connect_toggled(move |check| {
                if let Some(browser) = weak.upgrade() {
                    browser.show_hidden.set(check.is_active());
                    if check.is_active() {
                        ui::class(&browser.eye, "active");
                    } else {
                        browser.eye.style_context().remove_class("active");
                    }
                    browser.render();
                }
            });
        }
        {
            let weak = Rc::downgrade(browser);
            browser.search.connect_search_changed(move |entry| {
                if let Some(browser) = weak.upgrade() {
                    *browser.filter.borrow_mut() = entry.text().to_string();
                    browser.render();
                }
            });
        }
        {
            let weak = Rc::downgrade(browser);
            browser.tree.connect_row_activated(move |_, path, _| {
                if let Some(index) = path.indices().first().copied() {
                    if index >= 0 {
                        if let Some(browser) = weak.upgrade() {
                            browser.activate_index(index as usize);
                        }
                    }
                }
            });
        }
        {
            let weak = Rc::downgrade(browser);
            browser.check_renderer.connect_toggled(move |_, path| {
                if let Some(browser) = weak.upgrade()
                    && let Some(iter) = browser.store.iter(&path)
                {
                    let active = browser.tree.selection().iter_is_selected(&iter);
                    if !active {
                        browser.tree.selection().select_path(&path);
                    } else {
                        browser.tree.selection().unselect_path(&path);
                    }
                }
            });
        }
        {
            let weak = Rc::downgrade(browser);
            browser.tree.selection().connect_changed(move |_| {
                if let Some(browser) = weak.upgrade()
                    && !browser.ignore_selection.get()
                {
                    browser.sync_selection();
                }
            });
        }
        {
            let weak = Rc::downgrade(browser);
            browser.select_all.connect_toggled(move |check| {
                if let Some(browser) = weak.upgrade()
                    && !browser.ignore_selection.get()
                {
                    browser.select_all_rows(check.is_active());
                }
            });
        }
        {
            let weak = Rc::downgrade(browser);
            browser.name_header.connect_clicked(move |_| {
                if let Some(browser) = weak.upgrade() {
                    browser.set_sort_mode(SortMode::Name);
                }
            });
        }
        {
            let weak = Rc::downgrade(browser);
            browser.size_header.connect_clicked(move |_| {
                if let Some(browser) = weak.upgrade() {
                    browser.set_sort_mode(SortMode::Size);
                }
            });
        }
        {
            let weak = Rc::downgrade(browser);
            browser.eye.connect_clicked(move |_| {
                if let Some(browser) = weak.upgrade() {
                    browser.hidden.set_active(!browser.hidden.is_active());
                    if browser.hidden.is_active() {
                        ui::class(&browser.eye, "active");
                    } else {
                        browser.eye.style_context().remove_class("active");
                    }
                }
            });
        }
        {
            let weak = Rc::downgrade(browser);
            browser.bookmark.connect_clicked(move |_| {
                if let Some(browser) = weak.upgrade() {
                    let path = display_path(&browser.current.borrow());
                    gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD).set_text(&path);
                    browser.set_status("已复制当前路径", false);
                }
            });
        }
        if let Some(button) = &browser.follow_button {
            let weak = Rc::downgrade(browser);
            button.connect_toggled(move |button| {
                if let Some(browser) = weak.upgrade() {
                    browser.followed_path.take();
                    browser.invalidate_follow_probe();
                    browser.follow_probe_at.set(None);
                    if button.is_active() {
                        browser.show_follow_hint("正在读取终端当前目录…");
                    } else {
                        browser.follow_hint.hide();
                    }
                }
            });
        }
        wire_click(&browser.mkdir, browser, |browser| {
            browser.start_mkdir();
        });
        wire_click(&browser.rename, browser, |browser| {
            browser.start_rename();
        });
        wire_click(&browser.delete, browser, |browser| {
            browser.start_delete();
        });
        if let Some(button) = &browser.open {
            wire_click(button, browser, |browser| {
                browser.start_open();
            });
        }
        if let Some(button) = &browser.upload {
            wire_click(button, browser, |browser| {
                browser.start_upload();
            });
        }
        if let Some(button) = &browser.upload_folder {
            wire_click(button, browser, |browser| {
                if !browser.busy.get()
                    && let Some(folder) = choose_folder(&browser.window, "选择要上传的文件夹")
                {
                    let dir = browser.current.borrow().clone();
                    browser.prepare_upload(dir, vec![folder]);
                }
            });
        }
        if let Some(button) = &browser.download {
            wire_click(button, browser, |browser| {
                browser.start_download();
            });
        }
        if let Some(button) = &browser.new_file {
            wire_click(button, browser, |browser| {
                if let Some(name) = prompt_text(&browser.window, "新建文本文件", "文件名", "")
                {
                    let path = browser
                        .backend
                        .target_path(&browser.current.borrow(), &name);
                    match path {
                        Ok(path) => browser.edit_text(path, None),
                        Err(error) => browser.set_status(&error.to_string(), true),
                    }
                }
            });
        }
        if let Some(button) = &browser.edit_file {
            wire_click(button, browser, |browser| {
                let selected = browser.selected();
                if let [entry] = selected.as_slice() {
                    browser.open_text(entry);
                } else {
                    browser.set_status("请选择一个文本文件", true);
                }
            });
        }
    }

    fn widget(&self) -> &gtk::Box {
        &self.root
    }

    fn start(self: &Rc<Self>) {
        self.update_file_actions();
        self.update_path_ui();
        self.reload();
    }

    fn reload(&self) {
        if self.busy.get() {
            return;
        }
        self.listed.set(false);
        self.update_file_actions();
        let seq = self.seq.get().wrapping_add(1);
        self.seq.set(seq);
        self.clear_banner();
        self.set_status("正在读取…", false);
        let backend = self.backend.clone();
        let dir = self.current.borrow().clone();
        let sender = self.sender.clone();
        self.handle.spawn(async move {
            let result = backend.list(&dir).await;
            let _ = sender.send(Msg::Loaded { seq, result });
        });
    }

    fn apply_loaded(self: &Rc<Self>, seq: u64, result: Result<(PathBuf, Vec<Entry>), FileError>) {
        if seq != self.seq.get() {
            return;
        }
        match result {
            Ok((path, entries)) => {
                if path != *self.current.borrow() {
                    self.current.replace(path);
                    self.update_path_ui();
                }
                self.listed.set(true);
                self.update_file_actions();
                let count = entries.len();
                self.entries.replace(entries);
                self.clear_banner();
                self.render();
                if count == 0 {
                    self.set_status("空目录", false);
                } else {
                    self.set_status(&format!("{count} 项"), false);
                }
            }
            Err(error) => {
                self.entries.borrow_mut().clear();
                self.visible.borrow_mut().clear();
                self.store.clear();
                let text = error.to_string();
                self.show_banner(&text);
                self.set_status(&text, true);
            }
        }
    }

    fn render(&self) {
        let filter = self.filter.borrow().to_lowercase();
        let hidden = self.show_hidden.get();
        let mode = self.sort_mode.get();
        let entries = self.entries.borrow();
        let mut visible: Vec<_> = entries
            .iter()
            .filter(|entry| hidden || !entry.name.starts_with('.'))
            .filter_map(|entry| {
                let folded = entry.name.to_lowercase();
                (filter.is_empty() || folded.contains(&filter)).then_some((entry, folded))
            })
            .collect();
        visible.sort_unstable_by(|(left, left_name), (right, right_name)| {
            right
                .is_dir
                .cmp(&left.is_dir)
                .then_with(|| match mode {
                    SortMode::Name => Ordering::Equal,
                    SortMode::Size => left.size.cmp(&right.size),
                })
                .then_with(|| left_name.cmp(right_name))
                .then_with(|| left.name.cmp(&right.name))
        });
        self.ignore_selection.set(true);
        self.store.clear();
        let folder = ui::lucide_pixbuf("folder", 16, ui::Ink::Accent).unwrap_or_else(empty_icon);
        let file = ui::lucide_pixbuf("file", 16, ui::Ink::Muted).unwrap_or_else(empty_icon);
        for (entry, _) in &visible {
            let size = if entry.is_dir {
                "-".to_string()
            } else {
                human_size(entry.size)
            };
            let icon = if entry.is_dir { &folder } else { &file };
            self.store.insert_with_values(
                None,
                &[(0, &false), (1, icon), (2, &entry.name), (3, &size)],
            );
        }
        let count = visible.len();
        let mut rows = self.visible.borrow_mut();
        rows.clear();
        rows.extend(visible.into_iter().map(|(entry, _)| entry.clone()));
        self.select_all.set_active(false);
        self.select_all.set_inconsistent(false);
        self.ignore_selection.set(false);
        if !filter.is_empty() {
            self.set_status(&format!("{count} 项匹配"), false);
        }
    }

    fn set_sort_mode(&self, mode: SortMode) {
        self.sort_mode.set(mode);
        match mode {
            SortMode::Name => {
                self.name_header.set_label("名称 ↑");
                self.size_header.set_label("大小 ⇅");
            }
            SortMode::Size => {
                self.name_header.set_label("名称 ⇅");
                self.size_header.set_label("大小 ↑");
            }
        }
        self.render();
    }

    fn sync_selection(&self) {
        let selected = self.tree.selection();
        let count = selected.count_selected_rows();
        self.ignore_selection.set(true);
        if let Some(mut iter) = self.store.iter_first() {
            loop {
                let active = selected.iter_is_selected(&iter);
                if self.store.value(&iter, 0).get::<bool>().unwrap_or_default() != active {
                    self.store.set_value(&iter, 0, &glib::Value::from(active));
                }
                if !self.store.iter_next(&mut iter) {
                    break;
                }
            }
        }
        let total = self.store.iter_n_children(None);
        self.select_all.set_inconsistent(count > 0 && count < total);
        self.select_all.set_active(total > 0 && count == total);
        self.ignore_selection.set(false);
    }

    fn select_all_rows(&self, active: bool) {
        if active {
            self.tree.selection().select_all();
        } else {
            self.tree.selection().unselect_all();
        }
    }

    fn update_path_ui(self: &Rc<Self>) {
        let display = display_path(&self.current.borrow());
        self.path_entry.set_text(&display);
        self.rebuild_crumbs();
    }

    fn rebuild_crumbs(self: &Rc<Self>) {
        for child in self.crumbs.children() {
            self.crumbs.remove(&child);
        }
        let path = self.current.borrow().clone();
        let mut segments: Vec<(String, PathBuf)> = Vec::new();
        let text = path.to_string_lossy();
        if !self.is_local && text.starts_with('/') {
            let mut accumulated = String::from("/");
            segments.push(("/".into(), PathBuf::from(&accumulated)));
            for part in text.split('/').filter(|part| !part.is_empty()) {
                if accumulated != "/" {
                    accumulated.push('/');
                }
                accumulated.push_str(part);
                segments.push((part.into(), PathBuf::from(&accumulated)));
            }
        } else if self.is_local && path.is_absolute() {
            let mut accumulated = PathBuf::new();
            for component in path.components() {
                accumulated.push(component.as_os_str());
                match component {
                    Component::RootDir => {
                        segments.push((display_path(&accumulated), accumulated.clone()))
                    }
                    Component::Normal(part) => {
                        segments.push((part.to_string_lossy().into_owned(), accumulated.clone()))
                    }
                    _ => (),
                }
            }
        } else {
            let label = if path.as_os_str().is_empty() {
                ".".to_string()
            } else {
                path.to_string_lossy().into_owned()
            };
            segments.push((label, path));
        }
        let last = segments.len().saturating_sub(1);
        for (index, (label, target)) in segments.into_iter().enumerate() {
            if index > 0 {
                self.crumbs
                    .pack_start(&ui::text("›", "path-sep"), false, false, 0);
            }
            let button = gtk::Button::with_label(&label);
            button.set_focus_on_click(false);
            button.set_relief(gtk::ReliefStyle::None);
            ui::class(&button, "crumb");
            if index == last {
                ui::class(&button, "crumb-current");
            }
            button.set_tooltip_text(Some(&display_path(&target)));
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(browser) = weak.upgrade() {
                    browser.navigate(target.clone());
                }
            });
            self.crumbs.pack_start(&button, false, false, 0);
        }
        self.crumbs.show_all();
    }

    fn navigate(self: &Rc<Self>, path: PathBuf) {
        if self.busy.get() {
            return;
        }
        if path.as_path() == self.current.borrow().as_path() {
            self.reload();
            return;
        }
        self.current.replace(path);
        self.tree.selection().unselect_all();
        self.update_path_ui();
        self.reload();
    }

    fn go_up(self: &Rc<Self>) {
        let current = self.current.borrow().clone();
        if let Some(parent) = current.parent() {
            let parent = if self.is_local {
                normalize_path(parent)
            } else if parent.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                parent.to_path_buf()
            };
            if parent.as_path() != current.as_path() {
                self.navigate(parent);
            }
        }
    }

    fn navigate_from_entry(self: &Rc<Self>, raw: &str) {
        if raw.is_empty() {
            return;
        }
        if !self.is_local {
            if raw == "~" {
                self.navigate(PathBuf::from("."));
                return;
            }
            let next = if let Some(path) = raw.strip_prefix("~/") {
                PathBuf::from(path.trim_start_matches('/'))
            } else if raw.starts_with('/') {
                PathBuf::from(raw)
            } else {
                let current = self.current.borrow();
                let dir = current.to_string_lossy();
                PathBuf::from(format!("{}/{raw}", dir.trim_end_matches('/')))
            };
            self.navigate(next);
            return;
        }
        let candidate = expand_home(raw);
        let next = if candidate.is_absolute() {
            candidate
        } else {
            self.current.borrow().join(candidate)
        };
        self.navigate(next);
    }

    fn activate_index(self: &Rc<Self>, index: usize) {
        if self.busy.get() || !self.listed.get() {
            return;
        }
        let Some(entry) = self.visible.borrow().get(index).cloned() else {
            return;
        };
        if entry.is_dir {
            self.navigate(entry.path);
        } else if self.is_local {
            match file_backend::open_local(&entry.path) {
                Ok(()) => self.set_status(&format!("已打开 {}", entry.name), false),
                Err(error) => self.set_status(&error.to_string(), true),
            }
        } else if self.backend.supports_editor() {
            self.open_text(&entry);
        } else {
            self.set_status("请选择下载以打开远程文件", false);
        }
    }

    fn open_text(self: &Rc<Self>, entry: &Entry) {
        if entry.is_dir || entry.is_symlink || entry.size > file_backend::TEXT_LIMIT {
            self.set_status("只能编辑不超过 1 MiB 的 UTF-8 普通文件", true);
            return;
        }
        self.begin_op("正在读取文本…");
        let backend = self.backend.clone();
        let sender = self.sender.clone();
        let path = entry.path.clone();
        self.handle.spawn(async move {
            let result = backend.read_text(&path).await;
            let _ = sender.send(Msg::EditLoaded { path, result });
        });
    }

    fn edit_text(self: &Rc<Self>, path: PathBuf, original: Option<String>) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let dialog = ui::dialogue(
            &format!("编辑 {name}"),
            &self.window,
            &[
                ("取消", gtk::ResponseType::Cancel),
                ("保存", gtk::ResponseType::Accept),
            ],
        );
        dialog.set_default_size(680, 500);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 10);
        ui::bounds(&body, 16, 20, 16);
        let editor = gtk::TextView::new();
        editor.set_monospace(true);
        let buffer = editor.buffer().expect("file editor buffer");
        buffer.set_text(original.as_deref().unwrap_or_default());
        let scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        scroll.add(&editor);
        ui::class(&scroll, "notes-field");
        body.pack_start(&ui::narrow(&display_path(&path), "muted"), false, false, 0);
        body.pack_start(&scroll, true, true, 0);
        dialog.content_area().pack_start(&body, true, true, 0);
        dialog.show_all();
        editor.grab_focus();
        let response = dialog.run();
        let text = buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), true)
            .unwrap_or_default()
            .to_string();
        ui::dismiss(&dialog);
        if response != gtk::ResponseType::Accept || original.as_deref() == Some(text.as_str()) {
            self.set_status("没有保存更改", false);
            return;
        }
        self.begin_op("正在保存文本…");
        let backend = self.backend.clone();
        let sender = self.sender.clone();
        self.handle.spawn(async move {
            let (text, error) = match backend.save_text(&path, original.as_deref(), &text).await {
                Ok(()) => ("文件已保存".into(), false),
                Err(error) => (error.to_string(), true),
            };
            let _ = sender.send(Msg::OpDone {
                text,
                error,
                reload: !error,
            });
        });
    }

    fn selected(&self) -> Vec<Entry> {
        let (rows, _) = self.tree.selection().selected_rows();
        let visible = self.visible.borrow();
        rows.iter()
            .filter_map(|row| row.indices().first().copied())
            .filter(|index| *index >= 0)
            .filter_map(|index| visible.get(index as usize).cloned())
            .collect()
    }

    fn start_mkdir(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let Some(name) = prompt_text(&self.window, "新建文件夹", "输入文件夹名称", "")
        else {
            return;
        };
        if let Err(error) = file_backend::validate_name(&name) {
            self.set_status(&error.to_string(), true);
            return;
        }
        self.begin_op("正在创建文件夹…");
        let backend = self.backend.clone();
        let dir = self.current.borrow().clone();
        let sender = self.sender.clone();
        self.handle.spawn(async move {
            let result = backend.mkdir(&dir, &name).await;
            let (text, error) = match result {
                Ok(()) => (format!("已创建 {name}"), false),
                Err(error) => (error.to_string(), true),
            };
            let _ = sender.send(Msg::OpDone {
                text,
                error,
                reload: true,
            });
        });
    }

    fn start_rename(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let selected = self.selected();
        if selected.len() != 1 {
            self.set_status("请选择一个项目进行重命名", true);
            return;
        }
        let entry = selected[0].clone();
        let Some(name) = prompt_text(&self.window, "重命名", "输入新的名称", &entry.name)
        else {
            return;
        };
        let name = name.trim().to_string();
        if name == entry.name {
            return;
        }
        if let Err(error) = file_backend::validate_name(&name) {
            self.set_status(&error.to_string(), true);
            return;
        }
        let dir = self.current.borrow().clone();
        self.run_rename(dir, entry.path, name, false);
    }

    fn run_rename(self: &Rc<Self>, dir: PathBuf, from: PathBuf, name: String, overwrite: bool) {
        self.begin_op(if overwrite {
            "正在覆盖并重命名…"
        } else {
            "正在重命名…"
        });
        let backend = self.backend.clone();
        let sender = self.sender.clone();
        self.handle.spawn(async move {
            let result = backend.rename(&dir, &from, &name, overwrite).await;
            let message = match result {
                Ok(()) => Msg::OpDone {
                    text: format!("已重命名为 {name}"),
                    error: false,
                    reload: true,
                },
                Err(FileError::Conflict(_)) if !overwrite => {
                    Msg::RenameConflict { dir, from, name }
                }
                Err(error) => Msg::OpDone {
                    text: error.to_string(),
                    error: true,
                    reload: false,
                },
            };
            let _ = sender.send(message);
        });
    }

    fn start_delete(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let selected = self.selected();
        if selected.is_empty() {
            self.set_status("请选择要删除的项目", true);
            return;
        }
        let mut names: Vec<String> = selected
            .iter()
            .take(10)
            .map(|entry| {
                if entry.is_dir {
                    format!("{}/（含内容）", entry.name)
                } else {
                    entry.name.clone()
                }
            })
            .collect();
        if selected.len() > names.len() {
            names.push(format!("…以及另外 {} 项", selected.len() - names.len()));
        }
        let body = format!("{}\n\n此操作不可撤销。", names.join("\n"));
        if !ui::confirm(
            &self.window,
            &format!("删除 {} 个项目？", selected.len()),
            &body,
        ) {
            return;
        }
        self.begin_op(&format!("正在删除 {} 个项目…", selected.len()));
        let backend = self.backend.clone();
        let dir = self.current.borrow().clone();
        let sender = self.sender.clone();
        self.handle.spawn(async move {
            let total = selected.len();
            let mut removed = 0usize;
            let mut first_error: Option<String> = None;
            for entry in selected {
                match backend.remove(&dir, &entry).await {
                    Ok(()) => removed += 1,
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error.to_string());
                        }
                    }
                }
            }
            let (text, error) = match first_error {
                None => (format!("已删除 {removed} 个项目"), false),
                Some(error) => (
                    format!("已删除 {removed}/{total} 个项目，失败：{error}"),
                    true,
                ),
            };
            let _ = sender.send(Msg::OpDone {
                text,
                error,
                reload: true,
            });
        });
    }

    fn start_open(self: &Rc<Self>) {
        let selected = self.selected();
        if selected.len() != 1 {
            self.set_status("请选择一个项目", true);
            return;
        }
        let entry = selected[0].clone();
        if entry.is_dir {
            self.navigate(entry.path);
        } else {
            match file_backend::open_local(&entry.path) {
                Ok(()) => self.set_status(&format!("已打开 {}", entry.name), false),
                Err(error) => self.set_status(&error.to_string(), true),
            }
        }
    }

    fn start_upload(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let files = choose_files(&self.window);
        if files.is_empty() {
            return;
        }
        let dir = self.current.borrow().clone();
        self.prepare_upload(dir, files);
    }

    fn prepare_upload(self: &Rc<Self>, dir: PathBuf, files: Vec<PathBuf>) {
        self.begin_op(&format!("正在检查 {} 个文件…", files.len()));
        let backend = self.backend.clone();
        let sender = self.sender.clone();
        self.handle.spawn(async move {
            let mut conflicts = Vec::new();
            for file in &files {
                let Some(name) = file.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let Ok(target) = backend.target_path(&dir, name) else {
                    continue;
                };
                match backend.exists(&target).await {
                    Ok(true) => conflicts.push(name.to_string()),
                    Ok(false) => {}
                    Err(error) => {
                        let _ = sender.send(Msg::OpDone {
                            text: error.to_string(),
                            error: true,
                            reload: false,
                        });
                        return;
                    }
                }
            }
            let _ = sender.send(Msg::UploadChecked {
                dir,
                files,
                conflicts,
            });
        });
    }

    fn run_upload(self: &Rc<Self>, dir: PathBuf, files: Vec<PathBuf>, confirmed: Vec<String>) {
        self.begin_op(&format!("正在上传 {} 项…", files.len()));
        let backend = self.backend.clone();
        let sender = self.sender.clone();
        self.handle.spawn(async move {
            let total = files.len();
            let mut uploaded = 0usize;
            let mut first_error: Option<String> = None;
            for file in files {
                let label = file
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| file.display().to_string());
                match backend
                    .upload(&file, &dir, confirmed.contains(&label))
                    .await
                {
                    Ok(()) => uploaded += 1,
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(format!("{label}: {error}"));
                        }
                    }
                }
            }
            let (text, error) = match first_error {
                None => (format!("已上传 {uploaded}/{total} 个文件"), false),
                Some(error) => (
                    format!("已上传 {uploaded}/{total} 个文件，失败：{error}"),
                    true,
                ),
            };
            let _ = sender.send(Msg::OpDone {
                text,
                error,
                reload: true,
            });
        });
    }

    fn start_download(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let selected = self.selected();
        if selected.is_empty() {
            self.set_status("请选择要下载的文件", true);
            return;
        }
        if !self.backend.supports_folders() && selected.iter().any(|entry| entry.is_dir) {
            self.set_status("FTP 下载请选择文件。SFTP 支持文件夹下载。", true);
            return;
        }
        let Some(dir) = choose_folder(&self.window, "选择下载目录") else {
            return;
        };
        self.prepare_download(dir, selected);
    }

    fn prepare_download(self: &Rc<Self>, dir: PathBuf, files: Vec<Entry>) {
        self.begin_op("正在检查本机目标…");
        let sender = self.sender.clone();
        self.handle.spawn(async move {
            let mut conflicts = Vec::new();
            for entry in &files {
                let Some(name) = entry.path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let Ok(target) = file_backend::child_path(&dir, name) else {
                    continue;
                };
                if tokio::fs::symlink_metadata(&target).await.is_ok() {
                    conflicts.push(name.to_string());
                }
            }
            let _ = sender.send(Msg::DownloadChecked {
                dir,
                files,
                conflicts,
            });
        });
    }

    fn run_download(self: &Rc<Self>, dir: PathBuf, files: Vec<Entry>, confirmed: Vec<String>) {
        self.begin_op(&format!("正在下载 {} 项…", files.len()));
        let backend = self.backend.clone();
        let sender = self.sender.clone();
        self.handle.spawn(async move {
            let total = files.len();
            let mut downloaded = 0usize;
            let mut first_error: Option<String> = None;
            for entry in files {
                match backend
                    .download(&entry.path, &dir, confirmed.contains(&entry.name))
                    .await
                {
                    Ok(_) => downloaded += 1,
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(format!("{}: {error}", entry.name));
                        }
                    }
                }
            }
            let (text, error) = match first_error {
                None => (format!("已下载 {downloaded}/{total} 项"), false),
                Some(error) => (
                    format!("已下载 {downloaded}/{total} 项，失败：{error}"),
                    true,
                ),
            };
            let _ = sender.send(Msg::OpDone {
                text,
                error,
                reload: false,
            });
        });
    }

    fn begin_op(&self, text: &str) {
        self.set_busy(true);
        self.clear_banner();
        self.set_status(text, false);
    }

    fn set_busy(&self, busy: bool) {
        self.busy.set(busy);
        self.update_file_actions();
        self.path_entry.set_sensitive(!busy);
        self.up.set_sensitive(!busy);
        self.refresh.set_sensitive(!busy);
    }

    fn update_file_actions(&self) {
        let enabled = self.listed.get() && !self.busy.get();
        for button in &self.actions {
            button.set_sensitive(enabled);
        }
    }

    fn set_status(&self, text: &str, error: bool) {
        self.status.set_text(text);
        self.status.set_tooltip_text(Some(text));
        let context = self.status.style_context();
        if error {
            context.add_class("danger");
        } else {
            context.remove_class("danger");
        }
    }

    fn invalidate_follow_probe(&self) {
        self.follow_generation
            .set(self.follow_generation.get().wrapping_add(1));
    }

    fn follow_enabled(&self) -> bool {
        self.root.is_mapped()
            && self
                .follow_button
                .as_ref()
                .is_some_and(|button| button.is_active())
    }

    fn can_follow(&self) -> bool {
        self.follow_enabled()
            && !self.busy.get()
            && !(self.path_entry.has_focus()
                && self.path_entry.text().as_str() != self.current.borrow().to_string_lossy())
    }

    fn follow_path(self: &Rc<Self>, path: PathBuf) {
        self.follow_hint.hide();
        // Do not repeatedly reload a directory the terminal has not changed,
        // even when its last listing failed or resolved to a canonical path.
        if self.followed_path.borrow().as_ref() != Some(&path) {
            self.followed_path.replace(Some(path.clone()));
            if path != *self.current.borrow() {
                self.navigate(path);
            }
        }
    }

    fn show_follow_hint(&self, text: &str) {
        if self.follow_button.is_none() {
            return;
        }
        self.follow_hint.set_text(text);
        self.follow_hint.show();
    }

    fn show_banner(&self, text: &str) {
        self.banner.set_text(text);
        self.banner.show();
    }

    fn clear_banner(&self) {
        self.banner.set_text("");
        self.banner.hide();
    }

    fn handle_msg(self: &Rc<Self>, message: Msg) {
        match message {
            Msg::Loaded { seq, result } => self.apply_loaded(seq, result),
            Msg::EditLoaded { path, result } => {
                self.set_busy(false);
                match result {
                    Ok(text) => self.edit_text(path, Some(text)),
                    Err(error) => {
                        self.set_status(&error.to_string(), true);
                        self.show_banner(&error.to_string());
                    }
                }
            }
            Msg::OpDone {
                text,
                error,
                reload,
            } => {
                self.set_busy(false);
                self.set_status(&text, error);
                if error {
                    self.show_banner(&text);
                } else {
                    self.clear_banner();
                }
                if reload && !error {
                    self.reload();
                }
            }
            Msg::UploadChecked {
                dir,
                files,
                conflicts,
            } => {
                self.set_busy(false);
                if conflicts.is_empty() {
                    self.run_upload(dir, files, Vec::new());
                    return;
                }
                let preview: Vec<&str> = conflicts.iter().take(8).map(String::as_str).collect();
                let mut body = preview.join("\n");
                if conflicts.len() > preview.len() {
                    body.push_str(&format!(
                        "\n…以及另外 {} 项",
                        conflicts.len() - preview.len()
                    ));
                }
                if ui::confirm(
                    &self.window,
                    &format!("{} 个同名文件已存在，是否覆盖？", conflicts.len()),
                    &body,
                ) {
                    self.run_upload(dir, files, conflicts);
                } else {
                    self.set_status("已取消上传", false);
                }
            }
            Msg::DownloadChecked {
                dir,
                files,
                conflicts,
            } => {
                self.set_busy(false);
                if conflicts.is_empty() {
                    self.run_download(dir, files, Vec::new());
                    return;
                }
                let preview: Vec<&str> = conflicts.iter().take(8).map(String::as_str).collect();
                let mut body = preview.join("\n");
                if conflicts.len() > preview.len() {
                    body.push_str(&format!(
                        "\n…以及另外 {} 项",
                        conflicts.len() - preview.len()
                    ));
                }
                if ui::confirm(
                    &self.window,
                    &format!("{} 个同名文件已存在，是否覆盖？", conflicts.len()),
                    &body,
                ) {
                    self.run_download(dir, files, conflicts);
                } else {
                    self.set_status("已取消下载", false);
                }
            }
            Msg::RenameConflict { dir, from, name } => {
                self.set_busy(false);
                if ui::confirm(
                    &self.window,
                    "目标名称已存在",
                    &format!("“{name}” 已存在，是否覆盖？"),
                ) {
                    self.run_rename(dir, from, name, true);
                } else {
                    self.set_status("已取消重命名", false);
                }
            }
        }
    }
}

/// The file pane. It owns the tokio runtime used by both browsers, so dropping the pane
/// cancels outstanding work and kills any SFTP child through `kill_on_drop`.
pub struct Files {
    root: gtk::Box,
    local: Rc<Browser>,
    remote: Option<Rc<Browser>>,
    _runtime: FileRuntime,
}

/// A single-threaded tokio runtime driven by its own OS thread.
///
/// Tokio's `rt-multi-thread` feature is not part of the crate's dependency set, so the
/// runtime is parked on a thread in `block_on`. The duplex pair is a shutdown latch: when
/// the pane drops its writer, the parked read sees EOF and the thread drops the runtime,
/// cancelling every outstanding file task deterministically.
struct FileRuntime {
    handle: Handle,
    _shutdown: tokio::io::DuplexStream,
}

impl FileRuntime {
    fn new() -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let handle = runtime.handle().clone();
        let (mut shutdown, writer) = tokio::io::duplex(1);
        std::thread::Builder::new()
            .name("misaki-files".into())
            .spawn(move || {
                runtime.block_on(async move {
                    let mut byte = [0u8; 1];
                    let _ = shutdown.read(&mut byte).await;
                });
            })?;
        Ok(Self {
            handle,
            _shutdown: writer,
        })
    }
}

impl Files {
    pub fn new(
        window: &gtk::ApplicationWindow,
        endpoint: Endpoint,
        local: PathBuf,
        remote: String,
        show_hidden: bool,
        follow_available: bool,
    ) -> Self {
        let runtime = FileRuntime::new().expect("failed to start file browser runtime");
        let handle = runtime.handle.clone();

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        ui::class(&root, "tool-panel");
        let subtitle = if matches!(&endpoint, Endpoint::Local) {
            "本机文件系统"
        } else {
            "远程与本机文件传输"
        };
        let (header, _) = ui::panel_header("folder", "文件管理", subtitle);
        ui::bounds(&header, 10, 12, 2);
        let close = ui::lucide_button("x", "关闭工具面板");
        close.set_action_name(Some("win.close-dock"));
        header.pack_end(&close, false, false, 0);
        root.pack_start(&header, false, false, 0);
        let notebook = gtk::Notebook::new();
        notebook.set_vexpand(true);
        notebook.set_scrollable(true);
        ui::class(&notebook, "files-notebook");
        root.pack_start(&notebook, true, true, 0);
        let local_start = if local.as_os_str().is_empty() {
            crate::model::home_dir()
        } else {
            local
        };
        let local = Browser::new(
            window,
            FileBackend::local(),
            local_start,
            show_hidden,
            handle.clone(),
            true,
            false,
        );
        notebook.append_page(local.widget(), Some(&tab_label("本机")));

        let remote_follow = follow_available && !matches!(&endpoint, Endpoint::Local);
        let remote = match endpoint {
            Endpoint::Local => None,
            endpoint => {
                let backend = FileBackend::new(&endpoint);
                let path = remote.strip_prefix("~/").unwrap_or(&remote);
                let start = if path.is_empty() || path == "~" {
                    PathBuf::from(".")
                } else {
                    PathBuf::from(path)
                };
                Some(Browser::new(
                    window,
                    backend,
                    start,
                    show_hidden,
                    handle,
                    false,
                    remote_follow,
                ))
            }
        };
        if let Some(browser) = &remote {
            notebook.append_page(browser.widget(), Some(&tab_label("远程")));
            // Select the initial page before attaching the pane. Changing it
            // during map can take focus away from the session's VTE widget.
            browser.widget().show();
            notebook.set_current_page(Some(1));
        }
        // A local session has no remote side; a single hidden tab bar keeps the pane compact.
        notebook.set_show_tabs(remote.is_some());
        root.show_all();

        Self {
            root,
            local,
            remote,
            _runtime: runtime,
        }
    }

    pub fn follow_remote_enabled(&self) -> bool {
        self.remote
            .as_ref()
            .is_some_and(|remote| remote.follow_enabled())
    }

    /// Follow OSC 7 when present; otherwise read the login shell's directory over the mux.
    pub fn follow_remote(&self, path: Option<PathBuf>, endpoint: &Endpoint) {
        let Some(remote) = &self.remote else {
            return;
        };
        if !remote.can_follow() {
            return;
        }
        if let Some(path) = path {
            if remote.follow_probe_pending.get() {
                remote.invalidate_follow_probe();
            }
            remote.follow_path(path);
            return;
        }

        let now = Instant::now();
        if remote.follow_probe_pending.get()
            || remote
                .follow_probe_at
                .get()
                .is_some_and(|at| now.duration_since(at) < FOLLOW_INTERVAL)
        {
            return;
        }
        remote.follow_probe_pending.set(true);
        remote.follow_probe_at.set(Some(now));
        let generation = remote.follow_generation.get();
        let weak = Rc::downgrade(remote);
        let endpoint = endpoint.clone();
        ui::background_work(
            move || transport::ssh_terminal_directory(&endpoint),
            move |result| {
                let Some(remote) = weak.upgrade() else {
                    return;
                };
                remote.follow_probe_pending.set(false);
                if remote.follow_generation.get() != generation || !remote.can_follow() {
                    return;
                }
                match result {
                    Ok(path) => remote.follow_path(path),
                    Err(_) => remote.show_follow_hint(FOLLOW_WAITING),
                }
            },
        );
    }

    /// Following never survives a tool or session change.
    pub fn reset_follow(&self) {
        let Some(remote) = &self.remote else {
            return;
        };
        remote.followed_path.take();
        remote.follow_hint.hide();
        if let Some(button) = &remote.follow_button {
            button.set_active(false);
        }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Re-read both visible roots. This is also the entry point used after the parent
    /// changes the pane's endpoint.
    pub fn refresh(&self) {
        self.local.reload();
        if let Some(remote) = &self.remote {
            remote.reload();
        }
    }
}

fn wire_click<F>(button: &gtk::Button, browser: &Rc<Browser>, action: F)
where
    F: Fn(&Rc<Browser>) + 'static,
{
    let weak = Rc::downgrade(browser);
    button.connect_clicked(move |_| {
        if let Some(browser) = weak.upgrade() {
            action(&browser);
        }
    });
}

fn empty_icon() -> gtk::gdk_pixbuf::Pixbuf {
    gtk::gdk_pixbuf::Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, true, 8, 16, 16)
        .expect("empty icon pixbuf")
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut output = PathBuf::new();
    let absolute = path.is_absolute();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => output.push(prefix.as_os_str()),
            Component::RootDir => output.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(output.components().next_back(), Some(Component::Normal(_))) {
                    output.pop();
                } else if !absolute {
                    output.push("..");
                }
            }
            Component::Normal(part) => output.push(part),
        }
    }
    if output.as_os_str().is_empty() {
        if absolute {
            PathBuf::from("/")
        } else {
            PathBuf::from(".")
        }
    } else {
        output
    }
}

fn expand_home(raw: &str) -> PathBuf {
    if raw == "~" {
        return crate::model::home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return crate::model::home_dir().join(rest);
    }
    PathBuf::from(raw)
}

fn tab_label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    ui::class(&label, "tab-chip");
    label
}

fn prompt_text(
    window: &gtk::ApplicationWindow,
    title: &str,
    heading: &str,
    initial: &str,
) -> Option<String> {
    let dialog = ui::dialogue(
        title,
        window,
        &[
            ("取消", gtk::ResponseType::Cancel),
            ("确定", gtk::ResponseType::Accept),
        ],
    );
    dialog.set_default_size(400, -1);
    dialog.set_resizable(false);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
    ui::bounds(&body, 18, 22, 18);
    let label = gtk::Label::new(Some(heading));
    label.set_xalign(0.0);
    ui::class(&label, "modal-label");
    let entry = gtk::Entry::new();
    entry.set_text(initial);
    entry.set_activates_default(true);
    entry.set_hexpand(true);
    body.pack_start(&label, false, false, 0);
    body.pack_start(&entry, false, false, 0);
    dialog.content_area().pack_start(&body, false, false, 0);
    dialog.show_all();
    let response = dialog.run();
    let value = entry.text().to_string();
    ui::dismiss(&dialog);
    if response == gtk::ResponseType::Accept {
        let value = value.trim().to_string();
        if value.is_empty() { None } else { Some(value) }
    } else {
        None
    }
}

fn choose_files(window: &gtk::ApplicationWindow) -> Vec<PathBuf> {
    let dialog = gtk::FileChooserNative::new(
        Some("选择要上传的文件"),
        Some(window),
        gtk::FileChooserAction::Open,
        Some("选择"),
        Some("取消"),
    );
    dialog.set_select_multiple(true);
    let files = if dialog.run() == gtk::ResponseType::Accept {
        dialog.filenames()
    } else {
        Vec::new()
    };
    dialog.destroy();
    files
}

fn choose_folder(window: &gtk::ApplicationWindow, title: &str) -> Option<PathBuf> {
    let dialog = gtk::FileChooserNative::new(
        Some(title),
        Some(window),
        gtk::FileChooserAction::SelectFolder,
        Some("选择"),
        Some("取消"),
    );
    let folder = if dialog.run() == gtk::ResponseType::Accept {
        dialog.filename()
    } else {
        None
    };
    dialog.destroy();
    folder
}

fn display_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{unc}");
        }
        if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            return stripped.to_owned();
        }
    }
    raw.into_owned()
}

#[cfg(all(test, windows))]
mod tests {
    use super::display_path;
    use std::path::Path;

    #[test]
    fn strips_windows_verbatim_prefix() {
        assert_eq!(
            display_path(Path::new(r"\\?\C:\Users\Misaki")),
            r"C:\Users\Misaki"
        );
        assert_eq!(display_path(Path::new(r"\\?\C:\")), r"C:\");
        assert_eq!(
            display_path(Path::new(r"\\?\UNC\server\share")),
            r"\\server\share"
        );
        assert_eq!(display_path(Path::new("/home/misaki")), "/home/misaki");
    }
}
