// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Srename: advanced batch rename rules, independent of the Explorer-style rename in
//! `rename.rs`.
//!
//! Phase 1 is the rule engine and its preview plan:
//!
//! - a template with tokens (`{name}`, `{ext}`, `{full}`, `{num}`, `{date}`, `{time}`,
//!   `{modified}`, `{created}`, `{parent}`, `{size}`), or a literal find/replace;
//! - extension handling: keep the original extension, or let the rule cover the whole name;
//! - case conversion (upper, lower, title, sentence, toggle);
//! - file numbering: start, step, zero padding, and counting per folder or per extension;
//! - conflict policies: skip, auto-number, or block;
//! - a preview for every item, including invalid names and conflicts.
//!
//! The engine is pure: it takes items, rules and the names already in their folders, and returns
//! a plan. It does not touch the UI or the file system, so it can be unit-tested and reused by
//! the advanced rename dialog later.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use arke_core::path::{self, NameError};
use arke_core::time::civil_from_days;
use arke_core::tree;
use serde::{Deserialize, Serialize};

/// One item to rename.
#[derive(Clone, Debug)]
pub(crate) struct Item {
    /// The row name in the list; nested rows include their relative folder (`sub/file.txt`).
    pub row: Arc<str>,
    /// A folder keeps its whole name as the stem (no extension).
    pub is_dir: bool,
    /// Last write time, for `{modified}`.
    pub modified: Option<SystemTime>,
    /// Creation time, for `{created}`.
    pub created: Option<SystemTime>,
    /// Size in bytes, for `{size}`.
    pub size: u64,
    /// Whether the item takes part in this batch (the preview's check box).
    pub enabled: bool,
}

impl Item {
    /// An enabled item with no dates and size 0, for tests and simple callers.
    #[cfg(test)]
    pub(crate) fn new(row: impl Into<Arc<str>>, is_dir: bool) -> Self {
        Self {
            row: row.into(),
            is_dir,
            modified: None,
            created: None,
            size: 0,
            enabled: true,
        }
    }
}

/// How a new name is produced from the old one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RuleMode {
    /// Replace tokens in `template`. `{{` and `}}` are literal braces; an unknown `{token}` is
    /// kept as written.
    Template(String),
    /// Replace every occurrence of `find` with `replace` in the rule's target part.
    FindReplace {
        /// Text to look for; empty does nothing.
        find: String,
        /// Text put in its place.
        replace: String,
        /// Whether ASCII letters must match exactly; non-ASCII characters always match exactly.
        case_sensitive: bool,
    },
    /// Insert `text` before or after a literal keyword, without needing to know the rest of the
    /// name. Keywords are separated by spaces, commas or `|`; the longest keyword wins at a
    /// position.
    Insert {
        /// Keywords to anchor on, e.g. `镇 乡` or `镇|乡|街道`.
        keywords: String,
        /// Text inserted at the anchor.
        text: String,
        /// Insert after the keyword (true) or before it (false).
        after: bool,
        /// Only the first match in each name (true) or every match (false).
        first_only: bool,
        /// Whether ASCII letters must match exactly.
        case_sensitive: bool,
    },
    /// Replace regular expression matches with `replace`; `$1` and `${name}` refer to capture
    /// groups. An invalid pattern blocks applying the batch.
    Regex {
        /// The regular expression.
        pattern: String,
        /// The replacement text.
        replace: String,
        /// Whether the expression is case sensitive.
        case_sensitive: bool,
    },
}

/// How the rendered name changes letter case.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum CaseMode {
    /// Leave the case as it is.
    #[default]
    Keep,
    /// ALL UPPERCASE.
    Upper,
    /// all lowercase.
    Lower,
    /// Every Word Capitalized.
    Title,
    /// Only the first letter capitalized.
    Sentence,
    /// Invert each letter's case.
    Toggle,
}

/// Which items share a numbering counter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum NumberScope {
    /// One counter for the whole batch.
    #[default]
    All,
    /// One counter per original extension (folders and extensionless files share one).
    PerExtension,
    /// One counter per folder (nested rows in expanded folders count separately).
    PerFolder,
}

/// How a number is written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum NumberStyle {
    /// 1, 2, 3; zero-padded to `padding`.
    #[default]
    Decimal,
    /// A, B, ..., Z, AA, AB...
    UpperAlpha,
    /// a, b, ..., z, aa, ab...
    LowerAlpha,
    /// I, II, III, IV...
    Roman,
    /// i, ii, iii, iv...
    RomanLower,
}

/// How `{num}` is turned into a number.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Numbering {
    /// First number given.
    pub start: u64,
    /// How much each next number grows; 0 gives every item the same number.
    pub step: u64,
    /// Zero-pad to this width; 0 means no padding.
    pub padding: usize,
    /// What shares a counter.
    pub scope: NumberScope,
    /// How the number is written.
    pub style: NumberStyle,
}

impl Default for Numbering {
    fn default() -> Self {
        Self {
            start: 1,
            step: 1,
            padding: 0,
            scope: NumberScope::All,
            style: NumberStyle::Decimal,
        }
    }
}

/// What happens when a new name is already taken.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ConflictPolicy {
    /// Leave the conflicting item as it is.
    Skip,
    /// Give the item the first free numbered name (`name (2).ext`), as File Explorer does.
    #[default]
    AutoNumber,
    /// Keep the desired name in the preview and block applying until it is resolved.
    Block,
}

