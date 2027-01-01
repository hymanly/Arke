// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! The advanced rename dialog: rules at the top, a live preview of every selected item below,
//! and Apply. The rule engine is `ops/srename.rs`; this module only collects the options, builds
//! the preview and sends the plan as one `RenameMany` operation.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, Context, Div, Entity, FocusHandle, Focusable as _, KeyBinding,
    MouseDownEvent, Role, Subscription, Window, actions, anchored, deferred, div, point, prelude::*,
    px,
};

use super::Explorer;
use super::ops::srename::{
    CandidateStatus, CaseMode, ConflictPolicy, Item, NumberScope, NumberStyle, Numbering, Preset,
    RuleMode, SrenamePlan, SrenameRules, Taken,
};
use super::ops::{OpFollowUp, SrenameFiles};
use crate::a11y::A11yExt as _;
use crate::components::{
    Button, Checkbox, Dialog, DialogButtons, DialogWidth, Segmented, segment,
};
use crate::net_dialog::{field, label};
use crate::settings::SettingsStore;
use crate::shell::FileOp;
use crate::text_input::{InputEvent, TextInput};
use crate::theme;

actions!(srename_dialog, [SrenameApply, SrenameCancel]);

const CONTEXT: &str = "SrenameDialog";

/// Which rule the dialog is editing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Template,
    FindReplace,
    Insert,
    Regex,
}

impl Mode {
    /// Every mode in the order the dialog shows them.
    const ALL: [Self; 4] = [
        Self::Template,
        Self::FindReplace,
        Self::Insert,
        Self::Regex,
    ];
}

/// Tokens a template understands, shown under the template box.
const TOKENS: &str = "{name}  {ext}  {num}  {date}  {time}  {modified}  {created}  {parent}  {size}  ·  {modified:yyyyMMdd}";

pub(crate) fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", SrenameCancel, Some(CONTEXT)),
        KeyBinding::new("enter", SrenameApply, Some(CONTEXT)),
    ]);
}

