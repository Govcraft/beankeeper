//! The text around the rows that could change what they mean.

use std::collections::BTreeSet;

use super::{
    explain::{self, Furniture},
    layout,
    text::{Line, Word, join},
};

/// Text without a known meaning, kept until a row follows it. Above the first
/// table or balance it names the bank and its customer; below that, it could
/// be the title of rows that are not posted or belong to another account.
pub(super) struct Surroundings {
    furniture: Furniture,
    /// Phrases above the first table or balance, which later pages repeat.
    preamble: BTreeSet<String>,
    /// Unknown words that name an account or its owner.
    names: BTreeSet<String>,
    /// Unknown lines below the last title, before the first table or balance.
    near: Vec<(usize, String)>,
    has_title: bool,
    is_inside: bool,
    unknown: Vec<(usize, String)>,
    in_summary: bool,
}

impl Surroundings {
    pub(super) const fn new(furniture: Furniture) -> Self {
        Self {
            furniture,
            preamble: BTreeSet::new(),
            names: BTreeSet::new(),
            near: Vec::new(),
            has_title: false,
            is_inside: false,
            unknown: Vec::new(),
            in_summary: false,
        }
    }

    /// Take in a line that is not a row, an amount, or an account heading.
    pub(super) fn note(&mut self, page: usize, line: &Line) {
        if explain::is_explained(&line.words) {
            if explain::is_summary(&line.words) {
                self.in_summary = true;
            } else if layout::names_transactions(&line.words) {
                self.in_summary = false;
                self.has_title = true;
                self.near.clear();
            }
        } else if !explain::is_page_note(&line.words) && !self.furniture.contains(line) {
            self.note_unknown(page, line);
        }
    }

    fn note_unknown(&mut self, page: usize, line: &Line) {
        if self.is_inside {
            let is_new = layout::phrases(line).iter().any(|phrase| {
                !explain::is_explained(phrase) && !self.preamble.contains(&join(phrase))
            });
            if is_new {
                self.doubt(page, line);
            }
            return;
        }
        self.preamble
            .extend(layout::phrases(line).iter().map(|phrase| join(phrase)));
        self.names.extend(explain::unknown_words(&line.words));
        self.near.push((page, line.text()));
    }

    /// Keep a line that puts the rows below it in doubt.
    pub(super) fn doubt(&mut self, page: usize, line: &Line) {
        self.unknown.push((page, line.text()));
    }

    /// The first headings or rows end the preamble. An unknown line just above
    /// them, or below a title, may be about them.
    pub(super) fn start_table(&mut self) {
        if !std::mem::replace(&mut self.is_inside, true) {
            let from = if self.has_title {
                0
            } else {
                self.near.len().saturating_sub(1)
            };
            self.unknown.extend(self.near.drain(from..));
        }
    }

    /// A balance or another amount ends the preamble.
    pub(super) fn start_figures(&mut self) {
        self.is_inside = true;
        self.near.clear();
    }

    /// The lines that put the next row in doubt, each reported once.
    pub(super) fn take_unknown(&mut self) -> Vec<(usize, String)> {
        std::mem::take(&mut self.unknown)
    }

    pub(super) const fn in_summary(&self) -> bool {
        self.in_summary
    }

    pub(super) fn is_furniture(&self, line: &Line) -> bool {
        self.furniture.contains(line)
    }

    /// Whether a repeated account heading has no words it did not have before.
    /// Two accounts can share a number, as in "1234 Payroll" and "1234 Tax".
    pub(super) fn knows_names(&self, heading: &[Word]) -> bool {
        explain::unknown_words(heading).is_subset(&self.names)
    }

    /// Start the rows of an account.
    pub(super) fn enter_account(&mut self, heading: &[Word]) {
        self.names.extend(explain::unknown_words(heading));
        self.in_summary = false;
    }
}
