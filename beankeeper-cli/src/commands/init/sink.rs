//! The requests a demo generator makes, and the ledger that carries them out.
//!
//! Generators describe the books as a sequence of requests to a [`DemoSink`].
//! What they request depends only on the profile and the anchor, so tests can
//! record the requests for any anchor without a database. [`LedgerSink`] writes
//! each request with the same audited operations as the CLI and MCP tools.

use beankeeper::types::{AccountType, CashClass, Currency};
use chrono::NaiveDate;

use crate::{
    db::{
        self, Actor, CreateAccountParams, Db, PostResult,
        amounts::PositiveMinorUnits,
        audit::{
            self as ledger_audit,
            corrections::bookkeeping::{Party, Submission},
            counterparties::PartyMutationResult,
            documents::{self, DocumentMutation, DocumentOutcome},
            setup::books::{BookPurpose, BookSettings},
        },
        companies::{Company, CompanySlug},
        counterparties::{ContactDetails, CounterpartyId, CounterpartyRole, PaymentTerms},
        documents::{
            AllocateItem, DocumentDraft, DocumentId, DocumentKind, DocumentLine, DueDate, UnitPrice,
        },
        ids::TransactionId,
        investments, rules, schedules,
        transactions::{ConflictStrategy, PostEntryParams, PostTransactionParams},
    },
    error::CliError,
    identity::{Admin, Budget, Granted, Post, Reconcile},
};

/// One balanced journal to post.
pub(super) struct Journal<'a, T> {
    pub(super) company: &'a CompanySlug,
    pub(super) description: &'a str,
    pub(super) date: NaiveDate,
    pub(super) currency: Currency,
    pub(super) entries: &'a [PostEntryParams],
    pub(super) reference: Option<&'a str>,
    /// The intercompany partner posted earlier.
    pub(super) correlate: Option<T>,
    pub(super) metadata: Option<&'a str>,
}

/// Terms of one single-line invoice or bill.
pub(super) struct Document<'a, P> {
    pub(super) kind: DocumentKind,
    pub(super) number: &'a str,
    pub(super) party: &'a P,
    /// Receivable asset for an invoice, payable liability for a bill.
    pub(super) control: &'a str,
    /// Revenue account for an invoice, expense account for a bill.
    pub(super) account: &'a str,
    pub(super) description: &'a str,
    pub(super) amount: PositiveMinorUnits,
    pub(super) issued: NaiveDate,
}

/// An account in a company's chart.
pub(super) struct Account<'a> {
    pub(super) code: &'a str,
    pub(super) name: &'a str,
    pub(super) kind: AccountType,
    pub(super) tax: Option<&'a str>,
}

/// Feature examples other than journals and open items.
pub(super) enum Feature<'a> {
    Budget {
        account: &'a str,
        currency: Currency,
        year: i32,
        annual_minor: i64,
        notes: Option<&'a str>,
    },
    Rule(rules::RuleTerms),
    Schedule(schedules::CreateScheduleParams),
    Security(investments::SecurityParams),
    Buy(investments::BuyParams),
    Sell(investments::SellParams),
    Price(investments::PriceParams),
}

/// Part of one account's line in a posted journal, cleared on a statement.
pub(super) struct Clearing<'a> {
    pub(super) account: &'a str,
    pub(super) amount: PositiveMinorUnits,
    pub(super) date: NaiveDate,
    pub(super) statement: &'a str,
}

/// Everything a demo generator asks the books to record.
pub(super) trait DemoSink {
    /// A posted journal.
    type Txn: Copy;
    /// A customer or vendor.
    type Party;
    /// An issued invoice or bill.
    type Doc;

    /// Create a company as the initializer, the caller that creates the demo.
    fn company(
        &self,
        slug: &CompanySlug,
        name: &str,
        description: Option<&str>,
    ) -> Result<(), CliError>;

    /// Record a new book's purpose and functional currency as the initializer.
    fn book_profile(
        &self,
        slug: &CompanySlug,
        purpose: BookPurpose,
        currency: Currency,
    ) -> Result<(), CliError>;

