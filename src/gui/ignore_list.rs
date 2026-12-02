//! "Ignored windows": the card at the end of Profiles that edits the ignore list of
//! `profiles.json` (`set_profiles` `ignore` / `remove_ignore`). Pure half on top (input check,
//! request bodies, labels), then the `IgnoreList` entity that `ProfilesView` owns and paints.
//!
//! Every add or remove is one call keyed by the entry (idempotent), sent without
//! `expected_revision`: there is no draft to protect. The parent locks the card while a profile
//! form is open, a save runs, the file is read-only or nothing is loaded yet.

use gpui_kit::AppContext as _;
use gpui_kit::base::{TestSupportExt as _, TestTextExt as _};
use gpui_kit::component::IconName;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Entity, EventEmitter, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, Styled, Subscription, Window, div, px,
};

use super::theme::{
    HIT, SP_1, SP_2, SP_3, TEXT_MD, TEXT_SM, card, danger, primary_button, secondary_button,
    text_muted,
};
use super::{Reply, ViewError, ipc_call, json_err, split};
use crate::i18n;
use crate::ipc::SetProfilesParams;
use crate::profiles::{EXCLUDED, EXCLUDED_CLASSES, IgnoreEntry, IgnoreKey, is_excluded};

// =================================================================== pure logic

/// Why the typed entry cannot be added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputError {
    /// Both fields are blank.
    Empty,
    /// The process is a path: only the file name is matched.
    Path,
    /// The list already has it.
    Duplicate,
    /// The built-in list already ignores it.
    Builtin,
}

impl InputError {
    pub fn text(self) -> String {
        i18n::t(match self {
            Self::Empty => "profiles.ignore.error.empty",
            Self::Path => "profiles.ignore.error.path",
            Self::Duplicate => "profiles.ignore.error.duplicate",
            Self::Builtin => "profiles.ignore.error.builtin",
        })
        .into_owned()
    }
}

/// The entry the two typed fields make, or why they cannot be added to `existing`.
pub fn ignore_input(
    process: &str,
    class: &str,
    existing: &[IgnoreEntry],
) -> Result<IgnoreEntry, InputError> {
    let (process, class) = (process.trim(), class.trim());
    let blank = |s: &str| (!s.is_empty()).then(|| s.to_owned());
    if process.is_empty() && class.is_empty() {
        return Err(InputError::Empty);
    }
    if process.contains(['\\', '/']) {
        return Err(InputError::Path);
    }
    let (process, class) = (blank(process), blank(class));
    let key = IgnoreKey::new(process.as_deref(), class.as_deref());
    let builtin = match (&process, &class) {
        (Some(p), None) => is_excluded(p),
        (None, Some(c)) => EXCLUDED_CLASSES.iter().any(|b| b.eq_ignore_ascii_case(c)),
        _ => false,
    };
    if builtin {
        return Err(InputError::Builtin);
    }
    if existing.iter().any(|e| IgnoreKey::of(e) == key) {
        return Err(InputError::Duplicate);
    }
    Ok(IgnoreEntry {
        process,
        class,
        ..Default::default()
    })
}

/// `set_profiles` body that adds (or replaces, by key) `entry`.
pub fn add_params(entry: IgnoreEntry) -> SetProfilesParams {
    SetProfilesParams {
        ignore: Some(vec![entry]),
        ..Default::default()
    }
}

/// `set_profiles` body that removes the entry with `entry`'s key.
pub fn remove_params(entry: &IgnoreEntry) -> SetProfilesParams {
    SetProfilesParams {
        remove_ignore: Some(vec![IgnoreKey::of(entry)]),
        ..Default::default()
    }
}

/// Row text: `game.exe`, `class X` or `game.exe · class X`.
pub fn entry_label(e: &IgnoreEntry) -> String {
    fn blank(s: &Option<String>) -> Option<&str> {
        s.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }
    match (blank(&e.process), blank(&e.class)) {
        (Some(p), None) => p.to_owned(),
        (None, Some(c)) => i18n::tf("profiles.ignore.label_class", &[("class", &c)]),
        (Some(p), Some(c)) => i18n::tf(
            "profiles.ignore.label_both",
            &[("process", &p), ("class", &c)],
        ),
        (None, None) => i18n::t("profiles.ignore.label_empty").into_owned(),
    }
}

