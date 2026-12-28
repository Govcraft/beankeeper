//! Statement tools read a named file only inside the local ledger's import folder.

use assert_cmd::prelude::*;
use base64::{Engine as _, prelude::BASE64_STANDARD};
use beankeeper_cli::db::Db;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{error::Error, fs, path::Path, process::Command};

use super::{
    TestResult, assert_parameter_rejection, bk, identity_client, identity_ledger, payload,
    proposal_identity, tempdir,
};

#[path = "../support/pdf.rs"]
mod pdf;

const JANUARY: &str = "date,description,amount,reference\n2026-01-02,Deposit,12,jan-deposit\n2026-01-03,Coffee,-4.50,jan-coffee\n";
const PASSPHRASE: &str = "mcp-test-passphrase";

fn request(reference: &str, source: &Value) -> Value {
    let mut request = json!({
        "company":"acme", "reference":reference, "bank":"1000", "suspense":"4000",
        "currency":"USD", "format":"csv", "csv":{"reference_col":"reference"}
    });
    for (key, value) in source.as_object().into_iter().flatten() {
        request[key] = value.clone();
    }
    request
}

fn file(name: &str) -> Value {
    json!({ "file": name })
}

fn content(text: &str) -> Value {
    json!({ "content": text })
}

fn statement_error(response: &Value) -> Result<Value, Box<dyn Error>> {
    assert_eq!(response["result"]["isError"], true, "{response}");
    let error = payload(response)?;
    assert_eq!(error["code"], "STATEMENT_FILE", "{error}");
    Ok(error)
}

struct Books {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
    passfile: std::path::PathBuf,
    imports: std::path::PathBuf,
    db: Db,
}

impl Books {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("books.db");
        let passfile = dir.path().join("passphrase");
        identity_ledger(&path, &passfile)?;
        let db = Db::open_existing(&path, Some(&secrecy::SecretString::from(PASSPHRASE)))?;
        // The service reports the folder beside the ledger's resolved path;
        // macOS temp folders sit behind a /var -> /private/var link.
        let imports = dir
            .path()
            .canonicalize()?
            .join(beankeeper_cli::mcp::IMPORT_FOLDER);
        Ok(Self {
            _dir: dir,
            path,
            passfile,
            imports,
            db,
        })
    }

    fn bookkeeper(&self) -> Result<String, Box<dyn Error>> {
        let issued = proposal_identity(
            &self.db,
            "bookkeeper",
            &["ledger/read", "ledger/chart", "ledger/post"],
        )?;
        Ok(issued["token"]
            .as_str()
            .ok_or("missing bookkeeper token")?
            .to_owned())
    }

    fn cli(&self, token: &str) -> Result<Command, Box<dyn Error>> {
        let mut command = bk(&self.path)?;
        command.arg("--passphrase-file").arg(&self.passfile);
        command.args(["--json", "--agent-token", token]);
        Ok(command)
    }

    fn save(&self, name: &str, text: &str) -> TestResult {
        fs::create_dir_all(&self.imports)?;
        fs::write(self.imports.join(name), text)?;
        Ok(())
    }
}

fn cli_import(
    mut command: Command,
    reference: &str,
    statement: &Path,
) -> Result<Value, Box<dyn Error>> {
    let output = command
        .args(["setup", "statement-import", "acme"])
        .arg(statement)
        .args([
            "--reference",
            reference,
            "--bank",
            "1000",
            "--suspense",
            "4000",
            "--currency",
            "USD",
            "--statement-format",
            "csv",
            "--reference-col",
            "reference",
        ])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice::<Value>(&output.stdout)?["data"].clone())
}

#[test]
fn setup_statement_routes_leading_account_tags_and_refuses_unknown_codes() -> TestResult {
    let books = Books::new()?;
    let token = books.bookkeeper()?;
    let mut agent = identity_client(&books.path, &books.passfile, Some(&token), false)?;
    let invalid = JANUARY.replace("Coffee", "[8999] Coffee");
    let error = payload(&agent.call(
        "ledger_setup_statement_import",
        &request("january", &content(&invalid)),
    )?)?;
    assert_eq!(error["code"], "VALIDATION");
    let error = error.to_string();
    assert!(
        error.contains("jan-coffee") && error.contains("[8999]"),
        "{error}"
    );
    assert_eq!(
        agent.success("txn_list", &json!({"company":"acme"}))?,
        json!([])
    );

    agent.success(
        "account_create",
        &json!({
            "company":"acme", "code":"5000", "name":"Coffee", "account_type":"expense"
        }),
    )?;
    let valid = JANUARY.replace("Coffee", "[5000] Coffee");
    let input = request("january", &content(&valid));
    let result = agent.success("ledger_setup_statement_import", &input)?;
    assert_eq!(result["created"].as_array().map(Vec::len), Some(2));
    books.save("tagged.csv", &valid)?;
    assert_eq!(
        agent.success(
            "ledger_setup_statement_import",
            &request("january", &file("tagged.csv"))
        )?,
        result,
    );
    let rows = agent.success("txn_list", &json!({"company":"acme", "account":"5000"}))?;
    assert!(rows.to_string().contains("[5000] Coffee"), "{rows}");
    Ok(())
}

