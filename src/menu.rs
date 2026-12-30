//! Dialoguer supplies the prompts and row formatting. Its blocking interact()
//! loop cannot poll our cancellation flag or update the selection totals, so
//! use the same keyboard as the generation monitor to drive both menus.
use crate::export::check_cancelled;
use crate::keyboard::Keyboard;
use crate::tools::REC_BYTES;
use dialoguer::console::{measure_text_width, pad_str, style, truncate_str, Alignment, Key, Term};
use dialoguer::theme::{ColorfulTheme, Theme};
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;

#[derive(Clone, Copy, PartialEq)]
enum MergedFile {
    Data,
    Json,
}

pub(crate) struct FileChoice {
    name: String,
    bytes: u64,
    hashes: Vec<String>,
    merged: Option<MergedFile>,
}

impl FileChoice {
    pub fn new(name: &str, bytes: u64) -> Self {
        // File names must never be interpreted as terminal control sequences.
        let name = name.escape_debug().to_string();
        Self {
            name,
            bytes,
            hashes: Vec::new(),
            merged: None,
        }
    }

    pub(crate) fn merged(name: &str, bytes: u64) -> Self {
        Self {
            merged: Some(MergedFile::Data),
            ..Self::new(name, bytes)
        }
    }

    pub(crate) fn merged_json(name: &str, bytes: u64) -> Self {
        Self {
            merged: Some(MergedFile::Json),
            ..Self::new(name, bytes)
        }
    }

    // Normalized digests of this dataset and its known sources.
    pub(crate) fn with_hashes(mut self, hashes: Vec<String>) -> Self {
        self.hashes = hashes;
        self
    }

    fn overlaps(&self, used: &HashSet<&str>) -> bool {
        self.hashes.iter().any(|hash| used.contains(hash.as_str()))
    }

    fn label(&self, width: usize, action: FileAction) -> String {
        let bytes = size(self.bytes.into());
        let stats = match width {
            56.. if !matches!(action, FileAction::Cleanup) => {
                format!("  {:>10} pos  {bytes:>9}", self.bytes / REC_BYTES as u64)
            }
            36.. => format!("  {bytes:>9}"),
            _ => String::new(),
        };
        // Keep the warning visible even when the filename is abbreviated.
        let marker = match self.merged {
            Some(MergedFile::Data) => "MERGED DATA  ",
            Some(MergedFile::Json) => "MERGED JSON  ",
            None => "",
        };
        if width <= marker.len() {
            return marker[..width].to_owned();
        }
        let available = width.saturating_sub(stats.len() + marker.len());
        // Keep both the directory / run name and the timestamp in view.
        let name = if measure_text_width(&self.name) <= available {
            self.name.clone()
        } else if available < 3 {
            truncate_str(&self.name, available, "…").into_owned()
        } else {
            let prefix = truncate_str(&self.name, available / 3, "");
            let mut remaining = available - measure_text_width(&prefix) - 1;
            let mut start = self.name.len();
            for (i, ch) in self.name.char_indices().rev() {
                let w = measure_text_width(ch.encode_utf8(&mut [0; 4]));
                if w > remaining {
                    break;
                }
                remaining -= w;
                start = i;
            }
            format!("{prefix}…{}", &self.name[start..])
        };
        format!(
            "{marker}{}{stats}",
            pad_str(&name, available, Alignment::Left, None)
        )
    }
}

fn size(bytes: u128) -> String {
    for (shift, unit) in [(40, "TiB"), (30, "GiB"), (20, "MiB"), (10, "KiB")] {
        if bytes >= 1 << shift {
            return format!("{:.1} {unit}", bytes as f64 / (1u64 << shift) as f64);
        }
    }
    format!("{bytes} B")
}

