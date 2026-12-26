-- Zero-cash statement rows, lot restorations, and lot-aware trade reversals.
-- Append-only: updates, deletes, and replacement inserts are rejected.

CREATE TABLE IF NOT EXISTS statement_zero_cash_rows (
    company_slug TEXT NOT NULL REFERENCES companies(slug),
    reference TEXT NOT NULL,
    date TEXT NOT NULL,
    description TEXT NOT NULL,
    account TEXT NOT NULL,
    PRIMARY KEY (company_slug, reference),
    FOREIGN KEY (company_slug, account) REFERENCES accounts(company_slug, code)
);

CREATE TABLE IF NOT EXISTS lot_restorations (
    id TEXT PRIMARY KEY NOT NULL,
    company_slug TEXT NOT NULL,
    lot_id TEXT NOT NULL,
    quantity TEXT NOT NULL,
    cost_basis INTEGER NOT NULL CHECK (cost_basis >= 0),
    date TEXT NOT NULL,
    transaction_id INTEGER NOT NULL REFERENCES transactions(id),
    UNIQUE (lot_id, transaction_id),
    FOREIGN KEY (lot_id, company_slug) REFERENCES investment_lots(id, company_slug)
);
CREATE INDEX IF NOT EXISTS idx_lot_restorations_lot ON lot_restorations(lot_id, date);

CREATE TABLE IF NOT EXISTS investment_trade_reversals (
    original_transaction_id INTEGER PRIMARY KEY NOT NULL REFERENCES transactions(id),
    reversal_transaction_id INTEGER NOT NULL UNIQUE REFERENCES transactions(id),
    company_slug TEXT NOT NULL REFERENCES companies(slug)
);
