//! Statement files an agent names inside the import folder beside a local ledger.
//!
//! The service owns one folder, `imports`, next to the selected ledger file.
//! A name is a single plain path component, so absolute paths and traversal
//! cannot be expressed. Links and special files are refused, and no error
//! includes file contents.

use std::borrow::Cow;
use std::fmt;
use std::fs::{self, File, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer};

use crate::db::audit::setup::statements::{MAX_CONTENT_BYTES, StatementContent};
use crate::error::CliError;

/// Folder beside the ledger file where the owner saves statement exports.
pub const IMPORT_FOLDER: &str = "imports";

const MAX_NAME_BYTES: usize = 255;

/// Whether a server may read named statement files on the owner's computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatementFiles {
    /// Remote, managed, and embedded connections accept inline content only.
    InlineOnly,
    /// Local services read named files from the selected ledger's import folder.
    LocalFolder,
}

/// Said in a statement tool's description on connections that read named files.
const FILE_CLAUSE: &str = ", or on a local connection the file name of a statement saved in the imports folder beside the ledger";
/// Said in the `content` field's description on connections that read named files.
const EITHER_SOURCE: &str = " Supply this or `file`, not both.";
/// The input field that names a statement file.
const FILE_FIELD: &str = "file";

impl StatementFiles {
    /// Publish only what this connection accepts.
    ///
    /// A connection that takes inline content only does not offer the `file`
    /// field, so an agent is never shown an input that can only be refused.
    /// The field still deserializes there and returns the typed
    /// `STATEMENT_FILE` error, for clients that kept an older tool list.
    pub(crate) fn publish(self, tools: &mut [rmcp::model::Tool]) {
        if self == Self::LocalFolder {
            return;
        }
        for tool in tools {
            hide_file_input(tool);
        }
    }
}

/// Remove the file input and every mention of it from one tool definition.
/// Tools that never offered it are left untouched.
fn hide_file_input(tool: &mut rmcp::model::Tool) {
    let offers_file = tool
        .input_schema
        .get("properties")
        .and_then(|properties| properties.get(FILE_FIELD))
        .and_then(|field| field.get("description"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|description| description.contains(IMPORT_FOLDER));
    if !offers_file {
        return;
    }
    let mut schema = (*tool.input_schema).clone();
    if let Some(properties) = schema
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    {
        properties.remove(FILE_FIELD);
        if let Some(serde_json::Value::String(description)) = properties
            .get_mut("content")
            .and_then(|content| content.get_mut("description"))
        {
            *description = description.replace(EITHER_SOURCE, "");
        }
    }
    tool.input_schema = std::sync::Arc::new(schema);
    if let Some(description) = &tool.description {
        tool.description = Some(description.replace(FILE_CLAUSE, "").into());
    }
}

/// One plain file name, without a directory, drive, or traversal component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatementFileName(Box<str>);

impl StatementFileName {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for StatementFileName {
    type Error = StatementFileError;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        if is_plain_file_name(&name) {
            Ok(Self(name.into_boxed_str()))
        } else {
            Err(StatementFileError::InvalidName)
        }
    }
}

impl<'de> Deserialize<'de> for StatementFileName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .try_into()
            .map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for StatementFileName {
    fn schema_name() -> Cow<'static, str> {
        "StatementFileName".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "minLength": 1,
            "maxLength": MAX_NAME_BYTES,
            "pattern": "^[^./\\\\:][^/\\\\:]*$",
            "description": "File name in the imports folder beside a local ledger, such as january.csv. Paths and links are refused."
        })
    }
}

fn is_plain_file_name(name: &str) -> bool {
    let mut components = Path::new(name).components();
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && !name.starts_with('.')
        && !name.ends_with(['.', ' '])
        && !name.chars().any(|character| {
            character.is_control()
                || matches!(
                    character,
                    '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*'
                )
        })
        && !is_reserved_device(name)
        && matches!(
            (components.next(), components.next()),
            (Some(Component::Normal(_)), None)
        )
}

/// Windows opens these names as devices in every directory.
fn is_reserved_device(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let numbered = |prefix: &str| {
        stem.len() == 4
            && stem.starts_with(prefix)
            && stem.as_bytes().get(3).is_some_and(u8::is_ascii_digit)
    };
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered("COM")
        || numbered("LPT")
}

