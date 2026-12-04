//! Project attribution edge cases: replays, invalid projects, scope and decimal scale.

use super::*;

/// A syntactically valid project ID that no book contains.
const UNKNOWN_PROJECT: &str = "project_01h455vb4pex5vsknk084sn02q";

impl Books {
    /// Run a command against another company in the same ledger file.
    fn in_company(&self, company: &str, args: &[&str]) -> Result<Value, Box<dyn Error>> {
        let mut command = Command::cargo_bin("bk")?;
        command
            .arg("--db")
            .arg(&self.path)
            .args(["--company", company, "--json"])
            .args(args)
            .env("BEANKEEPER_CURRENCY", self.currency);
        for name in [
            "BEANKEEPER_DB",
            "BEANKEEPER_COMPANY",
            "BEANKEEPER_PASSPHRASE_CMD",
            "BK_AGENT_TOKEN",
            "BK_ACTOR",
        ] {
            command.env_remove(name);
        }
        let output = command.output()?;
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice::<Value>(&output.stdout)?["data"].clone())
    }

    fn project_in(&self, code: &str, currency: &str) -> Result<String, Box<dyn Error>> {
        let terms = json!({"code":code,"name":code,"customer":self.party,"currency":currency});
        id(&self.data(&["project", "create", "--terms", &terms.to_string()])?["project"])
    }

    fn import_args(&self, journals: &Value, extra: &[&str]) -> Result<Output, Box<dyn Error>> {
        let file = self.directory.path().join("journals.json");
        std::fs::write(&file, journals.to_string())?;
        let mut command = self.command()?;
        command
            .args(["txn", "import", "--input-format", "json", "--file"])
            .arg(&file)
            .args(extra);
        Ok(command.output()?)
    }

    fn count(&self) -> Result<Value, Box<dyn Error>> {
        Ok(self.data(&["txn", "list", "--count"])?["count"].clone())
    }

    fn split_failure(&self, args: &[&str]) -> Result<(i32, Value), Box<dyn Error>> {
        self.failure(&[&["project", "split"], args].concat())
    }
}

fn data_of(output: &Output) -> Result<Value, Box<dyn Error>> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice::<Value>(&output.stdout)?["data"].clone())
}

fn error_of(output: &Output) -> Result<Value, Box<dyn Error>> {
    assert!(!output.status.success(), "import unexpectedly succeeded");
    Ok(serde_json::from_slice::<Value>(&output.stderr)?["error"].clone())
}

fn supplies(project: Option<&str>, reference: Option<&str>) -> Value {
    let mut journal = json!({"date":"2026-01-06","description":"Job supplies","entries":[
        {"account_code":"5000","direction":"debit","amount":"40.00"},
        {"account_code":"1000","direction":"credit","amount":"40.00"},
    ]});
    if let Some(project) = project {
        journal["entries"][0]["project"] = json!(project);
        journal["entries"][0]["billable"] = json!("billable");
    }
    if let Some(reference) = reference {
        journal["reference"] = json!(reference);
    }
    journal
}

fn expense_minor(books: &Books, project: &str) -> Result<Value, Box<dyn Error>> {
    Ok(row(&books.report()?, project)?["expense_minor"].clone())
}

/// The project has neither revenue nor expense attributed in the month.
fn assert_unattributed(books: &Books, project: &str) -> TestResult {
    let report = books.report()?;
    let totals = row(&report, project)?;
    assert_eq!(
        (&totals["revenue_minor"], &totals["expense_minor"]),
        (&json!(0), &json!(0)),
        "{totals}"
    );
    Ok(())
}

