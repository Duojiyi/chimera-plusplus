<div align="center">

<img src="src-tauri/icons/icon.png" width="112" alt="Chimera++" />

# Chimera++

Codex 线路切换与桌面运行时管理工具

[![Latest Release](https://img.shields.io/github/v/release/Duojiyi/chimera-plusplus?label=release)](https://github.com/Duojiyi/chimera-plusplus/releases/latest)
[![CI](https://github.com/Duojiyi/chimera-plusplus/actions/workflows/ci.yml/badge.svg)](https://github.com/Duojiyi/chimera-plusplus/actions/workflows/ci.yml)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-555)](#平台支持)
[![Built with Tauri](https://img.shields.io/badge/Tauri-2-24C8DB)](https://tauri.app/)

[下载最新版](https://github.com/Duojiyi/chimera-plusplus/releases/latest) · [提交问题](https://github.com/Duojiyi/chimera-plusplus/issues) · [开发说明](#本地开发)

</div>

Chimera++ 以 Codex 为核心，提供 17 款 AI 编程工具的供应商配置、模型、提示词、MCP/Skills、会话与用量管理及 Codex 桌面运行时维护。它把 API 地址、密钥、模型、官方账户和本机工具配置集中在一个桌面界面中，避免手动修改 `auth.json`、`config.toml` 等配置文件。

## 主要功能

- **线路管理**：添加、编辑、测试和切换 Codex 线路，支持 OpenAI Responses、OpenAI Chat 和 Anthropic 兼容接口。
- **官方账号中心**：支持多官方账号保管、配额查看、标签/分组/备注管理、浏览器或设备码登录，以及 Claude Code / Claude Desktop 账号管理（Claude Desktop 账号保险库切换与独立窗口目前仅 Windows 支持）。
- **官方账户保护**：切换第三方线路时默认保留 ChatGPT OAuth 登录；切回官方线路时移除 API 登录状态并继续使用有效的官方令牌。
- **托盘面板与轻量模式**：Windows 系统托盘面板支持快速切线、查看今日/近 7 天/30 天词元统计与开启轻量模式（在后台闲置时回收主窗口与托盘面板 WebView2 内存）。
- **可靠重启**：线路切换后可直接重启 Codex。Chimera++ 会锁定运行时操作、关闭检测到的 Codex 安装并确认进程退出后再启动。
- **Codex 运行时**：检测标准版或绿色版安装，查看版本，并执行安装、更新、修复、回滚和卸载（Windows）。
- **模型目录**：同步可用模型并更新 Codex 桌面端模型列表。
- **词元统计**：查看请求、词元消耗、模型分布和历史记录。
- **外观管理**：预览、安装、应用和恢复 Codex 客户端皮肤（皮肤注入与应用仅 Windows 支持）。
- **会话管理**：浏览本机会话，按标题、摘要、目录或 ID 搜索（不检索完整正文），按来源筛选，复制恢复命令和项目目录。支持删除的会话可在确认后单个或批量删除。OpenClaw 支持旧版 JSONL 与新版 SQLite，数据库会话只读，冷归档内容需回到 OpenClaw 查看。在终端中直接恢复目前仅 macOS 可用，Windows 上可复制恢复命令。
- **应用更新**：启动后自动检查，运行期间每 15 分钟检查一次；发现新版本会在后台预下载安装包，点击“安装并重启”时直接安装。“设置 → 更新”可手动检查，有新版本时线路页顶部会显示更新横幅。

## 提示词

提示词库支持搜索、分类、Markdown 导入与编辑。内置模板只作为可选内容展示，**默认不启用**；只有用户明确启用后才会写入对应工具的指令文件。新增内置模板不会覆盖已保存的副本，也不会改变现有启用状态。

- 内置软件开发和写作各 3 条模板，共 6 条，正文保持上游原文。
- 来源固定到 Codex-X 提交 `8f018fddd3ee1a68464e4df8765eb370ede0c76f`，遵循 MIT 许可证；文件清单与 SHA-256 在 [`allowlist.json`](src/config/prompt-templates/allowlist.json)，完整来源声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。不自动拉取远端模板。
- Codex 可启用多条，合并写入 Chimera 受管区块，保留区块外内容。其他受支持工具每次启用一条，确认后替换整个指令文件，原内容保留到提示词库；停用会清空文件，不自动恢复旧指令。
- 分类仅用于整理。删除分类后，提示词归入“未分类”，正文与启用状态保持不变；删除过的默认分类不会在下次打开时自动恢复。

## 平台支持

### 多工具管理

- 支持 17 款工具的统一配置与能力分级管理：**Codex、Claude Code、Claude Desktop、Gemini CLI、Grok Build、OpenCode、OpenClaw、Hermes、Pi、oh-my-pi、Antigravity、MiniMax Code、Kimi Code、DeepSeek Harness、Copilot CLI、WorkBuddy、CodeBuddy Code**。首次启动侧栏默认聚焦 Codex，其余工具可在左上角的“管理工具”按需开启，未启用时不静默修改本机配置。
- 各工具按真实能力提供线路/条目管理、提示词文件管理、MCP / Skills 投影（支持的工具）、本机会话浏览（16 款）与本地用量统计（14 路会话/代理扫描器），并在“用量”页顶部应用切换栏统一展示。
- Claude Code、Gemini CLI 和 OpenCode 页面提供本机安装检测、当前/最新版本、安装与升级入口；也可在“设置 → 工具”统一检测 Codex CLI、Grok Build、Pi、OpenClaw、Hermes、MiniMax Code、Kimi Code、DeepSeek Harness、Copilot CLI、WorkBuddy、CodeBuddy Code 等本机工具。
- 检测失败不会显示成“未安装”；已安装但无法运行时显示环境异常。升级会复查版本，多处安装冲突需要确认。
- “Skills 与 MCP”的“目标工具”按工具支持情况独立配置启用状态，切换目标和启用开关不会改动其他工具的启用状态。
- 资源库与备注为共享数据；导出包含全部工具的资源与启用状态，删除 MCP 会影响所有已启用的工具。MCP 编辑器允许显式选择多个客户端。
- Pi 页面按模型线路、默认模型与 MCP、插件市场、安装与更新分区；支持安装管理、全局默认模型与原生 MCP 配置，以及内嵌插件市场：10 个固定版本精选候选、搜索分类、npm 来源安装、原生状态读取、更新与卸载。声明不代表已经安装；推荐清单仅核对 npm 元数据，不代表运行兼容或安全认证。git / 本地包仍由 Pi 终端管理。
- 侧栏提供独立的 oh-my-pi 管理页面（与 Pi 分开）：Bun 全局安装固定版本 18.8.3（需 Bun >= 1.3.14）、版本检测、插件列表、安装 / 升级 / 卸载 / 启停，以及原生市场源的增删与刷新。OMP 市场发现暂展示上游文本结果，安装使用 npm 来源或 `插件名@市场名`。不会默认向 OMP 推荐 Pi 扩展，也不自动添加市场源。
- 所有插件变更需确认，通过原生命令执行用户级操作；不自动修改项目配置。命令有参数白名单、并发互斥、超时与输出大小限制。插件操作期间配置编辑会提示稍后重试，操作后旧草稿仍受版本校验保护。OMP 默认进入模型线路页，独立管理原生 `models.yml` / `models.yaml` 的自定义服务商，支持增删改与外部变更检测；保留未编辑字段，保存会规范化 YAML 并移除注释。旧 `models.json` 需先由 OMP 原生迁移，不管理 OAuth 登录或自动切换默认模型。插件市场与安装维护分开，统一 Skills 同步尚未接入。Claude Desktop 需手动安装。浏览器预览可浏览推荐，但不探测或修改本机安装。

### 操作系统

| 平台            | 支持情况 | 说明                                                                     |
| --------------- | -------- | ------------------------------------------------------------------------ |
| Windows x64     | 完整支持 | 推荐平台；支持线路管理、官方账号中心、托盘面板、Codex 快速启动与运行时维护 |
| Windows ARM64   | 支持     | 提供原生 MSI 与绿色版，并在 CI 与发布流水线中运行完整 Rust 回归测试       |
| macOS Universal | 可用     | 同时支持 Intel 与 Apple Silicon；Codex 运行时维护、皮肤注入与 Desktop 账号切换不可用 |
| Linux x86_64    | 可用     | 提供 deb / rpm / AppImage；Codex 运行时维护、皮肤注入与 Desktop 账号切换不可用 |

Windows 10/11 与 macOS 12 及以上版本为当前发布目标。

## 下载与安装

前往 [Releases](https://github.com/Duojiyi/chimera-plusplus/releases/latest) 下载最新版。

### Windows

- `Chimera++-v*-Windows.msi`：Windows x64 安装版
- `Chimera++-v*-Windows-Portable.zip`：Windows x64 绿色版，内置经 SHA-256 校验的 Codex 桌面本体
- `Chimera++-v*-Windows-arm64.msi`：Windows ARM64 安装版
- `Chimera++-v*-Windows-arm64-Portable.zip`：Windows ARM64 绿色版

### macOS

- `Chimera++-v*-macOS.dmg`：图形安装包
- `Chimera++-v*-macOS.zip`：压缩包

### Linux

- `Chimera++-v*-Linux-x86_64.deb`：Debian/Ubuntu
- `Chimera++-v*-Linux-x86_64.rpm`：Fedora/RHEL/openSUSE
- `Chimera++-v*-Linux-x86_64.AppImage`：通用

macOS 构建目前没有 Apple Developer ID 签名和公证。如果 Gatekeeper 阻止首次打开，请在 Finder 中右键应用并选择“打开”。Release 中的 `.sig` 是 Tauri 应用内更新签名，不是 Apple 代码签名。

## 快速开始

1. 打开“供应商”，确认当前线路和模型。
2. 选择“添加线路”，填写 API 地址、密钥与模型；需要时展开高级选项设置协议和模型映射。
3. 先执行连接测试，再保存并切换线路。
4. 如果 Codex 正在运行，点击“重启 Codex”让新配置生效；未运行时点击“启动 Codex”。
5. 使用官方账户时选择官方线路。没有有效 OAuth 登录时，按钮会显示“启动并登录”或“重启并登录”。

切换线路只修改当前用户的 Codex 配置，不会静默结束正在执行的 Codex 任务。是否重启由主界面的操作按钮明确决定。

## 更新机制

- Chimera++ 在启动后检查应用更新，运行期间每 15 分钟检查一次。
- 最小化到托盘期间不会打断操作；窗口恢复可见后会补做已到期的检查。
- 发现新版本后会在后台预下载并暂存安装包，每个版本只下载一次。点击“安装并重启”时复用这份数据，不必再等下载；预下载失败不影响更新，只是退回到点击时下载。
- 手动检查可在“设置 → 更新”中触发；发现可用更新时，“线路”页顶部会展示验证更新横幅。
- Windows 和 macOS 更新包通过 Tauri updater 签名验证；`latest.json` 包含各平台下载地址和签名。
- Codex 本体的更新通道和 Chimera++ 应用更新相互独立。

## 数据与配置

Chimera++ 的应用数据默认保存在：

- Windows：`%USERPROFILE%\.chimera-plus-plus\`
- macOS / Linux：`~/.chimera-plus-plus/`

Codex 的实时配置仍位于 `~/.codex/`。Chimera++ 对关键配置采用临时文件加原子替换，并在运行时维护操作之间使用跨进程锁。建议在导入、恢复或卸载前保留自己的配置备份。

应用不会把 API 密钥提交到本仓库。提交 Issue 时请删除日志、截图和配置中的令牌、账户标识及私有地址。

## 常见问题

### 切换线路后为什么需要重启 Codex？

Codex 会在启动时读取部分认证和模型配置。线路切换后，Chimera++ 会标记需要重启；点击主按钮时，后端会再次检查真实进程状态，决定启动还是关闭后重启。

### 切回官方线路后为什么仍要求登录？

Chimera++ 只会把包含有效 `tokens.access_token` 的 ChatGPT 认证视为已登录。只有账户元数据或过期残缺数据时，会要求重新完成官方登录，避免把无效认证写回 `auth.json`。

### 第三方线路会覆盖官方 OAuth 吗？

默认不会。`preserve_codex_official_auth_on_switch` 默认为开启，第三方 API 密钥通过供应商配置投影，不覆盖长期保存的 ChatGPT OAuth。兼容旧工作流时仍可显式关闭该行为。

### Claude Desktop 需要先启用官方入口吗？

不需要。未设置第三方模式时，Claude Desktop 默认使用自己的登录界面。「默认官方模式」说明使用哪种连接方式，不表示已经登录或有订阅。选择官方入口可以从第三方线路切回内置登录。

### Claude Desktop 切换第三方 API 后，重启不能发消息怎么办？

请核对接口协议、认证头和实际模型，在已选线路点「重新应用」，完全退出并重开 Claude Desktop。直连要求原生 Anthropic Messages 和 Bearer；使用 `x-api-key`、Chat Completions、Responses 或模型别名时要开启映射，先启动 Chimera++ 并保持运行。详见[接入与排错](docs/user-manual/zh/2-providers/2.6-claude-desktop.md)。

### 应用更新会结束正在运行的 Codex 吗？

不会。Chimera++ 应用更新只重启自身，不会主动关闭 Codex。线路切换后的 Codex 重启由用户单独触发。

## 本地开发

### 环境

- Node.js 20.19.x（[.node-version](.node-version) 指定 20.19.0）；也可使用 Node.js 22.12 或更新版本，符合当前 Vite 的要求
- pnpm 10+（CI 使用 10.12.3）
- Rust 1.95 和 Cargo（[rust-toolchain.toml](rust-toolchain.toml) 固定工具链，[Cargo.toml](src-tauri/Cargo.toml) 的最低版本同为 1.95）
- Windows、macOS 或 Linux，并安装对应的 [Tauri 2 开发依赖](https://v2.tauri.app/start/prerequisites/)；完整 Codex 运行时维护功能需要 Windows

### 纯前端开发与检查

以下命令不编译 Rust。浏览器预览不提供 Tauri 原生命令，配置写入、托盘和运行时维护需要桌面环境验证。

```bash
pnpm install
pnpm dev:renderer
pnpm typecheck
pnpm test:unit
pnpm build:renderer:check
```

### Rust 格式检查

仅检查格式，不产生 Rust 编译产物：

```bash
cargo fmt --check --manifest-path src-tauri/Cargo.toml
```

### 桌面开发与 Rust 验证

Windows 可使用 [PowerShell 启动脚本](scripts/dev-windows.ps1) 检查工具、查找 VS 自带的 CMake，并把 Cargo 输出放在 `E:\cargo-target\chimera-plusplus`。脚本要求 E 盘至少有 10 GiB 可用空间，不会替换现有盘符。**如果没有 E 盘**，可在下面两条命令中加上 `-StorageRoot C:\ChimeraDevStorage`（或其他已存在且空间充足的本地目录），为当前 Windows 会话映射盘符。重启后用同一命令重新映射。

```powershell
powershell.exe -NoProfile -File .\scripts\dev-windows.ps1 -CheckOnly
powershell.exe -NoProfile -File .\scripts\dev-windows.ps1 -IsolatedHome "$env:LOCALAPPDATA\ChimeraDev\home"
```

`-IsolatedHome` 为开发版指定独立的配置和 WebView 目录，并在该进程内清除工具目录覆盖（如 `MINIMAX_DATA_DIR`、`OPENCODE_DB`）。它不会让单独启动的官方 Claude 客户端改用测试配置，也不隔离系统中已运行的进程。省略时使用正常配置；`-NoWatch` 可关闭 Rust 文件变化触发的自动重启。Windows 开发服务器仅绑定 `127.0.0.1:3000`。

编码代理只有在用户明确要求时，才能运行会编译 Rust 的命令；未经许可不得删除已有 Rust 构建产物或缓存。下面的桌面命令及 Clippy、Rust 测试都会触发编译，不属于默认轻量检查。

```bash
pnpm dev
pnpm build
cargo clippy --manifest-path src-tauri/Cargo.toml -- -D warnings
cargo test --manifest-path src-tauri/Cargo.toml
```

## 项目结构

```text
src/                  React + TypeScript 界面
src-tauri/src/        Tauri 命令、Codex 配置、运行时和数据服务
tests/                前端单元与集成测试
src-tauri/tests/      Rust 集成测试
.github/workflows/    CI、发布与仓库维护流程
```

## 贡献

提交 PR 前请按改动范围运行 TypeScript 类型检查、相关前端测试和 Rust 格式检查。Rust 编译、Clippy 和测试由 CI 或经用户明确授权的本地检查完成；未执行的验证必须注明。涉及认证、配置写入、进程终止或更新流程的改动应包含回归测试，并说明平台差异。完整流程见 [贡献指南](CONTRIBUTING.md)。

Bug 报告和功能建议请使用 [GitHub Issues](https://github.com/Duojiyi/chimera-plusplus/issues)。不要在 Issue、PR 或日志中公开 API 密钥和 OAuth 令牌。

## 文档范围

本文件和 [PRODUCT.md](PRODUCT.md) 描述当前 Chimera++ 产品范围。`README_ZH.md`、`README_JA.md`、`README_DE.md` 与 `docs/user-manual/` 保留上游 CC Switch 参考内容，其中的多工具管理界面、安装及开发说明不代表 Chimera++ 当前行为。历史审计与发布记录按记录时点保留，不作为当前环境要求。

## 许可与来源

Chimera++ 自有原创源码采用 [MIT License](LICENSE)。部分既有源码块改编自 AGPL-3.0-only 项目 `BigPizzaV3/CodexPlusPlus`，且发行版二进制链接了三个以 AGPL-3.0-only 授权的组件（`chimera-runtime`、`chimera-platform`、`chimera-domain`，来自本仓库的固定提交）；因此含 AGPL-3.0-only 改编代码的文件与发行版整体均按 [AGPL-3.0-only](LICENSE-AGPL-3.0) 条款提供，对应源码以仓库中的发行标签为准，完整清单与声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。Chimera++ 延续了 CC Switch 的部分基础组件，并在此基础上聚焦 Codex 与多工具线路及桌面运行时管理；第三方组件分别遵循其原始许可证。