#[test]
fn file_imports_match_inline_content_and_retry_exactly_by_reference() -> TestResult {
    let books = Books::new()?;
    let token = books.bookkeeper()?;
    let mut agent = identity_client(&books.path, &books.passfile, Some(&token), false)?;
    books.save("january.csv", JANUARY)?;

    let imported = agent.success(
        "ledger_setup_statement_import",
        &request("january", &file("january.csv")),
    )?;
    assert_eq!(imported["created"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        imported["source_sha256"],
        hex::encode(Sha256::digest(JANUARY.as_bytes()))
    );
    assert_eq!(
        agent.success(
            "ledger_setup_statement_import",
            &request("january", &file("january.csv"))
        )?,
        imported
    );
    assert_eq!(
        agent.success(
            "ledger_setup_statement_import",
            &request("january", &content(JANUARY))
        )?,
        imported
    );
    assert_eq!(
        cli_import(
            books.cli(&token)?,
            "january",
            &books.imports.join("january.csv")
        )?,
        imported
    );

    let inline = agent.success(
        "ledger_setup_statement_import",
        &request("inline-first", &content(JANUARY)),
    )?;
    assert_eq!(inline["source_sha256"], imported["source_sha256"]);
    assert_eq!(inline["preexisting"], imported["created"]);

    books.save(
        "january.csv",
        &format!("{JANUARY}2026-01-04,Late,1,jan-late\n"),
    )?;
    assert_eq!(
        payload(&agent.call(
            "ledger_setup_statement_import",
            &request("january", &file("january.csv"))
        )?)?["code"],
        "VALIDATION"
    );
    let both = request("both", &json!({"content": JANUARY, "file": "january.csv"}));
    let neither = request("neither", &json!({}));
    for (input, expected) in [(both, "not both"), (neither, "content or file")] {
        let failure = payload(&agent.call("ledger_setup_statement_import", &input)?)?;
        assert_eq!(failure["code"], "VALIDATION");
        assert!(
            failure["message"]
                .as_str()
                .is_some_and(|message| message.contains(expected)),
            "{failure}"
        );
    }
    Ok(())
}

#[test]
fn file_names_are_confined_to_the_import_folder() -> TestResult {
    let books = Books::new()?;
    let token = books.bookkeeper()?;
    let mut agent = identity_client(&books.path, &books.passfile, Some(&token), false)?;

    let absent = statement_error(&agent.call(
        "ledger_setup_statement_import",
        &request("no-folder", &file("january.csv")),
    )?)?;
    assert_eq!(absent["details"]["reason"], "folder_unavailable");
    assert_eq!(
        absent["details"]["folder"],
        books.imports.display().to_string()
    );

    books.save("january.csv", JANUARY)?;
    let outside = books.imports.parent().ok_or("missing parent")?;
    fs::write(outside.join("secret.csv"), "SECRET-OUTSIDE-ROW")?;
    let escapes = [
        "../secret.csv",
        "../books.db",
        "/etc/passwd",
        "imports/january.csv",
        "..\\secret.csv",
        "C:\\secret.csv",
        ".",
        "..",
    ];
    for name in escapes {
        let response = agent.call(
            "ledger_setup_statement_import",
            &request("escape", &file(name)),
        )?;
        assert_parameter_rejection(&response, "plain file name");
        assert!(!response.to_string().contains("SECRET-OUTSIDE-ROW"));
    }
    let absolute = outside.join("secret.csv");
    let response = agent.call(
        "ledger_setup_statement_import",
        &request("absolute", &json!({"file": absolute})),
    )?;
    assert_parameter_rejection(&response, "plain file name");

    let missing = statement_error(&agent.call(
        "ledger_setup_statement_import",
        &request("missing", &file("february.csv")),
    )?)?;
    assert_eq!(
        missing["details"],
        json!({"reason":"missing", "file":"february.csv",
            "folder": books.imports.display().to_string()})
    );

    let large = "SECRET-LARGE-ROW\n".repeat(70_000);
    books.save("large.csv", &large)?;
    let oversized = statement_error(&agent.call(
        "ledger_setup_statement_import",
        &request("large", &file("large.csv")),
    )?)?;
    assert_eq!(oversized["details"]["reason"], "too_large");
    assert!(!oversized.to_string().contains("SECRET-LARGE-ROW"));

    fs::create_dir(books.imports.join("folder.csv"))?;
    let folder = statement_error(&agent.call(
        "ledger_setup_statement_import",
        &request("folder", &file("folder.csv")),
    )?)?;
    assert_eq!(folder["details"]["reason"], "not_regular");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("secret.csv"), books.imports.join("link.csv"))?;
        std::os::unix::fs::symlink(&books.path, books.imports.join("ledger.csv"))?;
        for name in ["link.csv", "ledger.csv"] {
            let linked = statement_error(&agent.call(
                "ledger_setup_statement_import",
                &request("link", &file(name)),
            )?)?;
            assert_eq!(linked["details"]["reason"], "not_regular");
            assert!(!linked.to_string().contains("SECRET-OUTSIDE-ROW"));
        }
    }

    let listed = agent.success("txn_list", &json!({"company":"acme"}))?;
    assert_eq!(listed, json!([]));
    agent.success(
        "ledger_setup_statement_import",
        &request("january", &file("january.csv")),
    )?;
    Ok(())
}

