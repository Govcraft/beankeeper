//! Loopback services read named statement files after authorization; remote binds do not.

use beankeeper_cli::identity::WriteMode;
use secrecy::ExposeSecret as _;
use std::time::Duration;

use super::{
    Admin, Granted, IssueRequest, Ledger, Server, TestResult, Value, identity, json, payload, token,
};

const JANUARY: &str = "date,description,amount,reference\n2026-01-02,Deposit,12,jan-deposit\n2026-01-03,Fee,-1,jan-fee\n";

fn import(reference: &str, source: &Value) -> Value {
    let mut request = json!({
        "company":"acme", "reference":reference, "bank":"1000", "suspense":"4000",
        "currency":"USD", "format":"csv", "csv":{"reference_col":"reference"}
    });
    for (key, value) in source.as_object().into_iter().flatten() {
        request[key] = value.clone();
    }
    request
}

fn save(ledger: &Ledger, name: &str, text: &str) -> TestResult {
    let imports = ledger.dir.path().join(beankeeper_cli::mcp::IMPORT_FOLDER);
    std::fs::create_dir_all(&imports)?;
    std::fs::write(imports.join(name), text)?;
    Ok(())
}

#[test]
fn http_loopback_reads_import_files_only_for_authorized_callers() -> TestResult {
    let ledger = Ledger::new()?;
    save(&ledger, "january.csv", JANUARY)?;
    let db = ledger.db()?;
    let proposer = Granted::<Admin>::with_db(&db, &ledger.owner, |grant| {
        identity::issue_credential_with_mode(
            grant,
            &IssueRequest {
                name: "http_statement_proposer",
                capabilities: &["ledger/read".into(), "ledger/post".into()],
                ttl: Duration::from_hours(1),
                public_key: None,
                generate_key: true,
            },
            WriteMode::ProposeOnly,
        )
    })?;
    ledger.enforce()?;
    let reader = token(&ledger.reader)?;
    let writer = token(&ledger.writer)?;
    let propose_only = proposer.token().expose_secret();
    let mut server = Server::start(&ledger, false, None)?;
    server.initialize(Some(writer), "Statement Client")?;

    // Authorization precedes file access, so a reader cannot probe the folder.
    for name in ["absent.csv", "january.csv"] {
        let denied = server.call(
            "ledger_setup_statement_import",
            import("denied", &json!({ "file": name })),
            Some(reader),
        )?;
        assert_eq!(denied["result"]["isError"], true, "{denied}");
        assert_eq!(payload(&denied)?["code"], "FORBIDDEN");
    }

    let imported = payload(&server.call(
        "ledger_setup_statement_import",
        import("january", &json!({"file":"january.csv"})),
        Some(writer),
    )?)?;
    assert_eq!(imported["created"].as_array().map(Vec::len), Some(2));
    let retried = payload(&server.call(
        "ledger_setup_statement_import",
        import("january", &json!({ "content": JANUARY })),
        Some(writer),
    )?)?;
    assert_eq!(retried, imported);

    let submitted = payload(&server.call(
        "ledger_setup_statement_import",
        import("proposed", &json!({"file":"january.csv"})),
        Some(propose_only),
    )?)?;
    assert_eq!(submitted["source_sha256"], imported["source_sha256"]);
    assert_eq!(submitted["preexisting"], imported["created"]);
    server.finish(&[reader, writer, propose_only])
}

#[test]
fn http_remote_bind_requires_inline_statement_content() -> TestResult {
    let ledger = Ledger::new()?;
    save(&ledger, "january.csv", JANUARY)?;
    let writer = token(&ledger.writer)?;
    let mut server = Server::start_at(&ledger, false, None, "0.0.0.0:0", true)?;
    server.initialize(Some(writer), "Remote Statement Client")?;
    let refused = server.call(
        "ledger_setup_statement_import",
        import("january", &json!({"file":"january.csv"})),
        Some(writer),
    )?;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    let error = payload(&refused)?;
    assert_eq!(error["code"], "STATEMENT_FILE");
    assert_eq!(error["details"], json!({"reason":"unavailable"}));
    let imported = payload(&server.call(
        "ledger_setup_statement_import",
        import("january", &json!({ "content": JANUARY })),
        Some(writer),
    )?)?;
    assert_eq!(imported["created"].as_array().map(Vec::len), Some(2));
    server.finish(&[writer])
}
