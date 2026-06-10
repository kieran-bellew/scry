//! Per-line review notes, persisted under `.git/scry/notes/`.
//!
//! [`NoteStore`] records a note against a file line and exports the full set as
//! `path:line: text` (via `ctrl-n` to the clipboard or `scry --export-notes` to
//! stdout) for pasting into a PR, chat, or agent prompt.

use std::{fs, path::Path, path::PathBuf};

use anyhow::{Context, Result};

use crate::{
    model::{LineNumber, ResolvedComparison},
    review::{comparison_scope_key, get_git_dir},
};

const NOTES_DIRECTORY: &str = "scry/notes";

/// A reviewer note anchored to a head-file line. Notes are the *output* of a
/// read-only review session: written while reading, exported as plain text
/// to paste into a PR, chat, or an agent prompt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Note {
    pub(crate) file_path: String,
    pub(crate) line: LineNumber,
    pub(crate) text: String,
}

fn parse_notes(raw: &str) -> Vec<Note> {
    raw.lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let file_path = parts.next()?.trim();
            let line_number = parts.next()?.trim().parse::<usize>().ok()?;
            let text = parts.next()?.trim();
            if file_path.is_empty() || text.is_empty() {
                return None;
            }
            Some(Note {
                file_path: file_path.to_string(),
                line: LineNumber::from_one_based(line_number),
                text: text.to_string(),
            })
        })
        .collect()
}

pub(crate) struct NoteStore {
    path: PathBuf,
    notes: Vec<Note>,
}

impl NoteStore {
    pub(crate) fn load(repo_root: &Path, comparison: &ResolvedComparison) -> Result<Self> {
        let git_dir = get_git_dir(repo_root)?;
        let scope_key = comparison_scope_key(comparison);
        let path = git_dir
            .join(NOTES_DIRECTORY)
            .join(format!("{scope_key}.txt"));

        let notes = match fs::read_to_string(&path) {
            Ok(raw) => parse_notes(&raw),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to read notes {}", path.display()));
            }
        };

        Ok(Self { path, notes })
    }

    pub(crate) fn add(&mut self, file_path: &str, line: LineNumber, text: &str) {
        // Tabs are the field separator on disk; flatten them in note text.
        let text = text.replace(['\t', '\n'], " ").trim().to_string();
        if text.is_empty() {
            return;
        }
        self.notes.push(Note {
            file_path: file_path.to_string(),
            line,
            text,
        });
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.notes.is_empty()
    }

    pub(crate) fn count(&self) -> usize {
        self.notes.len()
    }

    /// 1-based head-file lines that carry a note, for gutter markers.
    pub(crate) fn noted_lines_for_file(
        &self,
        file_path: &str,
    ) -> std::collections::HashSet<LineNumber> {
        self.notes
            .iter()
            .filter(|note| note.file_path == file_path)
            .map(|note| note.line)
            .collect()
    }

    /// Plain-text export, one `path:line: text` per line, file order then
    /// line order.
    pub(crate) fn export_text(&self) -> String {
        let mut sorted: Vec<&Note> = self.notes.iter().collect();
        sorted.sort_by(|a, b| {
            a.file_path
                .cmp(&b.file_path)
                .then_with(|| a.line.cmp(&b.line))
        });
        let mut output = String::new();
        for note in sorted {
            output.push_str(&format!(
                "{}:{}: {}\n",
                note.file_path, note.line, note.text
            ));
        }
        output
    }

    pub(crate) fn persist(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory {}", parent.display()))?;
        }
        let mut output = String::new();
        for note in &self.notes {
            output.push_str(&format!(
                "{}\t{}\t{}\n",
                note.file_path, note.line, note.text
            ));
        }
        fs::write(&self.path, output)
            .with_context(|| format!("failed to write notes {}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::{Note, NoteStore, parse_notes};
    use crate::model::LineNumber;
    use std::path::PathBuf;

    fn line(value: usize) -> LineNumber {
        LineNumber::from_one_based(value)
    }

    fn store_with(notes: Vec<Note>) -> NoteStore {
        NoteStore {
            path: PathBuf::from("/tmp/scry-notes-test.txt"),
            notes,
        }
    }

    #[test]
    fn parse_skips_malformed_lines() {
        let notes = parse_notes("a.rs\t3\tlooks wrong\nbroken line\nb.rs\tNaN\tx\n");
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].file_path, "a.rs");
        assert_eq!(notes[0].line, line(3));
        assert_eq!(notes[0].text, "looks wrong");
    }

    #[test]
    fn add_flattens_separator_characters() {
        let mut store = store_with(Vec::new());
        store.add("a.rs", line(1), "tab\there\nnewline");
        assert_eq!(store.notes[0].text, "tab here newline");
    }

    #[test]
    fn export_sorts_by_path_then_line() {
        let store = store_with(vec![
            Note {
                file_path: "b.rs".into(),
                line: line(2),
                text: "second".into(),
            },
            Note {
                file_path: "a.rs".into(),
                line: line(9),
                text: "first".into(),
            },
            Note {
                file_path: "b.rs".into(),
                line: line(1),
                text: "third".into(),
            },
        ]);

        assert_eq!(
            store.export_text(),
            "a.rs:9: first\nb.rs:1: third\nb.rs:2: second\n"
        );
    }

    #[test]
    fn noted_lines_filters_by_file() {
        let store = store_with(vec![
            Note {
                file_path: "a.rs".into(),
                line: line(3),
                text: "x".into(),
            },
            Note {
                file_path: "b.rs".into(),
                line: line(7),
                text: "y".into(),
            },
        ]);

        let lines = store.noted_lines_for_file("a.rs");
        assert!(lines.contains(&line(3)));
        assert!(!lines.contains(&line(7)));
    }
}
