# MCP server and command line

Both are clients of the resident's named pipe. Back to the [README](../README.md).

## MCP server

`borderless-shatter mcp` serves the Model Context Protocol over stdio: one tool per pipe method (`list_windows`, `apply`, `place`, `restore`, `restore_all`, `list_islands`, `get_profiles`, `set_profiles`, `diagnose`). Results come back as `structuredContent`; a resident error comes back as a tool result with `isError: true` and `code: message`. If the resident is not running, the first tool call starts it, and `_meta` then reports `started_resident`.


To register it in an MCP client, see the `mcp.json` example in the [README](../README.md#mcp-server).

## Command line

```
borderless-shatter <subcommand> [options] [--pretty]
```

The subcommands talk to the resident program, which must be running; the CLI never starts it.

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

A window is `--hwnd N`, or `--process P` with an optional `--title T`.

The result is JSON on stdout; `--pretty` indents it. Exit codes:

| Code | Meaning |
|---|---|
| `0` | Success |
| `1` | The resident answered with an error: `{"error":{"code","message","data"}}` on stdout |
| `2` | Usage error, on stderr; the resident was not contacted |
| `3` | The resident is unreachable, or the transport or protocol failed |

The release build is a Windows-subsystem program, so `cmd` and PowerShell do not wait for it when it is typed at the prompt, and its output is not captured unless you ask for it:

- In PowerShell, pipe through a cmdlet to wait and capture the output, and set the console encoding for non-ASCII text:

  ```powershell
  [Console]::OutputEncoding = [Text.UTF8Encoding]::new()
  $out = borderless-shatter list-windows --only-managed | Out-String
  borderless-shatter list-islands | ConvertFrom-Json
  borderless-shatter profiles get | Out-File profiles-copy.json
  ```

- In `cmd`, run it through `cmd /c`, which waits for it: `cmd /c borderless-shatter restore-all`. The exit code is then in `%ERRORLEVEL%`.
