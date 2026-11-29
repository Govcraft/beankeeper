use crate::identity::{Admin, Granted};
use std::ffi::OsStr;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use secrecy::{ExposeSecret, SecretString};
use tempfile::NamedTempFile;

use crate::cli::Cli;
use crate::db::connection::Db;
use crate::db::{Actor, CreateAccountParams, verification::VerifiedLedger};
pub use crate::demo::{DemoAnchor, DemoProfile};
use crate::error::CliError;
use crate::operation::Operation;
use crate::passphrase;

mod demo_documents;
mod demo_features;
mod tailored;

pub(super) enum DemoSelection {
    Off { force: bool },
    Walkthrough { force: bool },
    Profile(DemoProfile),
}

impl TryFrom<(bool, bool, Option<&OsStr>)> for DemoSelection {
    type Error = CliError;

    fn try_from((demo, force, profile): (bool, bool, Option<&OsStr>)) -> Result<Self, Self::Error> {
        match (demo, force, profile) {
            (true, false, Some(input)) => DemoProfile::try_from(input).map(Self::Profile),
            (true, true, Some(_)) => Err(CliError::Usage(
                "omit --force to create tailored demo books at a fresh path".into(),
            )),
            (true, force, None) => Ok(Self::Walkthrough { force }),
            (false, force, None) => Ok(Self::Off { force }),
            (false, _, Some(_)) => Err(CliError::Usage("--profile requires --demo".into())),
        }
    }
}

impl DemoSelection {
    const fn overwrites(&self) -> bool {
        match self {
            Self::Off { force } | Self::Walkthrough { force } => *force,
            Self::Profile(_) => false,
        }
    }
}

/// Run the `bk init` command.
///
/// Creates a new database file (or overwrites if `--force`), optionally
/// encrypted with a passphrase. When `--demo` is set, populates the database
/// with three sample companies (two business + one personal), charts of
/// accounts, intercompany-linked transactions, customers, vendors, typed
/// invoices and bills, and feature examples for automation, budgets, taxes,
/// investments, loans, and settlement, dated over the months up to today.
///
/// # Errors
///
/// Returns [`CliError`] if database creation fails.
pub fn run(
    cli: &Cli,
    encrypt: bool,
    path: Option<&Path>,
    force: bool,
    demo: bool,
) -> Result<(), CliError> {
    run_selected(cli, encrypt, path, (demo, force, None).try_into()?)
}

pub(super) fn run_selected(
    cli: &Cli,
    encrypt: bool,
    path: Option<&Path>,
    demo: DemoSelection,
) -> Result<(), CliError> {
    let force = demo.overwrites();
    let db_path = path.map_or_else(|| cli.db_path(), Ok)?;

    if db_path.exists() && !force {
        return Err(CliError::Validation(format!(
            "database already exists at '{}'; use --force to overwrite",
            db_path.display()
        )));
    }

    let configured_passphrase = passphrase::resolve_passphrase(
        cli.passphrase.passphrase_fd,
        cli.passphrase.passphrase_file.as_deref(),
        false,
    )?;
    let passphrase = match configured_passphrase {
        Some(passphrase) => Some(passphrase),
        None if encrypt => {
            if !std::io::stdin().is_terminal() {
                return Err(CliError::Usage(
                    "cannot prompt for passphrase: stdin is not a terminal; \
                     use --passphrase-file or --passphrase-fd instead"
                        .into(),
                ));
            }
            Some(passphrase::prompt_new_passphrase()?)
        }
        None => None,
    };

    if db_path.exists() && force {
        // A plaintext source can be replaced with an encrypted destination.
        // An unreadable encrypted source must fail closed, never be erased.
        let existing = Db::open_supported_snapshot(db_path, passphrase.as_ref())
            .or_else(|error| Db::open_supported_snapshot(db_path, None).map_err(|_| error))?;
        if existing.schema_version() >= crate::db::schema::POLICY_SCHEMA_VERSION
            && crate::db::policy::get(existing.read())?.enforce
        {
            return Err(CliError::Unauthorized("cannot overwrite an enforced ledger; disable enforcement with ledger/admin before initialization".into()));
        }
        drop(existing);
        std::fs::remove_file(db_path)?;
    }

    // The command boundary is the only place that reads the clock.
    let anchor = DemoAnchor::today();
    match demo {
        DemoSelection::Off { .. } => {
            Db::open(db_path, passphrase.as_ref())?;
        }
        DemoSelection::Walkthrough { .. } => {
            create_demo_ledger(db_path, passphrase.as_ref(), &cli.principal(), anchor)?;
            if !cli.verbosity.quiet {
                eprintln!(
                    "[ok] Populated demo data (3 companies, walkthrough data through {})",
                    anchor.date()
                );
            }
        }
        DemoSelection::Profile(profile) => {
            create_demo_ledger_from_profile(
                db_path,
                passphrase.as_ref(),
                &cli.principal(),
                &profile,
                anchor,
            )?;
            if !cli.verbosity.quiet {
                eprintln!("[ok] Populated tailored synthetic demo books");
            }
        }
    }

    if cli.is_json() {
        let meta = cli.meta(Operation::Init, None);
        let rendered = crate::output::json::render_init(&db_path.display().to_string(), meta)?;
        println!("{rendered}");
    }

    if !cli.verbosity.quiet {
        eprintln!("[ok] Created database: {}", db_path.display());
    }

    Ok(())
}

/// A separate ledger created with the built-in demo books.
#[derive(Debug)]
pub struct DemoLedger {
    path: PathBuf,
}