/// A skipped replay never writes, but it reports the existing transaction and
/// whether each requested project is already on the stored line.
#[test]
fn skipped_replay_reports_whether_each_requested_project_is_attributed() -> TestResult {
    let books = Books::new()?;
    let oak = books.project("oak")?;
    let first = data_of(&books.import_args(&json!([supplies(None, Some("JOB-2"))]), &[])?)?;
    let transaction = first["transactions"][0]["id"].clone();
    let expense_entry = first["transactions"][0]["entries"][0]["id"].clone();

    let replay = data_of(&books.import_args(&json!([supplies(Some(&oak), Some("JOB-2"))]), &[])?)?;
    assert_eq!(
        (&replay["imported"], &replay["skipped"]),
        (&json!(0), &json!(1))
    );
    let row = &replay["transactions"][0];
    assert_eq!(row["status"], "skipped");
    assert!(row.get("id").is_none(), "{row}");
    assert_eq!(row["existing_id"], transaction);
    assert_eq!(row["entries"], first["transactions"][0]["entries"]);
    assert_eq!(
        row["project_attribution"],
        json!([{
            "line":1,"account_code":"5000","project":oak,"billable":"billable",
            "state":"unattributed","transaction_id":transaction,"entry":expense_entry,
        }])
    );
    assert_unattributed(&books, &oak)?;

    // The CLI text names the entry and the command that attributes it.
    let text = books.text_import(&json!([supplies(Some(&oak), Some("JOB-2"))]))?;
    let command = format!(
        "bk project split {expense_entry} --transaction-id {transaction} --account 5000 \
         --date 2026-01-06 --project {oak} --billable billable"
    );
    assert!(
        text.contains("Skipped JOB-2: no project split was recorded."),
        "{text}"
    );
    assert!(text.contains("has no project split"), "{text}");
    assert!(text.contains(&command), "{text}");

    // Acting on the report attributes the line once. Later replays report it
    // as attributed and never add a second split.
    let tx = transaction.to_string();
    let entry = expense_entry.to_string();
    books.data(&[
        "project",
        "split",
        &entry,
        "--transaction-id",
        &tx,
        "--account",
        "5000",
        "--date",
        "2026-01-06",
        "--project",
        &oak,
        "--billable",
        "billable",
    ])?;
    assert_eq!(expense_minor(&books, &oak)?, 4000);
    for _ in 0..2 {
        let again =
            data_of(&books.import_args(&json!([supplies(Some(&oak), Some("JOB-2"))]), &[])?)?;
        assert_eq!(
            again["transactions"][0]["project_attribution"][0]["state"],
            "attributed"
        );
        assert_eq!(expense_minor(&books, &oak)?, 4000);
    }
    let text = books.text_import(&json!([supplies(Some(&oak), Some("JOB-2"))]))?;
    assert!(
        text.contains(&format!("already carries project {oak}")),
        "{text}"
    );

    // A replay asking for a different billable state is not reported as done.
    let mut internal = supplies(Some(&oak), Some("JOB-2"));
    internal["entries"][0]["billable"] = json!("internal");
    let differs = data_of(&books.import_args(&json!([internal]), &[])?)?;
    assert_eq!(
        differs["transactions"][0]["project_attribution"][0]["state"],
        "different"
    );
    assert_eq!(expense_minor(&books, &oak)?, 4000);

    // A different journal cannot reuse the reference to request attribution.
    let mut changed = supplies(Some(&oak), Some("JOB-2"));
    changed["entries"][0]["account_code"] = json!("4000");
    changed["entries"][0]["direction"] = json!("credit");
    changed["entries"][1]["direction"] = json!("debit");
    changed["entries"][0]
        .as_object_mut()
        .ok_or("entry is not an object")?
        .remove("billable");
    let conflict = error_of(&books.import_args(&json!([changed]), &[])?)?;
    assert_eq!(conflict["code"], "REFERENCE_CONFLICT", "{conflict}");
    assert!(
        conflict["message"]
            .as_str()
            .is_some_and(|message| message.contains("import transaction 1: Reference 'JOB-2'")),
        "{conflict}"
    );
    assert_eq!(books.count()?, 1);
    assert_eq!(expense_minor(&books, &oak)?, 4000);
    books.data(&["verify"])?;
    Ok(())
}

/// Derived references ignore project, so a journal that differs only by its
/// project is skipped and reported, not posted twice.
#[test]
fn derived_reference_replay_with_a_new_project_is_skipped_and_reported() -> TestResult {
    let books = Books::new()?;
    let oak = books.project("oak")?;
    let first = data_of(&books.import_args(&json!([supplies(None, None)]), &[])?)?;
    let replay = data_of(&books.import_args(&json!([supplies(Some(&oak), None)]), &[])?)?;
    let row = &replay["transactions"][0];
    assert_eq!(row["status"], "skipped");
    assert_eq!(row["reference"], first["transactions"][0]["reference"]);
    assert_eq!(row["existing_id"], first["transactions"][0]["id"]);
    assert_eq!(row["project_attribution"][0]["state"], "unattributed");
    assert_eq!(books.count()?, 1);
    // A dry run of the replay reports the same existing transaction.
    let preview =
        data_of(&books.import_args(&json!([supplies(Some(&oak), None)]), &["--dry-run"])?)?;
    assert_eq!(
        preview["transactions"][0]["existing_id"],
        first["transactions"][0]["id"]
    );
    assert_eq!(
        preview["transactions"][0]["project_attribution"][0]["state"],
        "unattributed"
    );
    Ok(())
}

