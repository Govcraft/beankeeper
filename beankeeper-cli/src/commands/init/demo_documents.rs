//! Fictional customers, vendors, typed invoices and bills for demo books.
//!
//! Every write uses the same audited counterparty and document operations as
//! the CLI and MCP tools, so the demo shows the current way to record open items.

use chrono::NaiveDate;

use crate::{
    db::{
        Actor, Db,
        amounts::PositiveMinorUnits,
        audit::{
            corrections::bookkeeping::{Party, Submission},
            counterparties::PartyMutationResult,
            documents::{self, DocumentMutation, DocumentOutcome},
        },
        companies::CompanySlug,
        counterparties::{ContactDetails, CounterpartyId, CounterpartyRole, PaymentTerms},
        documents::{
            AllocateItem, DocumentDraft, DocumentId, DocumentKind, DocumentLine, DueDate, UnitPrice,
        },
        ids::TransactionId,
    },
    error::CliError,
};

/// One company's directory and open items, written as the demo actor.
pub(super) struct OpenItems<'a> {
    pub(super) db: &'a Db,
    pub(super) actor: &'a Actor,
    pub(super) company: &'a CompanySlug,
}

/// Terms of one single-line invoice or bill.
pub(super) struct DemoDocument<'a> {
    pub(super) kind: DocumentKind,
    pub(super) number: &'a str,
    pub(super) party: &'a CounterpartyId,
    /// Receivable asset for an invoice, payable liability for a bill.
    pub(super) control: &'a str,
    /// Revenue account for an invoice, expense account for a bill.
    pub(super) account: &'a str,
    pub(super) description: &'a str,
    pub(super) amount: PositiveMinorUnits,
    pub(super) issued: NaiveDate,
    /// An explicit due date. Without one, the party's payment terms apply.
    pub(super) due: Option<NaiveDate>,
}

impl OpenItems<'_> {
    /// Create a fictional customer or vendor with net payment terms.
    pub(super) fn party(
        &self,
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
        match (Party::Create { details }).submit(self.db, self.actor, self.company)? {
            Submission::Applied(PartyMutationResult::Record { party, .. }) => {
                Ok(party.id().clone())
            }
            Submission::Applied(PartyMutationResult::Association { .. })
            | Submission::Pending(_) => Err(unexpected("counterparty creation")),
        }
    }

    /// Link an existing journal posting to a customer or vendor.
    pub(super) fn associate(
        &self,
        party: &CounterpartyId,
        transaction: TransactionId,
    ) -> Result<(), CliError> {
        match (Party::Associate {
            id: party.clone(),
            transaction,
        })
        .submit(self.db, self.actor, self.company)?
        {
            Submission::Applied(_) => Ok(()),
            Submission::Pending(_) => Err(unexpected("counterparty association")),
        }
    }

    /// Draft and issue a document, posting its journal on the issue date.
    pub(super) fn issue(&self, document: &DemoDocument<'_>) -> Result<DocumentId, CliError> {
        let draft = DocumentDraft {
            kind: document.kind,
            number: document.number.parse()?,
            counterparty_id: document.party.clone(),
            control_account: account(document.control)?,
            due_date: document.due.map(DueDate::from),
            lines: vec![DocumentLine {
                description: document.description.parse()?,
                quantity: "1".parse()?,
                unit_price_minor: UnitPrice::from(document.amount),
                account: account(document.account)?,
                tax: None,
            }],
        };
        let id = match self.submit(DocumentMutation::Draft(draft))? {
            DocumentOutcome::Document { record, .. } => record.id,
            _ => return Err(unexpected("document draft")),
        };
        match self.submit(DocumentMutation::Issue(id.clone(), document.issued))? {
            DocumentOutcome::Document { .. } => Ok(id),
            _ => Err(unexpected("document issue")),
        }
    }

    /// Apply part or all of a posted payment to one issued document.
    pub(super) fn allocate(
        &self,
        payment: TransactionId,
        on: NaiveDate,
        document: &DocumentId,
        amount: PositiveMinorUnits,
    ) -> Result<(), CliError> {
        let items = vec![AllocateItem {
            document_id: document.clone(),
            amount_minor: amount,
        }];
        match self.submit(DocumentMutation::Allocate(payment, on, items))? {
            DocumentOutcome::Allocations { .. } => Ok(()),
            _ => Err(unexpected("payment allocation")),
        }
    }

    fn submit(&self, mutation: DocumentMutation) -> Result<DocumentOutcome, CliError> {
        documents::submit(self.db, self.actor, self.company, mutation)
    }
}

fn account(code: &str) -> Result<beankeeper::types::AccountCode, CliError> {
    code.parse()
        .map_err(|error| CliError::Validation(format!("invalid demo account {code}: {error}")))
}

fn unexpected(step: &str) -> CliError {
    CliError::General(format!("demo {step} did not apply directly"))
}
