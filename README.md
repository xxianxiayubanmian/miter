# Miter

Miter 是用 Rust 编写的跨平台终端与服务器管理工作台。它把本地 Shell、SSH 书签、SFTP 文件管理和主机监控放在同一个窗口。终端支持多标签、文本搜索、深浅主题和半透明背景图。

## 1 下载与安装

从 [Miter 0.2.2 发布页](https://github.com/xxianxiayubanmian/miter/releases/tag/v0.2.2) 下载对应系统的安装包。

### 1.1 Linux

- **Arch Linux**：[下载 x86_64 包](https://github.com/xxianxiayubanmian/miter/releases/download/v0.2.2/miter-0.2.2-1-x86_64.pkg.tar.zst)，在下载目录运行 `sudo pacman -U ./miter-0.2.2-1-x86_64.pkg.tar.zst`。
- **Ubuntu**：[下载 Ubuntu 24.04 amd64 包](https://github.com/xxianxiayubanmian/miter/releases/download/v0.2.2/miter_0.2.2_amd64.deb)，在下载目录运行 `sudo apt install ./miter_0.2.2_amd64.deb`。

### 1.2 Windows

[下载 Windows x64 ZIP](https://github.com/xxianxiayubanmian/miter/releases/download/v0.2.2/Miter-0.2.2-windows-x64.zip)，完整解压后运行 `Miter` 文件夹中的 `Miter.exe`。请保留同目录下的 `bin` 和资源文件。此版本使用 Windows 原生 ConPTY，无需 WSL。

### 1.3 macOS

[下载 Apple Silicon DMG](https://github.com/xxianxiayubanmian/miter/releases/download/v0.2.2/Miter-0.2.2-arm64.dmg)，打开后将 `Miter.app` 拖入「应用程序」。需要 macOS 15 或更新版本，不适用于 Intel Mac。此包使用 ad-hoc 签名，未做 Apple 公证，首次打开时 macOS 可能阻止启动。

## 2 校验下载

下载 [SHA256SUMS](https://github.com/xxianxiayubanmian/miter/releases/download/v0.2.2/SHA256SUMS)，在下载目录计算对应安装包的 SHA-256，与文件中同名条目的值比较。例如：

- **Linux**：`sha256sum ./miter_0.2.2_amd64.deb`。如果下载的是 Arch 包，请换成对应文件名。
- **Windows**：在 PowerShell 中运行 `Get-FileHash -Algorithm SHA256 -LiteralPath .\Miter-0.2.2-windows-x64.zip`。
- **macOS**：`shasum -a 256 ./Miter-0.2.2-arm64.dmg`。

## 3 工作台工具箱

从工作台右侧打开工具箱。文件、进程、网络等面板显示当前标签页对应的本机或远端数据；切换标签页不会把已开始的操作转到另一台主机。可用功能取决于会话类型、目标系统和当前账号权限。

- **文件管理**：浏览、筛选和排序本地或远端目录，可新建目录、重命名和删除所选项目。通过 SFTP 上传、下载文件；在带终端的 SFTP 面板临时开启「目录跟随」后，可跟随终端通过 OSC 7 报告的路径，关闭后继续手动浏览。
- **Docker**：分栏查看容器、卷、镜像和网络。按容器状态提供启动、停止、重启、暂停和恢复，支持查看日志和统计详情。在「镜像」页确认后可删除所选镜像，不强制删除，也不清理其他镜像。需要会话目标有可用的 Docker 和相应权限。
- **进程管理**：查看进程名称、PID、用户及 CPU、内存占用，按名称、PID 或用户搜索，按 CPU 或内存用量排序。
- **历史命令**：读取可访问的 Bash、Zsh、Fish 历史文件，Windows 本地还支持 PowerShell 的 PSReadLine 历史。可以搜索和复制命令，不会自动执行。
- **网络连接**：查看现有 TCP / UDP 套接字的本地地址、远端地址、端口和状态。支持按协议、状态筛选，有权限时还会显示关联进程，可按 PID 或进程名查找。
- **指标监控**：查看系统信息、CPU 与内存使用率和网卡收发速率；有可用采样时显示 GPU 数据。「磁盘」按文件系统显示挂载点、使用率、已用空间、总容量和可用空间。悬停可查看完整挂载路径。各系统能采集的指标不同。
- **命令片段**：保存并搜索常用命令。选择片段会把命令发送到当前终端并提交执行；操作前请确认当前标签页和命令内容。

## 4 外部 CLI 与 Agent Skills

外部 CLI 读取当前系统用户在 Miter 中已保存的 SSH 书签，并按书签新建 SSH 连接，不依赖已打开的图形会话。适合在终端、脚本或受信任的 Agent 中执行指定的维护命令。直接运行 `miter` 会打开图形界面。

### 4.1 启用与使用

1. 先在图形界面保存 SSH 书签并连接，核对目标主机指纹。
2. 打开「设置 → 外部 CLI」，开启默认关闭的「启用外部 CLI」，然后点击「保存应用」。
3. 如果终端找不到 `miter`，在同一页点击「安装命令」，按提示配置 `PATH` 或重新打开终端，用 `miter --version` 确认。

```bash
miter list --json
miter connect "my-server-id"
miter exec "my-server-id" -- uptime
```

- **列出主机**：`miter list` 列出已保存、允许使用 SSH 的书签，不探测主机是否在线。`--json` 可供脚本读取 ID、名称和连接信息，不输出已保存的密码或私钥。
- **交互连接**：`miter connect <主机>` 在当前终端打开远程 Shell，需要交互式终端。
- **执行命令**：`miter exec <主机> -- <命令>` 非交互式执行指定命令，输出远端结果并传回退出状态。示例中的 `my-server-id` 应换成 `miter list` 返回的 ID，也可以使用完全匹配的书签名称或主机名；若有重名，请用 ID。

CLI 只接收已保存且启用 SSH 的书签，不把仅用于 SFTP 的记录用作执行目标。它严格校验主机密钥，不启用 SSH Agent 转发、X11 转发或端口转发。启用后，同一系统用户运行的进程可调用它；只把命令交给你信任的 Agent，并只操作你有权管理的主机。

### 4.2 一键安装技能

在「设置 → 外部 CLI → Agent Skills」可检查状态、安装或移除 Miter 技能。Pi 和 omp 默认分别写入 `~/.pi/agent/skills/miter/SKILL.md` 与 `~/.omp/agent/skills/miter/SKILL.md`。也提供通用 Agent Skills、Claude Code、Codex、Cursor、DeepSeek Harness 和 Gemini CLI 的入口。

技能说明帮助 Agent 选择已保存的主机和使用正确的 CLI 命令。安装技能不会自动启用外部 CLI，也不会改写 Shell 配置或覆盖同目录下不属于 Miter 的技能文件。

## 5 Rust 实现

应用由 [Cargo](https://github.com/xxianxiayubanmian/miter/blob/v0.2.2/Cargo.toml) 构建，采用 Rust 2024 Edition。图形界面与 [CLI](https://github.com/xxianxiayubanmian/miter/blob/v0.2.2/src/cli.rs) 共享同一个 `miter` 可执行程序和本地工作区配置；通过条件编译为不同系统选择终端和 SSH 后端。

- **界面**：[工作台](https://github.com/xxianxiayubanmian/miter/blob/v0.2.2/src/workspace.rs)使用 GTK 3 管理书签、标签页和工具栏。监控面板按会话保留状态，采集交给后台任务，面板隐藏时停止定时刷新。
- **Linux 和 macOS**：通过 [VTE 终端](https://github.com/xxianxiayubanmian/miter/blob/v0.2.2/src/terminal.rs)和 [OpenSSH](https://github.com/xxianxiayubanmian/miter/blob/v0.2.2/src/transport.rs)处理终端和 SSH。图形会话中的 SFTP 和监控复用已认证的 SSH 主连接；主连接断开时不会另开连接继续操作。
- **Windows**：用 [ConPTY](https://github.com/xxianxiayubanmian/miter/blob/v0.2.2/src/terminal_windows.rs)接入本地 Shell，通过 WebView2 和 `xterm.js` 显示终端输出，SSH 则由进程内的 [`russh`](https://github.com/xxianxiayubanmian/miter/blob/v0.2.2/src/transport_windows.rs)处理，SFTP 和监控复用已认证的会话。
- **配置存储**：[工作区配置](https://github.com/xxianxiayubanmian/miter/blob/v0.2.2/src/profile.rs)包含书签、设置和命令片段，使用 AES-256-GCM 加密后写盘，密钥单独保存；Windows 通过当前用户的 DPAPI 额外保护密钥。配置加密不隔离以同一账号运行的进程。

## 6 源码与许可

跨平台发布版的源码和打包脚本见 [`v0.2.2` 标签](https://github.com/xxianxiayubanmian/miter/tree/v0.2.2)。各平台的构建依赖、命令和启动检查见[发布构建流程](https://github.com/xxianxiayubanmian/miter/blob/v0.2.2/.github/workflows/packages.yml)。

Miter 源码使用 [MIT 许可证](LICENSE)。