pub(crate) trait Questions {
    fn ask(&mut self, menu: &mut Menu<'_>, cancelled: &AtomicBool) -> Result<bool, String>;
}

const CONFIRM_HINT: &str = " [y/N]";

pub(crate) enum Confirmation {
    WriteJson,
    Compress,
    Cleanup,
    CleanupFiles,
}

pub(crate) fn confirm(
    choice: Confirmation,
    input: &mut impl Questions,
    cancelled: &AtomicBool,
) -> Result<bool, String> {
    let question = match choice {
        Confirmation::WriteJson => "Write merged JSON?",
        Confirmation::Compress => "Compress now?",
        Confirmation::Cleanup => "Delete original data and JSON pairs?",
        Confirmation::CleanupFiles => "Delete selected files?",
    };
    let mut menu = Menu::new(
        format!("{question}{CONFIRM_HINT}"),
        Options::Single(&["Yes", "No"]),
    );
    menu.require_fresh_answer =
        matches!(choice, Confirmation::Cleanup | Confirmation::CleanupFiles);
    Ok(input.ask(&mut menu, cancelled)? && menu.cursor == 0)
}

pub(crate) enum Compression {
    Both,
    Data,
    Skip,
}

pub(crate) fn compression(
    input: &mut impl Questions,
    cancelled: &AtomicBool,
) -> Result<Compression, String> {
    let mut menu = Menu::new(
        "Compress now?".into(),
        Options::Single(&[
            "1  Data and JSON in one ZIP",
            "2  Data only in a ZIP",
            "Skip compression",
        ]),
    );
    Ok(if input.ask(&mut menu, cancelled)? {
        match menu.cursor {
            0 => Compression::Both,
            1 => Compression::Data,
            _ => Compression::Skip,
        }
    } else {
        Compression::Skip
    })
}

#[derive(Clone, Copy)]
pub(crate) enum FileAction {
    Merge,
    AddToRun(u64),
    Cleanup,
}

fn selected_hashes<'a>(files: &'a [FileChoice], checked: &[bool]) -> HashSet<&'a str> {
    files
        .iter()
        .zip(checked)
        .filter(|(_, on)| **on)
        .flat_map(|(file, _)| file.hashes.iter().map(String::as_str))
        .collect()
}

// Preserve manual choices. Prefer larger datasets among the remaining
// candidates, using display order to break ties. Keep output order intact.
fn fill_choices(files: &[FileChoice], action: FileAction, checked: &mut [bool]) -> bool {
    if !matches!(action, FileAction::AddToRun(_)) {
        let added = checked.contains(&false);
        checked.fill(true);
        return added;
    }
    let mut used = selected_hashes(files, checked);
    let mut order: Vec<_> = (0..files.len()).filter(|&i| !checked[i]).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(files[i].bytes));
    let mut added = false;
    for i in order {
        if !files[i].overlaps(&used) {
            used.extend(files[i].hashes.iter().map(String::as_str));
            checked[i] = true;
            added = true;
        }
    }
    added
}

pub(crate) fn select_files(
    input: &mut impl Questions,
    files: &[FileChoice],
    action: FileAction,
    cancelled: &AtomicBool,
) -> Result<Vec<usize>, String> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let title = match action {
        FileAction::AddToRun(_) => "Merge this run with earlier datasets?",
        FileAction::Merge => "Select datasets to merge",
        FileAction::Cleanup if files.iter().all(|f| f.merged.is_some()) => "Select files to delete",
        FileAction::Cleanup => "Select original datasets to delete",
    };
    let mut menu = Menu::new(
        title.into(),
        Options::Files {
            files,
            action,
            checked: vec![false; files.len()],
        },
    );
    menu.require_fresh_answer = matches!(action, FileAction::Cleanup);
    if !input.ask(&mut menu, cancelled)? {
        return Ok(Vec::new());
    }
    let Options::Files { checked, .. } = menu.options else {
        unreachable!()
    };
    Ok(checked
        .into_iter()
        .enumerate()
        .filter_map(|(i, on)| on.then_some(i))
        .collect())
}

enum Options<'a> {
    Single(&'a [&'a str]),
    Files {
        files: &'a [FileChoice],
        action: FileAction,
        checked: Vec<bool>,
    },
}

pub(crate) struct Menu<'a> {
    title: String,
    options: Options<'a>,
    cursor: usize,
    typed: String,
    require_fresh_answer: bool,
}

impl<'a> Menu<'a> {
    fn new(title: String, options: Options<'a>) -> Self {
        let cursor = match &options {
            Options::Single(items) => items.len() - 1, // No or Skip
            Options::Files { .. } => 0,
        };
        Self {
            title,
            options,
            cursor,
            typed: String::new(),
            require_fresh_answer: false,
        }
    }

    fn len(&self) -> usize {
        match &self.options {
            Options::Single(items) => items.len(),
            Options::Files { files, .. } => files.len(),
        }
    }

