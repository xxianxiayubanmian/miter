//! Headless CLI for agents and scripts: list saved hosts, connect, and run
//! commands.
//!
//! The GUI remains the default when `miter` starts without a subcommand.  The
//! data commands are opt-in (`WorkspaceData::external_cli_enabled`), use only
//! saved SSH records, never print credentials, and hand saved credentials to
//! OpenSSH through the shared askpass helper.

use crate::{
    model::{Bookmark, WorkspaceData},
    profile::Profile,
    transport,
};
use anyhow::{Result, bail, ensure};
use std::io::IsTerminal;

pub const HELP: &str = "\
Miter — native terminal, SSH and server workspace

用法:
  miter                         启动图形界面
  miter list [--json]           列出可用的已保存 SSH 主机（不输出凭据）
  miter connect <主机>          打开远程交互式 Shell
  miter exec <主机> -- <命令…>   用保存的连接执行远程命令并返回其退出状态
  miter exec <主机>             打开远程交互式 Shell
  miter --version               显示版本
  miter help                    显示本帮助

<主机> 必须是保存的 ID、名称或完整主机名，且完全匹配。
外部 CLI 需在 Miter 设置中显式启用；仅使用已保存的 SSH 记录，
严格校验主机密钥，不启用 agent、X11 或隧道转发。";

pub fn run(args: &[String]) -> Result<i32> {
    match args.first().map(String::as_str) {
        Some("list") => list(&args[1..]),
        Some("connect") => connect(&args[1..]),
        Some("exec") => exec(&args[1..]),
        Some("help" | "--help" | "-h") => {
            println!("{HELP}");
            Ok(0)
        }
        Some("--version") if args.len() == 1 => {
            println!("Miter {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Some(other) => {
            eprintln!("未知子命令：{other}\n\n{HELP}");
            Ok(2)
        }
        None => {
            println!("{HELP}");
            Ok(0)
        }
    }
}

fn load() -> Result<WorkspaceData> {
    Profile::open()?.load()
}

fn require_enabled(data: &WorkspaceData) -> Result<()> {
    ensure!(
        data.external_cli_enabled,
        "外部 CLI 未启用。请在「设置 → Miter CLI」打开「启用外部 CLI」并应用。"
    );
    Ok(())
}

fn usage(message: &str) -> Result<i32> {
    eprintln!("{message}\n\n{HELP}");
    Ok(2)
}

fn list(args: &[String]) -> Result<i32> {
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            other => return usage(&format!("未知参数：{other}")),
        }
    }
    let data = load()?;
    require_enabled(&data)?;
    let bookmarks = || {
        data.bookmarks
            .iter()
            .filter(|bookmark| ensure_cli_target(bookmark).is_ok())
    };
    if json {
        let values: Vec<serde_json::Value> = bookmarks()
            .map(|bookmark| {
                serde_json::json!({
                    "id": bookmark.id,
                    "name": bookmark.label(),
                    "title": bookmark.title,
                    "group": bookmark.group,
                    "protocol": bookmark.protocol(),
                    "host": bookmark.host,
                    "port": bookmark.effective_port(),
                    "username": bookmark.username,
                    "icon": bookmark.icon,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&values)?);
        return Ok(0);
    }
    for bookmark in bookmarks() {
        let group = if bookmark.group.is_empty() {
            "-".to_string()
        } else {
            bookmark.group.clone()
        };
        let target = bookmark.detail();
        println!(
            "{}\t{}\t{}\t{}\t{}",
            bookmark.id,
            group,
            bookmark.label(),
            bookmark.protocol(),
            target
        );
    }
    Ok(0)
}

fn connect(args: &[String]) -> Result<i32> {
    let Some(selector) = args.first() else {
        return usage("缺少主机。先运行 `miter list` 查看名称或 ID。");
    };
    if args.len() > 1 {
        return usage("`miter connect` 只接受一个主机参数");
    }
    let data = load()?;
    require_enabled(&data)?;
    let bookmark = find_host(&data, selector)?;
    ensure_cli_target(&bookmark)?;
    ensure_terminal()?;
    transport::run_cli_ssh(&bookmark, &data, None, true)
}

fn exec(args: &[String]) -> Result<i32> {
    let Some(selector) = args.first() else {
        return usage("缺少主机。先运行 `miter list` 查看名称或 ID。");
    };
    let mut command = &args[1..];
    if let [separator, rest @ ..] = command
        && separator == "--"
    {
        if rest.is_empty() {
            return usage("`--` 后缺少远程命令");
        }
        command = rest;
    }
    if !command.is_empty() && command.iter().all(|part| part.trim().is_empty()) {
        return usage("远程命令不能为空");
    }

    let data = load()?;
    require_enabled(&data)?;
    let bookmark = find_host(&data, selector)?;
    ensure_cli_target(&bookmark)?;
    if command.is_empty() {
        // Preserve the previous `exec <host>` behaviour: an interactive shell.
        ensure_terminal()?;
        transport::run_cli_ssh(&bookmark, &data, None, true)
    } else {
        transport::run_cli_ssh(&bookmark, &data, Some(command), false)
    }
}

fn ensure_terminal() -> Result<()> {
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        return Ok(());
    }
    bail!("交互式连接需要真实终端；非交互环境请使用 `miter exec <主机> -- <命令>`")
}