#[test]
fn replay_with_on_conflict_error_and_a_project_fails_without_a_split() -> TestResult {
    let books = Books::new()?;
    let oak = books.project("oak")?;
    data_of(&books.import_args(&json!([supplies(None, Some("JOB-2"))]), &[])?)?;
    let journals = json!([
        {"date":"2026-01-05","description":"Deposit","reference":"JOB-1","entries":[
            {"account_code":"1000","direction":"debit","amount":"10.00"},
            {"account_code":"4000","direction":"credit","amount":"10.00","project":oak},
        ]},
        supplies(Some(&oak), Some("JOB-2")),
    ]);
    let error = error_of(&books.import_args(&journals, &["--on-conflict", "error"])?)?;
    let message = error["message"].as_str().unwrap_or_default();
    assert!(message.contains("import transaction 2"), "{error}");
    assert!(message.contains("JOB-2"), "{error}");
    assert_eq!(books.count()?, 1);
    assert_unattributed(&books, &oak)?;
    Ok(())
}

/// A journal never skips onto a pending hold that shares its reference, so a
/// project on it cannot be silently dropped.
#[test]
fn import_reusing_a_pending_hold_reference_fails_even_when_skipping() -> TestResult {
    let books = Books::new()?;
    let oak = books.project("oak")?;
    post(
        &books,
        &[
            "-d",
            "Card hold",
            "--status",
            "pending",
            "--reference",
            "HOLD-9",
            "--debit",
            "5000:40",
            "--credit",
            "1000:40",
        ],
    )?;
    let error = error_of(&books.import_args(&json!([supplies(Some(&oak), Some("HOLD-9"))]), &[])?)?;
    let message = error["message"].as_str().unwrap_or_default();
    assert!(message.contains("pending"), "{error}");
    assert_unattributed(&books, &oak)?;
    Ok(())
}

impl Books {
    fn text_import(&self, journals: &Value) -> Result<String, Box<dyn Error>> {
        let file = self.directory.path().join("journals.json");
        std::fs::write(&file, journals.to_string())?;
        let mut command = Command::cargo_bin("bk")?;
        command
            .arg("--db")
            .arg(&self.path)
            .args([
                "--company",
                "acme",
                "txn",
                "import",
                "--input-format",
                "json",
                "--file",
            ])
            .arg(&file)
            .env("BEANKEEPER_CURRENCY", self.currency);
        for name in [
            "BEANKEEPER_DB",
            "BEANKEEPER_COMPANY",
            "BEANKEEPER_PASSPHRASE_CMD",
            "BK_AGENT_TOKEN",
            "BK_ACTOR",
        ] {
            command.env_remove(name);
        }
        let output = command.output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }
}

/// Every invalid project rolls back the whole batch, including earlier valid journals.
#[test]
fn invalid_import_projects_roll_back_the_whole_batch() -> TestResult {
    let books = Books::new()?;
    let archived = books.project("old")?;
    books.data(&["project", "archive", &archived])?;
    let euro = books.project_in("euro", "EUR")?;
    for (project, reason) in [
        (UNKNOWN_PROJECT, "not found"),
        (archived.as_str(), "archived"),
        (euro.as_str(), "currency"),
    ] {
        let journals = json!([
            {"date":"2026-01-05","description":"Valid","reference":"OK-1","entries":[
                {"account_code":"1000","direction":"debit","amount":"10.00"},
                {"account_code":"4000","direction":"credit","amount":"10.00"},
            ]},
            supplies(Some(project), Some("BAD-2")),
        ]);
        for extra in [&[][..], &["--dry-run"][..]] {
            let error = error_of(&books.import_args(&journals, extra)?)?;
            let message = error["message"].as_str().unwrap_or_default();
            assert!(
                message.contains("import transaction 2"),
                "{extra:?} {error}"
            );
            assert!(message.contains(reason), "{reason} {extra:?}: {error}");
        }
        assert_eq!(books.count()?, 0, "{reason}");
    }
    Ok(())
}

fn post(books: &Books, args: &[&str]) -> Result<Value, Box<dyn Error>> {
    books.data(&[&["txn", "post", "--date", "2026-01-03"], args].concat())
}