/// Everything the advanced rename dialog holds while it is open.
pub(crate) struct SrenameDialog {
    /// The items that were selected when it opened, in display order, with their check boxes.
    pub(crate) items: Vec<Item>,
    /// The folder rows are relative to (the folder shown, or the search root).
    root: Option<PathBuf>,
    /// The rows are search hits: the list's own selection follows the renamed hits.
    in_search: bool,
    template: Entity<TextInput>,
    find: Entity<TextInput>,
    replace: Entity<TextInput>,
    pub(crate) insert_keywords: Entity<TextInput>,
    pub(crate) insert_text: Entity<TextInput>,
    pub(crate) regex_pattern: Entity<TextInput>,
    pub(crate) regex_replace: Entity<TextInput>,
    start: Entity<TextInput>,
    step: Entity<TextInput>,
    padding: Entity<TextInput>,
    /// The name typed for a new preset.
    preset_name: Entity<TextInput>,
    /// The user's saved presets, as the dialog shows them.
    pub(crate) presets: Vec<Preset>,
    mode: Mode,
    match_case: bool,
    insert_after: bool,
    insert_first_only: bool,
    include_extension: bool,
    hide_unchanged: bool,
    case: CaseMode,
    scope: NumberScope,
    number_style: NumberStyle,
    conflict: ConflictPolicy,
    /// The current preview, rebuilt on every change.
    pub(crate) plan: SrenamePlan,
    /// Names already in the folders, for conflict detection.
    taken: Taken,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl SrenameDialog {
    /// The rules as the controls hold them now.
    fn rules(&self, cx: &App) -> SrenameRules {
        let number = |input: &Entity<TextInput>, default: u64| {
            input
                .read(cx)
                .text()
                .trim()
                .parse::<u64>()
                .unwrap_or(default)
        };
        let padding = self
            .padding
            .read(cx)
            .text()
            .trim()
            .parse::<usize>()
            .unwrap_or(0)
            .min(20);
        SrenameRules {
            mode: match self.mode {
                Mode::Template => RuleMode::Template(self.template.read(cx).text().to_owned()),
                Mode::FindReplace => RuleMode::FindReplace {
                    find: self.find.read(cx).text().to_owned(),
                    replace: self.replace.read(cx).text().to_owned(),
                    case_sensitive: self.match_case,
                },
                Mode::Insert => RuleMode::Insert {
                    keywords: self.insert_keywords.read(cx).text().to_owned(),
                    text: self.insert_text.read(cx).text().to_owned(),
                    after: self.insert_after,
                    first_only: self.insert_first_only,
                    case_sensitive: self.match_case,
                },
                Mode::Regex => RuleMode::Regex {
                    pattern: self.regex_pattern.read(cx).text().to_owned(),
                    replace: self.regex_replace.read(cx).text().to_owned(),
                    case_sensitive: self.match_case,
                },
            },
            include_extension: self.include_extension,
            case: self.case,
            numbering: Numbering {
                start: number(&self.start, 1),
                step: number(&self.step, 1),
                padding,
                scope: self.scope,
                style: self.number_style,
            },
            conflict: self.conflict,
            hide_unchanged: self.hide_unchanged,
        }
    }

    /// Recomputes the preview from the controls.
    fn rebuild(&mut self, cx: &App) {
        let rules = self.rules(cx);
        self.plan = SrenamePlan::build(&self.items, &rules, &self.taken);
    }
}

impl Explorer {
    /// Shift+F2: opens the advanced rename dialog for the selected items.
    pub(in crate::explorer) fn srename_files(
        &mut self,
        _: &SrenameFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.confirm_dialog.is_open() || self.srename.is_some() {
            return;
        }
        let Some(view) = self.rename_rows(None) else {
            return;
        };
        let in_search = self.search.mode;
        let selected: Vec<Arc<str>> = if in_search {
            if self.search_pick.picked {
                view.iter()
                    .filter(|entry| self.search_pick.selection.contains(&entry.name))
                    .map(|entry| Arc::clone(&entry.name))
                    .collect()
            } else {
                self.search
                    .cursor
                    .and_then(|ix| view.get(ix))
                    .map(|entry| Arc::clone(&entry.name))
                    .into_iter()
                    .collect()
            }
        } else {
            view.iter()
                .filter(|entry| self.selection.contains(&entry.name))
                .map(|entry| Arc::clone(&entry.name))
                .collect()
        };
        if selected.is_empty() {
            return;
        }
        let wanted: HashSet<&str> = selected.iter().map(|name| &**name).collect();
        let items: Vec<Item> = view
            .iter()
            .filter(|entry| wanted.contains(&*entry.name))
            .map(|entry| Item {
                row: Arc::clone(&entry.name),
                is_dir: entry.is_dir_like(),
                modified: entry.modified,
                created: entry.created,
                size: entry.size,
                enabled: true,
            })
            .collect();
        if items.is_empty() {
            return;
        }
        // Every name in the folder is in the way of a new one, not only the selected items.
        let mut taken = Taken::new();
        if !in_search
            && let Some(model) = self.model.as_ref()
        {
            for entry in model.entries.iter() {
                taken.insert_row(&entry.name);
            }
        }
        for entry in view.iter() {
            taken.insert_row(&entry.name);
        }
        let root = self.rename_root(None);
        let presets = SettingsStore::global(cx)
            .read(cx)
            .settings
            .srename_presets
            .clone();

        let template = cx.new(|cx| {
            let mut input = TextInput::new("", cx).key_stop();
            input.set_text("{name}", cx);
            input.select_all_text(cx);
            input
        });
        let find = cx.new(|cx| TextInput::new("", cx).key_stop());
        let replace = cx.new(|cx| TextInput::new("", cx).key_stop());
        let insert_keywords = cx.new(|cx| {
            TextInput::new(t!("srename.keywords"), cx).key_stop()
        });
        let insert_text = cx.new(|cx| {
            TextInput::new(t!("srename.insert_text"), cx).key_stop()
        });
        let regex_pattern = cx.new(|cx| TextInput::new("", cx).key_stop());
        let regex_replace = cx.new(|cx| TextInput::new("", cx).key_stop());
        let start = cx.new(|cx| {
            let mut input = TextInput::new("", cx).key_stop();
            input.set_text("1", cx);
            input
        });
        let step = cx.new(|cx| {
            let mut input = TextInput::new("", cx).key_stop();
            input.set_text("1", cx);
            input
        });
        let padding = cx.new(|cx| {
            let mut input = TextInput::new("", cx).key_stop();
            input.set_text("0", cx);
            input
        });
        let preset_name = cx.new(|cx| TextInput::new(t!("srename.preset_name"), cx).key_stop());
        let subscriptions = vec![
            cx.subscribe_in(&template, window, Self::on_srename_input),
            cx.subscribe_in(&find, window, Self::on_srename_input),
            cx.subscribe_in(&replace, window, Self::on_srename_input),
            cx.subscribe_in(&insert_keywords, window, Self::on_srename_input),
            cx.subscribe_in(&insert_text, window, Self::on_srename_input),
            cx.subscribe_in(&regex_pattern, window, Self::on_srename_input),
            cx.subscribe_in(&regex_replace, window, Self::on_srename_input),
            cx.subscribe_in(&start, window, Self::on_srename_input),
            cx.subscribe_in(&step, window, Self::on_srename_input),
            cx.subscribe_in(&padding, window, Self::on_srename_input),
            cx.subscribe_in(&preset_name, window, Self::on_preset_name_input),
        ];
        let input_focus = template.focus_handle(cx);
        let mut dialog = SrenameDialog {
            items,
            root,
            in_search,
            template,
            find,
            replace,
            insert_keywords,
            insert_text,
            regex_pattern,
            regex_replace,
            start,
            step,
            padding,
            preset_name,
            presets,
            mode: Mode::Template,
            match_case: false,
            insert_after: true,
            insert_first_only: true,
            include_extension: false,
            hide_unchanged: false,
            case: CaseMode::Keep,
            scope: NumberScope::All,
            number_style: NumberStyle::Decimal,
            conflict: ConflictPolicy::AutoNumber,
            plan: SrenamePlan {
                candidates: Vec::new(),
            },
            taken,
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        dialog.rebuild(cx);
        self.srename = Some(dialog);
        self.confirm_dialog.set_srename_open(true);
        window.focus(&input_focus, cx);
        cx.notify();
    }

    /// A key in one of the dialog's text boxes: typing rebuilds the preview, Enter applies and Esc
    /// closes.
    fn on_srename_input(
        &mut self,
        _: &Entity<TextInput>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Changed => {
                self.srename_rebuild(cx);
                cx.notify();
            }
            InputEvent::Confirm => self.apply_srename(window, cx),
            InputEvent::Cancel => self.close_srename(window, cx),
        }
    }

