use schemars::JsonSchema;
use serde::Deserialize;

use super::{InventoryRequest, Work};
use crate::{
    commands::reference::TransactionReference,
    db::{
        audit::inventory::{LinkRequest, MovementRequest},
        companies::CompanySlug,
        documents::DocumentId,
        inventory::{
            DocumentLineNumber, InventoryItemId, ItemTerms, MovementInput, StockMovementId,
            StockQuantity,
        },
    },
    mcp::input_values::Text,
    request::CalendarDateArg,
};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StockRegisterInput {
    company: Text<CompanySlug>,
    /// Definition of the stock item: SKU, name, unit, currency and its four posting accounts.
    /// Registering identical terms again returns the existing item.
    terms: ItemTerms,
}

impl From<StockRegisterInput> for InventoryRequest {
    fn from(input: StockRegisterInput) -> Self {
        Self {
            company: input.company.into_inner(),
            work: Work::Register(Box::new(input.terms)),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct MoveTerms {
    /// Inventory item ID (`item_...`) returned by `inventory_register` and listed by
    /// `inventory_list`.
    item: InventoryItemId,
    /// Quantity moved, in the item's unit, as a positive decimal string with at most six
    /// decimal places, such as "12.5". Always positive; the movement kind sets the direction.
    quantity: StockQuantity,
    /// Movement date as YYYY-MM-DD, used as the journal's posting date. It cannot be earlier
    /// than the item's latest recorded movement.
    date: CalendarDateArg,
    /// Unique reference for this movement and its journal, such as RCPT-1001. Repeating it
    /// with an identical request returns the recorded movement; a different request fails.
    reference: Text<TransactionReference>,
    /// What happened to the stock. Set `kind` to `receipt`, `issue`, `customer_return`,
    /// `supplier_return`, `count_in` or `count_out` and supply that kind's fields.
    movement: MovementInput,
}

impl From<MoveTerms> for MovementRequest {
    fn from(input: MoveTerms) -> Self {
        Self {
            item: input.item,
            quantity: input.quantity,
            on: input.date.into(),
            reference: input.reference.into_inner(),
            input: input.movement,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StockMoveInput {
    company: Text<CompanySlug>,
    /// The stock movement to record: item, quantity, date, reference and the movement kind
    /// with its details.
    request: MoveTerms,
}

impl From<StockMoveInput> for InventoryRequest {
    fn from(input: StockMoveInput) -> Self {
        Self {
            company: input.company.into_inner(),
            work: Work::Move(Box::new(input.request.into())),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StockItemSelector {
    company: Text<CompanySlug>,
    /// Inventory item ID (`item_...`) returned by `inventory_register` and listed by
    /// `inventory_list`.
    id: InventoryItemId,
}

impl From<StockItemSelector> for InventoryRequest {
    fn from(input: StockItemSelector) -> Self {
        Self {
            company: input.company.into_inner(),
            work: Work::Show(input.id),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StockMovementSelector {
    company: Text<CompanySlug>,
    /// Stock movement ID (`stockmove_...`) returned by `inventory_move` and listed by
    /// `inventory_movements`.
    id: StockMovementId,
}

impl From<StockMovementSelector> for InventoryRequest {
    fn from(input: StockMovementSelector) -> Self {
        Self {
            company: input.company.into_inner(),
            work: Work::Movement(input.id),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StockHistoryInput {
    company: Text<CompanySlug>,
    /// Inventory item ID (`item_...`) whose movements to list, returned by `inventory_register`
    /// and listed by `inventory_list`.
    item: InventoryItemId,
    /// Cutoff date as YYYY-MM-DD. Lists up to 100 movements dated on or before it, newest
    /// first. Required.
    as_of: CalendarDateArg,
}

impl From<StockHistoryInput> for InventoryRequest {
    fn from(input: StockHistoryInput) -> Self {
        Self {
            company: input.company.into_inner(),
            work: Work::Movements(input.item, input.as_of.into()),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StockLinkInput {
    company: Text<CompanySlug>,
    /// Stock movement ID (`stockmove_...`) of a receipt to match to a bill line, or of an issue
    /// to match to an invoice line. Returned by `inventory_move` and listed by
    /// `inventory_movements`.
    movement: StockMovementId,
    /// Document ID (`doc_...`) of the issued vendor bill, for a receipt, or issued sales invoice,
    /// for an issue. Listed by `document_list`.
    document: DocumentId,
    /// Line number on the document, counting from 1 in the order `document_show` lists its
    /// lines. From 1 to 1000.
    line: DocumentLineNumber,
    /// Date of the match as YYYY-MM-DD. It cannot be earlier than the document's issue date or
    /// the movement date.
    date: CalendarDateArg,
}

impl From<StockLinkInput> for InventoryRequest {
    fn from(input: StockLinkInput) -> Self {
        Self {
            company: input.company.into_inner(),
            work: Work::MatchDocument(LinkRequest {
                movement: input.movement,
                document: input.document,
                line: input.line,
                on: input.date.into(),
            }),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StockValuationInput {
    company: Text<CompanySlug>,
    /// Valuation date as YYYY-MM-DD. FIFO lots and stock account balances are measured as of
    /// this date. Required.
    as_of: CalendarDateArg,
}

impl From<StockValuationInput> for InventoryRequest {
    fn from(input: StockValuationInput) -> Self {
        Self {
            company: input.company.into_inner(),
            work: Work::Valuation(input.as_of.into()),
        }
    }
}
