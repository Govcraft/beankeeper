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