#[test]
fn file_imports_follow_the_credential_write_mode_and_ceiling() -> TestResult {
    let books = Books::new()?;
    books.save("january.csv", JANUARY)?;
    let owner = proposal_identity(
        &books.db,
        "owner",
        &["ledger/admin", "ledger/read", "ledger/approve"],
    )?;
    let owner_token = owner["token"].as_str().ok_or("missing owner token")?;
    let issued = books
        .cli(owner_token)?
        .args([
            "agent",
            "issue",
            "--name",
            "managed_proposer",
            "--generate-key",
            "--caps",
            "ledger/read,ledger/post,ledger/propose",
            "--write-mode",
            "propose-only",
        ])
        .assert()
        .success();
    let credential = serde_json::from_slice::<Value>(&issued.get_output().stdout)?;
    let proposer = credential["data"]["token"]
        .as_str()
        .ok_or("missing proposer token")?;
    books
        .cli(owner_token)?
        .args(["policy", "set", "--enforce", "on"])
        .assert()
        .success();

    let mut agent = identity_client(&books.path, &books.passfile, Some(proposer), false)?;
    let submitted = agent.success(
        "ledger_setup_statement_import",
        &request("january", &file("january.csv")),
    )?;
    let proposals = submitted["proposals"]
        .as_array()
        .ok_or("missing proposals")?;
    assert_eq!(proposals.len(), 2);
    assert!(submitted["created"].is_null());
    assert_eq!(
        agent.success(
            "ledger_setup_statement_import",
            &request("january", &content(JANUARY))
        )?,
        submitted
    );
    assert_eq!(
        agent.success("txn_list", &json!({"company":"acme"}))?,
        json!([])
    );

    let mut reader = identity_client(&books.path, &books.passfile, Some(proposer), true)?;
    let response = reader.call(
        "ledger_setup_statement_import",
        &request("read-only", &file("january.csv")),
    )?;
    assert!(
        response.get("error").is_some() || response["result"]["isError"] == true,
        "{response}"
    );
    assert!(!response.to_string().contains("STATEMENT_FILE"));
    Ok(())
}

#[test]
fn pdf_statements_import_from_a_file_or_as_base64() -> TestResult {
    let books = Books::new()?;
    let token = books.bookkeeper()?;
    let mut agent = identity_client(&books.path, &books.passfile, Some(&token), false)?;
    let page = "\
Opening balance  100.00
Closing balance  107.50
Date         Description     Amount
2026-01-02   Deposit          12.00
2026-01-03   Coffee           -4.50
";
    let pdf = pdf::statement(&[page]);
    fs::create_dir_all(&books.imports)?;
    fs::write(books.imports.join("january.pdf"), &pdf)?;
    let request = |reference: &str, source: &Value| {
        let mut request = request(reference, source);
        request["format"] = json!("pdf");
        request["csv"] = json!({"date_format": "%Y-%m-%d"});
        request
    };

    let imported = agent.success(
        "ledger_setup_statement_import",
        &request("january", &file("january.pdf")),
    )?;
    assert_eq!(imported["format"], "pdf");
    assert_eq!(imported["created"].as_array().map(Vec::len), Some(2));
    assert_eq!(imported["source_sha256"], hex::encode(Sha256::digest(&pdf)));
    let encoded = content(&BASE64_STANDARD.encode(&pdf));
    assert_eq!(
        agent.success(
            "ledger_setup_statement_import",
            &request("january", &encoded)
        )?,
        imported
    );

    let short = pdf::statement(&[&page.replace("-4.50", "-4.5")]);
    let mut wrong_format = request("wrong", &file("january.pdf"));
    wrong_format["format"] = json!("csv");
    for (input, expected) in [
        (
            request("short", &content(&BASE64_STANDARD.encode(&short))),
            "add up to 112.00",
        ),
        (request("text", &content(JANUARY)), "encoded as Base64"),
        (wrong_format, "set its format to pdf"),
    ] {
        let failure = payload(&agent.call("ledger_setup_statement_import", &input)?)?;
        assert_eq!(failure["code"], "VALIDATION");
        assert!(failure.to_string().contains(expected), "{failure}");
    }
    Ok(())
}