    fn is_cleanup_picker(&self) -> bool {
        matches!(
            self.options,
            Options::Files {
                action: FileAction::Cleanup,
                ..
            }
        )
    }

    // Only Enter commits a choice. Escape always declines, even if the
    // cursor was on Yes. Keep the original typed shortcuts for quick replies.
    fn key(&mut self, key: Key) -> Option<bool> {
        let len = self.len();
        match key {
            Key::Escape => return Some(false),
            Key::Enter => {
                // Retry invalid typed answers so a queued response cannot
                // silently move to the next prompt. Cleanup always fails closed.
                if !self.require_fresh_answer
                    && !matches!(self.options, Options::Single([_, _, _]))
                    && !matches!(self.typed.as_str(), "" | "yes" | "y" | "n" | "no")
                {
                    self.typed.clear();
                    return None;
                }
                return Some(true);
            }
            Key::ArrowDown | Key::ArrowRight => self.cursor = (self.cursor + 1) % len,
            Key::ArrowUp | Key::ArrowLeft => self.cursor = (self.cursor + len - 1) % len,
            Key::Home => self.cursor = 0,
            Key::End => self.cursor = len - 1,
            Key::Char(ch @ (' ' | 'a' | 'A'))
                if self.typed.is_empty() && matches!(self.options, Options::Files { .. }) =>
            {
                if let Options::Files {
                    files,
                    action,
                    checked,
                } = &mut self.options
                {
                    if ch == ' ' {
                        if checked[self.cursor]
                            || !matches!(action, FileAction::AddToRun(_))
                            || !files[self.cursor].overlaps(&selected_hashes(files, checked))
                        {
                            checked[self.cursor] = !checked[self.cursor];
                        }
                    } else if matches!(action, FileAction::Cleanup) {
                        // Only an explicit Space may select a new merged file.
                        let select = files
                            .iter()
                            .zip(checked.iter())
                            .any(|(file, on)| file.merged.is_none() && !on);
                        for (file, on) in files.iter().zip(checked) {
                            if file.merged.is_none() {
                                *on = select;
                            }
                        }
                    } else if !fill_choices(files, *action, checked) {
                        checked.fill(false);
                    }
                }
            }
            // Space never advances a confirmation, including deletion.
            Key::Char(' ') if self.typed.is_empty() => return None,
            Key::Tab | Key::BackTab | Key::Unknown
                if matches!(self.options, Options::Single(_)) =>
            {
                self.cursor = len - 1;
            }
            Key::Backspace | Key::Del => match &mut self.options {
                Options::Single(_) => self.cursor = len - 1,
                Options::Files { checked, .. } => checked.fill(false),
            },
            // Cleanup has no typed Yes shortcut for selecting everything.
            // Space and A above are the only keys that can check a pair.
            Key::Char(_) if self.is_cleanup_picker() => return None,
            Key::Char(ch) => {
                if self.typed.len() < 4 {
                    self.typed.push(ch.to_ascii_lowercase());
                }
                let text = self.typed.as_str();
                match &mut self.options {
                    Options::Single(items) => {
                        self.cursor = match (items.len(), text) {
                            (2, "y" | "yes") | (3, "1") => 0,
                            (3, "2") => 1,
                            _ => len - 1,
                        };
                    }
                    Options::Files {
                        files,
                        action,
                        checked,
                    } => {
                        if matches!(text, "y" | "yes") {
                            fill_choices(files, *action, checked);
                        } else if text != "ye" || !matches!(action, FileAction::AddToRun(_)) {
                            checked.fill(false);
                        }
                    }
                }
                return None;
            }
            _ => return None,
        }
        self.typed.clear();
        None
    }

    fn summary(&self) -> String {
        match &self.options {
            Options::Single(items) => items[self.cursor].to_string(),
            Options::Files {
                files,
                action,
                checked,
            } => {
                let count = checked.iter().filter(|&&on| on).count();
                let selected: u128 = files
                    .iter()
                    .zip(checked)
                    .filter(|(_, on)| **on)
                    .map(|(file, _)| u128::from(file.bytes))
                    .sum();
                let (bytes, extra) = match action {
                    FileAction::Cleanup => {
                        return format!("{count} selected · {} to reclaim", size(selected));
                    }
                    FileAction::Merge => (selected, ""),
                    FileAction::AddToRun(current) => {
                        (selected + u128::from(*current), " + current")
                    }
                };
                let positions = bytes / REC_BYTES as u128;
                let unit = if positions == 1 {
                    "position"
                } else {
                    "positions"
                };
                format!(
                    "{count} selected{extra} · {positions} {unit} · {}",
                    size(bytes)
                )
            }
        }
    }