/// Everything the engine needs to compute new names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SrenameRules {
    /// Template or find/replace rule.
    pub mode: RuleMode,
    /// When false the original extension is kept outside the rule and appended afterwards.
    /// When true the rule covers the whole name and `{ext}` must be written in the template if
    /// the extension is to stay.
    pub include_extension: bool,
    /// Case conversion applied to the rendered part, before the kept extension is appended.
    pub case: CaseMode,
    /// Numbering options for `{num}` (and `{n}`).
    pub numbering: Numbering,
    /// What to do with a new name that is already taken.
    pub conflict: ConflictPolicy,
    /// Hide unchanged and excluded rows from the preview.
    pub hide_unchanged: bool,
}

impl Default for SrenameRules {
    fn default() -> Self {
        Self {
            mode: RuleMode::Template("{name}".to_owned()),
            include_extension: false,
            case: CaseMode::Keep,
            numbering: Numbering::default(),
            conflict: ConflictPolicy::AutoNumber,
            hide_unchanged: false,
        }
    }
}

/// A saved set of rename rules, as the presets list in the advanced rename dialog stores them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Preset {
    /// What the user sees and picks it by.
    pub name: String,
    /// The rules it applies.
    pub rules: SrenameRules,
}

/// The names already in each folder, lowercased, used to detect conflicts.
#[derive(Clone, Debug, Default)]
pub(crate) struct Taken {
    by_folder: HashMap<String, HashSet<String>>,
}

impl Taken {
    /// No names yet.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Adds the item's own leaf name to the folder its row is in.
    pub(crate) fn insert_row(&mut self, row: &str) {
        let folder = folder_of(row).to_owned();
        self.insert(&folder, tree::leaf(row));
    }

    /// Adds `name` to the folder named by `folder` (`""` for the folder shown).
    pub(crate) fn insert(&mut self, folder: &str, name: &str) {
        self.by_folder
            .entry(folder.to_owned())
            .or_default()
            .insert(name.to_lowercase());
    }

    fn contains(&self, folder: &str, lower: &str) -> bool {
        self.by_folder
            .get(folder)
            .is_some_and(|names| names.contains(lower))
    }

    fn names_in(&self, folder: &str) -> impl Iterator<Item = &String> {
        self.by_folder
            .get(folder)
            .into_iter()
            .flat_map(HashSet::iter)
    }
}

/// How one preview row ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CandidateStatus {
    /// The item will be renamed to `new_name`.
    Rename,
    /// The computed name is the same as the old one.
    Unchanged,
    /// The user left the item out of this batch.
    Excluded,
    /// The computed name is not valid on Windows; applying is blocked.
    Invalid(NameError),
    /// The rule itself cannot be applied (for example an invalid regular expression).
    InvalidRule(String),
    /// The desired name is taken; applying is blocked.
    Conflict,
    /// The desired name is taken and the conflict policy left the item as it was.
    Skipped,
}

/// One row of the preview.
#[derive(Clone, Debug)]
pub(crate) struct Candidate {
    /// The row this came from, as in [`Item::row`].
    pub row: Arc<str>,
    /// The old leaf name.
    pub original: String,
    /// The name it will have; for `Skipped` and `Excluded` this is `original`.
    pub new_name: String,
    /// Whether it is a folder.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the preview shows names without a folder marker for now"
        )
    )]
    pub is_dir: bool,
    /// What happens to this item.
    pub status: CandidateStatus,
    /// True when the conflict policy changed the name to a free numbered one.
    pub renumbered: bool,
}

impl Candidate {
    /// Whether this row will actually be renamed to a different name.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the preview reads CandidateStatus directly"
        )
    )]
    pub(crate) fn changed(&self) -> bool {
        self.status == CandidateStatus::Rename && self.new_name != self.original
    }

    /// Whether this row stops the batch from being applied.
    pub(crate) fn blocked(&self) -> bool {
        matches!(
            self.status,
            CandidateStatus::Invalid(_)
                | CandidateStatus::InvalidRule(_)
                | CandidateStatus::Conflict
        )
    }
}

/// The result of applying [`SrenameRules`] to a list of items.
#[derive(Clone, Debug)]
pub(crate) struct SrenamePlan {
    /// One candidate per item, in the same order.
    pub candidates: Vec<Candidate>,
}

impl SrenamePlan {
    /// Builds a plan using the current time for `{date}` and `{time}`.
    pub(crate) fn build(items: &[Item], rules: &SrenameRules, taken: &Taken) -> Self {
        Self::build_at(items, rules, taken, SystemTime::now())
    }

