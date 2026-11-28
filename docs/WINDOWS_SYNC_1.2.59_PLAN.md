# Windows 同步 Mac 端 v1.2.59 移植计划

- 基线：Win 当前 = Mac v1.2.47（B1–B8 全量同步完成，main 99a80e2 + v1.0.12 已发布）
- 目标：Mac `bohu8264/NuPhyLab-next` **v1.2.59**（main 52c6c5d，2026-11-28 fetch）
- 参考：docs/WINDOWS_SYNC_1.2.47_PLAN.md（批次方法沿用）；Mac 参考仓库 d:\MyApp\_mac_ref（已 fetch，v1.2.59 worktree 在 d:\MyApp\_mac_ref_259）
- 另：远端 `wqj_dev` 分支是他人的 Tauri Windows 移植（基于 1.2.54），仅作参考不合并

## 一、差异总量（v1.2.47 → v1.2.59）

315 个文件，+28799 / -1110，共 12 个版本（每个 Release 提交打包全部变更）：

| 层 | 规模 | 说明 |
|---|---|---|
| shared | +~900 行 | 11 修改 + 5 新增（agent-cohort / holiday-lighting / silhouette-lighting / key-buddy-kick75.svg） |
| server | +~550 行 | 11 修改 + sidebar-runtime.mjs 新增 |
| ui | +2125 / -132（60 文件） | 22 新增（11 tsx + 8 css + 2 ts）+ 26 修改 |
| native（Swift） | +14801 / -239（77 文件） | 6 个新模块 + 大量增强；Win 端需 Rust 重写，非直拷 |
| tests/qa | +9042 行 | ~40 个 mjs 测试修改、10 个新增；Swift 测试不移植 |

### 版本功能一览

| 版本 | 内容 | Win 归属批次 |
|---|---|---|
| 1.2.48 | 语音输入（录音→云端转写→AI 整理→插入输入框；OpenAI/DeepSeek/阿里云/自定义；个人词库） | S6 |
| 1.2.49 | 语音输入鼠标侧键、智能框选冲突提示、失败自动复制、功能移除语义 | S6 |
| 1.2.50 | **Air75 V3 USB 侧灯状态模式**（任务跟踪灯）、固件 2.0.0.7 支持、Dock 场景 | S5 / S4 / 降级 |
| 1.2.51 | 语音控制（本机转写 + 模型理解指令；控制侧栏/页面/亮度/音量） | S7b（转写降级云端 ASR） |
| 1.2.52 | 取色器（屏幕取色复制 HEX；单键/组合键/鼠标侧键） | S7b |
| 1.2.53 | 「刚刚怎么了」Instant Replay（15 秒环形缓冲 → MP4） | S7b（已确认 DXGI+MF 完整实现） |
| 1.2.54 | 圣诞 6 预设、Bad Apple 30 帧动画、3 预设退役、编辑器同步显示（editorId）、画笔默认 | S1/S3 |
| 1.2.55 | 我的指令（选中文字跑已保存指令）、AI 屏幕感知、智能剪贴板、响应式设置 | S7 |
| 1.2.56 | 键盘口袋磁盘占用显示、ZIP 复用、过期传输清理 | S8 |
| 1.2.57 | 桌面临时暂存台（拖到刘海收集素材、自动收集、清空确认） | S8（Win 重设计） |
| 1.2.58 | 首次启动跟随系统语言（system/en/zh-CN） | S9 |
| 1.2.59 | 默认侧栏 [studio,key-buddy,codex,library]、键盘搭子桌面猫（KICK75，vision 生成外观） | S8 |

## 二、批次划分

依赖顺序：S1 → S2 → S3 是地基（纯 .mjs/TS 可合并验证）；S4/S5 深入 HIDBridge 协议；S6–S8 是新功能 Win 原生实现（每批独立可发布）；S9 收尾。

### S1 shared 层（地基批，无新 UI 入口）——规模：小-中（~900 行 + 8 测试文件）
- 拷贝新增：agent-cohort.mjs/.d.mts、holiday-lighting.mjs、silhouette-lighting.mjs、key-buddy-kick75.svg
- 合并修改：sidebar-features.mjs/.d.mts（8 个新 FeatureId + 新默认 DEFAULT_SIDEBAR_FEATURES=['studio','key-buddy','codex','library'] + deactivateHiddenFeatures）、keyboard-models.mjs/.d.mts（qualifiedFirmware→2.0.0.7，新增 qualifiedFirmwares 数组）、presets.mjs（圣诞 6 预设 + Bad Apple + 移除 comet/rain/scan + heart #DC1210 + starlight #DC9B1F）、preset-names.mjs（退役预设保留标题 + Bad Apple 旧名映射）、layout.mjs（heart(color) 参数化）、i18n.mjs（+37 key）、selection-messages.json、firmware-onboarding.mjs/.d.mts
- **教训执行**：i18n 合并锚点用 `indexOf('\n};')`；合并后立即 `import()` 冒烟；Win 独有 key 不得丢失（对照当前文件）
- 测试：presets、agent-cohort(新)、sidebar-features、i18n-english、interface-language(新)、artwork-color-wheel、multi-layout、retired-appearance-storage —— 全部用 Mac 版文件（断言新基线，批内自洽）
- 验收：npm test 全绿 + UI 构建过。注意：shared 新默认含 key-buddy 但 UI 尚未接线 → Win 的 FeatureCenter 渲染由 S3 补齐，S1 阶段 UI 测试按现状通过即可（不引入 UI 改动）

### S2 server 层（Mac 基座 + Win 适配合并）——规模：中（~550 行 + 15 测试文件；main.mjs 高风险）
- AgentCohort 接线：codex.mjs（aggregate 观察 2000 行上限/scope evidence/confirmedMissing/explicitSuccess/invalidEvents/settled）、claude-code.mjs（cohort + spoolComplete）、codex-event-tail.mjs（settled/invalidEvents/isValidLine/onGap）、codex-shortcuts.mjs（PhysicalPressGate.seen）
- codex-writers.mjs：Mac 加固合并，**保留 Win32 短路 return null**（现有适配）
- firmware.mjs：VERIFIED 2.0.0.7、FIRMWARE_URL drive.nuphy.io 修正、manifest releaseNotes 解析 + pairedReceiverUpdate、qualifiedVersions
- hardware.mjs：error.hardwareOperation 标记、armConnectionWake expectedProfile + board-sleep-lease 失败恢复链、restore() verifiedRestorationScopes + sideRecoveryPending/lightingRecoveryPending
- connection-wake.mjs：ticket.profile
- storage.mjs：defaultSettings language:"system"、codexLightZone/claudeLightZone、codex/claudeCommandKeysEnabled、restoreSidebarFeatures（keyboard-click 移除）、deactivateHiddenFeatures、pendingFeatureOffCommit、sidebar 文件与库文件分离提交
- sidebar-migration.mjs（dock-scenes/voice-input 证据检测 + 新默认合并）+ 新增 sidebar-runtime.mjs（assertNativeFeaturesOffBeforeAdding）
- **main.mjs（最大合并 ~466 行）**：syncAgentSide/sideSnapshot/sidePauseReason/releaseAgentSide/updateSide(agent)、wakeFailureBarriers、agentOffOutputPending、interfaceSettings + AIR_STUDIO_SYSTEM_LANGUAGE、command() sidebarFeatures 清理分支 + editorId（preview/play/triggerArm/endEditorLighting）+ 功能中心 gate、codexGesture duplicate-press、activeAgentBindings/bindingScope、keyRecoveryInProgress、`<html>` lang 替换。**保留全部 Win 适配**（IS_WIN 9 处、STDIN_EXIT、screen 门控、watchNativeParent、APPDATA runtime.json 原子写）
- 测试：agent-side-service(新)、agent-cohort(已在 S1)、codex-first-snapshot/scope-epoch/scope-evidence/scope-recovery/writer-identity(新)、codex、codex-whole、hardware、connection-wake-service、firmware、key-recovery-service、trigger、bluetooth-input、native-updater、update-notices、settings-about-updates
- 验收：npm test 全绿；`server` 冒烟启动

### S3 UI 层（直拷 + 接线）——规模：中（60 文件 +2125 行；桥 shim 已就绪故风险低于预期）
- 新增 22 文件：AgentSideLighting、AssistSettings、ColorPicker、DesktopToolsSettings、DockScenes、FirmwareManagement、KeyBuddySettings、MySelectionCommands、ScreenReplay、VoiceControl、VoiceInput（tsx）+ 对应 css + useAgentPreviewFit.ts + voice-control-actions.ts
- 修改接线：App.tsx（8 个新 Page + navigate 分发）、FeatureCenter.tsx（9 个新功能卡片）、Settings.tsx（语言"跟随系统"、外观）、AgentLighting/AgentDashboard/AgentTabs（agentLightZone 侧灯分支）、Studio/Library/UnifiedLibrary（editorId 同步、新预设、退役预设）、FirmwareStatus（releaseNotes/接收器提示）、Device/Keyboard/GamePanel/AudioPanel/KeyboardPocketLab/SelectionLab/DragConvertLab/TypingSounds/StartupGuide/UpdatePreferences/primitives/types/i18n.ts/presets.ts/index.html
- **桥适配（重要修正）**：Win 壳 webview.rs 已实现 `window.webkit.messageHandlers` 兼容 shim（L18-50，Promise 形态 `__airReply(id, ok, value, errorText)`），现有 handlers：audioControl/codexKeys/typingSounds/keyboardPocket/dragConvert/selectionLab/appUpdate → **UI 代码中的 `window.webkit.messageHandlers.*` 调用原样保留，不改 UI**；只需在 webview.rs L49 handlers 表 + L289 match 分发注册新名字：voiceInput、voiceControl、colorPicker、keyBuddy、desktopTools、assistTools、screenReplay、mySelectionCommands、dockScenes（对应 Mac AppHost.swift L735-752 消息名）；S3 阶段未实现的 op 先返回 promise rejection 占位（错误文案用 Mac 中文原文），S6–S8 逐批补真实现
- 测试：voice-input-ui(新+fixture)、agent-mode-ui、agent-audio-workspace、lighting-preferences-ui、library-cross-preview、library-direct-play、first-run、device-onboarding、music-host、typing-sounds-ui、typing-cross、official-driver-url
- 验收：npm test 全绿 + `tsc`/UI 构建过