/// Why a named statement file could not be used. Messages never include file contents.
#[derive(Debug)]
pub enum StatementFileError {
    /// This connection accepts statement content only.
    Unavailable,
    /// The name is not one plain file name.
    InvalidName,
    /// The import folder is missing or is not a real directory.
    Folder {
        /// The ledger's import folder.
        folder: PathBuf,
    },
    /// No entry has this name in the import folder.
    Missing {
        /// The requested file name.
        file: String,
        /// The ledger's import folder.
        folder: PathBuf,
    },
    /// The entry is a link, a folder, or another special file.
    NotRegular {
        /// The requested file name.
        file: String,
    },
    /// The file exceeds the statement size bound.
    TooLarge {
        /// The requested file name.
        file: String,
    },
    /// The file exists but could not be read.
    Unreadable {
        /// The requested file name.
        file: String,
    },
}

impl StatementFileError {
    /// Stable machine-readable reason for agents.
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::InvalidName => "invalid_name",
            Self::Folder { .. } => "folder_unavailable",
            Self::Missing { .. } => "missing",
            Self::NotRegular { .. } => "not_regular",
            Self::TooLarge { .. } => "too_large",
            Self::Unreadable { .. } => "unreadable",
        }
    }

    /// Structured error details: the reason, file name, folder, and size bound.
    #[must_use]
    pub fn details(&self) -> serde_json::Value {
        let mut details = serde_json::json!({ "reason": self.reason() });
        match self {
            Self::Unavailable | Self::InvalidName => {}
            Self::Folder { folder } => {
                details["folder"] = folder.display().to_string().into();
            }
            Self::Missing { file, folder } => {
                details["file"] = file.as_str().into();
                details["folder"] = folder.display().to_string().into();
            }
            Self::TooLarge { file } => {
                details["file"] = file.as_str().into();
                details["max_bytes"] = MAX_CONTENT_BYTES.into();
            }
            Self::NotRegular { file } | Self::Unreadable { file } => {
                details["file"] = file.as_str().into();
            }
        }
        details
    }
}

impl fmt::Display for StatementFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str(
                "this connection cannot read files on the owner's computer; supply the statement as content",
            ),
            Self::InvalidName => f.write_str(
                "statement file must be a plain file name in the import folder, without a path",
            ),
            Self::Folder { folder } => write!(
                f,
                "the import folder {} must be an existing folder, not a link",
                folder.display()
            ),
            Self::Missing { file, folder } => write!(
                f,
                "statement file '{file}' is not in the import folder {}",
                folder.display()
            ),
            Self::NotRegular { file } => write!(
                f,
                "statement file '{file}' must be a regular file, not a link or folder"
            ),
            Self::TooLarge { file } => write!(
                f,
                "statement file '{file}' exceeds {MAX_CONTENT_BYTES} bytes"
            ),
            Self::Unreadable { file } => write!(f, "statement file '{file}' could not be read"),
        }
    }
}

impl std::error::Error for StatementFileError {}

/// The single folder from which a local service reads named statement files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImportFolder(PathBuf);

impl ImportFolder {
    /// The import folder beside a file-backed ledger. In-memory ledgers have none.
    pub(crate) fn beside(ledger: Option<&Path>) -> Result<Self, StatementFileError> {
        ledger
            .and_then(Path::parent)
            .map(|directory| Self(directory.join(IMPORT_FOLDER)))
            .ok_or(StatementFileError::Unavailable)
    }

    /// Read a named file with the same bounds, UTF-8 check, and hash as inline content.
    pub(crate) fn read(&self, name: &StatementFileName) -> Result<StatementContent, CliError> {
        let file = self.open(name)?;
        StatementContent::read(file).map_err(|error| match error {
            CliError::Io(_) => unreadable(name).into(),
            other => other,
        })
    }

    fn open(&self, name: &StatementFileName) -> Result<File, StatementFileError> {
        let folder = fs::symlink_metadata(&self.0).map_err(|_| self.folder())?;
        if !folder.is_dir() {
            return Err(self.folder());
        }
        let path = self.0.join(name.as_str());
        let entry = fs::symlink_metadata(&path).map_err(|error| self.access(name, &error))?;
        admit(&entry, name)?;
        let file = File::open(&path).map_err(|error| self.access(name, &error))?;
        let opened = file.metadata().map_err(|_| unreadable(name))?;
        if !same_entry(&entry, &opened) {
            // The entry changed between inspection and open, for example into a link.
            return Err(StatementFileError::NotRegular {
                file: name.as_str().into(),
            });
        }
        Ok(file)
    }

    fn folder(&self) -> StatementFileError {
        StatementFileError::Folder {
            folder: self.0.clone(),
        }
    }

