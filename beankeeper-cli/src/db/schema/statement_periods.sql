-- Statements may cover any inclusive range of dates, not only a calendar month.
CREATE TABLE statement_reconciliations_v65 (
    receipt INTEGER PRIMARY KEY REFERENCES audit_log(id),
    -- Historical identifiers remain valid if an unused account is later deleted.
    company_slug TEXT NOT NULL,
    account TEXT NOT NULL,
    currency TEXT NOT NULL,
    period_start TEXT NOT NULL,
    period_end TEXT NOT NULL,
    statement_ref TEXT CHECK(length(trim(statement_ref)) > 0),
    opening_balance INTEGER NOT NULL,
    statement_ending_balance INTEGER NOT NULL,
    cleared_net INTEGER NOT NULL,
    prior_statement INTEGER REFERENCES statement_reconciliations_v65(receipt),
    previous_cutoff TEXT,
    previous_period_event INTEGER REFERENCES audit_log(id),
    close_event INTEGER REFERENCES audit_log(id),
    undo_receipt INTEGER UNIQUE REFERENCES audit_log(id),
    restore_event INTEGER UNIQUE REFERENCES audit_log(id),
    restored_period_event INTEGER REFERENCES audit_log(id),
    CHECK(period_start IS date(period_start) AND period_end IS date(period_end)
        AND period_start <= period_end),
    CHECK(typeof(opening_balance + cleared_net) = 'integer'
        AND statement_ending_balance = opening_balance + cleared_net),
    CHECK(close_event IS NOT NULL OR (previous_cutoff IS NULL AND previous_period_event IS NULL)),
    CHECK(restore_event IS NULL OR (undo_receipt IS NOT NULL AND close_event IS NOT NULL)),
    CHECK(restored_period_event IS NULL OR restore_event IS NOT NULL)
) STRICT;

INSERT INTO statement_reconciliations_v65 (
    receipt, company_slug, account, currency, period_start, period_end, statement_ref,
    opening_balance, statement_ending_balance, cleared_net, prior_statement,
    previous_cutoff, previous_period_event, close_event,
    undo_receipt, restore_event, restored_period_event
)
SELECT receipt, company_slug, account, currency, period_start, period_end, statement_ref,
    opening_balance, statement_ending_balance, cleared_net, prior_statement,
    previous_cutoff, previous_period_event, close_event,
    undo_receipt, restore_event, restored_period_event
FROM statement_reconciliations ORDER BY receipt;

-- Members refer to their statement, so they are set aside while it is replaced.
CREATE TABLE statement_members_v65 AS SELECT * FROM statement_reconciliation_clearings;
DELETE FROM statement_reconciliation_clearings;
DROP TABLE statement_reconciliations;
ALTER TABLE statement_reconciliations_v65 RENAME TO statement_reconciliations;
INSERT INTO statement_reconciliation_clearings (
    statement_id, clearing_id, locked_clearing_id, entry_id, signed_amount,
    cleared_on, posted_on, previously_reconciled_on
)
SELECT statement_id, clearing_id, locked_clearing_id, entry_id, signed_amount,
    cleared_on, posted_on, previously_reconciled_on
FROM statement_members_v65;
DROP TABLE statement_members_v65;

CREATE UNIQUE INDEX idx_statement_reconciliations
    ON statement_reconciliations(company_slug, account, currency, period_end)
    WHERE undo_receipt IS NULL;