/// Another book's transaction or entry, a pending hold and a missing ID are
/// all reported as not found, with the same message and no other book's data.
#[test]
fn line_selection_never_reaches_another_book_or_a_pending_hold() -> TestResult {
    let books = Books::new()?;
    let oak = books.project("oak")?;
    books.data(&["company", "create", "beta", "Beta"])?;
    books.in_company(
        "beta",
        &["account", "create", "1000", "Cash", "--type", "asset"],
    )?;
    books.in_company(
        "beta",
        &["account", "create", "5000", "Secret", "--type", "expense"],
    )?;
    let other = books.in_company(
        "beta",
        &[
            "txn",
            "post",
            "--date",
            "2026-01-03",
            "-d",
            "Beta private",
            "--reference",
            "BETA-1",
            "--debit",
            "5000:777",
            "--credit",
            "1000:777",
        ],
    )?;
    let other_id = other["id"].to_string();
    let other_entry = other["entries"][0]["id"].to_string();
    let hold = post(
        &books,
        &[
            "-d",
            "Card hold",
            "--status",
            "pending",
            "--reference",
            "HOLD-1",
            "--debit",
            "5000:5",
            "--credit",
            "1000:5",
        ],
    )?;
    let hold_id = hold["id"].to_string();
    let date = ["--date", "2026-01-03", "--project", &oak];
    let mut baseline = None;
    for selector in [
        vec!["--transaction-id", "999999", "--account", "5000"],
        vec!["--transaction-id", &other_id, "--account", "5000"],
        vec!["--reference", "BETA-1", "--account", "5000"],
        vec!["--transaction-id", &hold_id, "--account", "5000"],
        vec!["--reference", "HOLD-1", "--account", "5000"],
        vec!["--reference", "MISSING-1", "--account", "5000"],
    ] {
        let (code, error) = books.split_failure(&[selector.as_slice(), &date].concat())?;
        assert_eq!(
            (code, &error["code"]),
            (5, &json!("NOT_FOUND")),
            "{selector:?} {error}"
        );
        assert!(error.get("details").is_none_or(Value::is_null), "{error}");
        let text = error.to_string();
        for private in ["Beta", "777", "Secret", &other_entry] {
            assert!(
                !text.contains(private),
                "{selector:?} leaked {private}: {text}"
            );
        }
        let message = error["message"].clone();
        assert_eq!(
            baseline.get_or_insert(message.clone()),
            &message,
            "{selector:?}"
        );
    }
    let hold_entry = hold["entries"][0]["id"].to_string();
    for entry in [other_entry.as_str(), hold_entry.as_str(), "999999"] {
        let (code, error) = books.split_failure(&[&[entry][..], &date].concat())?;
        assert_eq!(
            (code, &error["code"]),
            (5, &json!("NOT_FOUND")),
            "{entry} {error}"
        );
        let text = error.to_string();
        assert!(!text.contains("Beta") && !text.contains("777"), "{text}");
    }
    assert_eq!(
        books.in_company("beta", &["txn", "list", "--count"])?["count"],
        1
    );
    Ok(())
}

/// The stored transaction currency, not the book default, sets the decimal scale.
#[test]
fn split_amount_scale_follows_the_stored_transaction_currency() -> TestResult {
    let books = Books::new()?;
    let yen = books.project_in("yen", "JPY")?;
    let dinar = books.project_in("dinar", "BHD")?;
    let jpy = post(
        &books,
        &[
            "-d",
            "Tokyo",
            "--currency",
            "JPY",
            "--debit",
            "5000:500",
            "--credit",
            "1000:500",
        ],
    )?;
    let bhd = post(
        &books,
        &[
            "-d",
            "Manama",
            "--currency",
            "BHD",
            "--debit",
            "5000:2.5",
            "--credit",
            "1000:2.5",
        ],
    )?;
    let jpy_id = jpy["id"].to_string();
    let bhd_id = bhd["id"].to_string();
    let share = |project: &str, amount: &str| json!([{"project":project,"amount":amount}]);
    let rejected = split_shares(&books, &jpy_id, &share(&yen, "1.5"))?;
    assert_validation(&rejected, "decimal places")?;
    let rejected = split_shares(&books, &bhd_id, &share(&dinar, "1.2345"))?;
    assert_validation(&rejected, "decimal places")?;
    // One past i64::MAX minor units only overflows at the BHD scale.
    let rejected = split_shares(&books, &bhd_id, &share(&dinar, "9223372036854775.808"))?;
    assert_validation(&rejected, "too large")?;
    // A value too large for any currency is refused while parsing the input.
    let parsed = split_shares(&books, &bhd_id, &share(&dinar, "99999999999999999999"))?;
    assert_eq!(parsed.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&parsed.stderr).contains("too large"));

    let accepted = data_of(&split_shares(&books, &bhd_id, &share(&dinar, "1.234"))?)?;
    assert_eq!(accepted["distribution"]["splits"][0]["amount_minor"], 1234);
    assert_eq!(accepted["distribution"]["unallocated_minor"], 1266);
    let whole = data_of(&split_shares(&books, &jpy_id, &share(&yen, "500"))?)?;
    assert_eq!(whole["distribution"]["splits"][0]["amount_minor"], 500);
    Ok(())
}