impl DemoLedger {
    /// Path at which the verified demo ledger was published.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Create a verified demo ledger at a fresh path for a trusted host such as Desktop.
///
/// The built-in fixtures use the normal audited company, account and posting
/// operations. The caller creates the companies and records the `demo_seed`
/// event. A synthetic actor writes the generated activity. Every date is
/// derived from `anchor`, and no posting is dated after it; pass
/// [`DemoAnchor::today`] for books that look current. A supplied passphrase
/// encrypts the new database. The caller configures access and policy before
/// serving the ledger.
///
/// # Errors
/// Returns an error for an existing destination, a `SQLite` sidecar, an empty
/// passphrase, or a failure to stage, seed, verify or publish the database.
pub fn create_demo_ledger(
    path: &Path,
    passphrase: Option<&SecretString>,
    actor: &Actor,
    anchor: DemoAnchor,
) -> Result<DemoLedger, CliError> {
    stage_demo_ledger(path, passphrase, actor, |db| {
        seed_companies(db, actor)?;
        populate_demo_data(db, anchor)
    })
}

/// Create a verified ledger containing synthetic books shaped by an interview.
///
/// The profile is used in memory. The ledger contains generated sample data
/// and the normal demo provenance marker. Generation is determined by the
/// profile and `anchor`: activity covers the months up to the anchor and no
/// posting is dated after it. A supplied passphrase encrypts the ledger.
/// # Errors
/// Returns an error if the destination is occupied, a sidecar is present, the
/// passphrase is empty, or the ledger cannot be created, verified or published.
pub fn create_demo_ledger_from_profile(
    path: &Path,
    passphrase: Option<&SecretString>,
    actor: &Actor,
    profile: &DemoProfile,
    anchor: DemoAnchor,
) -> Result<DemoLedger, CliError> {
    stage_demo_ledger(path, passphrase, actor, |db| {
        tailored::seed(db, actor, profile, anchor)
    })
}

fn stage_demo_ledger(
    path: &Path,
    passphrase: Option<&SecretString>,
    actor: &Actor,
    seed: impl FnOnce(&Db) -> Result<(), CliError>,
) -> Result<DemoLedger, CliError> {
    let exists =
        || CliError::Validation(format!("database already exists at '{}'", path.display()));
    match std::fs::symlink_metadata(path) {
        Ok(_) => return Err(exists()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if passphrase.is_some_and(|secret| secret.expose_secret().is_empty()) {
        return Err(CliError::Usage("passphrase cannot be empty".into()));
    }
    crate::db::snapshot::files::reject_sidecars(path)?;
    let directory = crate::db::snapshot::files::staging_directory(path)?;
    let staged = NamedTempFile::new_in(directory.path())?;
    let db = Db::open(staged.path(), passphrase)?;
    db.in_write_batch(|| {
        seed(&db)?;
        Granted::<Admin>::with_db(&db, actor, crate::db::audit::record_demo_seed)
    })?;
    VerifiedLedger::read(&db)?;
    // Close the only connection so SQLite checkpoints its WAL before publication.
    drop(db);
    crate::db::snapshot::files::reject_sidecars(staged.path())?;
    crate::db::snapshot::files::reject_sidecars(path)?;
    staged.persist_noclobber(path).map_err(|error| {
        if error.error.kind() == std::io::ErrorKind::AlreadyExists {
            exists()
        } else {
            error.error.into()
        }
    })?;
    Ok(DemoLedger {
        path: path.to_owned(),
    })
}

// ---------------------------------------------------------------------------
// Helper – shorthand for posting a transaction, returning its ID
// ---------------------------------------------------------------------------

fn post(
    context: (&Db, &crate::db::Actor),
    company: &str,
    desc: &str,
    date: NaiveDate,
    entries: &[PostEntryParams],
    reference: (&str, Option<crate::db::ids::TransactionId>),
) -> Result<crate::db::ids::TransactionId, CliError> {
    post_with_metadata(context, company, (desc, date), entries, reference, None)
}

fn post_with_metadata(
    context: (&Db, &crate::db::Actor),
    company: &str,
    description_and_date: (&str, NaiveDate),
    entries: &[PostEntryParams],
    reference: (&str, Option<crate::db::ids::TransactionId>),
    metadata: Option<&str>,
) -> Result<crate::db::ids::TransactionId, CliError> {
    use crate::db::post_transaction;
    use crate::db::transactions::PostTransactionParams;
    use crate::identity::{Granted, Post};

    let (db, actor) = context;
    let (desc, date) = description_and_date;
    let (reference, correlate) = reference;

    Granted::<Post>::with_db(db, actor, |grant| {
        post_transaction(
            grant,
            &PostTransactionParams {
                company_slug: &company.parse()?,
                description: desc,
                metadata,
                currency: beankeeper::types::Currency::USD,
                date,
                entries,
                correlate: correlate.map(Into::into),
                reference: Some(reference),
                on_conflict: crate::db::ConflictStrategy::Error,
                actor,
            },
        )
    })
    .map(|res| match res {
        crate::db::PostResult::Created(id) | crate::db::PostResult::Skipped(id) => id,
    })
}

use crate::db::{amounts::PositiveMinorUnits, transactions::PostEntryParams};
use chrono::NaiveDate;

/// Month name used in recurring demo descriptions, such as "March office rent".
fn month_name(date: NaiveDate) -> String {
    date.format("%B").to_string()
}

fn demo_amount(amount: i64) -> PositiveMinorUnits {
    amount
        .try_into()
        .unwrap_or_else(|error| panic!("invalid demo amount: {error}"))
}

fn dr(code: &str, amount: i64) -> PostEntryParams {
    dr_amount(code, demo_amount(amount))
}

fn dr_amount(code: &str, amount: PositiveMinorUnits) -> PostEntryParams {
    PostEntryParams {
        account_code: code.into(),
        direction: beankeeper::types::DebitOrCredit::Debit,
        amount,
        memo: None,
        tax_category: None,
    }
}

fn cr(code: &str, amount: i64) -> PostEntryParams {
    cr_amount(code, demo_amount(amount))
}

fn cr_amount(code: &str, amount: PositiveMinorUnits) -> PostEntryParams {
    PostEntryParams {
        account_code: code.into(),
        direction: beankeeper::types::DebitOrCredit::Credit,
        amount,
        memo: None,
        tax_category: None,
    }
}

fn dr_tax(code: &str, amount: i64, tax: &str) -> PostEntryParams {
    PostEntryParams {
        account_code: code.into(),
        direction: beankeeper::types::DebitOrCredit::Debit,
        amount: demo_amount(amount),
        memo: None,
        tax_category: Some(tax.into()),
    }
}

fn cr_tax(code: &str, amount: i64, tax: &str) -> PostEntryParams {
    PostEntryParams {
        account_code: code.into(),
        direction: beankeeper::types::DebitOrCredit::Credit,
        amount: demo_amount(amount),
        memo: None,
        tax_category: Some(tax.into()),
    }
}

fn dr_memo(code: &str, amount: i64, memo: &str) -> PostEntryParams {
    PostEntryParams {
        account_code: code.into(),
        direction: beankeeper::types::DebitOrCredit::Debit,
        amount: demo_amount(amount),
        memo: Some(memo.into()),
        tax_category: None,
    }
}

// ---------------------------------------------------------------------------
// Demo data population
// ---------------------------------------------------------------------------

/// Populate the three demo companies with charts of accounts, regular
/// transactions, and intercompany-linked mirror transactions.
///
/// Companies:
/// - **acme-consulting** – a consulting LLC (service revenue, expenses)
/// - **acme-products**   – a product company (inventory, sales)
/// - **personal**        – the owner's personal books (salary, draws, personal expenses)
///
/// Intercompany flows:
/// - Owner invests into acme-consulting from personal funds
/// - acme-consulting pays acme-products for software licences
/// - acme-consulting pays the owner (salary draw to personal)
///
/// Activity covers the anchor's month and the two months before it, so this
/// month, the prior month and the year to date all contain entries.
fn populate_demo_data(db: &Db, anchor: DemoAnchor) -> Result<(), CliError> {
    let actor = &Actor::demo();
    seed_accounts(db, actor)?;
    seed_consulting_transactions(db, actor, anchor)?;
    seed_products_transactions(db, actor, anchor)?;
    seed_personal_transactions(db, actor, anchor)?;
    seed_intercompany_transactions(db, actor, anchor)?;
    demo_features::seed(db, actor, anchor)?;

    Ok(())
}

fn open_items<'a>(
    db: &'a Db,
    actor: &'a Actor,
    company: &'a crate::db::companies::CompanySlug,
) -> demo_documents::OpenItems<'a> {
    demo_documents::OpenItems { db, actor, company }
}

/// Create the three demo companies.
fn seed_companies(db: &Db, actor: &crate::db::Actor) -> Result<(), CliError> {
    use crate::db::create_company;

    for (slug, name, description) in [
        (
            "acme-consulting",
            "Acme Consulting LLC",
            "Demo consulting firm",
        ),
        ("acme-products", "Acme Products Inc", "Demo product company"),
        ("personal", "Personal", "Owner personal finances"),
    ] {
        let slug = slug.parse()?;
        let name = name.parse()?;
        Granted::<Admin>::with_db(db, actor, |grant| {
            create_company(grant, &slug, &name, Some(description))
        })?;
    }
    Ok(())
}

/// Create the chart of accounts for all three demo companies.
fn seed_accounts(db: &Db, actor: &crate::db::Actor) -> Result<(), CliError> {
    seed_consulting_accounts(db, actor)?;
    seed_products_accounts(db, actor)?;
    seed_personal_accounts(db, actor)?;
    Ok(())
}

/// Create a company's chart of accounts from `(code, name, type, tax)` rows.
fn seed_company_accounts(
    db: &Db,
    actor: &crate::db::Actor,
    company: &str,
    accounts: &[(&str, &str, beankeeper::types::AccountType, Option<&str>)],
) -> Result<(), CliError> {
    use crate::db::create_account;

    for &(code, name, account_type, tax) in accounts {
        Granted::<Admin>::with_db(db, actor, |grant| {
            create_account(
                grant,
                &CreateAccountParams {
                    company_slug: &company.parse()?,
                    code,
                    name,
                    account_type,
                    default_tax_category: tax,
                },
            )
        })?;
    }
    Ok(())
}

/// Create the acme-consulting chart of accounts.
fn seed_consulting_accounts(db: &Db, actor: &crate::db::Actor) -> Result<(), CliError> {
    // Chart of Accounts – acme-consulting. `(code, name, type, tax_category)`.
    let accounts: &[(&str, &str, beankeeper::types::AccountType, Option<&str>)] = &[
        (
            "1000",
            "Operating Cash",
            beankeeper::types::AccountType::Asset,
            None,
        ),
        (
            "1100",
            "Accounts Receivable",
            beankeeper::types::AccountType::Asset,
            None,
        ),
        (
            "1500",
            "Due from Acme Products",
            beankeeper::types::AccountType::Asset,
            None,
        ),
        (
            "2000",
            "Accounts Payable",
            beankeeper::types::AccountType::Liability,
            None,
        ),
        (
            "2500",
            "Due to Owner",
            beankeeper::types::AccountType::Liability,
            None,
        ),
        (
            "3000",
            "Owner Equity",
            beankeeper::types::AccountType::Equity,
            None,
        ),
        (
            "4000",
            "Consulting Revenue",
            beankeeper::types::AccountType::Revenue,
            Some("income"),
        ),
        (
            "5000",
            "Rent Expense",
            beankeeper::types::AccountType::Expense,
            Some("rent"),
        ),
        (
            "5100",
            "Software Licences",
            beankeeper::types::AccountType::Expense,
            Some("software"),
        ),
        (
            "5200",
            "Office Supplies",
            beankeeper::types::AccountType::Expense,
            Some("supplies"),
        ),
        (
            "5300",
            "Salary Expense",
            beankeeper::types::AccountType::Expense,
            Some("payroll"),
        ),
        (
            "2600",
            "Federal Tax Payable",
            beankeeper::types::AccountType::Liability,
            Some("payroll-tax"),
        ),
        (
            "2700",
            "State Tax Payable",
            beankeeper::types::AccountType::Liability,
            Some("payroll-tax"),
        ),
        (
            "2800",
            "FICA Payable",
            beankeeper::types::AccountType::Liability,
            Some("payroll-tax"),
        ),
    ];
    seed_company_accounts(db, actor, "acme-consulting", accounts)?;
    crate::db::audit::cash_classification::submit(
        db,
        actor,
        &"acme-consulting".parse()?,
        "1000"
            .parse()
            .map_err(|error| CliError::Validation(format!("{error}")))?,
        beankeeper::types::CashClass::Cash,
    )?;

    Ok(())
}

/// Create the acme-products chart of accounts.
fn seed_products_accounts(db: &Db, actor: &crate::db::Actor) -> Result<(), CliError> {
    // Chart of Accounts – acme-products. `(code, name, type, tax_category)`.
    let accounts: &[(&str, &str, beankeeper::types::AccountType, Option<&str>)] = &[
        (
            "1000",
            "Operating Cash",
            beankeeper::types::AccountType::Asset,
            None,
        ),
        (
            "1100",
            "Accounts Receivable",
            beankeeper::types::AccountType::Asset,
            None,
        ),
        (
            "1200",
            "Inventory",
            beankeeper::types::AccountType::Asset,
            None,
        ),
        (
            "1500",
            "Due from Acme Consulting",
            beankeeper::types::AccountType::Asset,
            None,
        ),
        (
            "2000",
            "Accounts Payable",
            beankeeper::types::AccountType::Liability,
            None,
        ),
        (
            "3000",
            "Owner Equity",
            beankeeper::types::AccountType::Equity,
            None,
        ),
        (
            "4000",
            "Product Sales",
            beankeeper::types::AccountType::Revenue,
            Some("income"),
        ),
        (
            "4100",
            "Licence Revenue",
            beankeeper::types::AccountType::Revenue,
            Some("income"),
        ),
        (
            "5000",
            "Cost of Goods Sold",
            beankeeper::types::AccountType::Expense,
            Some("cogs"),
        ),
        (
            "5100",
            "Shipping Expense",
            beankeeper::types::AccountType::Expense,
            Some("shipping"),
        ),
    ];
    seed_company_accounts(db, actor, "acme-products", accounts)?;
    crate::db::audit::cash_classification::submit(
        db,
        actor,
        &"acme-products".parse()?,
        "1000"
            .parse()
            .map_err(|error| CliError::Validation(format!("{error}")))?,
        beankeeper::types::CashClass::Cash,
    )?;

    Ok(())
}

/// Create the personal-books chart of accounts.
fn seed_personal_accounts(db: &Db, actor: &crate::db::Actor) -> Result<(), CliError> {
    // Chart of Accounts – personal. `(code, name, type, tax_category)`.
    let accounts: &[(&str, &str, beankeeper::types::AccountType, Option<&str>)] = &[
        (
            "1000",
            "Checking Account",
            beankeeper::types::AccountType::Asset,
            None,
        ),
        (
            "1100",
            "Savings Account",
            beankeeper::types::AccountType::Asset,
            None,
        ),
        (
            "1500",
            "Due from Acme Consulting",
            beankeeper::types::AccountType::Asset,
            None,
        ),
        (
            "2000",
            "Credit Card",
            beankeeper::types::AccountType::Liability,
            None,
        ),
        (
            "3000",
            "Net Worth",
            beankeeper::types::AccountType::Equity,
            None,
        ),
        (
            "4000",
            "Salary Income",
            beankeeper::types::AccountType::Revenue,
            Some("w2-income"),
        ),
        (
            "4100",
            "Investment Income",
            beankeeper::types::AccountType::Revenue,
            Some("investment"),
        ),
        (
            "5000",
            "Rent",
            beankeeper::types::AccountType::Expense,
            Some("housing"),
        ),
        (
            "5100",
            "Groceries",
            beankeeper::types::AccountType::Expense,
            Some("food"),
        ),
        (
            "5200",
            "Utilities",
            beankeeper::types::AccountType::Expense,
            Some("utilities"),
        ),
        (
            "5300",
            "Federal Tax Withheld",
            beankeeper::types::AccountType::Expense,
            Some("fed-tax"),
        ),
        (
            "5400",
            "State Tax Withheld",
            beankeeper::types::AccountType::Expense,
            Some("state-tax"),
        ),
        (
            "5500",
            "FICA Withheld",
            beankeeper::types::AccountType::Expense,
            Some("fica"),
        ),
    ];
    seed_company_accounts(db, actor, "personal", accounts)?;
    crate::db::audit::cash_classification::submit(
        db,
        actor,
        &"personal".parse()?,
        "1000"
            .parse()
            .map_err(|error| CliError::Validation(format!("{error}")))?,
        beankeeper::types::CashClass::Cash,
    )?;
    crate::db::audit::cash_classification::submit(
        db,
        actor,
        &"personal".parse()?,
        "1100"
            .parse()
            .map_err(|error| CliError::Validation(format!("{error}")))?,
        beankeeper::types::CashClass::Cash,
    )?;

    Ok(())
}

/// Seed the acme-consulting demo transactions.
fn seed_consulting_transactions(
    db: &Db,
    actor: &crate::db::Actor,
    anchor: DemoAnchor,
) -> Result<(), CliError> {
    // C1. Owner invests $25,000 into consulting LLC
    post(
        (db, actor),
        "acme-consulting",
        "Owner capital contribution",
        anchor.month_day(2, 1),
        &[dr("1000", 2_500_000), cr("3000", 2_500_000)],
        ("AC-001", None),
    )?;

    // C2-C3. Office rent for the two months before this one. This month's
    // rent is the pending schedule in `demo_features`.
    for (months_back, reference) in [(2, "AC-002"), (1, "AC-003")] {
        let date = anchor.month_day(months_back, 5);
        post(
            (db, actor),
            "acme-consulting",
            &format!("{} office rent", month_name(date)),
            date,
            &[dr_tax("5000", 250_000, "rent"), cr("1000", 250_000)],
            (reference, None),
        )?;
    }
    seed_consulting_documents(db, actor, anchor)
}

/// Customer invoices in each aging state and supplier bills, settled by allocation.
fn seed_consulting_documents(
    db: &Db,
    actor: &crate::db::Actor,
    anchor: DemoAnchor,
) -> Result<(), CliError> {
    use crate::db::{counterparties::CounterpartyRole, documents::DocumentKind};

    let company = "acme-consulting".parse()?;
    let items = open_items(db, actor, &company);
    let globex = items.party("Globex Corp (fictional)", CounterpartyRole::Customer, 30)?;
    let initech = items.party("Initech (fictional)", CounterpartyRole::Customer, 30)?;
    let supplier = items.party(
        "Paper Trail Supply (fictional)",
        CounterpartyRole::Vendor,
        30,
    )?;
    // Fully paid, overdue, partly paid and not yet due under net-30 terms:
    // (number, customer, amount, issued days ago, payment days ago and amount).
    for (number, party, amount, issued, payment) in [
        ("INV-101", &globex, 1_200_000, 58, Some((44, 1_200_000))),
        ("INV-102", &initech, 850_000, 48, None),
        ("INV-103", &globex, 600_000, 20, Some((5, 250_000))),
        ("INV-104", &initech, 400_000, 0, None),
    ] {
        let document = items.issue(&demo_documents::DemoDocument {
            kind: DocumentKind::Invoice,
            number,
            party,
            control: "1100",
            account: "4000",
            description: "Consulting services",
            amount: demo_amount(amount),
            issued: anchor.days_before(issued),
            due: None,
        })?;
        if let Some((days_ago, paid)) = payment {
            let on = anchor.days_before(days_ago);
            let id = post(
                (db, actor),
                "acme-consulting",
                &format!("Customer payment for {number}"),
                on,
                &[dr("1000", paid), cr("1100", paid)],
                (&format!("AC-PAY-{number}"), None),
            )?;
            items.allocate(id, on, &document, demo_amount(paid))?;
        }
    }
    // Paper and toner: last month's bill is paid; this month's is still open.
    for (number, months_back, amount, paid) in [
        ("BILL-201", 1, 27_500, Some(18)),
        ("BILL-202", 0, 18_000, None),
    ] {
        let document = items.issue(&demo_documents::DemoDocument {
            kind: DocumentKind::Bill,
            number,
            party: &supplier,
            control: "2000",
            account: "5200",
            description: "Office supplies - paper and toner",
            amount: demo_amount(amount),
            issued: anchor.month_day(months_back, 3),
            due: None,
        })?;
        if let Some(day) = paid {
            let on = anchor.month_day(months_back, day);
            let id = post(
                (db, actor),
                "acme-consulting",
                &format!("Supplier payment for {number}"),
                on,
                &[dr("2000", amount), cr("1000", amount)],
                (&format!("AC-PAY-{number}"), None),
            )?;
            items.allocate(id, on, &document, demo_amount(amount))?;
        }
    }
    Ok(())
}

/// Seed the acme-products demo transactions.
fn seed_products_transactions(
    db: &Db,
    actor: &crate::db::Actor,
    anchor: DemoAnchor,
) -> Result<(), CliError> {
    use crate::db::{counterparties::CounterpartyRole, documents::DocumentKind};

    // P1. Owner invests $15,000 into products company
    post(
        (db, actor),
        "acme-products",
        "Owner capital contribution",
        anchor.month_day(2, 1),
        &[dr("1000", 1_500_000), cr("3000", 1_500_000)],
        ("AP-001", None),
    )?;

    // P2. Purchase initial inventory
    post(
        (db, actor),
        "acme-products",
        "Initial widget inventory (500 units)",
        anchor.month_day(2, 8),
        &[
            dr_memo("1200", 500_000, "500 widgets @ $10"),
            cr("1000", 500_000),
        ],
        ("AP-002", None),
    )?;

    // P3. Shipping costs for the first month
    let shipped = anchor.month_day(2, 31);
    post(
        (db, actor),
        "acme-products",
        &format!("Shipping costs - {}", month_name(shipped)),
        shipped,
        &[dr_tax("5100", 35_000, "shipping"), cr("1000", 35_000)],
        ("AP-003", None),
    )?;

    // P4-P7. Invoiced widget sales with their cost of goods sold. The first
    // invoice is paid in full; this month's invoice is not yet due.
    let company = "acme-products".parse()?;
    let items = open_items(db, actor, &company);
    let retailer = items.party("Bright Retail (fictional)", CounterpartyRole::Customer, 30)?;
    for (number, units, issued, cogs_reference, payment) in [
        (
            "INV-P-001",
            100,
            anchor.month_day(2, 20),
            "AP-004",
            Some(anchor.month_day(1, 1)),
        ),
        ("INV-P-002", 60, anchor.month_day(0, 6), "AP-006", None),
    ] {
        let price = units * 2_500;
        let document = items.issue(&demo_documents::DemoDocument {
            kind: DocumentKind::Invoice,
            number,
            party: &retailer,
            control: "1100",
            account: "4000",
            description: &format!("Widget sale - {units} units"),
            amount: demo_amount(price),
            issued,
            due: None,
        })?;
        post(
            (db, actor),
            "acme-products",
            &format!("COGS - {units} widgets sold"),
            issued,
            &[
                dr_tax("5000", units * 1_000, "cogs"),
                cr("1200", units * 1_000),
            ],
            (cogs_reference, None),
        )?;
        if let Some(on) = payment {
            let id = post(
                (db, actor),
                "acme-products",
                &format!("Customer payment for {number}"),
                on,
                &[dr("1000", price), cr("1100", price)],
                ("AP-005", None),
            )?;
            items.allocate(id, on, &document, demo_amount(price))?;
        }
    }
    Ok(())
}

/// Seed the personal-books demo transactions.
fn seed_personal_transactions(
    db: &Db,
    actor: &crate::db::Actor,
    anchor: DemoAnchor,
) -> Result<(), CliError> {
    use crate::db::counterparties::CounterpartyRole;

    let company = "personal".parse()?;
    let items = open_items(db, actor, &company);
    let landlord = items.party("Maple Apartments (fictional)", CounterpartyRole::Vendor, 0)?;
    let grocer = items.party("Orchard Market (fictional)", CounterpartyRole::Vendor, 0)?;

    // R1-R2. Starting balances in savings and checking
    for (description, account, amount, reference) in [
        ("Opening balance - savings", "1100", 5_000_000, "PR-001"),
        ("Opening balance - checking", "1000", 500_000, "PR-002"),
    ] {
        post(
            (db, actor),
            "personal",
            description,
            anchor.month_day(2, 1),
            &[dr(account, amount), cr("3000", amount)],
            (reference, None),
        )?;
    }

    // R3-R5. Apartment rent each month, paid to the same landlord
    for (months_back, reference) in [(2, "PR-003"), (1, "PR-004"), (0, "PR-005")] {
        let date = anchor.month_day(months_back, 3);
        let id = post(
            (db, actor),
            "personal",
            &format!("{} apartment rent", month_name(date)),
            date,
            &[dr_tax("5000", 180_000, "housing"), cr("1000", 180_000)],
            (reference, None),
        )?;
        items.associate(&landlord, id)?;
    }

    // R6. Groceries on the credit card
    let groceries = post(
        (db, actor),
        "personal",
        "Weekly groceries",
        anchor.month_day(2, 7),
        &[dr_tax("5100", 18_550, "food"), cr("2000", 18_550)],
        ("PR-006", None),
    )?;
    items.associate(&grocer, groceries)?;

    // R7. Utilities
    post(
        (db, actor),
        "personal",
        "Electric and internet",
        anchor.month_day(2, 15),
        &[dr_tax("5200", 21_000, "utilities"), cr("1000", 21_000)],
        ("PR-007", None),
    )?;

    // R8. Investment dividend
    post(
        (db, actor),
        "personal",
        "Quarterly dividend - index fund",
        anchor.month_day(2, 31),
        &[dr("1100", 32_000), cr_tax("4100", 32_000, "investment")],
        ("PR-008", None),
    )?;

    Ok(())
}

/// Seed the intercompany demo transactions (mirror pairs with correlation).
fn seed_intercompany_transactions(
    db: &Db,
    actor: &crate::db::Actor,
    anchor: DemoAnchor,
) -> Result<(), CliError> {
    // IC1. Owner funds acme-consulting from personal savings
    //   personal side: savings down, receivable from consulting up
    //   consulting side: already recorded as C1 above — but that was equity.
    //   This is a separate loan: owner lends $5,000 to consulting.
    let lent = anchor.month_day(2, 2);
    let ic1_personal = post(
        (db, actor),
        "personal",
        "Loan to Acme Consulting",
        lent,
        &[dr("1500", 500_000), cr("1100", 500_000)],
        ("IC-001-P", None),
    )?;
    post(
        (db, actor),
        "acme-consulting",
        "Loan from owner (personal)",
        lent,
        &[dr("1000", 500_000), cr("2500", 500_000)],
        ("IC-001-C", Some(ic1_personal)),
    )?;

    // IC2. acme-consulting buys software licences from acme-products
    //   consulting side: software expense, payable to acme-products
    //   products side: receivable from consulting, licence revenue
    let licensed = anchor.month_day(1, 1);
    let ic2_consulting = post(
        (db, actor),
        "acme-consulting",
        "Software licences from Acme Products",
        licensed,
        &[dr_tax("5100", 360_000, "software"), cr("2000", 360_000)],
        ("IC-002-C", None),
    )?;
    post(
        (db, actor),
        "acme-products",
        "Licence sale to Acme Consulting",
        licensed,
        &[dr("1500", 360_000), cr_tax("4100", 360_000, "income")],
        ("IC-002-P", Some(ic2_consulting)),
    )?;

    // IC3. Payroll – last month's salary with withholdings (split transaction)
    //
    //   Gross: $5,000.00
    //     Federal withholding:  $600.00  (12%)
    //     State withholding:    $250.00  (5%)
    //     FICA (SS+Medicare):   $382.50  (7.65%)
    //     Net pay:            $3,767.50
    //
    //   Consulting side (employer books):
    //     DR  5300 Salary Expense       $5,000.00  (gross)
    //     CR  2600 Federal Tax Payable    $600.00
    //     CR  2700 State Tax Payable      $250.00
    //     CR  2800 FICA Payable           $382.50
    //     CR  1000 Operating Cash       $3,767.50  (net pay disbursed)
    //
    //   Personal side (employee/owner books):
    //     DR  1000 Checking Account     $3,767.50  (net deposit)
    //     DR  5300 Federal Tax Withheld   $600.00
    //     DR  5400 State Tax Withheld     $250.00
    //     DR  5500 FICA Withheld          $382.50
    //     CR  4000 Salary Income        $5,000.00  (gross)
    //
    //   Intercompany link is on the net cash transfer ($3,767.50).
    let paid = anchor.month_day(1, 15);
    let month = month_name(paid);
    let ic3_consulting = post(
        (db, actor),
        "acme-consulting",
        &format!("{month} payroll - owner salary"),
        paid,
        &[
            dr_tax("5300", 500_000, "payroll"),
            cr_tax("2600", 60_000, "payroll-tax"),
            cr_tax("2700", 25_000, "payroll-tax"),
            cr_tax("2800", 38_250, "payroll-tax"),
            cr("1000", 376_750),
        ],
        ("IC-003-C", None),
    )?;
    post(
        (db, actor),
        "personal",
        &format!("{month} paycheck from Acme Consulting"),
        paid,
        &[
            dr("1000", 376_750),
            dr_tax("5300", 60_000, "fed-tax"),
            dr_tax("5400", 25_000, "state-tax"),
            dr_tax("5500", 38_250, "fica"),
            cr_tax("4000", 500_000, "w2-income"),
        ],
        ("IC-003-P", Some(ic3_consulting)),
    )?;

    // IC4. acme-consulting settles intercompany payable to acme-products
    //   consulting side: pay down AP, cash out
    //   products side: receive cash, clear receivable
    let settled = anchor.month_day(1, 20);
    let ic4_consulting = post(
        (db, actor),
        "acme-consulting",
        "Payment to Acme Products - licence invoice",
        settled,
        &[dr("2000", 360_000), cr("1000", 360_000)],
        ("IC-004-C", None),
    )?;
    post(
        (db, actor),
        "acme-products",
        "Payment from Acme Consulting",
        settled,
        &[dr("1000", 360_000), cr("1500", 360_000)],
        ("IC-004-P", Some(ic4_consulting)),
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::db::test_support::fixture_actor;
    use beankeeper::types::Currency;

    fn anchor() -> DemoAnchor {
        DemoAnchor::new(NaiveDate::from_ymd_opt(2026, 3, 31).unwrap_or_default())
    }

    #[test]
    fn desktop_demo_is_encrypted_and_published_to_a_new_path() -> Result<(), CliError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("demo.db");
        let passphrase = SecretString::from(tempfile::tempdir()?.path().display().to_string());
        let actor = Actor::new("desktop-demo".parse()?);

        let demo = create_demo_ledger(&path, Some(&passphrase), &actor, anchor())?;
        assert_eq!(demo.path(), path);
        assert!(Db::open_snapshot(demo.path(), None).is_err());
        let db = Db::open_snapshot(demo.path(), Some(&passphrase))?;
        assert_eq!(crate::db::list_companies(db.read())?.len(), 3);
        assert!(db.has_cipher_salt());
        VerifiedLedger::read(&db)?;

        let before = std::fs::read(&path)?;
        assert!(matches!(
            create_demo_ledger(&path, None, &actor, anchor()),
            Err(CliError::Validation(_))
        ));
        assert_eq!(std::fs::read(&path)?, before);
        Ok(())
    }

    #[test]
    fn desktop_demo_leaves_an_existing_ledger_untouched() -> Result<(), CliError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("owner.db");
        let actor = Actor::new("owner".parse()?);
        let db = Db::open(&path, None)?;
        let company = "personal".parse()?;
        Granted::<Admin>::with_db(&db, &actor, |grant| {
            crate::db::create_company(grant, &company, &"Owner's books".parse()?, None)
        })?;
        assert!(matches!(
            create_demo_ledger(&path, None, &actor, anchor()),
            Err(CliError::Validation(_))
        ));
        let companies = crate::db::list_companies(db.read())?;
        assert_eq!(companies.len(), 1);
        assert_eq!(companies[0].name, "Owner's books");
        Ok(())
    }