### S4 固件 2.0.0.7 适配（HIDBridge）——规模：小-中（静态比对为主）
- keyboard-models qualifiedFirmwares 已在 S1 → 检查 HIDBridge protocol/ops 对 2.0.0.7 的能力协商（B5 多键盘协议基础）；sideWholeZone capability 上报
- 静态比对清单：Mac native/HIDBridge.swift（+此版修改）中 2.0.0.7 相关分支 vs Win hidbridge protocol.rs/ops.rs/device.rs；docs/RELEASE_1.2.50.md 的"USB 灯控与功能键"章节
- F4 临时键位升级确认恢复：previewFunctionKeyRecovery/confirmFunctionKeyRecovery 的 keyRecoveryInProgress 加固（S2 main.mjs 已含）→ HIDBridge ops 对应 op 校验
- 固件 releaseNotes 透传（S2 firmware.mjs 已含）→ Device/FirmwareManagement UI（S3 已含）
- 测试：cargo test + self-test；tests/firmware、firmware-onboarding、official-driver-url
- 风险：本机无键盘，2.0.0.7 协议差异只能静态比对 Mac HIDBridge.swift + docs/RELEASE_1.2.50.md，真机项列入阶段 B 验收清单

### S5 侧灯状态模式（Air75 V3 USB 侧灯）——规模：中（HIDBridge journal 扩展）
- server 侧（S2 已合）：syncAgentSide 租约/恢复链
- HIDBridge（Rust）：`side` op 扩展（agent 模式参数、expectedProfile、restore 语义）、board-sleep-lease 与 side 恢复 journal（Mac: HIDBridge.swift + restore nested sleepRestoration 对应）
- 行为：侧灯跟踪 AgentCohort 状态（五色 AGENT_COHORT_COLORS）、侧灯模式释放任务键仅保留命令键（bindingScope）、侧灯与游戏/触发/音频/配额灯的互斥（muteGameSide/quotaSide 抑制）
- 测试：cargo test（cohort 逻辑在 shared 已被 mjs 测试覆盖；HIDBridge 侧重 journal/restore 校验）+ self-test
- 验收：无键盘环境以 self-test + npm test agent-side-service 全绿为准，真机项记录到 RELEASE_QA

### S6 语音输入（voice-input，Win 原生批）——规模：大（Rust 新模块，录音+网络 API+状态机）
- Mac 参考：native/voice-input 17 文件 3761 行 Swift（AVAudioEngine 录音、VoiceAPI multipart 上传、流式 ASR、VoiceInsertion 文本插入）
- Win 设计：壳 Rust 模块 `voiceinput/`
  - 录音：cpal/WASAPI 采集 WAV（16k/单声道）；流式转写降级为整段文件转写（Mac 支持两种，Win 先做文件转写）
  - 转写 API：VoiceAPI 的 provider 协议（OpenAI 兼容 multipart / DeepSeek / 阿里云百炼 / SiliconFlow）在**壳内 reqwest 实现**或下沉 server node（建议：credentialScope 隔离沿用 selection-ai 模式，密钥不落明文 settings）
  - 文字整理：复用已配置「模型与 API」服务（server 端 selection-ai 的 AIRequestBuilder 扩展 prompt）
  - 插入：SendInput 粘贴（pocket 已有）+ 失败自动复制（1.2.49 行为）
  - 触发：快捷键（LL 钩子 hotkey.rs 已有）+ 鼠标侧键（selection/dragconvert 钩子经验）；与智能框选侧键冲突检测
  - 数据：voice-input/enabled、voice-input/settings.json、个人词库；assets/voice-input（cleanup-prompt.txt、service-presets.json）拷贝
  - 麦克风选择：WASAPI 枚举
- UI：VoiceInput.tsx + 词库面板（S3 已直拷，本批接桥）
- sidebar-runtime 断言：移除 voice-input 时先确认 enabled=false 落盘
- 测试：voice-input-ui、helpers/voice-input-fixture、connection-wake-service；cargo test（录音/状态机单测）

### S7 框选系增强：我的指令 + 智能剪贴板 + 屏幕感知 + 取色器 + 语音控制 + 回放——规模：大（S7a 中 + S7b 大，回放含 MF 编码为全新技术点）
按依赖拆两步提交：S7a 框选增强（server+UI 先行）、S7b Win 原生。

- **S7a 我的指令（my-commands，962 行 Swift + server/UI）**：选中文字跑已保存指令、核对原文/追问/复制。Win：selection-ai.mjs 扩展指令库存储（my-commands 目录）+ selection 浮窗动作扩展（滚轮切动作已有）+ shared/selection-messages.json 新文案（S1 已合）；MySelectionCommands.tsx 接线
- **S7a 智能剪贴板（assist ClipSearch/AssistHistory/ClipboardArchive）**：剪贴板本地历史搜索/收藏/复制保窗/交给模型处理。Win：壳监听 clipboard 更新（pocket clipboard.rs 经验）+ 历史存储 + AssistSettings.tsx 面板；Mac 专属富文本归档格式按 Win 剪贴板四格式（pocket zip.rs 经验）
- **S7a 屏幕感知（AssistScreenCapture）**：文字/语音提问"鼠标所在显示器可见窗口/单窗口/框选区域"。Win：DXGI capture（selection 已有 capture_region_png）+ 窗口枚举（win.rs）+ selection-ai 视觉协议
- **S7b 取色器（LabColorPicker 216 行 + ColorPickerNotice）**：DXGI 全屏取样 + 置顶放大镜小窗（tao/GDI）+ HEX 复制 + 屏幕顶部结果提示；快捷键注册（hotkey.rs）含鼠标侧键
- **S7b 语音控制（LabVoiceControl 295 行）降级方案**：Mac 用 SFSpeechRecognizer 本机转写；Win 无等价本机 API（Windows.Media.SpeechRecognition 中文可用但需 WinRT，质量有限）→ **降级：指令转写复用 S6 的云端 ASR 通道**；指令解析在 UI voice-control-actions.ts（298 行，纯 TS 可直拷）+ server 模型理解；控制目标：侧栏功能增删/开关/页面切换/亮度音量（音量走壳端点）
- **S7b Instant Replay（replay 462 行）**：Mac 用 ScreenCaptureKit；**Win 已决策：DXGI Desktop Duplication 环形缓冲（内存帧队列 15s）+ Media Foundation 编码 MP4**（Rust windows crate，Sink Writer H.264；不依赖 ffmpeg）。保存到 `视频\NuPhy Lab\Replays`；锁屏/关闭清空未保存缓冲
- 测试：agent-side-service、check-selection-host（Win 适配）、native-hotkeys；cargo test

### S8 Pocket 增强 + 桌面临时暂存台 + 键盘搭子——规模：大（暂存台/KeyBuddy 均为 Win 重设计）
- **Pocket 磁盘管理（1.2.56）**：PocketTransferReferences.swift 对应 → 壳 pocket 模块扩展（ZIP 复用指纹、占用统计、启动/唤醒/每小时清理；槽位/Undo/剪贴板历史引用保留）；KeyboardPocketLab.tsx 显示占用（S3 已拷）
- **桌面临时暂存台（DesktopShelf，workspace-tools 约 2900 行中的主力）**：Mac 拖到刘海收纳。Win 重设计：**屏幕边缘热区拖放**（dragconvert IDropTarget 经验）+ 多选拖出/本地批处理（dragconvert engine 13 动作复用）/交 AI（selection-ai）；自动收集开关（来源目录/目标台/文件类型监视）；清空确认含 Esc 恢复；Mac qa/desktop-tools fixture 不移植
- **键盘搭子 KeyBuddy**：桌面猫在 KICK75 上敲键/伸爪够鼠标。Win：独立透明置顶 wry 窗口加载 key-buddy-kick75.svg（S1 已拷）+ CSS 动画（key-buddy.css S3 已拷）；LL 钩子键盘/鼠标事件经桥驱动；5 只内置猫 + vision 模型从照片生成外观（selection-ai 视觉协议）；KeyBuddySettings.tsx 接线
- 测试：pocket ControllerTests/FolderTransferTests 对应 cargo 测试扩展 + npm（check-pocket-folder-transfer Win 适配）

### S9 语言跟随系统 + 侧栏默认 + 收尾发布——规模：小-中
- **语言**：settings.language="system"（S2 storage 已含）→ 壳 worker.rs 传 AIR_STUDIO_SYSTEM_LANGUAGE（宿主 UI 语言：Win 用 `GetUserDefaultUILanguage` 映射 en/zh-CN）→ server interfaceSettings + UI 跟随；interface-language、i18n-english、first-run 测试
- **默认侧栏**：Win 侧默认列表 = Mac 顺序去掉未实现项（如 dock-scenes、未启用批次的 key-buddy）——shared 层 DEFAULT_SIDEBAR_FEATURES 在 Win 侧过一层 Win 过滤（避免引用未实现功能导致空面板）；升级保留用户已保存侧栏
- **dock-scenes 决策落地**：不移植（macOS Dock 专属 API；Windows 任务栏 pin 管理无公开稳定 API）→ FeatureCenter 不显示卡片、id 保留在 FEATURE_IDS 仅供校验兼容
- 版本号决策：**已确认对齐 Mac 版本 → 1.2.59**（package.json / shell Cargo.toml / signing.json 三处一致）。**updater 兼容性核对**：1.0.12 → 1.2.59 为数值上升，Ed25519 feed 状态机与 Inno 静默升级路径按现有 qa-updater-win 用例回归
- 打包：prepare-appcast-win 签名链照旧；release notes 取 updates/release-notes/1.2.48–59.json 摘要重写为 Win 版说明（只含已实现项，如实标注降级/未移植）
- 全量验收：npm test 全绿（目标 ≥950 项）、cargo test 全绿、self-test、UI 构建、release/win 便携 zip + setup.exe
- 文档：docs/RELEASE_QA 清单新增侧灯/固件 2.0.0.7/语音输入真机项；收尾清理 d:\MyApp\_mac_ref_259 worktree（git worktree remove）