fn split_shares(
    books: &Books,
    transaction: &str,
    shares: &Value,
) -> Result<Output, Box<dyn Error>> {
    let shares = shares.to_string();
    Ok(books
        .command()?
        .args([
            "project",
            "split",
            "--transaction-id",
            transaction,
            "--account",
            "5000",
            "--date",
            "2026-01-03",
            "--splits",
            &shares,
        ])
        .output()?)
}

fn assert_validation(output: &Output, message: &str) -> TestResult {
    let error = error_of(output)?;
    assert_eq!(output.status.code(), Some(3), "{error}");
    assert_eq!(error["code"], "VALIDATION", "{error}");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|text| text.contains(message)),
        "{message}: {error}"
    );
    Ok(())
}

#[test]
fn decimal_shares_must_sum_to_at_most_the_line() -> TestResult {
    let books = Books::new()?;
    let oak = books.project("oak")?;
    let pine = books.project("pine")?;
    let elm = books.project("elm")?;
    let posted = post(
        &books,
        &[
            "-d", "Lumber", "--debit", "5000:100", "--credit", "1000:100",
        ],
    )?;
    let transaction = posted["id"].to_string();
    let shares = |last: &str| {
        json!([
            {"project":oak,"amount":"33.33"},
            {"project":pine,"amount":"33.33"},
            {"project":elm,"amount":last},
        ])
        .to_string()
    };
    let over = shares("33.35");
    let (code, error) = books.split_failure(&[
        "--transaction-id",
        &transaction,
        "--account",
        "5000",
        "--date",
        "2026-01-03",
        "--splits",
        &over,
    ])?;
    assert_eq!((code, &error["code"]), (3, &json!("VALIDATION")), "{error}");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains("may not exceed")),
        "{error}"
    );
    let exact = shares("33.34");
    let split = books.data(&[
        "project",
        "split",
        "--transaction-id",
        &transaction,
        "--account",
        "5000",
        "--date",
        "2026-01-03",
        "--splits",
        &exact,
    ])?;
    assert_eq!(split["distribution"]["unallocated_minor"], 0);
    let amounts = split["distribution"]["splits"]
        .as_array()
        .ok_or("missing splits")?
        .iter()
        .map(|share| share["amount_minor"].as_i64().unwrap_or_default())
        .collect::<Vec<_>>();
    assert_eq!(amounts, vec![3333, 3333, 3334]);
    Ok(())
}

/// Neither a reversed posting nor its reversal can be attributed by account.
#[test]
fn reversed_postings_and_reversals_refuse_selection_by_account() -> TestResult {
    let books = Books::new()?;
    let oak = books.project("oak")?;
    let posted = post(
        &books,
        &[
            "-d",
            "Returned",
            "--reference",
            "RET-1",
            "--debit",
            "5000:20",
            "--credit",
            "1000:20",
        ],
    )?;
    let original = posted["id"].to_string();
    let reversed = books.data(&["txn", "reverse", &original, "--date", "2026-01-04"])?;
    let reversal = reversed["id"]
        .as_i64()
        .ok_or_else(|| format!("missing reversal ID in {reversed}"))?
        .to_string();
    assert_ne!(reversal, original);
    for selector in [
        vec!["--transaction-id", original.as_str()],
        vec!["--reference", "RET-1"],
        vec!["--transaction-id", reversal.as_str()],
    ] {
        let (code, error) = books.split_failure(
            &[
                selector.as_slice(),
                &[
                    "--account",
                    "5000",
                    "--date",
                    "2026-01-05",
                    "--project",
                    &oak,
                ],
            ]
            .concat(),
        )?;
        assert_eq!(
            (code, &error["code"]),
            (3, &json!("VALIDATION")),
            "{selector:?} {error}"
        );
    }
    assert_unattributed(&books, &oak)?;
    Ok(())
}
