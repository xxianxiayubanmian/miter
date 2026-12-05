//! Shell history reader for the local host or the selected SSH session.
//!
//! Reads common bash, zsh and fish history files. Nothing is deleted or
//! rewritten here: the pane is a searchable, copyable view over the user's
//! existing history.

use super::{Tool, apply_when_mapped, heading, wire_refresh};
use crate::{
    model::home_dir,
    transport::{Endpoint, exec},
    ui,
};
use gtk::{gdk, prelude::*};
use std::{
    cell::{Cell, RefCell},
    fs,
    rc::Rc,
    time::Duration,
};

const HISTORY_CMD: &str = r#"for f in ~/.bash_history ~/.zsh_history ~/.local/share/fish/fish_history; do
  [ -r "$f" ] || continue
  printf '@@HISTORY:%s\n' "$f"
  tail -n 500 "$f" 2>/dev/null
done"#;
const EXEC_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Clone, Debug, PartialEq, Eq)]
struct HistoryEntry {
    command: String,
    source: String,
}

struct EntryRow {
    row: gtk::ListBoxRow,
    entry: HistoryEntry,
    haystack: String,
}

pub struct HistoryPane {
    endpoint: Endpoint,
    root: gtk::Box,
    list: gtk::ListBox,
    scrolled: gtk::ScrolledWindow,
    subtitle: gtk::Label,
    status: gtk::Label,
    filter: gtk::SearchEntry,
    entries: RefCell<Vec<EntryRow>>,
    busy: Cell<bool>,
}

impl HistoryPane {
    pub(super) fn new(endpoint: Endpoint) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
        ui::class(&root, "tool-panel");
        ui::bounds(&root, 10, 12, 10);
        let (header, subtitle, refresh_button) = heading(Tool::History, "读取 Shell 历史…");
        root.pack_start(&header, false, false, 0);
        let filter = gtk::SearchEntry::new();
        filter.set_placeholder_text(Some("搜索历史命令"));
        filter.set_width_chars(10);
        root.pack_start(&filter, false, false, 0);

        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        ui::class(&list, "tool-list");
        list.set_activate_on_single_click(false);
        let scrolled = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
        scrolled.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scrolled.set_vexpand(true);
        scrolled.set_hexpand(true);
        scrolled.add(&list);
        root.pack_start(&scrolled, true, true, 0);

        let status = ui::text("", "tool-secondary");
        status.set_line_wrap(true);
        status.set_no_show_all(true);
        root.pack_start(&status, false, false, 0);
        root.show_all();

        let pane = Rc::new(Self {
            endpoint,
            root,
            list,
            scrolled,
            subtitle,
            status,
            filter: filter.clone(),
            entries: RefCell::new(Vec::new()),
            busy: Cell::new(false),
        });
        let weak = Rc::downgrade(&pane);
        filter.connect_search_changed(move |filter| {
            if let Some(pane) = weak.upgrade() {
                pane.apply_filter(&filter.text());
            }
        });
        wire_refresh(&pane, &pane.root, &refresh_button, 30, Self::refresh);
        pane
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub(super) fn refresh(self: &Rc<Self>) {
        if !self.root.is_mapped() || self.busy.replace(true) {
            return;
        }
        self.subtitle.set_text("正在读取 Shell 历史…");
        let endpoint = self.endpoint.clone();
        let weak = Rc::downgrade(self);
        ui::background_work(
            move || match &endpoint {
                Endpoint::Local => Ok(parse_history(&local_history())),
                Endpoint::Ssh(_) => {
                    let output = exec(&endpoint, HISTORY_CMD, EXEC_TIMEOUT)?;
                    Ok(parse_history(&output))
                }
                Endpoint::Ftp(_) => Err(anyhow::anyhow!("FTP 会话不支持 Shell 历史")),
                Endpoint::Unavailable => Err(anyhow::anyhow!("当前会话不可用")),
            },
            move |result| {
                let Some(pane) = weak.upgrade() else {
                    return;
                };
                apply_when_mapped(&pane, &pane.root, result, Self::apply);
            },
        );
    }

    fn apply(self: &Rc<Self>, result: ui::TaskResult<Vec<HistoryEntry>>) {
        self.busy.set(false);
        match result {
            Ok(entries) => {
                let source = if matches!(self.endpoint, Endpoint::Ssh(_)) {
                    "远程"
                } else {
                    "本机"
                };
                self.subtitle
                    .set_text(&format!("{} 条 · {source}", entries.len()));
                self.set_status("", false);
                let changed = !self
                    .entries
                    .borrow()
                    .iter()
                    .map(|row| &row.entry)
                    .eq(&entries);
                if changed {
                    self.render(entries);
                }
            }
            Err(error) => {
                self.subtitle.set_text("读取失败");
                let detail: String = error.to_string().chars().take(220).collect();
                self.set_status(&detail, true);
            }
        }
    }