## 三、平台适配总原则
1. Mac 基座优先：server/shared/UI 直拷或按 diff 合并，Win 适配全部用显式标记保留（IS_WIN / process.platform / 注释锚点），合并后 `git diff` 规范化换行再比对
2. Swift native → Rust 壳重写：行为语义对齐（含错误文案 i18n key 复用 Mac 中文文案），协议/文件格式（*.json、enabled 文件）与 Mac 保持一致以便共享存储布局
3. 每个 native 功能有对应 `sidebar-features.json` 开关 + sidebar-runtime 的"先关后加"断言（防崩溃后开关漂移）
4. 本机无键盘：所有硬件相关验证以 self-test + npm test + Mac 文档静态比对为准，真机项集中记录到阶段 B RELEASE_QA
5. 降级必须如实标注（UI 文案 + release notes），不伪装

## 三A、统一验证命令（每批收尾执行）
```
npm test                                   # node --test --test-concurrency=1 tests/*.test.mjs（保持并发=1）
npm run build:ui                           # UI 构建过（S1/S3 后必须）
cd native-win && node ../scripts/cargo-win.mjs test && cd ..   # cargo test（必须在 native-win 目录下跑——已知教训）
node native-win/hidbridge 产出的 self-test  # hidbridge --self-test（S4/S5 后）
node scripts/copy-native-win.mjs           # 构建后产物拷贝（打包前）
```
- 提交规范：`S1: sync shared layer from Mac 1.2.59` 式单行主题 + 正文列关键点；每批独立提交可回滚
- 测试文件策略：S1/S2/S3 直接采用 Mac 版测试文件（断言与新基线一致，批内自洽）；Win 独有行为（STDIN_EXIT、screen 门控等）在现有 Win 测试中保留

## 四、明确不移植 / 降级清单（决策点）
| 项 | Mac 实现 | Win 决策 |
|---|---|---|
| Dock 场景 | NSWorkspace Dock pinned apps | **不移植**（S9 隐藏入口） |
| 语音控制本机转写 | SFSpeechRecognizer | 降级云端 ASR（复用 S6 通道） |
| Instant Replay MP4 | ScreenCaptureKit + 编码 | **已决策：DXGI 环形缓冲 + Media Foundation 完整实现**（S7b 含视频编码，预算充足工作量） |
| 刘海拖放/刘海 UI（VoiceNotch/SelectionNotch 新增部分） | 刘海 | Win 屏幕边缘热区/浮窗替代 |
| 取色放大镜 | Mac 放大镜 | tao/GDI 小窗重实现 |
| qa/desktop-tools（Mac QA fixture） | Swift/python fixture | 不移植，cargo/npm 测试替代 |
| KeyBuddy 鼠标跟随细节 | AppKit | wry 透明窗 + CSS 动画重实现 |

## 五、风险与教训清单（执行时逐条核对）
1. main.mjs 合并是最大风险（Mac +466 行 × Win 9 处适配标记）：先 diff 规范化换行，逐 hunk 手工合并，禁止整文件覆盖
2. i18n.mjs 合并锚点 `indexOf('\n};')`；合并后 import() 冒烟；Win 独有 key 清点
3. storage.mjs sidebar 文件与 library 提交顺序变化 + pendingFeatureOffCommit：关注 Win storage 测试（sidebar-features.test.mjs）时序断言
4. codex-writers 保留 win32 短路；codex-writer-identity 测试在 Win 可能整文件 skip（对齐现有平台跳过模式）
5. qualifiedFirmwares 数组让 firmware.test.mjs 断言变化（2.0.0.7 + 1.0.23.6 双合格）
6. DEFAULT_SIDEBAR_FEATURES 引用 key-buddy：S1 已用 Mac 版测试自洽；风险集中在 S3——App/FeatureCenter 直拷后 UI 测试断言 9 个新卡片，此时壳占位 op 已注册即可通过；若 S3 提交前有 UI 测试失败，核对是渲染断言还是桥缺失
7. 新增 op（endEditorLighting、side agent 参数等）在壳 __airReply 转发表登记；connection-wake profile 字段需 HIDBridge 状态上报一致
8. npm test 时序敏感：package.json test-concurrency=1 保持
9. 每批提交独立可回滚；提交信息按 B 批次惯例

## 六、进度跟踪

| 批次 | 内容 | 状态 | 提交 | 备注 |
|---|---|---|---|---|
| S1 | shared 层 + 新预设/Bad Apple | 已完成 | 4f0c95f | sidebar-migration 提前并入 |
| S2 | server 层（cohort/侧灯租约/语言/侧栏清理） | 已完成 | 见 S2 提交 | 侧灯模型测试移交 S5 |
| S3 | UI 层 22 新 + 接线 | 已完成 | c179e8b | 桥 shim 占位拒绝；settings-about-updates.test 已恢复 |
| S4 | 固件 2.0.0.7（HIDBridge） | 已完成 | 129e2b7 | F4 键位租约不移植（macOS 专属） |
| S5 | 侧灯状态模式（HIDBridge journal） | 已完成 | 5bbc86b | B3 画面跟随废弃，切 sideOnly 所有权模型 |
| S6 | 语音输入 Win 原生 | 已完成 | 第 1–3 批（第 3 批 abb67b7） | 第 3 批：LL 键鼠钩子/快捷键录制/冲突检查/分块转写/state 推送（file 转写，realtime 降级） |
| S7a | 我的指令 + 智能剪贴板 + 屏幕感知（server/UI） | 已完成 | 2033c65（我的指令）/ a8b36d5（剪贴板）/ 见屏幕感知提交 | 3/3 屏幕感知：DXGI 捕获+原生问答浮窗+流式提问 |
| S7b | 取色器 + 语音控制 + 回放（Win 原生，含降级决策） | 已完成 | b9643c3（取色器）/ 9204e49+76a2ffe（语音控制）/ 见回放执行记录 | 全部完成；回放含 MF 真实编码集成测试 |
| S8 | Pocket 磁盘管理 + 暂存台 + KeyBuddy | 已完成 | d2853ea（1/3）/ 5840377（2/3）/ ef586ee（3/3） | 暂存台=屏幕边缘热区+GDI 面板；KeyBuddy=wry 透明窗+JS 动画引擎 |
| S9 | 语言/默认侧栏/收尾发布 | 已完成 | 186486a（代码）/ 打包提交见执行记录 | 版本号 1.2.59；dock-scenes 决策落地（卡片隐藏+存储过滤）；公钥内嵌 |

