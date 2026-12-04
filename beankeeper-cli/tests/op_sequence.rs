//! Replay with `BK_SIM_SEED=42 cargo test -p beankeeper-cli --test op_sequence`.
//! Set `BK_SIM_ROUNDS` to shuffle and run more decks per seed.

#[path = "op_sequence/state.rs"]
mod state;

use std::{
    env,
    error::Error,
    fs,
    num::NonZeroUsize,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use assert_cmd::cargo::CommandCargoExt;
use beankeeper::types::{AccountType, Currency};
use beankeeper_cli::{
    db::{
        self, Actor, CreateAccountParams, Db,
        ids::{ReceiptId, TransactionId},
        proposals::ProposalId,
    },
    identity::{self, Admin, Granted, IssueRequest},
};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tempfile::TempDir;

use state::{PeriodState, Snapshot, assert_healthy};

type TestResult<T> = Result<T, Box<dyn Error>>;

const BOOK: &str = "acme";
const CUTOFF: &str = "2026-01-31";
const OPEN_DATE: &str = "2026-02-01";
const PASSPHRASE: &str = "generated-ledger-test-passphrase";
const CASH: &str = "1000";
const SALES: &str = "4000";
const OTHER_SALES: &str = "4100";

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // SplitMix64 defines these operations modulo 2^64, including for seed zero.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut bits = self.0;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        bits ^ (bits >> 31)
    }
}

#[derive(Clone, Copy, Debug)]
enum Scenario {
    Post,
    ProposeAndApprove,
    Correct(Correction),
    Close,
    Reopen,
    Import,
    Backup,
    Restore,
    ClosedPost,
    DuplicateReference,
    BadAmount,
    ClosedImport,
    ClosedApproval,
}

#[derive(Clone, Copy, Debug)]
enum Correction {
    Reverse,
    Undo,
    Recategorize,
    Bulk,
}

impl Scenario {
    const DECK: [Self; 16] = [
        Self::Post,
        Self::ProposeAndApprove,
        Self::Correct(Correction::Reverse),
        Self::Correct(Correction::Undo),
        Self::Correct(Correction::Recategorize),
        Self::Correct(Correction::Bulk),
        Self::Close,
        Self::Reopen,
        Self::Import,
        Self::Backup,
        Self::Restore,
        Self::ClosedPost,
        Self::DuplicateReference,
        Self::BadAmount,
        Self::ClosedImport,
        Self::ClosedApproval,
    ];
}

struct Checkpoint {
    snapshot: Snapshot,
    period: PeriodState,
}