    fn render(&self, entries: Vec<HistoryEntry>) {
        let position = self.scrolled.vadjustment().value();
        self.clear();
        for entry in entries {
            let row = gtk::ListBoxRow::new();
            row.set_activatable(false);
            row.set_selectable(false);
            ui::class(&row, "history-row");
            let content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            ui::bounds(&content, 8, 10, 8);
            let text = gtk::Label::new(Some(&entry.command));
            ui::class(&text, "history-command");
            text.set_xalign(0.0);
            text.set_wrap(true);
            text.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            text.set_max_width_chars(46);
            text.set_hexpand(true);
            content.pack_start(&text, true, true, 0);
            let copy = ui::lucide_button("copy", "复制命令");
            let command = entry.command.clone();
            copy.connect_clicked(move |_| {
                gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD).set_text(&command);
            });
            content.pack_end(&copy, false, false, 0);
            row.add(&content);
            row.set_tooltip_text(Some(&format!("{} · {}", entry.source, entry.command)));
            self.list.add(&row);
            self.entries.borrow_mut().push(EntryRow {
                row,
                haystack: format!("{} {}", entry.command, entry.source).to_lowercase(),
                entry,
            });
        }
        self.list.show_all();
        self.apply_filter(&self.filter.text());
        if position > 0.0 {
            let adjustment = self.scrolled.vadjustment();
            gtk::glib::timeout_add_local_once(Duration::from_millis(20), move || {
                adjustment.set_value(position);
            });
        }
    }

    fn clear(&self) {
        for child in self.list.children() {
            self.list.remove(&child);
        }
        self.entries.borrow_mut().clear();
    }

    fn apply_filter(&self, keyword: &str) {
        let keyword = keyword.trim().to_lowercase();
        for entry in self.entries.borrow().iter() {
            entry
                .row
                .set_visible(keyword.is_empty() || entry.haystack.contains(&keyword));
        }
    }

    fn set_status(&self, text: &str, error: bool) {
        let context = self.status.style_context();
        context.remove_class("danger");
        if error {
            context.add_class("danger");
        }
        self.status.set_text(text);
        self.status.set_visible(!text.is_empty());
    }
}

fn local_history() -> String {
    let mut output = String::new();
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(home_dir);
    #[cfg(not(windows))]
    let home = home_dir();
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut paths = vec![
        home.join(".bash_history"),
        home.join(".zsh_history"),
        home.join(".local/share/fish/fish_history"),
    ];
    // PowerShell keeps an unformatted, one-command-per-line history file.
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        paths.push(
            std::path::PathBuf::from(appdata)
                .join("Microsoft/Windows/PowerShell/PSReadLine/ConsoleHost_history.txt"),
        );
    }
    for path in paths {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let start = bytes.len().saturating_sub(256 * 1024);
        let text = String::from_utf8_lossy(&bytes[start..]);
        output.push_str(&format!("@@HISTORY:{}\n", path.display()));
        output.push_str(&text);
        if !output.ends_with('\n') {
            output.push('\n');
        }
    }
    output
}

fn parse_history(source: &str) -> Vec<HistoryEntry> {
    let mut entries = Vec::new();
    let mut file = String::new();
    for line in source.lines() {
        if let Some(name) = line.strip_prefix("@@HISTORY:") {
            file = name.trim().to_string();
            continue;
        }
        let Some(command) = parse_history_line(line) else {
            continue;
        };
        if command.len() > 1000 {
            continue;
        }
        if entries
            .last()
            .is_some_and(|entry: &HistoryEntry| entry.command == command)
        {
            continue;
        }
        entries.push(HistoryEntry {
            command,
            source: file.clone(),
        });
    }
    entries.reverse();
    entries.truncate(800);
    entries
}

fn parse_history_line(line: &str) -> Option<String> {
    let line = line.trim_end();
    if line.trim().is_empty() || line.starts_with('#') {
        return None;
    }
    if let Some(rest) = line.strip_prefix("- cmd: ") {
        return Some(unescape_fish(rest.trim()));
    }
    if let Some(rest) = line.strip_prefix(": ") {
        if let Some((_, command)) = rest.split_once(';') {
            return non_empty(command);
        }
    }
    non_empty(line)
}

fn non_empty(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn unescape_fish(text: &str) -> String {
    text.replace("\\\\n", " ")
        .replace("\\n", " ")
        .replace("\\\\", "\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bash_zsh_and_fish_history() {
        let source = concat!(
            "@@HISTORY:/home/me/.bash_history\n",
            "ls\n",
            "printf 'ok\\n'\n",
            "@@HISTORY:/home/me/.zsh_history\n",
            ": 1700000000:0;git status\n",
            "@@HISTORY:/home/me/.local/share/fish/fish_history\n",
            "- cmd: docker ps -a\n",
            "- cmd: echo hello\\nworld\n",
        );
        let entries = parse_history(source);
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].command, "echo hello world");
        assert_eq!(entries[1].command, "docker ps -a");
        assert_eq!(entries[2].command, "git status");
        assert!(entries.iter().any(|entry| entry.command == "ls"));
    }

    #[test]
    fn skips_timestamps_and_duplicates() {
        let source = "@@HISTORY:h\n#1700000000\nls\nls\n\npwd\n";
        let entries = parse_history(source);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].command, "pwd");
        assert_eq!(entries[1].command, "ls");
    }
}
