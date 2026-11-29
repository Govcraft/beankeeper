# Reports on the demo books

The sample transactions cover January through March 2025. Use those dates in
the CLI or MCP report filters. The [demo walkthrough](../README.md#demo-mode)
has example commands and the three company slugs.

The `demo` actor identifies generated audit activity and appears as `posted_by`
on every generated posting. Those postings also carry
`{"beankeeper_source":"demo"}` in their transaction metadata. Company creation
and one ledger-wide `demo_seed` audit event record the initializer's actor.
The audit timestamps record the actual write time. The transaction dates remain
in 2025.

Find the initialization event with `bk --db demo.db audit log --action demo_seed`
or MCP `audit_log` with `{"action":"demo_seed"}`. Inspect generated postings
with `bk --db demo.db --company personal txn list --filter-metadata beankeeper_source=demo`
or MCP `txn_list` with `{"company":"personal","meta":["beankeeper_source=demo"]}`.

## Payment links in aging and settlement reports

`bk report aging` (whose default method is `specific`), settlement-mode
reconciliation and the summary's aged-balance attention items match a payment
to the charge it is linked to. Link it with
`bk txn link PAYMENT CHARGE --kind payment` (MCP `txn_link` with
`kind: "payment"`) or name the charge in its `applies_to` metadata. Payment
links get the same checks as metadata links and are used when present; a
metadata link that names other transactions is reported as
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
  and MCP `meta` values are strings. A malformed `txn:` value is invalid.
- A JSON integer such as `57` also names transaction 57.
- Any other string is a reference. `"#122"` is the reference `#122`, never
  transaction 122.
- A digits-only string such as `"122"` is used as a transaction ID only when no
  transaction in the company has that reference. Reports mark this as
  `integer_fallback`. Invoice numbers look the same, so link an invoice by its
  reference or by `txn:<id>`.

Every unmatched link names the transaction it resolved to in `resolved`, with
`resolved_by`. Posting and import results include `settlement_link`, which
shows what the value resolves to when it is written and warns about a link that
matches nothing or falls back to an ID. The write still succeeds, because a
payment may be recorded before its charge.
