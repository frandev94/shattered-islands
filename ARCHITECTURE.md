# Architecture

Shattered Islands is two Windows executables, the console `shattered-islands.exe` and the GUI
`shattered-islands-gui.exe`, that make game windows borderless and place them in "islands" (rectangles on a
monitor). It is a single Rust crate (library plus two binaries) with no runtime other than the OS.

## Processes

Two binaries, four roles. `src/main.rs` (console subsystem: shells wait for it and capture its output) and
`src/bin/shattered-islands-gui.rs` (Windows subsystem in release builds) are one-liners that call
`shattered_islands::dispatch` with `Launch::SpawnGui` or `Launch::InProcess`. `dispatch` picks the role from the
first argument: `mcp` always runs in the calling process; with no arguments or `gui`, the console exe starts the
GUI exe beside it (`gui_exe`, detached) and returns, while the GUI exe runs the role itself; anything else is the
CLI. The GUI exe also starts itself for `gui` and the resident (`gui::spawn_detached`), and the Run entry of
start at sign-in names it. Both exes must stay in the same folder; if the GUI exe is missing the console exe
exits with 1 and `fatal: <path> not found`. `-v`, `--version` and `version` as the first argument print the
version and need no resident.

| Role | Started by | What it does |
|---|---|---|
| **Resident** (no arguments) | the user, the GUI or the MCP server | Owns every managed window's state. Tray icon, message loop, window watcher, IPC server. |
| **GUI** (`gui`) | tray menu or command line | GPUI app in its own process. A thin client: it holds no window state and talks to the resident over the pipe. |
| **MCP** (`mcp`) | an MCP client, over stdio | One tool per IPC method, forwarded unchanged. Starts a resident only when the pipe does not exist. |
| **CLI** (any other subcommand) | the user | Same IPC methods, JSON on stdout. Exit codes: 0 ok, 1 resident error, 2 usage, 3 resident unreachable. Never starts a resident. |

Only the resident changes foreign windows, so there is one place where a restore can be guaranteed. A second
resident is refused by a per-user mutex (`Local\ShatteredIslands.SingleInstance`, `src/win32/mod.rs`).
`SHATTERED_ISLANDS_INSTANCE=<suffix>` gives an isolated instance (own mutex, pipe and `state.<suffix>.json`); a set but invalid value (not `[A-Za-z0-9-]{1,32}`, or not Unicode; empty counts as unset) is refused: resident, GUI and MCP exit with `fatal:` and code 1, the CLI exits with code 2 (`cli.error.invalid_instance`), never falling back to the real instance.
The tests use it.

```mermaid
flowchart LR
    GUI[gui process] -- JSON lines --> PIPE((named pipe))
    MCP[mcp process] -- JSON lines --> PIPE
    CLI[cli process] -- JSON lines --> PIPE
    PIPE --> R[resident: engine]
    W[win event hooks and timers] -- post --> Q[message-only window]
    Q -- queue, drained after dispatch --> R
    R --> OS[foreign windows]
    R --> F[(profiles.json, state.json)]
```

## Module map