    #[test]
    fn demo_data_populates_and_balances() -> Result<(), Box<dyn std::error::Error>> {
        let db = Db::open_in_memory()?;
        seed_companies(&db, &fixture_actor("initializer"))?;
        populate_demo_data(&db, anchor())?;

        // Verify all three companies exist
        let companies = crate::db::list_companies(db.read())?;
        assert_eq!(companies.len(), 3);

        let expected_accounts = [
            ("acme-consulting", 18),
            ("acme-products", 10),
            ("personal", 14),
        ];

        for (slug, expected_count) in &expected_accounts {
            // Verify accounts exist
            let scope = crate::db::companies::Company::bind(db.read(), slug.parse()?)?;
            let accounts = crate::db::list_accounts(
                &scope,
                &crate::db::ListAccountParams {
                    type_filter: None,
                    name_filter: None,
                },
            )?;
            assert_eq!(
                accounts.len(),
                *expected_count,
                "{slug} should have {expected_count} accounts"
            );

            // Verify trial balance is balanced
            let balances = crate::db::compute_trial_balance(
                &crate::db::companies::Company::bind(db.read(), slug.parse()?)?,
                None,
                None,
                None,
                beankeeper::types::Currency::USD,
            )?;
            let total_debits: i64 = balances.iter().map(|b| b.debit_total).sum();
            let total_credits: i64 = balances.iter().map(|b| b.credit_total).sum();
            assert_eq!(
                total_debits, total_credits,
                "{slug}: trial balance must be balanced (dr={total_debits} cr={total_credits})"
            );
            assert!(total_debits > 0, "{slug}: should have non-zero balances");
        }
        Ok(())
    }