## 七、执行记录
（执行时逐批追加，格式如下）
```
### S1 执行记录（2026-11-28）
- 完成内容：shared 层 5 新增 + 12 合并（含 sidebar-migration.mjs 提前并入）、7 个测试换 Mac 1.2.59 版、i18n 补 2 个 Win 独有翻译、App.tsx 最小判空适配
- 提交：7d14154 docs 计划文档；4f0c95f S1
- 验证：npm test 791 项（774 过 / 0 败 / 17 平台跳过）/ build:ui 过
- 偏离计划：①sidebar-migration.mjs 从 S2 提前到 S1（新默认强耦合）②sidebar-features/firmware 测试移交 S2（依赖 storage/FirmwareChecker 新语义）③interface-language/retired-appearance-storage 移交 S2（计划原列 S1）④i18n-english 发现 2 个 Win 独有 UI 串缺翻译已补

### S2 执行记录（2026-11-28）
- 完成内容：server 层 5 整拷 + 7 合并（main.mjs 用 git merge-file 三方合并，仅 2 处冲突手工解决）；测试 13 个换 Mac 1.2.59 版 + helper 三方合并（fake-service/app-draft-fixture/source-ui-vm）；storage 补 airTopRightModule 读兼容；ui/index.html 裸 <html>（跟随系统语言注入）
- 验证：npm test 922 项（897 过 / 0 确定性失败 / 23 跳过）/ build:ui 过 / server 冒烟启动过
- 偏离计划：①agent-side-service.test 整体移交 S5（Mac 1.2.59 新侧灯所有权模型与 B3 画面跟随契约冲突，实测禁用 syncSideFrame 即通过）②connection-wake-service 5 个子测试与 codex-whole 1 个子测试 win32 跳过（同因）③settings-about-updates.test 移交 S3（断言 Settings.tsx 新布局）④fake-service 新增 gameStart gate 自动补 game（Mac 1.2.59 自身部分测试缺 provision，实测加 game 后通过；sidebar-features 测试用 autoProvisionGame:false 关闭）⑤codex 系测试 /usr/bin/sqlite3 → node:sqlite 同步引擎（Mac 分支保留）⑥已知偶发沿用：connection-wake-service 高负载 ECONNREFUSED（B7d 记录）

### S3 执行记录（2026-11-28）
- 完成内容：UI 层 22 个新文件 + 34 个 47/59 无差异文件直拷；App.tsx/AudioPanel.tsx/Settings.tsx 三方合并（App 2 处、AudioPanel 融合 Win screenMode 条件标题与 Mac voice-control 属性、Settings 2 处冲突融合 Win 外观行与 Mac languagePreference 三选项）；ui/index.html 采用 Mac 1.2.59 版；assets/voice-input/ 两文件 LF 归一化后直拷；webview.rs 桥 shim 注册 9 个新消息名并以 reply_error 占位拒绝（dockScenes/voiceInput/voiceControl/colorPicker/keyBuddy/desktopTools/assistTools/screenReplay/mySelectionCommands，S6/S7/S8 接线前统一提示「即将提供」）；测试 9 个新拷 + settings-about-updates.test 恢复（S2 移交）
- 验证：npm test 1014 项（988 过 / 0 确定性失败 / 2 已知 flake / 24 跳过）/ build:ui 过 / cargo check 过
- 偏离计划：①app-draft-protection.test.mjs 在 1.2.59 差异清单（M）但初次漏拷，已补 Mac 1.2.59 版——Mac 将 open 路径从「先 stop 后 play」改为「open 直接 play、仅 new 发 stop」，测试语义同步（stop failure→output failure、pending stop→pending play 等 11 行）②function-key-recovery-ui 测试补 ./FirmwareManagement mock（Device.tsx 新增固件管理导入）③lighting-preferences-ui/agent-audio-workspace 补 Mac 1.2.59 自身缺失的 mock（AppUpdate/useAgentPreviewFit/screen-ambient stub）④App.tsx S1 临时防护（手工保留 codexKeys import）被 S3 正式接线取代⑤settings-about-updates 语言选项断言按 value 过滤后取前 3 项（Win 外观行的 system 选项 value 相同）⑥已知 flake：connection-wake-service 2 个（playing 1800ms 计时窗口 + ECONNREFUSED 127.0.0.1，单跑 72/72 全过，与 B7d 记录一致）

### S4 执行记录（2026-11-28）
- 完成内容：HIDBridge 2.0.0.7（AIRLINK）固件支持——protocol.rs 新增 is_air_link_firmware（exact [0,0,2,0xaa,7,0]）/has_air_preset_aliases/stable_air_link_main_color/require_restorable_main_color（AIRLINK_ORIGINAL_MODE_UNVERIFIED、AIRLINK_COLOR_RESTORE_UNVERIFIED），state_length AIRLINK→22 字节、supports_per_key AIRLINK 直通、states_match 侧灯 palette 豁免改用 alias；device.rs write_state_verified 前置主色可恢复校验、ensure_backup 原始状态 original 校验、2 处 exact_main_color_input 条件改 has_air_preset_aliases；selftest.rs 新增 test_air_link_color_guard（7 场景：unstableArm/unstableWake/customOriginal 拒绝接管零写入 + side fail-closed + stableRed/Cyan/Yellow 完整 arm→restore 往返）；capabilities.sideWholeZone 已就绪（Win device.rs 既有）
- 静态比对结论：Mac 1.2.59 HIDBridge.swift 747 行改动中，S4 范围 = S4 enum 8 处 + writeStateVerified 前置校验；其余（LightingBackup.sideOnly schema 2、ensureBackup/setSide/restoreSide/restore 的 expectedProfile 重构、ensureBackup retained 分支校验、restore 内 requireRestorableMainColor）归 S5；F4 功能键租约与 isKnownAirFunctionKeyUpgrade 升级恢复（verifyFunctionKeyTransaction/writeFunctionKey 重排、preview checks 放宽、audit firmwareUpgrade 字段）为 macOS 键位映射专属，Win ops 层以 UNSUPPORTED 拒绝（既有），不移植
- 验证：cargo test 10/10 过（含新 self-test 场景）；npm test 侧 tests/firmware、firmware-onboarding、official-driver-url 已随 S3 全量通过
- 偏离计划：①F4 键位租约/升级恢复整块不移植（Windows 无 macOS 键位映射，selftest 未移植 testAirLinkKeyRecovery 18 场景）②Win 无 HIDBridge armConnectionWake（连接唤醒准备在 server 层），selftest 的 wake 场景用普通 arm 覆盖同一 ensure_backup 守卫③retainedWake/retainedRestore 两个 journal 场景随 S5 的 ensure_backup/restore 重构落地④side 场景语义差异：Win S4 对不确定主色的侧灯接管 fail-closed 拒绝（Mac 1.2.59 side-only lease 允许），S5 引入 sideOnly lease 后对齐⑤expectedProfile 参数族（JSONServer 层 armConnectionWake/acquireBoardSleepLease/side/restore）随 S5 落地

### S5 执行记录（2026-11-28）
- 提交：5bbc86b S5

### S6 执行记录（2026-11-28，第 1 批：设置/凭据/桥契约骨架）
- 完成内容：壳新模块 native-win/shell/src/voiceinput/——settings.rs（VoiceSettings 全字段 camelCase JSON 兼容 Mac settings.json + validated() 校验逐条对齐 Mac + Windows Credential Manager CredReadW/CredWriteW/CredDeleteW 直接绑定替代 Keychain，account="cleanup|origin"/"asr|origin"、keyStatus/credentialOrigins/validateKeyDestinations 平价）+ mod.rs（worker 线程 + 全部 20 个桥 action 契约：ready/enabled/leave/toggleRecording/cancelRecording/refreshPermissions/armInputTest/requestMicrophone/recordShortcut/cancelShortcut/saveDictionary/savePrompt/setMicrophone/openAlibabaKeyHelp/requestKeyStatus/saveSettings/copyResult/clearResult；每次 reply 携带完整 state 快照，字段与 Mac state() 对齐；saveSettings 先校验后按 origin 绑定写凭据再落盘；copyResult 复用 pocket clipboard）；main.rs 注册 mod + assets 辅助 + spawn；webview.rs voiceInput 桥从 PENDING_BRIDGES 移除并分流 worker；UI 文案 macOS 钥匙串 → Windows 凭据管理器
- 待续（第 2 批）：WASAPI 录音管线（16k WAV + 电平）、ureq 转写/整理 API（multipart/alibaba input_audio/responses/chat 协议 + 分块）、SendInput 粘贴插入 + 失败复制、快捷键 LL 钩子转发 HotkeyToggle、cargo 单测

### S6 第 2 批执行记录（2026-11-28）
- 完成内容：capture.rs（WASAPI 共享模式捕获选定麦克风/系统默认设备 → 线性重采样 16k 单声道 f32 → 44 字节头 16bit PCM WAV；电平/时长经 CaptureHandle 原子量共享；15 分钟上限；device 枚举供 UI）+ api.rs（ureq redirects(0) + Bearer + 1MiB 响应上限；multipart openai/deepseek（gpt-transcribe keywords[]、其余 prompt 词表、siliconflow 仅 file/model）+ alibaba input_audio base64 JSON；cleanup responses/chat 协议含 service_tier/reasoning/enable_thinking 分支；错误文案复用 Mac 中文）+ insertion.rs（pocket clipboard 写文本 + send_copy_paste Ctrl+V；粘贴失败回退已复制）；mod.rs 管线接线（Op::CaptureDone、start_recording→capture 线程、finish_recording→stop、complete_session=transcribe→cleanup→insert、insert_pending 的 pending 阶段二次触发、read_session_keys 凭据链）
- 验证：cargo test 全绿（hidbridge 10 + keymap 6 + shell 122）
- 待续（第 3 批）：快捷键/鼠标侧键 LL 钩子转发（Op::HotkeyToggle 目前仅 UI 按钮/试录触发）、录音线程电平接入 state 快照、分块转写（超长录音按 Mac VoiceAudioChunks 计划切分）、cargo voiceinput 单测（settings 校验/api 解析/wav 头/resample）、setMicrophone/openAlibabaKeyHelp/openAccessibility 的 Win 等价实现、requestKeyStatus 的 keyOrigins 绑定校验落地
- 偏离计划：①DeepSeek ASR 音频格式校验按 Win 侧统一输出 16bit WAV（Mac 校验 wav/ogg，Win 恒 wav 天然满足，错误分支保留）②clipboard 粘贴不回滚（Mac 粘贴后恢复剪贴板，Win 留文案标注 1.2.49 复制回退语义）
- 验证：cargo check 过（9 个未接线警告）；voice-input-ui + sidebar-runtime 20/20 过
- 偏离计划：①realtime 流式转写按计划降级为 file 模式（asrMode 保留字段，捕获时按 file 处理）②speculativeCleanup 预取随 realtime 降级暂缓 ③Win 快捷键语义改用 VK 码 + MOD_* flags（Mac Carbon 码不适用），校验保留 Esc/CapsLock/鼠标左右中键禁止

### S5 执行记录（2026-11-28，侧灯 sideOnly lease，补记详细内容）
- 完成内容：侧灯所有权模型切换到 Mac 1.2.59 sideOnly lease——
  - journal.rs：LightingBackup.sideOnly 字段 + schema 2（side-only 租约无 customColors；legacy schema-1 读者拒收 schema 2）
  - protocol.rs：新增 owned_state_matches（22 字节键盘自有段 17..22 与 alias byte 5 按 observed 保留；restore/arm 写验证从全字节 states_match 换为 owned 比较，补齐 Win 1.2.47 移植缺口）
  - device.rs：ensure_backup(side_only, expected_profile) 重构（retained 分支主租约 require_restorable_main_color(original:true)；sideOnly 跳过主色守卫）；write_side_state_verified/side_state_matches/finish_side_lease/require_expected_lighting_profile/merged_expected_lighting_profile/require_owned_lighting_profile；request() 对 D6/D8 前置 expectedProfile fence；read_state 内部 fence；select_recovery_profile 追踪 profile_recovery_pending（changedProfile 语义）；status/connect 暴露 sideRecoveryPending/lightingRecoveryPending；set_side 走 sideOnly 租约（失败仅回滚侧灯区，主租约保留）；restore_side(expected_profile)（verify/写侧灯段/requireOwned/finish 租约）；restore(expected_profile) 重构（merged fence、断连 DEVICE_NOT_FOUND 保留 journal、sideOnly 分支走 restoreSide、全量恢复前 require_restorable_main_color(original:true)、删 journal 前 refresh+requireExpected+requireOwned、返回值补 lightingProfile）；rollback_error/disconnect/shutdown 按 journal profile 回滚并上报 retainedURL；删除 sync_side（B3 画面跟随废弃）
  - ops.rs：side/restore 解析 expectedProfile（INVALID_SIDE/INVALID_RESTORE）；删除 sideSync op
  - server/main.mjs：删除 syncSideFrame/frameSideTarget/sideSync 状态与 output() 两处调用；muteGameSide 撤销 win32 no-op（恢复 Mac mute 黑色语义）
  - selftest.rs：test_side_sync 重写为 test_side_lease（6 结局 off/disconnect/shutdown/reconnect/rollback/promote 的侧灯独立租约 + 双 profile 独立休眠租约 + expectedProfile fence 拒绝零写入；Board 按 profile 分离 state）；test_air_link_color_guard 的 side 场景从 fail-closed 改为 sideOnly 成功（Mac 语义对齐）
- 测试：恢复 agent-side-service.test.mjs（37/37）、connection-wake-service 4 处 win32 skip、codex-whole 1 处；改写 B3 契约测试为 1.2.59 所有权语义（side-sync 4 项、main-recovery 3 项 arm→mute→paint 时序、lighting-power 睡眠 mute、arcade 2 项、trigger 2 项、lighting-ownership 按模式区分 mute/保留）；connection-wake fixture 种子 LEGACY codexCommandIds 跳过 helper 注入（Win server tick 与注入竞争会取消 wake，值保持一致）
- 验证：cargo test 10/10；npm test 1053 项（1033 过 / 0 失败 / 20 跳过）/ cargo check 过
- 偏离计划：①board-sleep-lease（F3/F5）与 armConnectionWake 的 Rust 原生实现不落地：Win capabilities 不暴露 connectionWake/boardSleepLease，server 层 hardware.arm/restore 的调用经 capability 门控降级（真机项记入阶段 B RELEASE_QA）；fake 层已完整模拟链路，connection-wake-service 全量走 fake 壳②restore(expectedProfile) 对断连设备抛 DEVICE_NOT_FOUND 并保留 journal（Mac 1.2.59 fence 语义），替代 Win 1.2.47 的静默重连恢复；currentProfile 显式恢复路径不变③restore 写验证由 states_match 切换为 owned_state_matches（ownedStateMatches 在 Mac 1.2.47 已存在，属 S5 重构传递性依赖）④muteGameSide 的 win32 分支删除后，agent 主画布/游戏/触发/音频/睡眠共用电量黑 mute，编辑器 static/animation（editorId）保留侧灯原状——对应 Mac agentLightingPauseReason 的 editing 语义

### S6 第 3 批执行记录（2026-11-28）
- 完成内容：语音输入 Win 原生批收官——
  - hotkeys.rs（新 ~430 行）：独立 WH_KEYBOARD_LL + WH_MOUSE_LL 双钩子（单线程托管，pocket/dragconvert/selection 模式）；键盘 VK+MOD_* 精确匹配（extra modifier 含 Win 键一律不触发）、鼠标 XBUTTON1/2+修饰键；LLKHF_INJECTED 过滤（自身粘贴/HIDBridge 注入不触发）；纯匹配器 handle_key_event/handle_mouse_event + 6 个单测
  - 快捷键录制闭环：recordShortcut → 钩子录制会话（吞键，Esc 取消，XBUTTON1/2 可录）→ Op::Recorded → apply_shortcut（valid_shortcut → conflict_issue → validated → 落盘 → sync_hook_config 重新布防）；15s 看门狗 Op::RecordTimeout；setShortcut 直接载荷路径
  - 冲突检查（VoiceConflictPolicy.issue 精简平价）：无修饰键撞 codex 槽位（「此快捷键已用于 AI 助手…」）、键盘组合同 trigger+同修饰撞智能框选（「此快捷键已用于智能框选…」）；selection::spawn 改为返回 (handle, core) 供 voiceinput::ConflictContext 读取
  - mod.rs：setMicrophone 落盘（uid="" 系统默认 / 显式 uid 须在枚举列表）、openAlibabaKeyHelp 打开阿里云帮助页、armInputTest 5s 定时真实插入「语音输入测试」（Op::InputTestFire 带代际校验）、Esc 取消 pending 会话（cancel_enabled 门控）
  - state 快照补齐：microphones.devices/defaultName/selectedAvailable（busy 期跳过 WASAPI 枚举）、level/elapsed 从 CaptureHandle 原子量接入、shortcutLabel（Ctrl+Alt+Shift+键名 / 鼠标侧键 1/2）、permissions.microphone 按设备存在性
  - state 推送：UserEvent::VoiceStateChanged → 主线程组 snapshot 派发 `nuphylab:voice-input-state` CustomEvent（emit() 平价）；worker 循环改 recv_timeout(250ms) 录音期 4Hz 电平表推送；快捷键触发的录音无需页面请求即可更新 UI
  - api.rs 分块转写（VoiceAudioChunks 平价）：seconds_per_request（openai 480/siliconflow 900/deepseek 115/alibaba 140/默认 115）、plan_chunks_in（预算窗末 10s 静音切点 20ms 窗 RMS+峰值阈值，16 连续静音窗回退 7 窗；无静音强制切+600ms 重叠）、join_parts（仅重叠切 ≥6 字符边缘去重，独立语句不合并）、transcribe_samples（≤1 块走原路；多块并发 2、按序保真、任一失败不返回部分结果）
  - 修 batch-2 遗留：send() 补 Content-Type（multipart/JSON 此前未发送，内容类型函数写而未接）；DeepSeek ASR 无条件报错改为按 Win 恒 WAV 放行（Mac 仅拒非 wav/ogg）
  - 单测 +24：settings 校验（快捷键保留键/端点凭据查询纯 HTTP、共享 Key 源一致性、tier 规则、词库去重上限、prompt 上限、keyAccount/origin 绑定）、api（分块预算/静音切/强制重叠切/join 去重与换行/base64 已知向量/responses+chat 解析正反例）、capture（WAV 44 字节头逐字段/重采样整比+跨块相位连续/同采样率直通）、hotkeys（精确修饰匹配/防重触发/侧键触发/录制键与 Esc/侧键录制）
- 验证：cargo test 162 过（hidbridge 10 + keymap 6 + shell 146，voiceinput 新增 24）；cargo check 零警告；npm test 1053 项（1032 过 / 1 flake / 20 跳过）——唯一失败 lighting-ownership「editor work keeps its side strip」为全量并发时序 flake（单跑 6/6 全过，与 S5 记录模式一致）；voice-input-ui 20/20、sidebar-features 16/16 单独复跑确认
- 偏离计划：①冲突检查不含 pocket 前缀（Win 前缀持有模型不同，记入降级清单）②shortcutLabel 鼠标侧键名用中文固定串（Win 语义 VK 码无 Mac Carbon 名可复用；键盘组合 Ctrl/Alt/Shift 双语通用）③openAccessibility Win 无对应权限概念保持 no-op（UI permissions.accessibility 恒 true）④requestMicrophone 恒成功（桌面应用无麦克风权限弹窗），按设备存在性上报 authorized/denied ⑤F 键修饰组合在 settings 校验层禁止（batch-2 语义保留：裸 F 键合法，由冲突检查拦 codex 占用）⑥Op::ServerReady/server 字段移除（Win 语音 API 壳内直连，不经 server 转发）

### S7a 执行记录（2026-11-28，1/3 我的指令，提交 2033c65）
- 完成内容：
  - server/my-commands.mjs（新）：指令库 dataDir/selection-commands.json（Mac 布局 {commands:[...]}，附加 Win enabled 键 Swift Codable 会忽略）；首跑播种 3 内置模板（zh，禁用态=Mac defaults 平价）；pinned-first ordered + zh/en 按模板即时本地化（localized 副本保留 template id，更新后落盘不丢本地化）；save/delete/pin/duplicate/move 语义与错误文案逐条对齐 CommandLibrary.swift（80 字名/8000 字规则/库损坏拒写）
  - selection-ai.mjs：buildPrompt 支持 instruction 覆盖（「我的指令」user_task + 语言后缀；>8000 拒绝）；stream() 经注入 resolveCommand 解析 action="cmd:<id>"（指令已删→missingCommand）；新增 tryCommand()（规则×样本一次性非流式，样本 100KB 上限）
  - main.mjs：/api/selection 挂 op="myCommands"（CRUD/status/try）+ stream resolver 接线
  - 壳 mycommands.rs（新）：桥 worker 转发 /api/selection；组合 UI Status（accessibility true + 快捷键字段空 + 触发降级说明「Windows 版通过智能框选触发指令…独立快捷键即将提供」）；record 拒绝同文案；try 结果写剪贴板（UI 经 issue 行提示「试运行完成，结果已复制到剪贴板」）；webview.rs 摘出 PENDING_BRIDGES（余 7）；main.rs Ready 发 ServerReady
  - selection/mod.rs：SelectionCore 增 commands/enabled 缓存（refresh_server_state 一并拉取）；enabled_actions 在内置 4 动作后追加 cmd:<id>（仅 enabled 时）；begin_panel_request 面板标题解析指令名
- 测试：tests/my-commands.test.mjs 9 项（播种/布局、Mac 文件兼容、CRUD 语义、校验+损坏库守卫、enabled 持久化、自定义指令 prompt、假 provider tryCommand、stream 缺指令拒绝）；npm 1061 项（1041 过/0 败/20 跳）；cargo 162；UI 构建过
- 偏离计划：①Win 触发=智能框选滚轮动作（Mac 独立快捷键+AX 取词+CommandPanel 不移植；面板窗为后续批次评估项）②selection 捕获为图片路径（无本地 OCR，指令跑视觉模型，与现有动作同约束）③try 结果经剪贴板+issue 行呈现（无原生面板）④enabled 默认 false（Mac 平价；开关同时门控滚轮条目）⑤冲突系统未接入 myCommands 快捷键（无快捷键即无冲突；后续加原生快捷键时补 voice/pocket/selection 冲突源）

### S7a 执行记录（2026-11-28，2/3 智能剪贴板，提交 a8b36d5）
- 完成内容：
  - 壳 assist.rs（新 ~650 行）：350ms 轮询 GetClipboardSequenceNumber（enabled 门控，基线随暂停刷新防旧载荷回放）；经 pocket clipboard capture 捕获 text/link/richText(仅纯文本)/files/image(PNG)；前台进程 exe 名替代 Mac bundle id（QueryFullProcessImageNameW）；密码管理器默认排除（1password/bitwarden/keepassxc.exe，AssistPrivacy.defaults 平价）；体量守卫 文本 512KiB/图片 PNG 4MiB/文件 128 个
  - 归档 assist/clipboard-history.json {version, entries:[{id,kind,text,app,at,pinned,files?,image?}]}：原子写；保留期 {1,7,30,90,365} 天 + 数量 {50,100,300,1000} 只删最旧未固定条目（固定条目保留至手动删除且不占上限）；录音期每小时 prune；总库 64MiB 上限
  - 设置 assist/settings.json {historyEnabled, screenEnabled, days, limit, excluded[]}；retention 拒绝值后重读持久化状态
  - assistTools 桥对齐 AssistSettings.tsx 契约（state/enable/retention/exclude/unexclude/screenPermission，Status 字段全量）；exclude 暂以「当前前台应用」为目标并在 issue 行回执（应用选择器随面板批次）；open/region/record/clear/cancel 以如实文案拒绝（历史面板/快捷键为后续里程碑）；webview.rs 摘出 assistTools（PENDING_BRIDGES 余 6：dockScenes/voiceControl/colorPicker/keyBuddy/desktopTools/screenReplay）；main.rs 注册+spawn worker+poller
- 测试：cargo +5（prune 天数/窗口/固定/上限语义、设置校验、exe 前缀排除匹配、Settings 页契约快照、归档 JSON 往返）＝shell 151；cargo check 零警告；app-draft-protection+first-run 27/27
- 偏离计划：①历史面板/AI 搜索/AI 处理/历史快捷键/粘贴为后续里程碑（本批只做「记录+存储+设置页」，按计划 Win 范围）②排除匹配键=exe 名（非 Mac bundle 前缀；匹配规则保留 hasPrefix 语义）③screenPermission 恒 true（Win 无截屏权限）④feature 字段区分 smart-clipboard/screen-awareness 双开关共用一份设置文件

### S7a 执行记录（2026-11-28，3/3 屏幕感知）
- 完成内容：
  - capture.rs：monitor_rect_at_cursor（GetCursorPos+MonitorFromPoint+GetMonitorInfoW，光标所在显示器桌面矩形）；capture_region_png 拆出 capture_region_rgba（返回原始 RGBA 供遮罩/缩放后编码）；encode_png 公开
  - assist/screen.rs（新，~470 行）：窗口枚举 EnumWindows+DWM（DWMWA_CLOAKED 剔除幻影 UWP、DWMWA_EXTENDED_FRAME_BOUNDS 可见边界、own-pid/toolwindow/iconic 过滤、exe 名=QueryFullProcessImageNameW）；eligible/exe_allows（与剪贴板排除共用语义，AssistSettings::excluded_allows 改为委托）；excluded_masks（整屏/单窗捕获时把排除应用窗口矩形涂黑，遮盖其后窗口，Mac masked() 平价）+region_overlaps_excluded（框选撞排除应用→整次拒绝，Mac region() 平价）+has_allowed_window（仅排除应用的显示器拒绝）+region_apps；fit_png_budget（PNG>5MiB 逐步减半至 480px 下限，防超 server 8MiB base64 上限）；快捷提问 QuickKind{总结/翻译/解释}+language_name 16 语言映射（Mac ask() 文案平价）
  - assist/panel.rs（新，~700 行）：原生 GDI 问答浮窗（selection/panel.rs 同款工艺）——截图预览缩略图、总结/翻译/解释快捷按钮（仅有回答时隐藏）、流式回答区（尾部裁剪 4000 字防重绘开销）、复制回答、问题输入 Edit（子类：Enter 提问/Esc 关闭）、窗口选择列表模式（≤15 行+上限说明+返回链接）、标题拖动、Captured/Begin/Delta/Done 按 generation 防串流
  - assist.rs：ScreenState/ScreenSession 会话状态机（token 防陈旧捕获、generation 防陈旧流、pending_question 历史记录）；open=整屏捕获（光标显示器）、region=复用 selection::overlay 第二实例框选（Esc 看门狗 80ms 轮询 GetAsyncKeyState+REGION_EPOCH 失效）、窗口列表点选捕获；捕获期隐藏面板（DXGI 拿不到排除自家窗口的能力，防面板像素入镜）；ask 流程 POST /api/selection {op:"stream",action:"ask",question,text:scope,image:{base64},history}（server buildPrompt "ask" 分支+视觉协议既有能力，零 server 改动）；imageInputConfirmed 未开启→如实提示（Win 无本地 OCR，无图无法提问）；ServerReady 后 /api/selection status 刷新 preferences/hasKey（配置门控「请先完成模型设置。」）；enable off 关面板+关覆盖层
  - main.rs：10 个 Assist* UserEvent + 第二个 selection::overlay 实例 + assist_panel/assist_overlay 全部 WindowEvent 路由（点击命中测试→Op、Esc 关闭、RedrawRequested 重绘）+ ServerReady 接线；Cargo.toml 加 Win32_Graphics_Dwm
- 测试：cargo +13（screen.rs：排除匹配/枚举资格/遮罩裁剪换算（修正 local_masks 先转局部再剪裁的顺序 bug）/mask_rgba 逐像素/PNG 预算减半（噪声图实测）/scope 文案/快捷提问文案/窗口 display 拼接；panel.rs：hit-test 全矩形面板内不重叠/快捷按钮间距/列表行边界/tail 裁剪）＝shell 164；npm test 1061 项（1041 过/0 败/20 跳，与 2/3 基线持平）；build:ui 过；cargo check 零警告；壳 QA 冒烟（debug exe，AIR_STUDIO_SHELL_QA 8s 自动退出 exit 0，assist/ 目录创建正常，worker status=0）
- 偏离计划/降级：①整屏/单窗捕获无法像 ScreenCaptureKit 那样从合成中剔除排除应用窗口→按位置涂黑遮罩（其后窗口一并遮盖，Mac masked() 语义）②无「附上画面」开关（Win 无本地 OCR，未附图即无内容可问；模型确认图片输入时恒附图）③面板文案固定中文（selection 面板先例；scope 标签/快捷提问跟随页面语言 zh/en）④窗口列表 ≤15 行不滚动（超出显示上限说明）⑤面板位置不持久化（Mac 定位刘海；Win 每次光标/区域邻位）⑥单窗捕获=窗口矩形区域捕获，被更高层窗口遮挡部分如实入镜（已按排除规则遮罩）

### S7b 执行记录（2026-11-28，1/3 取色器）
- 完成内容：
  - 壳 colorpicker.rs（新）：LabColorPicker 状态机平价——color-picker.json {enabled, shortcuts:[{keyCode,modifiers,mouseButton?}]} Mac 文件布局（Windows VK+MOD_* 编码，R31 有序列表语义 last-wins+损坏 read_error）；membership=读 server 的 sidebar-features.json（「请先在功能中心添加取色器。」guard 平价）；桥 ops state/pick/enable/record/cancelRecording/remove（record 延迟 BridgeReply+15s 看门狗；sampling/recording 互斥「请先完成当前取色或按键录制。」）；Shortcut.label（Ctrl+Alt+Shift+键名/鼠标侧键 1/2，voiceinput 平价）；srgb_hex（Mac hex() 平价大写 #RRGGBB）；复制失败 copy_error 走 issue 行；NOTICE_EPOCH 防陈旧通知
  - colorpicker/hotkeys.rs（新）：WH_KEYBOARD_LL+WH_MOUSE_LL 双钩子（voiceinput 模式），纯匹配器+单测；Decision{Pick/Cancel/Recorded}
  - colorpicker/loupe.rs（新）：放大镜=色键分层全屏窗（品红 color key 透明，仅放大块可见）+capture::Grabber 常驻管线 AcquireNextFrame(0)（静态桌面复用 staging 帧）+30ms 节流+跨屏重建+贴边翻面+中心白十字+色块/HEX 行；通知条=240×46 置顶点击穿透分层窗（主屏工作区顶部中央，色块+「已复制 #HEX」/Copied，1.5s 自动隐藏）
  - capture.rs：Grabber（new_for_point/grab/covers，输出包含判断供跨屏重建）
  - voiceinput/mod.rs：冲突检查抽为通用 pub fn chord_conflict（codex 槽位+智能框选组合，文案参数化；voiceinput::conflict_issue 改为调用方），取色录制复用同源检查（「此快捷键已用于 AI 助手，请更换取色快捷键。」）
  - main.rs/webview.rs：4 个 ColorPicker* UserEvent、PickerHook 启停（terminate 链）、loupe/notice 窗体事件路由（CursorMoved 采样/LBUTTONDOWN 确认/Esc 取消/重绘）、colorPicker 桥摘出 PENDING_BRIDGES（余 5）；`nuphylab:color-picker` CustomEvent 推送（VoiceStateChanged emit 模式）
- 测试：cargo +11（快捷键往返/Mac 文件布局/label/key_name 表/存储往返+损坏守卫/快照契约/hex 格式/钩子键盘组合与防重/鼠标侧键/录制会话与 Esc）＝shell 175；npm 1061 持平全绿；build 后壳 QA 冒烟 exit 0（放大镜+通知窗启动创建正常）
- 偏离计划/降级：①放大镜=自绘色键覆盖窗（无系统 NSColorSampler；点击确认，Esc 取消）②拾色不需要录屏权限（needsAccess 恒 false）③通知条在屏幕顶部中央（无刘海 silhouette 形状）④membership 每次读 sidebar-features.json（不缓存，跟随功能中心增删）

### S7b 执行记录（2026-11-28，2/3 语音控制·第一步：server interpret）
- 完成内容：server 层指令理解通道——selection-ai.mjs 加 `VOICE_CONTROL_INSTRUCTIONS`（export，LabVoiceControl.instructions 逐字拷贝）+ `interpretCommand(text, catalog, page, language)`（校验 4KiB 指令/32KiB 目录/64B 页面 → system=instructions+catalog、user={command,currentPage,interfaceLanguage} JSON → 非流式 buildRequestBody → parseResponse 返回 plan 原文）；main.mjs /api/selection 挂 `op:"voiceControl"` 分发；tests/voice-control-interpret.test.mjs 3 项（假 provider 往返+prompt 结构断言/边界校验+空回答/文案逐条）
- **第二步（壳接线，待做，下会话从这里继续）**——已研究透的设计：
  - 壳 voicecontrol.rs（新 mod）：Op{Ipc/HotkeyPressed/CancelRecording/Recorded/RecordTimeout/TranscribeDone{session,ok,text}}；ControlState{enabled/shortcut/english/recording:(session,reply_id)/pending_press:(id,Instant 2s TTL)/capture:Option<CaptureSession>}；存储 voice-control.json {enabled, shortcut?}（Mac VoiceShortcutValue 布局）；worker recv_timeout(250ms) 轮询：非 manual 静音 1.6s（level<0.01）自动停、上限 12s，manual 60s 死线
  - 转写降级：复用 S6 pub 通道——voiceinput::capture::record(handle,uid,log)（阻塞至 handle.stop）→ capture::wav_bytes → api::transcribe_samples(samples,settings,key)；凭据=voice-input/settings.json + settings::read_key("asr",&settings)（CredRead）；未配置→「语音控制复用语音输入的识别服务：请先在语音输入中选择服务并保存 API Key。」
  - 两段式快捷键：钩子 Press→capturing? handle.stop=true : pending_press=id+推送 UserEvent::VoiceControlShortcut{id}→UI listen{shortcutID}→校验 pending_press；钩子=voicecontrol/hotkeys.rs（colorpicker/hotkeys.rs 同构，已写好被删——重写即可，参考 colorpicker/hotkeys.rs）
  - interpret op：壳转发 /api/selection {op:"voiceControl",text,catalog,page,language}（ureq 90s）
  - setInputShortcut：parse_named_shortcut（"Q"→VK、"Control+Shift+Q"→组合；裸 Left/Right Control 拒绝——Win 无 modifier-tap）→ patch voice-input/settings.json shortcut* 字段（Value 级不丢字段）→ sync voice.hook_runtime（main.rs 传 Arc<Mutex<VoiceHookRuntime>>）→ 返回 label
  - UI 契约（VoiceControl.tsx 已拷）：status→{enabled,shortcutLabel,shortcutIssue:"",phase,transcript:""}；phase∈authorizing/recording/finishing（stop 请求后转写中）；recordShortcut 延迟 BridgeReply+15s 看门狗（colorpicker 模式）；推送 nuphylab:voice-control-shortcut CustomEvent
  - 接线：main.rs mod+UserEvent+hook 启停（terminate 链）+webview.rs voiceControl 摘 PENDING_BRIDGES（余 4）
- 测试：voice-control-interpret 3/3 过；npm 全量未跑（提交前补）

### S7b 执行记录（2026-11-28，2/3 语音控制·第二步：壳接线，2/3 完成）
- 完成内容：
  - 壳 voicecontrol.rs（新 ~640 行）：ControlState（voice-control.json {enabled, shortcut?} Mac VoiceShortcutValue 布局；recording:(session,reply_id)/pending_press 2s TTL/capture 会话）；worker recv_timeout(250ms) 轮询静音 1.6s（level<0.01 且 elapsed>0.5s）自动停/上限 12s/manual 60s 死线（poll_capture，Mac scheduleFinish 平价）；listen=延迟 BridgeReply（录音线程 record→transcribe_samples 一条龙，TranscribeDone 会话匹配后回 {text, review:false}）；两段式快捷键（HotkeyPressed→capturing? stop : pending_press=id+推 VoiceControlShortcut{id}→UI listen{shortcutID} 校验 pending_press）；interpret=壳转发 /api/selection {op:"voiceControl"}（异步线程 120s）；recordShortcut/clearShortcut（colorpicker 模式延迟回复+15s 看门狗 UserEvent::VoiceControlRecordTimeout）；setInputShortcut=parse_named_shortcut（"Q"/"Control+Shift+Q"/字母 Q 前缀；裸 Left/Right Control 拒绝——Win 无 modifier-tap）→ Value 级 patch voice-input/settings.json shortcut* 四字段（不丢未知字段）→ 同步 voice.hook_runtime → 返回 label；cancel/finish/enable 完整
  - voicecontrol/hotkeys.rs（新）：LL 双钩子（colorpicker 同构，Decision{Press/Cancel/Recorded}）+2 单测
  - colorpicker.rs key_name 改 pub（快捷键标签共用）
  - main.rs/webview.rs：mod+3 个 VoiceControl* UserEvent（Shortcut 推送为 CustomEvent detail=id 字符串）+hook 启停（terminate 链）+ServerReady+voiceControl 桥摘出 PENDING_BRIDGES（余 4：dockScenes/keyBuddy/desktopTools/screenReplay）
- 验证：cargo 177 shell（+2）/npm 1064（1044/0/20）持平全绿；cargo check 零警告；build+壳 QA 冒烟 exit 0（worker status=0）
- 偏离计划/降级：①转写=云端 ASR（复用语音输入服务+凭据链），未配置时 listen 如实拒绝 ②无 partial 转写——phase 轮询 authorizing/recording/finishing，transcript 恒空串，words 随最终回复 ③静音检测驱动自动结束（1.6s+12s 上限；Mac 由识别器短语边界驱动）④interpret 的模型配置检查推迟到 server 端（listen 不查模型配置，偏离 Mac listen 前置 guard）⑤裸修饰语音快捷键（"Left Control"）拒绝设置

### S7b 执行记录（S7b-3 Instant Replay，2026-11-28，实现完成）
- 完成内容：
  - replay/mp4.rs（新 ~170 行）：MF Sink Writer H.264 编码器——MFStartup → MFCreateSinkWriterFromURL(文件 URL) → **AddStream(H264 output type) 返回 stream index**（windows 0.62 无 SetOutputMediaType，AddStream 即输出流注册）→ SetInputMediaType(RGB32 input) → BeginWriting → 逐帧 MFCreateMemoryBuffer+Lock 拷贝+Unlock+**SetCurrentLength（关键：官方样例流程，缺此步 WriteSample E_INVALIDARG 0x80070057）** → MFCreateSample+AddBuffer+SetSampleTime/Duration（定长 1/fps hns）→ WriteSample → Finalize；MFVideoInterlace_Progressive/8Mbps/偶数尺寸校验；错误中文文案
  - replay.rs（新 ~800 行）：ReplayState 状态机（off/starting/recording/stopping token 守卫+CaptureReady/Failed/Stopped 三态回执）+ 内存 JPEG 环形缓冲（ReplayShared{VecDeque<Frame>/stop}；age 16s+240 帧+96MiB 三重上限；clip(now) 取 15s 窗口）+ 采集线程（Grabber 常驻 AcquireNextFrame(0)、100ms 间隔、envelope_scale 1080p 包络（Mac ReplayCapture.dimensions 平价长边≤1920 短边≤1080 偶数）、Triangle 缩放+JpegEncoder q85、duplication 丢失→CaptureFailed 停止）+ save（解码 JPEG→RGBA→BGRA swizzle→encode_h264 线程 10fps/8Mbps→SaveDone 更新 lastFile；<2 帧诚实提示）+ 存储 screen-replay.json {display,shortcut?,lastFile?}（lastFile 校验 Replay-*.mp4 无分隔符）+ displays=capture::output_list（DXGI DeviceName 为键+主显示器标注）+ play/reveal（win::shell_open/show_in_explorer）+ 桥 ops 全集（state/start/stop/save/display/record/cancelRecording/clear/play/reveal/permissions；record 延迟回复+15s 看门狗；save 快捷键仅 recording 时布防）
  - replay/hotkeys.rs（新）：LL 双钩子第 4 份同构（Decision{Save/Cancel/Recorded}）+2 单测
  - capture.rs 加 output_list()/OutputInfo（DXGI 枚举+DeviceName+主显示器判定）；win.rs 加 videos_dir()（SHGetKnownFolderPath FOLDERID_Videos+USERPROFILE 回退）
  - main.rs/webview.rs：mod replay+2 个 UserEvent（ReplayChanged→nuphylab:screen-replay CustomEvent/ReplayRecordTimeout）+replay_hook 启停（terminate 链）+**PowerChanged sleeping→Op::PowerSleep 停止并清缓冲（willSleep 平价）**+screenReplay 桥摘出 PENDING_BRIDGES（余 3：dockScenes/keyBuddy/desktopTools）；Cargo.toml windows 加 Win32_Media_MediaFoundation
- 测试：cargo 188 shell（+11：包络/文件名守卫/Mac 时间戳文件名/环形 age-byte 上限/clip 窗口/帧时间戳/快照契约/hotkeys 2/**MF 真实编码集成测试（20 合成帧→真实 MP4 落盘+尺寸断言）**/奇几何拒绝）；npm 1064 持平全绿；cargo check 零警告；build+壳 QA 冒烟 exit 0
- 偏离计划/降级：①保存=JPEG 环形+保存时再编码（Mac 实时 H.264 ReplayEncoder+VideoToolbox；保存 2-4s 由「正在保存…」覆盖）②时间戳定长 1/10s（时长≈帧数÷10，非真实时钟戳）③锁屏（安全桌面）期间缓冲仍填充，仅睡眠清空（Windows 无法感知安全桌面）④display 键=DXGI DeviceName（非 Mac CGDisplayUUID）⑤显示器名=主显示器/序号+尺寸标注（非系统友好名）⑥needsScreenPermission 恒 false（无截屏权限概念）

### S8 执行记录（2026-11-29，3 个子批全部完成）
- **S8 1/3 Pocket 磁盘管理（d2853ea）**：新 pocket/transfer.rs——job 目录布局（transfer/pocket-<token>/ 内 ZIP+.pocket-transfer.json marker，Mac 字段名平价：version/token/createdAt/sourceKey/archiveSignature/shared）+ sourceKey=SHA-256（canonical 顶层路径+排序 path+size+mtime 快照）+ 不变源复用最新归档（retention 重启+shared=true）+ 同尺寸编辑仍出新 ZIP + 限额（128 顶层/10k 项/1GiB 输入/4GiB 缓存+预留=展开+2048/项+65536）+ maintain 占用统计与 7 天过期（保护=pockets.json slots/undo + assist/clipboard-history.json files + 当前文件剪贴板；store 不可读则全部缓删；用户改动过的 job 目录永不删——目录内容恰为 marker+archive 的所有权校验）+ 旧扁平 pocket-*.zip 按 mtime 过期（剪贴板引用保护）+ 触发点（worker 启动/每小时 ticker/page active:true/PowerChanged resume）+ write_slot 记录 last_folder_copy、剪贴板写失败 discard 未发布结果 + 快照暴露 transferCacheBytes（KeyboardPocketLab 缓存行已就位）。cargo 198（+10）；npm 持平；冒烟过
- **S8 2/3 桌面临时暂存台（5840377，Win 重设计）**：新 shelf/ 模块（6 文件）——store.rs（shelves.json+assets/<id>/.owner，Mac JSON 平价；add/adopt/remove/reorder/sort/prune；1200 项/32 台/mb 限额；自有输出再导入=拷贝不悬挂引用；中断写入的孤儿资产回收）+ trigger.rs（**屏幕边缘热区**=色键分层细条 6px，notch=顶部中央 420px/四边全边；文件拖入悬停展开 26px+提示「松手收下到暂存台」；dragconvert 菜单线程模式：STA+手写 IDropTarget+CF_HDROP→worker；非文件拖入拒收）+ watcher.rs（每规则轮询 1s 目录差分；images/documents/media 过滤+瞬态扩展名排除；screenshots=图片+名字前缀（Win 无 Spotlight 标记降级），来源=Pictures\Screenshots/Downloads/自选）+ panel.rs（GDI 浮窗：列表+点击/Ctrl/Shift 选择+7 按钮 打开/复制/另存为/处理/问AI/删除/清空；Esc 关闭走 LL 钩子（窗口不取焦点）；collapse 离开自动收起）+ hotkeys.rs（LL 双钩子 3 快捷键 shelf/clipboard/batch，默认 Ctrl+Alt+B/Ctrl+Alt+Shift+B；录制 15s 看门狗+chord_conflict+内部互斥）+ mod.rs（DesktopToolsSettings.tsx 全桥契约 9 op+snapshot 完整 shape；settings.json+collection.json；每小时 prune；批处理 zip→engine zip、compress→small、pdf→imagesPDF/mergePDF、merge→文本拼接、ocr/montage→如实降级提示、ai→/api/selection ask 文本总结结果入库；拖放/收集入库；win.rs 加 browse_folder/pictures_dir/desktop_dir）。cargo 217（+19）；SHELF_QA ok；npm 持平（3 已知 flake 单跑过）；冒烟过。降级：placement free→顶部中央、面板缩略图未渲染（开关存储）、面板无暂存台切换器/改名/排序入口（store API 保留）
- **S8 3/3 键盘搭子 KeyBuddy（ef586ee，wry 透明窗重实现）**：新 keybuddy/ 模块（5 文件+buddy.html）——window.rs（透明+WS_EX_TRANSPARENT 鼠标穿透+永不激活置顶 tao 窗 + wry with_html 内嵌 shared/key-buddy-kick75.svg + JS 动画引擎；四角定位 235/335/465 宽、480×302 画布）+ buddy.html（**Motion 状态机 JS 移植**：strike 队列 0.105s 下压延迟/0.10s 压力窗、飘起键帽 0.52s/扇形车道 ±31/62/93、爪分配 F/G/H/J 中线+mouseBusy 左爪优先、gaze（打字→击键位否则指针）、眨眼 3.7/4.2s、呼吸/点头/姿态、鼠标 rest 129,195、离线 demo 循环（phase 3/4/6/12）；键帽按下态=cap-face translate(0 2.4)+#333633 阴影 0.17（Mac SVG 合成语义）；简化 SVG 猫锚定 Mac 绘制坐标（seat 163,177/脸心 202,65/眼 ±23）；catStyle 驱动毛色渐变/斑纹（tabby/tuxedo/calico/point）/眼色/耳型/眼型）+ keys.rs（VK→Web code 映射，Mac KeyBuddy.keys 平价含右 Ctrl 共享 ControlLeft）+ hotkeys.rs（LL 键鼠 listen-only 永不吞键；鼠标移动 30ms 节流；injected 不过）+ appearance.rs（Appearance 模型+5 内置猫 preset+from_model 校验链平价：≤4096B/剥```/no_cat 拒绝/键白名单/coat 必填/pattern 播种 preset 基底）+ mod.rs（gallery worker：settings.json+cats.json(active+custom)、照片选择 768/128 缩放（BuddyPhoto.read 平价）、generate POST /api/selection（op stream/action ask+图片附件+Mac prompt 文案）→draft→preview→apply 存 custom；9 桥 op+serverReady；status 契约对齐 KeyBuddySettings.tsx，modelScope="default"+imageConfirmed——模型支持图片预检降级为 server 报错路径）+ webview.rs keyBuddy 桥摘出（PENDING_BRIDGES 余 1：dockScenes）+ main.rs 4 个 KeyBuddy* UserEvent（worker→evaluate_script）+ terminate 链 + AIR_STUDIO_KEYBUDDY_QA。cargo 229（+12）；KEYBUDDY_QA ok；npm 1064 全绿（0 败）；真实 wry 路径冒烟 exit 0。降级：无猫头像缩略图（文字卡片）、模型预检改为 server 报错、无安全输入隐藏（无 IsSecureInput 等价）、无输入监控权限（恒允许）、桌面鼠标固定位置（非指针追踪）
- **S8 期间教训**：①**壳 QA 冒烟必须带 AIR_STUDIO_SHELL_ROOT=仓库根**——debug 目录无 runtime/server 拷贝，worker 秒退 code 1→WorkerExited else 分支弹模态框阻塞主循环→8s QaAutoQuit 永不执行，进程挂死（此前批次冒烟均带此 env，本次遗漏排查 1h）②tao MouseScrollDelta 是 non-exhaustive（match 需 `_`）③Windows known folder 用 SHGetKnownFolderPath 统一 wrapper（FOLDERID_Videos/Pictures/Desktop）④GetOpenFileNameW filter 参数化（\0 分隔调用方提供）⑤powershell -replace 批量改 begin_terminate 调用点（4 处签名+3 调用）可靠

