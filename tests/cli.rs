//! Process-level tests of the CLI subcommands (`shattered-islands <subcommand>`): exit codes and
//! output against an isolated resident. Run the `#[ignore]` ones with `--ignored --test-threads=1`
//! after `cargo build --examples`.

mod common;

use std::ffi::{OsStr, OsString};
use std::process::{Command, Output};
use std::time::Duration;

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