    /// A key in the preset name box: typing only enables Save, Enter saves, Esc closes.
    fn on_preset_name_input(
        &mut self,
        _: &Entity<TextInput>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Changed => cx.notify(),
            InputEvent::Confirm => self.save_srename_preset(cx),
            InputEvent::Cancel => self.close_srename(window, cx),
        }
    }

    fn srename_rebuild(&mut self, cx: &App) {
        if let Some(dialog) = self.srename.as_mut() {
            dialog.rebuild(cx);
        }
    }

    fn close_srename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.srename.take().is_some() {
            self.confirm_dialog.set_srename_open(false);
            window.focus(&self.list_focus, cx);
            cx.notify();
        }
    }

    fn srename_cancel(
        &mut self,
        _: &SrenameCancel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_srename(window, cx);
    }

    fn srename_apply_action(
        &mut self,
        _: &SrenameApply,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_srename(window, cx);
    }

    /// Applies the preview as one rename operation, selecting the new names afterwards.
    fn apply_srename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = self.srename.as_ref() else {
            return;
        };
        if !dialog.plan.can_apply() {
            return;
        }
        let Some(root) = dialog.root.clone() else {
            return;
        };
        let in_search = dialog.in_search;
        let mut items = Vec::new();
        let mut new_rows = Vec::new();
        for (row, new_name) in dialog.plan.renames() {
            items.push((root.join(&*row), new_name.clone()));
            let new_row =
                arke_core::tree::join(arke_core::tree::parent(&row), &new_name);
            new_rows.push(Arc::<str>::from(new_row));
        }
        if items.is_empty() {
            return;
        }
        self.srename = None;
        self.confirm_dialog.set_srename_open(false);
        let select = if in_search {
            Vec::new()
        } else {
            self.selection.select_names(new_rows.iter().cloned());
            new_rows
        };
        let follow = OpFollowUp::srename(self.current_path().map(Path::to_path_buf), select);
        window.focus(&self.list_focus, cx);
        self.run_op(FileOp::RenameMany { items }, follow, cx);
        cx.notify();
    }

    fn srename_set_mode(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(dialog) = self.srename.as_mut() {
            dialog.mode = mode;
            dialog.rebuild(cx);
            let focus = match mode {
                Mode::Template => dialog.template.focus_handle(cx),
                Mode::FindReplace => dialog.find.focus_handle(cx),
                Mode::Insert => dialog.insert_keywords.focus_handle(cx),
                Mode::Regex => dialog.regex_pattern.focus_handle(cx),
            };
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    fn srename_set_insert_after(&mut self, after: bool, cx: &mut Context<Self>) {
        if let Some(dialog) = self.srename.as_mut() {
            dialog.insert_after = after;
            dialog.rebuild(cx);
        }
        cx.notify();
    }

    fn srename_set_insert_first_only(&mut self, first_only: bool, cx: &mut Context<Self>) {
        if let Some(dialog) = self.srename.as_mut() {
            dialog.insert_first_only = first_only;
            dialog.rebuild(cx);
        }
        cx.notify();
    }

    fn srename_set_match_case(&mut self, on: bool, cx: &mut Context<Self>) {
        if let Some(dialog) = self.srename.as_mut() {
            dialog.match_case = on;
            dialog.rebuild(cx);
        }
        cx.notify();
    }

    fn srename_set_include_extension(&mut self, on: bool, cx: &mut Context<Self>) {
        if let Some(dialog) = self.srename.as_mut() {
            dialog.include_extension = on;
            dialog.rebuild(cx);
        }
        cx.notify();
    }

    fn srename_set_hide_unchanged(&mut self, on: bool, cx: &mut Context<Self>) {
        if let Some(dialog) = self.srename.as_mut() {
            dialog.hide_unchanged = on;
            dialog.rebuild(cx);
        }
        cx.notify();
    }

    fn srename_set_case(&mut self, case: CaseMode, cx: &mut Context<Self>) {
        if let Some(dialog) = self.srename.as_mut() {
            dialog.case = case;
            dialog.rebuild(cx);
        }
        cx.notify();
    }

    fn srename_set_scope(&mut self, scope: NumberScope, cx: &mut Context<Self>) {
        if let Some(dialog) = self.srename.as_mut() {
            dialog.scope = scope;
            dialog.rebuild(cx);
        }
        cx.notify();
    }

    fn srename_set_conflict(&mut self, conflict: ConflictPolicy, cx: &mut Context<Self>) {
        if let Some(dialog) = self.srename.as_mut() {
            dialog.conflict = conflict;
            dialog.rebuild(cx);
        }
        cx.notify();
    }

    fn srename_toggle_row(&mut self, ix: usize, enabled: bool, cx: &mut Context<Self>) {
        if let Some(dialog) = self.srename.as_mut()
            && let Some(item) = dialog.items.get_mut(ix)
        {
            item.enabled = enabled;
            dialog.rebuild(cx);
        }
        cx.notify();
    }

    fn srename_set_number_style(&mut self, style: NumberStyle, cx: &mut Context<Self>) {
        if let Some(dialog) = self.srename.as_mut() {
            dialog.number_style = style;
            dialog.rebuild(cx);
        }
        cx.notify();
    }

    /// Loads a preset into the controls and previews it.
    fn srename_apply_preset(&mut self, preset: Preset, cx: &mut Context<Self>) {
        let Some(dialog) = self.srename.as_mut() else {
            return;
        };
        let rules = preset.rules;
        dialog.include_extension = rules.include_extension;
        dialog.hide_unchanged = rules.hide_unchanged;
        dialog.case = rules.case;
        dialog.scope = rules.numbering.scope;
        dialog.number_style = rules.numbering.style;
        dialog.conflict = rules.conflict;
        let current_template = dialog.template.read(cx).text().to_owned();
        let (
            mode,
            template_text,
            find_text,
            replace_text,
            keywords_text,
            insert_text,
            pattern_text,
            regex_replace_text,
            match_case,
            insert_after,
            insert_first_only,
        ) = match &rules.mode {
            RuleMode::Template(text) => (
                Mode::Template,
                text.clone(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                false,
                true,
                true,
            ),
            RuleMode::FindReplace {
                find,
                replace,
                case_sensitive,
            } => (
                Mode::FindReplace,
                current_template,
                find.clone(),
                replace.clone(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                *case_sensitive,
                true,
                true,
            ),
            RuleMode::Insert {
                keywords,
                text,
                after,
                first_only,
                case_sensitive,
            } => (
                Mode::Insert,
                current_template,
                String::new(),
                String::new(),
                keywords.clone(),
                text.clone(),
                String::new(),
                String::new(),
                *case_sensitive,
                *after,
                *first_only,
            ),
            RuleMode::Regex {
                pattern,
                replace,
                case_sensitive,
            } => (
                Mode::Regex,
                current_template,
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                pattern.clone(),
                replace.clone(),
                *case_sensitive,
                true,
                true,
            ),
        };
        dialog.mode = mode;
        dialog.match_case = match_case;
        dialog.insert_after = insert_after;
        dialog.insert_first_only = insert_first_only;
        let template_input = dialog.template.clone();
        let find_input = dialog.find.clone();
        let replace_input = dialog.replace.clone();
        let keywords_input = dialog.insert_keywords.clone();
        let insert_text_input = dialog.insert_text.clone();
        let pattern_input = dialog.regex_pattern.clone();
        let regex_replace_input = dialog.regex_replace.clone();
        let start_input = dialog.start.clone();
        let step_input = dialog.step.clone();
        let padding_input = dialog.padding.clone();
        let start_text = rules.numbering.start.to_string();
        let step_text = rules.numbering.step.to_string();
        let padding_text = rules.numbering.padding.to_string();
        template_input.update(cx, |input, cx| input.set_text(template_text, cx));
        find_input.update(cx, |input, cx| input.set_text(find_text, cx));
        replace_input.update(cx, |input, cx| input.set_text(replace_text, cx));
        keywords_input.update(cx, |input, cx| input.set_text(keywords_text, cx));
        insert_text_input.update(cx, |input, cx| input.set_text(insert_text, cx));
        pattern_input.update(cx, |input, cx| input.set_text(pattern_text, cx));
        regex_replace_input.update(cx, |input, cx| input.set_text(regex_replace_text, cx));
        start_input.update(cx, |input, cx| input.set_text(start_text, cx));
        step_input.update(cx, |input, cx| input.set_text(step_text, cx));
        padding_input.update(cx, |input, cx| input.set_text(padding_text, cx));
        self.srename_rebuild(cx);
        cx.notify();
    }

    /// Saves the current rules under the typed preset name (replacing one of the same name).
    fn save_srename_preset(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.srename.as_ref() else {
            return;
        };
        let name = dialog.preset_name.read(cx).text().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let rules = dialog.rules(cx);
        let mut presets = dialog.presets.clone();
        if let Some(existing) = presets.iter_mut().find(|preset| preset.name == name) {
            existing.rules = rules;
        } else {
            presets.push(Preset { name, rules });
        }
        if let Some(dialog) = self.srename.as_mut() {
            dialog.presets.clone_from(&presets);
        }
        SettingsStore::global(cx).update(cx, |store, cx| {
            store.update(|st| st.srename_presets = presets, cx);
        });
        cx.notify();
    }

    /// Deletes one of the user's saved presets.
    fn delete_srename_preset(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(dialog) = self.srename.as_mut() else {
            return;
        };
        if ix >= dialog.presets.len() {
            return;
        }
        dialog.presets.remove(ix);
        let presets = dialog.presets.clone();
        SettingsStore::global(cx).update(cx, |store, cx| {
            store.update(|st| st.srename_presets = presets, cx);
        });
        cx.notify();
    }

    /// The dialog over the pane, when it is open.
    pub(crate) fn render_srename(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let dialog = self.srename.as_ref()?;
        let viewport = window.viewport_size();
        let this = cx.entity();

        let mode_choices = Segmented::new().children(Mode::ALL.iter().map(|mode| {
            let mode = *mode;
            choice(
                ("srename-mode", mode as usize),
                format!("srename-mode-{}", mode as usize),
                mode_label(mode),
                dialog.mode == mode,
                cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.srename_set_mode(mode, window, cx);
                }),
            )
        }));
        let options = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(theme::s_12())
            .child(
                Checkbox::new(
                    "srename-include-ext",
                    t!("srename.include_extension").into_owned(),
                    dialog.include_extension,
                )
                .key_stop()
                .on_toggle({
                    let this = this.clone();
                    move |on, _, cx| {
                        this.update(cx, |this, cx| {
                            this.srename_set_include_extension(on, cx);
                        });
                    }
                }),
            )
            .child(
                Checkbox::new(
                    "srename-hide-unchanged",
                    t!("srename.hide_unchanged").into_owned(),
                    dialog.hide_unchanged,
                )
                .key_stop()
                .on_toggle({
                    let this = this.clone();
                    move |on, _, cx| {
                        this.update(cx, |this, cx| {
                            this.srename_set_hide_unchanged(on, cx);
                        });
                    }
                }),
            )
            .when(dialog.mode != Mode::Template, |d| {
                d.child(
                    Checkbox::new(
                        "srename-match-case",
                        t!("srename.match_case").into_owned(),
                        dialog.match_case,
                    )
                    .key_stop()
                    .on_toggle({
                        let this = this.clone();
                        move |on, _, cx| {
                            this.update(cx, |this, cx| {
                                this.srename_set_match_case(on, cx);
                            });
                        }
                    }),
                )
            });
        let rule_row = match dialog.mode {
            Mode::Template => div()
                .flex()
                .flex_col()
                .gap(theme::s_4())
                .child(labeled(
                    t!("srename.mode_template").into_owned(),
                    &dialog.template,
                    window,
                    cx,
                ))
                .child(
                    div()
                        .text_size(theme::fs_12())
                        .text_color(theme::text_muted())
                        .child(TOKENS),
                ),
            Mode::FindReplace => div()
                .flex()
                .items_end()
                .gap(theme::s_8())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(labeled(t!("srename.find").into_owned(), &dialog.find, window, cx)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(labeled(
                            t!("srename.replace").into_owned(),
                            &dialog.replace,
                            window,
                            cx,
                        )),
                ),
            Mode::Insert => div()
                .flex()
                .flex_col()
                .gap(theme::s_8())
                .child(
                    div()
                        .flex()
                        .items_end()
                        .gap(theme::s_8())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .debug_selector(|| "srename-insert-keywords".to_owned())
                                .child(labeled(
                                    t!("srename.keywords").into_owned(),
                                    &dialog.insert_keywords,
                                    window,
                                    cx,
                                )),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .debug_selector(|| "srename-insert-text".to_owned())
                                .child(labeled(
                                    t!("srename.insert_text").into_owned(),
                                    &dialog.insert_text,
                                    window,
                                    cx,
                                )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(theme::s_12())
                        .child(
                            div()
                                .w(theme::scaled_px(170.))
                                .child(
                                    Segmented::new()
                                        .child(choice(
                                            ("srename-insert-at", 0),
                                            "srename-insert-after",
                                            t!("srename.insert_after").into_owned(),
                                            dialog.insert_after,
                                            cx.listener(|this, _: &ClickEvent, _, cx| {
                                                this.srename_set_insert_after(true, cx);
                                            }),
                                        ))
                                        .child(choice(
                                            ("srename-insert-at", 1),
                                            "srename-insert-before",
                                            t!("srename.insert_before").into_owned(),
                                            !dialog.insert_after,
                                            cx.listener(|this, _: &ClickEvent, _, cx| {
                                                this.srename_set_insert_after(false, cx);
                                            }),
                                        )),
                                ),
                        )
                        .child(
                            Checkbox::new(
                                "srename-first-only",
                                t!("srename.first_only").into_owned(),
                                dialog.insert_first_only,
                            )
                            .key_stop()
                            .on_toggle({
                                let this = this.clone();
                                move |on, _, cx| {
                                    this.update(cx, |this, cx| {
                                        this.srename_set_insert_first_only(on, cx);
                                    });
                                }
                            }),
                        ),
                ),
            Mode::Regex => div()
                .flex()
                .flex_col()
                .gap(theme::s_4())
                .child(
                    div()
                        .flex()
                        .items_end()
                        .gap(theme::s_8())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .debug_selector(|| "srename-regex-pattern".to_owned())
                                .child(labeled(
                                    t!("srename.pattern").into_owned(),
                                    &dialog.regex_pattern,
                                    window,
                                    cx,
                                )),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .debug_selector(|| "srename-regex-replace".to_owned())
                                .child(labeled(
                                    t!("srename.replacement").into_owned(),
                                    &dialog.regex_replace,
                                    window,
                                    cx,
                                )),
                        ),
                )
                .child(
                    div()
                        .text_size(theme::fs_12())
                        .text_color(theme::text_muted())
                        .child(t!("srename.regex_hint").into_owned()),
                ),
        };

        let case_choices = Segmented::new()
            .children(CaseMode::ALL.iter().map(|case| {
                let case = *case;
                choice(
                    ("srename-case", case as usize),
                    format!("srename-case-{}", case as usize),
                    case_label(case),
                    dialog.case == case,
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.srename_set_case(case, cx);
                    }),
                )
            }));
        let scope_choices = Segmented::new()
            .child(choice(
                ("srename-scope", 0),
                "srename-scope-all",
                t!("srename.scope_all").into_owned(),
                dialog.scope == NumberScope::All,
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.srename_set_scope(NumberScope::All, cx);
                }),
            ))
            .child(choice(
                ("srename-scope", 1),
                "srename-scope-ext",
                t!("srename.scope_ext").into_owned(),
                dialog.scope == NumberScope::PerExtension,
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.srename_set_scope(NumberScope::PerExtension, cx);
                }),
            ))
            .child(choice(
                ("srename-scope", 2),
                "srename-scope-folder",
                t!("srename.scope_folder").into_owned(),
                dialog.scope == NumberScope::PerFolder,
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.srename_set_scope(NumberScope::PerFolder, cx);
                }),
            ));
        let conflict_choices = Segmented::new()
            .child(choice(
                ("srename-conflict", 0),
                "srename-conflict-skip",
                t!("srename.conflict_skip").into_owned(),
                dialog.conflict == ConflictPolicy::Skip,
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.srename_set_conflict(ConflictPolicy::Skip, cx);
                }),
            ))
            .child(choice(
                ("srename-conflict", 1),
                "srename-conflict-number",
                t!("srename.conflict_number").into_owned(),
                dialog.conflict == ConflictPolicy::AutoNumber,
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.srename_set_conflict(ConflictPolicy::AutoNumber, cx);
                }),
            ))
            .child(choice(
                ("srename-conflict", 2),
                "srename-conflict-block",
                t!("srename.conflict_block").into_owned(),
                dialog.conflict == ConflictPolicy::Block,
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.srename_set_conflict(ConflictPolicy::Block, cx);
                }),
            ));
        let style_choices = Segmented::new().children(NumberStyle::ALL.iter().map(|style| {
            let style = *style;
            choice(
                ("srename-style", style as usize),
                format!("srename-style-{}", style as usize),
                style_symbol(style).to_owned(),
                dialog.number_style == style,
                cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.srename_set_number_style(style, cx);
                }),
            )
        }));

        let mut rows: Vec<AnyElement> = Vec::new();
        for candidate in dialog.plan.visible(dialog.hide_unchanged) {
            let Some(ix) = dialog
                .plan
                .candidates
                .iter()
                .position(|other| std::ptr::eq(other, candidate))
            else {
                continue;
            };
            let enabled = dialog.items.get(ix).is_some_and(|item| item.enabled);
            let (status_text, status_color) = match &candidate.status {
                CandidateStatus::Rename => (String::new(), theme::text_muted()),
                CandidateStatus::Unchanged => (
                    t!("srename.status_unchanged").into_owned(),
                    theme::text_muted(),
                ),
                CandidateStatus::Excluded => (
                    t!("srename.status_excluded").into_owned(),
                    theme::text_muted(),
                ),
                CandidateStatus::Skipped => (
                    t!("srename.status_skipped").into_owned(),
                    theme::text_muted(),
                ),
                CandidateStatus::Conflict => (
                    t!("srename.status_conflict").into_owned(),
                    theme::danger(),
                ),
                CandidateStatus::Invalid(error) => (error.to_string(), theme::danger()),
                CandidateStatus::InvalidRule(message) => (
                    t!("srename.invalid_regex", error = message).into_owned(),
                    theme::danger(),
                ),
            };
            let new_color = match &candidate.status {
                CandidateStatus::Rename if candidate.renumbered => theme::signal(),
                CandidateStatus::Rename => theme::text(),
                CandidateStatus::Invalid(_)
                | CandidateStatus::InvalidRule(_)
                | CandidateStatus::Conflict => theme::danger(),
                CandidateStatus::Unchanged
                | CandidateStatus::Excluded
                | CandidateStatus::Skipped => theme::text_muted(),
            };
            let original = candidate.original.clone();
            let new_name = candidate.new_name.clone();
            let row_this = this.clone();
            let row = Checkbox::new(("srename-row", ix), original.clone(), enabled)
                .key_stop()
                .on_toggle(move |on, _, cx| {
                    row_this.update(cx, |this, cx| {
                        this.srename_toggle_row(ix, on, cx);
                    });
                })
                .w_full()
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap(theme::s_8())
                        .child(
                            div()
                                .w(theme::scaled_px(180.))
                                .min_w_0()
                                .truncate()
                                .child(original),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_color(theme::text_muted())
                                .child("→"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(new_color)
                                .child(new_name),
                        )
                        .when(!status_text.is_empty(), |d| {
                            d.child(
                                div()
                                    .flex_none()
                                    .text_size(theme::fs_12())
                                    .text_color(status_color)
                                    .child(status_text),
                            )
                        }),
                )
                .into_any_element();
            rows.push(row);
        }
        let no_rows = rows.is_empty();
        let preview = div()
            .id("srename-preview")
            .debug_selector(|| "srename-preview".to_owned())
            .w_full()
            .h(theme::scaled_px(150.))
            .overflow_y_scroll()
            .rounded(theme::r_8())
            .border_1()
            .border_color(theme::line())
            .bg(theme::wash())
            .p(theme::s_4())
            .flex()
            .flex_col()
            .gap(theme::s_2())
            .when(no_rows, |d| {
                d.child(
                    div()
                        .px(theme::s_8())
                        .py(theme::s_8())
                        .text_size(theme::fs_12())
                        .text_color(theme::text_muted())
                        .child(t!("srename.no_rows").into_owned()),
                )
            })
            .children(rows);

        let summary = t!(
            "srename.will_rename",
            count = dialog.plan.changed_count()
        )
        .into_owned();
        let blocked = dialog.plan.candidates.iter().any(|c| c.blocked());
        let footer = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(theme::s_8())
            .child(
                div()
                    .text_size(theme::fs_12())
                    .text_color(theme::text_muted())
                    .child(summary),
            )
            .when(blocked, |d| {
                d.child(
                    div()
                        .text_size(theme::fs_12())
                        .text_color(theme::danger())
                        .child(t!("srename.blocked").into_owned()),
                )
            });

        let can_apply = dialog.plan.can_apply();
        let buttons = DialogButtons::new(
            Button::new("srename-cancel", t!("confirm.cancel").into_owned())
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.close_srename(window, cx);
                })),
            Button::new("srename-apply", t!("srename.apply").into_owned())
                .disabled(!can_apply)
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.apply_srename(window, cx);
                })),
        );

        let builtins = builtin_presets();
        let current_rules = dialog.rules(cx);
        let mut preset_rows: Vec<AnyElement> = Vec::new();
        for (ix, preset) in builtins.iter().chain(dialog.presets.iter()).enumerate() {
            let is_user = ix >= builtins.len();
            let user_ix = ix.saturating_sub(builtins.len());
            let active = preset.rules == current_rules;
            let name = preset.name.clone();
            let preset_for_click = preset.clone();
            let row_this = this.clone();
            let open = div()
                .id(("srename-preset", ix))
                .debug_selector(move || format!("srename-preset-{ix}"))
                .a11y(Role::Button, name.clone())
                .flex_1()
                .min_w_0()
                .h(theme::s_24())
                .px(theme::s_6())
                .flex()
                .items_center()
                .cursor_pointer()
                .rounded(theme::r_8())
                .text_size(theme::fs_12())
                .when(active, |d| d.bg(theme::wash()).text_color(theme::text()))
                .when(!active, |d| d.text_color(theme::text_muted()))
                .child(div().min_w_0().truncate().child(name))
                .on_click(move |_, _, cx| {
                    row_this.update(cx, |this, cx| {
                        this.srename_apply_preset(preset_for_click.clone(), cx);
                    });
                });
            let row = if is_user {
                let del_this = this.clone();
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_2())
                    .child(open)
                    .child(
                        div()
                            .id(("srename-preset-del", user_ix))
                            .debug_selector(move || format!("srename-preset-del-{user_ix}"))
                            .a11y(Role::Button, t!("srename.delete_preset").into_owned())
                            .flex_none()
                            .w(theme::s_20())
                            .h(theme::s_20())
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme::r_8())
                            .cursor_pointer()
                            .text_size(theme::fs_12())
                            .text_color(theme::text_muted())
                            .child("×")
                            .on_click(move |_, _, cx| {
                                del_this.update(cx, |this, cx| {
                                    this.delete_srename_preset(user_ix, cx);
                                });
                            }),
                    )
            } else {
                div().child(open)
            };
            preset_rows.push(row.into_any_element());
        }
        let save_disabled = dialog.preset_name.read(cx).text().trim().is_empty();
        let preset_list = div()
            .id("srename-presets")
            .debug_selector(|| "srename-presets".to_owned())
            .w_full()
            .h(theme::scaled_px(330.))
            .overflow_y_scroll()
            .rounded(theme::r_8())
            .border_1()
            .border_color(theme::line())
            .bg(theme::wash())
            .p(theme::s_4())
            .flex()
            .flex_col()
            .gap(theme::s_2())
            .children(preset_rows);
        let sidebar = div()
            .w(theme::scaled_px(150.))
            .flex_none()
            .flex()
            .flex_col()
            .gap(theme::s_4())
            .child(label(t!("srename.presets").into_owned()))
            .child(preset_list)
            .child(
                div()
                    .debug_selector(|| "srename-preset-name".to_owned())
                    .child(field(&dialog.preset_name, window, cx)),
            )
            .child(
                Button::new("srename-save-preset", t!("srename.save_preset").into_owned())
                    .disabled(save_disabled)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.save_srename_preset(cx);
                    })),
            );

        let main = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_8())
                    .child(mode_choices)
                    .child(options),
            )
            .child(rule_row)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .child(label(t!("srename.case").into_owned()))
                    .child(case_choices),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .child(label(t!("srename.numbering").into_owned()))
                    .child(
                        div()
                            .flex()
                            .items_end()
                            .gap(theme::s_8())
                            .child(
                                div().w(theme::scaled_px(64.)).child(labeled(
                                    t!("srename.start").into_owned(),
                                    &dialog.start,
                                    window,
                                    cx,
                                )),
                            )
                            .child(
                                div().w(theme::scaled_px(64.)).child(labeled(
                                    t!("srename.step").into_owned(),
                                    &dialog.step,
                                    window,
                                    cx,
                                )),
                            )
                            .child(
                                div().w(theme::scaled_px(64.)).child(labeled(
                                    t!("srename.padding").into_owned(),
                                    &dialog.padding,
                                    window,
                                    cx,
                                )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(theme::s_4())
                                    .child(label(t!("srename.scope").into_owned()))
                                    .child(scope_choices),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::s_4())
                            .child(label(t!("srename.number_style").into_owned()))
                            .child(div().w(theme::scaled_px(220.)).child(style_choices)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .child(label(t!("srename.conflict").into_owned()))
                    .child(conflict_choices),
            )
            .child(preview)
            .child(footer);

        let dialog_el = Dialog::new("srename", t!("srename.title").into_owned())
            .width(DialogWidth::Wider)
            .focus_scope(&dialog.focus)
            .key_context(CONTEXT)
            .on_action(cx.listener(Self::srename_apply_action))
            .on_action(cx.listener(Self::srename_cancel))
            .on_dismiss(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                this.close_srename(window, cx);
            }))
            .viewport(viewport)
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(theme::s_12())
                    .child(sidebar)
                    .child(main),
            )
            .buttons(buttons);

        Some(
            deferred(
                anchored()
                    .position(point(px(0.), px(0.)))
                    .child(dialog_el),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }
}