    fn render(&self, theme: &ColorfulTheme, height: usize, width: usize) -> Vec<String> {
        let mut title = String::new();
        let multi = matches!(self.options, Options::Files { .. });
        let cleanup = match &self.options {
            Options::Files {
                action: FileAction::Cleanup,
                files,
                ..
            } => *files,
            _ => &[],
        };
        let merged = cleanup.iter().any(|file| file.merged.is_some());
        let originals = cleanup.iter().any(|file| file.merged.is_none());
        let (used, overlap) = match &self.options {
            Options::Files {
                files,
                action: FileAction::AddToRun(_),
                checked,
            } => {
                let used = selected_hashes(files, checked);
                let overlap = files
                    .iter()
                    .zip(checked)
                    .any(|(file, on)| !on && file.overlaps(&used));
                (used, overlap)
            }
            _ => (HashSet::new(), false),
        };
        let capacity = height
            .saturating_sub(
                3 + usize::from(multi) + usize::from(originals || overlap) + usize::from(merged),
            )
            .clamp(1, 12);
        let first = self.cursor / capacity * capacity;
        let end = (first + capacity).min(self.len());
        let hint = if multi {
            theme
                .format_multi_select_prompt(&mut title, &self.title)
                .unwrap();
            if merged && !originals {
                "↑↓ Move   Space Toggle   Enter OK   Esc Skip"
            } else if merged && width >= 58 {
                "↑↓ Move   Space Toggle   A Originals   Enter OK   Esc Skip"
            } else if merged {
                "↑↓ Space  A Originals  Enter OK  Esc Skip"
            } else if width >= 63 {
                "↑↓ Move   Space Toggle   A All/none   Enter Continue   Esc Skip"
            } else if width >= 48 {
                "↑↓  Space Toggle  A All/none  Enter OK  Esc Skip"
            } else {
                "↑↓ Space  A All  Enter OK  Esc Skip"
            }
        } else {
            theme.format_select_prompt(&mut title, &self.title).unwrap();
            "↑↓ Move   Enter Confirm   Esc Skip"
        };
        let mut rows = Vec::new();
        if originals {
            // This notice is flushed before accepting input for the picker.
            let has_zip = cleanup
                .iter()
                .any(|f| f.merged.is_none() && f.name.ends_with(".zip"));
            let note = if has_zip {
                "Original data includes JSON · Old ZIPs include checksums"
            } else {
                "Original datasets include .data and .meta.json"
            };
            rows.push(style(note).dim().to_string());
        }
        if merged {
            let note = if cleanup
                .iter()
                .any(|file| file.merged == Some(MergedFile::Json))
            {
                "New ZIP and checksum stay · Space toggles each merged file"
            } else {
                "New ZIP, checksum and any merged JSON stay"
            };
            rows.push(style(note).yellow().to_string());
        }
        rows.push(title);
        if multi {
            let page = if self.len() > capacity {
                format!("{}–{end}/{}   ", first + 1, self.len())
            } else {
                String::new()
            };
            rows.push(format!("{page}{}", style(self.summary()).cyan()));
        }
        for i in first..end {
            let active = self.cursor == i;
            let mut row = String::new();
            match &self.options {
                Options::Single(items) => theme
                    .format_select_prompt_item(&mut row, items[i], active)
                    .unwrap(),
                Options::Files {
                    files,
                    checked,
                    action,
                } => {
                    row.push_str(if active { "❯ " } else { "  " });
                    let label = files[i].label(width.saturating_sub(6), *action);
                    if !checked[i] && files[i].overlaps(&used) {
                        row.push_str(&style(format!("[–] {label}")).dim().to_string());
                    } else {
                        theme
                            .format_multi_select_prompt_item(&mut row, &label, checked[i], active)
                            .unwrap();
                    }
                }
            }
            rows.push(row);
        }
        if overlap {
            rows.push(
                style("[–] overlap · Uncheck conflicting selections first")
                    .yellow()
                    .to_string(),
            );
        }
        rows.push(style(hint).dim().to_string());
        rows
    }
}

