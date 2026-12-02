# Panel

The panel is the GUI client of the resident program: `shattered-islands gui`, a separate process that talks to the resident through the named pipe. Back to the [README](../README.md#usage).

## Panel views

- **Windows**: lists the open windows with their managed state (and the island or "fights back" flag), with search, "Managed only" and "Show all" filters, and "Restore all". Windows on the [ignore list](PROFILES.md#ignore-list) appear only with "Show all" (or while managed), marked as ignored and without Apply, Place or Diagnose.
- **Islands**: shows the monitors and their islands to scale, with the window that occupies each one.
- **Island editor**: creates and edits layouts and islands by dragging, snapping or typing values. The built-in preset is read-only: "Duplicate to edit" makes an editable copy.
- **Profiles**: edits the per-game profiles (window rule, island, game resolution, delay, enabled, always on top, lock the mouse). Under the process, "Window" chooses which of its windows the profile takes: "Any window", "Exact title" (ignores case and spaces at the start and end) or "Title (regex)" (searched anywhere in the title; `^…$` for the whole title); a regular expression that does not compile is flagged inline. The list shows the rule under the process and orders each process's profiles by precedence (exact title, regex, any window), then file order; search also looks at the rule. The process and the rule of an existing profile cannot be changed: create another profile and remove the old one. A profile with both `title` and `title_regex` (edited by hand) can only be deleted from its form. If the profile changes outside the panel while you edit it, your typed values are kept: fields you did not touch take the saved version, and a field changed on both sides shows the outside value until you choose (an island and the offsets or monitor, or width and height, count as one field when they clash). Choose "Keep mine and overwrite" to save your value with the new revision, or "Use the outside values" to replace only the marked fields. Cancel discards everything. Save and Cancel stay pinned at the bottom of the Profiles view, outside the scrolling part, so warnings above the form never push them off the window. "Lock the mouse" keeps the cursor inside the game window while it has focus (`clip_cursor` in [Profiles](PROFILES.md#profiles)).
- **Ignored windows** (a card at the end of Profiles): adds entries to your [ignore list](PROFILES.md#ignore-list) by process, window class or both, removes them, and shows the built-in list read-only. A profile whose process is on your list shows a warning in its editor.
- **Diagnostics**: applies a profile to a window and measures how the game reverts the style and the size, with a verdict and recommendations. Ignored windows are not offered.

## Language

The panel has a language selector (System, English, Spanish). The choice is stored in `settings.json`. The language is picked in this order: the `SHATTERED_ISLANDS_LANG` environment variable (`en` or `es`), then `settings.json`, then the Windows display language (Spanish if it is Spanish, English otherwise). The tray menu picks the new language the next time the program starts. MCP tool descriptions and the engine's error messages are always English.

## Start at sign-in

A "Start at sign-in" switch in the panel (next to the language selector) and a checkable item in the tray menu start the tray at Windows sign-in. It is off by default, needs no administrator rights, and writes one per-user entry under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` only when you turn it on; turning it off removes it. The registry is the only record (nothing is stored in `settings.json`), so the panel and the tray always show what Windows has. If the entry points to another copy of the program, the panel says which one; turning it on again makes it start this copy. If you disabled it in Task Manager's Startup tab, the panel says so; turning it on here re-enables it. An instance started with `SHATTERED_ISLANDS_INSTANCE` uses its own entry name.

Installed with Scoop, the program runs from a folder named after its version (`...\apps\shattered-islands\<version>\`), which `scoop update` stops using and `scoop cleanup` deletes. When the version-independent `...\apps\shattered-islands\current\` path exists, the entry stores that path instead, so it keeps starting the program after an update. That `current` path counts as this copy; an entry that names an older version folder shows as another copy, and turning the switch on again repairs it.

The entry starts `shattered-islands-gui.exe`, the program with the tray and the panel. An entry written by an older version that starts the console exe `shattered-islands.exe` is pointed at the GUI exe the next time the program starts.

## Version mismatch

If the resident that is running comes from another version (a different IPC protocol), the panel says so in the sidebar and sends it no request until you restart it, the same way the CLI and the MCP server refuse it.
