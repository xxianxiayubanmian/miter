use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HighlightRule {
    pub keyword: String,
    pub color: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Appearance {
    #[serde(default)]
    pub wallpaper: String,
    #[serde(default = "default_opacity", alias = "wallpaperOpacity")]
    pub wallpaper_opacity: u8,
    #[serde(default = "default_font")]
    pub font: String,
    #[serde(default = "default_font_size", alias = "fontSize")]
    pub font_size: u16,
    #[serde(default = "default_scrollback")]
    pub scrollback: u32,
    #[serde(default, alias = "cursorBlink")]
    pub cursor_blink: bool,
    #[serde(default, alias = "cursorShape")]
    pub cursor_shape: String,
    #[serde(default)]
    pub light: bool,
    #[serde(default, alias = "highlightRules")]
    pub highlight_rules: Vec<HighlightRule>,
}

fn default_opacity() -> u8 {
    35
}
fn default_font() -> String {
    "Monospace".into()
}
fn default_font_size() -> u16 {
    if cfg!(windows) { 13 } else { 12 }
}
fn default_scrollback() -> u32 {
    10_000
}

impl Appearance {
    pub fn initial() -> Self {
        Self {
            wallpaper_opacity: default_opacity(),
            font: default_font(),
            font_size: default_font_size(),
            scrollback: default_scrollback(),
            light: true,
            ..Self::default()
        }
    }
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Bookmark {
    #[serde(alias = "_id")]
    pub id: String,
    #[serde(rename = "type", alias = "kind")]
    pub kind: String,
    pub title: String,
    pub description: String,
    pub host: String,
    #[serde(default, deserialize_with = "deserialize_port")]
    pub port: u16,
    #[serde(alias = "user")]
    pub username: String,
    pub password: String,
    pub private_key: String,
    pub private_key_path: String,
    pub passphrase: String,
    pub certificate: String,
    pub certificate_path: String,
    pub profile: String,
    pub start_directory: String,
    pub start_directory_local: String,
    pub exec_linux: String,
    pub exec_linux_args: Vec<String>,
    #[serde(deserialize_with = "deserialize_bookmark_proxy")]
    pub proxy: String,
    pub proxy_jump: String,
    pub proxy_command: String,
    pub use_ssh_agent: Option<bool>,
    pub enable_ssh: Option<bool>,
    pub enable_sftp: Option<bool>,
    pub ssh_agent: String,
    pub agent_forward: bool,
    pub x11: bool,
    pub secure: bool,
    pub url: String,
    pub path: String,
    pub baud_rate: u32,
    pub data_bits: u8,
    pub stop_bits: u8,
    pub parity: String,
    pub rtscts: bool,
    pub xon: bool,
    pub xoff: bool,
    pub tx_line_ending: String,
    pub rx_line_ending: String,
    pub domain: String,
    pub view_only: bool,
    pub ssh_tunnels: Vec<Value>,
    pub connection_hoppings: Vec<Value>,
    pub group: String,
    #[serde(default)]
    pub icon: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn deserialize_port<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Port {
        Number(u16),
        Text(String),
    }
    match Option::<Port>::deserialize(d)? {
        Some(Port::Number(n)) => Ok(n),
        Some(Port::Text(s)) if s.trim().is_empty() => Ok(0),
        Some(Port::Text(s)) => s.parse().map_err(serde::de::Error::custom),
        None => Ok(0),
    }
}

fn deserialize_bookmark_proxy<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(legacy_proxy_text(&Value::deserialize(d)?))
}

pub(crate) fn legacy_proxy_text(value: &Value) -> String {
    match value {
        Value::String(address) => address.trim().to_owned(),
        Value::Null | Value::Bool(false) => String::new(),
        Value::Object(fields) => legacy_proxy_fields(fields),
        _ => "无效的旧版代理设置".into(),
    }
}

pub(crate) fn legacy_proxy_fields(fields: &serde_json::Map<String, Value>) -> String {
    fn convert(fields: &serde_json::Map<String, Value>, host: &str) -> Option<url::Url> {
        let scheme = match fields.get("proxyType")? {
            Value::Number(value) => value.as_u64(),
            Value::String(value) => value.trim().parse().ok(),
            _ => None,
        };
        let scheme = match scheme? {
            0 => "http",
            1 => "https",
            4 => "socks4",
            5 => "socks5",
            _ => return None,
        };
        let mut address = url::Url::parse(&format!("{scheme}://localhost")).ok()?;
        if host.parse::<std::net::Ipv6Addr>().is_ok() {
            address.set_host(Some(&format!("[{host}]"))).ok()?;
        } else {
            address.set_host(Some(host)).ok()?;
        }
        let port = match fields.get("proxyPort") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if value.trim().is_empty() => None,
            Some(Value::String(value)) => Some(value.trim().parse::<u16>().ok()?),
            Some(value) => Some(u16::try_from(value.as_u64()?).ok()?),
        };
        address.set_port(port).ok()?;
        let user = fields
            .get("proxyUsername")
            .and_then(Value::as_str)
            .unwrap_or("");
        let pass = fields
            .get("proxyPassword")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !user.is_empty() && !pass.is_empty() {
            address.set_username(user).ok()?;
            address.set_password(Some(pass)).ok()?;
        }
        Some(address)
    }

    let Some(host) = fields
        .get("proxyIp")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|host| !host.is_empty())
    else {
        return String::new();
    };
    convert(fields, host).map_or_else(|| "无效的旧版代理设置".into(), Into::into)
}

