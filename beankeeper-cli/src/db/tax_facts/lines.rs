//! Numbered lines of IRS forms and worksheets.

use serde::Serialize;

use super::cents::{Cents, minor};
use crate::error::CliError;

/// One numbered line of an IRS form or worksheet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Line {
    pub line: &'static str,
    pub title: &'static str,
    pub amount_minor: i64,
}

/// The lines of one form, in order.
#[derive(Default)]
pub(in crate::db) struct Lines(pub(in crate::db) Vec<Line>);

impl Lines {
    pub(in crate::db) fn add(
        &mut self,
        line: &'static str,
        title: &'static str,
        amount: Cents,
    ) -> Result<(), CliError> {
        self.0.push(Line {
            line,
            title,
            amount_minor: minor(amount)?,
        });
        Ok(())
    }

    /// Add a detail line only when it holds an amount.
    pub(in crate::db) fn detail(
        &mut self,
        line: &'static str,
        title: &'static str,
        amount: Cents,
    ) -> Result<(), CliError> {
        if amount == 0 {
            return Ok(());
        }
        // Several items can share a line, such as both kinds of capital gain.
        if let Some(row) = self.0.iter_mut().find(|row| row.line == line) {
            row.amount_minor = minor(Cents::from(row.amount_minor) + amount)?;
            return Ok(());
        }
        self.add(line, title, amount)
    }
}