impl CaseMode {
    /// Every case choice in the order the dialog shows them.
    const ALL: [Self; 6] = [
        Self::Keep,
        Self::Upper,
        Self::Lower,
        Self::Title,
        Self::Sentence,
        Self::Toggle,
    ];
}

impl NumberStyle {
    /// Every number style in the order the dialog shows them.
    const ALL: [Self; 5] = [
        Self::Decimal,
        Self::UpperAlpha,
        Self::LowerAlpha,
        Self::Roman,
        Self::RomanLower,
    ];
}

fn style_symbol(style: NumberStyle) -> &'static str {
    match style {
        NumberStyle::Decimal => "1",
        NumberStyle::UpperAlpha => "A",
        NumberStyle::LowerAlpha => "a",
        NumberStyle::Roman => "I",
        NumberStyle::RomanLower => "i",
    }
}

/// The presets the dialog offers before the user's own.
fn builtin_presets() -> Vec<Preset> {
    vec![
        Preset {
            name: t!("srename.preset.spaces").into_owned(),
            rules: SrenameRules {
                mode: RuleMode::FindReplace {
                    find: " ".to_owned(),
                    replace: "_".to_owned(),
                    case_sensitive: false,
                },
                ..SrenameRules::default()
            },
        },
        Preset {
            name: t!("srename.preset.numbered").into_owned(),
            rules: SrenameRules {
                mode: RuleMode::Template("{name}_{num}".to_owned()),
                numbering: Numbering {
                    padding: 2,
                    ..Numbering::default()
                },
                ..SrenameRules::default()
            },
        },
        Preset {
            name: t!("srename.preset.title").into_owned(),
            rules: SrenameRules {
                case: CaseMode::Title,
                ..SrenameRules::default()
            },
        },
        Preset {
            name: t!("srename.preset.file_number").into_owned(),
            rules: SrenameRules {
                mode: RuleMode::Template("{num}_{name}".to_owned()),
                numbering: Numbering {
                    padding: 2,
                    ..Numbering::default()
                },
                ..SrenameRules::default()
            },
        },
        Preset {
            name: t!("srename.preset.timestamp").into_owned(),
            rules: SrenameRules {
                mode: RuleMode::Template("{name}_{modified:yyyyMMdd-HHmmss}".to_owned()),
                ..SrenameRules::default()
            },
        },
        Preset {
            name: t!("srename.preset.lower").into_owned(),
            rules: SrenameRules {
                case: CaseMode::Lower,
                ..SrenameRules::default()
            },
        },
    ]
}

