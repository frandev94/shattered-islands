# Profiles and islands

Reference for `profiles.json`: profiles, window title rules, the ignore list, islands and the data files. Back to the [README](../README.md).

## Profiles

File: `%APPDATA%\ShatteredIslands\profiles.json`. If it does not exist, it is created empty at startup. The format version is `2`; a higher version is rejected and the file is left untouched. A version `1` file is read as is and migrated on the next save; the original is first copied once to `profiles.v1.bak`. Every save also keeps the replaced file as `profiles.json.prev`. An invalid file is reported and never overwritten.

A key repeated in any object, or an array where an object is expected (`offsets`, `game_resolution`, `rect`), makes the file invalid, as for requests. The error names the repeated key (`duplicate key "_note"`) or the JSON path (`/profiles/0/offsets`), and the file is never overwritten. A version higher than `2` is reported as an unsupported version even if the file also repeats a key or uses an array where an object is expected; syntax and type errors are still reported first.

```json
{
  "version": 2,
  "layouts": [
    {
      "id": "ultrawide-thirds",
      "monitor": "primary",
      "islands": [
        { "id": "left", "rect": { "x": 0.0, "y": 0.0, "w": 0.5, "h": 1.0 } },
        { "id": "right-px", "rect": { "unit": "px", "x": 2560, "y": 0, "w": 2560, "h": 1440 } }
      ]
    }
  ],
  "profiles": [
    {
      "process": "Warhammer3.exe",
      "enabled": true,
      "island": "halves-16-9/left",
      "game_resolution": { "width": 2048, "height": 1152 },
      "delay_ms": 0
    },
    {
      "process": "notepad.exe",
      "monitor": "current",
      "offsets": { "left": 0, "top": 0, "right": 0, "bottom": 0 }
    },
    {
      "process": "Game.exe",
      "title_regex": "^Game - Level \\d+$",
      "island": "halves-16-9/right"
    },
    {
      "process": "Game.exe",
      "title": "Game Launcher",
      "enabled": false
    }
  ],
  "ignore": [
    { "process": "Launcher.exe" },
    { "process": "Game.exe", "class": "SplashWindow" }
  ]
}
```