| Module | Role |
|---|---|
| `main.rs`, `bin/shattered-islands-gui.rs` | The two entry points; both call `dispatch` (`lib.rs`), which holds no logic beyond the choice of role. |
| `build.rs`, `assets/icon/` | `build.rs` compiles `assets/icon/shattered-islands.rc` and links it into both exes: ICON id 1, which GPUI loads for the panel window and `tray.rs` loads for the tray. The `.ico` is generated from the SVGs next to it (`scripts/make_icon.py`). |
| `tray.rs` | Resident entry (`run`): single-instance mutex, tray icon (the exe's icon resource) and menu, the message loop, tooltip status (at most 127 UTF-16 units). |
| `engine.rs` | Single-threaded owner of managed-window state: captures, applies, restores, plans targets (request beats profile), re-adopts after a crash, answers IPC requests. |
| `window_state.rs` | Pure style masks and rect math. |
| `guard.rs` | Pure state machine (injected clock) for re-assertions and `fights_back`. |
| `islands.rs` | Layouts and islands to physical rects (edges rounded, not sizes); monitor resolution. |
| `profiles.rs` | Serde model v2 (layouts, islands, `game_resolution`, title rules, ignore list), v1 migration, matching with precedence (`find`), profile identity (`ProfileKey`), the ignore list (built-in `EXCLUDED` processes and `EXCLUDED_CLASSES`, user `IgnoreEntry` by `IgnoreKey`, `is_ignored`), validation, atomic save, `revision`. |
| `settings.rs` | `settings.json` (language). |
| `autostart.rs` | Start at sign-in: the per-user `HKCU\...\Run` value and Task Manager's `StartupApproved` mark. Pure helpers (value name, quoting, blob parsing, classification, the Scoop `current` path of a versioned install) plus the registry calls. |
| `migrate.rs` | One-time copy of the pre-rename data folders to the new ones at resident and panel start (never modifies the old folder beyond a `MIGRATED.txt` note), under a named mutex. Coexistence: the resident refuses to start while a pre-rename resident holds its mutex, and the CLI, MCP and panel say "an older version is running" when only the pre-rename pipe exists. |
| `state_store.rs` | `state.json`: what the engine needs to restore windows (and the mouse clip) after an abrupt exit. |
| `diagnose.rs` | Applies and samples a window to measure whether the game reverts the change. |
| `watcher.rs` | `SetWinEventHook` on show, foreground and name change (plus per-process location hooks for managed windows); the callback filters and posts. |
| `ipc/` | Protocol types and framing (`mod.rs`); named-pipe server and client (`pipe.rs`). |
| `mcp.rs`, `cli.rs` | The two non-GUI clients of the pipe. |
| `gui/` | GPUI views; pure geometry in `editor_model.rs` and `monitor_preview.rs`. |
| `i18n.rs`, `locales/` | Message catalogs (`en`, `es`). |
| `win32/` | Thin wrappers over the `windows` crate with `Win32Error`; `OwnedHandle` is RAII. |

`tests/` holds the integration suites (`cli`, `mcp`, `i18n`, `properties`, `e2e`); `examples/testwin.rs` is
the fake game window the e2e tests drive.

## Event loop

The resident thread runs `GetMessageW` / `DispatchMessageW` on a message-only window (`HWND_MESSAGE`,
`tray::run`). After every dispatched message it calls `Engine::drain`, then drains tray commands, menu
rebuilds and status updates.

**The window procedure only queues.** `engine::wnd_proc` turns a message into an `Event` pushed onto a
thread-local queue; `Engine::drain` does the work. Reason: the procedure can run nested inside the tray
menu's modal loop, and doing foreign-window Win32 calls there would re-enter the engine. Queueing gives
one known place with exclusive access to the engine. For the same reason the win event hook callback
(`watcher.rs`) only filters and posts, and IPC requests reach the engine through a channel plus a posted
message (`ipc_handler` in `tray.rs`). Delays (apply delay, settle, re-assert) are timers, not sleeps.

**Window events.** Show and foreground post `WM_SHATTER_WINDOW` (`WM_APP + 1`); a title change
(`EVENT_OBJECT_NAMECHANGE`) posts `WM_SHATTER_RENAMED` (`WM_APP + 6`), both only for visible top-level
windows (`OBJID_WINDOW`, `CHILDID_SELF`). Each becomes an `Event` and `Engine::on_window`: a window that is
not managed and not restored by the user gets its best-matching profile (`profiles::find`, by process and
title) if that profile is enabled and the window is not on the ignore list (`profiles::is_ignored`, by
process and window class, checked only when a profile matched). A rename is ignored when no profile has a title rule (before the
process is even looked up), and after a rename only a profile with a title rule counts, so
process-only profiles behave as on show. A window whose automatic apply failed, including its delayed
style pass, is not retried on its title changes, only on its next show or foreground (`auto_failed`). A managed window, including one
waiting for its `delay_ms`, keeps its profile whatever its title becomes.

**Mouse lock.** The same foreground event (and `EVENT_SYSTEM_MOVESIZEEND`, a guard re-assert, the end of the delayed style pass, a restore, a window that closed) ends in `Engine::sync_clip`, which recomputes from scratch whether the cursor must be clipped: only when the foreground window is a managed window whose profile has `clip_cursor` and whose placement is done, and then to the part of its client area that is on the virtual screen (`window_state::clip_target`; a window fully off the screen confines nothing). It polls only while a clip is held (`TIMER_CLIP`, 250 ms, killed when the clip is released): a tick calls `sync_clip` only when the wanted rect differs from the held one, so a foreground change no WinEvent reports (no foreground window, or one the watcher filters out) still frees the clip, and a steady clip costs no `ClipCursor` call and no write. It never sleeps; the callbacks stay filter-and-post.

## IPC

- **Pipe**: `\\.\pipe\ShatteredIslands-<SID>[-<suffix>]`, with the instance suffix when set (`pipe_name_for`,
  `src/ipc/pipe.rs`). The DACL is `D:P(A;;GA;;;<user SID>)`, a protected ACL for the current user only;
  remote clients are rejected, and the server's first instance uses `first_pipe_instance`, so a squatted
  pipe name is a hard error.
- **Framing**: one JSON object per line, with unique keys at every level, at most `MAX_LINE` (1 MiB). Methods and payloads live in
  `ipc/mod.rs`; `hello` returns `PROTOCOL` (4) and clients refuse a different value.
  The CLI, the MCP server and the panel all check it (`ipc::check_hello` / `hello_protocol`); the
  panel checks `hello` before every request and shows a distinct status for a mismatched resident,
  so no request is ever sent to one.
- **Errors**: `ErrorBody { code, message }`. Clients match `code`, never the English message; transport
  failures carry `os error N` instead of the localized OS text.
- **Timeouts**: a client waits at most 70 s for one reply (`READ_TIMEOUT` = `max(MAX_DELAY_MS + PENDING_GRACE_MS, MAX_OBSERVE_MS)` + 6 s), which only bounds a resident
  stalled in a modal tray menu. `diagnose` observes up to 15 s (`MAX_OBSERVE_MS`).
- **Starting the resident**: the MCP server starts one only on `NotRunning` (pipe absent); a busy or foreign
  pipe is reported, and parallel calls start it once (`mcp.rs`, `call_resident`). The GUI probes with
  `hello`.

## IPC protocol

Reference for every client. All coordinates are physical pixels; hexadecimal styles are strings (`"0x94000000"`).

**Envelope.** Request `{"id", "method", "params"?}`; response `{"id", "result"}` or `{"id", "error": {"code", "message", "data"?}}`. `id` is an integer or a string chosen by the client and returned unchanged. Several requests may be in flight; the engine serializes them. There are no server notifications: clients poll.

**Common types.** `WindowRef` is `{"hwnd": n}` or `{"process": "game.exe", "title"?: "text"}` (`title` is a case-insensitive substring; several matches fail with `ambiguous_window` and `data.candidates`; `hwnd` is not stable across game runs). `Rect` is `{left, top, right, bottom}`. An island is referred to as `"layout/island"`. A monitor is an index, a device name (`\\.\DISPLAY1`) or `"primary"`.

**Strict decoding.** Applies to every request line and to MCP tool arguments.

- A key repeated in any object of the line (envelope, `params`, nested at any depth, unknown fields included) is `invalid_params`. Keys are compared after JSON escapes are decoded. The response `id` is `0` when the repeated key is the top-level `id`; otherwise it is the request's `id`. A syntax error takes precedence: a broken line is `invalid_json`. The CLI's `profiles set` applies the same rule to its body file before sending (usage error, exit code 2).
- An array where the schema expects an object (`window`, `offsets`, `game_resolution`, `rect`, and any other struct at any depth) is `invalid_params`. Arrays are accepted only where the method table shows a list (`remove`, `remove_layouts`, `profiles`, `layouts`, `islands`, `ignore`, `remove_ignore`) and inside unknown or extra fields. `null` is accepted only where the field is nullable (`offsets`, `monitor`, `game_resolution`, `island`, `delay_ms`, `hwnd`, `process`, `title`, `title_regex`, `class`, `profiles`, `layouts`, `remove`, `ignore`, `remove_ignore`, `expected_revision`); elsewhere (`use_profile`, `observe_ms`, `keep`, `include_hidden`, `include_ignored`, `remove_layouts`, `replace_extras`, …) it is `invalid_params`. A whole `params` of `null` or absent means `{}`.
- The same two rules apply to `profiles.json` when it is loaded: a repeated key, or an array where an object is expected, makes the file invalid (`profile_error`, naming the key or the JSON path). See the data files table. Values the schema ignores are still parsed strictly: a number that cannot be represented (`1e999`) or a lone surrogate (`"\ud800"`) anywhere in the file, unknown keys included, makes it invalid.
- Unknown fields are still ignored, except inside a `set_profiles` `remove` object, where a field other than `process`, `title` and `title_regex` is `invalid_params` (ignoring a misspelt rule would select, and delete, the process-only profile), and inside a `remove_ignore` object, where a field other than `process` and `class` is `invalid_params` for the same reason. Every method, including `hello`, `restore_all`, `list_islands` and `get_profiles`, validates `params` this way: a non-object `params` is `invalid_params`.
- Over MCP, the array rule is a tool error (`isError: true`, `failed to deserialize parameters: …`) and the call never reaches the resident. Repeated keys are not detected over MCP: rmcp collapses them before the tool sees `arguments`.
- Responses are produced only by the engine, and clients decode them without this rigidity.

**Methods.** The MCP tools are these methods, same names and shapes, except `hello`.

| Method | Params | Result |
|---|---|---|
| `hello` | none | `{protocol, version, pid, profiles_revision}`. Clients call it first and refuse a different `protocol`. |
| `list_windows` | `{process?, include_hidden?, only_managed?, include_ignored?}` | `{windows: [{hwnd, pid, process, title, class, visible, style, exstyle, rect, client: {w, h}, monitor: {index, device}, dpi, dpi_awareness, elevated, maximized, minimized, managed, ignored, island?}]}`. `dpi_awareness` is `unaware`, `system`, `per_monitor`, `per_monitor_v2` or `unknown`; `elevated` may be `null`. A window on the ignore list (`ignored: true`) is left out unless it is managed or `include_ignored` is true. |
| `apply` | `{window, island?, monitor?, offsets?, delay_ms?, use_profile?=true}` | `{applied, reason?, hwnd, target, final, settled, warnings}`. Request fields beat the process profile; without either, the window's current monitor is used. `applied: false` carries `reason` `already_placed` or `excluded` (the window is on the ignore list, even if it is managed). Replies after the settle window, up to `delay_ms` + `PENDING_GRACE_MS` later; when the guard gives up first (`fights_back`), one settle window after the give-up, with `final` and the `fights_back` data read from the window then (the game may still force its size a few ms later). |
| `place` | `{window, island, game_resolution?: {width, height}}` | Same as `apply`, without needing a saved profile. |
| `restore` | `{window}` | `{restored, exact, hwnd}`. `exact` means style, ex-style and rect read back equal the originals; `restored: false` for a window that was not managed. |
| `restore_all` | none | `{restored: n, failed: [{hwnd, error}]}`; tries every window even when some fail. |
| `list_islands` | none | `{monitors: [{index, device, rect, dpi, primary}], layouts: [{id, monitor, islands: [{id, rect, occupants: [hwnd]}]}]}`, rects resolved. |
| `get_profiles` | none | `{path, revision, version, profiles, layouts, ignore, warnings}`. `revision` is the SHA-256 of the file bytes; `ignore` is the user's ignore list (the built-in one is not sent). |
| `set_profiles` | `{profiles?, layouts?, remove?: [process \| {process, title?, title_regex?}], remove_layouts?: [id], ignore?: [{process?, class?}], remove_ignore?: [{process?, class?}], expected_revision?}` | `{revision, warnings}`. Upserts profiles by key (process file name, case-insensitive, plus `title` compared trimmed and case-insensitively, or `title_regex` as written), layouts by `id` and ignore entries by key (process file name and class, each trimmed and case-insensitive, a blank field absent), removes, validates, saves atomically. A `remove` string deletes only that process's profile without a title rule; an object deletes the profile with that key. A `remove_ignore` object deletes the entry with exactly that key, so `{process}` never deletes `{process, class}`. A stale `expected_revision` fails with `revision_conflict`. |
| `diagnose` | `{window, island?, monitor?, observe_ms?=3000, keep?=false}` | `{hwnd, process, target, verdict, timeline: [{t_ms, source, op?, style, exstyle, rect}], final, forced_size?, revert_latency_ms: {style?, rect?}, dpi_awareness, recommendations: [{code, text, data?}], restored}`. Applies, samples, and restores unless `keep`. `source` is `us` or `window`; `verdict` is `accepted`, `style_reverted`, `size_forced`, `position_forced`, `style_and_size_reverted` or `late_revert`. `observe_ms` is clamped to 100–`MAX_OBSERVE_MS`, not rejected. |

**Precedence.** Request parameters beat profile fields; inside a profile, `island` beats `monitor` and `offsets` (`set_profiles` rejects the combination with `island_overrides_monitor`). A profile's `game_resolution` places the window at that size centred in the island, clipped (with `game_resolution_exceeds_island`) if larger. Among a process's profiles, the one for a window is the best match of its title: an exact `title`, then a `title_regex` (unanchored search), then the profile without a rule, ties in file order; a disabled winner leaves the window alone (`profiles::find`).

**Warnings** (`{code, data}`, on `apply`/`place`): `size_forced`, `position_forced`, `style_reverted` (what was observed in the settle window), `game_resolution_exceeds_island`, and `fights_back` once the guard gave up (`data.forced {w,h}` only when a deviation moved or resized the window; `data.style: true` when the game only restored its frame). `get_profiles` and `set_profiles` warnings are validation codes: `island_overrides_monitor`, `bad_island_ref`, `island_not_found` (informational), `bad_game_resolution`, `bad_title` (empty after trimming), `bad_title_regex` (empty or does not compile), `title_rule_conflict` (`title` and `title_regex` together), `duplicate_profile` (informational: a second profile with the same key; the first wins), for layouts `bad_layout_id`, `duplicate_layout`, `bad_island_id`, `duplicate_island`, `bad_island_rect`, and for the ignore list `bad_ignore_entry` (neither `process` nor `class` is non-blank; the entry never matches) and `duplicate_ignore` (informational). A profile warning's `data` carries `process` and, when the profile has them, `title` or `title_regex`; an ignore warning's `data` is `{"ignore": {process?, class?}}` as written, never a top-level `process`. All but `island_not_found`, `duplicate_profile` and `duplicate_ignore` block the write; a rejected write is `profile_error` with `data.warnings`, and only warnings about what the call itself wrote count (profiles by key, layouts by `id`, ignore entries by key).

**Error codes.** `error.code` is stable; `message` is English and not part of the contract; `data` is optional.

| `code` | When |
|---|---|
| `invalid_params`, `unknown_method`, `invalid_json` | Malformed request, unknown method, bad JSON or a line over `MAX_LINE`. `invalid_params` also covers `delay_ms` above `MAX_DELAY_MS`, a repeated object key, or an array where an object is expected. |
| `window_not_found`, `ambiguous_window`, `window_gone` | No match (or not a visible top-level window), several matches, or the window vanished mid-operation. |
| `access_denied` | The window is elevated and the resident is not; `data.elevated: true`. |
| `excluded_process` | `diagnose` on a window on the ignore list: a built-in process or window class, or a user `ignore` entry (`apply` and `place` report it as `applied: false`, `reason: "excluded"`). |
| `island_not_found`, `monitor_unavailable` | The island or monitor does not exist; never a fallback. |
| `profile_error`, `revision_conflict`, `unsupported_version` | Loading, validating or saving `profiles.json`; a newer file `version`. |
| `win32_error` | A call failed: `data.call`, `data.code` (Win32 code) and `data.hresult`; the message says `os error N`, never the system text. |
| `busy` | An operation on that window is already running, or it is managed and `diagnose` was asked. |
| `internal` | Unexpected failure. |

**Limits.**

| Constant | Value | Meaning |
|---|---|---|
| `PROTOCOL` | 4 | Returned by `hello`. |
| `MAX_LINE` | 1 MiB | Longest JSON line; a longer one is drained to its newline and answered with `invalid_json`. |
| `MAX_DELAY_MS` | 60 000 | Largest `delay_ms`, from a request or a profile. |
| `MAX_OBSERVE_MS` | 15 000 | Largest `diagnose` observation. |
| `PENDING_GRACE_MS` | 4 000 | How long an `apply` reply may wait past its delay. |
| client deadline | 70 s | `max(MAX_DELAY_MS + PENDING_GRACE_MS, MAX_OBSERVE_MS)` + 6 s (`READ_TIMEOUT`). A client that times out cannot know whether its request ran: read the state again before retrying. |

**Messages are English only.** Protocol messages, recommendation `text` and MCP tool descriptions are English; the panel localizes from `code` and `data`. MCP reports an IPC error, or malformed tool arguments, as a tool result with `isError: true`; an unknown tool name is JSON-RPC `-32602`. A tool result carries `started_resident: true` only when that call started the resident.

## Data files

All in `ShatteredIslands\` under the user profile. Every write goes through a temp file and a rename (`src/lib.rs`):
write `<file>.tmp`, then rename, so a reader sees the old file or the new one. `profiles.json` and `settings.json` are also synced (`write_atomic`, `sync_all`), so a power cut keeps them. `state.json` is not (`replace_file`): it only has to survive the resident dying, and the clip and windows it records do not outlive a reboot.

| File | Location | Safety rules |
|---|---|---|
| `profiles.json` | `%APPDATA%` | Version 2, shared by all instances. Saved atomically; the replaced file is kept as `profiles.json.prev` (best effort). A v1 file is first copied to `profiles.v1.bak`, once. `revision` is the SHA-256 of the bytes; `set_profiles` with a stale `expected_revision` fails with `revision_conflict`. Invalid JSON, a key repeated in any object, or an array where an object is expected (`offsets`, `game_resolution`, `rect`) makes the file invalid: it is reported with the key or JSON path, and never overwritten. Unknown fields are kept at file, profile, layout, island and ignore-entry level (not inside `rect`, `offsets`, `game_resolution` or `monitor`); a `set_profiles` replacement keeps the old unknown fields of a profile, layout, island or ignore entry unless the new item brings its own (islands matched by `id`), and `replace_extras: true` stores each sent item exactly as sent. The `ignore` array is not written when empty, so a file without it is saved as before. UTF-8 BOM accepted; UTF-16 refused with an error. |
| `settings.json` | `%APPDATA%` | Version 1, at most 64 KiB, BOM accepted, unknown fields kept, atomic save. |
| `state.json` | `%LOCALAPPDATA%` | `state.<suffix>.json` for an isolated instance. Saved on every change of the managed set. `cursor_clipped` holds the rect the resident confined the mouse to (the client area already trimmed to the virtual screen, so one write records what Windows keeps); it is written before the clip is set (no clip is set if it cannot be written), cleared when the clip is released, and released at startup if a dead resident left it, only while the cursor is still confined to that rect (absent in older files). A file that cannot be read is kept and moved to `state.json.bad` before the next save (replacing an older `.bad`); while the move fails nothing is written. Startup still reads `cursor_clipped` from such a file and releases that clip the same way; nothing else of it is used. |

## Invariants

- The resident owns restore state; clients never touch foreign windows (`engine.rs`).
- Applying captures style, extended style, rect and maximized state first; restoring sets styles, then the
  rect with `SWP_RESTORE` (`0x34`), then re-maximizes (`restore_window`). A restore is never skipped because
  the window "already looks right".
- Z-order is not a style: writing `GWL_EXSTYLE` never changes `WS_EX_TOPMOST` (`0x8`), only
  `SetWindowPos` with `HWND_TOPMOST`/`HWND_NOTOPMOST` does (`win32::set_topmost`). A profile with `topmost`
  makes the window topmost after the first write, only if it was not already, and records `made_topmost`
  in the managed state and `state.json`. Every restore (`restore`, `restore_all`, `shutdown`, a re-adopted
  window) takes it out of the band again only when `made_topmost` is set and the original ex-style had no
  `WS_EX_TOPMOST`, before the rect; so a window that was already topmost stays topmost and `exact` compares
  the original ex-style. The guard re-asserts placement only, never topmost.
- The cursor clip is a restore-state too: the rect we clip to (the client area trimmed to the virtual screen, so the record is written once and equals what `GetClipCursor` reports; the read-back stays as a safety net and records the clip in force if the metric and Windows disagree) is written to `state.json` (`cursor_clipped`) before `ClipCursor` is called and cleared after the clip is released. A release is `ClipCursor(NULL)` only if `GetClipCursor` still reports that rect, so a clip another program set after ours is never clobbered, and a clip a game had before ours is never put back. `readopt` releases a clip left by a dead resident at startup, before any window is re-adopted; if the file cannot be parsed it still salvages just the `cursor_clipped` field (read as loose JSON) and releases that clip only while it is in force, re-adopting nothing. If a release fails the record stays (a later save writes it into the new file) and the normal release path retries. `Engine`'s `Drop` releases a held clip too (a panic), leaving the record for the next start. The clip is released before a window is restored, on `restore_all` and on `shutdown`.
- State is persisted before a restore touches the window (`persist` in `restore_window`) and re-adopted at
  startup only for windows whose handle still exists with the same pid (`readopt`), so a reused handle is
  never given a dead window's state. A restore of a closed window reports `window_not_found`.
- `shutdown` restores every managed window when the loop ends (`Engine::shutdown`).
- Foreign-window calls happen only on the resident thread, inside `Engine::drain` (see Event loop).
- `window_state.rs`, `guard.rs` and `islands.rs` import no `windows` types; they are unit-tested without a
  desktop.
- Every `unsafe` block has a `// SAFETY:` comment; no `unwrap`/`expect` outside tests.
- The pipe is per user with a protected DACL; the protocol and MCP tool texts are English only.
- The editor saves with the `revision` it read, so a concurrent change is a `revision_conflict`, never a silent overwrite. On any reload while a profile form is open (Refresh, or Reload after a `revision_conflict`) the form merges field by field (base = the saved profile it was opened on, mine = the typed form, theirs = the reloaded profile): one-sided changes are taken automatically, a field changed on both sides to different values is marked and keeps the typed value until the user picks one, and coupled fields move together (an island clashes with offsets or monitor changed on the other side; width and height are one resolution); the form saves with the new revision only when no field is marked. Cancel discards the merge.

## Design constraints

Things the code or its contributors depend on, with the reason in one line each.

- **One owner of restore state.** The original style, ex-style, rect and maximized flag live only in the resident's memory; a client that changed windows itself would leave them frameless when it exits.
- **Placement, not reparenting.** Islands place a borderless top-level window in a rectangle; a `SetParent` container would put input and focus at risk and make the exact restore unreliable.
- **Win event hooks, not polling.** They cost no CPU at rest, need no injection or administrator rights, and still see a game that puts its frame back later.
- **Events and timers go to a message-only window.** Thread messages are lost while the tray menu runs its modal loop; the apply delay is a `SetTimer`, never a sleep.
- **A managed window is not re-matched.** Its profile is fixed when it is captured; title changes are ignored until a restore, so games that toggle "Paused"/"Playing" or show FPS in the title do not flicker. Title regexes use the `regex` crate (linear-time search) with a 1 MiB compiled-size limit, and each pattern is compiled once per thread and cached, so a huge pattern in `profiles.json` is reported as `bad_title_regex` and never matches instead of costing a compile on every title change.
- **Ignoring never touches a window; a managed window stays managed until it is restored.** The ignore list only decides what is matched, applied and offered; it is checked before a capture (`apply_window`, `begin_diagnose`, `on_window`) and never by restore, `restore_all`, `shutdown` or `readopt`, so the restore guarantee is unchanged. Restoring as a side effect of saving the list could fail half-way and would move a game mid-session. The built-in entries are fixed (`EXCLUDED`, `EXCLUDED_CLASSES`) so the shell can never be styled; they are not sent over IPC because the panel is the same executable and `PROTOCOL` rules out mixing versions.
- **Style masks.** Applying clears `0x00CF0000` from the style and `0x020E0381` from the ex-style, writes the styles first and the rect second, and always passes `SWP_FRAMECHANGED`; skipping the flag was never shown to be safe. The masks are observed facts about Win32, not code taken from another project.
- **The guard decides by the target rect, not by frame bits.** A game that already has no frame (Unity with `-popupwindow`, style `0x94000000`) still needs placing, and a frame-bit test would skip it.
- **Guard tuning comes from measured games.** Settle 600 ms (three times the slowest observed revert), at most 3 re-asserts per cycle after 50/150/400 ms (re-asserting right after a revert only provokes another), stop when the same forced rect repeats (a style-only fight reports no forced rect), at most 3 cycles per minute; after that the window is marked `fights_back` and left alone until an explicit `apply`. The window a re-assert finds is fed to the guard as data only (`note_deviation`, no timing or budget), so a game that restores its frame first and forces its size by re-assert time still ends as a forced size.
- **Not elevated.** The manifest is `asInvoker`; UIPI makes writes to elevated windows fail, reported as `access_denied` with `data.elevated: true`.
- **The manifest is embedded by `gpui-pre`.** `build.rs` therefore compiles an `.rc` with the icon only: a second manifest (`app.manifest`) would collide with it at link time (`CVT1100`).
- **Physical pixels everywhere.** Engine, pipe and profile coordinates are physical because the process is PerMonitorV2; a DPI-unaware game is sized in its own virtual pixels (`dpi/96`), which is why `list_windows` reports `dpi` and `dpi_awareness`.
- **Islands round edges, not sizes.** `left = L + round(x·W)`, `right = L + round((x+w)·W)`, so adjacent islands share an edge with no gap or overlap at any width.
- **A missing monitor is an error, never a fallback.** `monitor_unavailable` guarantees a game is not placed on the wrong screen; `list_islands` skips layouts whose monitor is gone.
- **Several windows may share an island.** There is no eviction; a closed window's entry is dropped.
- **Legacy preset ids are aliases.** `mitades-16-9`, `izquierda` and `derecha` resolve to `halves-16-9`, `left` and `right` (`LEGACY_ALIASES`), and `profiles.json` is never rewritten to the new names, so users who go back to an older build lose nothing.
- **`profiles.json` is never destroyed.** Invalid JSON, a repeated key, an array where an object is expected, and a newer `version` are reported and left on disk; unknown fields are kept; a v1 file is read as v2 and only becomes v2 on disk when `set_profiles` or the panel saves, after a one-time `profiles.v1.bak`.
- **`clip_cursor` clips to the client area, not to the island, and only for the foreground window.** With `game_resolution` the window is centred in a larger island, and the mouse must stay on the game. A background game must not trap the mouse while the user works in another window, so the clip follows the foreground and is released on every foreground change. Only profile-driven windows clip (`Plan::clip_cursor`, like `topmost`); `place`, `apply` with `use_profile: false` and `diagnose` never do. The clip is released with `ClipCursor(NULL)`, and only while `GetClipCursor` still equals the rect we set (SDL's rule): a clip another program set after ours stays, and the clip a game held before ours is never re-applied, which would trap the mouse once the game loses the focus. A window re-adopted after a crash is not clipped until it is applied again. Under `cfg(test)` the Win32 clip, foreground and client-area calls are an in-memory fake (`win32::fake`), so `cargo test` never clips the real cursor.
- **Engine, IPC and MCP texts are English only.** Windows localizes OS error text, so messages carry `os error N` or `HRESULT 0x…` instead; clients match `code` and the panel renders its own sentence from `code` and `data`. Only the panel and the tray use the `es` catalog (fallback `es` → `en` → key).
- **Locale order.** `SHATTERED_ISLANDS_LANG`, then the `language` setting, then the Windows UI language; the tray picks it up at the next resident start.
- **Start at sign-in lives only in the registry.** The `Run` value `Shattered Islands` (suffixed with the instance name when `SHATTERED_ISLANDS_INSTANCE` is set) holds the quoted path of the exe; there is no copy in `settings.json` or `profiles.json`. The panel and the tray both read it every time they show it (the tray when its menu opens) and write HKCU directly, since both run as the same user; no IPC method is involved. `StartupApproved\Run` is Task Manager's "Disabled" mark: status reports it, turning the entry on clears it, turning it off removes both. It is a user preference, not window state, so the restore-on-quit rules do not apply. Under `cfg(test)` every registry call fails, so `cargo test` never touches the real keys; the ignored e2e and CLI suites start real residents that only read the `Run` key (under their suffixed name) when they build the tray menu, and never write it.
- **MCP starts the resident, the CLI never does.** An assistant that calls `apply` without the app running cannot fix that itself, while a script that wants a failure should get exit code 3.
- **`testwin` stands in for hostile games.** Real games cannot be made to revert a style or force a size on demand, so `examples/testwin.rs` imitates them; its timings differ slightly from the real ones (see `docs/GAMES.md`).