    /// Builds a plan with an explicit time, so tests and previews are reproducible.
    pub(crate) fn build_at(
        items: &[Item],
        rules: &SrenameRules,
        taken: &Taken,
        now: SystemTime,
    ) -> Self {
        let count = items.len();
        let split: Vec<(String, String)> = items
            .iter()
            .map(|item| {
                let leaf = tree::leaf(&item.row);
                let (stem, ext) = split_name(leaf, item.is_dir);
                (stem.to_owned(), ext.to_owned())
            })
            .collect();

        let numbers = assign_numbers(items, &split, rules);

        struct Raw {
            original: String,
            new_name: String,
            error: Option<NameError>,
            rule_error: Option<String>,
        }

        let raw: Vec<Raw> = items
            .iter()
            .enumerate()
            .map(|(ix, item)| {
                let original = tree::leaf(&item.row).to_owned();
                if !item.enabled {
                    return Raw {
                        original: original.clone(),
                        new_name: original,
                        error: None,
                        rule_error: None,
                    };
                }
                let (stem, ext) = &split[ix];
                let ext_no_dot = ext.strip_prefix('.').unwrap_or(ext.as_str());
                let parent = tree::parent(&item.row).unwrap_or("");
                let target = if rules.include_extension {
                    original.as_str()
                } else {
                    stem.as_str()
                };
                let (rendered, rule_error) = match &rules.mode {
                    RuleMode::Template(template) => (
                        render_template(
                            template,
                            item,
                            stem,
                            ext_no_dot,
                            &original,
                            parent,
                            numbers[ix],
                            rules.numbering.padding,
                            rules.numbering.style,
                            now,
                        ),
                        None,
                    ),
                    RuleMode::FindReplace {
                        find,
                        replace,
                        case_sensitive,
                    } => (
                        find_replace(target, find, replace, *case_sensitive),
                        None,
                    ),
                    RuleMode::Insert {
                        keywords,
                        text,
                        after,
                        first_only,
                        case_sensitive,
                    } => (
                        insert_keywords(
                            target,
                            keywords,
                            text,
                            *after,
                            *first_only,
                            *case_sensitive,
                        ),
                        None,
                    ),
                    RuleMode::Regex {
                        pattern,
                        replace,
                        case_sensitive,
                    } => match regex_replace(target, pattern, replace, *case_sensitive) {
                        Ok(rendered) => (rendered, None),
                        Err(error) => (target.to_owned(), Some(error)),
                    },
                };
                let cased = convert_case(&rendered, rules.case);
                let new_name = if rules.include_extension {
                    cased
                } else {
                    format!("{cased}{ext}")
                };
                let error = path::validate_file_name(&new_name).err();
                Raw {
                    original,
                    new_name,
                    error,
                    rule_error,
                }
            })
            .collect();

        // An item leaves its old name when its valid new name differs (ignoring case). Another
        // item may then take that name in the same batch (for example a swap). When an item ends
        // up skipped or blocked it is not leaving after all, so the decisions are repeated until
        // stable.
        let mut leaving: Vec<bool> = (0..count)
            .map(|ix| {
                items[ix].enabled
                    && raw[ix].error.is_none()
                    && raw[ix].rule_error.is_none()
                    && raw[ix].new_name.to_lowercase() != raw[ix].original.to_lowercase()
            })
            .collect();
        let mut statuses = vec![CandidateStatus::Excluded; count];
        let mut names: Vec<String> = raw.iter().map(|r| r.original.clone()).collect();
        let mut renumbered = vec![false; count];

        loop {
            let vacated: HashSet<(String, String)> = (0..count)
                .filter(|&ix| leaving[ix])
                .map(|ix| {
                    (
                        folder_of(&items[ix].row).to_owned(),
                        raw[ix].original.to_lowercase(),
                    )
                })
                .collect();
            let mut claimed: HashSet<(String, String)> = HashSet::new();
            let mut changed = false;

            for ix in 0..count {
                let item = &items[ix];
                let folder = folder_of(&item.row).to_owned();
                let original_lower = raw[ix].original.to_lowercase();

                if !item.enabled {
                    statuses[ix] = CandidateStatus::Excluded;
                    names[ix] = raw[ix].original.clone();
                    renumbered[ix] = false;
                    continue;
                }
                if let Some(message) = raw[ix].rule_error.clone() {
                    statuses[ix] = CandidateStatus::InvalidRule(message);
                    names[ix] = raw[ix].original.clone();
                    renumbered[ix] = false;
                    continue;
                }
                if let Some(error) = raw[ix].error {
                    statuses[ix] = CandidateStatus::Invalid(error);
                    names[ix] = raw[ix].new_name.clone();
                    renumbered[ix] = false;
                    continue;
                }

                let desired_lower = raw[ix].new_name.to_lowercase();
                let desired_key = (folder.clone(), desired_lower.clone());
                let free = desired_lower == original_lower
                    || !taken.contains(&folder, &desired_lower)
                    || vacated.contains(&(folder.clone(), desired_lower.clone()));
                let available = free && !claimed.contains(&desired_key);

                if available {
                    statuses[ix] = if raw[ix].new_name == raw[ix].original {
                        CandidateStatus::Unchanged
                    } else {
                        CandidateStatus::Rename
                    };
                    names[ix] = raw[ix].new_name.clone();
                    renumbered[ix] = false;
                    claimed.insert(desired_key);
                } else {
                    match rules.conflict {
                        ConflictPolicy::Skip => {
                            statuses[ix] = CandidateStatus::Skipped;
                            names[ix] = raw[ix].original.clone();
                            renumbered[ix] = false;
                        }
                        ConflictPolicy::Block => {
                            statuses[ix] = CandidateStatus::Conflict;
                            names[ix] = raw[ix].new_name.clone();
                            renumbered[ix] = false;
                        }
                        ConflictPolicy::AutoNumber => {
                            let mut busy: HashSet<String> =
                                taken.names_in(&folder).cloned().collect();
                            busy.remove(&original_lower);
                            for (claimed_folder, name) in &claimed {
                                if claimed_folder == &folder {
                                    busy.insert(name.clone());
                                }
                            }
                            for (other_ix, other) in items.iter().enumerate() {
                                if other_ix != ix
                                    && other.enabled
                                    && raw[other_ix].error.is_none()
                                    && folder_of(&other.row) == folder
                                {
                                    busy.insert(raw[other_ix].new_name.to_lowercase());
                                }
                            }
                            let free = free_name(&raw[ix].new_name, item.is_dir, &busy);
                            if free.to_lowercase() == desired_lower {
                                statuses[ix] = CandidateStatus::Conflict;
                                names[ix] = raw[ix].new_name.clone();
                                renumbered[ix] = false;
                            } else if let Some(error) = path::validate_file_name(&free).err() {
                                statuses[ix] = CandidateStatus::Invalid(error);
                                names[ix] = free;
                                renumbered[ix] = false;
                            } else {
                                statuses[ix] = CandidateStatus::Rename;
                                names[ix] = free.clone();
                                renumbered[ix] = true;
                                claimed.insert((folder.clone(), free.to_lowercase()));
                            }
                        }
                    }
                }

                if leaving[ix] && statuses[ix] != CandidateStatus::Rename {
                    changed = true;
                }
            }

            if !changed {
                break;
            }
            for ix in 0..count {
                if leaving[ix] && statuses[ix] != CandidateStatus::Rename {
                    leaving[ix] = false;
                }
            }
        }

        let candidates = items
            .iter()
            .enumerate()
            .map(|(ix, item)| Candidate {
                row: Arc::clone(&item.row),
                original: raw[ix].original.clone(),
                new_name: names[ix].clone(),
                is_dir: item.is_dir,
                status: statuses[ix].clone(),
                renumbered: renumbered[ix],
            })
            .collect();

        Self { candidates }
    }

