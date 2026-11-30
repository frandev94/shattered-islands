# MCP server and command line

Both are clients of the resident's named pipe. Back to the [README](../README.md).

## MCP server

`shattered-islands.exe mcp` serves the Model Context Protocol over stdio: one tool per pipe method (`list_windows`, `apply`, `place`, `restore`, `restore_all`, `list_islands`, `get_profiles`, `set_profiles`, `diagnose`). Results come back as `structuredContent`; a resident error comes back as a tool result with `isError: true` and `code: message`. If the resident is not running, the first tool call starts it, and `_meta` then reports `started_resident`.

`shattered-islands.exe` is a console program, so an MCP client that is itself a GUI process may show a console window for it; `shattered-islands-gui.exe mcp` runs the same server without one.

To register it in an MCP client, see the `mcp.json` example in the [README](../README.md#mcp-server).

## Command line

```
shattered-islands <subcommand> [options] [--pretty]
```

The subcommands talk to the resident program, which must be running; the CLI never starts it. `shattered-islands.exe` is a console program: `cmd` and PowerShell wait for it, show its output and set `$LASTEXITCODE` / `%ERRORLEVEL%`. With no arguments or `gui` it starts `shattered-islands-gui.exe`, the program that holds the tray and the panel, from the same folder, and returns.

| Subcommand | Options |
|---|---|
| `list-windows` | `--process P`, `--include-hidden`, `--only-managed`, `--include-ignored` |
| `apply` | window, `--island LAYOUT/ISLAND`, `--monitor N\|primary\|\\.\DISPLAYn`, `--offsets LEFT,TOP,RIGHT,BOTTOM`, `--delay-ms N`, `--no-profile` |
| `place` | window, `--island LAYOUT/ISLAND`, `--game-resolution WIDTHxHEIGHT` |
| `restore` | window |
| `restore-all` | |
| `list-islands` | |
| `profiles get` | |
| `profiles set` | `<file.json>` or `-` for stdin, `--expected-revision R` |
| `diagnose` | window, `--island`, `--monitor`, `--observe-ms N` (at most 15000), `--keep` |
| `help`, `--help` | Prints the usage |
| `-v`, `--version`, `version` | Prints `shattered-islands <version>` and exits with 0; needs no resident (only as the first argument) |

A window is `--hwnd N`, or `--process P` with an optional `--title T`.

The result is JSON on stdout; `--pretty` indents it. Exit codes:

| Code | Meaning |
|---|---|
| `0` | Success |
| `1` | The resident answered with an error: `{"error":{"code","message","data"}}` on stdout |
| `2` | Usage error, on stderr; the resident was not contacted |
| `3` | The resident is unreachable, or the transport or protocol failed |

In PowerShell, set the console encoding for non-ASCII text:

```powershell
[Console]::OutputEncoding = [Text.UTF8Encoding]::new()
```
