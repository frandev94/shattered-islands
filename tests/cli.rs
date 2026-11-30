//! Process-level tests of the CLI subcommands (`shattered-islands <subcommand>`): exit codes and
//! output against an isolated resident. Run the `#[ignore]` ones with `--ignored --test-threads=1`
//! after `cargo build --examples`.

mod common;

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use common::{FRAME_BITS, Harness, island_rect, snap};
use serde_json::Value;
use shattered_islands::ipc::{ApplyResult, ListIslandsResult, RestoreResult};

/// Runs `cmd` to completion with English output.
fn run(mut cmd: Command) -> Output {
    cmd.env("SHATTERED_ISLANDS_LANG", "en")
        .output()
        .expect("run the CLI")
}

fn cli(h: &Harness, args: &[&str]) -> Output {
    run(h.command(args))
}

fn code(o: &Output) -> i32 {
    o.status.code().expect("exit code")
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn catalog_usage(json: &str) -> String {
    catalog_text(json, "cli.usage")
}

fn catalog_text(json: &str, key: &str) -> String {
    let v: Value = serde_json::from_str(json).expect("cli.json");
    v[key].as_str().expect(key).to_owned()
}

const EN_CLI: &str = include_str!("../locales/en/cli.json");
const ES_CLI: &str = include_str!("../locales/es/cli.json");

/// `list-islands` with the instance variables replaced by `new` / `old` (`None` = unset). Every
/// caller passes only INVALID values (or none): the CLI then exits 2 before touching any pipe and
/// can never reach a real resident.
fn with_instance_vars(h: &Harness, new: Option<&OsStr>, old: Option<&OsStr>) -> Output {
    let mut cmd = h.command(&["list-islands"]);
    cmd.env_remove("SHATTERED_ISLANDS_INSTANCE")
        .env_remove("BORDERLESS_SHATTER_INSTANCE");
    if let Some(v) = new {
        cmd.env("SHATTERED_ISLANDS_INSTANCE", v);
    }
    if let Some(v) = old {
        cmd.env("BORDERLESS_SHATTER_INSTANCE", v);
    }
    run(cmd)
}

/// `help` with the language variables replaced by `new` / `old` (`None` = unset).
fn help_with_lang_vars(h: &Harness, new: Option<&str>, old: Option<&str>) -> Output {
    let mut cmd = h.command(&["help"]);
    cmd.env_remove("SHATTERED_ISLANDS_LANG")
        .env_remove("BORDERLESS_SHATTER_LANG");
    if let Some(v) = new {
        cmd.env("SHATTERED_ISLANDS_LANG", v);
    }
    if let Some(v) = old {
        cmd.env("BORDERLESS_SHATTER_LANG", v);
    }
    cmd.output().expect("run help")
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn cli_old_instance_name_is_deprecated_but_still_validated() {
    let h = Harness::new("cli_old_instance_name_is_deprecated");
    let o = with_instance_vars(&h, None, Some(OsStr::new("old not valid!")));
    let err = stderr(&o);
    assert_eq!(code(&o), 2, "{err}");
    assert!(
        err.contains("old not valid!"),
        "the old name is read: {err}"
    );
    let warning =
        "warning: BORDERLESS_SHATTER_INSTANCE is deprecated; use SHATTERED_ISLANDS_INSTANCE";
    assert_eq!(
        err.matches(warning).count(),
        1,
        "exactly one warning: {err}"
    );
    assert!(o.stdout.is_empty());
}

#[test]
fn cli_new_instance_name_wins_over_the_old_one_without_a_warning() {
    let h = Harness::new("cli_new_instance_name_wins");
    let o = with_instance_vars(
        &h,
        Some(OsStr::new("new not valid!")),
        Some(OsStr::new("old not valid!")),
    );
    let err = stderr(&o);
    assert_eq!(code(&o), 2, "{err}");
    assert!(err.contains("new not valid!"), "{err}");
    assert!(!err.contains("old not valid!"), "{err}");
    assert!(!err.contains("deprecated"), "{err}");
}

#[test]
fn cli_refuses_a_non_unicode_instance_value() {
    use std::os::windows::ffi::OsStringExt;
    let h = Harness::new("cli_refuses_a_non_unicode_instance");
    let lone_surrogate = OsString::from_wide(&[u16::from(b'a'), 0xD800]);
    let o = with_instance_vars(&h, Some(&lone_surrogate), None);
    let err = stderr(&o);
    assert_eq!(code(&o), 2, "set but invalid, not unset: {err}");
    assert!(err.contains("SHATTERED_ISLANDS_INSTANCE"), "{err}");
    assert!(o.stdout.is_empty());
}

#[test]
fn cli_old_lang_name_is_deprecated_but_still_selects_the_language() {
    let h = Harness::new("cli_old_lang_name_is_deprecated");
    let o = help_with_lang_vars(&h, None, Some("es"));
    assert_eq!(code(&o), 0);
    assert_eq!(out(&o).trim_end(), catalog_usage(ES_CLI).trim_end());
    let err = stderr(&o);
    let warning = "warning: BORDERLESS_SHATTER_LANG is deprecated; use SHATTERED_ISLANDS_LANG";
    assert_eq!(
        err.matches(warning).count(),
        1,
        "exactly one warning: {err}"
    );
}

#[test]
fn cli_new_lang_name_wins_over_the_old_one_without_a_warning() {
    let h = Harness::new("cli_new_lang_name_wins");
    let o = help_with_lang_vars(&h, Some("en"), Some("es"));
    assert_eq!(code(&o), 0);
    assert_eq!(out(&o).trim_end(), catalog_usage(EN_CLI).trim_end());
    assert!(!stderr(&o).contains("deprecated"), "{}", stderr(&o));
}

#[test]
fn cli_exit_codes_without_resident() {
    let h = Harness::new("cli_exit_codes_without_resident");

    let o = cli(&h, &["list-islands"]);
    assert_eq!(code(&o), 3, "unreachable resident");
    assert!(!o.stderr.is_empty());
    let err = stderr(&o);
    assert!(
        err.contains(&catalog_text(EN_CLI, "cli.error.not_running")),
        "{err}"
    );
    assert!(
        !err.contains(&catalog_text(EN_CLI, "cli.error.old_version_running")),
        "no older pipe exists: {err}"
    );
    assert!(o.stdout.is_empty());

    assert_eq!(code(&cli(&h, &["apply"])), 2, "apply without a window");
    assert_eq!(
        code(&cli(&h, &["place", "--hwnd", "1"])),
        2,
        "place without --island"
    );
    assert_eq!(code(&cli(&h, &["help"])), 0);

    assert!(
        !h.pipe_reachable(Duration::ZERO),
        "the CLI must never start the resident"
    );
}

#[test]
fn cli_version_needs_no_resident() {
    let h = Harness::new("cli_version_needs_no_resident");
    let want = format!("shattered-islands {}\n", env!("CARGO_PKG_VERSION"));
    for arg in ["--version", "-v", "version"] {
        let o = cli(&h, &[arg]);
        assert_eq!(code(&o), 0, "{arg}: {}", stderr(&o));
        assert_eq!(out(&o), want, "{arg}");
        assert!(o.stderr.is_empty(), "{arg}: {}", stderr(&o));

        // An invalid instance value is a usage error for every other command, never for this one.
        let mut cmd = h.command(&[arg]);
        cmd.env("SHATTERED_ISLANDS_INSTANCE", "not valid!");
        let o = run(cmd);
        assert_eq!(code(&o), 0, "{arg} with a bad instance: {}", stderr(&o));
        assert_eq!(out(&o), want, "{arg} with a bad instance");
    }
    assert!(
        !h.pipe_reachable(Duration::ZERO),
        "version starts no resident"
    );
}

#[test]
fn cli_version_is_only_the_first_argument() {
    let h = Harness::new("cli_version_is_only_the_first_argument");
    let o = cli(&h, &["list-islands", "--version"]);
    assert_eq!(code(&o), 2, "{}", stderr(&o));
    assert!(o.stdout.is_empty());
}

#[test]
fn cli_usage_lists_the_version_flag() {
    for (catalog, line) in [
        (
            EN_CLI,
            "  help, --help\n  -v, --version   Print the version and exit.\n",
        ),
        (
            ES_CLI,
            "  help, --help\n  -v, --version   Muestra la versi\u{f3}n y termina.\n",
        ),
    ] {
        assert!(catalog_usage(catalog).contains(line), "{line:?}");
    }
}

/// A copy of the console exe with no GUI exe beside it must refuse to start one: the test never
/// starts the real resident or panel.
#[test]
fn console_exe_without_its_gui_exe_fails_instead_of_starting_it() {
    let h = Harness::new("console_exe_without_its_gui_exe");
    let dir = h.console_copy("solo");
    let want = dir.join("shattered-islands-gui.exe");
    for args in [&[][..], &["gui"]] {
        let o = run(h.command_in(&dir, args));
        assert_eq!(code(&o), 1, "{args:?}");
        let err = stderr(&o);
        let shown = err
            .strip_prefix("fatal: ")
            .and_then(|s| s.strip_suffix(" not found\n"));
        // Compared as paths: a CARGO_TARGET_DIR with `/` keeps them in CARGO_BIN_EXE_*, not in
        // the exe's own current_exe().
        assert_eq!(
            shown.map(Path::new),
            Some(want.as_path()),
            "{args:?}: {err:?}"
        );
        assert!(o.stdout.is_empty(), "{args:?}");
    }
    assert!(!h.pipe_reachable(Duration::ZERO), "no resident was started");
}

/// The console exe hands off to the GUI exe and returns: the GUI exe must not inherit the
/// caller's stdout/stderr pipes, or a captured run would wait for the resident to quit.
#[test]
fn console_exe_does_not_leak_its_stdio_to_the_gui_exe() {
    let h = Harness::new("console_exe_does_not_leak_stdio");
    let dir = h.console_copy("standin");
    h.standin_gui(&dir);
    for (n, args) in [&[][..], &["gui"]].into_iter().enumerate() {
        let pid_file = dir.join(format!("standin-{n}.pid"));
        let mut cmd = h.command_in(&dir, args);
        cmd.env("SI_STANDIN_PID_FILE", &pid_file);
        let started = Instant::now();
        let o = run(cmd);
        let took = started.elapsed();
        h.track_standin(&pid_file);
        assert_eq!(code(&o), 0, "{args:?}: {}", stderr(&o));
        assert!(
            took < Duration::from_secs(8),
            "{args:?}: a captured run waited {took:?} for the GUI exe to exit"
        );
    }
}

/// Everything else on the console exe is the CLI, even without a GUI exe beside it.
#[test]
fn console_exe_runs_the_cli_for_other_arguments() {
    let h = Harness::new("console_exe_runs_the_cli");
    let dir = h.console_copy("solo");
    let o = run(h.command_in(&dir, &["help"]));
    assert_eq!(code(&o), 0, "{}", stderr(&o));
    assert_eq!(out(&o).trim_end(), catalog_usage(EN_CLI).trim_end());
    let o = run(h.command_in(&dir, &["list-islands"]));
    assert_eq!(code(&o), 3, "{}", stderr(&o));
    assert!(stderr(&o).contains(&catalog_text(EN_CLI, "cli.error.not_running")));
}

/// A GUI exe that cannot be started is reported with the OS error, not as missing.
#[test]
fn console_exe_reports_a_gui_exe_that_cannot_start() {
    let h = Harness::new("console_exe_reports_a_broken_gui_exe");
    let dir = h.console_copy("solo");
    std::fs::write(dir.join("shattered-islands-gui.exe"), b"not a program").expect("fake exe");
    for args in [&[][..], &["gui"]] {
        let o = run(h.command_in(&dir, args));
        assert_eq!(code(&o), 1, "{args:?}");
        // Which OS error depends on the Windows build; it is never "not found": the file exists.
        let err = stderr(&o);
        assert!(
            err.starts_with("fatal: os error ") && err.ends_with('\n'),
            "{args:?}: {err}"
        );
        assert!(!err.contains("not found"), "{args:?}: {err}");
    }
}

/// The GUI exe keeps the CLI for other arguments (its own `--version` included).
#[test]
fn gui_exe_runs_the_cli_for_other_arguments() {
    let h = Harness::new("gui_exe_runs_the_cli");
    let o = run(h.gui_command(&["--version"]));
    assert_eq!(code(&o), 0, "{}", stderr(&o));
    assert_eq!(
        out(&o),
        format!("shattered-islands {}\n", env!("CARGO_PKG_VERSION"))
    );
    let o = run(h.gui_command(&["list-islands"]));
    assert_eq!(code(&o), 3, "{}", stderr(&o));
    assert!(!h.pipe_reachable(Duration::ZERO), "no resident was started");
}

#[test]
fn cli_reports_an_older_version_instead_of_not_running() {
    use tokio::net::windows::named_pipe::ServerOptions;

    let h = Harness::new("cli_reports_an_older_version");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let _enter = rt.enter();
    // An older resident owns the pre-rename pipe; nothing answers on the new one.
    let _older = ServerOptions::new()
        .first_pipe_instance(true)
        .create(h.legacy_pipe_name())
        .expect("older version's pipe");

    let o = cli(&h, &["list-islands"]);
    assert_eq!(code(&o), 3);
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(
        stderr.contains(&catalog_text(EN_CLI, "cli.error.old_version_running")),
        "{stderr}"
    );
    assert!(
        !stderr.contains(&catalog_text(EN_CLI, "cli.error.not_running")),
        "{stderr}"
    );
    assert!(o.stdout.is_empty());
}

#[test]
fn cli_help_follows_lang() {
    let h = Harness::new("cli_help_follows_lang");
    let mut texts = Vec::new();
    for (lang, catalog) in [
        ("en", include_str!("../locales/en/cli.json")),
        ("es", include_str!("../locales/es/cli.json")),
    ] {
        let mut cmd = h.command(&["help"]);
        let o = cmd
            .env("SHATTERED_ISLANDS_LANG", lang)
            .output()
            .expect("run help");
        assert_eq!(code(&o), 0, "{lang}");
        let text = out(&o);
        assert_eq!(text.trim_end(), catalog_usage(catalog).trim_end(), "{lang}");
        texts.push(text);
    }
    assert_ne!(texts[0], texts[1]);
    assert!(!h.pipe_reachable(Duration::ZERO), "help starts no resident");
}

#[test]
#[ignore = "opens a window and a resident; run with --ignored --test-threads=1"]
fn cli_place_and_restore_testwin() {
    let mut h = Harness::new("cli_place_and_restore_testwin");
    let mut c = h.start_resident();
    let w = h.testwin(&["--preset", "notepad"]);
    let hwnd = w.hwnd.to_string();
    let right = island_rect(&mut c, "halves-16-9", "right");

    let o = cli(&h, &["list-islands"]);
    assert_eq!(code(&o), 0);
    let compact: ListIslandsResult = serde_json::from_str(&out(&o)).expect("list-islands json");
    let o = cli(&h, &["list-islands", "--pretty"]);
    assert_eq!(code(&o), 0);
    assert!(out(&o).trim().lines().count() > 1, "--pretty is multi-line");
    let pretty: ListIslandsResult = serde_json::from_str(&out(&o)).expect("pretty json");
    assert_eq!(compact, pretty);

    let o = cli(
        &h,
        &["place", "--hwnd", &hwnd, "--island", "halves-16-9/right"],
    );
    assert_eq!(code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    let r: ApplyResult = serde_json::from_str(&out(&o)).expect("apply json");
    assert!(r.applied);
    let s = snap(w.hwnd);
    assert_eq!(s.rect, right);
    assert_eq!(s.style & FRAME_BITS, 0, "frame removed");

    let o = cli(&h, &["restore", "--hwnd", &hwnd]);
    assert_eq!(code(&o), 0);
    let r: RestoreResult = serde_json::from_str(&out(&o)).expect("restore json");
    assert!(r.restored && r.exact);
    assert_eq!(snap(w.hwnd), w.orig);

    // legacy alias test: the pre-rename ref reaches the same island
    let o = cli(
        &h,
        &["place", "--hwnd", &hwnd, "--island", "mitades-16-9/derecha"], // legacy alias test
    );
    assert_eq!(code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(snap(w.hwnd).rect, right);
    assert_eq!(code(&cli(&h, &["restore", "--hwnd", &hwnd])), 0);
    assert_eq!(snap(w.hwnd), w.orig);

    let o = cli(&h, &["restore", "--hwnd", "1"]);
    assert_eq!(code(&o), 1);
    let v: Value = serde_json::from_str(&out(&o)).expect("error json");
    assert_eq!(v["error"]["code"], "window_not_found");

    let o = cli(&h, &["place", "--hwnd", &hwnd, "--island", "nope/x"]);
    assert_eq!(code(&o), 1);
    let v: Value = serde_json::from_str(&out(&o)).expect("error json");
    assert_eq!(v["error"]["code"], "island_not_found");
}