    #[test]
    fn demo_intercompany_correlations_are_linked() -> Result<(), Box<dyn std::error::Error>> {
        let db = Db::open_in_memory()?;
        seed_companies(&db, &fixture_actor("initializer"))?;
        populate_demo_data(&db, anchor())?;

        // No orphaned correlations — every intercompany pair should be fully linked
        let orphans =
            crate::db::find_orphaned_correlations(db.read(), crate::db::companies::AllCompanies)?;
        assert!(
            orphans.is_empty(),
            "expected no orphaned correlations, found {}: {orphans:?}",
            orphans.len()
        );
        Ok(())
    }

    pub(super) type Fingerprint = Vec<(String, NaiveDate, String, i64, i64)>;
    pub(super) type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

    /// Dates, descriptions and per-account totals; IDs and timestamps vary by run.
    pub(super) fn fingerprint(db: &Db, currencies: &[Currency]) -> TestResult<Fingerprint> {
        VerifiedLedger::read(db)?;
        let mut fingerprint = Vec::new();
        for company in crate::db::list_companies(db.read())? {
            let scope = crate::db::companies::Company::bind(db.read(), company.slug.clone())?;
            let rows = crate::db::list_transactions(
                &scope,
                &crate::db::ListTransactionParams {
                    limit: 1_000,
                    ..Default::default()
                },
            )?;
            assert!(rows.len() < 1_000, "fingerprint must see every posting");
            fingerprint.extend(
                rows.into_iter()
                    .map(|row| (company.slug.to_string(), row.date, row.description, 0, 0)),
            );
            for &currency in currencies {
                let balances =
                    crate::db::compute_trial_balance(&scope, None, None, None, currency)?;
                fingerprint.extend(balances.into_iter().map(|row| {
                    let label = format!("{currency} {}", row.code);
                    let date = NaiveDate::default();
                    (
                        company.slug.to_string(),
                        date,
                        label,
                        row.debit_total,
                        row.credit_total,
                    )
                }));
            }
        }
        fingerprint.sort();
        Ok(fingerprint)
    }

