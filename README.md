# Shattered Islands
<p align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/banner-dark.svg"><img src="docs/banner-light.svg" alt="Shattered Islands — borderless windows and screen islands for Windows" width="100%"></picture></p>
<p align="center"><a href="https://github.com/frandev94/shattered-islands/releases"><img src="https://img.shields.io/badge/releases-GitHub-45C4B0?style=for-the-badge&logo=github&labelColor=0E1316" alt="Releases"></a> <a href="LICENSE"><img src="https://img.shields.io/badge/licence-MIT-45C4B0?style=for-the-badge&labelColor=0E1316" alt="MIT licence"></a> <a href="#requirements-and-build"><img src="https://img.shields.io/badge/platform-Windows-0078D6?style=for-the-badge&logo=windows&logoColor=white&labelColor=0E1316" alt="Windows"></a> <a href="#requirements-and-build"><img src="https://img.shields.io/badge/made%20with-Rust-DEA584?style=for-the-badge&logo=rust&logoColor=white&labelColor=0E1316" alt="Made with Rust"></a></p>

Free MIT tool for borderless windows and screen islands on Windows

## What it does

- Runs in the tray: double-click the icon to open the panel, right-click for the menu.
- Fits windows to the monitor or to an *island*: a named rectangle of a monitor (for example, one half of a 32:9 screen). The read-only `halves-16-9` preset ships built in.
- Removes the frame from the windows of processes that have a profile, and keeps a guard that re-asserts the placement a limited number of times against games that fight back.
- Detects new windows through Windows events, without polling. Restores the window exactly as it was when requested and on exit; after an abrupt shutdown it re-adopts the modified windows from `state.json`.
- Has a GUI panel, an MCP server (9 tools) and a command-line client; the last two are clients of the same named pipe. Single instance, English and Spanish, no administrator permissions needed.

```mermaid
flowchart LR
    client["MCP client"] -->|"stdio"| mcp["shattered-islands.exe mcp"]
    panel["Panel: shattered-islands-gui.exe gui"]
    cli["CLI: shattered-islands.exe subcommands"]
    resident["Tray resident: shattered-islands-gui.exe"]
    mcp -->|"named pipe"| resident
    panel -->|"named pipe"| resident
    cli -->|"named pipe"| resident
    resident -->|"places and restores"| windows["Game and app windows"]
    resident <-->|"reads and writes"| data["profiles.json and state.json"]
    panel -->|"writes"| settings["settings.json"]
    settings -.->|"read for the language"| resident
    settings -.->|"read for the language"| panel
    settings -.->|"read for the language"| cli
```

## Install