fn mode_label(mode: Mode) -> String {
    match mode {
        Mode::Template => t!("srename.mode_template").into_owned(),
        Mode::FindReplace => t!("srename.mode_replace").into_owned(),
        Mode::Insert => t!("srename.mode_insert").into_owned(),
        Mode::Regex => t!("srename.mode_regex").into_owned(),
    }
}

fn case_label(case: CaseMode) -> String {
    match case {
        CaseMode::Keep => t!("srename.case_keep").into_owned(),
        CaseMode::Upper => t!("srename.case_upper").into_owned(),
        CaseMode::Lower => t!("srename.case_lower").into_owned(),
        CaseMode::Title => t!("srename.case_title").into_owned(),
        CaseMode::Sentence => t!("srename.case_sentence").into_owned(),
        CaseMode::Toggle => t!("srename.case_toggle").into_owned(),
    }
}

fn choice(
    id: (&'static str, usize),
    selector: impl Into<String>,
    text: String,
    active: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let selector = selector.into();
    let label = text.clone();
    div()
        .id(id)
        .debug_selector(move || selector.clone())
        .a11y(Role::RadioButton, label.clone())
        .aria_toggled(crate::a11y::toggled(active))
        .flex_1()
        .min_w_0()
        .h(theme::h_ctl())
        .px(theme::s_8())
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(theme::fs_12())
        .map(|d| segment(d, active, theme::text_muted()))
        .child(div().min_w_0().truncate().child(text))
        .on_click(on_click)
}

fn labeled(text: String, input: &Entity<TextInput>, window: &Window, cx: &App) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(theme::s_4())
        .child(label(text))
        .child(field(input, window, cx))
}
