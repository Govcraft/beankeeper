//! Reading and printing the JSON documents of yearly tax facts.

use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

use clap::Args;
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    cli::{Cli, OutputFormat, resolve_format},
    db::ids::ReceiptId,
    error::CliError,
    output::json::{self, Meta},
};

/// A JSON document to record.
#[derive(Debug, Clone, Args)]
pub struct FactInput {
    /// JSON file to record, or - for standard input.
    #[arg(long)]
    input: PathBuf,
    /// Receipt of the record being replaced. Omit it for a first record.
    #[arg(long)]
    pub(super) expected_receipt: Option<ReceiptId>,
}

impl FactInput {
    /// Decode the document. `subject` names it in errors.
    pub(super) fn read<T: DeserializeOwned>(&self, subject: &str) -> Result<T, CliError> {
        const MAX_BYTES: u64 = 1024 * 1024;
        let mut text = String::new();
        let length = if self.input == Path::new("-") {
            io::stdin()
                .lock()
                .take(MAX_BYTES + 1)
                .read_to_string(&mut text)?
        } else {
            File::open(&self.input)?
                .take(MAX_BYTES + 1)
                .read_to_string(&mut text)?
        };
        if length as u64 > MAX_BYTES {
            return Err(CliError::Validation(format!(
                "{subject} input is larger than 1 MiB"
            )));
        }
        serde_json::from_str(&text)
            .map_err(|error| CliError::Validation(format!("invalid {subject} input: {error}")))
    }
}

/// Print a record or worksheet, in the JSON envelope when JSON was asked for.
pub(super) fn print(cli: &Cli, meta: Meta, outcome: &impl Serialize) -> Result<(), CliError> {
    let text = if resolve_format(None, cli) == OutputFormat::Json {
        json::envelope_ok(meta, outcome)?
    } else {
        serde_json::to_string_pretty(outcome)
            .map_err(|error| CliError::General(format!("cannot render tax facts: {error}")))?
    };
    println!("{text}");
    Ok(())
}