impl Bookmark {
    pub fn protocol(&self) -> &str {
        if self.kind.is_empty() {
            "ssh"
        } else {
            &self.kind
        }
    }

    pub fn effective_port(&self) -> u16 {
        if self.port != 0 {
            return self.port;
        }
        match self.protocol() {
            "telnet" => 23,
            "ftp" | "ftps" => 21,
            "rdp" => 3389,
            "vnc" | "spice" => 5900,
            _ => 22,
        }
    }

    pub fn label(&self) -> &str {
        if !self.title.is_empty() {
            &self.title
        } else if !self.host.is_empty() {
            &self.host
        } else if !self.path.is_empty() {
            &self.path
        } else if !self.url.is_empty() {
            &self.url
        } else {
            "本地终端"
        }
    }

    pub fn detail(&self) -> String {
        match self.protocol() {
            "local" => {
                if self.start_directory_local.is_empty() {
                    "本地终端".into()
                } else {
                    self.start_directory_local.clone()
                }
            }
            "serial" => format!("{} · {} baud", self.path, self.baud_rate.max(1)),
            "web" => self.url.clone(),
            _ if self.username.is_empty() => format!("{}:{}", self.host, self.effective_port()),
            _ => format!("{}@{}:{}", self.username, self.host, self.effective_port()),
        }
    }
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WorkspaceData {
    #[serde(default = "Appearance::initial")]
    pub appearance: Appearance,
    pub bookmarks: Vec<Bookmark>,
    pub groups: Vec<String>,
    pub quick_commands: Vec<QuickCommand>,
    pub history: Vec<String>,
    pub shell: String,
    pub shell_args: Vec<String>,
    pub local_directory: String,
    pub enable_global_proxy: bool,
    pub proxy: String,
    pub show_hidden: bool,
    pub split_files: bool,
    pub auto_local: bool,
    pub startup_bookmarks: Vec<String>,
    pub restore_tabs: bool,
    pub last_tabs: Vec<String>,
    pub sidebar_hidden: bool,
    /// Explicit opt-in for the headless `miter list/connect/exec` CLI.  This is
    /// intentionally not merged by profile import backups.
    pub external_cli_enabled: bool,
    pub imported: BTreeMap<String, Value>,
}

impl WorkspaceData {
    pub fn initial() -> Self {
        Self {
            appearance: Appearance::initial(),
            show_hidden: true,
            split_files: true,
            ..Self::default()
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuickCommand {
    pub name: String,
    pub command: String,
}

pub fn home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(home) = std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()) {
            return PathBuf::from(home);
        }
        let drive = std::env::var_os("HOMEDRIVE");
        let path = std::env::var_os("HOMEPATH");
        if let (Some(drive), Some(path)) = (drive, path) {
            let mut home = std::ffi::OsString::from(drive);
            home.push(path);
            if !home.is_empty() {
                return PathBuf::from(home);
            }
        }
        PathBuf::from(".")
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"))
    }
}

pub fn local_dir(path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() && path.is_dir() {
        path
    } else {
        home_dir()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_cli_is_opt_in_and_uses_camel_case_wire_name() {
        let data = WorkspaceData::initial();
        assert!(!data.external_cli_enabled);
        let json = serde_json::to_value(&data).unwrap();
        assert_eq!(json["externalCliEnabled"], false);

        let disabled: WorkspaceData = serde_json::from_value(serde_json::json!({
            "externalCliEnabled": true,
            "bookmarks": []
        }))
        .unwrap();
        assert!(disabled.external_cli_enabled);
    }
}