    fn account(&self, slug: &CompanySlug, account: &Account<'_>) -> Result<(), CliError>;

    fn cash_class(&self, slug: &CompanySlug, code: &str, class: CashClass) -> Result<(), CliError>;

    fn post(&self, journal: &Journal<'_, Self::Txn>) -> Result<Self::Txn, CliError>;

    /// Create a fictional customer or vendor with net payment terms in days.
    fn party(
        &self,
        slug: &CompanySlug,
        name: &str,
        role: CounterpartyRole,
        terms_days: u16,
    ) -> Result<Self::Party, CliError>;

    /// Link a posted journal to a customer or vendor.
    fn associate(
        &self,
        slug: &CompanySlug,
        party: &Self::Party,
        txn: Self::Txn,
    ) -> Result<(), CliError>;

    /// Draft and issue a document, posting its journal on the issue date. The
    /// party's payment terms set the due date.
    fn issue(
        &self,
        slug: &CompanySlug,
        document: &Document<'_, Self::Party>,
    ) -> Result<Self::Doc, CliError>;

    /// Apply part or all of a posted payment to one issued document.
    fn allocate(
        &self,
        slug: &CompanySlug,
        payment: Self::Txn,
        on: NaiveDate,
        document: &Self::Doc,
        amount: PositiveMinorUnits,
    ) -> Result<(), CliError>;

    fn feature(&self, slug: &CompanySlug, feature: Feature<'_>) -> Result<(), CliError>;

    fn clear(
        &self,
        slug: &CompanySlug,
        txn: Self::Txn,
        clearing: &Clearing<'_>,
    ) -> Result<(), CliError>;
}

/// Writes demo requests to a ledger through its audited operations.
pub(super) struct LedgerSink<'a> {
    pub(super) db: &'a Db,
    /// The caller creating the demo, who creates its companies and profiles.
    pub(super) initializer: &'a Actor,
    /// The synthetic actor that records generated activity.
    pub(super) demo: Actor,
}

impl LedgerSink<'_> {
    fn submit(
        &self,
        company: &CompanySlug,
        mutation: DocumentMutation,
    ) -> Result<DocumentOutcome, CliError> {
        documents::submit(self.db, &self.demo, company, mutation)
    }
}

impl DemoSink for LedgerSink<'_> {
    type Txn = TransactionId;
    type Party = CounterpartyId;
    type Doc = DocumentId;

    fn company(
        &self,
        slug: &CompanySlug,
        name: &str,
        description: Option<&str>,
    ) -> Result<(), CliError> {
        let name = name.parse()?;
        Granted::<Admin>::with_db(self.db, self.initializer, |grant| {
            db::create_company(grant, slug, &name, description)
        })?;
        Ok(())
    }

    fn book_profile(
        &self,
        slug: &CompanySlug,
        purpose: BookPurpose,
        currency: Currency,
    ) -> Result<(), CliError> {
        let settings = BookSettings {
            purpose,
            base_currency: currency,
            fiscal_year_start: "01-01".parse()?,
        };
        Granted::<Admin>::with_db(self.db, self.initializer, |grant| {
            ledger_audit::setup::books::initialize_as_admin(grant, slug, settings)
        })?;
        Ok(())
    }

    fn account(&self, slug: &CompanySlug, account: &Account<'_>) -> Result<(), CliError> {
        Granted::<Admin>::with_db(self.db, &self.demo, |grant| {
            db::create_account(
                grant,
                &CreateAccountParams {
                    company_slug: slug,
                    code: account.code,
                    name: account.name,
                    account_type: account.kind,
                    default_tax_category: account.tax,
                },
            )
        })?;
        Ok(())
    }

    fn cash_class(&self, slug: &CompanySlug, code: &str, class: CashClass) -> Result<(), CliError> {
        ledger_audit::cash_classification::submit(
            self.db,
            &self.demo,
            slug,
            account_code(code)?,
            class,
        )?;
        Ok(())
    }

    fn post(&self, journal: &Journal<'_, TransactionId>) -> Result<TransactionId, CliError> {
        Granted::<Post>::with_db(self.db, &self.demo, |grant| {
            db::post_transaction(
                grant,
                &PostTransactionParams {
                    company_slug: journal.company,
                    description: journal.description,
                    metadata: journal.metadata,
                    currency: journal.currency,
                    date: journal.date,
                    entries: journal.entries,
                    correlate: journal.correlate.map(Into::into),
                    reference: journal.reference,
                    on_conflict: ConflictStrategy::Error,
                    actor: &self.demo,
                },
            )
        })
        .map(|result| match result {
            PostResult::Created(id) | PostResult::Skipped(id) => id,
        })
    }

    fn party(
        &self,
        slug: &CompanySlug,
        name: &str,
        role: CounterpartyRole,
        terms_days: u16,
    ) -> Result<CounterpartyId, CliError> {
        let details = ContactDetails {
            name: name.parse()?,
            role,
            email: None,
            address: None,
            payment_terms: Some(PaymentTerms::try_from(terms_days)?),
        };
        match (Party::Create { details }).submit(self.db, &self.demo, slug)? {
            Submission::Applied(PartyMutationResult::Record { party, .. }) => {
                Ok(party.id().clone())
            }
            Submission::Applied(PartyMutationResult::Association { .. })
            | Submission::Pending(_) => Err(unexpected("counterparty creation")),
        }
    }