    /// The renames to run, in display order, as `(row, new leaf name)`.
    pub(crate) fn renames(&self) -> Vec<(Arc<str>, String)> {
        self.candidates
            .iter()
            .filter(|candidate| candidate.status == CandidateStatus::Rename)
            .map(|candidate| (Arc::clone(&candidate.row), candidate.new_name.clone()))
            .collect()
    }

    /// Whether applying is possible: something changes and no row is invalid or in conflict.
    pub(crate) fn can_apply(&self) -> bool {
        self.candidates
            .iter()
            .any(|candidate| candidate.status == CandidateStatus::Rename)
            && !self.candidates.iter().any(Candidate::blocked)
    }

    /// How many rows would be renamed.
    pub(crate) fn changed_count(&self) -> usize {
        self.candidates
            .iter()
            .filter(|candidate| candidate.status == CandidateStatus::Rename)
            .count()
    }

    /// The rows to show in the preview, leaving out unchanged and excluded ones when asked.
    pub(crate) fn visible(&self, hide_unchanged: bool) -> impl Iterator<Item = &Candidate> {
        self.candidates.iter().filter(move |candidate| {
            !hide_unchanged
                || !matches!(
                    candidate.status,
                    CandidateStatus::Unchanged | CandidateStatus::Excluded
                )
        })
    }
}

fn assign_numbers(
    items: &[Item],
    split: &[(String, String)],
    rules: &SrenameRules,
) -> Vec<Option<u64>> {
    let mut counters: HashMap<String, u64> = HashMap::new();
    items
        .iter()
        .enumerate()
        .map(|(ix, item)| {
            if !item.enabled {
                return None;
            }
            let (_, ext) = &split[ix];
            let ext_no_dot = ext.strip_prefix('.').unwrap_or(ext.as_str());
            let key = match rules.numbering.scope {
                NumberScope::All => String::new(),
                NumberScope::PerExtension => ext_no_dot.to_lowercase(),
                NumberScope::PerFolder => folder_of(&item.row).to_owned(),
            };
            let next = counters.entry(key).or_insert(rules.numbering.start);
            let number = *next;
            *next = next.saturating_add(rules.numbering.step);
            Some(number)
        })
        .collect()
}

/// Folder part of a row: `""` for the folder shown, `sub` for a row inside an expanded folder.
fn folder_of(row: &str) -> &str {
    tree::parent(row).unwrap_or("")
}

/// Splits a leaf name into its stem and its extension with the dot (`""` when none).
fn split_name(name: &str, is_dir: bool) -> (&str, &str) {
    if is_dir {
        (name, "")
    } else {
        path::split_hidden_extension(name)
    }
}

fn render_template(
    template: &str,
    item: &Item,
    stem: &str,
    ext_no_dot: &str,
    full: &str,
    parent: &str,
    number: Option<u64>,
    padding: usize,
    style: NumberStyle,
    now: SystemTime,
) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' => {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    out.push('{');
                    continue;
                }
                let mut token = String::new();
                let mut closed = false;
                for next in chars.by_ref() {
                    if next == '}' {
                        closed = true;
                        break;
                    }
                    token.push(next);
                }
                if !closed {
                    out.push('{');
                    out.push_str(&token);
                    continue;
                }
                let (head, format) = match token.split_once(':') {
                    Some((head, format)) => (head.trim().to_ascii_lowercase(), Some(format.trim())),
                    None => (token.trim().to_ascii_lowercase(), None),
                };
                match head.as_str() {
                    "name" => out.push_str(stem),
                    "ext" => out.push_str(ext_no_dot),
                    "full" => out.push_str(full),
                    "parent" => out.push_str(parent),
                    "num" | "n" => {
                        out.push_str(&format_number(number.unwrap_or(0), padding, style));
                    }
                    "size" => out.push_str(&item.size.to_string()),
                    "date" => out.push_str(&format_when(now, format, "yyyy-MM-dd")),
                    "time" => out.push_str(&format_when(now, format, "HH-mm-ss")),
                    "modified" => {
                        if let Some(time) = item.modified {
                            out.push_str(&format_when(time, format, "yyyy-MM-dd_HH-mm-ss"));
                        }
                    }
                    "created" => {
                        if let Some(time) = item.created {
                            out.push_str(&format_when(time, format, "yyyy-MM-dd_HH-mm-ss"));
                        }
                    }
                    _ => {
                        out.push('{');
                        out.push_str(&token);
                        out.push('}');
                    }
                }
            }
            '}' => {
                if chars.peek() == Some(&'}') {
                    chars.next();
                }
                out.push('}');
            }
            _ => out.push(c),
        }
    }
    out
}

fn format_number(number: u64, padding: usize, style: NumberStyle) -> String {
    match style {
        NumberStyle::Decimal => {
            if padding == 0 {
                number.to_string()
            } else {
                format!("{number:0width$}", width = padding)
            }
        }
        NumberStyle::UpperAlpha => alpha_number(number).to_ascii_uppercase(),
        NumberStyle::LowerAlpha => alpha_number(number).to_ascii_lowercase(),
        NumberStyle::Roman => roman_number(number).to_ascii_uppercase(),
        NumberStyle::RomanLower => roman_number(number).to_ascii_lowercase(),
    }
}