#[derive(Clone, Copy)]
enum Expected<'a> {
    Written,
    Refused(&'static str),
    Close,
    Reopen,
    Restore(&'a Checkpoint),
    Unchanged,
}

struct Simulation {
    db: Db,
    directory: TempDir,
    path: PathBuf,
    proposer: SecretString,
    bookkeeper: SecretString,
    checkpoint: Option<Checkpoint>,
    trace: Vec<String>,
}

impl Simulation {
    fn new() -> TestResult<Self> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("books.db");
        fs::write(directory.path().join("passphrase"), PASSPHRASE)?;
        let db = Db::open(&path, Some(&SecretString::from(PASSPHRASE)))?;
        let owner = Actor::new("owner".parse()?);
        let book = BOOK.parse()?;
        Granted::<Admin>::with_db(&db, &owner, |grant| {
            db::create_company(grant, &book, &"Generated test book".parse()?, None)
        })?;
        for (code, account_type) in [
            (CASH, AccountType::Asset),
            (SALES, AccountType::Revenue),
            (OTHER_SALES, AccountType::Revenue),
        ] {
            Granted::<Admin>::with_db(&db, &owner, |grant| {
                db::create_account(
                    grant,
                    &CreateAccountParams {
                        company_slug: &book,
                        code,
                        name: code,
                        account_type,
                        default_tax_category: None,
                    },
                )
            })?;
        }
        Granted::<Admin>::with_db(&db, &owner, identity::init_root)?;
        let issue = |name: &str, capabilities: &[String]| {
            Granted::<Admin>::with_db(&db, &owner, |grant| {
                let credential = identity::issue_credential(
                    grant,
                    &IssueRequest {
                        name,
                        capabilities,
                        ttl: Duration::from_hours(1),
                        public_key: None,
                        generate_key: true,
                    },
                )?;
                Ok(credential.token().clone())
            })
        };
        let proposer = issue("proposer", &["ledger/propose".into()])?;
        let bookkeeper = issue("bookkeeper", &["ledger/read".into(), "ledger/post".into()])?;
        Ok(Self {
            directory,
            path,
            db,
            proposer,
            bookkeeper,
            checkpoint: None,
            trace: Vec::new(),
        })
    }

    fn command(&self) -> TestResult<Command> {
        let mut command = Command::cargo_bin("bk")?;
        command
            .arg("--db")
            .arg(&self.path)
            .arg("--passphrase-file")
            .arg(self.directory.path().join("passphrase"))
            .args(["--company", BOOK, "--json"])
            .stdin(Stdio::null());
        for variable in [
            "BK_ACTOR",
            "BK_AGENT_TOKEN",
            "BEANKEEPER_PASSPHRASE_CMD",
            "BEANKEEPER_CURRENCY",
        ] {
            command.env_remove(variable);
        }
        Ok(command)
    }

    fn step(&mut self, args: &[&str], expected: Expected<'_>) -> TestResult<Value> {
        self.trace.push(format!("bk {args:?}"));
        let before_period = PeriodState::read(&self.db)?;
        let before = match expected {
            Expected::Refused(_) | Expected::Restore(_) | Expected::Unchanged => {
                Some(Snapshot::read(&self.db)?)
            }
            _ => None,
        };
        let mut command = self.command()?;
        let credential = match args {
            ["txn", "propose", ..] => Some(&self.proposer),
            ["txn", "approve", ..] => None,
            ["txn", ..] | ["audit", "undo", ..] => Some(&self.bookkeeper),
            _ => None,
        };
        if let Some(token) = credential {
            command.env("BK_AGENT_TOKEN", token.expose_secret());
        }
        let output = command.args(args).output()?;
        let after = PeriodState::read(&self.db)?;
        assert_healthy(&self.db)?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        match expected {
            Expected::Close => {
                assert_eq!(after.cutoff.as_deref(), Some(CUTOFF), "{stderr}");
                before_period.assert_journals_unchanged(&after);
            }
            Expected::Reopen => {
                assert_eq!(after.cutoff, None, "{stderr}");
                before_period.assert_journals_unchanged(&after);
            }
            Expected::Restore(saved) => assert_eq!(after, saved.period, "{stderr}"),
            _ => before_period.assert_lock_unchanged(&after),
        }
        if let Some(before) = before {
            let current = Snapshot::read(&self.db)?;
            match expected {
                Expected::Restore(saved) => saved.snapshot.assert_restored(&current, &before)?,
                _ => before.assert_unchanged(&current),
            }
        }
        if let Expected::Refused(reason) = expected {
            assert_eq!(output.status.code(), Some(3), "{stderr}");
            assert_eq!(output.stdout, [] as [u8; 0]);
            let error: Value = serde_json::from_slice(&output.stderr)?;
            assert_eq!(error["error"]["code"], "VALIDATION", "{stderr}");
            assert!(
                field(&error["error"], "message")?.contains(reason),
                "Expected {reason:?} in {stderr}"
            );
            return Ok(Value::Null);
        }
        assert!(output.status.success(), "{stderr}");
        let response: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(response["ok"], true, "{response}");
        Ok(response["data"].clone())
    }

    fn set_closed(&mut self, closed: bool) -> TestResult<()> {
        let cutoff = PeriodState::read(&self.db)?.cutoff;
        match (closed, cutoff.as_deref()) {
            (true, None) => {
                self.step(&["period", "close", "--through", CUTOFF], Expected::Close)?;
            }
            (false, Some(_)) => {
                self.step(
                    &["period", "reopen", "--reason", "Correct test books"],
                    Expected::Reopen,
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    fn backup(&mut self) -> TestResult<()> {
        let path = self.directory.path().join("checkpoint.bk-backup");
        self.step(
            &["backup", "--force", "--output", path_text(&path)?],
            Expected::Unchanged,
        )?;
        self.checkpoint = Some(Checkpoint {
            snapshot: Snapshot::read(&self.db)?,
            period: PeriodState::read(&self.db)?,
        });
        Ok(())
    }

    fn restore(&mut self, posting: &Posting) -> TestResult<()> {
        if self.checkpoint.is_none() {
            self.backup()?;
        }
        // Require the restore to roll back a real write even when drawn right after backup.
        self.post("post", posting, Expected::Written)?;
        let saved = self.checkpoint.take().ok_or("Missing backup checkpoint")?;
        let path = self.directory.path().join("checkpoint.bk-backup");
        self.step(
            &["restore", "--input", path_text(&path)?],
            Expected::Restore(&saved),
        )?;
        self.checkpoint = Some(saved);
        Ok(())
    }

    fn post(&mut self, verb: &str, posting: &Posting, expected: Expected<'_>) -> TestResult<Value> {
        self.step(
            &[
                "txn",
                verb,
                "-d",
                &posting.description,
                "--reference",
                &posting.reference,
                "--date",
                posting.date,
                "--currency",
                posting.currency.code(),
                "--debit",
                &format!("{CASH}:{}", posting.amount),
                "--credit",
                &format!("{SALES}:{}", posting.amount),
            ],
            expected,
        )
    }

    fn import(&mut self, posting: &Posting, closed: bool) -> TestResult<()> {
        let mut batch = vec![posting.journal(OPEN_DATE, "open")];
        let expected = if closed {
            self.set_closed(true)?;
            // The valid row comes first, so refusal must also roll it back.
            batch.push(posting.journal(CUTOFF, "closed"));
            Expected::Refused("closed period")
        } else {
            batch.push(posting.journal(OPEN_DATE, "second"));
            Expected::Written
        };
        let path = self.directory.path().join("batch.json");
        self.trace.push(format!("Import rows: {}", json!(batch)));
        fs::write(&path, serde_json::to_vec(&batch)?)?;
        let result = self.step(&["txn", "import", "--file", path_text(&path)?], expected)?;
        if !closed {
            assert_eq!(result["imported"], batch.len(), "{result}");
        }
        Ok(())
    }

    fn correct(&mut self, posting: &Posting, correction: Correction) -> TestResult<()> {
        let posted = self.post("post", posting, Expected::Written)?;
        match correction {
            Correction::Reverse => {
                let id: TransactionId = serde_json::from_value(posted["id"].clone())?;
                self.step(
                    &["txn", "reverse", &id.to_string(), "--date", OPEN_DATE],
                    Expected::Written,
                )?;
            }
            Correction::Bulk => {
                let second = Posting {
                    reference: format!("{}-second", posting.reference),
                    ..posting.clone()
                };
                // Both rows have the same description, so one bulk selection moves both.
                self.post("post", &second, Expected::Written)?;
                let result = self.step(
                    &[
                        "txn",
                        "bulk",
                        "recategorize",
                        "--account",
                        SALES,
                        "--to-account",
                        OTHER_SALES,
                        "-d",
                        &posting.description,
                    ],
                    Expected::Written,
                )?;
                assert_eq!(result["changed"], 2, "{result}");
            }
            Correction::Recategorize | Correction::Undo => {
                let result = self.step(
                    &[
                        "txn",
                        "recategorize",
                        "--reference",
                        &posting.reference,
                        "--to-account",
                        OTHER_SALES,
                    ],
                    Expected::Written,
                )?;
                if matches!(correction, Correction::Undo) {
                    let receipt: ReceiptId = serde_json::from_value(result["receipt_id"].clone())?;
                    self.step(&["audit", "undo", &receipt.to_string()], Expected::Written)?;
                }
            }
        }
        Ok(())
    }

    fn propose_and_approve(
        &mut self,
        posting: &mut Posting,
        close_between: bool,
    ) -> TestResult<()> {
        if close_between {
            self.set_closed(false)?;
            posting.date = CUTOFF;
        }
        let proposal = self.post("propose", posting, Expected::Written)?;
        assert_eq!(proposal["status"], "pending");
        let proposal_id: ProposalId = field(&proposal, "id")?.parse()?;
        let approve = ["txn", "approve", proposal_id.as_str()];
        if close_between {
            self.set_closed(true)?;
            self.step(&approve, Expected::Refused("closed period"))?;
            self.set_closed(false)?;
        }
        let result = self.step(&approve, Expected::Written)?;
        assert_eq!(result["status"], "approved");
        Ok(())
    }

    fn run(&mut self, seed: u64, rounds: NonZeroUsize) -> TestResult<()> {
        assert_healthy(&self.db)?;
        let mut rng = Rng(seed);
        for round in 0..rounds.get() {
            let mut deck = Scenario::DECK;
            for end in (1..deck.len()).rev() {
                let index = usize::try_from(rng.next() % u64::try_from(end + 1)?)?;
                deck.swap(index, end);
            }
            for (index, scenario) in deck.into_iter().enumerate() {
                self.trace.push(format!(
                    "Round {} / {:?} ({})",
                    round + 1,
                    scenario,
                    index + 1
                ));
                let amount = rng.next() % 10_000 + 1;
                let reference = format!("sim-{round:05}-{index:02}");
                let posting = Posting {
                    description: reference.clone(),
                    reference,
                    amount: format!("{}.{:02}", amount / 100, amount % 100),
                    currency: if rng.next() & 1 == 0 {
                        Currency::USD
                    } else {
                        Currency::EUR
                    },
                    date: OPEN_DATE,
                };
                self.apply(scenario, posting)?;
            }
        }
        Ok(())
    }

    fn apply(&mut self, scenario: Scenario, mut posting: Posting) -> TestResult<()> {
        match scenario {
            Scenario::Post => {
                self.post("post", &posting, Expected::Written)?;
            }
            Scenario::ProposeAndApprove | Scenario::ClosedApproval => {
                self.propose_and_approve(
                    &mut posting,
                    matches!(scenario, Scenario::ClosedApproval),
                )?;
            }
            Scenario::Correct(correction) => self.correct(&posting, correction)?,
            Scenario::Close => {
                self.set_closed(false)?;
                posting.date = CUTOFF;
                self.post("post", &posting, Expected::Written)?;
                self.set_closed(true)?;
            }
            Scenario::Reopen => {
                self.set_closed(true)?;
                self.set_closed(false)?;
                posting.date = CUTOFF;
                self.post("post", &posting, Expected::Written)?;
            }
            Scenario::Import | Scenario::ClosedImport => {
                self.import(&posting, matches!(scenario, Scenario::ClosedImport))?;
            }
            Scenario::Backup => self.backup()?,
            Scenario::Restore => self.restore(&posting)?,
            Scenario::ClosedPost => {
                self.set_closed(true)?;
                posting.date = CUTOFF;
                self.post("post", &posting, Expected::Refused("closed period"))?;
            }
            Scenario::DuplicateReference => {
                self.post("post", &posting, Expected::Written)?;
                self.post("post", &posting, Expected::Refused("already exists"))?;
            }
            Scenario::BadAmount => {
                posting.amount = "0".into();
                self.post("post", &posting, Expected::Refused("positive"))?;
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Posting {
    reference: String,
    description: String,
    amount: String,
    currency: Currency,
    date: &'static str,
}

impl Posting {
    fn journal(&self, date: &str, suffix: &str) -> Value {
        json!({
            "date": date, "description": self.description, "currency": self.currency.code(),
            "reference": format!("{}-{suffix}", self.reference),
            "entries": [
                {"account_code": CASH, "direction": "debit", "amount": self.amount},
                {"account_code": SALES, "direction": "credit", "amount": self.amount},
            ],
        })
    }
}

fn path_text(path: &Path) -> TestResult<&str> {
    path.to_str()
        .ok_or_else(|| "Expected a UTF-8 fixture path".into())
}

fn field<'a>(value: &'a Value, name: &str) -> TestResult<&'a str> {
    value[name]
        .as_str()
        .ok_or_else(|| format!("Missing string field {name} in {value}").into())
}

#[test]
fn seeded_agent_operations_preserve_the_books() -> TestResult<()> {
    let seeds = match env::var("BK_SIM_SEED") {
        // Seed 6 restores a closed checkpoint after the live book has reopened.
        Err(env::VarError::NotPresent) => vec![0, 6],
        result => vec![result?.parse()?],
    };
    let rounds = match env::var("BK_SIM_ROUNDS") {
        Err(env::VarError::NotPresent) => NonZeroUsize::MIN,
        result => result?.parse()?,
    };
    for seed in seeds {
        let mut simulation = Simulation::new()
            .map_err(|error| format!("Seed {seed}: could not create test ledger: {error}"))?;
        // Preserve the original assertion panic, and print the same trace for I/O errors.
        let outcome = catch_unwind(AssertUnwindSafe(|| simulation.run(seed, rounds)));
        if !matches!(&outcome, Ok(Ok(()))) {
            eprintln!(
                "Replay with BK_SIM_SEED={seed} BK_SIM_ROUNDS={rounds} cargo test -p beankeeper-cli --test op_sequence\n{}",
                simulation.trace.join("\n"),
            );
        }
        match outcome {
            Ok(result) => result?,
            Err(panic) => resume_unwind(panic),
        }
    }
    Ok(())
}