    /// Revenue and expense accounts with entries in the window.
    pub(super) fn activity(
        db: &Db,
        slug: &str,
        (from, to): (NaiveDate, NaiveDate),
        currency: Currency,
    ) -> TestResult<Vec<crate::db::BalanceRow>> {
        let scope = crate::db::companies::Company::bind(db.read(), slug.parse()?)?;
        Ok(
            crate::db::compute_trial_balance(&scope, None, Some(from), Some(to), currency)?
                .into_iter()
                .filter(|row| {
                    matches!(
                        row.account_type,
                        beankeeper::types::AccountType::Revenue
                            | beankeeper::types::AccountType::Expense
                    ) && row.debit_total + row.credit_total > 0
                })
                .collect(),
        )
    }

    /// This month, the prior month and the year to date, ending at the anchor.
    pub(super) fn current_periods(
        anchor: DemoAnchor,
    ) -> TestResult<[(&'static str, (NaiveDate, NaiveDate)); 3]> {
        use chrono::Datelike;

        let date = anchor.date();
        let month_start = anchor.month_day(0, 1);
        let prior_end = month_start.pred_opt().ok_or("prior month")?;
        let year_start = NaiveDate::from_ymd_opt(date.year(), 1, 1).ok_or("year start")?;
        Ok([
            ("this month", (month_start, date)),
            ("prior month", (anchor.month_day(1, 1), prior_end)),
            ("year to date", (year_start, date)),
        ])
    }

    fn walkthrough(anchor: DemoAnchor) -> TestResult<(Db, Fingerprint)> {
        let db = Db::open_in_memory()?;
        seed_companies(&db, &fixture_actor("initializer"))?;
        populate_demo_data(&db, anchor)?;
        let fingerprint = fingerprint(&db, &[Currency::USD])?;
        Ok((db, fingerprint))
    }

    #[test]
    fn walkthrough_is_dated_from_the_anchor_and_deterministic() -> TestResult<()> {
        // Month end, leap day, the first day of a year and a mid-January anchor.
        for (year, month, day) in [(2026, 3, 31), (2028, 2, 29), (2027, 1, 1), (2027, 1, 15)] {
            let date = NaiveDate::from_ymd_opt(year, month, day).ok_or("anchor")?;
            let anchor = DemoAnchor::new(date);
            let (db, first) = walkthrough(anchor)?;
            let (_, second) = walkthrough(anchor)?;
            assert_eq!(first, second, "{date}: generation must be deterministic");
            assert!(
                first.iter().all(|row| row.1 <= date),
                "{date}: no posting may follow the anchor"
            );
            for slug in ["acme-consulting", "acme-products", "personal"] {
                for (period, window) in current_periods(anchor)? {
                    assert!(
                        !activity(&db, slug, window, Currency::USD)?.is_empty(),
                        "{date}: {slug} has no income or expenses for {period}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn walkthrough_invoices_cover_each_aging_state() -> Result<(), Box<dyn std::error::Error>> {
        use crate::db::documents::{DocumentKind, DocumentSettlementStatus, open_items_as_of};

        let anchor = anchor();
        let (db, _) = walkthrough(anchor)?;
        let scope = crate::db::companies::Company::bind(db.read(), "acme-consulting".parse()?)?;
        let open = open_items_as_of(&scope, anchor.date())?;
        let find = |number: &str| {
            open.iter()
                .find(|item| item.document.number.as_str() == number)
        };
        assert!(
            find("INV-101").is_none_or(|item| item.status == DocumentSettlementStatus::Paid),
            "the invoice is paid"
        );
        let overdue = find("INV-102").ok_or("overdue invoice")?;
        assert_eq!(overdue.days_overdue, 18);
        assert_eq!(
            overdue.document.counterparty.name.as_str(),
            "Initech (fictional)"
        );
        let partial = find("INV-103").ok_or("partly paid invoice")?;
        assert_eq!(partial.status, DocumentSettlementStatus::Partial);
        assert_eq!(partial.open_minor, 350_000);
        assert_eq!(partial.days_overdue, 0);
        let current = find("INV-104").ok_or("invoice not yet due")?;
        assert_eq!(current.status, DocumentSettlementStatus::Open);
        assert!(NaiveDate::from(current.document.due_date) > anchor.date());
        let bill = find("BILL-202").ok_or("open bill")?;
        assert_eq!(bill.document.kind, DocumentKind::Bill);
        assert!(
            find("BILL-201").is_none_or(|item| item.status == DocumentSettlementStatus::Paid),
            "the bill is paid"
        );
        Ok(())
    }
}
