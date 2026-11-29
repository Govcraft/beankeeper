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

`bk report aging` (method `specific`, the default), settlement-mode
reconciliation and the summary's aged-balance attention items match a payment
to the charge named in its `applies_to` metadata. The link points from the
payment to its charge; a tag shared by both links nothing. `--method fifo`
ignores links and applies every payment to the oldest charges. Each target
resolves against every posted transaction in the company:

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

Choose the link by how the invoice was recorded:

- A typed invoice or bill (`document draft` and `document issue`): allocate the
  payment with `document allocate` or MCP `document_allocate`, which applies it
  to several documents in one call. `document aging` ages these by due date.
- A journal-only charge: post the payment with `applies_to` in its metadata.
  `applies_to` is reserved, so `txn meta set` cannot add it later; link an
  already posted payment with `txn link PAYMENT CHARGE --kind payment`.
