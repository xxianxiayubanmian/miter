# Miter

Miter 是用 Rust 和 GTK 3 编写的原生终端与 SSH / SFTP 客户端，不依赖 Electron。它支持本地终端、SSH 书签、文件管理、Docker 和系统监控。可用工具取决于当前会话和系统环境。

## 1 下载与安装

从 [Miter 0.2.0 发布页](https://github.com/xxianxiayubanmian/miter/releases/tag/v0.2.0) 下载对应系统的安装包。仓库是私有的，需要登录有访问权限的 GitHub 账号。

### 1.1 Linux

- **Arch Linux**：[下载 x86_64 包](https://github.com/xxianxiayubanmian/miter/releases/download/v0.2.0/miter-0.2.0-1-x86_64.pkg.tar.zst)，在下载目录运行 `sudo pacman -U ./miter-0.2.0-1-x86_64.pkg.tar.zst`。
- **Ubuntu**：[下载 Ubuntu 24.04 amd64 包](https://github.com/xxianxiayubanmian/miter/releases/download/v0.2.0/miter_0.2.0_amd64.deb)，在下载目录运行 `sudo apt install ./miter_0.2.0_amd64.deb`。

### 1.2 Windows

[下载 Windows x64 ZIP](https://github.com/xxianxiayubanmian/miter/releases/download/v0.2.0/Miter-0.2.0-windows-x64.zip)，完整解压后运行 `Miter` 文件夹中的 `Miter.exe`。请保留同目录下的 `bin` 和资源文件。此版本使用 Windows 原生 ConPTY，无需 WSL。

### 1.3 macOS

[下载 Apple Silicon DMG](https://github.com/xxianxiayubanmian/miter/releases/download/v0.2.0/Miter-0.2.0-arm64.dmg)，打开后将 `Miter.app` 拖入「应用程序」。需要 macOS 15 或更新版本，不适用于 Intel Mac。此包使用 ad-hoc 签名，未做 Apple 公证，首次打开时 macOS 可能阻止启动。

## 2 校验下载

下载 [SHA256SUMS](https://github.com/xxianxiayubanmian/miter/releases/download/v0.2.0/SHA256SUMS)，在下载目录计算对应安装包的 SHA-256，与文件中同名条目的值比较。例如：

- **Linux**：`sha256sum ./miter_0.2.0_amd64.deb`。如果下载的是 Arch 包，请换成对应文件名。
- **Windows**：在 PowerShell 中运行 `Get-FileHash -Algorithm SHA256 -LiteralPath .\Miter-0.2.0-windows-x64.zip`。
- **macOS**：`shasum -a 256 ./Miter-0.2.0-arm64.dmg`。

## 3 源码与许可

跨平台发布版的源码和打包脚本见 [`v0.2.0` 标签](https://github.com/xxianxiayubanmian/miter/tree/v0.2.0)。各平台的构建依赖、命令和启动检查见[发布构建流程](https://github.com/xxianxiayubanmian/miter/blob/v0.2.0/.github/workflows/packages.yml)。

Miter 源码使用 [MIT 许可证](LICENSE)。