With [Scoop](https://scoop.sh) (Windows 10/11 x64):

```
scoop install https://raw.githubusercontent.com/frandev94/shattered-islands/main/scoop/shattered-islands.json
```

This gives you the `shattered-islands` command in any new shell (a Scoop shim of the console exe `shattered-islands.exe`, see [`docs/CLI.md`](docs/CLI.md#command-line)) and a "Shattered Islands" Start menu entry that opens the panel through `shattered-islands-gui.exe`. The manifest lives in this repository and each release updates it, so there is no bucket to add. Scoop checks both downloaded exes against the sha256 values in the manifest.

- Update: `scoop update shattered-islands` (or `scoop update *`). Scoop remembers the manifest URL it installed from and reads it again, so the new release is picked up as soon as the manifest on `main` names it.
- Uninstall: `scoop uninstall shattered-islands`. Your profiles, settings and state in `%APPDATA%\ShatteredIslands` and `%LOCALAPPDATA%\ShatteredIslands` are kept.
- Quit the program from its tray icon before updating or uninstalling, because Scoop refuses to update or uninstall an app while its program is running ("still running. Close them and try again"). Start it again afterwards.
- "Start at sign-in" keeps working across updates: under Scoop it stores the version-independent `current` path ([`docs/PANEL.md`](docs/PANEL.md#start-at-sign-in)).

You can also download `shattered-islands.exe` (console: CLI and MCP), `shattered-islands-gui.exe` (tray and panel) and their `.sha256` files from the [releases page](https://github.com/frandev94/shattered-islands/releases), or build them yourself as below. Keep the two exes in the same folder: the console exe starts the GUI exe beside it.

## Upgrading from Borderless Shatter

Shattered Islands is the new name of Borderless Shatter. Starting it for the first time after an upgrade:

- **Your data is copied once.** `%APPDATA%\BorderlessShatter` and `%LOCALAPPDATA%\BorderlessShatter` are copied to `%APPDATA%\ShatteredIslands` and `%LOCALAPPDATA%\ShatteredIslands`. The old folders are left as they are, plus a `MIGRATED.txt` note; you may delete them. The copy happens only while the old version is not running, and only if the new data folder does not exist yet. If it already does (for example because the panel saved a setting while the old version was still running), nothing is copied; the old folder stays intact, and you can copy `profiles.json` from it by hand.
- **Quit the old version first.** From its tray icon. While it runs, Shattered Islands does not start beside it: the tray, the CLI, the panel and MCP all say that an older version is running.
- **Start at sign-in is moved.** After updating, start Shattered Islands once (from the Start menu or `shattered-islands-gui.exe`): the old entry is then replaced by one named "Shattered Islands" that starts the GUI exe. Until you do, nothing starts at sign-in.
- **The old environment variables still work, with a warning.** `BORDERLESS_SHATTER_INSTANCE` and `BORDERLESS_SHATTER_LANG` are read when the `SHATTERED_ISLANDS_*` ones are not set; they are kept for 3 releases.
- **Update your MCP configs.** Point them at `shattered-islands.exe` and use the server name `shattered-islands`.

## Requirements and build

- Windows 10/11 x64.
- Stable Rust with the MSVC toolchain.

```
cargo build --release
```

The executables end up in `target\release\`: `shattered-islands.exe` (console) and `shattered-islands-gui.exe`. Build notes are in [`CONTRIBUTING.md`](CONTRIBUTING.md).

## Usage

1. Run `shattered-islands-gui.exe` (or `shattered-islands.exe` with no arguments, which starts it and returns). The icon appears in the tray.
2. Double-click the icon, or choose "Open panel", to open the panel (`shattered-islands-gui.exe gui`, a separate process that talks to the resident process through the named pipe). A left click on the icon does nothing; a right click opens the menu.
3. Create or edit profiles in the panel, or in [`profiles.json`](docs/PROFILES.md#profiles) followed by "Reload profiles".
4. When a window of a process with a profile opens, its frame is removed and it is fitted to its monitor or island.

Tray menu:

| Action | Effect |
|---|---|
| `Open panel` | Opens the panel |
| `Apply: <process>` (one per process) | Applies the profiles to that process's windows now: each window gets its best match among that process's profiles (see [Window title rules](docs/PROFILES.md#window-title-rules)); a window whose best match is disabled is left alone |
| `Place active window in island` | Submenu with one entry per `layout/island` |
| `Restore all` | Returns all windows to their original state |
| `Reload profiles` | Re-reads `profiles.json` and rebuilds the menu |
| `Quit` | Restores the windows and closes the program |

A window restored from the tray is not automatically handled again.

The panel views, the language selector and start at sign-in are in [`docs/PANEL.md`](docs/PANEL.md).

## Profiles

Profiles live in `%APPDATA%\ShatteredIslands\profiles.json`. A minimal one:

```json
{ "version": 2, "profiles": [
  { "process": "Game.exe", "island": "halves-16-9/left" }
] }
```

Fields, window title rules, the ignore list, unknown fields and the data files are in [`docs/PROFILES.md`](docs/PROFILES.md). Islands (named rectangles of a monitor, referred to as `"layout/island"`) are described in [`docs/PROFILES.md#islands`](docs/PROFILES.md#islands).

## MCP server

`shattered-islands.exe mcp` serves the Model Context Protocol over stdio, with one tool per pipe method. Register it in your MCP client with the path of the release executable, for example in `mcp.json`:

```json
{ "mcpServers": { "shattered-islands": { "type": "stdio", "command": "C:\\path\\to\\shattered-islands.exe", "args": ["mcp"] } } }
```

Other clients take the same two values: `"command"` and `"args": ["mcp"]`. `shattered-islands.exe` is a console program, which is what stdio clients expect. An MCP client that is itself a GUI process may show a console window for it; `shattered-islands-gui.exe mcp` runs the same server without one. Details in [`docs/CLI.md`](docs/CLI.md).

## Command line

`shattered-islands <subcommand> [--pretty]` talks to the running resident and prints JSON, and `shattered-islands -v` prints the version; subcommands, window selector, exit codes and shell notes are in [`docs/CLI.md`](docs/CLI.md#command-line).

## Known limitations

- Games that defend themselves: Total War: WARHAMMER III reverts the style (~8 ms) and forces its size (~2 ms). The cause is in `preferences.script.txt` (`fix_res true`, `fix_window_pos true`). Changing those settings to make it work is untested.
- Windows of elevated processes: untested; without administrator permissions, Windows may prevent modifying them.
- While the program is not running, modified windows stay without a frame; at the next start it re-adopts them from `state.json` and can restore them.
- Only tested with one monitor. `list_islands` skips layouts whose monitor is disconnected; the panel shows them as unavailable.
- The CLI cannot start the resident; the MCP server can.

## Roadmap

The goal is "islands", named rectangles on the monitor, to split a 32:9 screen into two 16:9 ones and place one game in each.

- [x] Borderless at full monitor size, with exact restore and tray
- [x] Islands in JSON, with the two-16:9-halves preset
- [x] Frameless windows and the guard with limited re-assertions
- [x] IPC over a named pipe
- [x] GPUI panel with the island editor and diagnostics
- [x] MCP server and command-line client
- [x] Re-adoption of windows after an abrupt shutdown
- [x] English and Spanish
- [x] [Window title rules](https://github.com/frandev94/shattered-islands/issues/59)
- [x] [Ignore list](https://github.com/frandev94/shattered-islands/issues/69)
- [x] [Start at sign-in](https://github.com/frandev94/shattered-islands/issues/64)
- [ ] [Feature parity with the leading borderless tool, then go further](https://github.com/frandev94/shattered-islands/issues/70)
- [ ] [Keyboard shortcuts to send the active window to an island](https://github.com/frandev94/shattered-islands/issues/31)
- [ ] [Per-game settings](https://github.com/frandev94/shattered-islands/issues/32)
- [x] [Console exe for the CLI](https://github.com/frandev94/shattered-islands/issues/33)
- [ ] [Container window with `SetParent`, only if needed](https://github.com/frandev94/shattered-islands/issues/34)
- [x] [Product rename](https://github.com/frandev94/shattered-islands/issues/13)
- [x] [App icon for the exes, the panel window and the tray](https://github.com/frandev94/shattered-islands/issues/30)

Bugs and QA work are tracked in the [issue list](https://github.com/frandev94/shattered-islands/issues).

## Documentation

- [`docs/PROFILES.md`](docs/PROFILES.md): profiles, window title rules, ignore list, islands and data files.
- [`docs/PANEL.md`](docs/PANEL.md): panel views, language and start at sign-in.
- [`docs/CLI.md`](docs/CLI.md): MCP server and command line.
- [`docs/GAMES.md`](docs/GAMES.md): results per game, by engine and use case.
- [`ARCHITECTURE.md`](ARCHITECTURE.md): how the code is organised.
- [`CONTRIBUTING.md`](CONTRIBUTING.md): building, testing and contributing.
- [`CHANGELOG.md`](CHANGELOG.md): change history.

## License

MIT. Own implementation: no code is copied from other projects. [Borderless Gaming](https://github.com/andrewmd5/Borderless-Gaming) (GPL-2.0) and [ihateborders](https://github.com/Z1xus/ihateborders) (GPL-3.0) were used only as behavior references.