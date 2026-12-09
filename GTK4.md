<!--
SPDX-License-Identifier: MIT
Copyright (C) 2026 Yadiel Abner Rodríguez Jorge
Escrito con Claude (Opus 5.5)
-->

# Experimental: code-rs on GTK 4 and WebKitGTK 6.0 (Linux)

> **Do not merge this branch into `main`.** It is an unofficial experiment, kept apart on purpose.

The official code-rs uses Tauri 2, which on Linux runs on GTK 3 and WebKitGTK 4.1 (`webkit2gtk-4.1`). This branch builds the same code-rs on **GTK 4 and WebKitGTK 6.0** (`webkitgtk-6.0`) to test whether the window behaves better on Wayland, for example on tiling compositors such as Hyprland where windows are resized and moved all the time.

Only the Tauri shell's dependencies and its Linux identity change. The Rust services and the workbench are the same as in `main`; no Rust code had to change for GTK 4, because code-rs does not call GTK or WebKit directly.

## What changes

| File | Change |
| --- | --- |
| `src-tauri/Cargo.toml` | `[patch.crates-io]` swaps Tauri, tao, wry, muda and tray-icon for community GTK 4 ports pinned to commits ([tauri-apps/tauri#14684](https://github.com/tauri-apps/tauri/pull/14684)). Tauri is `=2.9.5`, the version of that branch, and the plugins use their last releases that accept it. |
| `src-tauri/Cargo.toml` | `tauri-plugin-dialog` uses its `xdg-portal` backend (Open/Save dialogs through xdg-desktop-portal). GTK 3 and GTK 4 cannot share a process. |
| `src-tauri/tauri.conf.json` | Named **code-rs GTK4** (`dev.coders.workbench.gtk4`), so it keeps its own settings, extensions and storage and can run next to the official app. `enableGTKAppId` gives the window that ID as its Wayland app ID / window class. The `.deb` and `.rpm` depend on WebKitGTK 6.0 and GTK 4. |
| `src-tauri/src/services/mcp.rs` | The MCP bridge looks for the server in the folder of the new identifier. |
| `src-tauri/src/services/updater.rs` | On Linux, updates only open the releases page: the releases are the official GTK 3 build and must not replace this one. |

## Use

Linux only. Install GTK 4 and WebKitGTK 6.0 with their development files:

- Arch: `sudo pacman -S --needed webkitgtk-6.0 gtk4`
- Debian/Ubuntu (24.04 or later): `sudo apt install libwebkitgtk-6.0-dev libgtk-4-dev`
- Fedora: `sudo dnf install webkitgtk6.0-devel gtk4-devel`

Then build the workbench and the extensions as in [Building from source](README.md#building-from-source), and run the shell from this branch:

```bash
mkdir -p dist-app/app dist-app/node   # bundle resources; empty is enough to run from the checkout
cd src-tauri
cargo build --release --features custom-protocol
VSCODE_APP_ROOT=.. ./target/release/code-rs /path/to/folder
```

`VSCODE_APP_ROOT` points to the folder with `out/` and `extensions/`; it can also be another checkout of `main` that is already built. The window class is `dev.coders.workbench.gtk4`, for example for Hyprland rules: `windowrule = float, class:^(dev\.coders\.workbench\.gtk4)$`.

## Known limits

- **No installers yet.** The bundler of the Tauri GTK 4 branch still packs GTK 3 into the AppImage. The Dojo experiment has a script that packages a GTK 4 AppImage (`escritorio/appimage-gtk4.sh` on the [`experimental/gtk4` branch of dojo-learn](https://github.com/UnsyncLabs/dojo-learn/tree/experimental/gtk4)); it could be adapted to code-rs, which also needs the bundled Node and the staged workbench (`scripts/code-rs/stage-app.mjs`).
- **WebKitGTK 6.0 always sandboxes the web process** with `bwrap`. The remote Web Inspector (`WEBKIT_INSPECTOR_HTTP_SERVER`) cannot attach from inside that sandbox.
- The Tauri GTK 4 port is community work and is not released by Tauri. Upstream Tauri changes reach this branch only when that port is updated.
- Windows and macOS builds from this branch would also use the forked Tauri crates; only Linux is meant to be tested.

## First results

Tested on Arch with Hyprland (Wayland), with the workbench built from `main` plus [#1](https://github.com/UnsyncLabs/code-rs/pull/1), whose fixes make Node extensions work on Linux:

- The window runs on **native Wayland** with the class `dev.coders.workbench.gtk4`.
- The workbench loads, the Node extension host starts and the built-in extensions (git, GitHub, GitHub authentication) activate with no errors.
- `cargo build` needed no change to the Rust code.
- Release binary (`cargo build --release`): 24.0 MB on GTK 4, against 22.8 MB on GTK 3 (`main` plus #1).