    fn associate(
        &self,
        slug: &CompanySlug,
        party: &CounterpartyId,
        txn: TransactionId,
    ) -> Result<(), CliError> {
        match (Party::Associate {
            id: party.clone(),
            transaction: txn,
        })
        .submit(self.db, &self.demo, slug)?
        {
            Submission::Applied(_) => Ok(()),
            Submission::Pending(_) => Err(unexpected("counterparty association")),
        }
    }

    fn issue(
        &self,
        slug: &CompanySlug,
        document: &Document<'_, CounterpartyId>,
    ) -> Result<DocumentId, CliError> {
        let draft = DocumentDraft {
            kind: document.kind,
            number: document.number.parse()?,
            counterparty_id: document.party.clone(),
            control_account: account_code(document.control)?,
            due_date: None::<DueDate>,
            lines: vec![DocumentLine {
                description: document.description.parse()?,
                quantity: "1".parse()?,
                unit_price_minor: UnitPrice::from(document.amount),
                account: account_code(document.account)?,
                // A line carries only a VAT code. Document postings have no
                // tax category, so tagged examples are separate journals.
                tax: None,
            }],
        };
        let id = match self.submit(slug, DocumentMutation::Draft(draft))? {
            DocumentOutcome::Document { record, .. } => record.id,
            _ => return Err(unexpected("document draft")),
        };
        match self.submit(slug, DocumentMutation::Issue(id.clone(), document.issued))? {
            DocumentOutcome::Document { .. } => Ok(id),
            _ => Err(unexpected("document issue")),
        }
    }

    fn allocate(
        &self,
        slug: &CompanySlug,
        payment: TransactionId,
        on: NaiveDate,
        document: &DocumentId,
        amount: PositiveMinorUnits,
    ) -> Result<(), CliError> {
        let items = vec![AllocateItem {
            document_id: document.clone(),
            amount_minor: amount,
        }];
        match self.submit(slug, DocumentMutation::Allocate(payment, on, items))? {
            DocumentOutcome::Allocations { .. } => Ok(()),
            _ => Err(unexpected("payment allocation")),
        }
    }

    fn feature(&self, slug: &CompanySlug, feature: Feature<'_>) -> Result<(), CliError> {
        let (db, actor) = (self.db, &self.demo);
        match feature {
            Feature::Budget {
                account,
                currency,
                year,
                annual_minor,
                notes,
            } => Granted::<Budget>::with_db(db, actor, |grant| {
                ledger_audit::set_annual_budget(
                    grant,
                    &db::SetAnnualBudgetParams {
                        company_slug: slug,
                        account_code: account,
                        currency,
                        year,
                        annual_amount: annual_minor,
                        notes,
                    },
                )
                .map(drop)
            }),
            Feature::Rule(terms) => Granted::<Post>::with_db(db, actor, |grant| {
                rules::create_rule(grant, slug, terms).map(drop)
            }),
            Feature::Schedule(params) => Granted::<Post>::with_db(db, actor, |grant| {
                schedules::create_schedule(grant, slug, &params).map(drop)
            }),
            Feature::Security(params) => Granted::<Post>::with_db(db, actor, |grant| {
                investments::create_security(grant, slug, &params).map(drop)
            }),
            Feature::Buy(params) => Granted::<Post>::with_db(db, actor, |grant| {
                investments::buy(grant, slug, &params).map(drop)
            }),
            Feature::Sell(params) => Granted::<Post>::with_db(db, actor, |grant| {
                investments::sell(grant, slug, &params).map(drop)
            }),
            Feature::Price(params) => Granted::<Post>::with_db(db, actor, |grant| {
                investments::record_price(grant, slug, &params).map(drop)
            }),
        }
    }

    fn clear(
        &self,
        slug: &CompanySlug,
        txn: TransactionId,
        clearing: &Clearing<'_>,
    ) -> Result<(), CliError> {
        let (_, entries) = db::get_transaction(&Company::bind(self.db.read(), slug.clone())?, txn)?;
        for entry in entries
            .iter()
            .filter(|entry| entry.account_code == clearing.account)
        {
            Granted::<Reconcile>::with_db(self.db, &self.demo, |grant| {
                ledger_audit::clear_entry(
                    grant,
                    &ledger_audit::ClearRequest {
                        company_slug: slug,
                        transaction_id: txn,
                        entry_id: entry.id,
                        amount: Some(clearing.amount),
                        date: clearing.date,
                        statement: Some(clearing.statement),
                        status: db::clearings::ClearingStatus::Cleared,
                    },
                )
            })?;
        }
        Ok(())
    }
}

fn account_code(code: &str) -> Result<beankeeper::types::AccountCode, CliError> {
    code.parse()
        .map_err(|error| CliError::Validation(format!("invalid demo account {code}: {error}")))
}

fn unexpected(step: &str) -> CliError {
    CliError::General(format!("demo {step} did not apply directly"))
}
