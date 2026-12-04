//! Integration tests for `bk report aging` (issue #26).
//!
//! Each test builds a fresh ledger in a temp directory, posts charges and
//! settlements to a receivable or payable account, and checks the FIFO and
//! specific-identification aging buckets, unapplied credits and net credits,
//! unmatched links, grouping, `--detail`, as-of reruns and output formats.
//! Amounts in JSON and CSV are minor units (cents).

use std::process::Command;

use assert_cmd::cargo::CommandCargoExt;
use serde_json::Value;
use tempfile::TempDir;

const CO: &str = "acme";
const AS_OF: &str = "2026-06-30";

/// Reference (also used as the description) and optional metadata for a posting.
#[derive(Clone, Copy)]
struct Ref<'a>(&'a str, Option<&'a str>);

struct Ledger {
    _dir: TempDir,
    db: String,
    /// Post and report in 2099 instead of 2026 (same weekdays and day
    /// counts: neither year is a leap year), so that payment links, which
    /// count only from the date they are recorded, apply at the as-of date.
    future: bool,
}

/// The as-of date of a [`Ledger::future`] ledger.
const FUTURE_AS_OF: &str = "2099-06-30";

struct Out {
    ok: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Ledger {
    fn new() -> Self {
        Self::create(false)
    }

    /// A ledger whose `2026-` dates and as-of date are moved to 2099.
    fn future() -> Self {
        Self::create(true)
    }

    /// `date`, moved to 2099 on a future ledger.
    fn date(&self, date: &str) -> String {
        match date.strip_prefix("2026-") {
            Some(rest) if self.future => format!("2099-{rest}"),
            _ => date.to_string(),
        }
    }

    const fn as_of(&self) -> &'static str {
        if self.future { FUTURE_AS_OF } else { AS_OF }
    }

    fn create(future: bool) -> Self {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let db = dir
            .path()
            .join("books.db")
            .to_str()
            .unwrap_or_else(|| panic!("utf-8 path"))
            .to_string();
        let l = Self {
            _dir: dir,
            db,
            future,
        };
        l.ok(&["init"]);
        l.ok(&["company", "create", CO, "Acme Inc"]);
        for (code, name, ty) in [
            ("1000", "Cash", "asset"),
            ("1100", "Accounts Receivable", "asset"),
            ("2000", "Accounts Payable", "liability"),
            ("4000", "Revenue", "revenue"),
            ("5000", "Expenses", "expense"),
        ] {
            l.ok(&[
                "--company",
                CO,
                "account",
                "create",
                code,
                name,
                "--type",
                ty,
            ]);
        }
        l
    }

    fn run(&self, args: &[&str]) -> Out {
        let mut full = vec!["--quiet"];
        full.extend_from_slice(args);
        self.run_loud(&full)
    }

    /// Run without forcing `--quiet` (so warnings reach stderr).
    fn run_loud(&self, args: &[&str]) -> Out {
        let mut cmd = Command::cargo_bin("bk").unwrap_or_else(|e| panic!("bk binary: {e}"));
        cmd.arg("--db").arg(&self.db).args(args);
        let output = cmd.output().unwrap_or_else(|e| panic!("run bk: {e}"));
        Out {
            ok: output.status.success(),
            code: output.status.code(),
            stdout: String::from_utf8(output.stdout).unwrap_or_else(|e| panic!("utf-8: {e}")),
            stderr: String::from_utf8(output.stderr).unwrap_or_else(|e| panic!("utf-8: {e}")),
        }
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.ok, "bk {args:?} failed (exit {:?})", out.code);
        out.stdout
    }

    /// Post a two-line transaction (amounts in major units).
    fn post(&self, date: &str, debit: &str, credit: &str, amount: &str, meta: Option<&str>) {
        let d = format!("{debit}:{amount}");
        let c = format!("{credit}:{amount}");
        let date = self.date(date);
        let mut args = vec![
            "--company",
            CO,
            "txn",
            "post",
            "-d",
            "txn",
            "--date",
            &date,
            "--debit",
            &d,
            "--credit",
            &c,
        ];
        if let Some(m) = meta {
            args.extend(["-m", m]);
        }
        self.ok(&args);
    }

    /// Post a two-line transaction with a reference (also used as the
    /// description) and optional metadata.
    fn post_ref(&self, date: &str, debit: &str, credit: &str, amount: &str, tag: Ref<'_>) {
        let Ref(reference, meta) = tag;
        let d = format!("{debit}:{amount}");
        let c = format!("{credit}:{amount}");
        let date = self.date(date);
        let mut args = vec![
            "--company",
            CO,
            "txn",
            "post",
            "-d",
            reference,
            "-r",
            reference,
            "--date",
            &date,
            "--debit",
            &d,
            "--credit",
            &c,
        ];
        if let Some(m) = meta {
            args.extend(["-m", m]);
        }
        self.ok(&args);
    }

    fn post_ccy(&self, date: &str, debit: &str, credit: &str, amount: &str, ccy: &str) {
        let d = format!("{debit}:{amount}");
        let c = format!("{credit}:{amount}");
        self.ok(&[
            "--company",
            CO,
            "txn",
            "post",
            "-d",
            "txn",
            "--date",
            date,
            "--debit",
            &d,
            "--credit",
            &c,
            "--currency",
            ccy,
        ]);
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut full = vec!["--json", "--company", CO];
        full.extend_from_slice(args);
        let out = self.ok(&full);
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("invalid JSON ({e}): {out}"))
    }

    /// Table or CSV output of `report aging` as of `AS_OF`.
    fn aging_text(&self, format: &str, extra: &[&str]) -> String {
        let mut args = vec![
            "--format",
            format,
            "--company",
            CO,
            "report",
            "aging",
            "--as-of",
            self.as_of(),
        ];
        args.extend_from_slice(extra);
        self.ok(&args)
    }

    fn aging(&self, extra: &[&str]) -> Value {
        let mut args = vec!["report", "aging", "--as-of", self.as_of()];
        args.extend_from_slice(extra);
        self.json(&args)
    }

    /// Balance in the account's normal direction as of `AS_OF`, via `report balance`.
    fn normal_balance(&self, account: &str, asset: bool) -> i64 {
        let v = self.json(&[
            "report",
            "balance",
            "--account",
            account,
            "--to",
            self.as_of(),
        ]);
        let dr = int(&v["data"]["debit_total"]);
        let cr = int(&v["data"]["credit_total"]);
        if asset { dr - cr } else { cr - dr }
    }
}

fn int(v: &Value) -> i64 {
    v.as_i64()
        .unwrap_or_else(|| panic!("expected integer, got {v}"))
}

/// `(reference or transaction id, open_amount)` of a group's open items.
fn open_items(group: &Value) -> Vec<(String, i64)> {
    group["open_items"]
        .as_array()
        .unwrap_or_else(|| panic!("open_items array: {group}"))
        .iter()
        .map(|i| {
            let key = i["reference"]
                .as_str()
                .map_or_else(|| i["transaction_id"].to_string(), str::to_string);
            (key, int(&i["open_amount"]))
        })
        .collect()
}