### S9 执行记录（2026-11-29，提交 186486a + 打包提交）
- **语言跟随系统**：壳 win.rs 加 system_language()（GetUserPreferredUILanguages MUI_LANGUAGE_NAME 排名列表 → 首个 zh→zh-CN / en→en，无匹配回退 en，Mac AppHost.systemInterfaceLanguage 语义）+ 纯匹配器单测（+1 cargo）；worker.rs 传 AIR_STUDIO_SYSTEM_LANGUAGE；server interfaceSettings + UI「跟随系统」选项已随 S2/S3 就绪（interface-language.test.mjs 早已合并）
- **默认侧栏**：Mac 1.2.59 默认 [studio,key-buddy,codex,library] 三项全已在 Win 实现（key-buddy S8 落地）→ 默认值无需过滤；**dock-scenes 决策落地**：FeatureCenter 卡片移除、voice-control-actions 目标目录移除、App.tsx Page/分发/渲染/导入移除、DockScenes.tsx+dock-scenes.css 删除、fixture/i18n 测试引用清理、webview.rs 最后一个占位桥摘出（PENDING_BRIDGES 清空）；FEATURE_IDS 保留 id 仅供旧文件校验兼容；storage.mjs 读侧（restoreSidebarFeatures）+写侧（validateSettings）过滤 dock-scenes（已有 dock-scenes 条目的用户升级后被剥离并重写 sidebar 文件——侧栏映射 `features.find(...)!` 崩溃防护）
- **版本号 1.2.59**：package.json / shell Cargo.toml（CARGO_PKG_VERSION→updater current_version）两处实改 + package-lock 同步；signing.json 打包时自动派生；packaging-win/updater 测试内 1.0.12 为测试夹具数据无需改；qa-updater-win --build 回归 8/8 PASS（含版本数值上升/重放拒绝）
- **发布前置修复（打包前抓出）**：DEFAULT_FEED_URL 与 prepare-appcast/appcast <link> 全部指向占位仓库 bohu8264/NuphyLab-Win → 修正为 RanranCoder/NuphyLab-Win（**若发布后才发现，旧客户端永远拿不到 feed**）；UPDATE_PUBLIC_KEY 内嵌正式 Ed25519 公钥（私钥 seed 存 release 机 D:\MyApp\_sync_tmp\updater-keypair.txt，**必须备份**——丢失则以后所有 feed 无法签名）；Win 版 release notes 写入 updates/release-notes-win/1.2.59.txt（NUPHY-RELEASE-NOTES 格式 zh/en，只含已实现项+如实降级）
- **验证**：cargo test 246 全绿（10 hidbridge + 6 keymap + 230 shell）；npm test 1064 项（1042 过 / 2 已知 flake（lighting-ownership 时序断言 + connection-wake ECONNREFUSED）均单跑复跑全过 / 20 平台跳过）；hidbridge self-test 5426 checks 过；build:ui 过；壳冒烟 exit 0
- **偏离计划**：①qa-updater-win 动态读 package.json 版本（remote 9.9.9 固定），无需适配 ②旧 1.0.12 客户端 UPDATE_PUBLIC_KEY 为空串→签名校验必拒，无法应用内升级到 1.2.59，首次升级需手动下载（release notes 已提示）③ui/package.json 版本（1.0.0）为工作区内部号不随发布，未动

```
### S1 执行记录（日期）
- 完成内容：…
- 提交：<hash> <主题>
- 验证：npm test N 项（x 过 / y 跳）/ build:ui 过 / cargo test N 过
- 偏离计划：…（如有）
```
