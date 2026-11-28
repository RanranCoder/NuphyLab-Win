# NuPhyLab for Windows

**一个把 NuPhy Air75 V3 变成灯光、声音与交互画布的本地 Windows 应用。**

逐键绘制 RGB 图案、制作动画、让键盘随音乐律动、在键盘上玩游戏、用 F 键追踪编码智能体的任务状态、语音输入听写，还有一只跟着你敲击弹 KICK75 的桌面小猫。本项目是 [NuPhyLab](https://github.com/bohu8264/NuPhyLab) 的 Windows 移植版，自 **v1.2.59** 起与 macOS 版本线功能对齐。

[下载 Windows 版](https://github.com/RanranCoder/NuphyLab-Win/releases) · [English](README.md) · [macOS 原版](https://github.com/bohu8264/NuPhyLab) · [提交问题](https://github.com/RanranCoder/NuphyLab-Win/issues)

> **未签名版本。** Windows 构建使用 ad-hoc 签名（尚未购买代码签名证书），首次运行时 Windows SmartScreen 会提示"未知发布者"，点击"**仍要运行**"即可。请勿将本仓库产物对外再分发。真机硬件验收（键盘/麦克风/多屏项）仍在进行中，待验清单见 [docs/RELEASE_QA_1.2.59.md](docs/RELEASE_QA_1.2.59.md)。

## 你可以做什么

- **用灯光作画：** 逐键上色、成组选色、连续色盘、撤销重做，作品保存在本机作品库。
- **制作动画：** 移动、呼吸、波浪、逐帧动效，含圣诞灯效与「Bad Apple」等预设。
- **声音律动：** 麦克风或系统声音驱动的律动效果，可调灵敏度与噪声门限。
- **键盘游戏：** 贪吃蛇、打地鼠、记忆灯序、双人乒乓球。
- **按键触发图案：** 录制触发键，自定义颜色与重复次数，正常输入不受影响。
- **智能体状态灯：** Codex 与 Claude Code 的 F1–F12 任务状态灯，新增可选的**侧灯跟随模式**。
- **语音输入与语音控制：** 说话自动转写整理并填入输入框（OpenAI / DeepSeek / 阿里云 / SiliconFlow，支持个人词库）；用语音执行"打开灯光创作""亮度调到 50"之类的指令。
- **桌面工具：** 取色器（全局放大镜复制 HEX）、「刚刚怎么了」Instant Replay（最近 15 秒存为 MP4）、我的指令（框选文字一键执行自定义指令）、AI 屏幕感知（对整屏/窗口/框选区域提问）、智能剪贴板（可搜索可固定的剪贴板历史）、桌面临时暂存台（文件拖到屏幕边缘热区收纳）。
- **键盘搭子 Key Buddy：** 桌面小猫跟着你的敲击与鼠标动作弹它的 KICK75——五只内置猫可选，也可用支持图片的模型从照片生成外观。
- **键盘口袋：** 多格式剪贴板收纳，带磁盘占用统计、ZIP 复用与过期自动清理。
- **本机作品库：** 保存、搜索、重命名、JSON 导入导出。界面语言可跟随系统，或在简体中文与 English 间切换。

无需内核驱动，不刷键盘固件。灯效播放期间由电脑向键盘发送 RGB 帧；应用会检查官方固件信息并打开官方更新页，但绝不自行刷写固件。支持 Air75 V3 固件 **2.0.0.7**。

## 安装

1. 打开 [Releases](https://github.com/RanranCoder/NuphyLab-Win/releases)，任选其一：
   - **`NuPhyLab-win-x64-<版本>-setup.exe`** — 安装版（per-user 安装，无需管理员；支持应用内更新），或
   - **`NuPhyLab-win-x64-<版本>.zip`** — 便携版，解压即用。
2. 用 USB 数据线以有线模式连接 **Air75 V3 ANSI**；关闭 NuPhyIO 及其他正在控制键盘灯光的软件。
3. 运行 NuPhyLab。若键盘灯光总开关是关闭的，先按一次键盘上的 **Fn + ↑**。
4. 选一个预设或画一个图案，点击「播放到键盘」。

系统要求：**Windows 10/11 x64**，WebView2 运行时（Win11 内置；Win10 缺失时应用会弹窗引导安装官方运行时）。安装包自带 Node.js 运行时，无需另外安装 Node。

**从 v1.0.12 及更早版本升级：** 旧版未内嵌更新签名公钥，应用内更新会校验失败，请**手动下载**新版 setup.exe 覆盖安装；配置与作品会保留。

### 连接与兼容性

| 能力 | USB 有线 |
| --- | --- |
| 软件控制的 RGB 与状态灯 | 支持（已验证配置） |
| 声音律动、按键触发、灯光游戏 | 支持 |
| 离线编辑与作品库管理 | 支持 |
| 智能体快捷键与任务状态灯 | 支持 |
| 固件兼容性检查 | 支持 |

画布映射 83 个物理位置；固件实际暴露 84 个主区 RGB 通道，另有 20 个侧灯条目。通道 83 无已确认物理位置，保持黑色。其他型号、ISO/JIS 布局、Air75 其他世代不在已验证范围内。

## Codex 与 Claude Code

智能体集成是可选的；灯光工作室本身不依赖它们。任务键 F1–F6、命令键 F7–F12 的设计与 macOS 版一致：状态颜色、任务跳转、呼吸指示与单任务全键盘模式。集成范围与边界见 [docs/CODEX_INTEGRATION.md](docs/CODEX_INTEGRATION.md) 与 [docs/CLAUDE_CODE_INTEGRATION.md](docs/CLAUDE_CODE_INTEGRATION.md)。这些文档描述的是开发时核查的版本，不保证与未来智能体版本兼容。

## 本地数据与隐私

作品、设置与灯光恢复记录都保存在本机：

```text
%APPDATA%\Air Studio\
```

本机 HTTP 服务只监听 `127.0.0.1`，使用每次运行的会话 token，没有云端作品同步。灯光、音频分析与剪贴板历史均在本机处理。会联网的功能都是明确声明的：语音转写、语音控制、屏幕感知、我的指令与键盘搭子外观生成使用你在应用内配置的 AI 服务（自己的 API Key，保存在本机）；固件检查访问 NuPhy 官网。

提交问题时不要分享 `runtime.json`、智能体凭据或应用数据目录。发布包只含应用文件，不含你的作品库与账户数据。

接管灯光前应用会把原始灯效备份到磁盘，释放控制时恢复。若先拔线，恢复记录会保留，等重连到同配置键盘时使用——不要为清除报错而直接删除待恢复记录。

## 从源码构建

前置要求：**Windows 10/11**、**Node.js 22+**、**Rust windows-gnu 工具链**与一份 **mingw-w64 binutils**（`scripts/cargo-win.mjs` 自动探测，`MINGW_BINS` 可追加路径）。完整指南见 [docs/WINDOWS_DISTRIBUTION.md](docs/WINDOWS_DISTRIBUTION.md)。

```sh
npm run setup     # 安装 ui 依赖（首次）
npm run build     # 图标 + Rust 原生 + 前端
npm test          # 自动化测试（1064 项，模拟硬件）
npm start         # 本机开发服务（127.0.0.1）
```

Rust 壳离线自检不会打开键盘：

```sh
npm run selftest:native:win
```

### 打包 Windows 发布产物

```sh
npm run fetch-node    # 一次性：官方 Node 运行时到 vendor/node-x64
npm run package:win   # 图标 + 原生 + 前端 + 打包
```

产物在 `release/win/`：便携目录布局、便携 zip、Inno Setup 安装包（已装 Inno Setup 6 时生成；用 `AIR_STUDIO_ISCC` 指定 ISCC.exe）。Authenticode 签名由 `scripts/signing-win.mjs` 接入（PFX 或证书存储）；用 `AIR_STUDIO_ALLOW_UNSIGNED=1` 打出的 ad-hoc 包**不得对外分发**。

### 项目结构

| 目录 | 用途 |
| --- | --- |
| `ui/` | React / TypeScript 可视化界面（Vite） |
| `server/` | 本机 API、播放引擎、作品存储、智能体与 AI 集成 |
| `shared/` | 布局、颜色、动画、音频与灯光逻辑 |
| `native-win/` | Rust 壳（`NuPhyLab.exe`，wry/tao + WebView2）与 HID 桥（`HIDBridge.exe`，hidapi） |
| `hooks/` | Claude Code 钩子脚本（可选接入） |
| `scripts/` | 构建、打包、签名与 QA 工具 |
| `tests/` | 隔离数据 + 模拟硬件的自动化测试 |
| `docs/` | 架构、协议、分发与验收记录（部分为中文） |

## 排查

| 遇到的情况 | 处理方式 |
| --- | --- |
| 找不到键盘 | 确认型号（Air75 V3 ANSI）、数据线与有线模式；关闭 NuPhyIO 及其他 HID 程序 |
| 灯效无法开始 | 按 **Fn + ↑**（灯光总开关）；先处理待恢复备份 |
| 提示存在待恢复备份 | 保持连接先执行恢复；不要用新灯效覆盖原备份 |
| SmartScreen 提示 | 未签名阶段的正常现象——「更多信息」→「仍要运行」 |
| Win10 提示缺 WebView2 | 从弹窗链接安装 Evergreen 运行时后重启应用 |
| 智能体状态未知或额度缺失 | 确认 Codex / Claude Code 已安装并登录；应用不会虚构缺失的状态 |

提交问题时请附上应用版本、Windows 版本、键盘布局、固件版本、连接方式与复现步骤，并先去除日志与截图中的隐私数据。

## 版本线

`package.json` 的 `version` 是 Windows 构建版本的唯一来源。本项目从 macOS v1.0.11 基线起步，曾使用独立版本线（v1.0.12，2026-11-14）；自 **v1.2.59（2026-11-29）** 起在每次功能同步后跟随 macOS 版本号。应用内更新器校验 Ed25519 签名的 feed（`updates/appcast-win.xml`，以 GitHub Release 资产分发）；验证公钥内嵌于壳内，签名私钥仅存于发布机。

## 贡献与许可

欢迎缺陷报告、兼容性反馈与聚焦的 PR。请运行相关自动化检查，并如实描述真机测试（含键盘型号与固件版本）。

本项目继承原项目的 **[MIT License](LICENSE)**。第三方组件保留各自许可，见 [第三方声明](THIRD_PARTY_NOTICES.md)。项目不分发 NuPhy 固件镜像。NuPhy、OpenAI、Anthropic 等产品名称归各自所有者；智能体集成不构成 OpenAI 或 Anthropic 的背书。