fn ensure_cli_target(bookmark: &Bookmark) -> Result<()> {
    let protocol = bookmark.protocol();
    ensure!(
        protocol.eq_ignore_ascii_case("ssh"),
        "外部 CLI 仅支持已保存的 SSH 主机；“{protocol}”记录请在图形界面中使用"
    );
    ensure!(
        bookmark.enable_ssh != Some(false),
        "该 SSH 记录仅用于 SFTP，不提供交互式终端"
    );
    ensure!(!bookmark.host.trim().is_empty(), "主机地址为空");
    Ok(())
}

fn find_host(data: &WorkspaceData, selector: &str) -> Result<Bookmark> {
    ensure!(!selector.trim().is_empty(), "主机参数为空");

    let id_matches: Vec<&Bookmark> = data
        .bookmarks
        .iter()
        .filter(|bookmark| !bookmark.id.is_empty() && bookmark.id == selector)
        .collect();
    match id_matches.len() {
        1 => return Ok(id_matches[0].clone()),
        0 => {}
        _ => bail!(
            "保存的 ID“{selector}”不唯一：{}",
            describe_matches(&id_matches)
        ),
    }

    let matches: Vec<&Bookmark> = data
        .bookmarks
        .iter()
        .filter(|bookmark| {
            bookmark.title == selector || bookmark.label() == selector || bookmark.host == selector
        })
        .collect();
    match matches.len() {
        0 => {
            bail!("未找到主机“{selector}”。名称、主机或 ID 必须完全匹配；运行 `miter list` 查看。")
        }
        1 => Ok(matches[0].clone()),
        _ => bail!(
            "主机“{selector}”不唯一，请改用 ID：{}",
            describe_matches(&matches)
        ),
    }
}

fn describe_matches(matches: &[&Bookmark]) -> String {
    matches
        .iter()
        .map(|bookmark| format!("{} ({})", bookmark.label(), bookmark.id))
        .collect::<Vec<_>>()
        .join("、")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bookmark(id: &str, title: &str, host: &str) -> Bookmark {
        Bookmark {
            id: id.into(),
            title: title.into(),
            kind: "ssh".into(),
            host: host.into(),
            ..Bookmark::default()
        }
    }

    #[test]
    fn host_lookup_uses_exact_name_and_reports_ambiguity() {
        let mut data = WorkspaceData::initial();
        data.bookmarks.push(bookmark("a", "prod", "10.0.0.1"));
        data.bookmarks.push(bookmark("b", "prod", "10.0.0.2"));
        assert!(find_host(&data, "prod").is_err());
        assert!(find_host(&data, "pro").is_err());
        assert!(find_host(&data, "10.0.0").is_err());
        assert_eq!(find_host(&data, "a").expect("id lookup").host, "10.0.0.1");
        assert_eq!(find_host(&data, "10.0.0.2").expect("host lookup").id, "b");
    }

    #[test]
    fn host_lookup_prefers_id_over_name() {
        let mut data = WorkspaceData::initial();
        data.bookmarks.push(bookmark("prod", "other", "10.0.0.1"));
        data.bookmarks.push(bookmark("b", "prod", "10.0.0.2"));
        assert_eq!(find_host(&data, "prod").expect("id lookup").title, "other");
    }

    #[test]
    fn ambiguous_hosts_are_refused() {
        let mut data = WorkspaceData::initial();
        data.bookmarks.push(bookmark("a", "one", "same.example"));
        data.bookmarks.push(bookmark("b", "two", "same.example"));
        let error = find_host(&data, "same.example")
            .err()
            .expect("ambiguous host");
        assert!(error.to_string().contains("不唯一"), "{error}");
    }

    #[test]
    fn cli_target_requires_a_terminal_ssh_record() {
        assert!(ensure_cli_target(&bookmark("a", "ssh", "example.com")).is_ok());

        let mut sftp = bookmark("b", "sftp", "example.com");
        sftp.kind = "sftp".into();
        assert!(ensure_cli_target(&sftp).is_err());

        let mut file_only = bookmark("c", "sftp-only", "example.com");
        file_only.enable_ssh = Some(false);
        assert!(ensure_cli_target(&file_only).is_err());

        let mut local = bookmark("d", "local", "");
        local.kind = "local".into();
        assert!(ensure_cli_target(&local).is_err());
    }

    #[test]
    fn disabled_cli_is_refused() {
        let data = WorkspaceData::initial();
        assert!(require_enabled(&data).is_err());
        let mut enabled = data;
        enabled.external_cli_enabled = true;
        assert!(require_enabled(&enabled).is_ok());
    }
}
