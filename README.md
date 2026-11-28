# NuPhyLab for Windows

**An experimental NuPhy Lab project that turns the Air75 V3 into a canvas for light, sound, and interaction — now on Windows.**

Paint per-key RGB patterns, build animations, make the keyboard react to music, play light-based games, follow coding-agent activity from your function keys, dictate with your voice, and keep a desktop cat that plays along with your typing. This is a community Windows port of [NuPhyLab](https://github.com/bohu8264/NuPhyLab); as of **v1.2.59** it tracks the macOS release line feature-for-feature.

[Download for Windows](https://github.com/RanranCoder/NuphyLab-Win/releases) · [中文说明](README.zh-CN.md) · [macOS original](https://github.com/bohu8264/NuPhyLab) · [Report an issue](https://github.com/RanranCoder/NuphyLab-Win/issues)

> **Unsigned release.** Windows builds are ad-hoc signed (no code-signing certificate yet), so SmartScreen will show an *"unknown publisher"* warning on first launch — choose **Run anyway**. Do not redistribute these artifacts externally. Hardware acceptance (keyboard/microphone/multi-display items) is still being verified on real machines; see [docs/RELEASE_QA_1.2.59.md](docs/RELEASE_QA_1.2.59.md) for the open checklist.

## What you can do

- **Paint with light:** draw individual keys, select and recolor groups, use a color wheel, undo/redo, and save creations to a local library.
- **Build animations:** moving patterns, breathing, waves, frame-by-frame sequences, plus presets including Christmas lighting and the "Bad Apple" animation.
- **React to sound:** audio-reactive effects from microphone or system audio, with sensitivity and noise-gate controls.
- **Play on the keyboard:** Snake, Whack-a-Mole, Memory, and two-player Pong.
- **Trigger patterns with a key:** record a trigger key, customize colors and repetition, keep normal typing available.
- **Follow agent activity:** Codex and Claude Code task-status lighting on F1–F12, now with an optional **side-light follow mode**.
- **Voice input and voice control:** dictate into any text field with cloud transcription (OpenAI / DeepSeek / Alibaba / SiliconFlow, plus a personal dictionary); run commands like "open the studio" or "set brightness to 50" by voice.
- **Desktop tools:** color picker (global loupe with HEX copy), Instant Replay (save the last 15 seconds as MP4), My Commands (custom actions on any text selection), Screen Awareness (ask AI about the full screen, a window, or a selection), Smart Clipboard (searchable, pinnable clipboard history), and a Desktop Shelf (drag files to a screen-edge strip to stash them).
- **Key Buddy:** a desktop cat that plays its KICK75 along with your typing and mouse — five built-in cats, or generate an appearance from your cat's photo with a vision-capable model.
- **Keyboard Pocket:** multi-format clipboard stash with disk accounting, ZIP reuse, and automatic expiry cleanup.
- **Keep a local library:** save, search, rename, import, and export creations as JSON. Interface language can follow the system or switch between English and Simplified Chinese.

No kernel driver, no firmware modification. NuPhyLab streams RGB frames from your PC while lighting is active; it does not install animations into the keyboard firmware. It checks official firmware info and can open the official updater, but never flashes firmware itself. Air75 V3 firmware **2.0.0.7** is supported.

## Install

1. Open [Releases](https://github.com/RanranCoder/NuphyLab-Win/releases) and download either:
   - **`NuPhyLab-win-x64-<version>-setup.exe`** — installer (per-user, no admin required; supports in-app updates), or
   - **`NuPhyLab-win-x64-<version>.zip`** — portable build, unzip and run.
2. Connect an **Air75 V3 ANSI** with a USB data cable in wired mode. Close NuPhyIO or any other software controlling the keyboard lighting.
3. Run NuPhyLab. If the keyboard's master light switch is off, press **Fn + ↑** on the keyboard before playing a pattern.
4. Pick a preset or paint a pattern, then play it to the keyboard.

System requirements: **Windows 10/11 x64** with the WebView2 Runtime (built into Windows 11; on Windows 10 the app guides you to the official installer when missing). The package bundles its own Node.js runtime — you don't need to install Node.

**Upgrading from v1.0.12 or earlier:** old builds shipped without an update-signature key, so their in-app updater will refuse this release. Please download the new setup.exe manually — settings and saved creations are preserved.

### Connection and compatibility

| Capability | USB wired |
| --- | --- |
| Software-controlled RGB and status lights | Supported (verified configuration) |
| Audio effects, key-triggered lighting, games | Supported |
| Offline editing and library management | Supported |
| Agent shortcuts and task lighting | Supported |
| Firmware compatibility checks | Supported |

The canvas maps 83 physical positions; the firmware exposes 84 main RGB channels plus 20 side-light entries. Channel 83 has no confirmed physical position and is kept black. Other models, layouts (ISO/JIS), and Air75 generations are outside the verified scope.

## Codex and Claude Code

Agent integration is optional; the lighting studio works without either application. The F1–F6 task keys and F7–F12 command keys follow the same design as the macOS version: status colors, task jumps, breathing indicators, and a single-task full-keyboard mode. See [docs/CODEX_INTEGRATION.md](docs/CODEX_INTEGRATION.md) and [docs/CLAUDE_CODE_INTEGRATION.md](docs/CLAUDE_CODE_INTEGRATION.md) for integration scope and limits. These describe the versions inspected during development, not a guarantee of compatibility with future agent releases.

## Local data and privacy

Creations, settings, and lighting-recovery records stay on your PC:

```text
%APPDATA%\Air Studio\
```

The local HTTP service listens only on `127.0.0.1`, uses a per-run token, and has no cloud library sync. Lighting, audio analysis, and clipboard history stay local. Features that talk to the network do so explicitly: voice transcription, voice-control interpretation, Screen Awareness, My Commands, and Key Buddy appearance generation use the AI service you configure in the app (your own API key, stored locally). Firmware checks query the official NuPhy site.

Do not share `runtime.json`, agent credentials, or your application-data folder in issue reports. Release archives contain application files, not your saved library or account data.

NuPhyLab backs up the keyboard lighting before taking control and restores it when control is released. If a keyboard is unplugged first, the recovery record is kept for reconnection to the matching profile — don't delete a pending recovery record just to clear an error.

## Build from source

Requirements: **Windows 10/11**, **Node.js 22+**, a **Rust windows-gnu toolchain**, and a **mingw-w64 binutils** distribution (`scripts/cargo-win.mjs` detects it; `MINGW_BINS` adds search paths). See [docs/WINDOWS_DISTRIBUTION.md](docs/WINDOWS_DISTRIBUTION.md) for the full guide.

```sh
npm run setup     # install ui dependencies (first time)
npm run build     # icon + native (Rust) + UI
npm test          # automated suite (1064 checks, simulated hardware)
npm start         # local dev service on 127.0.0.1
```

The Rust shell self-test runs offline without touching a keyboard:

```sh
npm run selftest:native:win
```

### Package a Windows release

```sh
npm run fetch-node    # once: official Node runtime into vendor/node-x64
npm run package:win   # icon + native + UI + packaging
```

Artifacts land in `release/win/`: a portable layout, a portable zip, and an Inno Setup installer (when Inno Setup 6 is available; point `AIR_STUDIO_ISCC` at ISCC.exe). Authenticode signing is wired up via `scripts/signing-win.mjs` (PFX or certificate-store based); builds made with `AIR_STUDIO_ALLOW_UNSIGNED=1` are ad-hoc and **must not be distributed**.

### Project structure

| Path | Purpose |
| --- | --- |
| `ui/` | React and TypeScript interface, built with Vite |
| `server/` | Local API, playback, storage, games, agent and AI integrations |
| `shared/` | Layout, color, animation, audio, and lighting logic |
| `native-win/` | Rust shell (`NuPhyLab.exe`, wry/tao + WebView2) and HID bridge (`HIDBridge.exe`, hidapi) |
| `hooks/` | Optional Claude Code hook scripts |
| `scripts/` | Build, packaging, signing, and QA tools |
| `tests/` | Automated tests using isolated data and simulated hardware |
| `docs/` | Architecture, protocols, distribution, and QA notes; some are in Chinese |

## Troubleshooting

| Problem | What to do |
| --- | --- |
| Keyboard not found | Check the model (Air75 V3 ANSI), data cable, wired mode; close NuPhyIO and competing HID tools |
| Lighting will not start | Press **Fn + ↑** (master light switch); resolve any pending restoration first |
| A pending recovery backup is reported | Keep the keyboard connected and restore first; don't overwrite the backup with new lighting |
| SmartScreen warning | Expected while the build is unsigned — "More info" → "Run anyway" |
| WebView2 prompt on Windows 10 | Install the Evergreen Runtime from the link in the dialog and restart the app |
| Agent state unknown or usage missing | Check that Codex/Claude Code is installed and logged in; NuPhyLab does not invent missing status |

When opening an issue, include the app version, Windows version, keyboard layout, firmware version, connection mode, and reproduction steps. Remove private data from logs and screenshots first.

## Releases and versioning

`package.json`'s `version` is the single source of truth for Windows builds. The port started from the macOS v1.0.11 baseline and used its own line (v1.0.12, 2026-11-14); from **v1.2.59 (2026-11-29)** the Windows version number follows the macOS release line after each feature sync. The in-app updater verifies the Ed25519-signed feed (`updates/appcast-win.xml`, distributed as a GitHub Release asset); the verification key is embedded in the shell, the signing key lives only on the release machine.

## Contributing and license

Bug reports, compatibility findings, and focused pull requests are welcome. Run the relevant automated checks and describe any actual hardware testing, including the keyboard model and firmware.

This port inherits the original project's **[MIT License](LICENSE)**. Third-party components keep their own licenses; see [third-party notices](THIRD_PARTY_NOTICES.md). No NuPhy firmware images are distributed. NuPhy, OpenAI, and Anthropic product names belong to their respective owners; agent integrations do not imply endorsement by OpenAI or Anthropic.