/// `(link as JSON text, reason)` of each unmatched link.
fn unmatched_reasons(report: &Value) -> Vec<(String, String)> {
    report["data"]["unmatched_links"]
        .as_array()
        .unwrap_or_else(|| panic!("unmatched_links array"))
        .iter()
        .map(|u| {
            (
                u["link"].to_string(),
                u["reason"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

fn bucket_amounts(v: &Value) -> Vec<i64> {
    v.as_array()
        .unwrap_or_else(|| panic!("expected bucket array, got {v}"))
        .iter()
        .map(|b| int(&b["amount"]))
        .collect()
}

fn assert_ties_to_balance(l: &Ledger, report: &Value, account: &str, asset: bool) {
    let totals = &report["data"]["totals"];
    let open = int(&totals["total_open"]);
    let unapplied = int(&totals["unapplied_credit"]);
    let balance = l.normal_balance(account, asset);
    assert_eq!(
        open - unapplied,
        balance,
        "grand total minus unapplied credit must equal the account balance"
    );
    assert_eq!(int(&report["data"]["account_balance"]), balance);
    assert_eq!(bucket_amounts(&totals["buckets"]).iter().sum::<i64>(), open);
}

#[test]
fn receivable_with_partial_payments() {
    let l = Ledger::new();
    l.post("2026-01-01", "1100", "4000", "400", None); // 180 days
    l.post("2026-04-01", "1100", "4000", "300", None); // 90 days
    l.post("2026-06-10", "1100", "4000", "200", None); // 20 days
    l.post("2026-06-30", "1100", "4000", "100", None); // current
    // Settles the 400 charge and 100 of the 300 charge (FIFO).
    l.post("2026-06-15", "1000", "1100", "500", None);
    // After the as-of date: ignored.
    l.post("2026-07-05", "1100", "4000", "999", None);

    let r = l.aging(&["--account", "1100"]);
    assert_eq!(r["data"]["kind"], "receivable");
    let totals = &r["data"]["totals"];
    assert_eq!(
        bucket_amounts(&totals["buckets"]),
        vec![10_000, 20_000, 0, 20_000, 0]
    );
    assert_eq!(int(&totals["total_open"]), 50_000);
    assert_eq!(int(&totals["unapplied_credit"]), 0);
    assert_ties_to_balance(&l, &r, "1100", true);

    let items = r["data"]["groups"][0]["open_items"]
        .as_array()
        .unwrap_or_else(|| panic!("open_items array"));
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["date"], "2026-04-01");
    assert_eq!(int(&items[0]["original_amount"]), 30_000);
    assert_eq!(int(&items[0]["open_amount"]), 20_000);
    assert_eq!(int(&items[0]["age_days"]), 90);
    assert_eq!(items[0]["bucket"], "61-90");
}

#[test]
fn payable_aging() {
    let l = Ledger::new();
    l.post("2026-02-15", "5000", "2000", "250", None); // 135 days -> 90+
    l.post("2026-05-20", "5000", "2000", "80", None); // 41 days -> 31-60
    l.post("2026-06-01", "2000", "1000", "50", None); // pays 50 of the oldest

    let r = l.aging(&["--account", "2000"]);
    assert_eq!(r["data"]["kind"], "payable");
    assert_eq!(
        bucket_amounts(&r["data"]["totals"]["buckets"]),
        vec![0, 0, 8_000, 0, 20_000]
    );
    assert_ties_to_balance(&l, &r, "2000", false);
}

#[test]
fn overpayment_becomes_unapplied_credit() {
    let l = Ledger::new();
    l.post("2026-06-01", "1100", "4000", "100", None);
    l.post("2026-06-05", "1000", "1100", "150", None);

    let r = l.aging(&["--account", "1100"]);
    let totals = &r["data"]["totals"];
    assert_eq!(int(&totals["total_open"]), 0);
    assert_eq!(int(&totals["unapplied_credit"]), 5_000);
    assert_eq!(int(&totals["net"]), -5_000);
    assert_ties_to_balance(&l, &r, "1100", true);

    let table = l.ok(&[
        "--company",
        CO,
        "report",
        "aging",
        "--account",
        "1100",
        "--as-of",
        AS_OF,
    ]);
    assert!(table.contains("Unapplied Credit"), "{table}");
    assert!(table.contains("50.00"), "{table}");
    assert!(table.contains("FIFO"), "{table}");
}

#[test]
fn custom_buckets() {
    let l = Ledger::new();
    l.post("2026-06-20", "1100", "4000", "10", None); // 10 days
    l.post("2026-06-01", "1100", "4000", "20", None); // 29 days
    l.post("2026-05-01", "1100", "4000", "30", None); // 60 days

    let r = l.aging(&["--account", "1100", "--buckets", "15,45"]);
    let labels: Vec<&str> = r["data"]["buckets"]
        .as_array()
        .unwrap_or_else(|| panic!("buckets array"))
        .iter()
        .map(|b| b["label"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(labels, ["Current", "1-15", "16-45", "45+"]);
    assert_eq!(
        bucket_amounts(&r["data"]["totals"]["buckets"]),
        vec![0, 1_000, 2_000, 3_000]
    );

    for bad in ["45,15", "0,30", "x"] {
        let out = l.run(&[
            "--company",
            CO,
            "report",
            "aging",
            "--account",
            "1100",
            "--buckets",
            bad,
        ]);
        assert_eq!(
            out.code,
            Some(3),
            "--buckets {bad} should be a validation error"
        );
    }
}

#[test]
fn group_by_metadata_including_non_json() {
    let l = Ledger::new();
    l.post(
        "2026-03-01",
        "1100",
        "4000",
        "100",
        Some(r#"{"customer":"Globex"}"#),
    );
    l.post(
        "2026-06-01",
        "1100",
        "4000",
        "200",
        Some(r#"{"customer":"Initech"}"#),
    );
    l.post(
        "2026-06-20",
        "1100",
        "4000",
        "40",
        Some(r#"{"customer":7}"#),
    );
    l.post("2026-06-25", "1100", "4000", "70", Some("INV-9 plain text"));
    l.post("2026-06-26", "1100", "4000", "30", None);
    // Initech pays; grouped FIFO applies it to Initech, not Globex's older charge.
    l.post(
        "2026-06-10",
        "1000",
        "1100",
        "200",
        Some(r#"{"customer":"Initech"}"#),
    );

    let r = l.aging(&["--account", "1100", "--group-by-metadata", "customer"]);
    assert_eq!(r["data"]["group_by"], "customer");
    let groups = r["data"]["groups"]
        .as_array()
        .unwrap_or_else(|| panic!("groups array"));
    let find = |name: &str| {
        groups
            .iter()
            .find(|g| g["counterparty"] == name)
            .unwrap_or_else(|| panic!("group {name} missing: {groups:?}"))
    };
    assert_eq!(int(&find("Globex")["total_open"]), 10_000);
    assert_eq!(int(&find("Initech")["total_open"]), 0);
    assert_eq!(int(&find("7")["total_open"]), 4_000);
    assert_eq!(int(&find("(unassigned)")["total_open"]), 10_000);
    assert_eq!(groups.len(), 4);
    assert_ties_to_balance(&l, &r, "1100", true);

    let csv = l.ok(&[
        "--format",
        "csv",
        "--company",
        CO,
        "report",
        "aging",
        "--account",
        "1100",
        "--as-of",
        AS_OF,
        "--group-by-metadata",
        "customer",
    ]);
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(
        lines[0],
        "row_type,account,counterparty,Current,1-30,31-60,61-90,90+,total_open,\
         unapplied_credit,net,allocated_settlements,allocated_amount,linked_settlements,linked_amount,fifo_settlements,fifo_amount"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("counterparty,1100,(unassigned),")),
        "{csv}"
    );
    // A single grouped account has no subtotal row: the total is the subtotal.
    assert!(!lines.iter().any(|l| l.starts_with("account,")), "{csv}");
    assert_eq!(
        lines.last().copied(),
        Some("total,,,0,14000,0,0,10000,24000,0,24000,0,0,0,0,1,20000")
    );
}

#[test]
fn json_shape() {
    let l = Ledger::new();
    l.post("2026-06-01", "1100", "4000", "100", None);

    let r = l.aging(&["--account", "1100"]);
    assert_eq!(r["ok"], true);
    assert_eq!(r["meta"]["command"], "report.aging");
    assert_eq!(r["meta"]["company"], CO);

    let data = &r["data"];
    let accounts = data["accounts"]
        .as_array()
        .unwrap_or_else(|| panic!("accounts"));
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0]["code"], "1100");
    assert_eq!(accounts[0]["type"], "asset");
    assert_eq!(accounts[0]["totals"], data["totals"]);
    assert_eq!(accounts[0]["groups"], data["groups"]);
    assert_eq!(accounts[0]["account_balance"], data["account_balance"]);
    assert_eq!(data["include_children"], false);
    assert_eq!(data["group_across_accounts"], false);
    assert_eq!(data["metadata_filters"], serde_json::json!([]));
    assert_eq!(data["as_of"], AS_OF);
    assert_eq!(data["currency"], "USD");
    assert!(data["group_by"].is_null());
    // Specific identification is the default (issue #386).
    assert_eq!(data["method"], "specific");
    assert_eq!(data["basis"], "specific-then-fifo-by-transaction-date");
    assert_eq!(accounts[0]["matching"], data["matching"]);
    for basis in ["linked", "fifo"] {
        assert!(data["matching"][basis]["settlements"].is_u64(), "{data}");
        assert!(
            data["matching"][basis]["amount_display"].is_string(),
            "{data}"
        );
    }

    let buckets = data["buckets"]
        .as_array()
        .unwrap_or_else(|| panic!("buckets"));
    assert_eq!(buckets.len(), 5);
    assert_eq!(buckets[0]["label"], "Current");
    assert_eq!(int(&buckets[1]["min_days"]), 1);
    assert_eq!(int(&buckets[1]["max_days"]), 30);
    assert!(buckets[4]["max_days"].is_null());

    let groups = data["groups"]
        .as_array()
        .unwrap_or_else(|| panic!("groups"));
    assert_eq!(groups.len(), 1);
    let g = &groups[0];
    assert!(g["counterparty"].is_null());
    for key in [
        "buckets",
        "total_open",
        "unapplied_credit",
        "net",
        "open_items",
    ] {
        assert!(!g[key].is_null(), "group is missing {key}");
    }
    let item = &g["open_items"][0];
    assert_eq!(item["account"], "1100");
    for key in [
        "transaction_id",
        "date",
        "description",
        "age_days",
        "bucket",
        "original_amount",
        "open_amount",
    ] {
        assert!(!item[key].is_null(), "open item is missing {key}");
    }
    assert_eq!(item["bucket"], "1-30");
    for key in ["buckets", "total_open", "unapplied_credit", "net"] {
        assert!(!data["totals"][key].is_null(), "totals missing {key}");
    }
}

#[test]
fn rejects_non_receivable_payable_accounts() {
    let l = Ledger::new();
    let out = l.run(&["--company", CO, "report", "aging", "--account", "4000"]);
    assert_eq!(out.code, Some(3));
    let out = l.run(&["--company", CO, "report", "aging", "--account", "9999"]);
    assert_eq!(out.code, Some(5));
}

#[test]
fn currency_resolution() {
    let l = Ledger::new();
    l.post_ccy("2026-06-01", "1100", "4000", "100", "USD");
    l.post_ccy("2026-06-02", "1100", "4000", "70", "EUR");

    // Two currencies and no --currency: validation error.
    let out = l.run(&["--company", CO, "report", "aging", "--account", "1100"]);
    assert_eq!(out.code, Some(3));

    let r = l.aging(&["--account", "1100", "--currency", "EUR"]);
    assert_eq!(r["data"]["currency"], "EUR");
    assert_eq!(int(&r["data"]["totals"]["total_open"]), 7_000);
}

// ---------------------------------------------------------------------------
// Issue #26 follow-ups: specific identification, credits and reversals, net
// credits, --detail, as-of reruns, payables.
// ---------------------------------------------------------------------------

const GLOBEX: &str = r#"{"customer":"Globex"}"#;
const INITECH: &str = r#"{"customer":"Initech"}"#;

/// `report aging` JSON as of an explicit date.
fn aging_at(l: &Ledger, as_of: &str, extra: &[&str]) -> Value {
    let mut args = vec!["report", "aging", "--as-of", as_of];
    args.extend_from_slice(extra);
    l.json(&args)
}

fn items(pairs: &[(&str, i64)]) -> Vec<(String, i64)> {
    pairs.iter().map(|&(k, v)| (k.to_string(), v)).collect()
}

#[test]
fn specific_short_payment_on_recent_item() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "400", Ref("INV-101", None)); // 180 days
    l.post_ref("2026-06-01", "1100", "4000", "300", Ref("INV-102", None)); // 29 days
    // A short payment on the recent invoice.
    l.post_ref(
        "2026-06-15",
        "1000",
        "1100",
        "100",
        Ref("PAY-1", Some(r#"{"applies_to":"INV-102"}"#)),
    );

    // FIFO ages the oldest invoice down instead.
    let fifo = l.aging(&["--account", "1100", "--method", "fifo"]);
    assert_eq!(fifo["data"]["method"], "fifo");
    assert!(fifo["data"]["link_key"].is_null());
    assert_eq!(
        open_items(&fifo["data"]["groups"][0]),
        items(&[("INV-101", 30_000), ("INV-102", 30_000)])
    );
    assert_eq!(
        bucket_amounts(&fifo["data"]["totals"]["buckets"]),
        vec![0, 30_000, 0, 0, 30_000]
    );

    let r = l.aging(&["--account", "1100", "--method", "specific"]);
    assert_eq!(r["data"]["method"], "specific");
    assert_eq!(r["data"]["link_key"], "applies_to");
    assert_eq!(r["data"]["basis"], "specific-then-fifo-by-transaction-date");
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-101", 40_000), ("INV-102", 20_000)])
    );
    assert_eq!(
        bucket_amounts(&r["data"]["totals"]["buckets"]),
        vec![0, 20_000, 0, 0, 40_000]
    );
    assert_eq!(unmatched_reasons(&r), Vec::<(String, String)>::new());
    assert_ties_to_balance(&l, &r, "1100", true);
}

#[test]
fn specific_link_by_transaction_id_and_custom_link_key() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "400", Ref("INV-101", None));
    l.post_ref("2026-06-01", "1100", "4000", "300", Ref("INV-102", None));
    let before = l.aging(&["--account", "1100"]);
    let id = int(&before["data"]["groups"][0]["open_items"][1]["transaction_id"]);
    let meta = format!(r#"{{"invoice":{id}}}"#);
    l.post_ref(
        "2026-06-15",
        "1000",
        "1100",
        "100",
        Ref("PAY-1", Some(&meta)),
    );

    let r = l.aging(&[
        "--account",
        "1100",
        "--method",
        "specific",
        "--link-key",
        "invoice",
    ]);
    assert_eq!(r["data"]["link_key"], "invoice");
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-101", 40_000), ("INV-102", 20_000)])
    );

    // The default key does not see the `invoice` link: plain FIFO.
    let r = l.aging(&["--account", "1100", "--method", "specific"]);
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-101", 30_000), ("INV-102", 30_000)])
    );

    // Specific is the default, so --link-key alone honours the key.
    let r = l.aging(&["--account", "1100", "--link-key", "invoice"]);
    assert_eq!(r["data"]["method"], "specific");
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-101", 40_000), ("INV-102", 20_000)])
    );

    // --link-key does not apply to --method fifo.
    let out = l.run(&[
        "--company",
        CO,
        "report",
        "aging",
        "--account",
        "1100",
        "--method",
        "fifo",
        "--link-key",
        "invoice",
    ]);
    assert_eq!(out.code, Some(3));
}

#[test]
fn specific_excess_and_unlinked_settlements_fall_back_to_fifo() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "400", Ref("INV-101", None));
    l.post_ref("2026-06-01", "1100", "4000", "300", Ref("INV-102", None));
    // 300 settles INV-102; the 50 excess goes FIFO to INV-101.
    l.post_ref(
        "2026-06-10",
        "1000",
        "1100",
        "350",
        Ref("PAY-1", Some(r#"{"applies_to":"INV-102"}"#)),
    );
    // No link: FIFO.
    l.post_ref("2026-06-20", "1000", "1100", "100", Ref("PAY-2", None));

    let r = l.aging(&["--account", "1100", "--method", "specific"]);
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-101", 25_000)])
    );
    assert_eq!(unmatched_reasons(&r), Vec::<(String, String)>::new());
    assert_ties_to_balance(&l, &r, "1100", true);
}

#[test]
fn specific_invalid_links_warn_and_fall_back_to_fifo() {
    let l = Ledger::new();
    l.post_ref(
        "2026-01-01",
        "1100",
        "4000",
        "400",
        Ref("INV-101", Some(GLOBEX)),
    );
    l.post_ref(
        "2026-06-01",
        "1100",
        "4000",
        "300",
        Ref("INV-201", Some(INITECH)),
    );
    l.post_ref("2026-05-01", "5000", "1000", "10", Ref("EXP-1", None)); // not on AR
    l.post_ref(
        "2026-07-05",
        "1100",
        "4000",
        "50",
        Ref("INV-LATE", Some(GLOBEX)),
    );
    for (date, reference, link) in [
        ("2026-06-10", "PAY-1", r#""INV-999""#),
        ("2026-06-11", "PAY-2", r#""EXP-1""#),
        ("2026-06-12", "PAY-3", r#""INV-201""#),
        ("2026-06-13", "PAY-4", r#""INV-LATE""#),
        ("2026-06-14", "PAY-5", "true"),
        ("2026-06-15", "PAY-6", r#""PAY-1""#),
    ] {
        let meta = format!(r#"{{"customer":"Globex","applies_to":{link}}}"#);
        l.post_ref(date, "1000", "1100", "10", Ref(reference, Some(&meta)));
    }

    let args = [
        "--account",
        "1100",
        "--method",
        "specific",
        "--group-by",
        "customer",
    ];
    let r = l.aging(&args);
    let expected: Vec<(String, String)> = [
        (r#""INV-999""#, "not_found"),
        (r#""EXP-1""#, "not_on_account"),
        (r#""INV-201""#, "other_counterparty"),
        (r#""INV-LATE""#, "after_as_of"),
        ("true", "invalid"),
        (r#""PAY-1""#, "not_a_charge"),
    ]
    .iter()
    .map(|&(a, b)| (a.to_string(), b.to_string()))
    .collect();
    assert_eq!(unmatched_reasons(&r), expected);
    let first = &r["data"]["unmatched_links"][0];
    assert_eq!(first["counterparty"], "Globex");
    assert_eq!(first["fallback"], "fifo");
    assert_eq!(first["settlement_date"], "2026-06-10");
    assert_eq!(int(&first["settlement_amount"]), 1_000);

    // All six payments were applied FIFO within Globex.
    let groups = r["data"]["groups"]
        .as_array()
        .unwrap_or_else(|| panic!("groups"));
    assert_eq!(open_items(&groups[0]), items(&[("INV-101", 34_000)]));
    assert_eq!(open_items(&groups[1]), items(&[("INV-201", 30_000)]));
    assert_ties_to_balance(&l, &r, "1100", true);

    // Table output lists them, and each one is a warning on stderr.
    let mut loud = vec!["--company", CO, "report", "aging", "--as-of", AS_OF];
    loud.extend_from_slice(&args);
    let out = l.run_loud(&loud);
    assert!(out.ok);
    assert!(out.stdout.contains("Unmatched links"), "{}", out.stdout);
    assert_eq!(out.stderr.matches("[warn]").count(), 6, "{}", out.stderr);
    assert!(
        out.stderr.contains(r#"applies_to="INV-999""#),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("applied FIFO"), "{}", out.stderr);
}

#[test]
fn reversal_linked_to_a_charge_cancels_it() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "400", Ref("INV-101", None));
    l.post_ref("2026-06-01", "1100", "4000", "300", Ref("INV-102", None));
    // Credit note reversing INV-102 (debit revenue, credit receivable).
    l.post_ref(
        "2026-06-05",
        "4000",
        "1100",
        "300",
        Ref("CN-1", Some(r#"{"applies_to":"INV-102"}"#)),
    );

    let r = l.aging(&["--account", "1100", "--method", "specific"]);
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-101", 40_000)])
    );
    assert_ties_to_balance(&l, &r, "1100", true);

    // FIFO treats the credit note like a payment on the oldest invoice.
    let r = l.aging(&["--account", "1100", "--method", "fifo"]);
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-101", 10_000), ("INV-102", 30_000)])
    );
}

#[test]
fn refund_of_overpayment_clears_unapplied_credit() {
    let l = Ledger::new();
    l.post_ref("2026-06-01", "1100", "4000", "100", Ref("INV-1", None));
    l.post_ref("2026-06-05", "1000", "1100", "150", Ref("PAY-1", None));

    let r = aging_at(&l, "2026-06-07", &["--account", "1100"]);
    let totals = &r["data"]["totals"];
    assert_eq!(int(&totals["unapplied_credit"]), 5_000);
    assert_eq!(int(&totals["net"]), -5_000);
    assert_eq!(totals["net_credit"], true);

    // Refund paid out to the customer: a debit to AR, i.e. a charge that
    // consumes the unapplied credit.
    l.post_ref("2026-06-10", "1100", "1000", "50", Ref("REFUND-1", None));
    let r = l.aging(&["--account", "1100"]);
    let totals = &r["data"]["totals"];
    assert_eq!(int(&totals["total_open"]), 0);
    assert_eq!(int(&totals["unapplied_credit"]), 0);
    assert_eq!(int(&totals["net"]), 0);
    assert_eq!(totals["net_credit"], false);
    assert_ties_to_balance(&l, &r, "1100", true);
}

#[test]
fn net_credit_account_is_obvious_in_all_formats() {
    let l = Ledger::new();
    l.post("2026-06-01", "1100", "4000", "100", Some(GLOBEX));
    l.post("2026-06-05", "1000", "1100", "250", Some(GLOBEX));
    l.post("2026-06-20", "1100", "4000", "70", Some(INITECH));
    let args = ["--account", "1100", "--group-by-metadata", "customer"];

    let r = l.aging(&args);
    let globex = &r["data"]["groups"][0];
    assert_eq!(globex["counterparty"], "Globex");
    assert_eq!(int(&globex["total_open"]), 0);
    assert_eq!(int(&globex["unapplied_credit"]), 15_000);
    assert_eq!(int(&globex["net"]), -15_000);
    assert_eq!(globex["net_credit"], true);
    assert_eq!(r["data"]["groups"][1]["net_credit"], false);
    let totals = &r["data"]["totals"];
    assert_eq!(int(&totals["net"]), -8_000);
    assert_eq!(totals["net_credit"], true);
    assert_eq!(int(&r["data"]["account_balance"]), -8_000);
    assert_ties_to_balance(&l, &r, "1100", true);

    let csv = l.aging_text("csv", &args);
    let lines: Vec<&str> = csv.lines().collect();
    assert!(
        lines.contains(&"counterparty,1100,Globex,0,0,0,0,0,0,15000,-15000,0,0,0,0,1,10000"),
        "{csv}"
    );
    assert_eq!(
        lines.last().copied(),
        Some("total,,,0,7000,0,0,0,7000,15000,-8000,0,0,0,0,1,10000")
    );

    let table = l.aging_text("table", &args);
    assert!(table.contains("-150.00 CR"), "{table}");
    assert!(table.contains("-80.00 CR"), "{table}");
    assert!(table.contains("net credit"), "{table}");
}

#[test]
fn detail_lists_open_items_in_table_csv_and_json() {
    let l = Ledger::new();
    l.post_ref(
        "2026-01-01",
        "1100",
        "4000",
        "400",
        Ref("INV-101", Some(GLOBEX)),
    );
    l.post_ref(
        "2026-06-01",
        "1100",
        "4000",
        "300",
        Ref("INV-102", Some(GLOBEX)),
    );
    l.post("2026-06-20", "1100", "4000", "70", Some(INITECH)); // no reference
    l.post_ref(
        "2026-06-15",
        "1000",
        "1100",
        "100",
        Ref("PAY-1", Some(GLOBEX)),
    );
    let args = ["--account", "1100", "--group-by", "customer", "--detail"];

    // JSON: open items carry the reference (null when there is none).
    let r = l.aging(&args);
    let globex = &r["data"]["groups"][0];
    assert_eq!(globex["open_items"][0]["reference"], "INV-101");
    let initech = &r["data"]["groups"][1];
    assert!(initech["open_items"][0]["reference"].is_null());
    let id_101 = int(&globex["open_items"][0]["transaction_id"]);
    let id_ini = int(&initech["open_items"][0]["transaction_id"]);

    let table = l.aging_text("table", &args);
    for needle in [
        "Open items -- Globex",
        "Open items -- Initech",
        "Reference",
        "INV-101",
        "INV-102",
        "400.00",
        "300.00",
        "180",
    ] {
        assert!(table.contains(needle), "missing {needle}: {table}");
    }
    let summary = l.aging_text("table", &args[..4]);
    assert!(!summary.contains("Open items"), "{summary}");

    let csv = l.aging_text("csv", &args);
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(
        lines[0],
        "row_type,account,counterparty,transaction_id,date,reference,description,age_days,bucket,\
         original_amount,open_amount,Current,1-30,31-60,61-90,90+,total_open,\
         unapplied_credit,net,allocated_settlements,allocated_amount,linked_settlements,linked_amount,fifo_settlements,fifo_amount,applied"
    );
    // The unlinked PAY-1 went oldest-first to INV-101 (issue #386).
    let pay_1 = int(&globex["open_items"][0]["applied"][0]["settlement_transaction_id"]);
    assert_eq!(globex["open_items"][0]["applied"][0]["by"], "fifo");
    assert_eq!(
        int(&globex["open_items"][0]["applied"][0]["amount"]),
        10_000
    );
    let item_101 = format!(
        "item,1100,Globex,{id_101},2026-01-01,INV-101,INV-101,180,90+,40000,30000,,,,,30000,30000,,,\
         0,0,0,0,1,10000,{pay_1}:10000:fifo"
    );
    let item_ini = format!(
        "item,1100,Initech,{id_ini},2026-06-20,,txn,10,1-30,7000,7000,,7000,,,,7000,,,0,0,0,0,0,0,"
    );
    assert_eq!(lines[1], item_101);
    assert!(lines[2].starts_with("item,1100,Globex,"), "{csv}");
    assert_eq!(
        lines[3],
        "counterparty,1100,Globex,,,,,,,,,0,30000,0,0,30000,60000,0,60000,0,0,0,0,1,10000,"
    );
    assert_eq!(lines[4], item_ini);
    assert_eq!(
        lines[5],
        "counterparty,1100,Initech,,,,,,,,,0,7000,0,0,0,7000,0,7000,0,0,0,0,0,0,"
    );
    assert_eq!(
        lines[6],
        "total,,,,,,,,,,,0,37000,0,0,30000,67000,0,67000,0,0,0,0,1,10000,"
    );
    assert_eq!(lines.len(), 7);
}

#[test]
fn as_of_rerun_ignores_later_payments() {
    let l = Ledger::new();
    l.post_ref("2026-01-15", "1100", "4000", "400", Ref("INV-101", None));
    l.post_ref("2026-03-10", "1100", "4000", "300", Ref("INV-102", None));
    l.post_ref("2026-02-01", "1000", "1100", "100", Ref("PAY-1", None));
    let period_end = "2026-03-31";
    let run = |method: &str| {
        aging_at(
            &l,
            period_end,
            &[
                "--account",
                "1100",
                "--method",
                method,
                "--buckets",
                "30,60",
            ],
        )
    };
    let fifo_before = run("fifo");
    let specific_before = run("specific");
    assert_eq!(int(&fifo_before["data"]["totals"]["total_open"]), 60_000);

    // Later activity: a linked payment, an unlinked payment and a new invoice.
    l.post_ref(
        "2026-04-05",
        "1000",
        "1100",
        "300",
        Ref("PAY-2", Some(r#"{"applies_to":"INV-102"}"#)),
    );
    l.post_ref("2026-05-01", "1000", "1100", "250", Ref("PAY-3", None));
    l.post_ref("2026-04-10", "1100", "4000", "80", Ref("INV-103", None));

    let strip = |mut v: Value| {
        v["meta"] = Value::Null;
        v
    };
    assert_eq!(strip(run("fifo")), strip(fifo_before));
    assert_eq!(strip(run("specific")), strip(specific_before));

    // The current view does reflect the later payments.
    let now = l.aging(&["--account", "1100"]);
    assert_eq!(int(&now["data"]["totals"]["total_open"]), 13_000);
}

#[test]
fn payable_specific_identification() {
    let l = Ledger::new();
    l.post_ref("2026-02-15", "5000", "2000", "250", Ref("BILL-1", None)); // 135 days
    l.post_ref("2026-05-20", "5000", "2000", "80", Ref("BILL-2", None)); // 41 days
    // Debit-side settlements: a payment of BILL-2 and a vendor credit on BILL-1.
    l.post_ref(
        "2026-06-01",
        "2000",
        "1000",
        "80",
        Ref("PAY-1", Some(r#"{"applies_to":"BILL-2"}"#)),
    );
    l.post_ref(
        "2026-06-02",
        "2000",
        "5000",
        "50",
        Ref("VCN-1", Some(r#"{"applies_to":"BILL-1"}"#)),
    );

    let r = l.aging(&["--account", "2000", "--method", "specific"]);
    assert_eq!(r["data"]["kind"], "payable");
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("BILL-1", 20_000)])
    );
    assert_eq!(
        bucket_amounts(&r["data"]["totals"]["buckets"]),
        vec![0, 0, 0, 0, 20_000]
    );
    assert_eq!(unmatched_reasons(&r), Vec::<(String, String)>::new());
    assert_ties_to_balance(&l, &r, "2000", false);

    let fifo = l.aging(&["--account", "2000", "--method", "fifo"]);
    assert_eq!(
        bucket_amounts(&fifo["data"]["totals"]["buckets"]),
        vec![0, 0, 8_000, 0, 12_000]
    );
}

// ---------------------------------------------------------------------------
// Several accounts (issue #29)
// ---------------------------------------------------------------------------

/// A ledger with receivable sub-ledgers 1110 (east) and 1120 (west) under the
/// 1100 control account, holding charges, payments (one linked across
/// accounts), an overpayment and a charge after `AS_OF`.
fn sub_ledgers() -> Ledger {
    sub_ledgers_on(Ledger::new())
}

fn sub_ledgers_on(l: Ledger) -> Ledger {
    for (code, name) in [("1110", "AR East"), ("1120", "AR West")] {
        l.ok(&[
            "--company",
            CO,
            "account",
            "create",
            code,
            name,
            "--type",
            "asset",
        ]);
    }
    l.post_ref(
        "2026-01-10",
        "1100",
        "4000",
        "40",
        Ref("INV-C1", Some(GLOBEX)),
    );
    l.post_ref(
        "2026-02-01",
        "1110",
        "4000",
        "400",
        Ref("INV-E1", Some(GLOBEX)),
    );
    l.post_ref(
        "2026-05-20",
        "1110",
        "4000",
        "300",
        Ref("INV-E2", Some(INITECH)),
    );
    l.post_ref(
        "2026-03-15",
        "1120",
        "4000",
        "250",
        Ref("INV-W1", Some(INITECH)),
    );
    l.post_ref(
        "2026-06-25",
        "1120",
        "4000",
        "80",
        Ref("INV-W2", Some(GLOBEX)),
    );
    // Partial FIFO payment on the east ledger.
    l.post("2026-06-01", "1000", "1110", "150", Some(GLOBEX));
    // A west payment linked to the west invoice.
    l.post(
        "2026-06-10",
        "1000",
        "1120",
        "100",
        Some(r#"{"customer":"Initech","applies_to":"INV-W1"}"#),
    );
    // A west payment linked to an *east* invoice: not honoured.
    l.post(
        "2026-06-12",
        "1000",
        "1120",
        "30",
        Some(r#"{"customer":"Globex","applies_to":"INV-E1"}"#),
    );
    // Overpayment on the control account.
    l.post("2026-06-15", "1000", "1100", "60", Some(GLOBEX));
    // After AS_OF: ignored.
    l.post("2026-07-05", "1000", "1110", "500", Some(GLOBEX));
    l
}

const SUB_LEDGERS: [&str; 3] = ["1100", "1110", "1120"];

fn account_args<'a>(codes: &[&'a str]) -> Vec<&'a str> {
    codes.iter().flat_map(|c| ["--account", c]).collect()
}

fn totals_tuple(v: &Value) -> (Vec<i64>, i64, i64, i64) {
    (
        bucket_amounts(&v["buckets"]),
        int(&v["total_open"]),
        int(&v["unapplied_credit"]),
        int(&v["net"]),
    )
}

/// Element-wise sum of single-account totals.
fn summed(single: &[(Vec<i64>, i64, i64, i64)]) -> (Vec<i64>, i64, i64, i64) {
    let n = single.first().map_or(0, |s| s.0.len());
    let mut buckets = vec![0; n];
    let (mut open, mut unapplied, mut net) = (0, 0, 0);
    for (b, o, u, t) in single {
        for (acc, v) in buckets.iter_mut().zip(b) {
            *acc += v;
        }
        open += o;
        unapplied += u;
        net += t;
    }
    (buckets, open, unapplied, net)
}

#[test]
fn multi_account_totals_equal_sum_of_single_runs() {
    let l = sub_ledgers();
    let variants: [(&str, &[&str]); 6] = [
        (AS_OF, &[]),
        (AS_OF, &["--method", "specific"]),
        (AS_OF, &["--group-by", "customer"]),
        (
            AS_OF,
            &["--group-by", "customer", "--method", "specific", "--detail"],
        ),
        ("2026-03-31", &[]),
        (
            "2026-03-31",
            &["--group-by", "customer", "--group-across-accounts"],
        ),
    ];
    for (as_of, extra) in variants {
        let mut args = account_args(&SUB_LEDGERS);
        args.extend_from_slice(extra);
        let combined = aging_at(&l, as_of, &args);
        let data = &combined["data"];

        let mut singles = Vec::new();
        let mut balance = 0;
        for (i, code) in SUB_LEDGERS.iter().enumerate() {
            let mut one = vec!["--account", code];
            one.extend_from_slice(extra);
            let single = aging_at(&l, as_of, &one);
            singles.push(totals_tuple(&single["data"]["totals"]));
            balance += int(&single["data"]["account_balance"]);
            // Each section equals the single-account run.
            let section = &data["accounts"][i];
            assert_eq!(section["code"], *code, "{extra:?}");
            assert_eq!(
                section["totals"], single["data"]["totals"],
                "{extra:?} {code}"
            );
            assert_eq!(
                section["groups"], single["data"]["groups"],
                "{extra:?} {code}"
            );
            assert_eq!(
                section["unmatched_links"].as_array().map(Vec::len),
                single["data"]["unmatched_links"].as_array().map(Vec::len),
                "{extra:?} {code}"
            );
        }
        assert_eq!(totals_tuple(&data["totals"]), summed(&singles), "{extra:?}");
        assert_eq!(int(&data["account_balance"]), balance, "{extra:?}");

        // The combined groups add up to the same totals.
        let groups = data["groups"]
            .as_array()
            .unwrap_or_else(|| panic!("groups"));
        let open: i64 = groups.iter().map(|g| int(&g["total_open"])).sum();
        assert_eq!(open, int(&data["totals"]["total_open"]), "{extra:?}");
    }
}

#[test]
fn multi_account_ties_to_balances_and_ignores_later_entries() {
    let l = sub_ledgers();
    let r = l.aging(&account_args(&SUB_LEDGERS));
    let balance: i64 = SUB_LEDGERS.iter().map(|c| l.normal_balance(c, true)).sum();
    let totals = &r["data"]["totals"];
    assert_eq!(
        int(&totals["total_open"]) - int(&totals["unapplied_credit"]),
        balance
    );
    assert_eq!(int(&r["data"]["account_balance"]), balance);
    // East: 400 + 300 - 150 (the 500 payment is after AS_OF).
    assert_eq!(
        int(&r["data"]["accounts"][1]["totals"]["total_open"]),
        55_000
    );
}

#[test]
fn include_children_rolls_up_by_code_prefix() {
    let l = sub_ledgers();
    let rollup = l.aging(&["--account", "1100", "--include-children"]);
    let codes: Vec<&str> = rollup["data"]["accounts"]
        .as_array()
        .unwrap_or_else(|| panic!("accounts"))
        .iter()
        .map(|a| a["code"].as_str().unwrap_or_default())
        .collect();
    // 1100 -> prefix "11": never 1000 (cash) or 2000.
    assert_eq!(codes, SUB_LEDGERS);
    assert_eq!(rollup["data"]["include_children"], true);
    let explicit = l.aging(&account_args(&SUB_LEDGERS));
    assert_eq!(rollup["data"]["totals"], explicit["data"]["totals"]);
    assert_eq!(rollup["data"]["groups"], explicit["data"]["groups"]);

    // A leaf with --include-children is just itself; duplicates collapse.
    let leaf = l.aging(&[
        "--account",
        "1110",
        "--account",
        "1110",
        "--include-children",
    ]);
    assert_eq!(leaf["data"]["accounts"].as_array().map(Vec::len), Some(1));
}

#[test]
fn mixing_receivables_and_payables_is_rejected() {
    let l = sub_ledgers();
    let out = l.run(&[
        "--company",
        CO,
        "report",
        "aging",
        "--account",
        "1110",
        "--account",
        "2000",
    ]);
    assert!(!out.ok);
    assert!(
        out.stderr
            .contains("cannot age asset account 1110 and liability account 2000"),
        "{}",
        out.stderr
    );
    // A non-AR/AP account is rejected even when other accounts are valid.
    let out = l.run(&[
        "--company",
        CO,
        "report",
        "aging",
        "--account",
        "1110",
        "--account",
        "4000",
    ]);
    assert!(!out.ok);
    assert!(out.stderr.contains("revenue account"), "{}", out.stderr);
    // An unknown account is not found.
    let out = l.run(&["--company", CO, "report", "aging", "--account", "1999"]);
    assert!(!out.ok);
    assert!(out.stderr.contains("not found"), "{}", out.stderr);
}

#[test]
fn specific_links_resolve_within_one_account() {
    let l = sub_ledgers();
    let mut args = account_args(&SUB_LEDGERS);
    args.extend(["--method", "specific"]);
    let r = l.aging(&args);
    let links = r["data"]["unmatched_links"]
        .as_array()
        .unwrap_or_else(|| panic!("links"));
    assert_eq!(links.len(), 1, "{links:?}");
    assert_eq!(links[0]["account"], "1120");
    assert_eq!(links[0]["link"], "INV-E1");
    assert_eq!(links[0]["reason"], "other_account");
    // The east invoice keeps its FIFO-settled amount: only the east payment
    // touched it.
    let east = &r["data"]["accounts"][1]["groups"][0]["open_items"];
    assert_eq!(
        open_items_of(east),
        items(&[("INV-E1", 25_000), ("INV-E2", 30_000)])
    );
    // The linked west payment settled its own invoice; the unhonoured one
    // went FIFO on the west ledger (oldest first: INV-W1).
    let west = &r["data"]["accounts"][2]["groups"][0]["open_items"];
    assert_eq!(
        open_items_of(west),
        items(&[("INV-W1", 12_000), ("INV-W2", 8_000)])
    );

    // Alone, the same link is "not on this account".
    let single = l.aging(&["--account", "1120", "--method", "specific"]);
    assert_eq!(
        single["data"]["unmatched_links"][0]["reason"],
        "not_on_account"
    );
}

fn open_items_of(items: &Value) -> Vec<(String, i64)> {
    open_items(&serde_json::json!({ "open_items": items }))
}

#[test]
fn grouping_within_and_across_accounts_in_csv() {
    let l = sub_ledgers();
    let mut args = account_args(&["1110", "1120"]);
    args.extend(["--group-by", "customer"]);
    let csv = l.aging_text("csv", &args);
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(
        lines,
        [
            "row_type,account,counterparty,Current,1-30,31-60,61-90,90+,total_open,\
             unapplied_credit,net,allocated_settlements,allocated_amount,linked_settlements,linked_amount,fifo_settlements,fifo_amount",
            "counterparty,1110,Globex,0,0,0,0,25000,25000,0,25000,0,0,0,0,1,15000",
            "counterparty,1110,Initech,0,0,30000,0,0,30000,0,30000,0,0,0,0,0,0",
            "account,1110,,0,0,30000,0,25000,55000,0,55000,0,0,0,0,1,15000",
            // The west Globex payment predates INV-W2: it was unapplied
            // credit until INV-W2 consumed it (oldest-first, so FIFO).
            "counterparty,1120,Globex,0,5000,0,0,0,5000,0,5000,0,0,0,0,1,3000",
            "counterparty,1120,Initech,0,0,0,0,15000,15000,0,15000,0,0,1,10000,0,0",
            "account,1120,,0,5000,0,0,15000,20000,0,20000,0,0,1,10000,1,3000",
            "total,,,0,5000,30000,0,40000,75000,0,75000,0,0,1,10000,2,18000",
        ],
        "{csv}"
    );

    args.push("--group-across-accounts");
    let csv = l.aging_text("csv", &args);
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(
        lines[1..],
        [
            "counterparty,,Globex,0,5000,0,0,25000,30000,0,30000,0,0,0,0,2,18000",
            "counterparty,,Initech,0,0,30000,0,15000,45000,0,45000,0,0,1,10000,0,0",
            "account,1110,,0,0,30000,0,25000,55000,0,55000,0,0,0,0,1,15000",
            "account,1120,,0,5000,0,0,15000,20000,0,20000,0,0,1,10000,1,3000",
            "total,,,0,5000,30000,0,40000,75000,0,75000,0,0,1,10000,2,18000",
        ],
        "{csv}"
    );

    // --group-across-accounts needs --group-by.
    let out = l.run(&[
        "--company",
        CO,
        "report",
        "aging",
        "--account",
        "1110",
        "--group-across-accounts",
    ]);
    assert!(!out.ok);
}

#[test]
fn multi_account_detail_names_the_account() {
    let l = sub_ledgers();
    let mut args = account_args(&["1110", "1120"]);
    args.extend(["--group-by", "customer", "--detail"]);
    let table = l.aging_text("table", &args);
    for needle in [
        "Receivables Aging -- 2 accounts (1110, 1120)",
        "Open items -- 1110 / Globex",
        "Open items -- 1120 / Initech",
        "Subtotal",
        "Combined balance of 2 accounts",
    ] {
        assert!(table.contains(needle), "missing {needle}: {table}");
    }
    let csv = l.aging_text("csv", &args);
    assert!(
        csv.lines()
            .any(|l| l.starts_with("item,1120,Initech,") && l.contains(",INV-W1,")),
        "{csv}"
    );
    // JSON items name their account in both views.
    let r = l.aging(&args);
    assert_eq!(
        r["data"]["accounts"][1]["groups"][1]["open_items"][0]["account"],
        "1120"
    );
    let combined_initech = &r["data"]["groups"][1];
    assert_eq!(combined_initech["counterparty"], "Initech");
    let accounts: Vec<&str> = combined_initech["open_items"]
        .as_array()
        .unwrap_or_else(|| panic!("items"))
        .iter()
        .map(|i| i["account"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(accounts, ["1120", "1110"]);
}

// ---------------------------------------------------------------------------
// Metadata filter (issue #30)
// ---------------------------------------------------------------------------

#[test]
fn filter_shows_disputed_items_at_original_age_net_of_payments() {
    let l = Ledger::new();
    let disputed = r#"{"customer":"Globex","status":"disputed"}"#;
    l.post_ref(
        "2026-01-01",
        "1100",
        "4000",
        "400",
        Ref("INV-1", Some(disputed)),
    ); // 180 days
    l.post_ref(
        "2026-05-15",
        "1100",
        "4000",
        "300",
        Ref("INV-2", Some(GLOBEX)),
    ); // 46 days
    l.post_ref(
        "2026-06-20",
        "1100",
        "4000",
        "200",
        Ref("INV-3", Some(disputed)),
    ); // 10 days
    // Payments carry no status: they still settle the disputed charges.
    l.post(
        "2026-06-22",
        "1000",
        "1100",
        "150",
        Some(r#"{"customer":"Globex","applies_to":"INV-3"}"#),
    );
    l.post("2026-06-25", "1000", "1100", "50", Some(GLOBEX));

    let fifo = l.aging(&[
        "--account",
        "1100",
        "--method",
        "fifo",
        "--filter-metadata",
        "status=disputed",
    ]);
    let data = &fifo["data"];
    assert_eq!(
        data["metadata_filters"],
        serde_json::json!([{"key": "status", "value": "disputed"}])
    );
    // FIFO: 200 paid against INV-1 (the oldest); INV-3 untouched.
    assert_eq!(
        open_items(&data["groups"][0]),
        items(&[("INV-1", 20_000), ("INV-3", 20_000)])
    );
    let item = &data["groups"][0]["open_items"][0];
    assert_eq!(int(&item["age_days"]), 180);
    assert_eq!(item["bucket"], "90+");
    assert_eq!(int(&data["totals"]["total_open"]), 40_000);
    assert_eq!(int(&data["totals"]["unapplied_credit"]), 0);
    // The account balance is unfiltered.
    assert_eq!(int(&data["account_balance"]), 70_000);

    // Specific: the linked payment settles INV-3, the rest goes FIFO to INV-1.
    let specific = l.aging(&[
        "--account",
        "1100",
        "--method",
        "specific",
        "--filter-metadata",
        "status=disputed",
    ]);
    assert_eq!(
        open_items(&specific["data"]["groups"][0]),
        items(&[("INV-1", 35_000), ("INV-3", 5_000)])
    );

    // Filters are AND-ed; nothing matches -> no groups, zero totals.
    let none = l.aging(&[
        "--account",
        "1100",
        "--filter-metadata",
        "status=disputed",
        "--filter-metadata",
        "customer=Initech",
    ]);
    assert_eq!(none["data"]["groups"].as_array().map(Vec::len), Some(0));
    assert_eq!(int(&none["data"]["totals"]["total_open"]), 0);

    let table = l.aging_text(
        "table",
        &["--account", "1100", "--filter-metadata", "status=disputed"],
    );
    assert!(
        table.contains("Metadata filter: status=disputed"),
        "{table}"
    );
    assert!(
        table.contains("Account balance (unfiltered): 700.00"),
        "{table}"
    );

    let bad = l.run(&[
        "--company",
        CO,
        "report",
        "aging",
        "--account",
        "1100",
        "--filter-metadata",
        "status",
    ]);
    assert!(!bad.ok);
    assert!(bad.stderr.contains("expected KEY=VALUE"), "{}", bad.stderr);
}

#[test]
fn integer_links_prefer_a_reference_anywhere_in_the_company() {
    let l = Ledger::new();
    // Transactions 1 and 2 are invoices; an expense elsewhere has the
    // reference "2". The link "2" names that expense, never invoice 2.
    l.post_ref("2026-01-01", "1100", "4000", "100", Ref("INV-A", None));
    l.post_ref("2026-02-01", "1100", "4000", "100", Ref("INV-B", None));
    l.post_ref("2026-02-05", "5000", "1000", "7", Ref("2", None));
    l.post_ref(
        "2026-03-01",
        "1000",
        "1100",
        "100",
        Ref("PAY-1", Some(r#"{"applies_to":"2"}"#)),
    );
    let r = l.aging(&["--account", "1100", "--method", "specific"]);
    // The broken link falls back to FIFO and clears the older invoice.
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-B", 10_000)])
    );
    let u = &r["data"]["unmatched_links"][0];
    assert_eq!(u["reason"], "not_on_account");
    assert_eq!(u["resolved"]["reference"], "2");
    assert_eq!(u["resolved"]["resolved_by"], "reference");
    assert_eq!(u["resolved"]["date"], "2026-02-05");
    assert_eq!(int(&u["resolved"]["amount"]), 700);
    assert_eq!(u["resolved"]["currency"], "USD");
    assert_ties_to_balance(&l, &r, "1100", true);
}

#[test]
fn unmatched_links_name_the_transaction_they_resolved_to() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "100", Ref("INV-A", None));
    l.post_ref("2026-07-05", "1100", "4000", "50", Ref("INV-LATE", None));
    l.post_ref(
        "2026-03-01",
        "1000",
        "1100",
        "10",
        Ref("PAY-1", Some(r#"{"applies_to":"INV-LATE"}"#)),
    );
    // Transaction 3 is PAY-1: "3" falls back to it, "#3" is only a reference.
    l.post_ref(
        "2026-03-02",
        "1000",
        "1100",
        "10",
        Ref("PAY-2", Some(r##"{"applies_to":["3","#3","txn:1"]}"##)),
    );
    let r = l.aging(&["--account", "1100", "--method", "specific"]);
    let reasons: Vec<(String, String, Value)> = r["data"]["unmatched_links"]
        .as_array()
        .unwrap_or_else(|| panic!("unmatched"))
        .iter()
        .map(|u| {
            (
                u["link"].to_string(),
                u["reason"].as_str().unwrap_or_default().to_string(),
                u["resolved"]["resolved_by"].clone(),
            )
        })
        .collect();
    assert_eq!(
        reasons,
        vec![
            (
                r#""INV-LATE""#.to_string(),
                "after_as_of".to_string(),
                Value::from("reference")
            ),
            (
                r#""3""#.to_string(),
                "not_a_charge".to_string(),
                Value::from("integer_fallback")
            ),
            (
                r##""#3""##.to_string(),
                "not_found".to_string(),
                Value::Null
            ),
        ]
    );
    let fallback = &r["data"]["unmatched_links"][1]["resolved"];
    assert_eq!(int(&fallback["transaction_id"]), 3);
    assert_eq!(fallback["reference"], "PAY-1");
    // "txn:1" applied PAY-2 to INV-A and PAY-1 went FIFO there too.
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-A", 8_000)])
    );

    let mut loud = vec!["--company", CO, "report", "aging", "--as-of", AS_OF];
    loud.extend_from_slice(&["--account", "1100", "--method", "specific"]);
    let out = l.run_loud(&loud);
    assert!(out.ok);
    assert!(
        out.stderr.contains(
            "resolved to transaction #3 (by integer fallback; reference PAY-1, 2026-03-01, \
             10.00 USD), but that transaction is not a charge on this account"
        ),
        "{}",
        out.stderr
    );
}

#[test]
fn posting_a_link_reports_what_it_resolves_to() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "100", Ref("INV-A", None));
    let post = |reference: &str, link: &str| {
        let meta = format!("applies_to={link}");
        l.run_loud(&[
            "--company",
            CO,
            "txn",
            "post",
            "-d",
            reference,
            "-r",
            reference,
            "--date",
            "2026-02-01",
            "--debit",
            "1000:10",
            "--credit",
            "1100:10",
            "--meta",
            &meta,
        ])
    };
    let out = post("PAY-1", "INV-A");
    assert!(out.ok, "{}", out.stderr);
    assert!(
        out.stderr.contains(
            r#"[note] applies_to "INV-A" -> transaction #1 (by reference; reference INV-A"#
        ),
        "{}",
        out.stderr
    );
    let out = post("PAY-2", "1");
    assert!(out.ok, "{}", out.stderr);
    assert!(out.stderr.contains("by integer fallback"), "{}", out.stderr);
    assert!(out.stderr.contains(r#"write "txn:1""#), "{}", out.stderr);
    let out = post("PAY-3", "#1");
    assert!(out.ok, "{}", out.stderr);
    assert!(
        out.stderr
            .contains(r##"[warn] applies_to "#1" matches no transaction yet"##),
        "{}",
        out.stderr
    );
    let out = post("PAY-4", "txn:01");
    assert!(out.ok, "{}", out.stderr);
    assert!(out.stderr.contains("is invalid"), "{}", out.stderr);
    // Retrying the same journal writes nothing and omits settlement advice.
    let skipped = l.json(&[
        "txn",
        "post",
        "-d",
        "PAY-1",
        "-r",
        "PAY-1",
        "--on-conflict",
        "skip",
        "--date",
        "2026-02-01",
        "--debit",
        "1000:10",
        "--credit",
        "1100:10",
        "--meta",
        "applies_to=INV-A",
    ]);
    assert_eq!(skipped["data"]["skipped"], true);
    assert!(skipped["data"].get("settlement_link").is_none());
}

const RESERVED_ERROR: &str = "starts with the reserved prefix 'txn:', which settlement links \
     use for transaction IDs; choose a reference that does not start with 'txn:'";

impl Ledger {
    /// `txn post --json` with a reference and optional metadata; the result.
    fn post_json(&self, date: &str, accounts: (&str, &str), amount: &str, tag: Ref<'_>) -> Value {
        let Ref(reference, meta) = tag;
        let d = format!("{}:{amount}", accounts.0);
        let c = format!("{}:{amount}", accounts.1);
        let mut args = vec![
            "txn", "post", "-d", reference, "-r", reference, "--date", date, "--debit", &d,
            "--credit", &c,
        ];
        if let Some(m) = meta {
            args.extend(["-m", m]);
        }
        self.json(&args)
    }

    /// A file next to the ledger.
    fn file(&self, name: &str, content: &str) -> String {
        let path = std::path::Path::new(&self.db).with_file_name(name);
        std::fs::write(&path, content).unwrap_or_else(|e| panic!("write {name}: {e}"));
        path.to_str()
            .unwrap_or_else(|| panic!("utf-8 path"))
            .to_string()
    }

    /// Insert a posted transaction with a reference created before `txn:`
    /// was reserved, bypassing today's posting checks.
    fn insert_legacy(&self, date: &str, accounts: (&str, &str), minor: i64, reference: &str) {
        let conn = rusqlite::Connection::open(&self.db).unwrap_or_else(|e| panic!("open: {e}"));
        conn.execute(
            "INSERT INTO transactions (company_slug, description, currency, date, reference) \
             VALUES (?1, ?2, 'USD', ?3, ?2)",
            rusqlite::params![CO, reference, date],
        )
        .unwrap_or_else(|e| panic!("legacy transaction: {e}"));
        let id = conn.last_insert_rowid();
        for (account, direction) in [(accounts.0, "debit"), (accounts.1, "credit")] {
            conn.execute(
                "INSERT INTO entries (transaction_id, account_code, company_slug, direction, \
                 amount, status) VALUES (?1, ?2, ?3, ?4, ?5, 'uncleared')",
                rusqlite::params![id, account, CO, direction, minor],
            )
            .unwrap_or_else(|e| panic!("legacy entry: {e}"));
        }
    }

    fn transaction_count(&self) -> i64 {
        int(&self.json(&["txn", "list", "--count"])["data"]["count"])
    }
}

#[test]
fn new_references_may_not_start_with_the_reserved_txn_prefix() {
    let l = Ledger::new();
    for reference in ["txn:5", " TXN:INV-5", "Txn:"] {
        let out = l.run(&[
            "--json",
            "--company",
            CO,
            "txn",
            "post",
            "-d",
            "x",
            "-r",
            reference,
            "--date",
            "2026-01-01",
            "--debit",
            "1100:1",
            "--credit",
            "4000:1",
        ]);
        assert!(!out.ok, "{reference:?} was accepted");
        assert!(out.stderr.contains("VALIDATION"), "{}", out.stderr);
        assert!(out.stderr.contains(RESERVED_ERROR), "{}", out.stderr);
    }
    // JSON and CSV imports refuse it before writing anything, dry run or not.
    let json = l.file(
        "batch.json",
        r#"[{"date":"2026-01-01","description":"x","reference":"tXn:9",
            "entries":[{"account_code":"1100","direction":"debit","amount":"1"},
                       {"account_code":"4000","direction":"credit","amount":"1"}]}]"#,
    );
    let csv = l.file(
        "bank.csv",
        "date,description,amount,reference\n2026-01-01,x,1.00,txn:3\n",
    );
    for args in [
        vec!["txn", "import", "--file", json.as_str()],
        vec!["txn", "import", "--file", json.as_str(), "--dry-run"],
        vec![
            "txn",
            "import",
            "--file",
            csv.as_str(),
            "--account",
            "1000",
            "--suspense",
            "5000",
        ],
    ] {
        let mut full = vec!["--json", "--company", CO];
        full.extend_from_slice(&args);
        let out = l.run(&full);
        assert!(!out.ok, "{args:?} was accepted");
        assert!(out.stderr.contains(RESERVED_ERROR), "{}", out.stderr);
    }
    // A reference that merely contains the prefix is fine.
    l.post_ref("2026-01-01", "1100", "4000", "1", Ref("INV-txn:5", None));
    assert_eq!(l.transaction_count(), 1);
}

#[test]
fn a_stored_txn_reference_wins_and_unknown_reserved_targets_alone_are_invalid() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "100", Ref("INV-A", None)); // 1
    l.post_ref("2026-01-02", "1100", "4000", "100", Ref("INV-B", None)); // 2
    // References stored before the prefix was reserved.
    l.insert_legacy("2026-01-03", ("1100", "4000"), 5_000, "txn:1"); // 3
    l.insert_legacy("2026-01-04", ("1100", "4000"), 3_000, "TXN:INV-5"); // 4
    // "txn:1" is the stored reference of transaction 3, not transaction 1.
    let pay = l.post_json(
        "2026-02-01",
        ("1000", "1100"),
        "50",
        Ref("PAY-1", Some(r#"{"applies_to":"txn:1"}"#)),
    );
    let resolved = &pay["data"]["settlement_link"]["targets"][0]["resolved"];
    assert_eq!(resolved["resolved_by"], "reference");
    assert_eq!(int(&resolved["transaction_id"]), 3);
    assert_eq!(resolved["reference"], "txn:1");
    l.post_ref(
        "2026-02-02",
        "1000",
        "1100",
        "130",
        Ref("PAY-2", Some(r#"{"applies_to":["INV-B","TXN:INV-5"]}"#)),
    );
    // An unknown reserved string is invalid on its own; INV-A still applies.
    let pay = l.post_json(
        "2026-02-03",
        ("1000", "1100"),
        "10",
        Ref("PAY-3", Some(r#"{"applies_to":["INV-A","txn:INV-6"]}"#)),
    );
    let note = &pay["data"]["settlement_link"];
    assert_eq!(note["targets"][0]["resolved"]["reference"], "INV-A");
    assert_eq!(note["targets"][1]["resolved"], Value::Null);
    let warning = note["warnings"][0].as_str().unwrap_or_default();
    assert!(warning.contains(r#""txn:INV-6" is invalid"#), "{warning}");

    let r = l.aging(&["--account", "1100", "--method", "specific"]);
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-A", 9_000)])
    );
    let unmatched = r["data"]["unmatched_links"]
        .as_array()
        .unwrap_or_else(|| panic!("unmatched"));
    assert_eq!(unmatched.len(), 1, "{unmatched:?}");
    assert_eq!(unmatched[0]["link"], "txn:INV-6");
    assert_eq!(unmatched[0]["reason"], "invalid");
    assert_ties_to_balance(&l, &r, "1100", true);
}

#[test]
fn zero_padded_links_never_fall_back_to_a_transaction_id() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "100", Ref("INV-A", None)); // 1
    l.post_ref("2026-02-01", "1100", "4000", "100", Ref("INV-B", None)); // 2
    let pay = l.post_json(
        "2026-03-01",
        ("1000", "1100"),
        "100",
        Ref("PAY-1", Some(r#"{"applies_to":"02"}"#)),
    );
    let note = &pay["data"]["settlement_link"];
    assert_eq!(note["targets"][0]["resolved"], Value::Null);
    let warning = note["warnings"][0].as_str().unwrap_or_default();
    assert!(warning.contains("matches no transaction yet"), "{warning}");
    let r = l.aging(&["--account", "1100", "--method", "specific"]);
    // The payment goes FIFO to INV-A instead of being applied to transaction 2.
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-B", 10_000)])
    );
    let u = &r["data"]["unmatched_links"][0];
    assert_eq!(u["link"], "02");
    assert_eq!(u["reason"], "not_found");
    assert_eq!(u["resolved"], Value::Null);
}

#[test]
fn dry_run_import_names_batch_rows_instead_of_rolled_back_ids() {
    let l = Ledger::new();
    let batch = l.file(
        "batch.json",
        r#"[
          {"date":"2026-04-02","description":"pay","reference":"PAY-9",
           "metadata":{"applies_to":"INV-9"},
           "entries":[{"account_code":"1000","direction":"debit","amount":"25"},
                      {"account_code":"1100","direction":"credit","amount":"25"}]},
          {"date":"2026-04-01","description":"invoice","reference":"INV-9",
           "entries":[{"account_code":"1100","direction":"debit","amount":"25"},
                      {"account_code":"4000","direction":"credit","amount":"25"}]},
          {"date":"2026-04-03","description":"fallback","reference":"PAY-10",
           "metadata":{"applies_to":"2"},
           "entries":[{"account_code":"1000","direction":"debit","amount":"5"},
                      {"account_code":"1100","direction":"credit","amount":"5"}]}
        ]"#,
    );
    let preview = l.json(&["txn", "import", "--file", &batch, "--dry-run"]);
    let rows = &preview["data"]["transactions"];
    assert_eq!(
        rows[0]["settlement_link"]["targets"][0]["resolved"],
        serde_json::json!({"batch_row": 2, "reference": "INV-9", "resolved_by": "reference"})
    );
    assert_eq!(
        rows[0]["settlement_link"]["warnings"],
        serde_json::json!([])
    );
    let fallback = &rows[2]["settlement_link"];
    assert_eq!(
        fallback["targets"][0]["resolved"],
        serde_json::json!({"batch_row": 2, "reference": "INV-9", "resolved_by": "integer_fallback"})
    );
    let warning = fallback["warnings"][0].as_str().unwrap_or_default();
    assert!(
        warning.contains(r#"write that row's reference "INV-9""#),
        "{warning}"
    );
    assert!(!preview.to_string().contains(r#"\"txn:"#), "{preview}");
    assert_eq!(l.transaction_count(), 0);
    // The committed import names the real transaction.
    let real = l.json(&["txn", "import", "--file", &batch]);
    let resolved = &real["data"]["transactions"][0]["settlement_link"]["targets"][0]["resolved"];
    assert_eq!(int(&resolved["transaction_id"]), 2);
    assert_eq!(resolved["resolved_by"], "reference");
}

#[test]
fn table_import_writes_link_notes_to_stderr_like_post() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "100", Ref("INV-A", None));
    let batch = l.file(
        "batch.json",
        r#"[{"date":"2026-02-01","description":"pay","reference":"PAY-1",
             "metadata":{"applies_to":"1"},
             "entries":[{"account_code":"1000","direction":"debit","amount":"10"},
                        {"account_code":"1100","direction":"credit","amount":"10"}]}]"#,
    );
    let out = l.run_loud(&["--company", CO, "txn", "import", "--file", &batch]);
    assert!(out.ok, "{}", out.stderr);
    assert_eq!(
        out.stdout.trim_end(),
        "Imported 1 transactions, skipped 0 duplicates."
    );
    assert!(
        out.stderr
            .contains(r#"PAY-1: [note] applies_to "1" -> transaction #1 (by integer fallback"#),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains(r#"PAY-1: [warn] applies_to "1""#),
        "{}",
        out.stderr
    );
}

#[test]
fn json_number_links_name_transaction_ids_end_to_end() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "100", Ref("INV-A", None)); // 1
    l.post_ref("2026-02-01", "1100", "4000", "100", Ref("INV-B", None)); // 2
    l.post_ref("2026-02-05", "5000", "1000", "7", Ref("2", None)); // 3
    // The number 2 is transaction 2; the string "2" would be reference "2".
    let pay = l.post_json(
        "2026-03-01",
        ("1000", "1100"),
        "100",
        Ref("PAY-1", Some(r#"{"applies_to":2}"#)),
    );
    let target = &pay["data"]["settlement_link"]["targets"][0];
    assert_eq!(target["link"], 2);
    assert_eq!(int(&target["resolved"]["transaction_id"]), 2);
    assert_eq!(target["resolved"]["resolved_by"], "explicit_id");
    let r = l.aging(&["--account", "1100", "--method", "specific"]);
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-A", 10_000)])
    );
    assert_eq!(r["data"]["unmatched_links"], serde_json::json!([]));
}

#[test]
fn duplicate_targets_apply_once_up_to_the_open_amount() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "100", Ref("INV-A", None));
    l.post_ref("2026-02-01", "1100", "4000", "100", Ref("INV-B", None));
    let pay = l.post_json(
        "2026-03-01",
        ("1000", "1100"),
        "150",
        Ref("PAY-1", Some(r#"{"applies_to":["INV-B","INV-B"]}"#)),
    );
    let note = &pay["data"]["settlement_link"];
    assert_eq!(note["targets"][0]["resolved"]["reference"], "INV-B");
    assert_eq!(note["targets"][1]["resolved"]["reference"], "INV-B");
    assert_eq!(note["warnings"], serde_json::json!([]));
    let r = l.aging(&["--account", "1100", "--method", "specific"]);
    // 100 closes INV-B, the repeat finds nothing open, 50 goes FIFO to INV-A.
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-A", 5_000)])
    );
    assert_eq!(r["data"]["unmatched_links"], serde_json::json!([]));
}

#[test]
fn as_of_keeps_a_later_digit_reference_from_falling_back_to_an_id() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "100", Ref("INV-A", None)); // 1
    l.post_ref("2026-02-01", "1100", "4000", "100", Ref("INV-B", None)); // 2
    l.post_ref(
        "2026-03-01",
        "1000",
        "1100",
        "100",
        Ref("PAY-1", Some(r#"{"applies_to":"2"}"#)),
    );
    // Posted after the as-of date, with the reference "2".
    l.post_ref("2026-08-01", "1100", "4000", "40", Ref("2", None));
    let r = l.aging(&["--account", "1100", "--method", "specific"]);
    let u = &r["data"]["unmatched_links"][0];
    assert_eq!(u["reason"], "after_as_of");
    assert_eq!(u["resolved"]["resolved_by"], "reference");
    assert_eq!(int(&u["resolved"]["transaction_id"]), 4);
    // Not applied to transaction 2: the payment went FIFO to INV-A.
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-B", 10_000)])
    );
}

#[test]
fn the_default_aging_method_honours_links() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "100", Ref("INV-A", None));
    l.post_ref("2026-02-01", "1100", "4000", "100", Ref("INV-B", None));
    l.post_ref(
        "2026-03-01",
        "1000",
        "1100",
        "100",
        Ref("PAY-1", Some(r#"{"applies_to":"INV-B"}"#)),
    );
    let r = l.aging(&["--account", "1100"]);
    assert_eq!(r["data"]["method"], "specific");
    assert_eq!(r["data"]["basis"], "specific-then-fifo-by-transaction-date");
    // The link is honoured: PAY-1 settles INV-B.
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-A", 10_000)])
    );
}

// ---------------------------------------------------------------------------
// Issue #386: links are honoured by default, typed payment links count as
// links, and the report says how much was matched oldest-first.
// ---------------------------------------------------------------------------

impl Ledger {
    /// Post with a reference (also the description); returns the id.
    fn post_id(&self, date: &str, debit: &str, credit: &str, amount: &str, tag: Ref<'_>) -> i64 {
        let Ref(reference, meta) = tag;
        let d = format!("{debit}:{amount}");
        let c = format!("{credit}:{amount}");
        let date = self.date(date);
        let mut args = vec![
            "txn", "post", "-d", reference, "-r", reference, "--date", &date, "--debit", &d,
            "--credit", &c,
        ];
        if let Some(m) = meta {
            args.extend(["-m", m]);
        }
        int(&self.json(&args)["data"]["id"])
    }

    /// Record `txn link PAYMENT CHARGE --kind payment`.
    fn link_payment(&self, payment: i64, charge: i64) {
        self.ok(&[
            "--company",
            CO,
            "txn",
            "link",
            &payment.to_string(),
            &charge.to_string(),
            "--kind",
            "payment",
        ]);
    }
}

/// `(settlements, amount)` of `matching.linked` and `matching.fifo`.
fn matching(data: &Value) -> ((i64, i64), (i64, i64)) {
    let tally = |t: &Value| (int(&t["settlements"]), int(&t["amount"]));
    (
        tally(&data["matching"]["linked"]),
        tally(&data["matching"]["fifo"]),
    )
}

/// `(settlement id, amount, by)` of each settlement applied to an open item.
fn applied(item: &Value) -> Vec<(i64, i64, String)> {
    item["applied"]
        .as_array()
        .unwrap_or_else(|| panic!("applied array: {item}"))
        .iter()
        .map(|a| {
            (
                int(&a["settlement_transaction_id"]),
                int(&a["amount"]),
                a["by"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

/// The report without the fields that name the method.
fn without_method(mut report: Value) -> Value {
    for key in ["method", "basis", "link_key"] {
        report["data"][key] = Value::Null;
    }
    report["meta"] = Value::Null;
    report
}

#[test]
fn unlinked_books_age_identically_under_the_new_default() {
    let l = Ledger::new();
    l.post_ref(
        "2026-01-01",
        "1100",
        "4000",
        "400",
        Ref("INV-1", Some(GLOBEX)),
    );
    l.post_ref(
        "2026-02-01",
        "1100",
        "4000",
        "300",
        Ref("INV-2", Some(INITECH)),
    );
    l.post("2026-02-15", "1000", "1100", "450", Some(GLOBEX));
    l.post_ref(
        "2026-03-01",
        "1100",
        "4000",
        "80",
        Ref("INV-3", Some(GLOBEX)),
    );
    l.post("2026-06-01", "1000", "1100", "900", Some(INITECH));
    for extra in [
        &["--account", "1100"][..],
        &["--account", "1100", "--group-by", "customer", "--detail"],
    ] {
        let mut fifo_args = extra.to_vec();
        fifo_args.extend(["--method", "fifo"]);
        let default = l.aging(extra);
        assert_eq!(default["data"]["method"], "specific");
        assert_eq!(
            without_method(default.clone()),
            without_method(l.aging(&fifo_args))
        );
        assert_eq!(matching(&default["data"]).0, (0, 0));
        assert_ties_to_balance(&l, &default, "1100", true);
        assert_eq!(l.aging_text("csv", extra), l.aging_text("csv", &fifo_args));
    }
}

#[test]
fn default_honours_links_and_reports_what_was_matched_oldest_first() {
    let l = Ledger::new();
    // A five-month-old unpaid Globex invoice and a recent Initech invoice
    // that Initech paid.
    l.post_ref(
        "2026-01-20",
        "1100",
        "4000",
        "500",
        Ref("INV-G", Some(GLOBEX)),
    );
    l.post_ref(
        "2026-05-27",
        "1100",
        "4000",
        "500",
        Ref("INV-I", Some(INITECH)),
    );
    l.post_ref(
        "2026-06-10",
        "1000",
        "1100",
        "500",
        Ref(
            "PAY-I",
            Some(r#"{"customer":"Initech","applies_to":"INV-I"}"#),
        ),
    );

    let r = l.aging(&["--account", "1100"]);
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-G", 50_000)])
    );
    assert_eq!(
        int(&r["data"]["groups"][0]["open_items"][0]["age_days"]),
        161
    );
    assert_eq!(matching(&r["data"]), ((1, 50_000), (0, 0)));
    assert_eq!(r["data"]["matching"]["linked"]["amount_display"], "500.00");
    assert_eq!(r["data"]["accounts"][0]["matching"], r["data"]["matching"]);
    let table = l.aging_text("table", &["--account", "1100"]);
    assert!(
        table.contains(
            "Matching: 0 settlements (0.00) applied by document allocation; 1 settlement \
             (500.00) applied by link; 0 settlements (0.00) applied oldest-first (FIFO)."
        ),
        "{table}"
    );
    assert!(!table.contains("Note:"), "{table}");
    // FIFO still tells the old, wrong story when asked for.
    let fifo = l.aging(&["--account", "1100", "--method", "fifo"]);
    assert_eq!(
        open_items(&fifo["data"]["groups"][0]),
        items(&[("INV-I", 50_000)])
    );
    assert_eq!(matching(&fifo["data"]), ((0, 0), (1, 50_000)));

    // An unlinked payment is applied oldest-first, and every format says so.
    l.post_ref(
        "2026-06-20",
        "1000",
        "1100",
        "120",
        Ref("PAY-G", Some(GLOBEX)),
    );
    let args = ["--account", "1100", "--group-by", "customer"];
    let r = l.aging(&args);
    assert_eq!(matching(&r["data"]), ((1, 50_000), (1, 12_000)));
    let globex = &r["data"]["groups"][0];
    assert_eq!(globex["counterparty"], "Globex");
    assert_eq!(matching(globex), ((0, 0), (1, 12_000)));
    assert_eq!(matching(&r["data"]["groups"][1]), ((1, 50_000), (0, 0)));
    let table = l.aging_text("table", &args);
    assert!(
        table.contains("1 settlement (120.00) applied oldest-first (FIFO)."),
        "{table}"
    );
    assert!(
        table.contains("Note: 120.00 was applied to the oldest open charges"),
        "{table}"
    );
    let csv = l.aging_text("csv", &args);
    assert!(
        csv.lines()
            .any(|line| line
                == "counterparty,1100,Globex,0,0,0,0,38000,38000,0,38000,0,0,0,0,1,12000"),
        "{csv}"
    );
    assert_eq!(
        csv.lines().last(),
        Some("total,,,0,0,0,0,38000,38000,0,38000,0,0,1,50000,1,12000")
    );
    assert_ties_to_balance(&l, &r, "1100", true);
}

#[test]
fn detail_lists_each_settlement_applied_to_an_open_charge() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "400", Ref("INV-1", None));
    let inv_2 = l.post_id("2026-05-01", "1100", "4000", "300", Ref("INV-2", None));
    let pay_1 = l.post_id(
        "2026-06-01",
        "1000",
        "1100",
        "100",
        Ref("PAY-1", Some(r#"{"applies_to":"INV-2"}"#)),
    );
    let pay_2 = l.post_id("2026-06-05", "1000", "1100", "50", Ref("PAY-2", None));
    let r = l.aging(&["--account", "1100"]);
    let open = &r["data"]["groups"][0]["open_items"];
    assert_eq!(applied(&open[0]), vec![(pay_2, 5_000, "fifo".to_string())]);
    assert_eq!(int(&open[1]["transaction_id"]), inv_2);
    assert_eq!(applied(&open[1]), vec![(pay_1, 10_000, "link".to_string())]);
    assert_eq!(open[1]["applied"][0]["settlement_date"], "2026-06-01");
    assert_eq!(open[1]["applied"][0]["amount_display"], "100.00");

    let table = l.aging_text("table", &["--account", "1100", "--detail"]);
    for needle in [
        "Settlements applied".to_string(),
        format!("txn {pay_1} 2026-06-01 100.00 by link"),
        format!("txn {pay_2} 2026-06-05 50.00 FIFO"),
    ] {
        assert!(table.contains(&needle), "missing {needle}: {table}");
    }
    let csv = l.aging_text("csv", &["--account", "1100", "--detail"]);
    let link_row = format!(",1,10000,0,0,{pay_1}:10000:link");
    let fifo_row = format!(",0,0,1,5000,{pay_2}:5000:fifo");
    assert!(csv.lines().any(|line| line.ends_with(&link_row)), "{csv}");
    assert!(csv.lines().any(|line| line.ends_with(&fifo_row)), "{csv}");
}

#[test]
fn typed_payment_links_are_links_and_win_over_disagreeing_metadata() {
    let l = Ledger::future();
    l.post_ref("2026-01-01", "1100", "4000", "400", Ref("INV-1", None));
    let inv_2 = l.post_id("2026-05-01", "1100", "4000", "300", Ref("INV-2", None));
    // A typed link only.
    let pay_1 = l.post_id("2026-06-01", "1000", "1100", "100", Ref("PAY-1", None));
    l.link_payment(pay_1, inv_2);
    let r = l.aging(&["--account", "1100"]);
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-1", 40_000), ("INV-2", 20_000)])
    );
    assert_eq!(
        applied(&r["data"]["groups"][0]["open_items"][1]),
        vec![(pay_1, 10_000, "link".to_string())]
    );
    assert_eq!(unmatched_reasons(&r), Vec::<(String, String)>::new());

    // Typed and metadata links that agree: no report.
    let pay_2 = l.post_id(
        "2026-06-02",
        "1000",
        "1100",
        "50",
        Ref("PAY-2", Some(r#"{"applies_to":"INV-2"}"#)),
    );
    l.link_payment(pay_2, inv_2);
    let r = l.aging(&["--account", "1100"]);
    assert_eq!(unmatched_reasons(&r), Vec::<(String, String)>::new());

    // They disagree: the typed link wins, and the metadata link is reported.
    let pay_3 = l.post_id(
        "2026-06-03",
        "1000",
        "1100",
        "30",
        Ref("PAY-3", Some(r#"{"applies_to":"INV-1"}"#)),
    );
    l.link_payment(pay_3, inv_2);
    let r = l.aging(&["--account", "1100"]);
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-1", 40_000), ("INV-2", 12_000)])
    );
    let u = &r["data"]["unmatched_links"][0];
    assert_eq!(int(&u["settlement_transaction_id"]), pay_3);
    assert_eq!(u["source"], "metadata");
    assert_eq!(u["link"], "INV-1");
    assert_eq!(u["reason"], "disagrees_with_payment_link");
    assert_eq!(u["fallback"], "payment_link");
    assert_eq!(matching(&r["data"]), ((3, 18_000), (0, 0)));
    let out = l.run_loud(&[
        "--company",
        CO,
        "report",
        "aging",
        "--as-of",
        FUTURE_AS_OF,
        "--account",
        "1100",
    ]);
    let warning = format!(
        "settlement txn {pay_3} (2099-06-03, 30.00): link applies_to=\"INV-1\" ignored -- the \
         settlement's payment links (txn link --kind payment) name other transactions; its \
         payment links are applied instead"
    );
    assert!(out.stderr.contains(&warning), "{}", out.stderr);

    // FIFO ignores both kinds of link.
    let fifo = l.aging(&["--account", "1100", "--method", "fifo"]);
    assert_eq!(matching(&fifo["data"]), ((0, 0), (3, 18_000)));
    assert_eq!(
        open_items(&fifo["data"]["groups"][0]),
        items(&[("INV-1", 22_000), ("INV-2", 30_000)])
    );
    assert_ties_to_balance(&l, &r, "1100", true);
}

#[test]
fn broken_payment_links_are_unmatched_with_the_metadata_reasons() {
    let l = Ledger::future();
    l.post_ref("2026-01-01", "1100", "4000", "400", Ref("INV-1", None));
    let other = l.post_id("2026-01-02", "1000", "4000", "10", Ref("CASH-SALE", None));
    let earlier = l.post_id("2026-01-15", "1000", "1100", "20", Ref("PAY-0", None));
    let pay = l.post_id("2026-06-01", "1000", "1100", "100", Ref("PAY-1", None));
    l.link_payment(pay, earlier);
    l.link_payment(pay, other);
    let r = l.aging(&["--account", "1100"]);
    let reasons: Vec<(Value, String, String, Value)> = r["data"]["unmatched_links"]
        .as_array()
        .unwrap_or_else(|| panic!("unmatched"))
        .iter()
        .map(|u| {
            (
                u["link"].clone(),
                u["source"].as_str().unwrap_or_default().to_string(),
                u["reason"].as_str().unwrap_or_default().to_string(),
                u["resolved"]["resolved_by"].clone(),
            )
        })
        .collect();
    let link = |id: i64| Value::String(format!("txn:{id}"));
    let by = Value::String("payment_link".into());
    assert_eq!(
        reasons,
        vec![
            (
                link(earlier),
                "payment_link".into(),
                "not_a_charge".into(),
                by.clone()
            ),
            (
                link(other),
                "payment_link".into(),
                "not_on_account".into(),
                by
            ),
        ]
    );
    // The payment was applied oldest-first instead.
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-1", 28_000)])
    );
    assert_eq!(matching(&r["data"]), ((0, 0), (2, 12_000)));
    let table = l.aging_text("table", &["--account", "1100"]);
    let needle = format!("payment link to txn:{earlier} ignored");
    assert!(table.contains(&needle), "{table}");
}

#[test]
fn payment_links_in_grouped_and_multi_account_runs_tie_out() {
    let l = sub_ledgers_on(Ledger::future());
    let ids = l.aging(&["--account", "1110", "--account", "1120"]);
    let id_of = |reference: &str| {
        ids["data"]["accounts"]
            .as_array()
            .unwrap_or_else(|| panic!("accounts"))
            .iter()
            .flat_map(|a| {
                a["groups"][0]["open_items"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .find(|i| i["reference"] == reference)
            .map_or_else(|| panic!("no {reference}"), |i| int(&i["transaction_id"]))
    };
    let (west_charge, east_charge) = (id_of("INV-W2"), id_of("INV-E1"));
    let west_pay = l.post_id(
        "2026-06-26",
        "1000",
        "1120",
        "20",
        Ref("PAY-W2", Some(GLOBEX)),
    );
    l.link_payment(west_pay, west_charge);
    // A typed link to a charge on another selected account is not honoured.
    let stray = l.post_id(
        "2026-06-27",
        "1000",
        "1120",
        "5",
        Ref("PAY-STRAY", Some(GLOBEX)),
    );
    l.link_payment(stray, east_charge);

    let mut args = account_args(&SUB_LEDGERS);
    args.extend(["--group-by", "customer"]);
    let combined = l.aging(&args);
    let data = &combined["data"];
    let balance: i64 = SUB_LEDGERS.iter().map(|c| l.normal_balance(c, true)).sum();
    assert_eq!(
        int(&data["totals"]["total_open"]) - int(&data["totals"]["unapplied_credit"]),
        balance
    );
    let reasons: Vec<(String, String)> = data["unmatched_links"]
        .as_array()
        .unwrap_or_else(|| panic!("unmatched"))
        .iter()
        .map(|u| {
            (
                u["source"].as_str().unwrap_or_default().to_string(),
                u["reason"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    assert!(
        reasons.contains(&("payment_link".into(), "other_account".into())),
        "{reasons:?}"
    );
    // Each account's matching equals its single-account run, and the
    // combined summary is their sum.
    let (mut linked, mut fifo) = ((0, 0), (0, 0));
    for (i, code) in SUB_LEDGERS.iter().enumerate() {
        let single = l.aging(&["--account", code, "--group-by", "customer"]);
        assert_eq!(
            data["accounts"][i]["matching"], single["data"]["matching"],
            "{code}"
        );
        let (l1, f1) = matching(&single["data"]);
        linked = (linked.0 + l1.0, linked.1 + l1.1);
        fifo = (fifo.0 + f1.0, fifo.1 + f1.1);
    }
    assert_eq!(matching(data), (linked, fifo));
    let west_globex = &data["accounts"][2]["groups"][0]["open_items"][0];
    assert_eq!(west_globex["reference"], "INV-W2");
    assert!(
        applied(west_globex).contains(&(west_pay, 2_000, "link".to_string())),
        "{west_globex}"
    );
}

// ---------------------------------------------------------------------------
// Review follow-ups for #386: past as-of dates, undone and reversed-direction
// links, currencies, reversed transactions, filters, over-linking and scale.
// ---------------------------------------------------------------------------

impl Ledger {
    /// Record `txn link PAYMENT CHARGE --kind payment`; its JSON data.
    fn link_payment_json(&self, payment: i64, charge: i64) -> Value {
        self.json(&[
            "txn",
            "link",
            &payment.to_string(),
            &charge.to_string(),
            "--kind",
            "payment",
        ])["data"]
            .clone()
    }

    /// Post in `ccy` with a reference and optional metadata; returns the id.
    fn post_ccy_id(
        &self,
        date: &str,
        accounts: (&str, &str),
        amount: &str,
        ccy: &str,
        tag: Ref<'_>,
    ) -> i64 {
        let Ref(reference, meta) = tag;
        let d = format!("{}:{amount}", accounts.0);
        let c = format!("{}:{amount}", accounts.1);
        let mut args = vec![
            "txn",
            "post",
            "-d",
            reference,
            "-r",
            reference,
            "--date",
            date,
            "--debit",
            &d,
            "--credit",
            &c,
            "--currency",
            ccy,
        ];
        if let Some(m) = meta {
            args.extend(["-m", m]);
        }
        int(&self.json(&args)["data"]["id"])
    }

    fn reverse(&self, id: i64, date: &str) {
        let date = self.date(date);
        self.ok(&[
            "--company",
            CO,
            "txn",
            "reverse",
            &id.to_string(),
            "--date",
            &date,
        ]);
    }
}

/// `(source, reason, fallback)` of each unmatched entry.
fn unmatched_entries(report: &Value) -> Vec<(String, String, String)> {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    report["data"]["unmatched_links"]
        .as_array()
        .unwrap_or_else(|| panic!("unmatched_links: {report}"))
        .iter()
        .map(|u| (text(&u["source"]), text(&u["reason"]), text(&u["fallback"])))
        .collect()
}

fn entry(source: &str, reason: &str, fallback: &str) -> (String, String, String) {
    (source.into(), reason.into(), fallback.into())
}

#[test]
fn a_payment_link_counts_from_the_day_it_is_recorded() {
    // 2026 books: the link is recorded today, after the 2026-06-30 as-of date.
    // (Undoing a link needs an agent token: see the MCP aging_links tests.)
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "400", Ref("INV-1", None));
    let inv_2 = l.post_id("2026-05-01", "1100", "4000", "300", Ref("INV-2", None));
    let pay = l.post_id("2026-06-01", "1000", "1100", "100", Ref("PAY-1", None));
    l.link_payment(pay, inv_2);

    // At the past period end the report is what it was before the link.
    let past = l.aging(&["--account", "1100"]);
    assert_eq!(
        unmatched_entries(&past),
        vec![entry("payment_link", "link_after_as_of", "fifo")]
    );
    assert_eq!(
        past["data"]["unmatched_links"][0]["link"],
        format!("txn:{inv_2}")
    );
    assert_eq!(
        open_items(&past["data"]["groups"][0]),
        items(&[("INV-1", 30_000), ("INV-2", 30_000)])
    );
    assert_eq!(matching(&past["data"]), ((0, 0), (1, 10_000)));
    let table = l.aging_text("table", &["--account", "1100"]);
    assert!(
        table.contains("the payment link was recorded after the as-of date"),
        "{table}"
    );
    // A later as-of date honours it.
    let later = aging_at(&l, FUTURE_AS_OF, &["--account", "1100"]);
    assert!(unmatched_entries(&later).is_empty(), "{later}");
    assert_eq!(
        open_items(&later["data"]["groups"][0]),
        items(&[("INV-1", 40_000), ("INV-2", 20_000)])
    );
}

#[test]
fn a_payment_link_reversed_on_one_account_is_reported_there_with_the_fix() {
    let l = Ledger::future();
    l.ok(&[
        "--company",
        CO,
        "account",
        "create",
        "1110",
        "Receivable East",
        "--type",
        "asset",
    ]);
    l.post_ref("2026-01-01", "1100", "4000", "400", Ref("INV-A", None));
    // A transfer between the two receivables and its return: T settles 1100
    // and charges 1110; S charges 1100 and settles 1110.
    let t = l.post_id("2026-06-01", "1110", "1100", "50", Ref("XFER-T", None));
    let s = l.post_id("2026-06-02", "1100", "1110", "50", Ref("XFER-S", None));
    // On 1110, S pays T; on 1100 the same link is reversed. It is recorded,
    // with a warning that names both accounts.
    let link = l.link_payment_json(s, t);
    assert_eq!(
        link["warnings"],
        serde_json::json!([format!(
            "payment link direction differs by account: #{s} settles #{t} on account 1110 but \
             is the charge on account 1100; aging on 1100 reports this link as \
             reversed_direction and matches #{t} oldest-first there"
        )]),
        "{link}"
    );

    let east = l.aging(&["--account", "1110"]);
    assert!(unmatched_entries(&east).is_empty(), "{east}");
    assert_eq!(matching(&east["data"]), ((1, 5_000), (0, 0)));
    // On 1100 the same link runs from the charge S to the settlement T.
    let west = l.aging(&["--account", "1100"]);
    assert_eq!(
        unmatched_entries(&west),
        vec![entry("payment_link", "reversed_direction", "fifo")]
    );
    let u = &west["data"]["unmatched_links"][0];
    assert_eq!(int(&u["settlement_transaction_id"]), t);
    assert_eq!(u["link"], format!("txn:{s}"));
    assert_eq!(matching(&west["data"]), ((0, 0), (1, 5_000)));
    assert_ties_to_balance(&l, &west, "1100", true);
    let out = l.run_loud(&[
        "--company",
        CO,
        "report",
        "aging",
        "--as-of",
        FUTURE_AS_OF,
        "--account",
        "1100",
    ]);
    for needle in [
        format!("settlement txn {t} ("),
        format!("payment link from charge txn:{s} to this settlement ignored"),
        "the payment link runs from the charge to the settlement; the source must be the \
         payment and the target the charge"
            .to_string(),
        format!("(undo that link and record txn link {t} {s} --kind payment"),
    ] {
        assert!(out.stderr.contains(&needle), "{needle}: {}", out.stderr);
    }
}

#[test]
fn links_and_matching_stay_within_the_report_currency() {
    let l = Ledger::new();
    l.post_ccy_id(
        "2026-01-01",
        ("1100", "4000"),
        "100",
        "USD",
        Ref("INV-U", None),
    );
    l.post_ccy_id(
        "2026-02-01",
        ("1100", "4000"),
        "70",
        "EUR",
        Ref("INV-E1", None),
    );
    l.post_ccy_id(
        "2026-03-01",
        ("1100", "4000"),
        "50",
        "EUR",
        Ref("INV-E2", None),
    );
    l.post_ccy_id(
        "2026-04-01",
        ("1000", "1100"),
        "30",
        "EUR",
        Ref("PAY-E", Some(r#"{"applies_to":"INV-E2"}"#)),
    );
    // A euro payment naming the dollar invoice.
    l.post_ccy_id(
        "2026-04-05",
        ("1000", "1100"),
        "10",
        "EUR",
        Ref("PAY-X", Some(r#"{"applies_to":"INV-U"}"#)),
    );
    let eur = l.aging(&["--account", "1100", "--currency", "EUR"]);
    assert_eq!(
        open_items(&eur["data"]["groups"][0]),
        items(&[("INV-E1", 6_000), ("INV-E2", 2_000)])
    );
    assert_eq!(
        unmatched_entries(&eur),
        vec![entry("metadata", "not_on_account", "fifo")]
    );
    assert_eq!(matching(&eur["data"]), ((1, 3_000), (1, 1_000)));
    let totals = &eur["data"]["totals"];
    assert_eq!(
        int(&totals["total_open"]) - int(&totals["unapplied_credit"]),
        8_000
    );
    // The dollar report sees neither euro payment.
    let usd = l.aging(&["--account", "1100", "--currency", "USD"]);
    assert_eq!(
        open_items(&usd["data"]["groups"][0]),
        items(&[("INV-U", 10_000)])
    );
    assert!(unmatched_entries(&usd).is_empty(), "{usd}");
    assert_eq!(matching(&usd["data"]), ((0, 0), (0, 0)));
}

#[test]
fn a_reversed_charge_and_its_reversal_cancel_and_links_to_it_are_reported() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "400", Ref("INV-1", None));
    let inv_2 = l.post_id("2026-05-01", "1100", "4000", "300", Ref("INV-2", None));
    l.post_ref(
        "2026-06-01",
        "1000",
        "1100",
        "100",
        Ref("PAY-1", Some(r#"{"applies_to":"INV-2"}"#)),
    );
    l.reverse(inv_2, "2026-06-10");
    // Before the reversal, INV-2 stands and PAY-1 settles it.
    let before = aging_at(&l, "2026-06-05", &["--account", "1100"]);
    assert_eq!(
        open_items(&before["data"]["groups"][0]),
        items(&[("INV-1", 40_000), ("INV-2", 20_000)])
    );
    // After it, INV-2 and its reversal are gone under either method; the
    // payment that named INV-2 says why it went oldest-first.
    for method in ["specific", "fifo"] {
        let r = l.aging(&["--account", "1100", "--method", method]);
        assert_eq!(
            open_items(&r["data"]["groups"][0]),
            items(&[("INV-1", 30_000)]),
            "{method}"
        );
        assert_eq!(matching(&r["data"]).1, (1, 10_000), "{method}");
        assert_ties_to_balance(&l, &r, "1100", true);
    }
    let r = l.aging(&["--account", "1100"]);
    assert_eq!(
        unmatched_entries(&r),
        vec![entry("metadata", "charge_reversed", "fifo")]
    );
    let table = l.aging_text("table", &["--account", "1100"]);
    assert!(
        table.contains("that charge was reversed (txn reverse) on or before the as-of date"),
        "{table}"
    );
}

#[test]
fn a_reversed_payment_reopens_what_it_paid_at_the_original_age() {
    let l = Ledger::new();
    l.post_ref("2026-01-01", "1100", "4000", "400", Ref("INV-1", None));
    l.post_ref("2026-05-01", "1100", "4000", "300", Ref("INV-2", None));
    let pay = l.post_id(
        "2026-06-01",
        "1000",
        "1100",
        "300",
        Ref("PAY-1", Some(r#"{"applies_to":"INV-2"}"#)),
    );
    l.reverse(pay, "2026-06-20");
    let r = l.aging(&["--account", "1100", "--detail"]);
    let open = &r["data"]["groups"][0]["open_items"];
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-1", 40_000), ("INV-2", 30_000)])
    );
    assert_eq!(int(&open[1]["age_days"]), 60);
    assert!(unmatched_entries(&r).is_empty(), "{r}");
    assert_eq!(matching(&r["data"]), ((0, 0), (0, 0)));
    assert_ties_to_balance(&l, &r, "1100", true);
    // Before the reversal the payment settled INV-2.
    let before = aging_at(&l, "2026-06-10", &["--account", "1100"]);
    assert_eq!(
        open_items(&before["data"]["groups"][0]),
        items(&[("INV-1", 40_000)])
    );
}

#[test]
fn filtered_matching_counts_only_amounts_applied_to_the_items_shown() {
    let l = Ledger::new();
    l.post_ref(
        "2026-01-01",
        "1100",
        "4000",
        "400",
        Ref("INV-1", Some(r#"{"status":"disputed"}"#)),
    );
    l.post_ref("2026-02-01", "1100", "4000", "300", Ref("INV-2", None));
    l.post_ref(
        "2026-03-01",
        "1000",
        "1100",
        "100",
        Ref("PAY-A", Some(r#"{"applies_to":"INV-2"}"#)),
    );
    l.post_ref("2026-04-01", "1000", "1100", "50", Ref("PAY-B", None));

    let all = l.aging(&["--account", "1100"]);
    assert_eq!(all["data"]["matching"]["scope"], "all_settlements");
    assert_eq!(matching(&all["data"]), ((1, 10_000), (1, 5_000)));

    let args = ["--account", "1100", "--filter-metadata", "status=disputed"];
    let shown = l.aging(&args);
    assert_eq!(
        open_items(&shown["data"]["groups"][0]),
        items(&[("INV-1", 35_000)])
    );
    // Only PAY-B's 50.00 reached the disputed invoice; every level agrees.
    let data = &shown["data"];
    assert_eq!(data["matching"]["scope"], "shown_items");
    assert_eq!(matching(data), ((0, 0), (1, 5_000)));
    assert_eq!(data["accounts"][0]["matching"], data["matching"]);
    assert_eq!(
        data["groups"][0]["matching"]["fifo"],
        data["matching"]["fifo"]
    );
    let table = l.aging_text("table", &args);
    assert!(
        table.contains(
            "Matching (amounts applied to the items shown): 0 settlements (0.00) applied by \
             document allocation; 0 settlements (0.00) applied by link; 1 settlement (50.00) \
             applied oldest-first (FIFO)."
        ),
        "{table}"
    );
}

#[test]
fn two_payments_linked_to_one_charge_apply_up_to_its_open_amount_then_fifo() {
    let l = Ledger::future();
    l.post_ref("2026-01-01", "1100", "4000", "400", Ref("INV-1", None));
    let inv_2 = l.post_id("2026-05-01", "1100", "4000", "300", Ref("INV-2", None));
    let pay_a = l.post_id(
        "2026-06-01",
        "1000",
        "1100",
        "200",
        Ref("PAY-A", Some(r#"{"applies_to":"INV-2"}"#)),
    );
    // The second one by a typed payment link.
    let pay_b = l.post_id("2026-06-02", "1000", "1100", "200", Ref("PAY-B", None));
    l.link_payment(pay_b, inv_2);
    let r = l.aging(&["--account", "1100", "--detail"]);
    // INV-2 takes 200.00 + 100.00 by link; PAY-B's other 100.00 goes to INV-1.
    assert_eq!(
        open_items(&r["data"]["groups"][0]),
        items(&[("INV-1", 30_000)])
    );
    assert_eq!(
        applied(&r["data"]["groups"][0]["open_items"][0]),
        vec![(pay_b, 10_000, "fifo".to_string())]
    );
    // Both payments count as linked; PAY-B's excess counts as FIFO too.
    assert_eq!(matching(&r["data"]), ((2, 30_000), (1, 10_000)));
    assert!(unmatched_entries(&r).is_empty(), "{r}");
    assert_ties_to_balance(&l, &r, "1100", true);
    let _ = pay_a;
}

#[test]
fn twenty_thousand_linked_settlements_age_in_one_pass() {
    // Bench note: 20,000 invoices each paid by its own linked payment (40,000
    // transactions, 20,000 distinct link targets resolved with cached
    // statements). The report must stay well within interactive time even
    // in a debug build.
    const PAIRS: i64 = 20_000;
    let l = Ledger::new();
    {
        let mut conn = rusqlite::Connection::open(&l.db).unwrap_or_else(|e| panic!("open: {e}"));
        let tx = conn
            .transaction()
            .unwrap_or_else(|e| panic!("transaction: {e}"));
        {
            let mut txn = tx
                .prepare(
                    "INSERT INTO transactions (company_slug, description, currency, date, \
                     reference, metadata) VALUES (?1, ?2, 'USD', ?3, ?2, ?4)",
                )
                .unwrap_or_else(|e| panic!("prepare: {e}"));
            let mut entry_row = tx
                .prepare(
                    "INSERT INTO entries (transaction_id, account_code, company_slug, \
                     direction, amount, status) VALUES (?1, ?2, ?3, ?4, 100, 'uncleared')",
                )
                .unwrap_or_else(|e| panic!("prepare: {e}"));
            for n in 0..PAIRS {
                let invoice = format!("INV-{n}");
                let payment = format!("PAY-{n}");
                let link = format!(r#"{{"applies_to":"{invoice}"}}"#);
                for (reference, date, meta, debit, credit) in [
                    (&invoice, "2026-01-01", None, "1100", "4000"),
                    (&payment, "2026-03-01", Some(&link), "1000", "1100"),
                ] {
                    txn.execute(rusqlite::params![CO, reference, date, meta])
                        .unwrap_or_else(|e| panic!("transaction row: {e}"));
                    let id = tx.last_insert_rowid();
                    for (account, direction) in [(debit, "debit"), (credit, "credit")] {
                        entry_row
                            .execute(rusqlite::params![id, account, CO, direction])
                            .unwrap_or_else(|e| panic!("entry row: {e}"));
                    }
                }
            }
        }
        tx.commit().unwrap_or_else(|e| panic!("commit: {e}"));
    }
    let started = std::time::Instant::now();
    let r = l.aging(&["--account", "1100"]);
    let elapsed = started.elapsed();
    assert!(
        open_items(&r["data"]["groups"][0]).is_empty(),
        "every invoice is paid"
    );
    assert_eq!(matching(&r["data"]), ((PAIRS, PAIRS * 100), (0, 0)));
    assert!(
        elapsed < std::time::Duration::from_secs(60),
        "aging 20,000 linked settlements took {elapsed:?}"
    );
}