/// Bijective base-26 letters: 1 -> A, 26 -> Z, 27 -> AA.
fn alpha_number(mut number: u64) -> String {
    if number == 0 {
        return "0".to_owned();
    }
    let mut letters = Vec::new();
    while number > 0 {
        number -= 1;
        letters.push((b'A' + (number % 26) as u8) as char);
        number /= 26;
    }
    letters.iter().rev().collect()
}

/// Roman numerals for 1..=3999; other numbers are written in decimal.
fn roman_number(number: u64) -> String {
    if number == 0 || number > 3999 {
        return number.to_string();
    }
    const TABLE: &[(u64, &str)] = &[
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    let mut left = number;
    let mut out = String::new();
    for &(value, symbol) in TABLE {
        while left >= value {
            out.push_str(symbol);
            left -= value;
        }
    }
    out
}

/// UTC civil date and seconds since midnight for a `SystemTime`.
fn civil_time(time: SystemTime) -> (i64, i64, i64, u32) {
    let (days, secs) = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => {
            let secs = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
            (secs.div_euclid(86_400), secs.rem_euclid(86_400))
        }
        Err(error) => {
            let duration = error.duration();
            let mut secs = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
            if duration.subsec_nanos() > 0 {
                secs = secs.saturating_add(1);
            }
            let secs = -secs;
            (secs.div_euclid(86_400), secs.rem_euclid(86_400))
        }
    };
    let (year, month, day) = civil_from_days(days);
    let secs = u32::try_from(secs).unwrap_or(0);
    (year, month, day, secs)
}

/// Formats `time` with `pattern`, or the default pattern when none was given. The pattern
/// understands `yyyy`, `yy`, `MM`, `M`, `dd`, `d`, `HH`, `H`, `mm`, `m`, `ss` and `s`; everything
/// else is copied as written.
fn format_when(time: SystemTime, pattern: Option<&str>, default: &str) -> String {
    let pattern = pattern.filter(|text| !text.is_empty()).unwrap_or(default);
    format_pattern(time, pattern)
}

fn format_pattern(time: SystemTime, pattern: &str) -> String {
    let (year, month, day, secs) = civil_time(time);
    let hour = secs / 3600;
    let minute = (secs % 3600) / 60;
    let second = secs % 60;
    let mut out = String::new();
    let mut rest = pattern;
    while let Some(c) = rest.chars().next() {
        let mut take = c.len_utf8();
        if rest.starts_with("yyyy") {
            out.push_str(&format!("{year:04}"));
            take = 4;
        } else if rest.starts_with("yy") {
            out.push_str(&format!("{:02}", year.rem_euclid(100)));
            take = 2;
        } else if rest.starts_with("MM") {
            out.push_str(&format!("{month:02}"));
            take = 2;
        } else if c == 'M' {
            out.push_str(&month.to_string());
        } else if rest.starts_with("dd") {
            out.push_str(&format!("{day:02}"));
            take = 2;
        } else if c == 'd' {
            out.push_str(&day.to_string());
        } else if rest.starts_with("HH") {
            out.push_str(&format!("{hour:02}"));
            take = 2;
        } else if c == 'H' {
            out.push_str(&hour.to_string());
        } else if rest.starts_with("mm") {
            out.push_str(&format!("{minute:02}"));
            take = 2;
        } else if c == 'm' {
            out.push_str(&minute.to_string());
        } else if rest.starts_with("ss") {
            out.push_str(&format!("{second:02}"));
            take = 2;
        } else if c == 's' {
            out.push_str(&second.to_string());
        } else {
            out.push(c);
        }
        rest = &rest[take..];
    }
    out
}

fn convert_case(text: &str, mode: CaseMode) -> String {
    match mode {
        CaseMode::Keep => text.to_owned(),
        CaseMode::Upper => text.to_uppercase(),
        CaseMode::Lower => text.to_lowercase(),
        CaseMode::Title => {
            let mut out = String::with_capacity(text.len());
            let mut word_start = true;
            for c in text.chars() {
                if c.is_alphanumeric() {
                    if word_start {
                        out.extend(c.to_uppercase());
                    } else {
                        out.extend(c.to_lowercase());
                    }
                    word_start = false;
                } else {
                    out.push(c);
                    word_start = true;
                }
            }
            out
        }
        CaseMode::Sentence => {
            let mut out = String::with_capacity(text.len());
            let mut first = true;
            for c in text.chars() {
                if first && c.is_alphabetic() {
                    out.extend(c.to_uppercase());
                    first = false;
                } else {
                    out.extend(c.to_lowercase());
                }
            }
            out
        }
        CaseMode::Toggle => {
            let mut out = String::with_capacity(text.len());
            for c in text.chars() {
                if c.is_uppercase() {
                    out.extend(c.to_lowercase());
                } else {
                    out.extend(c.to_uppercase());
                }
            }
            out
        }
    }
}

fn find_replace(text: &str, find: &str, replace: &str, case_sensitive: bool) -> String {
    if find.is_empty() {
        return text.to_owned();
    }
    if case_sensitive {
        return text.replace(find, replace);
    }
    replace_ascii_insensitive(text, find, replace)
}