    fn access(&self, name: &StatementFileName, error: &io::Error) -> StatementFileError {
        if error.kind() == io::ErrorKind::NotFound {
            StatementFileError::Missing {
                file: name.as_str().into(),
                folder: self.0.clone(),
            }
        } else {
            unreadable(name)
        }
    }
}

fn unreadable(name: &StatementFileName) -> StatementFileError {
    StatementFileError::Unreadable {
        file: name.as_str().into(),
    }
}

/// Accept only a regular file, never a link, within the content bound.
fn admit(entry: &Metadata, name: &StatementFileName) -> Result<(), StatementFileError> {
    let file = || name.as_str().to_owned();
    if entry.file_type().is_symlink() || !entry.is_file() {
        return Err(StatementFileError::NotRegular { file: file() });
    }
    if entry.len() > MAX_CONTENT_BYTES as u64 {
        return Err(StatementFileError::TooLarge { file: file() });
    }
    Ok(())
}

#[cfg(unix)]
fn same_entry(entry: &Metadata, opened: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    opened.is_file() && entry.dev() == opened.dev() && entry.ino() == opened.ino()
}

#[cfg(not(unix))]
fn same_entry(entry: &Metadata, opened: &Metadata) -> bool {
    opened.is_file()
        && entry.len() == opened.len()
        && entry.modified().ok() == opened.modified().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CSV: &str = "date,description,amount\n2026-01-02,Deposit,12\n";

    fn name(value: &str) -> Result<StatementFileName, StatementFileError> {
        value.to_owned().try_into()
    }

    fn folder() -> Result<(tempfile::TempDir, ImportFolder), CliError> {
        let directory = tempfile::tempdir()?;
        let ledger = directory.path().join("books.db");
        let folder = ImportFolder::beside(Some(&ledger))?;
        fs::create_dir(&folder.0)?;
        Ok((directory, folder))
    }

    fn reason(result: Result<StatementContent, CliError>) -> &'static str {
        match result {
            Err(CliError::StatementFile(error)) => error.reason(),
            Err(_) => "other error",
            Ok(_) => "read",
        }
    }

    #[test]
    fn names_reject_paths_traversal_and_special_names() {
        for rejected in [
            "",
            ".",
            "..",
            "../books.db",
            "../../etc/passwd",
            "/etc/passwd",
            "imports/january.csv",
            "a/b.csv",
            "a\\b.csv",
            "..\\books.db",
            "C:\\statement.csv",
            "C:statement.csv",
            "\\\\server\\share\\statement.csv",
            ".hidden.csv",
            "january.csv.",
            "january.csv ",
            "jan\0uary.csv",
            "jan\nuary.csv",
            "NUL",
            "con.csv",
            "COM1.csv",
            "lpt9",
            "a*.csv",
            &"a".repeat(MAX_NAME_BYTES + 1),
        ] {
            assert!(name(rejected).is_err(), "{rejected:?}");
        }
        for accepted in [
            "january.csv",
            "Chase Checking 2026-01.CSV",
            "card..export.ofx",
            "statement",
            "compact.qfx",
            "über.csv",
            "console.csv",
            "COM10.csv",
        ] {
            assert_eq!(
                name(accepted).map(|parsed| parsed.as_str().to_owned()).ok(),
                Some(accepted.to_owned()),
                "{accepted:?}"
            );
        }
    }

    #[test]
    fn deserialized_names_are_validated_and_errors_omit_the_input() {
        let rejected =
            serde_json::from_value::<StatementFileName>(serde_json::json!("../secret-token-value"));
        let message = rejected.err().map(|error| error.to_string());
        assert!(
            message
                .as_deref()
                .is_some_and(|text| text.contains("plain file name"))
        );
        assert!(
            message
                .as_deref()
                .is_some_and(|text| !text.contains("secret-token-value"))
        );
    }

    #[test]
    fn the_folder_sits_beside_a_file_backed_ledger_only() -> Result<(), CliError> {
        let folder = ImportFolder::beside(Some(Path::new("/books/home.db")))?;
        assert_eq!(folder.0, Path::new("/books").join(IMPORT_FOLDER));
        assert!(matches!(
            ImportFolder::beside(None),
            Err(StatementFileError::Unavailable)
        ));
        Ok(())
    }

    #[test]
    fn reads_match_inline_content_bounds_and_hash() -> Result<(), CliError> {
        let (_directory, folder) = folder()?;
        fs::write(folder.0.join("january.csv"), CSV)?;
        let file = folder.read(&name("january.csv")?)?;
        let inline = StatementContent::try_from(CSV.to_owned())?;
        assert_eq!(file.hash(), inline.hash());

        fs::write(folder.0.join("latin1.csv"), [0xff, 0xfe, 0x41])?;
        let invalid = folder.read(&name("latin1.csv")?).err();
        let inline = StatementContent::read([0xff, 0xfe, 0x41].as_slice()).err();
        assert_eq!(
            invalid.map(|error| error.to_string()),
            inline.map(|error| error.to_string())
        );

        fs::write(folder.0.join("empty.csv"), " \n")?;
        assert!(matches!(
            folder.read(&name("empty.csv")?),
            Err(CliError::Validation(_))
        ));
        Ok(())
    }

    #[test]
    fn missing_large_and_non_regular_entries_have_typed_errors() -> Result<(), CliError> {
        let (directory, folder) = folder()?;
        assert_eq!(reason(folder.read(&name("absent.csv")?)), "missing");

        let secret = "CONFIDENTIAL-ROW";
        let mut large = secret.repeat(MAX_CONTENT_BYTES / secret.len() + 1);
        large.insert_str(0, "date,description,amount\n");
        fs::write(folder.0.join("large.csv"), &large)?;
        let error = folder.read(&name("large.csv")?).err();
        assert!(matches!(
            &error,
            Some(CliError::StatementFile(StatementFileError::TooLarge { .. }))
        ));
        assert!(
            error
                .map(|error| error.to_string())
                .is_some_and(|message| !message.contains(secret))
        );

        fs::create_dir(folder.0.join("nested.csv"))?;
        assert_eq!(reason(folder.read(&name("nested.csv")?)), "not_regular");

        fs::remove_dir_all(&folder.0)?;
        assert_eq!(
            reason(folder.read(&name("january.csv")?)),
            "folder_unavailable"
        );
        fs::write(directory.path().join(IMPORT_FOLDER), CSV)?;
        assert_eq!(
            reason(folder.read(&name("january.csv")?)),
            "folder_unavailable"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn links_are_refused_for_files_and_the_folder() -> Result<(), CliError> {
        use std::os::unix::fs::symlink;

        let (directory, folder) = folder()?;
        let outside = directory.path().join("books.db");
        fs::write(&outside, "SQLite format 3 private ledger bytes")?;
        symlink(&outside, folder.0.join("ledger.csv"))?;
        let error = folder.read(&name("ledger.csv")?).err();
        assert!(matches!(
            &error,
            Some(CliError::StatementFile(
                StatementFileError::NotRegular { .. }
            ))
        ));
        assert!(
            error
                .map(|error| error.to_string())
                .is_some_and(|message| !message.contains("private ledger"))
        );
        symlink(folder.0.join("absent.csv"), folder.0.join("dangling.csv"))?;
        assert_eq!(reason(folder.read(&name("dangling.csv")?)), "not_regular");

        let real = directory.path().join("elsewhere");
        fs::create_dir(&real)?;
        fs::write(real.join("january.csv"), CSV)?;
        fs::remove_dir_all(&folder.0)?;
        symlink(&real, &folder.0)?;
        assert_eq!(
            reason(folder.read(&name("january.csv")?)),
            "folder_unavailable"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_files_have_a_typed_error_without_contents() -> Result<(), CliError> {
        use std::os::unix::fs::PermissionsExt;

        let (_directory, folder) = folder()?;
        let path = folder.0.join("locked.csv");
        fs::write(&path, "SECRET-LOCKED-ROW")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000))?;
        if File::open(&path).is_ok() {
            // A privileged account can read any file; nothing to assert there.
            return Ok(());
        }
        let error = folder.read(&name("locked.csv")?).err();
        assert!(matches!(
            &error,
            Some(CliError::StatementFile(
                StatementFileError::Unreadable { .. }
            ))
        ));
        assert!(
            error
                .map(|error| error.to_string())
                .is_some_and(|message| !message.contains("SECRET-LOCKED-ROW"))
        );
        Ok(())
    }

    #[test]
    fn details_identify_the_reason_without_contents() {
        let error = StatementFileError::Missing {
            file: "january.csv".into(),
            folder: PathBuf::from("/books/imports"),
        };
        assert_eq!(
            error.details(),
            serde_json::json!({"reason":"missing", "file":"january.csv", "folder":"/books/imports"})
        );
        assert_eq!(
            StatementFileError::TooLarge {
                file: "big.csv".into()
            }
            .details()["max_bytes"],
            MAX_CONTENT_BYTES
        );
        assert_eq!(
            StatementFileError::Unavailable.details(),
            serde_json::json!({"reason":"unavailable"})
        );
    }
}