impl Questions for Keyboard {
    fn ask(&mut self, menu: &mut Menu<'_>, cancelled: &AtomicBool) -> Result<bool, String> {
        check_cancelled(cancelled)?;
        let _mode = self.enter_menu()?;
        if menu.require_fresh_answer {
            self.pause_answers()?;
            check_cancelled(cancelled)?;
        }
        let term = Term::buffered_stdout();
        let theme = ColorfulTheme {
            checked_item_prefix: style("[✓]".to_owned()).green(),
            unchecked_item_prefix: style("[ ]".to_owned()).dim(),
            ..Default::default()
        };
        let mut last = 0;
        loop {
            let (h, w) = term.size();
            let width = (w as usize).saturating_sub(1).max(1);
            let rows = menu.render(&theme, h as usize, width);
            if last != 0 {
                term.clear_last_lines(last).map_err(|e| e.to_string())?;
            }
            for (index, line) in rows.iter().enumerate() {
                let line = truncate_str(line, width, "…");
                let mut remaining = line.as_ref();
                if last == 0 && index == 0 && menu.require_fresh_answer {
                    // Publish the question before enabling input, then show
                    // the shortcut hint only once immediate replies are safe.
                    let end = line.find(CONFIRM_HINT).unwrap_or(line.len());
                    term.write_str(&line[..end])
                        .and_then(|_| term.flush())
                        .map_err(|e| e.to_string())?;
                    self.resume_answers()?;
                    remaining = &line[end..];
                }
                term.write_line(remaining).map_err(|e| e.to_string())?;
            }
            term.flush().map_err(|e| e.to_string())?;
            last = rows.len();
            let key = self.next_key(cancelled)?;
            check_cancelled(cancelled)?;
            if let Some(accepted) = menu.key(key) {
                let answer = if accepted {
                    menu.summary()
                } else {
                    "Skipped".to_owned()
                };
                term.clear_last_lines(last).map_err(|e| e.to_string())?;
                let mut line = String::new();
                theme
                    .format_select_prompt_selection(&mut line, &menu.title, &answer)
                    .unwrap();
                term.write_line(&line)
                    .and_then(|_| term.flush())
                    .map_err(|e| e.to_string())?;
                return Ok(accepted);
            }
        }
    }
}

#[cfg(test)]
pub(crate) struct Script<I>(pub I);

