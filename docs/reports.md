# Reports on the demo books

The sample transactions cover the current month and the two months before it,
ending on the day the demo was created. Reports that default to this month,
the year to date or today work without date filters, and the prior month is
there to compare against. The [demo walkthrough](../README.md#demo-mode) has
example commands and the three company slugs.

Customer and supplier activity uses typed invoices and bills linked to
fictional counterparties. Use `document aging` (MCP `document_aging`) for due
dates and open balances, and `report aging --group-by-counterparty` to group the
receivable account by customer. Invoices and bills post without a tax
category, so `report tax-summary` and `report schedule-c` show the tagged
journals instead: a gross-receipts retainer, a workshop fee, store sales and
their cost, supplies, contractor payments and loan interest, all dated this
month. Settlement account `1150` keeps one
journal-level charge and payment linked through `applies_to` for the account
aging and settlement reports.

The `demo` actor identifies generated audit activity and appears as `posted_by`
on every generated posting. Those postings also carry
`{"beankeeper_source":"demo"}` in their transaction metadata. Company creation
and one ledger-wide `demo_seed` audit event record the initializer's actor.
The audit timestamps record the actual write time. Transaction dates are
relative to the creation day, and none is later than it.

Find the initialization event with `bk --db demo.db audit log --action demo_seed`
or MCP `audit_log` with `{"action":"demo_seed"}`. Inspect generated postings
with `bk --db demo.db --company personal txn list --filter-metadata beankeeper_source=demo`
or MCP `txn_list` with `{"company":"personal","meta":["beankeeper_source=demo"]}`.

## Payment links in aging and settlement reports

`bk report aging` (whose default method is `specific`), settlement-mode
reconciliation and the summary's aged-balance attention items match a payment
to the charge it is linked to. Link it with
`bk txn link PAYMENT CHARGE --kind payment` (MCP `txn_link` with
`kind: "payment"`) or name the charge in its `applies_to` metadata. The link
points from the payment to its charge; a tag shared by both links nothing.
Payment links get the same checks as metadata links and are used when present;
a metadata link that names other transactions is reported as
`disagrees_with_payment_link`. `bk report aging --method fifo` ignores every
link.

Aging reports how the result was reached. `matching` gives the number of
settlements and the amount applied by link and oldest-first (FIFO), at the top
level, per account and per counterparty group, and every open item lists the
settlements applied to it in `applied[]`. The table prints a `Matching:` line
and a `Note:` when any amount was applied FIFO, since those ages assume the
oldest charges were paid first. CSV adds the four matching columns, and an
`applied` column with `--detail`.

Each metadata target resolves against every posted transaction in the company:

- `"txn:57"` names transaction 57. Use this form to link by ID, since `--meta`
  and MCP `meta` values are strings. The `txn:` prefix is reserved: from this
  release on, no new transaction reference may start with it (in any case), so
  `txn:<id>` cannot collide with a reference created from now on. A book may
  still hold an older reference that starts with `txn:`; when a posted
  transaction's reference equals the link string exactly, that reference wins
  and reports say `resolved_by: "reference"`. Any other `txn:` value that is
  not a positive ID without sign or leading zeros is invalid.
- A JSON integer such as `57` also names transaction 57.
- Any other string is a reference. `"#122"` is the reference `#122`, never
  transaction 122.
- A string that is a plain positive integer such as `"122"` (no sign, no
  leading zeros) is used as a transaction ID only when no transaction in the
  company has that reference. Reports mark this as `integer_fallback`. A
  zero-padded value such as `"0122"` is only ever a reference. Invoice numbers
  look like these, so link an invoice by its reference or by `txn:<id>`.

Every unmatched link names the transaction it resolved to in `resolved`, with
`resolved_by`. Posting and import results include `settlement_link`, which
shows what the value resolves to when it is written and warns about a link that
matches nothing or falls back to an ID. The write still succeeds, because a
payment may be recorded before its charge. A dry-run import names a target
inside the same batch by its row and reference (`batch_row`), never by the
transaction ID it would roll back. A credential that may post but not read
transactions gets only `resolved_by`, plus the transaction ID when the link
itself named one, and `details_withheld: true`.

Choose the link by how the invoice was recorded:

- A typed invoice or bill (`document draft` and `document issue`): allocate the
  payment with `document allocate` or MCP `document_allocate`, which applies it
  to several documents in one call. `document aging` ages these by due date.
- A journal-only charge: post the payment with `applies_to` in its metadata.
  `applies_to` is reserved, so `txn meta set` cannot add it later; link an
  already posted payment with `txn link PAYMENT CHARGE --kind payment`.