/// Case-insensitive replacement for ASCII letters; other characters match exactly. Byte offsets
/// stay valid because ASCII folding never changes a byte's length or touches non-ASCII bytes.
fn replace_ascii_insensitive(text: &str, find: &str, replace: &str) -> String {
    let haystack = text.as_bytes();
    let needle = find.as_bytes();
    if needle.len() > haystack.len() {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < haystack.len() {
        if at + needle.len() <= haystack.len()
            && haystack[at..at + needle.len()].eq_ignore_ascii_case(needle)
        {
            out.push_str(replace);
            at += needle.len();
        } else if let Some(c) = text[at..].chars().next() {
            out.push(c);
            at += c.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Inserts `insert` at the first (or every) literal keyword in `text`. Keywords are separated by
/// spaces, commas or `|`; at a position the longest keyword wins.
fn insert_keywords(
    text: &str,
    keywords: &str,
    insert: &str,
    after: bool,
    first_only: bool,
    case_sensitive: bool,
) -> String {
    if insert.is_empty() {
        return text.to_owned();
    }
    let mut words: Vec<String> = keywords
        .split(|c: char| c == '|' || c == ',' || c == '，' || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .map(|word| {
            if case_sensitive {
                word.to_owned()
            } else {
                word.to_ascii_lowercase()
            }
        })
        .collect();
    if words.is_empty() {
        return text.to_owned();
    }
    words.sort_by(|a, b| b.len().cmp(&a.len()));
    let hay = if case_sensitive {
        text.to_owned()
    } else {
        text.to_ascii_lowercase()
    };
    let mut out = String::with_capacity(text.len() + insert.len());
    let mut at = 0;
    while at < text.len() {
        let matched = words
            .iter()
            .find(|word| hay[at..].starts_with(word.as_str()))
            .map(String::len);
        if let Some(len) = matched {
            if after {
                out.push_str(&text[at..at + len]);
                out.push_str(insert);
            } else {
                out.push_str(insert);
                out.push_str(&text[at..at + len]);
            }
            at += len;
            if first_only {
                out.push_str(&text[at..]);
                return out;
            }
        } else if let Some(ch) = text[at..].chars().next() {
            out.push(ch);
            at += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Replaces regular expression matches in `text`; `$1` and `${name}` refer to capture groups.
fn regex_replace(
    text: &str,
    pattern: &str,
    replace: &str,
    case_sensitive: bool,
) -> Result<String, String> {
    if pattern.is_empty() {
        return Ok(text.to_owned());
    }
    let regex = regex::RegexBuilder::new(pattern)
        .case_insensitive(!case_sensitive)
        .build()
        .map_err(|error| error.to_string())?;
    Ok(regex.replace_all(text, replace).into_owned())
}

/// The first free name for `name`, as `remote_shell::free_name` does.
fn free_name(name: &str, is_dir: bool, taken: &HashSet<String>) -> String {
    let exists = |candidate: &str| taken.contains(candidate);
    match name.rsplit_once('.') {
        Some((stem, ext)) if !is_dir && !stem.is_empty() => {
            path::unique_file_name(stem, ext, exists)
        }
        _ => path::unique_name(name, exists),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(names: &[&str]) -> Vec<Item> {
        names
            .iter()
            .map(|name| {
                let is_dir = name.ends_with('/');
                Item::new(name.trim_end_matches('/'), is_dir)
            })
            .collect()
    }

    fn taken_of(list: &[Item]) -> Taken {
        let mut taken = Taken::new();
        for item in list {
            taken.insert_row(&item.row);
        }
        taken
    }

    fn template(rules: &mut SrenameRules, text: &str) {
        rules.mode = RuleMode::Template(text.to_owned());
    }

    fn names_of(plan: &SrenamePlan) -> Vec<&str> {
        plan.candidates
            .iter()
            .map(|candidate| candidate.new_name.as_str())
            .collect()
    }

    #[test]
    fn the_default_rules_change_nothing() {
        let list = items(&["a.txt", "b.jpg", "dir/"]);
        let plan = SrenamePlan::build(&list, &SrenameRules::default(), &taken_of(&list));
        assert!(plan.renames().is_empty());
        assert!(!plan.can_apply());
        assert_eq!(plan.changed_count(), 0);
        assert!(
            plan.candidates
                .iter()
                .all(|candidate| candidate.status == CandidateStatus::Unchanged)
        );
    }

    #[test]
    fn template_with_number_and_padding_keeps_the_extension() {
        let list = items(&["a.txt", "b.txt", "dir/"]);
        let mut rules = SrenameRules::default();
        template(&mut rules, "{name} ({num})");
        rules.numbering.padding = 2;
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert_eq!(names_of(&plan), ["a (01).txt", "b (02).txt", "dir (03)"]);
        assert_eq!(plan.changed_count(), 3);
        assert!(plan.can_apply());
        assert_eq!(plan.candidates[0].original, "a.txt");
        assert!(!plan.candidates[0].is_dir);
        assert!(plan.candidates[2].is_dir);
        assert!(plan.candidates[0].changed());
    }

    #[test]
    fn including_the_extension_lets_the_template_move_it() {
        let list = items(&["a.txt"]);
        let mut rules = SrenameRules::default();
        rules.include_extension = true;
        template(&mut rules, "{num}-{name}.{ext}");
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert_eq!(names_of(&plan), ["1-a.txt"]);
    }

    #[test]
    fn tokens_render_names_folders_dates_and_size() {
        let mut item = Item::new(tree::join(Some("sub"), "photo.JPG"), false);
        item.modified = Some(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000));
        item.size = 42;
        let list = vec![item];
        let mut rules = SrenameRules::default();
        rules.include_extension = true;
        template(
            &mut rules,
            "{parent}-{name}-{ext}-{num}-{size}-{modified}-{date}-{time}",
        );
        rules.numbering.padding = 3;
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let plan = SrenamePlan::build_at(&list, &rules, &taken_of(&list), now);
        assert_eq!(
            names_of(&plan),
            ["sub-photo-JPG-001-42-2023-11-14_22-13-20-2023-11-14-22-13-20"]
        );
    }

    #[test]
    fn braces_can_be_escaped_and_unknown_tokens_stay() {
        let list = items(&["a.txt"]);
        let mut rules = SrenameRules::default();
        template(&mut rules, "{{name}}-{nope}");
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert_eq!(names_of(&plan), ["{name}-{nope}.txt"]);
    }

    #[test]
    fn find_and_replace_handles_case_sensitivity() {
        let list = items(&["Photo-1.JPG"]);
        let mut rules = SrenameRules::default();
        rules.mode = RuleMode::FindReplace {
            find: "photo".to_owned(),
            replace: "img".to_owned(),
            case_sensitive: false,
        };
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert_eq!(names_of(&plan), ["img-1.JPG"]);

        rules.mode = RuleMode::FindReplace {
            find: "photo".to_owned(),
            replace: "img".to_owned(),
            case_sensitive: true,
        };
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert_eq!(names_of(&plan), ["Photo-1.JPG"]);
    }

    #[test]
    fn case_modes_change_only_the_rendered_part() {
        let list = items(&["my_file-name.txt"]);
        let cases = [
            (CaseMode::Upper, "MY_FILE-NAME.txt"),
            (CaseMode::Lower, "my_file-name.txt"),
            (CaseMode::Title, "My_File-Name.txt"),
            (CaseMode::Sentence, "My_file-name.txt"),
            (CaseMode::Toggle, "MY_FILE-NAME.txt"),
        ];
        for (case, expected) in cases {
            let mut rules = SrenameRules::default();
            rules.case = case;
            let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
            assert_eq!(names_of(&plan), [expected], "{case:?}");
        }
    }

    #[test]
    fn numbering_can_count_per_extension() {
        let list = items(&["a.txt", "b.jpg", "c.txt"]);
        let mut rules = SrenameRules::default();
        template(&mut rules, "{num}");
        rules.numbering.scope = NumberScope::PerExtension;
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert_eq!(names_of(&plan), ["1.txt", "1.jpg", "2.txt"]);
    }

    #[test]
    fn numbering_can_count_per_folder() {
        let list = vec![
            Item::new("a.txt", false),
            Item::new(tree::join(Some("sub"), "b.txt"), false),
            Item::new(tree::join(Some("sub"), "c.txt"), false),
        ];
        let mut rules = SrenameRules::default();
        template(&mut rules, "{num}");
        rules.numbering.scope = NumberScope::PerFolder;
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert_eq!(names_of(&plan), ["1.txt", "1.txt", "2.txt"]);
    }

    #[test]
    fn numbering_step_and_start_are_used() {
        let list = items(&["a.txt", "b.txt"]);
        let mut rules = SrenameRules::default();
        template(&mut rules, "x{num}");
        rules.numbering.start = 10;
        rules.numbering.step = 5;
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert_eq!(names_of(&plan), ["x10.txt", "x15.txt"]);
    }

    #[test]
    fn a_taken_name_can_be_skipped() {
        let list = items(&["a.txt"]);
        let mut taken = taken_of(&list);
        taken.insert("", "x.txt");
        let mut rules = SrenameRules::default();
        rules.conflict = ConflictPolicy::Skip;
        template(&mut rules, "x");
        let plan = SrenamePlan::build(&list, &rules, &taken);
        assert_eq!(names_of(&plan), ["a.txt"]);
        assert_eq!(plan.candidates[0].status, CandidateStatus::Skipped);
        assert!(!plan.can_apply());
    }

    #[test]
    fn a_taken_name_can_be_numbered_automatically() {
        let list = items(&["a.txt"]);
        let mut taken = taken_of(&list);
        taken.insert("", "x.txt");
        taken.insert("", "x (2).txt");
        let mut rules = SrenameRules::default();
        rules.conflict = ConflictPolicy::AutoNumber;
        template(&mut rules, "x");
        let plan = SrenamePlan::build(&list, &rules, &taken);
        assert_eq!(names_of(&plan), ["x (3).txt"]);
        assert!(plan.candidates[0].renumbered);
        assert!(plan.can_apply());
    }

    #[test]
    fn a_taken_name_can_block_the_plan() {
        let list = items(&["a.txt"]);
        let mut taken = taken_of(&list);
        taken.insert("", "x.txt");
        let mut rules = SrenameRules::default();
        rules.conflict = ConflictPolicy::Block;
        template(&mut rules, "x");
        let plan = SrenamePlan::build(&list, &rules, &taken);
        assert_eq!(plan.candidates[0].status, CandidateStatus::Conflict);
        assert!(!plan.can_apply());
    }

    #[test]
    fn items_targeting_the_same_name_are_numbered() {
        let list = items(&["a.txt", "b.txt"]);
        let mut rules = SrenameRules::default();
        rules.conflict = ConflictPolicy::AutoNumber;
        template(&mut rules, "x");
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert_eq!(names_of(&plan), ["x.txt", "x (2).txt"]);
        assert!(plan.candidates[1].renumbered);
    }

    #[test]
    fn invalid_names_are_reported_and_block_applying() {
        let list = items(&["a.txt", "b.txt"]);
        let mut rules = SrenameRules::default();
        template(&mut rules, "{name}:bad");
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert!(matches!(
            plan.candidates[0].status,
            CandidateStatus::Invalid(NameError::BadChars)
        ));
        assert!(!plan.can_apply());
    }

    #[test]
    fn disabled_items_are_left_out() {
        let mut list = items(&["a.txt", "b.txt"]);
        list[1].enabled = false;
        let mut rules = SrenameRules::default();
        template(&mut rules, "x{num}");
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert_eq!(names_of(&plan), ["x1.txt", "b.txt"]);
        assert_eq!(plan.candidates[1].status, CandidateStatus::Excluded);
        assert_eq!(plan.renames().len(), 1);
    }

    #[test]
    fn hiding_unchanged_leaves_out_unchanged_and_excluded_rows() {
        let mut list = items(&["a.txt", "B.txt", "c.txt"]);
        list[2].enabled = false;
        let mut rules = SrenameRules::default();
        rules.case = CaseMode::Lower;
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        let visible: Vec<&str> = plan.visible(true).map(|c| c.new_name.as_str()).collect();
        assert_eq!(visible, ["b.txt"]);
    }

    #[test]
    fn a_case_only_rename_is_a_rename() {
        let list = items(&["a.txt"]);
        let mut rules = SrenameRules::default();
        rules.case = CaseMode::Upper;
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert_eq!(names_of(&plan), ["A.txt"]);
        assert_eq!(plan.candidates[0].status, CandidateStatus::Rename);
        assert!(plan.can_apply());
    }

    #[test]
    fn date_and_time_tokens_take_a_format() {
        let mut item = Item::new("photo.jpg", false);
        item.modified = Some(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000));
        let list = vec![item];
        let mut rules = SrenameRules::default();
        rules.include_extension = true;
        template(
            &mut rules,
            "{modified:yyyyMMdd-HHmmss}-{date:yy.M.d}-{time:H:m:s}",
        );
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let plan = SrenamePlan::build_at(&list, &rules, &taken_of(&list), now);
        assert_eq!(names_of(&plan), ["20231114-221320-23.11.14-22:13:20"]);
    }

    #[test]
    fn numbering_styles_render_letters_and_romans() {
        let list = items(&["a.txt", "b.txt", "c.txt"]);
        let cases = [
            (NumberStyle::UpperAlpha, 26, ["Z.txt", "AA.txt", "AB.txt"]),
            (NumberStyle::LowerAlpha, 1, ["a.txt", "b.txt", "c.txt"]),
            (NumberStyle::Roman, 4, ["IV.txt", "V.txt", "VI.txt"]),
            (NumberStyle::RomanLower, 9, ["ix.txt", "x.txt", "xi.txt"]),
        ];
        for (style, start, expected) in cases {
            let mut rules = SrenameRules::default();
            template(&mut rules, "{num}");
            rules.numbering.style = style;
            rules.numbering.start = start;
            let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
            assert_eq!(names_of(&plan), expected, "{style:?}");
        }
    }

    #[test]
    fn presets_round_trip_through_json() {
        let preset = Preset {
            name: "photos".to_owned(),
            rules: SrenameRules {
                mode: RuleMode::Template("{name}_{num}".to_owned()),
                include_extension: false,
                case: CaseMode::Lower,
                numbering: Numbering {
                    start: 10,
                    step: 2,
                    padding: 3,
                    scope: NumberScope::PerExtension,
                    style: NumberStyle::RomanLower,
                },
                conflict: ConflictPolicy::Block,
                hide_unchanged: true,
            },
        };
        let json = serde_json::to_string(&preset).expect("preset to json");
        let back: Preset = serde_json::from_str(&json).expect("preset from json");
        assert_eq!(back, preset);
    }

    #[test]
    fn insert_mode_adds_text_after_a_keyword() {
        let list = items(&[
            "城关镇2024年工作报告.docx",
            "李家湾乡2024年工作报告.docx",
            "镇北社区2024年报告.docx",
        ]);
        let mut rules = SrenameRules::default();
        rules.mode = RuleMode::Insert {
            keywords: "镇|乡|街道".to_owned(),
            text: "（汇总）".to_owned(),
            after: true,
            first_only: true,
            case_sensitive: false,
        };
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert_eq!(
            names_of(&plan),
            [
                "城关镇（汇总）2024年工作报告.docx",
                "李家湾乡（汇总）2024年工作报告.docx",
                "镇（汇总）北社区2024年报告.docx",
            ]
        );
    }

    #[test]
    fn insert_mode_handles_before_every_and_longest_keyword() {
        let list = items(&["a-b-b.txt", "xx镇政府.txt"]);
        let mut rules = SrenameRules::default();
        rules.mode = RuleMode::Insert {
            keywords: "镇 镇政 b".to_owned(),
            text: "X".to_owned(),
            after: false,
            first_only: false,
            case_sensitive: false,
        };
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert_eq!(names_of(&plan), ["a-Xb-Xb.txt", "xxX镇政府.txt"]);

        rules.mode = RuleMode::Insert {
            keywords: "b".to_owned(),
            text: "X".to_owned(),
            after: true,
            first_only: true,
            case_sensitive: false,
        };
        let plan = SrenamePlan::build(&items(&["a-b-b.txt"]), &rules, &Taken::new());
        assert_eq!(names_of(&plan), ["a-bX-b.txt"]);
    }

    #[test]
    fn regex_mode_replaces_matches_and_blocks_bad_patterns() {
        let list = items(&["a12b34.txt", "c5.txt"]);
        let mut rules = SrenameRules::default();
        rules.mode = RuleMode::Regex {
            pattern: r"(\d+)".to_owned(),
            replace: "[$1]".to_owned(),
            case_sensitive: false,
        };
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert_eq!(names_of(&plan), ["a[12]b[34].txt", "c[5].txt"]);
        assert!(plan.can_apply());

        rules.mode = RuleMode::Regex {
            pattern: "(".to_owned(),
            replace: "x".to_owned(),
            case_sensitive: false,
        };
        let plan = SrenamePlan::build(&list, &rules, &taken_of(&list));
        assert!(!plan.can_apply());
        assert!(matches!(
            plan.candidates[0].status,
            CandidateStatus::InvalidRule(_)
        ));
    }
}