// ====================================================================== the entity

/// The list changed on the resident: the parent reloads.
pub struct Saved;

pub struct IgnoreList {
    entries: Vec<IgnoreEntry>,
    pub(super) process: Entity<InputState>,
    pub(super) class: Entity<InputState>,
    /// Set by the parent (see the module doc).
    pub locked: bool,
    busy: bool,
    error: Option<InputError>,
    call_error: Option<ViewError>,
    /// An add went through: empty the inputs at the next render (it needs the window).
    clear: bool,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Saved> for IgnoreList {}

impl IgnoreList {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subs = Vec::new();
        let mut input = |placeholder: String, cx: &mut Context<Self>| {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            subs.push(cx.subscribe(&input, |t, _, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Change) {
                    t.error = None;
                    cx.notify();
                }
            }));
            input
        };
        let process = input(
            i18n::t("profiles.ignore.process_placeholder").into_owned(),
            cx,
        );
        let class = input(
            i18n::t("profiles.ignore.class_placeholder").into_owned(),
            cx,
        );
        Self {
            entries: Vec::new(),
            process,
            class,
            locked: true,
            busy: false,
            error: None,
            call_error: None,
            clear: false,
            _subs: subs,
        }
    }

    /// The saved list, as the last load saw it.
    pub fn set_entries(&mut self, entries: Vec<IgnoreEntry>, cx: &mut Context<Self>) {
        // The panel polls a reload every 5 s: only a changed list outdates the errors.
        if self.entries != entries {
            self.entries = entries;
            self.error = None;
            self.call_error = None;
        }
        cx.notify();
    }

    fn add(&mut self, cx: &mut Context<Self>) {
        let typed = |s: &Entity<InputState>| s.read(cx).value().to_string();
        match ignore_input(&typed(&self.process), &typed(&self.class), &self.entries) {
            Ok(entry) => {
                self.error = None;
                self.send(add_params(entry), true, cx);
            }
            Err(e) => {
                self.error = Some(e);
                cx.notify();
            }
        }
    }

    fn send(&mut self, params: SetProfilesParams, clear: bool, cx: &mut Context<Self>) {
        self.busy = true;
        self.call_error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let r = ipc_call(cx, move |c| {
                let body = serde_json::to_value(params).map_err(json_err)?;
                Ok(match split(c.call("set_profiles", body))? {
                    Reply::Ok(_) => None,
                    Reply::Remote(b) => Some(b),
                })
            })
            .await;
            this.update(cx, |t, cx| {
                t.busy = false;
                match r {
                    Ok(None) => {
                        t.clear = clear;
                        cx.emit(Saved);
                    }
                    Ok(Some(b)) => t.call_error = Some(ViewError::Remote(b)),
                    Err(f) => t.call_error = Some(ViewError::Failed(f)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The call error in the current language.
    fn call_error_text(&self) -> Option<String> {
        self.call_error.as_ref().map(ViewError::text)
    }
}

impl Render for IgnoreList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.clear) {
            for s in [&self.process, &self.class] {
                s.update(cx, |s, cx| s.set_value("", window, cx));
            }
        }
        let off = self.locked || self.busy;
        let field = |label: String, input: &Entity<InputState>, err: Option<String>| {
            div()
                .flex_1()
                .min_w(px(160.))
                .flex()
                .flex_col()
                .gap(SP_1)
                .child(
                    div()
                        .text_size(TEXT_SM)
                        .text_color(text_muted())
                        .child(label),
                )
                .child(Input::new(input).disabled(off))
                .when_some(err, |d, m| {
                    d.child(div().text_size(TEXT_SM).text_color(danger()).child(m))
                })
        };
        let path_error = (self.error == Some(InputError::Path)).then(|| InputError::Path.text());
        let row_error = self
            .error
            .filter(|e| *e != InputError::Path)
            .map(InputError::text);

        let mut list = div().flex().flex_col().gap(SP_1);
        if self.entries.is_empty() {
            list = list.child(
                div()
                    .text_color(text_muted())
                    .child(i18n::t("profiles.ignore.empty").into_owned()),
            );
        }
        for (i, e) in self.entries.iter().enumerate() {
            let entry = e.clone();
            list = list.child(
                div()
                    .id(SharedString::from(format!("ignore-row-{i}")))
                    .min_h(HIT)
                    .flex()
                    .items_center()
                    .gap(SP_3)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(entry_label(e)),
                    )
                    .child(
                        secondary_button(
                            SharedString::from(format!("ignore-remove-{i}")),
                            i18n::t("profiles.ignore.remove").into_owned(),
                            cx.listener(move |t, _, _, cx| {
                                t.send(remove_params(&entry), false, cx)
                            }),
                        )
                        .icon(IconName::Delete)
                        .aria_label(i18n::tf(
                            "profiles.ignore.remove_named",
                            &[("entry", &entry_label(e))],
                        ))
                        .disabled(off),
                    )
                    .test_support(),
            );
        }

        let builtin = i18n::tf(
            "profiles.ignore.builtin",
            &[
                ("processes", &EXCLUDED.join(", ")),
                ("classes", &EXCLUDED_CLASSES.join(", ")),
            ],
        );
        card()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(i18n::t("profiles.ignore.title").into_owned()),
            )
            .child(
                div()
                    .text_size(TEXT_MD)
                    .text_color(text_muted())
                    .child(i18n::t("profiles.ignore.help").into_owned()),
            )
            .child(list)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_start()
                    .gap(SP_2)
                    .child(field(
                        i18n::t("profiles.ignore.process").into_owned(),
                        &self.process,
                        path_error,
                    ))
                    .child(field(
                        i18n::t("profiles.ignore.class").into_owned(),
                        &self.class,
                        None,
                    ))
                    .child(
                        div().pt(SP_3).child(
                            primary_button(
                                "ignore-add",
                                i18n::t("profiles.ignore.add").into_owned(),
                                cx.listener(|t, _, _, cx| t.add(cx)),
                            )
                            .icon(IconName::Plus)
                            .disabled(off),
                        ),
                    ),
            )
            .when_some(row_error, |c, m| {
                c.child(
                    div()
                        .id("ignore-error")
                        .text_size(TEXT_SM)
                        .text_color(danger())
                        .child(m.clone())
                        .test_text(m)
                        .test_support(),
                )
            })
            .when_some(self.call_error_text(), |c, m| {
                c.child(
                    div()
                        .id("ignore-call-error")
                        .text_size(TEXT_SM)
                        .text_color(danger())
                        .child(m)
                        .test_support(),
                )
            })
            .child(
                div()
                    .text_size(TEXT_SM)
                    .text_color(text_muted())
                    .child(builtin),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Locale;

    fn entry(p: Option<&str>, c: Option<&str>) -> IgnoreEntry {
        IgnoreEntry {
            process: p.map(Into::into),
            class: c.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn both_blank_is_rejected() {
        assert_eq!(ignore_input(" ", "", &[]), Err(InputError::Empty));
    }

    #[test]
    fn a_path_is_rejected_for_the_file_name_only_rule() {
        assert_eq!(
            ignore_input(r"C:\g\game.exe", "", &[]),
            Err(InputError::Path)
        );
        assert_eq!(ignore_input("a/game.exe", "X", &[]), Err(InputError::Path));
    }

    #[test]
    fn a_duplicate_is_rejected_by_normalized_key() {
        let have = [entry(Some("Game.EXE"), None)];
        assert_eq!(
            ignore_input(" game.exe ", "", &have),
            Err(InputError::Duplicate)
        );
        // another key (both fields) is not a duplicate of the process-only entry
        assert!(ignore_input("game.exe", "X", &have).is_ok());
    }

    #[test]
    fn what_is_always_ignored_is_rejected() {
        assert_eq!(
            ignore_input("Explorer.exe", "", &[]),
            Err(InputError::Builtin)
        );
        assert_eq!(ignore_input("", "progman", &[]), Err(InputError::Builtin));
        // narrower than a built-in: a new rule
        assert!(ignore_input("explorer.exe", "Other", &[]).is_ok());
    }

    #[test]
    fn a_valid_input_makes_a_trimmed_entry() {
        assert_eq!(
            ignore_input(" game.exe ", " UnityWndClass", &[]),
            Ok(entry(Some("game.exe"), Some("UnityWndClass")))
        );
        assert_eq!(ignore_input("", "X", &[]), Ok(entry(None, Some("X"))));
    }

    #[test]
    fn request_bodies_carry_only_their_field() {
        let e = entry(Some("game.exe"), Some("X"));
        let a = serde_json::to_value(add_params(e.clone())).unwrap();
        assert_eq!(
            a["ignore"],
            serde_json::json!([{"process": "game.exe", "class": "X"}])
        );
        let r = serde_json::to_value(remove_params(&e)).unwrap();
        assert_eq!(
            r["remove_ignore"],
            serde_json::json!([{"process": "game.exe", "class": "x"}])
        );
        assert!(a.get("remove_ignore").is_none_or(|v| v.is_null()));
    }

    #[test]
    fn labels_name_the_fields_in_both_languages() {
        let _g = i18n::scoped_locale(Locale::En);
        assert_eq!(entry_label(&entry(Some("g.exe"), None)), "g.exe");
        assert_eq!(entry_label(&entry(None, Some("X"))), "class X");
        assert_eq!(
            entry_label(&entry(Some("g.exe"), Some("X"))),
            "g.exe · class X"
        );
        for blank in [entry(None, None), entry(Some("  "), Some(""))] {
            assert_eq!(entry_label(&blank), "(empty entry)");
        }
        i18n::set_locale(Locale::Es);
        assert_eq!(entry_label(&entry(None, Some("X"))), "clase X");
        for blank in [entry(None, None), entry(Some("  "), Some(""))] {
            let label = entry_label(&blank);
            assert_ne!(label, "(empty entry)");
            assert_eq!(label, i18n::t("profiles.ignore.label_empty"));
        }
    }

    use gpui_kit::{Bounds, TestAppContext, WindowBounds, WindowOptions, px, size};

    #[gpui_kit::test]
    fn a_failed_call_is_shown_in_the_language_current_at_render(cx: &mut TestAppContext) {
        let _g = i18n::scoped_locale(Locale::En);
        let (win, view) = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::gui::theme::install(cx);
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Default::default(),
                    size: size(px(800.), px(600.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(opts, cx, |w, cx| cx.new(|cx| IgnoreList::new(w, cx))).unwrap()
        });
        let mut cx = gpui_kit::VisualTestContext::from_window(win, cx);
        // Tests have no resident: the call fails as "unreachable".
        let params = add_params(entry(Some("game.exe"), None));
        cx.update(|_, app| view.update(app, |v, cx| v.send(params, true, cx)));
        cx.run_until_parked();
        let shown = |cx: &mut gpui_kit::VisualTestContext| {
            cx.update(|_, app| view.read(app).call_error_text())
        };
        let en = shown(&mut cx).expect("call error shown");
        i18n::set_locale(Locale::Es);
        let es = shown(&mut cx).expect("call error shown");
        assert_ne!(en, es, "the error follows the language");
        assert_eq!(es, i18n::t("common.error.resident_unreachable"));
    }

    fn open(cx: &mut TestAppContext) -> (gpui_kit::VisualTestContext, Entity<IgnoreList>) {
        let (win, view) = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::gui::theme::install(cx);
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Default::default(),
                    size: size(px(800.), px(600.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(opts, cx, |w, cx| cx.new(|cx| IgnoreList::new(w, cx))).unwrap()
        });
        (gpui_kit::VisualTestContext::from_window(win, cx), view)
    }

    fn painted(cx: &mut gpui_kit::VisualTestContext, id: &'static str) -> bool {
        cx.update(|w, _| gpui_kit::base::test_support::find(w, &[], &id.into()).is_some())
    }

    /// A reload that changes the list replaces what the errors were about: neither stays painted.
    #[gpui_kit::test]
    fn a_reload_that_changes_the_list_clears_both_errors(cx: &mut TestAppContext) {
        let _g = i18n::scoped_locale(Locale::En);
        let (mut cx, view) = open(cx);
        cx.update(|_, app| {
            view.update(app, |v, cx| {
                v.add(cx); // blank inputs: InputError::Empty
                v.send(add_params(entry(Some("game.exe"), None)), true, cx); // no resident
            })
        });
        cx.run_until_parked();
        assert!(painted(&mut cx, "ignore-error"));
        assert!(painted(&mut cx, "ignore-call-error"));
        let changed = vec![entry(Some("game.exe"), None)];
        cx.update(|_, app| view.update(app, |v, cx| v.set_entries(changed, cx)));
        cx.run_until_parked();
        assert!(!painted(&mut cx, "ignore-error"));
        assert!(!painted(&mut cx, "ignore-call-error"));
    }

    /// The panel polls a reload every 5 s: an unchanged list must not wipe a still-valid error.
    #[gpui_kit::test]
    fn a_reload_of_the_same_list_keeps_both_errors(cx: &mut TestAppContext) {
        let _g = i18n::scoped_locale(Locale::En);
        let (mut cx, view) = open(cx);
        cx.update(|_, app| {
            view.update(app, |v, cx| {
                v.add(cx);
                v.send(add_params(entry(Some("game.exe"), None)), true, cx);
            })
        });
        cx.run_until_parked();
        cx.update(|_, app| view.update(app, |v, cx| v.set_entries(vec![], cx)));
        cx.run_until_parked();
        assert!(painted(&mut cx, "ignore-error"));
        assert!(painted(&mut cx, "ignore-call-error"));
    }

    /// Three Remove buttons read as three different names.
    #[gpui_kit::test]
    fn each_remove_button_names_its_entry(cx: &mut TestAppContext) {
        let _g = i18n::scoped_locale(Locale::En);
        let (mut cx, view) = open(cx);
        let entries = vec![
            entry(Some("game.exe"), None),
            entry(None, Some("X")),
            entry(None, None),
        ];
        cx.update(|_, app| view.update(app, |v, cx| v.set_entries(entries, cx)));
        cx.run_until_parked();
        let ids: [&'static str; 3] = ["ignore-remove-0", "ignore-remove-1", "ignore-remove-2"];
        let names: Vec<Option<String>> = ids
            .iter()
            .map(|id| {
                let snap =
                    cx.update(|w, _| gpui_kit::base::test_support::find(w, &[], &(*id).into()));
                snap.and_then(|s| s.label().map(|l| l.to_string()))
            })
            .collect();
        assert_eq!(
            names,
            [
                Some("Remove game.exe".to_owned()),
                Some("Remove class X".to_owned()),
                Some("Remove (empty entry)".to_owned()),
            ]
        );
    }

    fn painted_texts(cx: &mut gpui_kit::VisualTestContext) -> Vec<String> {
        cx.update(|w, _| {
            gpui_kit::base::test_support::texts(w)
                .iter()
                .map(|t| t.text().to_owned())
                .collect()
        })
    }

    #[gpui_kit::test]
    fn an_input_error_is_painted_in_the_language_current_at_render(cx: &mut TestAppContext) {
        let _g = i18n::scoped_locale(Locale::En);
        let (mut cx, view) = open(cx);
        cx.update(|_, app| view.update(app, |v, cx| v.add(cx))); // blank inputs: InputError::Empty
        cx.run_until_parked();
        let en = InputError::Empty.text();
        assert!(painted_texts(&mut cx).contains(&en));
        i18n::set_locale(Locale::Es);
        cx.update(|_, app| view.update(app, |_, cx| cx.notify()));
        cx.run_until_parked();
        let es = InputError::Empty.text();
        assert_ne!(en, es);
        let shown = painted_texts(&mut cx);
        assert!(shown.contains(&es) && !shown.contains(&en), "{shown:?}");
    }
}