#[cfg(test)]
impl<I: Iterator<Item = String>> Questions for Script<I> {
    fn ask(&mut self, menu: &mut Menu<'_>, cancelled: &AtomicBool) -> Result<bool, String> {
        check_cancelled(cancelled)?;
        for line in self.0.by_ref() {
            check_cancelled(cancelled)?;
            for ch in line.chars() {
                menu.key(Key::Char(ch));
            }
            if let Some(answer) = menu.key(Key::Enter) {
                return Ok(answer);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguish_directories_and_timestamps_in_a_narrow_terminal() {
        let a = FileChoice::new("run-1/nekochess_selfplay_20261231_123452.data", 32);
        let b = FileChoice::new("run-2/nekochess_selfplay_20261231_123452.data", 32);
        let c = FileChoice::new("run-1/nekochess_selfplay_20261231_123453.data", 32);
        for width in [30, 45, 72] {
            assert_ne!(
                a.label(width, FileAction::Merge),
                b.label(width, FileAction::Merge)
            );
            assert_ne!(
                a.label(width, FileAction::Merge),
                c.label(width, FileAction::Merge)
            );
        }
    }

    #[test]
    fn filename_display_is_bounded_and_escapes_control_characters() {
        let f = FileChoice::new("棋譜/\x1b[2J\nデータ_20261231_123452.data", 4096);
        for width in 1..96 {
            let label = f.label(width, FileAction::Merge);
            assert!(measure_text_width(&label) <= width);
            assert!(!label.chars().any(char::is_control));
        }
    }

    #[test]
    fn cleanup_totals_use_the_whole_pair_and_never_count_json_as_positions() {
        let files = [
            FileChoice::new("one.data", 120),
            FileChoice::new("two.data", 540),
        ];
        let mut menu = Menu::new(
            String::new(),
            Options::Files {
                files: &files,
                action: FileAction::Cleanup,
                checked: vec![false; 2],
            },
        );
        assert_eq!(menu.summary(), "0 selected · 0 B to reclaim");
        menu.key(Key::Char('y'));
        assert_eq!(menu.summary(), "0 selected · 0 B to reclaim");
        menu.key(Key::ArrowDown);
        menu.key(Key::Char(' '));
        assert_eq!(menu.summary(), "1 selected · 540 B to reclaim");
        menu.key(Key::Char('A'));
        assert_eq!(menu.summary(), "2 selected · 660 B to reclaim");
        assert!(!files[0].label(80, FileAction::Cleanup).contains(" pos"));
    }

    #[test]
    fn cleanup_bulk_toggle_preserves_explicit_merged_choice() {
        let files = [
            FileChoice::new("one.data", 120),
            FileChoice::new("ZIP  one.zip", 70),
            FileChoice::merged("exports/result.data", 64),
        ];
        let mut menu = Menu::new(
            String::new(),
            Options::Files {
                files: &files,
                action: FileAction::Cleanup,
                checked: vec![false; files.len()],
            },
        );
        menu.key(Key::Char('A'));
        assert_eq!(checks(&menu), [true, true, false]);
        menu.key(Key::End);
        menu.key(Key::Char(' '));
        assert_eq!(menu.summary(), "3 selected · 254 B to reclaim");
        menu.key(Key::Char('a'));
        assert_eq!(checks(&menu), [false, false, true]);
        assert_eq!(menu.summary(), "1 selected · 64 B to reclaim");
        menu.key(Key::Char('A'));
        assert_eq!(checks(&menu), [true, true, true]);
        menu.key(Key::Char(' '));
        assert_eq!(checks(&menu), [true, true, false]);
        let rendered = menu.render(&ColorfulTheme::default(), 20, 80).join("\n");
        assert!(rendered.contains("A Originals"));
        assert!(rendered.contains("New ZIP, checksum and any merged JSON stay"));
    }

    #[test]
    fn merged_json_and_data_are_independent_of_each_other_and_bulk_cleanup() {
        let files = [
            FileChoice::new("one.data", 120),
            FileChoice::merged_json("exports/棋譜_20261231_123452_merged.meta.json", 13),
            FileChoice::merged("exports/result.data", 64),
        ];
        let mut menu = Menu::new(
            String::new(),
            Options::Files {
                files: &files,
                action: FileAction::Cleanup,
                checked: vec![false; files.len()],
            },
        );
        menu.key(Key::Char('A'));
        assert_eq!(checks(&menu), [true, false, false]);
        menu.key(Key::ArrowDown);
        menu.key(Key::Char(' '));
        menu.key(Key::Char('a'));
        assert_eq!(checks(&menu), [false, true, false]);
        assert_eq!(menu.summary(), "1 selected · 13 B to reclaim");
        menu.key(Key::ArrowDown);
        menu.key(Key::Char(' '));
        assert_eq!(menu.summary(), "2 selected · 77 B to reclaim");
        menu.key(Key::Char('A'));
        assert_eq!(checks(&menu), [true, true, true]);
        menu.key(Key::ArrowUp);
        menu.key(Key::Char(' '));
        assert_eq!(checks(&menu), [true, false, true]);

        let rendered = menu.render(&ColorfulTheme::default(), 20, 80).join("\n");
        assert!(rendered.contains("New ZIP and checksum stay"));
        assert!(rendered.contains("MERGED JSON") && rendered.contains("MERGED DATA"));
        assert!(!rendered.contains("merged JSON stay"));
        for width in 1..96 {
            let label = files[1].label(width, FileAction::Cleanup);
            assert!(measure_text_width(&label) <= width);
            if width >= "MERGED JSON".len() {
                assert!(label.starts_with("MERGED JSON"));
            }
        }
    }

    #[test]
    fn merged_data_alone_requires_space_and_keeps_label_on_narrow_screens() {
        let files = [FileChoice::merged(
            "exports/棋譜_20261231_123452_merged.data",
            32,
        )];
        for width in 1..96 {
            let label = files[0].label(width, FileAction::Cleanup);
            assert!(measure_text_width(&label) <= width);
            if width >= "MERGED DATA".len() {
                assert!(label.starts_with("MERGED DATA"));
            }
        }
        for (keys, expected) in [("A", vec![]), ("y", vec![]), (" a", vec![0])] {
            let mut script = Script([keys.to_owned()].into_iter());
            assert_eq!(
                select_files(
                    &mut script,
                    &files,
                    FileAction::Cleanup,
                    &AtomicBool::new(false)
                )
                .unwrap(),
                expected
            );
        }
    }

    fn alternatives() -> [FileChoice; 4] {
        [
            FileChoice::new("a.data", 32).with_hashes(vec!["a".into()]),
            FileChoice::new("ab.data", 64).with_hashes(vec!["ab".into(), "a".into(), "b".into()]),
            FileChoice::new("bc.data", 64).with_hashes(vec!["bc".into(), "b".into(), "c".into()]),
            FileChoice::new("d.data", 32).with_hashes(vec!["d".into()]),
        ]
    }

    fn picker(files: &[FileChoice]) -> Menu<'_> {
        Menu::new(
            String::new(),
            Options::Files {
                files,
                action: FileAction::AddToRun(32),
                checked: vec![false; files.len()],
            },
        )
    }

    fn checks(menu: &Menu<'_>) -> Vec<bool> {
        let Options::Files { checked, .. } = &menu.options else {
            unreachable!()
        };
        checked.clone()
    }

    #[test]
    fn space_keeps_the_first_pick_when_sources_overlap() {
        let files = alternatives();
        let mut menu = picker(&files);
        menu.key(Key::Char(' '));
        menu.key(Key::ArrowDown);
        menu.key(Key::Char(' '));
        assert_eq!(checks(&menu), [true, false, false, false]);
        assert_eq!(menu.summary(), "1 selected + current · 2 positions · 64 B");
        let rendered = menu.render(&ColorfulTheme::default(), 20, 80).join("\n");
        assert!(rendered.contains("[–]") && rendered.contains("overlap"));
        menu.key(Key::ArrowUp);
        menu.key(Key::Char(' '));
        menu.key(Key::ArrowDown);
        menu.key(Key::Char(' '));
        menu.key(Key::ArrowUp);
        menu.key(Key::Char(' '));
        menu.key(Key::ArrowDown);
        menu.key(Key::ArrowDown);
        menu.key(Key::Char(' '));
        assert_eq!(checks(&menu), [false, true, false, false]);
    }

    #[test]
    fn fill_prefers_large_inputs_then_display_order_and_keeps_manual_picks() {
        let files = alternatives();
        let mut menu = picker(&files);
        menu.key(Key::Char('A'));
        assert_eq!(checks(&menu), [false, true, false, true]);
        menu.key(Key::Char('a'));
        assert_eq!(checks(&menu), [false; 4]);
        menu.key(Key::Char(' '));
        menu.key(Key::Char('a'));
        assert_eq!(checks(&menu), [true, false, true, true]);
        menu.key(Key::Char('a'));
        assert_eq!(checks(&menu), [false; 4]);
    }

    #[test]
    fn typed_yes_uses_disjoint_inputs_only_for_quit_merges() {
        let files = alternatives();
        for answer in ["y", "YES"] {
            for (action, expected) in [
                (FileAction::AddToRun(32), vec![1, 3]),
                (FileAction::Merge, vec![0, 1, 2, 3]),
                (FileAction::Cleanup, vec![]),
            ] {
                let mut script = Script([answer.to_string()].into_iter());
                assert_eq!(
                    select_files(&mut script, &files, action, &AtomicBool::new(false)).unwrap(),
                    expected
                );
            }
        }
    }

    #[test]
    fn totals_include_current_run_once() {
        let files = [FileChoice::new("one", 64), FileChoice::new("two", 128)];
        let mut menu = Menu::new(
            String::new(),
            Options::Files {
                files: &files,
                action: FileAction::AddToRun(32),
                checked: vec![false, false],
            },
        );
        menu.key(Key::Char(' '));
        assert_eq!(menu.summary(), "1 selected + current · 3 positions · 96 B");
        menu.key(Key::Char('A'));
        assert_eq!(menu.summary(), "2 selected + current · 7 positions · 224 B");
        menu.key(Key::Char('a'));
        assert_eq!(menu.summary(), "0 selected + current · 1 position · 32 B");
    }
}