| Field | Type | Default | Description |
|---|---|---|---|
| `version` | number | required | Format version (`1` or `2`) |
| `layouts` | list | empty | Your layouts, merged over the built-in presets |
| `profiles` | list | empty | Profiles |
| `ignore` | list | empty | Your [ignore list](#ignore-list): `{process?, class?}` entries; not written when empty |
| `process` | text | required | Executable name |
| `title` | text | none | Only windows whose title is exactly this text, ignoring case and spaces at the start and end. Cannot be combined with `title_regex` |
| `title_regex` | text | none | Only windows whose title matches this regular expression ([`regex`](https://docs.rs/regex) syntax, linear time). It is searched anywhere in the title: use `^…$` for the whole title and `(?i)` to ignore case. A pattern over 1 MiB compiled (for example `\w{50}`) is rejected like one that does not compile. Cannot be combined with `title` |
| `enabled` | boolean | `true` | If `false`, the profile is not applied |
| `island` | text | none | `"layout/island"`; overrides `monitor` and `offsets` |
| `game_resolution` | `{width, height}` | none | Declared game resolution in physical pixels; the window is centred in the island |
| `monitor` | `"current"` or number | `"current"` | Current monitor of the window, or monitor index (integer ≥ 0); ignored when `island` is set |
| `offsets` | object | all `0` | `left` and `top` shift the origin; `right` and `bottom` adjust the width and height: `width = monitor − left + right`, `height = monitor − top + bottom`. Each omitted key is `0`; ignored when `island` is set |
| `delay_ms` | number | `0` | Wait in milliseconds before applying (at most 60000) |
| `topmost` | boolean | `false` | Keep the window always on top while the profile manages it. A window that was already always on top is left alone and stays so after the restore; otherwise the restore takes it out of the always-on-top band again. Applied once, when the window is placed: changing it while the window is managed takes effect after that window is restored and applied again; if the game or the user changes it later, it is not put back. Not written when `false` |
| `clip_cursor` | boolean | `false` | Keep the mouse inside the window while it is the active window. The cursor is confined to the part of the window's client area (the game picture) that is on the screen, not to the island: with `game_resolution` the window is centred in a larger island and the mouse stays on the game. The lock starts once the window is placed (after `delay_ms`), is renewed when the window gains focus, ends a drag or resize, or is put back in place, and is released when another window takes focus (and within a quarter second when the focus goes to no window), on restore, restore all and quit, and when the window closes; the cursor is then freed (`ClipCursor(NULL)`), unless another program has set its own clip since: that one is left alone. Only profile-driven windows lock the mouse: `place`, `apply` with `use_profile: false` and `diagnose` never do. Applied when the window is placed: turning it on for a window that is already managed takes effect the next time the profile is applied to it, turning it off keeps the lock until the window is restored, and a window re-adopted after a resident crash is not locked until then. A resident that dies while the lock is on releases it at its next start (`state.json` keeps the rect we set, and the start frees the cursor only if it is still confined to that rect, even when the rest of the file cannot be read); Windows also drops the lock on Ctrl+Alt+Del or a desktop switch, and it returns the next time the window gains focus. Our clip is set again on every focus change, move or resize end; a game that sets its own clip in between wins until then. |

Fields the program does not know are kept when the file is saved, at the file level and inside each profile, layout, island and ignore entry (not inside `rect`, `offsets`, `game_resolution` or `monitor`). Saving from the panel keeps them. When `set_profiles` replaces a profile, layout, island or ignore entry, it keeps the old unknown fields unless the new item brings its own; islands are matched by `id`. To remove them, send the items without them and `"replace_extras": true`: each sent item is stored exactly as sent, and items not sent are untouched.

An older resident on the same pipe ignores `replace_extras` (it does not reject unknown params), so the call succeeds and keeps the old keys; avoid mixing versions. Duplicating a layout in the editor copies its unknown keys and its islands' keys (intended). Unknown keys at the top level of `profiles.json` cannot be cleared through `set_profiles`; edit the file by hand.

### Window title rules

A process can have several profiles: one without a title rule (any window of the process) plus profiles with `title` or `title_regex`. A profile is identified by its process and its rule, so two profiles with the same process and the same rule are duplicates (`duplicate_profile`; the first one in the file wins).

For a window, the candidates are the profiles of its process whose rule matches its title. The most specific wins: an exact `title`, then a `title_regex`, then the profile without a rule; between equals, the first one in the file. A disabled profile also competes: if it wins, the window is left alone, which is how a launcher window is excluded (the `Game Launcher` profile above). A regular expression that does not compile, an empty rule, or both rules in one profile never match. Windows on the [ignore list](#ignore-list) stay ignored whatever the rule.

Late titles: a window that is not managed yet is checked when it appears, when it comes to the foreground, and when its title changes. A title change only applies a profile with a title rule, so games that show their frame rate in the title are not re-checked against their process-only profile, and a window that could not be placed is retried when it comes to the foreground again, not on every title change. A managed window keeps the profile it got, whatever its title becomes, until it is restored. If a profile without a rule matches first (for example while the game still shows a loading title), it wins, and a later title does not switch the window to another profile.

`set_profiles` (pipe, MCP, `profiles set`) creates or replaces profiles by process and rule. Its `remove` list takes a process name, which removes only the profile without a title rule of that process, or an object `{"process": "Game.exe", "title": "Game Launcher"}` (or with `title_regex`), which removes that profile; any other field in the object is rejected, so a misspelt rule never removes the profile without a rule:

```json
{ "remove": ["notepad.exe", { "process": "Game.exe", "title_regex": "^Game - Level \\d+$" }] }
```

### Ignore list

Windows on the ignore list are never touched: no profile is applied to them, `apply`, `place` and the tray's "Place active window in island" leave them alone (`applied: false`, `reason: "excluded"`), and `diagnose` refuses them (`excluded_process`). `list_windows` leaves them out unless they are managed or `include_ignored: true` is given (`list-windows --include-ignored`); every window it returns says `ignored`.

The built-in list is always on and cannot be edited:

- processes: `explorer.exe`, `dwm.exe`, `shellexperiencehost.exe`, `startmenuexperiencehost.exe`, `searchhost.exe`, `textinputhost.exe`, `applicationframehost.exe`, `systemsettings.exe`, `lockapp.exe`, `taskmgr.exe`, `shattered-islands.exe`, `shattered-islands-gui.exe`, the pre-rename exe (see the README's Upgrading section), `gameoverlayui.exe` (Steam overlay), `gamebar.exe` and `gamebarftserver.exe` (Xbox Game Bar), `nvidia share.exe` (GeForce Experience overlay);
- window classes: `Shell_TrayWnd`, `Shell_SecondaryTrayWnd`, `Progman`, `WorkerW`, `NotifyIconOverflowWindow`, `TaskListThumbnailWnd`, `#32768` (menus), `tooltips_class32`, `IME`, `MSCTFIME UI`, `CEF-OSC-WIDGET` (GeForce Experience overlay).

Your own entries go in `ignore`, on top of the built-in list. An entry is `{"process": "Launcher.exe"}`, `{"class": "SplashWindow"}` or both, and with both a window must match both. `process` is compared by file name (a path works: its last segment is used) and `class` with the window class name, both ignoring case and spaces at the start and end; there are no wildcards. A blank field counts as absent. An entry with neither field is reported as `bad_ignore_entry` and never matches; a second entry with the same process and class is `duplicate_ignore` (informational). To find a window's class, look at `class` in `list-windows --include-ignored`. Unknown fields of an entry are kept.

Edit the list in the panel or with `set_profiles` (pipe, MCP, `profiles set`): `ignore` adds or replaces entries by process and class, and `remove_ignore` removes them by the same key. Any other field in a `remove_ignore` object is rejected, and `{"process": "Game.exe"}` never removes `{"process": "Game.exe", "class": "SplashWindow"}`:

```json
{ "ignore": [{ "process": "Launcher.exe" }], "remove_ignore": [{ "class": "SplashWindow", "process": "Game.exe" }] }
```

A change through `set_profiles` or the panel applies at once; a hand edit, after "Reload profiles". Ignoring a window never changes it. A window that is already managed when its process or class is added stays managed (and guarded) until it is restored, "Restore all" runs, the program quits or the window closes. Meanwhile `list_windows` still lists it (`managed: true`, `ignored: true`) so you can restore it, and a new `apply` returns `excluded` without touching it; once restored, it is not applied again.

## Islands

An island is a named rectangle of a monitor. A layout groups the islands of one monitor; an island is referred to as `"layout/island"`.

| Layout field | Description |
|---|---|
| `id` | Layout id |
| `monitor` | `"primary"`, a monitor index, or a device name such as `"\\.\\DISPLAY1"` |
| `islands` | List of `{ "id", "rect" }` |

`rect` is `{ x, y, w, h, unit }`. With `"unit": "fraction"` (the default) the values are fractions of the monitor, `0` to `1`, with at most 6 decimals. With `"unit": "px"` they are physical pixels from the monitor's top-left corner. The edges are rounded, not the sizes, so neighbouring islands never leave a gap.

Built-in preset, read-only (to change it, duplicate it into your own layout; a layout of yours with the same id replaces it):

| Island | Rectangle |
|---|---|
| `halves-16-9/left` | Left half of the primary monitor |
| `halves-16-9/right` | Right half of the primary monitor |

On a 5120x1440 monitor each half is 2560x1440, 16:9. Older ids still work as aliases: `mitades-16-9/izquierda` is `halves-16-9/left` and `mitades-16-9/derecha` is `halves-16-9/right`. Your files are not rewritten because of an alias.

## Data files

| File | Location | Purpose |
|---|---|---|
| `profiles.json` | `%APPDATA%\ShatteredIslands\` | Profiles and layouts (see [Profiles](#profiles)) |
| `profiles.json.prev` | same | The file as it was before the last save |
| `profiles.v1.bak` | same | The original version 1 file, copied once on migration |
| `settings.json` | same | `{ "version": 1, "language": "system" \| "en" \| "es" }`; written only by the panel; an invalid or newer file is ignored and never overwritten |
| `state.json` | `%LOCALAPPDATA%\ShatteredIslands\` | Original state of the managed windows, used to re-adopt them after an abrupt shutdown, and the mouse clip we set, to free if the resident died while `clip_cursor` was on |
| `state.<suffix>.json` | same | The same, for an isolated instance started with `SHATTERED_ISLANDS_INSTANCE=<suffix>` (1 to 32 characters of `A-Za-z0-9-`; it also gives that instance its own pipe and single-instance lock). An empty value counts as unset. A set but invalid value (other characters, too long, or not Unicode) is refused: the resident, `gui` and `mcp` exit with `fatal:` and code 1, the CLI exits with code 2 and prints `cli.error.invalid_instance`; it never falls back to the real instance |
| `state.json.bad` | same | A state file that could not be read, moved aside so its data is not lost |
