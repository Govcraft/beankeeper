# Command Reference

For beankeeper-cli 0.41.0 (`bk`).

All commands accept global options: `--db PATH`, `--company SLUG`, `--json`, `--format {table|json|csv}`, `--quiet`, `--verbose`, `--no-color`, `--actor NAME`, `--agent-token TOKEN`. General options work before or after the subcommand, for example `bk report trial-balance --format json`. On import/export, use the distinct file-format options described below.

`--actor NAME` sets the label recorded in the audit trail. The CLI and MCP fall
back to `BK_ACTOR`, then the verified agent URI. Without any of those, the CLI
uses the OS user or `cli`, and MCP uses a sanitized `mcp:<client>` label or
`mcp:unknown`. See [Audit](#audit).
`--agent-token TOKEN` / `BK_AGENT_TOKEN` optionally records verified local identity;
invalid, expired or revoked supplied tokens return `UNAUTHORIZED` (exit 6).
Tokens are optional while enforcement is off (the default). With enforcement on,
missing credentials return `UNAUTHORIZED` and insufficient grants return
`FORBIDDEN` (exit 7). See [capability policy](#capability-policy).


## Database

### `bk init`

Create a new accounting database.

```bash
bk init                          # Create beankeeper.db in current directory
bk init --encrypt                # Create with passphrase encryption
bk init --path /data/books.db    # Create at specific path
bk init --demo                   # Populate with sample multi-company data
bk init --demo --as-of 2027-01-01  # Sample data ending on a chosen date
bk init --force                  # Overwrite existing database
```

`init --demo` creates three companies dated over the current month and the two
months before it, so this-month, prior-month and year-to-date reports work
without date filters. It includes fictional customers and vendors, typed
invoices (paid, overdue, partly paid and not yet due) and bills settled with
`document allocate`, an office-supplies budget, a rule, a pending rent schedule,
investment lots, tagged journals for the tax reports (documents carry no tax
category) and payee metadata, a funded loan with its first payment, and a
short-pay settlement linked by `applies_to`. No demo posting is dated after the
day it was created, or after the `--as-of` date. See the README Demo Mode
walkthrough.

### Backup and restore

`bk backup` writes a verified full snapshot, including committed WAL changes,
at the source schema version and encryption. `--force` replaces an existing
backup output. On an enforced ledger, backup requires `ledger/admin`.

```sh
bk --db books.db backup --output ledger.bk-backup
bk --db books.db restore --input ledger.bk-backup
bk --db books.db restore-undo UNDO_ID
bk --db recovered.db recover --input ledger.bk-backup
```

For encrypted books, supply the usual passphrase source. On an enforced ledger,
restore and undo require a live signed `ledger/admin` credential. A caller who
supplies a token must have that scope on any ledger. Use `--db` or a named ledger
target. In MCP, call `restore` with `input` or
`restore_undo` with `undo_id`. The input path is on the server. Both tools use
the selected live ledger and are omitted in read-only mode.

Restore verifies the standalone backup and its audit lineage, upgrades an
older backup in a private copy, and rejects newer schemas or backup files with
SQLite sidecars. The live ledger must already use the running schema. Restore
replaces bookkeeping rows in one transaction and appends a `ledger_restored`
event. The identity registry, current revocations, enforcement policy, and
existing audit rows stay in place. The audit log continues to show the full
history. Bookkeeping reads use the history selected by the restore.

Tell the owner what was restored and offer the returned `undo_id`. Undo puts
back the books from the verified snapshot saved beside the ledger and appends a
new receipt. Use the latest restore receipt before subsequent audited bookkeeping
changes. Keep the adjacent undo snapshot files with the ledger. Results include
the restore receipt, snapshot identifiers, and verification data with row counts
and a Desktop review link.

Use `bk recover` to open a full current-schema snapshot at a new file path.
It carries the snapshot's identity and audit data into the new ledger. Backup
and recovery use the CLI. Keep the passphrase and the external `attachments/`
directory separately. Snapshots include attachment records. Receipt and
document files live in that directory. Use `bk export` for accounting interchange.

### `bk verify`

Verify the entire ledger and show the evidence. The report includes per-currency
balances for each company, the recomputed audit head, row counts, and the outcome
of each check. A passing verification exits 0. A failed check exits 4 and names
the check and the affected record where available.

```bash
bk verify
bk --json verify
```

The MCP `verify` tool returns the same evidence as the CLI JSON `data` field.
See [verify JSON](json-api.md#verify).

### `bk export`

Export all data as JSON or CSV.

```bash
bk export --output-format json                # JSON to stdout
bk export --output-format csv --output backup.csv  # CSV to file
```

Successful JSON exports write a standalone `{"beankeeper_export": {"version": 1, "companies": [...]}}` object rather than the command-response envelope, even with `--json`. Use `jq '.beankeeper_export.companies'` to read the exported companies.

`--output-format {json|csv}` selects the export file format. The legacy local
`export --format` spelling remains supported as a hidden alias. For import and
export commands, place general response `--format` before the subcommand (or use
`--json`) so it is distinct from the local file format. For example,
`bk --format json txn import --input-format ofx --file statement.ofx --account 1000 --suspense 9000`.

## Scheduled and recurring transactions

Pending templates describe future obligations without affecting posted balances or
reports. Create a one-time reminder or repeat it daily, weekly, monthly, or yearly:

```bash
bk --company acme schedule create -d "Monthly rent" \
  --start 2026-01-31 --frequency monthly --end 2026-12-31 \
  --debit "5000:1200:Office rent" --credit 1000:1200 --meta vendor=landlord
bk --company acme schedule list --json
bk --company acme schedule list --due-through 2026-03-31
bk --company acme schedule run --through 2026-03-31 --dry-run
bk --company acme schedule run --through 2026-03-31
bk --company acme schedule cancel <SCHEDULE_ID>
bk --company acme schedule list --all --json
```

`--start` is required; `--frequency` defaults to `once`. `--end` is inclusive.
Amounts use major currency units, just like `txn post`; repeated `--debit` and
`--credit` support splits and optional memos. `--currency` defaults to
`BEANKEEPER_CURRENCY`, then USD. Metadata (`-m`, repeated `--meta`) and explicit
`--tax account=category` values are copied to every occurrence. Account tax
category defaults are captured when the template is created.

`list` shows pending templates and their next due date; `--due-through` limits
reminders to templates due by that date, while `--all` also shows completed and
cancelled templates. JSON create/cancel responses contain one template; list
responses contain an array. Templates include their entries, currency, metadata,
start/end dates, cadence, next due date, and status. CSV/table output summarizes
templates; JSON entry amounts include integer minor units and decimal displays.

`run` posts pending occurrences through today in local time by default, with a
limit of 1,000 occurrences across all pending templates in the selected company.
A larger run fails with validation exit code 3 before posting anything, advancing
progress, or writing audit records. Preview the count with `--dry-run`, choose an
earlier `--through` date, or explicitly permit the full run with
`--allow-large-run`:

```bash
bk --company acme schedule run --through 2030-12-31 --dry-run
bk --company acme schedule run --through 2030-12-31 --allow-large-run
```

The limit also applies when `--through` is omitted. It counts only occurrences
still due, so previously posted, completed, cancelled, future-due, and other
companies' occurrences do not count. The override retains atomic posting and
retry safety; it does not split the run into batches.

`--through YYYY-MM-DD` supplies an explicit inclusive cutoff, including future
posting dates if intentionally requested. Monthly/yearly dates use the original
start as their anchor: January 31 becomes February 28 (29 in leap years), then
March 31; February 29 returns in later leap years. Daily/weekly intervals use
calendar days. One-time templates complete after their first posting; recurring
templates complete when their next occurrence would exceed `--end`.

The entire company-scoped run commits atomically with its audit records and
schedule progress. Each posting uses reference `schedule:<SCHEDULE_ID>:<YYYY-MM-DD>`.
Retries after a successful run return an empty array. `run --dry-run` previews
`{schedule_id, date, transaction_id: null}` rows without posting, advancing progress,
or writing audit records; real runs return the same shape with transaction IDs.
Dry runs are unrestricted and print the total due occurrence count to stderr in
all output formats. `--quiet` suppresses that summary. JSON stdout retains the
existing occurrence array; its length is the count for scripts.
New entries start uncleared, as with ordinary postings.

Nothing runs in the background. Invoke `schedule run` explicitly, or call it
from cron/systemd with `--db /absolute/path/books.db --company acme`. A cancelled
template keeps its history and existing postings. Cancellation is idempotent.
To change a template, cancel it and create a replacement. Accounts and companies
referenced by retained templates cannot be deleted. Schedule creation,
cancellation, and progress are audited under entity `schedule`, with actions
`create`, `schedule_cancel`, and `schedule_run`.

## Financial summary

`bk --company SLUG summary [--from DATE] [--to DATE] [--compare-from DATE
--compare-to DATE] [--currency CODE] [--cash-account CODE ...]
[--receivable-account CODE ...] [--payable-account CODE ...]
[--stale-hold-age-days DAYS] [--json]`

Provides advisor-ready facts and chartable data without changing ledger records.
The matching `financial_summary` MCP tool accepts `company` plus snake_case CLI
options and returns the full CLI JSON envelope. See the [data contract, comparison
rules and attention limits](../../financial-summary.md).

## MCP

### `bk mcp serve [--read-only] [--http [--bind ADDRESS] [--allow-remote]]`

Serve an existing database over MCP stdio by default, or authenticated Streamable
HTTP at `/mcp` with `--http`. Stdout contains only JSON-RPC in stdio mode and stays
empty in HTTP mode; diagnostics go to stderr. No subprocess invocation of `bk`
is used for tools.

```bash
bk --db /absolute/path/books.db mcp serve
bk --db /absolute/path/books.db mcp serve --read-only
bk --db /absolute/path/books.db --passphrase-file /secure/passphrase mcp serve
BEANKEEPER_PASSPHRASE_CMD='secret-tool lookup service beankeeper ledger books' bk --db /absolute/path/books.db mcp serve
```

Database and passphrase sources are resolved once at startup. `BEANKEEPER_DB`
works as usual. Missing databases and wrong passphrases are startup failures.
Passphrase file descriptor 0 is rejected in stdio mode because stdin carries MCP
requests; HTTP can use it for startup passphrase resolution.
Passphrases and database paths are never tool inputs. Company-scoped tools require
an explicit `company` argument, regardless of the CLI's default company.

HTTP defaults to `127.0.0.1:8750`; `--bind 127.0.0.1:0` selects a free port.
The bound endpoint is printed to stderr. `--bind` and `--allow-remote` require
`--http`. Non-loopback addresses require `--allow-remote`, which serves plaintext
HTTP without TLS and does not implement a hosted tier.

Every HTTP request must supply `Authorization: Bearer <agent token>` or use the
startup ledger's process-level `--agent-token` / `BK_AGENT_TOKEN` fallback.
Explicit headers take precedence, including invalid headers. Verification is mandatory even with policy
enforcement off; missing, expired, revoked, malformed, or untrusted credentials
return HTTP 401 with `{code: "UNAUTHORIZED", message}`. The HTTP 401 challenge is
`WWW-Authenticate: Bearer`; OAuth and discovery are not implemented. With enforcement
on, `tools/list` filters the current request's grants, and a direct call without the
required grant returns an MCP tool error with `code: "FORBIDDEN"`. Session IDs never
replace authentication. Policy and credentials are rechecked on each tool call.
`--read-only` removes writes independently of credentials.

Loopback binds validate Host headers; specific remote binds additionally accept
the bound IP. Remote wildcard binds accept any Host. Browser Origin headers are
rejected. See the [HTTP client example](../../../README.md#streamable-http) and
[identity details](../../agent-identity.md#mcp-sessions).

### Select a ledger

- Use repeatable `--ledger TARGET=PATH` bindings to name local database paths.
  Names start with a lowercase ASCII letter, contain only lowercase ASCII
  letters, digits, and hyphens, and have at most 64 characters. Each name is
  unique. `startup` is reserved for `--db` or its existing default.
- Use `--ledger-target TARGET` with a local command or `mcp serve` over stdio.
  For example, `bk --ledger demo=demo.db --ledger-target demo --json verify`.
- In HTTP mode, the server opens all named bindings with the resolved startup
  passphrase. Send `Beankeeper-Ledger-Target: TARGET` and a bearer from that ledger
  with each request. Reuse the MCP session ID. A missing header selects the
  startup ledger and the token fallback applies there. Unknown targets return
  HTTP 404 `NOT_FOUND`. Invalid or duplicate target headers return HTTP 400
  `VALIDATION`. Multi-ledger endpoints return HTTP 405 for SSE replay requests.

### Available tools

| Tool | Arguments / behavior |
|------|----------------------|
| `group_income_statement` | Read combined income for selected companies in one ledger. Supply `members`, `currency`, `from`, and `to`. |
| `group_balance_sheet` | Read combined balances for selected companies in one ledger. Supply `members`, `currency`, and `as_of`. |
| `ledger_setup_begin`, `ledger_setup_finish`, `ledger_setup_revoke` | Use a live owner Admin credential to issue or end an encrypted ledger's setup session |
| `ledger_setup_book_create`, `ledger_setup_book_initialize`, `ledger_setup_chart_apply`, `ledger_setup_account_add` | Configure books and accounts on the agent’s bookkeeper connection or in an active setup session |
| `ledger_setup_book_update` | Write a profile revision in an active setup session |
| `ledger_setup_opening_post` | Post a balanced opening journal directly and return an owner undo receipt |
| `ledger_setup_statement_import` | Import CSV or OFX statement contents directly and return an owner undo receipt |
| `ledger_setup_opening_preview` | Preview checked opening entries and totals with an active setup credential |
| `ledger_setup_opening_reserve` | Hold a previewed opening journal and return its approval proposal ID |
| `ledger_setup_statement_preview` | Freeze bounded statement content with a setup generation and request reference |
| `ledger_setup_statement_commit` | Approve the exact batch with `company`, `batch_id`, and `preview_sha256` |
| `ledger_setup_statement_receipt` | Read audited import provenance with `company` and `batch_id` |
| `period_close`, `period_reopen`, `period_list` | `company`; close requires `through` (YYYY-MM-DD) and accepts `allow_future`, reopen requires nonempty `reason`; close/reopen require `ledger/admin` under enforcement |
| `reconcile_statement` | Match and lock a statement that closes on any date using existing clearings. Provide `company`, `account`, `period_end` and `statement_ending_balance`, and optionally `period_start`. Returns an audited undo receipt. |
| `reconcile_list` | List statement receipts and outstanding statement periods. Provide `company` and optionally filter by `account` or `currency`. |
| `company_list`, `company_show` | List companies; show accepts `slug` |
| `company_create` | `slug`, `name`, optional `description`. Uses the same audited insert as CLI creation and setup book creation |
| `company_delete` | `slug`. This call confirms deletion, records the prior company in the audit log, and returns `{"deleted":"slug"}`. Returns `VALIDATION` for retained data. Requires `ledger/admin` under enforcement |
| `counterparty_create`, `counterparty_amend`, `counterparty_archive`, `counterparty_associate` | Manage company customer/vendor records and their audited associations to postings |
| `bank_feed_connect`, `bank_feed_disconnect` | Manage an authorized bank or card feed with owner access |
| `bank_feed_connections`, `bank_feed_sync` | Discover authorized feed mappings and stage new transactions with normal agent access |
| `bank_feed_show`, `bank_feed_list`, `bank_feed_review` | Inspect the connection, staged revisions and matching ledger transactions |
| `bank_feed_post`, `bank_feed_link` | Submit a reviewed bank feed revision for posting or attach it to an existing transaction |
| `counterparty_list`, `counterparty_show`, `counterparty_suggest` | Search records, inspect a record, or preview legacy metadata matches |
| `tax_configure` | Configure a company VAT code and effective-dated revision |
| `tax_list`, `tax_report` | Inspect historical VAT rates and reconcile a GBP VAT register against control accounts |
| `disbursement_draft` | Draft an instruction against issued vendor bills |
| `disbursement_preview` | Get the provider destination fingerprint for review |
| `disbursement_approve` | Approve and reserve a frozen instruction |
| `disbursement_revoke` | Revoke approval before dispatch |
| `disbursement_reject` | Reject an instruction before dispatch |
| `disbursement_dispatch` | Send once or query provider evidence for an earlier attempt |
| `disbursement_reconcile` | Post authenticated settlement or return evidence |
| `disbursement_show` | Show a payment instruction and provider evidence |
| `disbursement_list` | List payment instructions |
| `document_show`, `document_print`, `document_list`, `document_allocations`, `document_aging`, `document_proposals` | Inspect issued terms, allocations, due-date aging and document proposals |
| `contractor_tax_review` | Record or revise a reviewed contractor payment against posted evidence |
| `contractor_tax_profile` | Record a vendor classification with missing or masked W-9 status and no stored TIN |
| `contractor_tax_worksheet`, `contractor_tax_preview` | Run the redacted worksheet for 2025 or 2026, or preview legacy candidates |
| `contractor_tax_w9`, `contractor_tax_export` | Import checked identity details and export a protected local artifact using a signed tax-details grant |
| `owner_basis_setup`, `owner_basis_year` | Record S corporation or partnership owners, opening tax figures and each year's tax facts |
| `owner_basis_worksheet`, `owner_basis_show` | Compute shareholder or partner basis for 2025 or 2026, or read the recorded facts and receipts |
| `passive_loss_setup`, `passive_loss_year` | Record rental properties and other passive activities, losses carried in and each year's facts |
| `passive_loss_worksheet`, `passive_loss_show` | Limit rental and other passive losses with Form 8582 for 2025 or 2026, or read the recorded facts and receipts |
| `document_draft`, `document_amend`, `document_issue`, `document_allocate`, `document_credit`, `document_revoke`, `document_approve`, `document_reject` | Draft, issue, settle and review invoices and bills |
| `project_list`, `project_show`, `project_time`, `project_unbilled`, `project_report` | Read project history, budgets, profitability and unbilled work |
| `project_create`, `project_archive`, `project_record`, `project_approve`, `project_split`, `project_budget`, `project_draft_invoice`, `project_cancel_invoice` | Set up projects, record and approve work, split journal entries, and prepare invoices |
| `project_split` | `company`, `date`, and the line as `transaction_id` or `reference` plus `account`, or as `entry`. Add `entry` when the account repeats (`AMBIGUOUS_ENTRY` lists the candidates). Pass `project` (optional `billable`) for the full line amount, or `splits` with decimal `amount` strings in major units. `amount_minor` is deprecated but accepted |
| `account_list`, `account_show` | `company`; list accepts `account_type` and `name`. Set `with_balances: true` for balances, with optional `from`, `to`, and `currency`; show accepts `code` |
| `account_create` | `company`, `code`, `name`, `account_type`, optional `default_tax_category` |
| `account_rename` | `company`, existing account `code`, and the new display `name` |
| `account_classify` | `company`, existing account `code`, and `cash_class` (`non_cash`, `cash`, or `cash_equivalent`) |
| `txn_link` | `company`, `source_id`, `target_id`, `kind`. For kind `payment`, `source_id` is the payment and `target_id` the charge it paid (CLI: `txn link PAYMENT CHARGE --kind payment`); a link the wrong way round is refused, and one whose direction cannot be told is recorded with `warnings`. Use it for journal-only charges; use `document_allocate` for typed invoices and bills |
| `txn_import` | Import balanced JSON journals into one company. Pass `transactions` and optionally `currency`, `on_conflict`, or `dry_run`. An entry may set `project` (and `billable`) to split its full amount in the same batch. Results list each new transaction's entry IDs. A skipped duplicate records no split and returns `existing_id`, its `entries`, and `project_attribution` with each requested line's `state` and `entry`. Requires Direct posting authority. |
| `txn_post` | `company`, `description`, `debits`, `credits`; optional `status`, `date`, `currency`, `reference`, `on_conflict`, `metadata`, `meta`, `tax`, `correlate`. Posted results include `entries` with each line's `id`, `account_code` and `direction` |
| `txn_intercompany` | `company`, `other_company`, `debit`, `credit`, `other_debit`, `other_credit`, decimal `amount`, `currency`, `date`, `description`, and `reference`. Returns two correlated transaction and receipt IDs. |
| `txn_settle_hold` | `company`, `hold` as `{"id":42}` or `{"reference":"hold-1"}`, positive decimal `amount`, posting `date`, posted `reference` |
| `txn_propose` | Same posting arguments as `txn_post`; requires a verified proposer, reserves the reference and waits for approval without posting |
| `txn_proposals` | `company`, optional `include_rejected` (includes all resolved statuses); visibility follows identity and grants |
| `txn_approve`, `txn_reject` | `company`, proposal `id`; reject accepts optional `reason`; approval applies a posting or rename atomically, rejection also serves proposer withdrawal |
| `txn_meta_set`, `txn_meta_unset` | `company`, exactly one of `id` or `reference`; set takes `values: {"status":"pending"}` and accepts legacy `["status=pending"]`; unset takes `keys: ["status"]`. Both return `receipt` and `desktop_path` on changes. |
| `txn_reverse` | `company`, original transaction `id`; optional `date`, `description`, `reference` |
| `txn_recategorize` | `company`, exactly one of the original transaction's `id` or `reference`, and exactly one of `to_account` or `split` (2 to 100 lines of `account`, signed decimal `amount`, optional `tax_category` and `memo`); optional `from_account`, `entry_id`, `date`, `tax_category` (with `to_account` only), `description`, `posting_reference`, `on_conflict` |
| `txn_list`, `txn_show` | `company`; list accepts optional CLI filters in snake_case, including `direction`, `limit` (0 to 4294967295 rows or `-1` for every match; default 50), `offset`, `count`, `include_reversed`, `include_recategorized`, and repeated `meta` filters; show accepts `id` |
| `txn_bulk_recategorize` | `company`, source `account`, `to_account`; selector filters `from`, `to`, `description`, `amount_gt`, `amount_lt`, `amount_eq`, `currency`, `reference`, `metadata`, `meta`, `tax_category`, `direction`; optional `dry_run`, `selection_token`, `date`, `to_tax_category`, `posting_description`, `posting_reference`, `on_conflict` |
| `txn_bulk_associate` | `company`, `counterparty`; optional `account`, the same selector filters, `dry_run`, `selection_token` and `replace_existing` |
| `txn_bulk_attribute` | `company`, revenue or expense `account`, `project`; the same selector filters; optional `dry_run`, `selection_token`, `date`, `billable`, `replace_existing` |
| `loan_schedule` | `loan` as an object with `principal`, `rate` and `months` or `payment`, or with `lender_schedule_csv`; optional `limit` (default 60 payments) and `offset`. Reads no books |
| `loan_pay` | `company`, the same `loan` object, `payment_number`, `liability`, `interest_account`, `paying_account`, `reference`; optional `date` (defaults to the due date of a lender's schedule) and `on_conflict`. Posts or proposes one payment |
| `payroll_preview` | Preview aggregate payroll and return a reviewed import digest |
| `payroll_import` | Post or propose the exact reviewed aggregate payroll journal |
| `payroll_show` | Read the payroll liabilities and their reconciled withdrawals |
| `payroll_fund` | Match a posted withdrawal to a payroll liability |
| `collection_create_link` | Create or recover a Stripe-hosted link for an issued invoice |
| `collection_apply` | Authenticate and apply a signed Stripe delivery from the trusted host spool |
| `collection_resolve_receipt` | Post a freshly authenticated receipt blocked solely by a closed period on an explicit open date |
| `collection_show`, `collection_exceptions` | Inspect collection status and review exceptions |
| `collection_report_evidence` | Record payment, payout, refund or dispute facts read through Stripe MCP for direct posting or independent review |
| `collection_reconcile_payout`, `collection_payouts` | Reconcile Stripe net deposits and list evidence and bank confirmation |
| `collection_reconcile_refund`, `collection_refunds` | Post or propose a recorded Stripe refund and list its evidence |
| `collection_disputes` | Inspect signed dispute movements pending accounting review |
| `financial_summary` | Read-only advisor facts and comparisons; `company`, optional dates, currency and account selector arrays; returns the full `bk summary` JSON envelope |
| `fixed_asset_register` | Register an existing acquisition or post its acquisition journal |
| `fixed_asset_show` | Show a fixed asset and movements as of a date |
| `fixed_asset_list` | List as-of assets and reconcile their control accounts |
| `fixed_asset_preview` | Preview unposted depreciation charges through a date |
| `fixed_asset_depreciate` | Post pending full-month depreciation charges |
| `fixed_asset_dispose` | Dispose of an asset and record the gain or loss |
| `fixed_asset_tax_set` | Record an asset's MACRS class, elections, business use and prior depreciation |
| `fixed_asset_tax_show` | Show an asset's tax facts and yearly deductions |
| `fixed_asset_tax_worksheet` | Calculate Form 4562 and Form 4797 amounts for a tax year |
| `fixed_asset_tax_post` | Post a tax year's depreciation for assets kept on the tax basis |
| `expense_claim_receipt_intake` | Stage a local receipt and optional supplied OCR findings |
| `expense_claim_receipt_show` | Read receipt evidence and unconfirmed OCR findings |
| `expense_claim_create` | Create a draft from confirmed facts and staged evidence |
| `expense_claim_amend` | Amend a draft or rejected claim |
| `expense_claim_submit` | Freeze a draft for review |
| `expense_claim_approve` | Post an approved liability or match a posted card expense |
| `expense_claim_reject` | Reject a submitted claim with a reason |
| `expense_claim_record_payment` | Match an existing payment to a reimbursement |
| `expense_claim_void` | Cancel an approved and unpaid claim |
| `expense_claim_show` | Show the latest immutable claim revision |
| `expense_claim_list` | List a book’s most recently created claims |
| `inventory_register` | Register a stock item and its control accounts |
| `inventory_list` | List stock items |
| `inventory_show` | Show a registered stock item |
| `inventory_move` | Record a receipt, shipment, return or count adjustment |
| `inventory_movement` | Show the movement and journal |
| `inventory_movements` | List recent movements through a cutoff |
| `inventory_match_document` | Match a stock movement with an issued invoice or bill line |
| `inventory_valuation` | Show historical FIFO value and stock control account differences |
| `fx_post` | Record native minor units and their functional value with a rate and unique reference |
| `fx_revalue` | Revalue one or all foreign accounts as of a date and return an undo receipt for each adjustment |
| `ledger_setup_status` | Read ledger readiness, including company, account, and transaction counts and whether the approval key is configured. Takes no arguments. |
| `ledger_setup_book_show` | `company`; returns the current profile and chart of accounts |
| `report` | `company`, required top-level `kind` (one of the report kinds below), and that report's CLI options in snake_case; reconciliation accepts `mode` (`bank` default or `settlement`), `statement`, and settlement `link_key` (default `applies_to`) |
| `rule_list` | `company`. Return active rules in evaluation order |
| `rule_match` | `company` and `description`, optional `direction`, `amount`, `currency`, `counterparty`. Preview the winning rule |
| `rule_create`, `rule_amend` | `company`, `account` and at least one of `contains`, `direction`, `amount_eq`, `amount_gt`, `amount_lt`, `counterparty`; optional `currency`, `set_counterparty`, `set_project`, `priority`. Amend also takes the active `id` |
| `rule_apply` | `company`, source category or suspense `account`; optional `from`, `to`, `rule`, `dry_run`, `selection_token`, `posting_reference`, `on_conflict` |
| `rule_undo` | `company` and created rule `id`. Deactivate the rule and return its undo receipt. Requires signed `ledger/admin` |
| `rule_delete` | `company` and active `id`. Record the last rule version in the audit trail |
| `bookkeeping_policy_show`, `bookkeeping_policy_set` | `company`. Set also takes a `policy` object with `kind` and `value` |
| `inform_preference_show`, `inform_preference_set` | `company`. Set also takes a `preference` |
| `budget_list`, `budget_set`, `budget_delete` | `company` and CLI budget options; deletion is confirmed by the call |
| `txn_clear` | `company`, `target` (`entry`, `reference`, or `batch`; inferred from the fields when omitted), `transaction_id` + `entry`, or `reference` + `account`, or `batch` + `account`; optional `amount`, `date`, `statement`, `status` |
| `txn_reconcile` | Check for orphaned intercompany links with `ledger/read` or `ledger/reconcile`. Takes no arguments. |
| `verify` | No arguments; verifies ledger integrity |
| `security_create` | `company`, `symbol`, `name`, optional `currency` (default USD) |
| `security_list` | `company`; list registered securities |
| `security_price` | `company`, `symbol`, `date`, decimal major-unit `price` per whole share |
| `investment_buy` | `company`, `symbol`, decimal-string `quantity` and `cost`, `date`, `asset`, `cash`, optional `reference` |
| `investment_sell` | `company`, `symbol`, decimal-string `quantity` and `proceeds`, `date`, `asset`, `cash`, `gain`; optional `method` (`fifo` default, `lifo`, `specific`), `lot`, `reference` |
| `investment_lots` | `company`, `symbol`; inspect original/remaining quantity and cost basis |
| `investment_holdings` | `company`, optional `as_of` (default today); value positions at the latest price on or before the cutoff without posting |
| `audit_log` | Optional `company`, `entity`, `action` (including `create`), `limit`, `offset`; rows include `prev_hash` and `row_hash` |
| `audit_receipts` | `company`, optional `cursor` or `continuation`, and optional `limit` |
| `audit_undo` | `company` and numeric `receipt`. Direct signed bookkeepers undo eligible receipts immediately. Propose-only grants create a pending correction |
| `restore` | `input`, a standalone backup path on the server. Requires `ledger/admin` |
| `restore_undo` | Numeric `undo_id` from a restore receipt. Requires `ledger/admin` |

`txn_post.debits` and `.credits` contain `{account, amount, memo?}` objects.
`amount` is a decimal string in major units. `meta` is a string-to-string map;
`tax` is an array of `account=category` strings. Use `reference` with
`on_conflict: "skip"` for safe retries returning the existing transaction ID.
`error` preserves duplicate rejection. Only `error` and `skip` are accepted.

`txn_reverse` creates a linked mirror posting with the CLI reversal rules. Propose-only grants return a pending proposal. Its
`date` defaults to today and must be on or after the original date. Description
defaults to `Reversal of #ID: ORIGINAL DESCRIPTION`; reference defaults to
`reversal-of-ID`. Safe retries require the same **explicit** `reference`, returning
`{created: false, skipped: true, existing_id}`. A first reversal returns
`{created: true, skipped: false, id}`. Reconciled originals cannot be reversed;
existing clearings stay on the original and reversal entries start uncleared.
Use `audit_log` with `action: "reverse"` to inspect the audit record.

`txn_recategorize` shares the CLI's selection and date rules. It returns the
new transaction `id`, `original_id`, `receipt_id`, structured movement data,
a plain-language summary, and a Desktop receipt path. An exact retry with the
same `posting_reference` and `on_conflict: "skip"` returns the same IDs with
`skipped: true`. Use `audit_undo` with `receipt_id` as its `receipt`.
Propose-only bookkeepers use the existing proposal flow. A split result
replaces `to_account` with `split`, one entry per posted line with its
`account`, `direction`, minor-unit `amount`, and any `tax_category` or `memo`.

The `txn_bulk_*` tools return `action`, `dry_run`, `matched`, `changed`,
`totals`, `selection_token`, `excluded`, `skipped`, `lines`,
`lines_truncated`, and `summary`. Each `totals` row has `currency` and minor
units `amount`, `debit`, `credit` and `net` (debits less credits), each with a
`_display` companion. `excluded` lists listed lines the call leaves out, each
with `reason` (`pending_hold`, `recategorized` or `correction_posting`),
`count` and `message`. `selection_token` reads `COUNT-SHA256` over the ordered
matched lines. Pass it back as `selection_token` to apply exactly the
previewed lines; otherwise the call returns `SELECTION_CHANGED` with
`details.previewed` and `details.current` and writes nothing. A dry run lists
up to 10 sample lines and writes nothing. An applied recategorization also
returns `receipt_id` and `desktop_path`, and each line carries its
`posting_id` and `receipt_id`. An exact retry by `posting_reference` with
`on_conflict: "skip"` returns the recorded batch with `skipped: true` in every
mode, including dry runs and propose-only calls. It adds `members_in_effect`
and `members_reversed`, and `batch_undone: true` once no move is still in
effect; the summary says how many moves are still in effect when part of the
batch was reversed. `txn_bulk_associate` adds
`association` with `newly_linked`, `already_linked`, `replaced` and
`skipped_linked_elsewhere`, each line carries `linked_counterparty` when it is
already linked, and applied lines carry `link`. `txn_bulk_attribute` adds
`attribution` with `newly_attributed`, `already_attributed`, `replaced` and
`skipped_attributed_elsewhere`, and applied lines carry `attribution`. The
`selection_token` and a proposal's frozen lines also cover each line's
current counterparty link (associate) or project attribution (attribute), so
a change to either since the dry run returns `SELECTION_CHANGED`. When
single-line guards refuse some lines, the call writes nothing and returns the
first refused line's error code with `details.blocked_count`,
`details.blocked_lines` (at most 10, each with `transaction_id`, `entry_id`,
`date`, `code` and `reason`) and `details.blocked_truncated`. `audit_undo` on a batch
receipt returns `kind: "batch_reversed"` with `reversals` for the moves it
reversed and `already_reversed` (`transaction`, `reversal`, `receipt`,
`reversal_receipt`) for moves reversed another way first. When every move was
already reversed, it returns `UNDO_INELIGIBLE`. More than 500 matches return
`BATCH_LIMIT_EXCEEDED` with `details.limit` and `details.matched`. Every bulk
call needs a narrowing filter, and empty `description`, `metadata` or
`tax_category` filters return `VALIDATION`. A propose-only call stores the
matched lines with their count and totals in the proposal's `selection`.
Approval applies exactly those lines, never new matches, and fails whole with
`SELECTION_CHANGED` and `details.ineligible` if any is no longer eligible. The
proposer cannot approve its own bulk proposal.

MCP monetary results include the same `_display` companions as CLI JSON.
`txn_list` and `audit_log` expose pagination in the tool result’s `_meta.pagination`
while retaining their data arrays.

The `txn_clear` and `reconcile_statement` tools accept direct
`ledger/post` or `ledger/reconcile` access. Proposal-only access creates a
pending request containing the exact clearing changes or matched statement
evidence. Use `txn_proposals` to review it and an independent
`ledger/approve` credential to decide it. A stale proposal must be submitted
again with current entries and balances. Combined period close requires
direct `ledger/reconcile` and `ledger/admin`.

`txn_clear.batch` contains `{reference, amount?}` rows, where `amount` is an optional decimal
string in major units (omit it to clear the remaining amount); the batch commits atomically. File and stdin inputs are
not exposed to tools.

### Choose between neighboring tools

Every tool's description says when to use it and which neighbor to use
otherwise, and every input in its schema says what the value is, where it
comes from and its default. The same choices, in one place:

| Task | Use | Not |
|------|-----|-----|
| Record one transaction | `txn_post`; it proposes by itself under a propose-only grant | `txn_propose`, unless the owner wants sign-off on an entry the agent could post |
| Record many balanced journals | `txn_import` | `ledger_setup_statement_import`, which takes a bank or card statement |
| Record opening balances | `ledger_setup_opening_post` | `txn_post` |
| Record an invoice or bill | `document_draft`, then `document_issue` | `txn_post` |
| Tick off statement lines | `txn_clear` | `reconcile_statement`, which completes and locks a month from existing clearings |
| Find broken intercompany pairs | `txn_reconcile` | It is not bank reconciliation |
| Read one record | The `_show` tool with the ID from the matching `_list` tool | `account_show` returns no balance: use `account_list` with `with_balances: true` |

A mutation's description also says what it changes and how it is corrected.
`audit_undo` reverses postings, recategorizations, links, annotations, account
changes, statement reconciliations and onboarding receipts. Journals owned by
a register or workflow are refused by `txn_reverse` and corrected in their own
family:

| Journal | Correction |
|---------|------------|
| Issued invoice or bill | `document_credit`; remove a payment allocation with `document_revoke` |
| Approved expense claim | `expense_claim_void` while no payment is recorded |
| Stock movement | A return or count adjustment with `inventory_move` |
| Payroll run | Import an export of kind `reversal` with `payroll_import` |
| Vendor disbursement | Return evidence through `disbursement_reconcile` |
| Fixed asset depreciation or disposal | None: check `fixed_asset_preview` and confirm the disposal first |
| Tax depreciation | Correct the facts with `fixed_asset_tax_set`, then run `fixed_asset_tax_post` again |
| Investment trade | None: confirm quantity, amount and date first, and inspect `investment_lots` before any further entry |

Archiving a counterparty or a project has no reverse tool.

### Direct onboarding

A bookkeeper can configure books in either write mode over its normal
connection. In MCP, use `target: {company, reference}` for
`ledger_setup_book_create`, `ledger_setup_book_initialize`,
`ledger_setup_chart_apply`, and `ledger_setup_account_add`. Omit
`target.generation`. A chart must match the book profile's purpose.

`ledger_setup_opening_post` takes `company`, `reference`, `date`, `currency`,
and nonempty `debits` and `credits`. Each line takes an `account`, a decimal
`amount` string in major units, and an optional `memo`. The journal description
defaults to “Opening balances.”

`ledger_setup_statement_import` takes `company`, `reference`, `bank`,
`suspense`, `currency`, `format`, and UTF-8 `content` up to 1 MiB and
5,000 rows. Use `format: "csv"` or `format: "ofx"` (also accepts `"qfx"`).
The optional `csv` field describes CSV headers and amount direction. Both
write modes identify identical `preexisting` matches. Direct imports also
return the `created` postings and Direct openings return a `transaction_id`.
Matches that may be separate transactions are listed in
[`skipped_rows`](#skipped-rows). To import one, send the same statement with a
new `reference` and its key in `import_skipped`.

Instead of `content`, a local connection accepts `file`: the plain name of a
statement the owner saved in the `imports` folder beside the ledger file, for
example `~/books/imports/january.csv` for `~/books/beankeeper.db`. Supply
exactly one of `content` and `file`. `ledger_setup_statement_preview` accepts
the same choice. A file must be a regular file, not a link, within the same
1 MiB bound and UTF-8 check as `content`, and both sources produce the same
`source_sha256`. Paths, traversal and links are refused. A missing, oversized
or unreadable file returns `STATEMENT_FILE` with `details.reason` and never
echoes its contents. Stdio `bk mcp serve` and a loopback `--http` bind read
files. A remote bind and a host-embedded server return `STATEMENT_FILE` with
reason `unavailable`, so send `content` there. The preview includes
`row_count` and `source_sha256` to confirm the file matches the owner's
export. The CLI reads any local path: `bk setup statement-import home january.csv ...`.

In propose-only mode, an opening returns `proposal_id` and an import returns
`proposals` with a `reference` and `proposal_id` for each new row. The import
reserves all new rows together. A reviewer can resolve them individually with
`txn_approve` or `bk --company home txn approve PROPOSAL_ID`. Exact retries
return the original IDs. To check their current status, call `txn_proposals`
with `include_rejected: true` or run `bk txn proposals --include-rejected`.

```bash
bk --json setup book-create home Home --reference home-book \
  --purpose personal --base-currency USD --fiscal-year-start 01-01
bk --json setup chart-apply home personal-v1 --reference home-chart
bk --json setup account-add home 1010 "Checking" --type asset --reference home-checking
bk --json setup opening-post home --reference opening --date 2026-01-01 \
  --currency USD --debit 1010:125.50 --credit 3000:125.50
bk --json setup statement-import home --reference january --bank 1010 --suspense 5000 \
  --currency USD --statement-format csv < january.csv
```

Use the same reference and inputs for an exact retry within a book. A changed
request under that reference returns `VALIDATION`. Each response includes
`receipt_id` and `desktop_path`. For a completed direct change, use `audit_undo` or
`bk --company home audit undo RECEIPT` with the owner's signed authority.
Undo archives created accounts, retires a profile revision, or appends mirror
postings. An unused book created through onboarding can be archived. Undo of
a chart or statement is atomic. Earlier matching postings stay in place.
For statement imports, `--hold-amount-tolerance` (minor units, default 0) and
`--hold-posting-window-days` (default 7, inclusive) adjust pending-hold
matching. Corresponding MCP fields use snake_case. An ambiguous bank line
reports a validation error and keeps its candidate holds open.

### Optional setup sessions

Use `bk setup status` or `ledger_setup_status` to read readiness. The owner
authenticates with `ledger/admin` and calls `ledger_setup_begin` with `name`, the agent's
base64 Ed25519 `public_key`, and an optional `ttl`. The default lifetime is 15
minutes and the maximum is one hour. The equivalent CLI command is
`bk --json setup begin NAME --public-key KEY --ttl 15m`.

The response contains the public `session` and the one-time `credential` with
its bearer token. Store only the setup credential with the agent. It carries
`ledger/setup` and can read setup readiness. Setup writes require the active
`session.generation` in the same encrypted ledger.

The owner ends the session with `bk setup finish GENERATION` or
`bk setup revoke GENERATION`. The matching MCP calls take a positive integer
`generation`. Repeating the same terminal action returns the existing session.
Its credential is revoked when the terminal state commits.

### Books, profiles, and charts

Use `bk --json setup book-show COMPANY` or `ledger_setup_book_show` with
`company` to read the book name, saved profile, and current accounts. The
profile includes the current revision, preceding revision, purpose, base
currency, and fiscal-year start. Existing books without a saved profile
return `profile: null`. Both a read credential and an active setup credential
can call the tool.

A personal book and a business book use separate company slugs. A setup session
supplies `target` with `company`, its `generation`, and a stable `reference` of
up to 128 bytes on each MCP request. Reuse the same reference with the same inputs to
recover the original response. Changing the inputs under that reference
returns `VALIDATION`.

| Tool | Additional inputs |
|------|-------------------|
| `ledger_setup_book_create` | `name` and `settings` containing `purpose` (`personal` or `business`), `base_currency` and `fiscal_year_start` (`MM-DD`) |
| `ledger_setup_book_initialize` | `settings` for an existing company without a profile |
| `ledger_setup_book_update` | `supersedes` with the current profile revision and the new `settings` |
| `ledger_setup_chart_apply` | `template`, either `personal-v1` or `business-v1`, matching the book's purpose |
| `ledger_setup_account_add` | `code`, `name`, and `account_type` |

Supply the active setup credential through the usual agent token option to
create a calendar-year personal book in USD.

```bash
bk --json setup book-create home "Home" --generation 1 --reference home-book \
  --purpose personal --base-currency USD --fiscal-year-start 01-01
bk --json setup chart-apply home personal-v1 --generation 1 --reference home-chart
bk --json setup account-add home 1010 "Chase Checking" --type asset \
  --generation 1 --reference home-checking
```

Use `bk setup book-initialize COMPANY` with the same setting flags and
a stable reference when the company already exists. It adds the first profile
while preserving the company name, its accounts, and its journal.

Use `bk setup book-update COMPANY --supersedes REVISION` with the new
profile flags, active generation and a fresh reference to record a correction.
The chart operation commits all its accounts together. Choose a separate
account code for each real account.

### Opening journal preview

Call `ledger_setup_opening_preview` with the book's `company`, the active
`generation`, an explicit `date` and `currency`, and nonempty `debits` and
`credits`. Each line takes an `account` code, an `amount` string in major
units, and an optional `memo`. The description defaults to Opening balances.

```bash
bk --json setup opening-preview home --generation 1 --date 2026-01-01 \
  --currency USD --debit 1010:125.50 --credit 3000:125.50
```

The preview returns the profile revision, resolved account names, directions,
memos, tax categories, balanced totals, and a `fingerprint`. Every amount contains an exact
`amount_minor` string and an `amount_display` string in major units.

Call `ledger_setup_opening_reserve` with the same preview input under
`opening`, the returned `fingerprint`, and a stable `reference`. The
equivalent CLI command is `bk setup opening-reserve` with the preview flags
plus `--reference` and `--fingerprint`. The result includes the reference,
proposal ID, original setup generation, proposal creation time, and preview.
An exact retry returns the same result. A changed request under the same
reference returns `VALIDATION`.

The owner reviews the held proposal and uses `bk txn approve PROPOSAL_ID`
or `txn_approve` with a live `ledger/approve` credential for a different
identity. This approval requirement applies under either ledger policy and
after the setup session ends.

### Statements during setup

The setup agent calls `ledger_setup_statement_preview` with `company`,
`generation`, a stable `reference`, `bank`, `suspense`, `currency`,
`format`, and UTF-8 `content`. Use `format: "csv"` for CSV and
`format: "ofx"` for OFX or QFX. CSV accepts an optional `csv` mapping.
The content limit is 1 MiB and the row limit is 5,000. The ledger stores the
normalized preview and SHA-256 of the source without storing the source file.
Repeating the same request within the generation returns the frozen preview.
Changing the request under the same reference returns `VALIDATION`.
Rows that match an earlier transaction and may be separate ones are listed in
[`skipped_rows`](#skipped-rows). To include one, preview the statement again
with a new `reference` and its key in `import_skipped`.

Review the entries, then pass the returned `batch_id` and `preview_sha256`
with `company` to `ledger_setup_statement_commit`. The first commit requires
the active setup generation and a different identity with a live
`ledger/approve` grant. It posts all rows in one transaction. An approver
repeating the exact commit can read the original receipt after setup ends.

Call `ledger_setup_statement_receipt` with `company` and `batch_id` to recover
the reference, format, source and preview digests, approver attribution, and
two arrays of `{reference, transaction_id}` records. `created` identifies the
transactions posted by this batch. `preexisting` identifies previously
posted matches. Use the normal audited reversal command for any created
transaction the owner chooses to correct.

```bash
bk --json setup statement-preview COMPANY statement.csv --generation GENERATION \
  --reference STATEMENT-REF --bank BANK --suspense SUSPENSE --currency USD --statement-format csv
bk --json setup statement-commit COMPANY BATCH-ID --preview-sha256 REVIEWED-DIGEST
bk --json setup statement-receipt COMPANY BATCH-ID
```

Issue the second command with the owner's approval credential. Use a local
file or `-` for stdin in the CLI. Supply bounded content directly to MCP.

### Report kinds

`report.kind` accepts `trial-balance`, `balance`,
`income-statement`, `balance-sheet`, `tax-summary`, `schedule-c`, `form-1065`, `1099`, `ledger`, `budget-variance`,
`cash-flow`, `cash-forecast`, `aging`, `reconciliation`, or `trend`, including their period/comparison and
metadata options. These are the 15 canonical CLI report kinds; `1099-nec` is an
alias for `1099`, and `1065` for `form-1065`. `form-1065` takes only `year`. Trial balance, account balance, balance sheet, and
reconciliation take `as_of` as an alias for `to` (CLI: `--as-of` for `--to`).
Aging takes `as_of`. Use `from` and `to` for other date-range reports.

### Read-only tools

Read-only mode removes `contractor_tax_review`, `contractor_tax_profile`, `contractor_tax_w9`, `contractor_tax_export`, `owner_basis_setup`, `owner_basis_year`, `passive_loss_setup`, `passive_loss_year`,
`company_create`, `company_delete`, `tax_configure`, `bank_feed_connect`, `bank_feed_sync`, `bank_feed_disconnect`,
`bank_feed_post`, `bank_feed_link`, `loan_pay`, `payroll_import`, `payroll_fund`,
`collection_create_link`, `collection_apply`, `collection_resolve_receipt`, `collection_report_evidence`, `collection_reconcile_payout`, `collection_reconcile_refund`,
`document_draft`, `document_amend`, `document_issue`, `document_allocate`, `document_credit`, `document_revoke`, `document_approve`, `document_reject`,
`project_create`, `project_archive`, `project_record`, `project_approve`, `project_split`, `project_budget`, `project_draft_invoice`, `project_cancel_invoice`,
`counterparty_create`, `counterparty_amend`, `counterparty_archive`, `counterparty_associate`,
`account_create`, `account_rename`, `account_classify`, `txn_post`, `txn_intercompany`, `txn_import`, `txn_propose`, `txn_approve`,
`fx_post`, `fx_revalue`, `txn_reject`, `txn_reverse`, `txn_recategorize`, `txn_bulk_recategorize`, `txn_bulk_associate`, `txn_bulk_attribute`, `txn_link`, `txn_settle_hold`,
`txn_meta_set`, `txn_meta_unset`, `txn_clear`,
`security_create`, `security_price`, `investment_buy`,
`investment_sell`, `budget_set`, `budget_delete`, `period_close`, `period_reopen`,
`ledger_setup_begin`, `ledger_setup_finish`, `ledger_setup_revoke`,
`ledger_setup_book_create`, `ledger_setup_book_initialize`, `ledger_setup_book_update`, `ledger_setup_chart_apply`,
`ledger_setup_account_add`, `ledger_setup_opening_post`, `ledger_setup_statement_import`,
`ledger_setup_opening_preview`, `ledger_setup_opening_reserve`,
`ledger_setup_statement_preview`, `ledger_setup_statement_commit`,
`rule_create`, `rule_amend`, `rule_apply`, `rule_undo`, `rule_delete`, `bookkeeping_policy_set`,
`inform_preference_set`, `reconcile_statement`, `audit_undo`, `restore`, `restore_undo`, `fixed_asset_register`, `fixed_asset_depreciate`, `fixed_asset_dispose`, `fixed_asset_tax_set`, `fixed_asset_tax_post`,
`expense_claim_receipt_intake`, `expense_claim_create`, `expense_claim_amend`, `expense_claim_submit`, `expense_claim_approve`, `expense_claim_reject`, `expense_claim_record_payment`, `expense_claim_void`,
`inventory_register`, `inventory_move`, `inventory_match_document`,
`disbursement_draft`, `disbursement_preview`, `disbursement_approve`, `disbursement_revoke`,
`disbursement_reject`, `disbursement_dispatch`, and `disbursement_reconcile` from the router.
It retains `txn_proposals`, `security_list`, `investment_lots`,
`investment_holdings` and the other tools requiring `ledger/read`.
`txn_reconcile` also remains available in read-only mode. Stdio filters
discovery at startup, and HTTP filters per request.
`audit_log` accepts `actor` for the exact recorded label and `agent` for the
verified agent URI. Supply both to match both fields.

MCP tool discovery uses the same operation permissions as execution. Each
advertised tool includes the schema for its input and a `readOnlyHint`.
When `txn post` or `txn_post` omits currency, the posting uses
`BEANKEEPER_CURRENCY` if set and USD otherwise.

### Intentional CLI-only mutations

| CLI command | Reason |
|---|---|
| `bk init` | Ledger initialization chooses a local path, encryption and a new trust boundary. A trusted Desktop host can use `create_demo_ledger` to seed a separate file. |
| `bk backup`, `bk recover` | Create full local snapshots or recover them into a new file with their original trust root. |
| `bk key init`, `bk agent issue`, `bk agent revoke` | Owner-managed trust root and credential lifecycle. Setup sessions have their own scoped owner tools. |
| `bk agent limit set`, `bk agent limit clear`, `bk policy set` | Owner-managed authorization policy and limits. |
| `bk account delete` | Permanent catalog deletion uses local confirmation. |
| `bk txn attach` | The CLI reads an attachment from a local file. |
| `bk schedule create`, `bk schedule cancel`, `bk schedule run` | Recurring template management and execution are deferred until the MCP scheduling contract is available. |

Results match the CLI JSON `data` payload. JSON text content is always included;
`structuredContent` is also supplied when its shape is supported by the negotiated
protocol. Tool errors set `isError: true` with `{code, message}`. See
[README client configurations](../../../README.md#connect-an-ai-assistant-through-mcp)
for Claude Desktop and Codex examples without plaintext secrets.

### Intentional CLI-only reads

| CLI command | Reason |
|---|---|
| `bk export` | The CLI supports writing a full ledger export to a local file. |
| `bk agent list`, `bk agent limit show`, `bk policy show` | Owner-managed credential and authorization settings use the local CLI. |
| `bk schedule list` | This operation predates a corresponding MCP input contract. |

## Period close and locking

```bash
bk --company acme period close --through 2026-01-31
bk --company acme period list
bk --company acme --json period list
bk --company acme period reopen --reason "Correct a missing January receipt"
```

Each company closes independently. A close locks **all transaction dates on or
before** the inclusive cutoff, across currencies. An active close can only advance
the cutoff. An equal or earlier date is a validation error. A close later than
today in the local time zone returns `FUTURE_PERIOD_CUTOFF` unless you pass
`--allow-future` (`allow_future: true` in MCP). Closing ahead blocks new postings
dated today, too, until the cutoff has passed or you reopen. Reopen clears the
company's entire cutoff and requires a nonempty reason. Both operations require
`ledger/admin` when capability enforcement is on; listing requires `ledger/read`.
No token is needed with enforcement off unless the caller supplies one.

The shared posting path rejects locked dates for journal posts, reversals, OFX,
CSV and JSON imports, scheduled occurrences, loan payments, investment trades,
and proposal approvals. A rejected approval remains pending, with its reference
reservation intact. Idempotent skips that create no posting remain allowed.
Reopening permits backdated postings, each with its normal creation audit record.
Clearance and metadata operations keep their existing behavior.

`period list` returns an array with the company's current state, or an empty array
if it has never closed. After reopening, the retained row has `closed_through: null`.
JSON/CSV fields are `company_slug`, `closed_through`, `changed_at`, `actor`, `reason`;
table output displays an open cutoff as `open`. Full close/reopen history is in
`audit log --entity period`, with `period_close` and `period_reopen` actions.

MCP tools `period_close`, `period_reopen`, and `period_list` share the same arguments
and behavior. Read-only MCP retains listing and removes close/reopen.

Schema v59 embeds the certificate in the period close event's
`after.close_certificate`. The close and its certificate commit together.
Balances are signed debits minus credits, in minor units, per account and
currency with posted activity dated on or before the cutoff. Pending holds
are excluded. Each currency's trial total must be zero. The certificate's
`audit_head` is the hash at the head immediately before the close event.
That event's hash covers the entire certificate.

When a company is closed, `verify` recomputes its current certificate. After a
restore, it uses the certificate from the restored history. Older certificates
remain in the audit log. Reopening allows balances under the old
certificate to change before the next close. The schema v59 migration preserves
historical audit hashes and cutoffs. A pre-v59 close has no certificate and
appears under `uncertified_period_closes` without failing verification. Its
successor records a certificate.

When you close again after reopening a certified period, CLI JSON and the
`period_close` MCP result add `close_diff` to the existing array row. It contains
a summary and changed balances through `comparison_through`, the previous
cutoff. Each account and currency row has signed before, after, and change
amounts in minor units and exact decimal strings in major units. A negative
balance is a net credit. The comparison uses the old date even if the new
cutoff advances or moves earlier. Table output prints the summary and each
change. CSV includes a `close_diff` column containing the same JSON object
when a comparison is available. The origin-relative Desktop register link
lets an agent offer transaction details for each changed balance.

## Companies

### `bk company create SLUG NAME`

```bash
bk company create acme "Acme Corp"
bk company create acme "Acme Corp" --description "Main business entity"
```

Slug: lowercase alphanumeric and hyphens, 1-64 characters.

### `bk company list`

### `bk company show SLUG`

### `bk company delete SLUG`

```bash
bk company delete old-company          # Prompts for confirmation
bk company delete old-company --force  # Confirms without prompting
```

The MCP `company_delete` call confirms deletion the same way `--force` does.
Both require `ledger/admin` under enforcement and record the previous company
in the audit log. A `VALIDATION` error for retained data explains how to keep
the company for its history and reverse an incorrect posting.

## Accounts

All account commands require `--company`.

### `bk account create CODE NAME --type TYPE`

```bash
bk --company acme account create 1000 "Cash" --type asset
bk --company acme account create 4000 "Revenue" --type revenue --default-tax-category income
```

Types: `asset`, `liability`, `equity`, `revenue`, `expense`.

### `bk account rename CODE NAME`

```bash
bk --company acme account rename 1000 "Operating Cash" --json
```

Use this command to relabel an existing account while preserving its code,
postings, and balances. Names must contain at least one non-whitespace
character. Surrounding whitespace is trimmed. A label already used by another
account in that book is rejected with `DUPLICATE_ACCOUNT_NAME`. Label comparison
is case-sensitive.

In direct mode the agent receives the previous label, a `receipt_id`, and a
`desktop_path` for the change. Repeating the request while that rename is
current returns the same receipt. If the name was already current with no
matching rename receipt, the result is `unchanged`. Pass the receipt to
`bk --company acme audit undo RECEIPT_ID` or MCP `audit_undo` with the signed
owner grant to restore the previous label. Undo requires the rename to still
be current and the previous label to be available.

Propose-only bookkeepers receive a `proposal_id` on their normal connection.
The reviewer can find it with `txn proposals` or `txn_proposals` and sign off
with `txn approve` or `txn_approve`. Approval returns the undo receipt and
Desktop link. If the account changes before approval, submit a new request.

### `bk account list`

```bash
bk --company acme account list
bk --company acme account list --type expense
bk --company acme account list --name cash
bk --company acme account list --with-balances
bk --company acme account list --with-balances --from 2026-01-01 --to 2026-03-31
```

### `bk account show CODE`

### `bk account delete CODE`

```bash
bk --company acme account delete 9999 --force
```

## Transactions

All transaction commands (except `reconcile`) require `--company`.

### `bk txn post`

Record a balanced journal entry. Debits must equal credits. The default
`direct` grant posts immediately. A credential issued with
`--write-mode propose-only` reserves a pending proposal with the same inputs.
MCP `txn_post` follows the same rule.

```bash
bk --company acme txn post -d "Office rent" \
  --debit 5000:2500 --credit 1000:2500
```

**Flags:**
- `-d, --description TEXT` (required): Transaction description
- `--debit ACCOUNT:AMOUNT` (required, repeatable): Debit entry
- `--credit ACCOUNT:AMOUNT` (required, repeatable): Credit entry
- `--date YYYY-MM-DD`: Transaction date (defaults to today)
- `--currency CODE`: Currency (default: USD)
- `-r, --reference KEY`: Idempotency reference. Must not start with the reserved `txn:` prefix (any case), which settlement links use for transaction IDs.
- `--on-conflict {error|skip}`: Duplicate handling (default: error)
- `--correlate TXN_ID`: Link to intercompany transaction
- `-m, --metadata TEXT`: Free-text memo or a JSON object (normalized to a JSON object, see below)
- `--meta KEY=VALUE` (repeatable): Set a top-level metadata string key; merges with `-m`; duplicate keys are an error
- `--tax ACCOUNT=CATEGORY` (repeatable): Tax category for entries

**Amount format:** `account_code:amount` where amount is in major units (dollars).

```bash
# Multi-line with tax categories
bk --company acme txn post -d "Payroll" \
  --debit 5300:5000 \
  --credit 2600:600 --credit 2800:382.50 --credit 1000:4017.50 \
  --tax 5300=payroll --tax 2600=payroll-tax --tax 2800=payroll-tax

# Idempotent post (safe to retry)
bk --company acme txn post -d "Monthly rent" \
  --debit 5000:2500 --credit 1000:2500 \
  -r "RENT-2026-03" --on-conflict skip

# Foreign currency
bk --company acme txn post -d "MXN payment" \
  --debit 5200:8500 --credit 1000:8500 --currency MXN

# Intercompany link
bk --company acme-products txn post -d "Payment to Consulting" \
  --debit 5400:5000 --credit 2500:5000 --correlate 15

# Structured metadata -> {"memo":"Q1 cloud","vendor":"AWS","project":"apollo"}
bk --company acme txn post -d "AWS bill" \
  --debit 5000:120 --credit 1000:120 \
  -m "Q1 cloud" --meta vendor=AWS --meta project=apollo
```

### Transaction metadata

`metadata` is always `null` or a **JSON object** (stored and returned as a JSON
string). Whatever you pass to `-m/--metadata` is normalized on write:

| `-m` input | Stored metadata |
|---|---|
| free text, e.g. `open:1000` | `{"memo":"open:1000"}` |
| a JSON object, e.g. `{"ref":"INV-1"}` | unchanged |
| a JSON string, e.g. `"abc"` | `{"memo":"abc"}` |
| a JSON array, e.g. `[1,2]` | `{"memo":[1,2]}` |
| a bare number / `true` / `false` / `null`, e.g. `00123` | `{"memo":"00123"}` (kept as the text you typed, so reference numbers keep leading zeros and precision) |
| empty or whitespace | no metadata (`null`) |

`--meta key=value` (repeatable) sets top-level **string** keys and merges with
`-m`: free text goes under `memo`, a JSON object gets the extra keys. A key
given twice (or already present in the `-m` object, or `memo` alongside free
text) is a `VALIDATION` error. `correlate` is reserved for `--correlate`.

`--correlate ID` adds `"correlate": ID` to the new transaction's metadata and
to the partner's (via the audited `correlate` action). A transaction counts as
correlated only if its metadata is a JSON object with a non-null `correlate`
key; plain text that mentions "correlate" never does.

### `bk txn intercompany`

Record both journals for a same-currency movement between two companies in one
ledger. Choose the debit and credit account in each book. Each journal uses the
same positive decimal amount, date, currency, description and reference.

```bash
bk --company operating txn intercompany --other-company holding \
  --debit 6000 --credit 2100 --other-debit 1200 --other-credit 1000 \
  --amount 809.54 --currency USD --date 2026-01-05 \
  --description "Expenses paid by Holding" --reference SHARED-2026-01-05
```

MCP `txn_intercompany` accepts the same names with underscores in place of
hyphens and a decimal string in `amount`. This operation requires direct
`ledger/post` access. If either book rejects its posting, neither book changes.
The two journals are correlated and the response includes each transaction and
creation receipt ID. Reuse the same reference and terms to return the existing
pair. A reference already used for a different posting or only in one book
stops the operation. Each receipt undoes its own journal. To undo the full
movement, reverse the journals in both books and confirm both results.

### `bk txn propose`, `proposals`, `approve`, `reject`

```sh
bk --agent-token "$POSTER_TOKEN" --company acme txn propose -d "Equipment" \
  --debit 5000:750 --credit 1000:750 --date 2026-11-20 --reference equipment-001
bk --agent-token "$REVIEWER_TOKEN" --company acme txn proposals [--include-rejected]
bk --agent-token "$REVIEWER_TOKEN" --company acme txn approve PROPOSAL_ID
bk --agent-token "$REVIEWER_TOKEN" --company acme txn reject PROPOSAL_ID --reason "Requote first"
bk --agent-token "$POSTER_TOKEN" --company acme txn withdraw PROPOSAL_ID
```

`propose` accepts all `txn post` flags and always needs a verified agent token.
It validates and freezes the request without a transaction or hash-chain entry.
Pending references are unique and reserved against direct posts. A posted
reference follows `--on-conflict error|skip`; pending conflicts return validation.
`proposals` lists pending requests; `--include-rejected` includes approved,
rejected and withdrawn records too. Under enforcement read/propose grants list
owned requests; approve/admin grants list all. Only an approve grant approves
or rejects another agent's request. Propose permits withdrawing owned pending
requests with `reject` or its `withdraw` alias.

Approval revalidates and posts atomically, attributed to the approver, linked
by reserved metadata `proposal_id`. Its audit snapshot contains the frozen
request and proposer. Approval may override limits and consumes the proposer's
bucket. Rejection/withdrawal releases the reference. Each resolution is audited
and cannot be repeated. Proposal commands print reviewable JSON text in table
mode; `--json` returns the usual envelope. `data` is a proposal object, or an
array for listing; objects include `id`, `status`, `payload`, `debit_total`,
`currency`, proposer URI/JTI, timestamps, resolver URI/JTI, `transaction_id` and
`reason`. A skipped existing posted reference returns `{status:"skipped",
transaction_id:ID}`. Amounts retain minor units with `_display` companions.
MCP equivalents: `txn_propose`, `txn_proposals`, `txn_approve`, `txn_reject`.

### `bk txn list`

Search and filter transactions. Alias: `bk txn search`.

```bash
bk --company acme txn list
bk --company acme txn list --from 2026-01-01 --to 2026-03-31
bk --company acme txn list --account 1000
bk --company acme txn list -d "rent"
bk --company acme txn list --amount-gt 10000
bk --company acme txn list --amount-eq 2500
bk --company acme txn list --currency MXN
bk --company acme txn list --tax-category payroll
bk --company acme txn list --meta vendor=AWS --meta project=apollo
bk --company acme txn list --count   # Count only, no rows
```

**Flags:**
- `--account CODE`: Filter by account
- `--from DATE`, `--to DATE`: Date range (inclusive)
- `-d, --description TEXT`: Substring search (case-insensitive)
- `--amount-gt`, `--amount-lt`, `--amount-eq`: Match the unsigned amount on one entry, expressed in major units. Combine with `--account` and `--direction` to match the amount on that same account and side. JSON identifies the entries that matched in `matching_entry_ids`.
- `--currency CODE`: Filter by currency. With amount filters and no explicit currency, use the book's functional currency, its sole transaction currency, or USD for an empty book. A legacy book with multiple currencies and no functional currency requires an explicit code. Pass the code when looking for a foreign-currency entry. MCP `txn_list` applies the same rule.
- `--reference KEY`: Filter by idempotency key
- `--metadata TEXT`: Substring search over the raw metadata JSON text
- `--filter-metadata KEY=VALUE` (alias `--meta`; repeatable, AND-ed): Exact match on a top-level metadata key. JSON strings match exactly (case-sensitive; `KEY=` matches an empty string); numbers and booleans match by their JSON text as stored (`qty=3` matches `{"qty":3}` but not `{"qty":3.0}`; `paid=true` matches `{"paid":true}`); `null`, arrays, objects, missing keys and non-JSON metadata never match. Free text from `-m` is matched with `--filter-metadata memo=TEXT`. This is the same rule as on `report ledger`, `report reconciliation` and `report aging`.
- `--tax-category CAT`: Filter by tax category
- `--direction {debit|credit}`: Filter entry direction
- `--limit N` (default: 50), `--offset N` (default: 0): Pagination. JSON includes `meta.pagination` with filtered totals and `has_more`; table output signals truncation on stderr unless quiet.
- `--include-reversed`: Include both sides of reversed pairs in matching rows, counts, and pagination totals. MCP uses `"include_reversed": true`. Both sides are hidden by default.
- `--include-recategorized`: Let `--account`, `--tax-category`, `--direction` and amount filters match lines that an active recategorization moved away, and the correction's offsetting lines. By default, whenever one of those entry filters is given, those lines are hidden, so an account listing shows only what the account holds now and a fully drained account lists nothing. Without an entry filter nothing is hidden. A split line kept on the source account is not hidden. While lines are hidden, a correction also matches `--description`, `--reference`, `--metadata` and `--filter-metadata` through the chain of transactions it corrects. With `--from` or `--to`, a move is hidden only when the original and the correction both fall in the window; a move that crosses the window lists both lines as stored, matching `report balance` for the same dates. Counts and pagination totals follow the same rule. MCP uses `"include_recategorized": true`.
- A recategorization correction in the results carries `recategorizes` with the ID of the transaction it corrects, and the table prints a "Transaction N recategorizes transaction M." line below the rows.
- `--count`: Return count only

### `bk txn meta set/unset`

```sh
bk --company acme txn meta set 42 status=disputed dispute_id=D-42
bk --company acme txn meta set --reference CHARGE-42 status=resolved
bk --company acme txn meta unset 42 status dispute_id
bk audit log --action metadata_set
```

`set` adds or replaces top-level string values, matching `txn post --meta`:
`qty=3` stores `"3"`, `paid=true` stores `"true"`, and `note=` stores an empty
string. Split on the first `=`. Select by transaction ID or trimmed `--reference`
in the selected company. Unknown transactions return `NOT_FOUND`. Empty keys,
keys containing a double quote or NUL, and duplicate keys are rejected.
Reserved keys are `correlate`, `proposal_id`, `reverses`, `reversed_by`,
`applies_to`, and `beankeeper_source`. Set custom settlement `--link-key` values
at post time and treat them as relationships too. `applies_to` is written when
a payment is posted and points from the payment to the charge it paid (the
charge's reference or `txn:<id>`); a tag shared by payment and invoice links
nothing. To link a payment that is already posted, allocate it with
`document allocate` for typed invoices and bills, otherwise use
`txn link PAYMENT CHARGE --kind payment`.

Each changed batch writes one `metadata_set` or `metadata_unset` audit row with
whole-object `before`/`after` snapshots and the resolved actor, atomically with
the edit. Removing the last key leaves `{}`. Setting an identical string or
removing an absent key is a no-op with no audit row. Other keys and numeric
precision survive. Use the returned `receipt` with
`bk audit undo --company COMPANY RECEIPT` with the agent’s signed posting grant in direct mode to
restore the exact prior metadata. Undo newer annotation edits first.
Dates, entries, amounts, currency, references, and creation attribution stay
unchanged. Tagging the original charge preserves its age and payment matching
in `report aging --filter-metadata status=disputed`.

JSON envelopes use `txn.meta.set` / `txn.meta.unset` and return
the transaction `id`, stored JSON text (or `null`) in `metadata`, and a
`changed` flag. Changes also return a `receipt` ID and a `desktop_path` to its
detail view. For a no-op, both fields are `null`. Table mode prints the
transaction ID, resulting metadata, and any new receipt ID.

### `bk txn show ID` or `bk txn show --reference REF`

Display a single transaction with all its entries. Reference lookup is exact
within the selected company. For MCP `txn_show`, supply exactly one of `id`
or `reference`. Under each entry, the table
shows the entry id, its cleared and remaining amounts, and one line per
clearing (id, amount, status, cleared date, reconciled date, statement). JSON
adds `id`, `cleared_amount`, `remaining_amount` and `clearings` to each entry
(see `json-api.md`). CSV output is the transaction row only (no entries).

### `bk txn settle-hold`

Record an authorization with `txn post --status pending`. Use one debit and one
credit on different accounts. To settle, supply `--id` or `--hold-reference`,
plus the actual `--amount` in the hold's currency, the posted `--date`, and
the posted `--reference`.

```sh
bk --company acme --json txn settle-hold --hold-reference hold-1 \
  --amount 43.88 --date 2026-03-04 --reference posted-1
```

Direct mode settles in one write. Propose-only mode uses the existing
`txn approve` path. An exact retry with the same posted reference reuses the
settled transaction. Reverse that transaction to restore the hold. Use a fresh
reference if you settle the restored hold again.

### `bk txn recategorize`

Move a posted line to a different account with one audited journal.

```bash
bk --company acme txn recategorize --id 42 --to-account 5100
bk --company acme txn recategorize --reference BANK-42 --entry-id 85 \
  --to-account 5100 --posting-reference FIX-42-85 --on-conflict skip
```

Supply exactly one of `--id` or `--reference`. Without `--from-account`
or `--entry-id`, inference requires a single line outside the destination
whose account is neither an asset nor a liability. Specify `--entry-id`
to distinguish multiple lines on the same account. The posting reverses the
selected line's amount on its source account and applies the same amount on
the destination. Use `--tax-category` to override the destination tax
category. The date defaults to the source transaction date. To correct a
line again after an undo, choose an open date on or after that undo.

To move a line again while the first correction stands, pass that correction's
transaction ID or reference. Select the destination line that still holds the
amount. The correction's offset line stays paired with the source. The new
move has its own receipt, and undoing it restores the previous destination.
To undo the first move too, undo its follow-up moves first.

To divide one line across several accounts, repeat
`--split ACCOUNT:AMOUNT[:MEMO]` instead of `--to-account`, and set tax
categories with `--tax ACCOUNT=CATEGORY`, the same forms `bk txn post` uses:

```bash
bk --company acme txn recategorize --reference PAYOUT-0301 \
  --split 4000:100.00 --split '6100:-2.90:Processor fees: March' \
  --split '6150:-12.10:Chargeback' --tax 4000=sched-c:1 \
  --tax 6100=sched-c:10 --posting-reference SPLIT-0301
```

Everything after the second colon of `--split` is the memo and everything
after the first `=` of `--tax` is the category, so both keep any colons
exactly. A `--tax` value tags every split line on its account. Naming an
account twice, or an account without a `--split` line, is refused. To give
two lines on the same account different categories, use the MCP `split`
lines, which carry `tax_category` per line.

Decimal amounts are on the source line's side. A negative amount posts on
the opposite side, so a net deposit can be grossed up into revenue less fees
and chargebacks. The amounts must total the source line exactly, and a split
needs 2 to 100 lines. Each line takes its own tax category, or the account's
default, and its own memo, or the source line's memo. A line on the source
account without a category keeps the source line's category, so the part left
in place stays in the same tax bucket. `--tax-category` does
not apply to a split. The split posts one journal that offsets the source
line and adds every split line, returns one receipt, and undoes as a unit.
A line on the source account is allowed, which leaves that part in place.

The command refuses reconciled originals, reversals, pending holds,
settlements, and investment trades. Use the returned receipt with
`bk --company acme audit undo RECEIPT` to reverse the new posting in one step.
Transaction lists show the original and the active adjustment. Filtered by
the source account, they hide the original while the move stands, along with
the adjustment's offsetting line; filtered by the destination, they show the
adjustment. Use `--include-recategorized` or MCP `"include_recategorized": true`
to list every stored line. `txn show` on the original lists each active move
in `recategorized` with `entry_id`, `from_account`, `to_accounts` (the move's
immediate destinations, including the source account when a split keeps part
of the line there), `split`, `correction_id`, `receipt_id` and `date`. Inspect
the correction for any follow-up moves. After undo, lists hide the
adjustment and its mirror by default and show the original under its source
account again. Use `--include-reversed` or MCP `"include_reversed": true` to
see the undone pair.

### `bk txn bulk`

Correct many lines selected with the `txn list` filters in one atomic batch.

```bash
bk --company acme txn bulk recategorize --account 6000 -d "AWS" \
  --to-account 6100 --dry-run
bk --company acme txn bulk recategorize --account 6000 -d "AWS" \
  --to-account 6100 --posting-reference FIX-AWS --on-conflict skip
bk --company acme txn bulk associate --counterparty party_01... -d "AWS"
bk --company acme txn bulk attribute --account 4000 --project project_01... \
  --from 2026-03-01 --to 2026-03-31
```

Every subcommand accepts `--from`, `--to`, `-d/--description`,
`--amount-gt/lt/eq`, `--currency`, `--reference`, `--metadata`,
`--filter-metadata KEY=VALUE`, `--tax-category`, `--direction`, `--dry-run`
and `--selection-token`. At least one filter other than `--direction` and
`--currency` is required, and empty text filters are refused. The selection
matches what `bk txn list` shows for the same filters. Reversed pairs never
match. Pending holds, lines superseded by an active recategorization, and for
`recategorize` the lines of correction postings are left out and counted in
`excluded`. A batch changes at most 500 lines. A larger match fails with
`BATCH_LIMIT_EXCEEDED` and changes nothing.

Run `--dry-run` first. It prints the matched count, debit, credit and net
totals per currency, a sample and a `selection_token`. Pass that value as
`--selection-token` to apply exactly the previewed lines. If the filters now
match other lines, the command fails with `SELECTION_CHANGED` and changes
nothing.

`recategorize` requires `--account`, the source account, so the moved line is
unambiguous in each transaction. Lines already moved by an active
recategorization do not match. Each line is moved exactly as
`bk txn recategorize` would move it, and any blocked line rolls back the whole
batch; the error names every blocked line. The batch returns one receipt. `bk audit undo` on that receipt, or on
any line's receipt, reverses every line. With `--posting-reference`, the first
posting uses the reference and later postings use `REFERENCE:ENTRY_ID`.
Retrying with the same request and `--on-conflict skip` returns the recorded
batch as skipped, including with `--dry-run`, under propose-only access, after
the batch was undone, and when new lines match. If any derived reference is
already in use, the batch fails with `RECATEGORIZE_BLOCKED` and changes
nothing. Undoing the batch reverses every move still in effect and reports
moves already reversed another way as `already_reversed`.

`associate` links each matched transaction to one customer or vendor. It
leaves transactions already linked to it unchanged and skips transactions
linked to another customer or vendor unless `--replace-existing` is given. The
result counts `newly_linked`, `already_linked`, `replaced` and
`skipped_linked_elsewhere`. `attribute` requires a revenue or expense
`--account` and attributes each matched entry in full to one project, skipping
entries already attributed in full to it. Entries attributed to another
project are kept and counted unless `--replace-existing` is given; a
replacement needs a `--date` later than the current attribution. Both select the live lines of
standing recategorizations, including a split line kept on the source
account. Neither can be undone by receipt, matching their single forms.

Direct credentials apply the batch immediately. Propose-only credentials
receive one pending proposal that freezes the matched lines with their count
and totals. An approver other than the proposer applies exactly those lines
with `bk txn approve`, or the approval fails with `SELECTION_CHANGED` if any
line is no longer eligible.

### `bk txn reverse ID`

Alias: `bk txn void ID`. Creates a linked opposite posting in the selected
company without changing the original entries, amounts, dates or clearings.

```bash
bk --company acme txn reverse 42 --date 2026-11-19 --reference VOID-42
bk --company acme txn reverse 42 --reference VOID-42  # successful retry (skip)
bk --company acme txn void 43 --description "Duplicate expense"
```

- `--date YYYY-MM-DD`: Defaults to local today, on or after the original date.
- `-d, --description TEXT`: Defaults to `Reversal of #ID: ORIGINAL DESCRIPTION`.
- `-r, --reference REF`: Defaults to `reversal-of-ID`. Trimmed and nonempty.
  A retry with an explicit reference matching the existing linked reversal
  succeeds with a skip; other attempts to reverse the same original fail.
  A reference belonging to any other transaction in the company is rejected.

Every entry is mirrored, retaining account, amount, memo and tax category;
the currency is unchanged. New entries start uncleared. Any reconciled
clearing on the original, including a partial reconciled clearing, blocks
reversal. Other clearings stay on the original. Reconciliation shows its
existing cleared/remaining amounts alongside the outstanding opposite
posting, effective from the reversal date. Neither side is automatically
cleared or reconciled.

Metadata links both ways (`reversed_by` on the original, `reverses` on the
reversal, numeric IDs). The original's other metadata is preserved. The new
transaction carries only `reverses`; transaction metadata and attachments
are not copied. Table views of `txn show` and `txn list --include-reversed` display the links;
JSON exposes them in `metadata`. The posting, original link and `reverse`
audit record commit atomically, recording `--actor` / `BK_ACTOR` as usual.

The undo uses reversal authority directly. JSON returns the direct posting
result shape with `meta.command = "txn.reverse"`.
Missing/foreign IDs exit 5; invalid dates, duplicate references, reconciled
originals and repeated reversals exit 3. Reversing a reversal is allowed,
but each transaction can be reversed only once.

### `bk txn import`

Import transactions from OFX, CSV, or JSON files.

```bash
bk --company acme txn import \
  --file statement.ofx --account 1000 --suspense 9000

bk --company acme txn import \
  --file statement.ofx --account 1000 --suspense 9000 --dry-run

cat data.ofx | bk --company acme txn import \
  --file - --input-format ofx --account 1000 --suspense 9000
```

**Flags:**
- `--file PATH`: Input file (use `-` for stdin)
- `--input-format {ofx|csv|json}`: Auto-detected from extension if omitted; `--format` remains a hidden compatibility alias
- `--account CODE`: Bank/asset account (required for OFX and CSV)
- `--suspense CODE`: Contra account for unclassified entries (required for OFX and CSV; CSV requires a different account from `--account`)
- `--dry-run`: Validate without persisting
- `--on-conflict {error|skip}` (default: skip)
- `--import-skipped KEY`: Post a CSV or JSON row that an earlier import listed in `skipped_rows`, because it is a separate transaction (repeatable); see [Skipped rows](#skipped-rows)
- `--currency CODE`: CSV/JSON default currency (`BEANKEEPER_CURRENCY`, then USD); JSON transactions may override it
- `--date-col NAME`, `--description-col NAME`, `--amount-col NAME`: CSV headers (defaults: `date`, `description`, `amount`)
- `--reference-col NAME`: CSV reference header (default: use `reference` if present); an explicit header name must exist
- `--date-format FORMAT`: CSV strftime date format (default: `%Y-%m-%d`)
- `--positive-amount {inflow|outflow}`: CSV sign convention (default: inflow)

CSV example (`--account 1000 --suspense 9000`):

```csv
date,description,amount,reference
2026-03-15,"Coffee, shop",-12.34,bank-1001
2026-03-16,[4000] Deposit,100.00,bank-1002
```

Positive inflows debit the bank and credit suspense; negative amounts reverse
the pair. `--positive-amount outflow` reverses the sign convention. CSV amounts
are exact major units without currency symbols or thousands separators.
Descriptions support CSV quoting. Invalid dates, excess
currency precision, missing accounts, and missing/duplicate headers fail validation.
A `$0.00` cash row is recorded by reference and skipped for posting so the rest
of the file can import. Replaying the same reference is a duplicate.

In CSV, OFX/QFX and setup statement imports, start a description with an
account code in brackets, such as `[4000] Deposit`, to choose the contra
account explicitly. The account must be active in this book and differ from
the source account. An unknown, archived or conflicting tag is reported
during validation, including in a dry run, and the import is rolled back.
A tag must agree with any pending hold the statement row settles. For new
statement postings, JSON includes `contra_account` in previews and results.
The tag stays in the original description. Numbers in brackets
elsewhere in a description stay ordinary text. Untagged rows use the
applicable rule or the suspense account.

JSON input is a bulk journal array, independent of the full-database export:

```json
[
  {
    "date": "2026-03-15",
    "description": "Office supplies",
    "reference": "receipt-1001",
    "currency": "USD",
    "metadata": {"vendor": "Stationer"},
    "entries": [
      {"account_code": "5000", "direction": "debit", "amount": "12.34", "memo": "Paper", "tax_category": "supplies"},
      {"account_code": "1000", "direction": "credit", "amount": "12.34"}
    ]
  }
]
```

Transaction `date` (`YYYY-MM-DD`), `description`, and `entries` are required.
`currency`, `reference`, and object `metadata` are optional. Entries require
`account_code`, `direction` (`debit`/`credit`), and positive `amount`; `memo`,
`tax_category`, `project` and `billable` are optional. A `project` on a revenue
or expense entry records a split of that line's full amount in the same atomic
batch, effective on the journal date. `billable` (`internal` or `billable`)
needs a `project`. Projects do not change derived references, so a journal
that differs from a posted one only by its projects is also a duplicate. The
JSON result lists each new transaction's `entries` with `id`, `account_code`,
`direction` and any `project_split` receipt.

A replay skipped as a duplicate never writes and records no split, even when
it now names a project. Its row reports `existing_id` and the existing
transaction's `entries` (`id`, `account_code`, `direction`). If the replay
named projects, `project_attribution` has one item per such line:

```json
{"status":"skipped","reference":"JOB-2","existing_id":42,
 "entries":[{"id":101,"account_code":"5000","direction":"debit"},
            {"id":102,"account_code":"1000","direction":"credit"}],
 "project_attribution":[{"line":1,"account_code":"5000","project":"project_…",
   "billable":"billable","state":"unattributed","transaction_id":42,"entry":101}]}
```

`line` is the entry's position in the submitted journal, starting at 1.
`entry` is the stored line with the same account, direction and amount, and is
omitted when there is none. `state` is one of these values:

| `state` | Meaning |
|---------|---------|
| `attributed` | The stored line already gives its full amount to the project with the requested `billable` state |
| `unattributed` | The stored line has no project split. Attribute it with `project_split` using `transaction_id`, `account_code` as `account`, and `entry` |
| `different` | The stored line has another distribution, such as other projects, a partial share or another `billable` state. Review it before changing it |
| `unmatched` | No stored line has this account, direction and amount |

Table output prints the same facts after the summary, with the `bk project
split` command for each `unattributed` line. With `--on-conflict error`, a
replay fails the whole batch instead. Account tax defaults apply when a category is
omitted. All entries share the transaction currency and must balance through
the same journal validation as `txn post`. JSON decimal amounts must be
strings; integer numbers are accepted as whole **major units**. Fractional
JSON numbers and unknown fields are rejected. JSON needs no bank/suspense flags.

CSV/JSON imports are atomic, including `--on-conflict error`: one bad row or
posting rolls back the entire batch. Errors return a validation envelope and
exit 3, with no success summary. `--dry-run` uses the same posting path and
rolls back, so duplicate checks include rows earlier in the batch. Only `skip` and `error` are
accepted (other values are usage errors, exit 2).

Explicit references are trimmed, stored verbatim, and scoped to the company.
CSV blank/missing references and JSON missing/null references get a
`csv:sha256:<hash>:<n>` or `json:sha256:<hash>:<n>` reference. The hash covers
normalized posting data, including accounts, currency, date, description,
entries, and metadata. The ordinal `n` starts at 1 for each distinct content
among unreferenced rows in the batch. Identical unreferenced rows are all posted.
Re-importing the same or an overlapping file skips matching occurrences by
default; a later file with one more identical row imports only that additional
occurrence. File names and unrelated rows do not affect these references.
Duplicate explicit references within a batch still skip or error according to
`--on-conflict`. Explicit blank JSON references are rejected.

#### Skipped rows

A row without a bank reference is identified by its content. If a second
purchase with the same date, description and amount arrives in a later file, it
looks exactly like a repeat of the first one, and nothing in the file can tell
them apart. The import skips it, which keeps overlapping files safe, and lists it
under `skipped_rows` with the transaction it matched. This applies to
`bk txn import`, `bk setup statement-import`, `bk setup statement-preview` and
their MCP tools, dry runs included.

To post a listed row, repeat the same import with its `import_key`:

```bash
bk --company acme txn import --file march.csv --account 1000 --suspense 9000 \
  --import-skipped 238702dcb6b6c3fb:2
```

Over MCP, pass `"import_skipped": ["238702dcb6b6c3fb:2"]`. The setup statement
commands also need a new `reference`, because the request changed. A key names
one occurrence of the row, so repeating the import does not post it again. A
key that matches no skipped row returns `VALIDATION` and nothing is imported.
Once you confirm any row, the result leaves out the other rows identical to
posted ones: you have already seen them.

CSV and OFX rows are also listed when the file gives them the reference of a
transaction with another date, amount, direction, currency or description. Those
have a `conflict` with the posted transaction and no `import_key`. Post a missing
one with `bk txn post`. If a CSV column holds text such as `N/A` for many rows,
it is not a reference column. Rename it in the file or pick another with
`--reference-col`.

##### Rows that 0.47.0 and earlier skipped

Those versions only counted such rows. Three checks find them:

- **A fresh export.** Download one file for the whole period from the bank and
  preview it with the accounts and column options used before. One file shows
  how many identical rows the bank really has, so every row with status
  `imported` in the preview is missing from the books. Run it without
  `--dry-run` to post them. Cover at least the period of the original files, and
  check that the bank writes descriptions as it did then.

  ```bash
  bk --company acme txn import --file whole-period.csv --account 1000 --suspense 9000 --dry-run
  ```

- **Reconciliation.** `bk reconcile statement` reports `STATEMENT_DISCREPANCY`,
  and the difference includes the missing amounts.
- **Import receipts.** `bk --json --company acme audit log --action setup_apply`
  shows each `bk setup statement-import` and `ledger_setup_statement_import` with
  its `preexisting` matches. A match whose `reference` contains `:sha256:` was
  made by content alone, so check it against the bank. `bk txn import` kept no
  record of skipped rows.

#### Journal migration with MCP

Map the source export's accounts to destination account codes and group lines
by the source journal identifier. Keep each journal's original date, currency
and balanced debit and credit amounts. For example, a normalized journal from
a previous ledger can be sent as the following arguments to `txn_import`.

```json
{
  "company": "acme",
  "currency": "USD",
  "dry_run": true,
  "transactions": [
    {
      "date": "2025-11-18",
      "reference": "old-ledger:journal:482",
      "description": "Paid an office supplies bill",
      "entries": [
        {"account_code": "5000", "direction": "debit", "amount": "19.95"},
        {"account_code": "1000", "direction": "credit", "amount": "19.95"}
      ]
    }
  ]
}
```

Review the dry-run outcome, then send the same arguments with `dry_run: false`
to post. Direct posting authority is required for both calls. Under enforcement
this requires `ledger/post`. The result has the same batch counts, references,
and row statuses as the CLI JSON import. Dry runs omit transaction IDs. Use
stable source references across batches so retries skip already-posted journals.
Set `on_conflict: "error"` to roll back a batch on any duplicate. Each call
accepts 1 to 500 journals, at most 5,000 entries total and up to 1 MiB of
encoded journal JSON.

Use the setup statement import tools for bank-only CSV, OFX or QFX. Historical
journals reconstruct account activity. Use the counterparty and document tools
to preserve contacts, invoices, bills and payment allocations. Exclude the
source entries for any invoices or bills you recreate through document issuance,
which generates their journals in Beankeeper.

### `bk txn clear`

Clear all or part of an entry against a statement, for reconciliation. Each
call records a **clearing**: an amount, a cleared date, an optional
statement id and, once reconciled, a reconciled date. An entry can be cleared in several parts, on different dates,
by different statements. Every change is recorded in the audit trail
(`status_change` on the entry), so "when was this item cleared, and by which
statement?" is answerable via `bk audit log`.

```bash
bk --company acme txn clear 42 --entry 5                     # Clear in full, today
bk --company acme txn clear 42 --entry 5 --status reconciled # Mark as reconciled

# Partial clearing by transaction reference; the account picks the entry
bk --company acme txn clear --reference POL-123 --account 1200 \
  --amount 40 --date 2026-03-31 --statement STMT-2026-03

# A whole statement as a batch (stdin or a file), all or nothing
printf 'POL-123,40\nPOL-124\n' | bk --json --company acme txn clear \
  --from-file - --account 1200 --date 2026-03-31 --statement STMT-2026-03
```

**Picking entries** (exactly one of):
- `TXN_ID --entry ENTRY_ID`: one entry by id
- `--reference REF --account CODE`: the entry on `CODE` of the transaction whose reference is `REF` (references are unique per company). Errors: no such reference or no entry on that account → `NOT_FOUND`; several entries on that account → `VALIDATION` (use `TXN_ID --entry`)
- `--from-file PATH|- --account CODE`: a batch. One `reference[,amount]` CSV record per line (quote references that contain commas); blank lines and `#` comments are ignored, as is a leading `reference,amount` header. A reference may appear only once per batch. Every line is resolved and validated first, then all are applied in one transaction: if any line fails, nothing changes and the error names the line

**Flags:**
- `--amount AMT`: Amount to clear in major units (default: the full remaining amount). Not with `--from-file` (put amounts in the file)
- `--date YYYY-MM-DD`: Cleared date (default: today); with `--status reconciled`, the reconciled date of every clearing created or promoted. May not be before the transaction date (`VALIDATION`). `report reconciliation --to` counts clearings cleared on or before `--to`, and as reconciled only those also reconciled on or before it
- `--statement ID`: Statement id stored on the clearing
- `--status {cleared|reconciled|uncleared}` (default: `cleared`)

**Rules:**
- *Over-clearing* is a `VALIDATION` error: an explicit amount may not exceed the remaining (uncleared) amount; amounts must be positive.
- *Idempotency:* the key is **(entry, statement)**. An entry has at most one clearing per statement, so re-running the same statement (single or batch) skips entries it already cleared (`action: "skipped"`, `skip_reason: "already_cleared_by_statement"`). Re-running with a *different* explicit amount for the same entry and statement is a `VALIDATION` error. Without `--statement` there is no key: each call adds a clearing, except that clearing the full remaining amount of a fully cleared entry is a skip (`fully_cleared`).
- *Dates:* `--date` may not be before the transaction's date. In a batch the error names the line and nothing is applied.
- `--status reconciled` records a reconciled clearing. With no `--amount`/`--statement` it reconciles the entry in full (promotes its existing clearings and clears any remainder). For an entry the statement already cleared, it promotes that clearing, so re-running a statement batch with `--status reconciled` locks it in. Every clearing it creates or promotes gets `reconciled_date = --date`; a new reconciled clearing also has `cleared_date = --date`. Promoting a clearing whose cleared date is after `--date` is a `VALIDATION` error.
- *Reconciled clearings are locked.* `--status cleared` never downgrades them: for an entry whose clearing for `--statement` is reconciled, or (without `--statement`) a fully reconciled entry, it is a `VALIDATION` error (in a batch: the batch fails, naming the line). To redo it, remove the clearing with `--status uncleared` (with the same `--statement`), then clear it again. Re-running a statement whose clearings are still only `cleared` is unchanged: a skip.
- `--status uncleared` removes the entry's clearings (only that statement's with `--statement`); `--amount` is not allowed.

**Entry status** (`entries.status`, shown by `txn show`) is derived from the clearings:
`reconciled` when they cover the full amount and all are reconciled; `cleared`
when they cover the full amount; `uncleared` otherwise, including partially
cleared entries (the reconciliation report shows their cleared and remaining
amounts).

**Output:** with `--json`, a single entry returns `transaction_id`, `entry_id`,
`reference`, `status` (requested), `action` (`cleared`, `reconciled`,
`uncleared`, `skipped`), `clearing_id`, `amount` (cleared or removed by this
call), `entry_amount`, `cleared_amount`, `remaining_amount`, `previous_status`,
`entry_status`, `skip_reason`, `cleared_date`, `reconciled_date` (`--date`
with `--status reconciled`, else null), `statement`. A batch returns
`account`, `status`, `cleared_date`, `reconciled_date`, `statement`, `count`, `cleared_count`,
`skipped_count`, `cleared_total`, and `cleared`/`skipped` arrays of those items
(each with its input `line`). Amounts retain integer minor units and add decimal
`_display` companions. Each item includes `currency` and `partially_cleared`,
while existing status values stay unchanged. Human messages use currency units
and describe partial clears as `partially cleared`. A batch spanning currencies
has null `currency` and `cleared_total_display` for its aggregate. With `--format csv`,
one row per entry: `line,reference,transaction_id,entry_id,action,amount,cleared_amount,remaining_amount,entry_status,cleared_date,statement,skip_reason`.
The table format prints one `[ok]`/`[skip]` line per entry.

### `bk txn attach TXN_ID FILE --type TYPE`

Attach a document to a transaction.

```bash
bk --company acme txn attach 42 receipt.pdf --type receipt
bk --company acme txn attach 42 invoice.pdf --type invoice --entry 5
```

Types: `receipt`, `invoice`, `statement`, `contract`, `other`.

### `bk txn reconcile`

Find orphaned intercompany correlations. Does not require `--company` (scans all).

## Loans

### `bk loan schedule`

```bash
bk loan schedule --principal 200000 --rate 6 --months 360 --currency USD --json
bk loan schedule --principal 41400 --rate 7 --payment 865
bk loan schedule --lender-schedule truck-loan.csv
```

| Flag | Meaning |
|------|---------|
| `--principal AMOUNT` | Required original principal, positive major currency units |
| `--rate PERCENT` | Required nominal annual percentage, 0 through 100, up to four decimal places |
| `--months N` | Number of monthly payments, 1 through 1,200. Required without `--payment` |
| `--payment AMOUNT` | Lender's fixed monthly payment, used instead of the calculated one |
| `--lender-schedule FILE` | Lender's schedule as CSV, or `-` for stdin. Replaces the four flags above |
| `--currency CODE` | Currency; defaults to `BEANKEEPER_CURRENCY`, then USD |

No company or database is needed. `loan schedule` does not open, create, or
migrate a ledger file. Table mode shows the
regular payment, total interest, total paid and every payment split. JSON uses
the standard envelope with command `loan.schedule` and minor-unit integers plus
decimal display companions. CSV columns are
`number,payment,principal,interest,balance`, with amounts in minor units.

The monthly rate is the nominal annual rate divided by twelve. The exact annuity
payment and each month's interest round half up to the currency's minor unit.
The final payment absorbs rounding so principal ends at exactly zero. The
regular payment is at least one minor unit and payments cap at the remaining
principal plus interest, so very small loans can finish early. Zero-rate loans
are supported. All CLI monetary values, including totals, must fit `i64`.

With `--payment` and no `--months`, payments continue until the loan is repaid,
and the last one is smaller. With both, the last payment of the term clears the
whole remaining balance, so it can be a balloon. The payment must cover each
month's interest. Lenders round interest in their own ways, so a calculated split
can differ from the lender's by a cent or two. Use `--lender-schedule` when the
books must match exactly.

`--lender-schedule` uses the lender's figures exactly as printed. The CSV needs a
header row with `date`, `payment`, `principal`, `interest` and `balance`, in any
order; other columns are ignored. Dates are `YYYY-MM-DD` and amounts are plain
major currency units, such as `865.00`. Payments can vary and the schedule can end
before payoff. The command rejects a row whose principal and interest do not add
up to the payment, whose balance does not follow from the row above, or whose date
is earlier than the row above. The original principal is the first balance plus
the first principal. Table output adds the due dates. The CSV output of
`loan schedule` has minor units and no dates, so it is not a lender schedule.

### `bk loan pay`

Accepts the schedule flags plus the required flags below, and requires a
company through `--company` or `BEANKEEPER_COMPANY`.

| Flag | Meaning |
|------|---------|
| `--payment-number N` | One-based payment number present in the schedule |
| `--liability CODE` | Existing liability account, debited for principal |
| `--interest-account CODE` | Existing expense account, debited for interest |
| `--paying-account CODE` | Existing asset account, credited for the payment total |
| `--date YYYY-MM-DD` | Transaction date. Optional with `--lender-schedule`, where it defaults to the due date |
| `--reference KEY` | Nonempty unique reference for this loan and payment |
| `--on-conflict error\|skip` | Duplicate reference behavior, default `error` |

```bash
bk --company acme loan pay --principal 200000 --rate 6 --months 360 \
  --payment-number 1 --liability 2000 --interest-account 5100 \
  --paying-account 1000 --date 2026-11-20 --reference mortgage-2026-11 --json

bk --company acme loan pay --lender-schedule truck-loan.csv \
  --payment-number 1 --liability 2100 --interest-account 5100 \
  --paying-account 1000 --reference truck-2025-06 --json
```

Posts through the existing transaction validation and atomic audited path;
zero-value lines are omitted and account tax defaults apply. JSON command
`loan.pay` returns the same `id`/`created`/`skipped` or
`existing_id`/`created`/`skipped` payload as `txn post`. Table output reports the
transaction ID and status. CSV has `id,status` columns. Use `txn show` to inspect
the posted entries. Retry with the same reference; `skip` reports the existing
transaction and does not promise its terms match the supplied calculation.

No loan records or schema migrations are introduced. Both commands are
stateless: the terms or lender schedule and the payment number are explicit, payment order is
not enforced, and liability balances are not used to recalculate payments.
Persistent loan tracking and fees are outside scope. The calculator does not
cover extra payments, daily interest or variable rates; a lender schedule can.

With a propose-only agent credential, `loan pay` saves a proposal instead of
posting, as `txn post` does. JSON returns the proposal with `status: "pending"`,
table output prints its ID, and the CSV `status` is `proposed`.

### Loans over MCP

`loan_schedule` and `loan_pay` take the loan as one object. Send the lender's
schedule as CSV text, at most 128 KiB, instead of a file path:

```json
{
  "company": "acme",
  "loan": {"lender_schedule_csv": "date,payment,principal,interest,balance\n2025-06-15,865.00,623.50,241.50,40776.50\n"},
  "payment_number": 1,
  "liability": "2100",
  "interest_account": "5100",
  "paying_account": "1000",
  "reference": "truck-2025-06",
  "on_conflict": "skip"
}
```

`loan_schedule` takes `loan` with optional `limit` and `offset`, and returns 60
payments by default. Its totals always cover the whole loan. Send
`_meta.pagination.next_offset` as `offset` for the next page. Other results
match the CLI JSON `data`.

## Budgets

All budget commands require `--company`.

### `bk budget set ACCOUNT`

Create or update a budget. Upsert semantics -- re-running overwrites.

```bash
# Single month
bk --company acme budget set 5000 --year 2026 --month 3 --amount 2500

# Annual (distributed evenly across 12 months)
bk --company acme budget set 5000 --year 2026 --annual 30000

# With currency and notes
bk --company acme budget set 5000 --year 2026 --annual 30000 \
  --currency MXN --notes "Office lease"
```

**Flags:**
- `--year YEAR` (required)
- `--month N` + `--amount AMT`: Single month (mutually exclusive with `--annual`)
- `--annual AMT`: Distribute evenly across 12 months (mutually exclusive with `--month`)
- `--currency CODE` (default: USD)
- `--notes TEXT`: Optional note

Amounts are in major units (dollars). Annual distribution is exact: each month gets `annual / 12`, with the first `annual % 12` months receiving an extra minor unit.

### `bk budget list`

```bash
bk --company acme budget list --year 2026
bk --company acme budget list --year 2026 --account 5000
bk --company acme budget list --year 2026 --month 3
```

### `bk budget delete ACCOUNT`

```bash
bk --company acme budget delete 5000 --year 2026           # All months
bk --company acme budget delete 5000 --year 2026 --month 3 # Single month
bk --company acme budget delete 5000 --year 2026 --force   # Skip confirmation
```

## Reports

### Report date defaults

All date-based reports use inclusive `YYYY-MM-DD` dates and local today as the
omitted end date. Point-in-time reports (`balance`, `balance-sheet`,
`trial-balance`, `ledger`, `reconciliation`, and `aging`) include history through
today and exclude future transactions unless an explicit later end date is
provided. Aging uses `--as-of`; the others use `--to`. An omitted `--from` on
`income-statement`, `cash-flow`, `tax-summary`, or a `--period`/`--compare` report
means January 1 of the effective end date's year. Thus a historical `--to` alone
selects that year's activity. Explicit bounds override these defaults; invalid
or reversed ranges fail validation. Table headings show the effective window.
Budget variance continues to use its required `--year` and optional month range.

All report commands require `--company`.

**Report currency.** Every report is computed in a single currency; amounts in
different currencies are never added together. All report subcommands accept
`--currency CODE`, which limits the report to transactions in that currency.
When it is omitted the currency is inferred from the company's transactions:

- one currency in use: that currency is used;
- no transactions yet: USD;
- several currencies in use: the command fails with a `VALIDATION` error
  (exit code 3) that lists the currencies found; rerun with `--currency`.

### `bk report trial-balance`

```bash
bk --company acme report trial-balance
bk --company acme report trial-balance --to 2026-03-31
bk --company acme report trial-balance --from 2026-01-01 --to 2026-03-31
bk --company acme report trial-balance --type expense
bk --company acme report trial-balance --currency MXN
```

### `bk report balance --account CODE`

```bash
bk --company acme report balance --account 1000
bk --company acme report balance --account 1000 --from 2026-01-01 --to 2026-03-31
bk --company acme report balance --account 1000 --currency MXN
```

`debit_total` and `credit_total` are gross activity. `net_debit_total` and
`net_credit_total` remove reversed pairs and active recategorization moves
whose lines all fall in the period, so a drained suspense account shows zero
net activity. A correction with one side outside the period stays counted, and
the net balance always equals the gross balance. The table prints the net
totals below the balance.

### `bk group-report income-statement` and `bk group-report balance-sheet`

Use this report to review companies together when they share a ledger and
currency. Repeat `--member` for at least two distinct active company slugs.
Dates are inclusive. A conflicting book currency or an in-scope posting in
another currency rejects the report.

```bash
bk --json group-report income-statement --member acme --member beta --currency USD --from 2026-01-01 --to 2026-03-31
bk --format csv group-report balance-sheet --member acme --member beta --currency USD --as-of 2026-03-31
```

Review each company's accounts under its own slug. Combined figures are
**before eliminations**. Intercompany evidence lists reciprocal pairs once
and flags selected postings whose reciprocal side is unavailable in the
report's scope. The figures include those postings as booked.

MCP's read-only catalog exposes the same reports as `group_income_statement`
and `group_balance_sheet`. Pass `members` as a JSON array of company slugs
and send `currency` plus `from` and `to`, or `as_of`.

### `bk report income-statement`

Revenue and expense summary for a period. Output has a **Revenue** section and an
**Expenses** section, each listing accounts with one signed amount on the
account's normal side (credit for revenue, debit for expenses) and a subtotal,
followed by **Net Income** (or **Net Loss** when expenses exceed revenue).

```bash
bk --company acme report income-statement --from 2026-01-01 --to 2026-03-31
```

### `bk report balance-sheet`

Assets, liabilities, and equity as of a date. Output has **Assets**,
**Liabilities** and **Equity** sections with subtotals, then **Total
Liabilities + Equity** and a balance check (`[ok] BALANCED` /
`[!!] UNBALANCED`).

Beankeeper does not post closing entries, so the Equity section always
includes a computed line, **Retained Earnings (computed)**, equal to cumulative
revenue minus expenses up to `--to`. This keeps Assets = Liabilities + Equity
for any valid ledger. If you post your own closing entries into a retained
earnings account, the revenue/expense balances drop to zero and the computed
line becomes zero accordingly.

```bash
bk --company acme report balance-sheet
bk --company acme report balance-sheet --to 2026-03-31
```

### `bk report trend`

Historical trends with one column per calendar period.

```bash
bk --company acme report trend --metric spending --from 2026-01-01 --to 2026-12-31
bk --company acme report trend --metric spending --account 5000 --from 2026-01-01 --to 2026-12-31
bk --company acme report trend --metric net-worth --period quarter --to 2026-12-31
```

- `--metric spending|net-worth` is required. Spending shows each expense
  account's debits minus credits in each period, including zero accounts and
  refunds, plus Total Spending. Categories are account codes and names.
- Net worth shows Total Assets, Total Liabilities and Net Worth at each period
  end, including history before `--from`. Assets are debits minus credits;
  liabilities are credits minus debits; net worth is assets minus liabilities.
  These are book values. No cross-period total is calculated.
- `--period month|quarter|year` defaults to month, with at most 120 periods.
- `--from DATE`, `--to DATE` are inclusive. End defaults to today; start defaults
  to January 1 of the end year. First and last periods are clipped; empty
  periods remain present. Invalid or reversed dates fail with `VALIDATION`.
- `--currency CODE` selects a single currency. Without it, infer the company's
  only transaction currency, use USD for an empty company, or fail if ambiguous.
- Table cells use major units. JSON command ID is `report.trend`; `data` includes
  `metric`, `period`, `from`, `to`, `currency`, `columns` (`label/from/to`), and
  `series` (`code`, `name`, `amounts`, `amounts_display`). Summary series have
  `code: null`; arrays align with columns. CSV uses `code,name,<period labels>`
  with integer minor-unit amounts, blank summary codes, and proper CSV quoting.
- Use `--account CODE` with `--metric spending` for a single expense account.
  Results and charts contain that account only, including zero-activity periods.
- MCP `report` accepts `kind: "trend"`, `metric`, and the same optional fields.

### `bk report tax-summary`

Entries grouped by tax category.

```bash
bk --company acme report tax-summary --from 2026-01-01 --to 2026-12-31
```

### `bk report schedule-c`

```sh
bk --company llc report schedule-c --from 2026-01-01 --to 2026-12-31 --json
bk --company llc report schedule-c --to 2026-12-31 --output-format csv
```

Options: `--from`, `--to`, `--currency`, `--output-format table|json|csv`.
Global `--format` and `--json` also work. Dates and currency follow `tax-summary`.
Maps case-insensitive `sched-c:<line>` tags to a static Schedule C line table.
JSON `data` includes `from`, `to`, `currency`, `lines`, `unmapped`, `untagged`.
Each activity row carries line/title, category, account fields, debit/credit
totals, and net. Income lines 1/6 are credit-positive; other lines debit-positive.
CSV has a `section` column and includes unmatched rows. JSON/CSV use integer
minor units; JSON adds decimal display strings. No deduction limits are applied.
See [the supported line table and full contract](../../tax-exports.md).

### `bk report form-1065`

```sh
bk --company acme report form-1065 --year 2025 --json
bk --company acme --format csv report form-1065 --year 2025
```

Alias: `1065`. `--year` is 2025 or 2026 and required. Global `--format` and
`--json` choose the output. Needs an `owner-basis setup` for a partnership, with
a `line` on each ordinary account and each partner's `role` and
`guaranteed_payments`. JSON `data` includes `complete`, `unresolved`, `notices`,
`page_1`, `page_1_sources`, `schedule_k`, `self_employment`, `schedule_m1`,
`schedule_m2` and `partners`. Rely on the figures only when `complete` is true.
See [Form 1065 and Schedule K-1](../../form-1065.md).

### `bk report 1099`

```sh
bk --company llc report 1099 --to 2026-12-31 --json
bk --company llc report 1099 --to 2026-12-31 --threshold 0 --format csv
```

Alias: `1099-nec`. Options: `--from`, `--to`, `--currency`, `--threshold`,
`--output-format table|json|csv`. Dates/currency match `tax-summary`. Threshold
is a nonnegative major-unit decimal. When omitted it defaults to `600` through
2025 and `2000` from 2026; equality qualifies. Only totals at or above the
threshold appear; `0` lists every payee. Annotate transactions with nonempty
string `payee` and optional string `tin`, `payee_address`, and `vendor_id`.
Grouping prefers `vendor_id`, then a linked counterparty, then a
whitespace-normalized payee. Conflicting nonempty details fail validation.
Customer receipts and credit-card or processor-settled lines are excluded. So are
payments to your own card or loan account when it has a bank feed, a reconciled
statement or statement clearings, `transfer` links, and payments reviewed in
`contractor-tax` as `outside_box_one`, such as a refundable deposit. A payment
counts when the books do not show that it is not a vendor's.
JSON `left_out` lists every payment not counted, including vendors under the
threshold, with `payee`, `reason`, `payment_count`, `total`, `recorded_payees`
and `transaction_ids`. `left_out_totals` has one row per `reason` with
`payment_count` and `total`; the table and CSV standard error show the same totals.
Over MCP, `left_out` omits `charged_to_liability`, `money_received` and
`no_payment` rows, where no money left an account, unless `detail` is true.
Each included transaction contributes its full debit total, counted once even
with split debit legs. JSON includes `threshold` and `vendors` with
payee/details, payment count, total, `recorded_payees`, and `meets_threshold`. CSV carries all vendor
fields, currency, period, and threshold. Monetary fields use minor units, with
JSON decimal displays. Trace using `txn list --filter-metadata 'payee=Name'`.
MCP `report` kinds `schedule-c` and `1099` return the same JSON payloads; vendor
`threshold` is an optional decimal string. These are book summaries, not tax
advice or filed forms. See [tax export conventions](../../tax-exports.md).

### `bk report ledger`

General ledger / account statement. For each account: an opening balance as of
the day before `--from` (zero without `--from`), one row per entry (ordered by
date, transaction id, entry id) with a running balance, and a closing balance.
Balances are on the account's normal side: `debits - credits` for asset and
expense accounts, `credits - debits` for liability, equity and revenue accounts.

```bash
bk --company acme report ledger
bk --company acme report ledger --account 1000 --from 2026-01-01 --to 2026-03-31
bk --company acme report ledger --account 1000 --account 4000 --currency EUR
bk --company acme report ledger --account 5000 --filter-metadata project=apollo
bk --company acme --format csv report ledger --account 1000
```

**Flags:**
- `--account CODE` (repeatable): Accounts to include. Default: every account
  with activity (entries in the period or a non-zero opening balance).
- `--from DATE`, `--to DATE`: Inclusive date range (`YYYY-MM-DD`).
- `--currency CODE`: Only entries of this currency. Default: the company's only
  transaction currency; if the company has several, the command fails with a
  validation error (exit 3) asking for `--currency`; with no transactions, USD.
- `--filter-metadata KEY=VALUE` (repeatable, AND-ed): only entries whose
  transaction metadata matches (same rule as `txn list`). The opening balance,
  running balances and closing balance count matching entries only, so the
  statement stays consistent; the table prints the active filter and JSON lists
  it in `metadata_filters`. Without `--account`, only accounts with matching
  activity are listed.

JSON adds `net_total_debits` and `net_total_credits` beside `total_debits` and
`total_credits` for each account, and the table adds a "Net of corrections"
row. Net totals remove reversed pairs and active recategorization moves whose
lines on the account all appear in the statement, so they never change the
closing balance. CSV output is unchanged.

**CSV:** one flat row per statement line. Columns: `account_code`,
`account_name`, `account_type`, `currency`, `row_type`, `date`,
`transaction_id`, `entry_id`, `description`, `reference`, `memo`, `debit`,
`credit`, `balance`. `row_type` is `opening` (balance only, date = `--from`),
`entry`, or `closing` (date = `--to`, `debit`/`credit` = period totals,
`balance` = closing balance). Amounts are minor units.

### `bk report aging`

Receivables / payables aging for one or more asset or liability accounts.

```bash
bk --company acme report aging --account 1100
bk --company acme report aging --account 2000 --as-of 2026-03-31
bk --company acme report aging --account 1100 --buckets 15,45
bk --company acme report aging --account 1100 --group-by-metadata customer
bk --company acme report aging --account 1100 --group-by customer --detail
bk --company acme report aging --account 1100 --method fifo
bk --company acme report aging --account 1100 --link-key invoice
bk --company acme report aging --account 1100 --currency EUR
bk --company acme report aging --account 1110 --account 1120
bk --company acme report aging --account 1100 --include-children --group-by customer
bk --company acme report aging --account 1100 --include-children --group-by customer --group-across-accounts
bk --company acme report aging --account 1100 --filter-metadata status=disputed
```

**Flags:**
- `--account CODE` (required, repeatable): an asset account (receivable: charges are debits, settlements are credits) or a liability account (payable: charges are credits, settlements are debits). Other account types, and a mix of asset and liability accounts, are a validation error (exit 3). Duplicates are ignored; accounts are reported in code order.
- `--include-children`: also age every account whose code starts with each `--account` code minus its trailing zeros (`1100` adds `1110`, `1120`, `11xx...`; `1110` adds `1110x...`). A code that is all zeros is rejected. There is no separate parent column: the rollup follows the chart-of-accounts code convention.
- `--as-of DATE`: include transactions dated on or before this date (default: today). Charges and settlements dated later are ignored, so rerunning for a past period end gives the same answer after later-dated payments are posted (back-dated postings on or before the date do change it). Document allocations count from their effective date until the date they are revoked, and payment links from the local date their audit receipt was recorded, so allocating, revoking or linking later with a later date does not change a past report. An allocation or revocation given an earlier `--date` does, and an undone link counts at no date. Metadata links have no date of their own: an `applies_to` value is part of its settlement and counts whenever the settlement does, and since `applies_to` is set only when the payment is posted, it cannot be added to a past settlement later.
- `--buckets N,N,...`: strictly ascending positive day bounds (default `30,60,90`, giving `Current`, `1-30`, `31-60`, `61-90`, `90+`)
- `--group-by-metadata KEY` (alias `--group-by KEY`): group by a key of the transaction metadata. Metadata is parsed leniently: if it is a JSON object holding a non-empty string or a number under `KEY`, that value is the counterparty; anything else (missing key, non-JSON text, JSON that is not an object, other value types) goes to `(unassigned)`.
- `--method specific|fifo` (default `specific`): how settlements are matched to charges (see below).
- `--link-key KEY` (default `applies_to`): metadata key on a settlement that points at the charge it paid. Not valid with `--method fifo` (exit 3).
- `--detail`: list the open charges under each counterparty in table and CSV output, each with the settlements applied to it (JSON always includes `open_items` and their `applied[]`).
- `--currency CODE`: currency to report. Defaults to the company's single transaction currency; if the company has several, `--currency` is required (exit 3); with no transactions, USD.
- `--group-across-accounts` (requires `--group-by`): with several accounts, show one row per counterparty combined across accounts (followed by account subtotals) instead of counterparty rows within each account. Matching is unchanged; JSON always has both views.
- `--filter-metadata KEY=VALUE` (repeatable, AND-ed; same rule as `txn list`): show only open charges whose transaction metadata matches. See "Metadata filter" below.

**Several accounts.** Each selected account is aged on its own, exactly as in a single-account run: FIFO and specific matching never cross accounts, so the combined totals equal the sum of the single-account runs. A specific link from a settlement on one selected account to a charge on another is not honoured and is reported with reason `other_account`. With `--group-by`, groups are formed within each account.

**Metadata filter.** Settlements are matched against every charge first; only then are the open items restricted to charges whose metadata matches. A filtered charge therefore keeps its original age and shows what is still open after the payments applied to it, whether they matched the filter or not (typically payments carry no `status`). This lets a disputed receivable stay in the AR account tagged `{"status":"disputed"}` instead of moving to another account, which would reset its age. Unapplied credit cannot be attributed to a charge, so it is not shown under a filter (`unapplied_credit` is 0), and the totals no longer tie to the account balance: the table shows the unfiltered balance separately, and JSON still has the real `account_balance`.

**How it works.** This account report measures age from transaction dates. Use `bk document aging` or MCP `document_aging` for open invoices and bills grouped by due date, and `document allocate` (MCP `document_allocate`) to record that a payment paid them. Entries on the account are netted per transaction; a net increase is a *charge* and a net decrease is a *settlement*. A transaction reversed with `txn reverse` (or a posting undo) and its reversal cancel out when both are dated on or before the as-of date, under either method: neither is aged or matched. For an asset account (receivables) charges are debits and settlements credits; for a liability account (payables) charges are credits and settlements debits -- the same command serves AR and AP. Transactions are processed by date (charges before settlements on the same date, then by id), per counterparty when grouping. Settlements beyond the open charges are reported as an *unapplied credit*, which later charges consume first. Each charge's remaining open amount is bucketed by age in days (`as_of - transaction date`; age 0 is `Current`). The report always reconciles: total open - unapplied credit = account balance as of the date.

**Matching methods.**
- `specific` (default): each settlement is applied in this order: its document allocations (exact amounts, to the allocated invoice or bill), then its payment links, then its metadata link (each up to the charge's open amount), then FIFO for anything left. Links are ignored on charges. Books without allocations or links age exactly as under `fifo`.
- `fifo`: every settlement is applied to the oldest open charges; document allocations and links are ignored.

**Which link to record.** Typed invoices and bills: `document allocate` (MCP `document_allocate`); account aging and `document aging` both honour it, so the two reports agree on what each document still owes. A refund recorded through payment collection is the exception: `document aging` reopens the invoice, while account aging shows the refund as its own open charge dated on the refund. Journal-only charges: `applies_to` in the payment's metadata when it is posted, or `txn link PAYMENT CHARGE --kind payment` (MCP `txn_link`, `source_id` the payment, `target_id` the charge) afterwards.

**Document allocations.** An active allocation applies exactly its amount from the payment (or credit) to the issue posting of the allocated document, before any link or FIFO matching and whatever the two dates, as long as the posting is a charge on the aged account. The rest of the settlement follows its payment links, metadata link and FIFO. An allocation that does not apply is reported in `unmatched_links` with `source: "allocation"` and an `allocation` object: `allocated_after_as_of` (it takes effect after `--as-of`), `allocation_reversed` (revoked on or before `--as-of`), or the usual reasons when the document's posting is not a charge on this account (`not_on_account`, `other_account`, `other_counterparty`). For typed documents whose payments are all allocated, each invoice's open amount in `report aging --account <control>` equals its `open_minor` in `document aging`, grouped or not. An amount left over after a payment's allocations is applied like any unlinked settlement: as unapplied credit when nothing else is open, or FIFO to another open charge.

**Matching summary.** Every report says how much of its result rests on oldest-first matching. JSON has `matching` at the top level, per account (`accounts[].matching`) and per counterparty group (`groups[].matching`): `scope`, then `allocated`, `linked` and `fifo`, each with `settlements` (how many distinct settlements had an amount applied that way) and `amount`/`amount_display` (the total applied that way). A settlement applied partly one way and partly another counts under each; unapplied credit consumed by a later charge counts as FIFO. A transaction that is a settlement on two selected accounts counts once at the top level. `scope` is `all_settlements` (every application, fully settled charges included) or, under `--filter-metadata`, `shown_items`: only amounts applied to the open items shown, so every level sums its rows. For each basis, `allocated.amount + linked.amount + fifo.amount` is the total applied. Each open item lists `applied[]`: `settlement_transaction_id`, `settlement_date`, `amount`/`amount_display` and `by` (`allocation`, `link` or `fifo`). The table prints a `Matching:` line (`Matching (amounts applied to the items shown):` under a filter) and, when any amount was applied FIFO, a `Note:` saying those ages assume oldest-first payment and naming the link key in use. CSV adds `allocated_settlements, allocated_amount, linked_settlements, linked_amount, fifo_settlements, fifo_amount` to every row.

**Payment links.** `bk txn link PAYMENT CHARGE --kind payment` (MCP `txn_link` with `kind: "payment"`, `source_id` the settlement, `target_id` the charge) is a link from that settlement to that charge. Several payment links on one settlement apply in the order they were created. They get the same checks and unmatched reasons as metadata links, reported with `source: "payment_link"`, `link` as `"txn:<id>"` and `resolved_by: "payment_link"`. A payment link applies only to a target it validly resolves to. When at least one of a settlement's payment links applies, a metadata link on the same settlement that resolves to exactly those transactions is silent; one naming other transactions is reported as `disagrees_with_payment_link` (an invalid one as `invalid`), with `fallback: "payment_link"`. When none of its payment links applies, each is reported with its own reason and the metadata link applies as if there were none. A payment link counts from the date its audit receipt was recorded: at an earlier `--as-of` it is reported as `link_after_as_of` and ignored. An undone link (`audit undo RECEIPT`) is ignored at every date.

`txn link` and MCP `txn_link` refuse a `payment` link recorded the wrong way round: when the source is a charge and the target a settlement on a receivable or payable account they share, and no shared account has them the right way round, the write fails with a validation error (exit 3) naming the order to use, for example: "payment link is reversed: transaction #12 is the charge and #15 the payment on account 1100; record it as `txn link 15 12 --kind payment` (source = the payment, target = the charge it paid)". When neither transaction settles the other on a shared receivable or payable account, the link is recorded with a `warnings` entry (`[warn]` on stderr in table output) saying the direction could not be told. When the two transactions mirror each other, so the source settles the target on one shared account and is the charge on another (a refund linked to the payment it returns), the link is recorded with a `warnings` entry naming both accounts. A reversed payment link that reaches a report anyway (recorded before this check, or reversed on one account and correct on another) is reported on the settlement as `reversed_direction`, naming both transactions and the fix, and the settlement is applied without it.

**Metadata links.** References are unique per company, so a payment cannot share its invoice's reference; instead the settlement's JSON metadata names the charge under the link key (default `applies_to`). Each target resolves against every posted transaction in the company:
- `"txn:42"` names transaction id 42. The `txn:` prefix matches in any case and must be followed by a positive integer without sign, spaces or leading zeros. Prefer this form whenever you link by id, including through `--meta` and MCP `meta`, which carry only strings. The prefix is reserved: `txn post`, `txn propose`, `txn import` (JSON and CSV), statement imports and their MCP tools reject a new reference that starts with `txn:` in any case, so `txn:<id>` cannot collide with a reference created from this release on. References stored before this release are left alone: when a posted transaction's reference equals the link string exactly, that reference wins (`resolved_by: "reference"`). Any other `txn:` string that matches no stored reference is `invalid`; in an array only that target is invalid, and the others still apply.
- a positive JSON integer (`42`) also names a transaction id; it is never looked up as a reference.
- any other string is the charge's `reference` (as posted with `txn post -r`), including `#`-prefixed strings: `"#42"` is the reference `#42` and nothing else.
- only when no transaction in the company has that reference and the string is a canonical positive integer (`"42"`: no sign, no leading zeros) is it used as a transaction id, reported as `integer_fallback`. A zero-padded `"042"` is only a reference. Invoice numbers look exactly like this, so link invoices by their reference or by `txn:<id>`.
- an array of these is applied in order (one payment covering several invoices). A repeated target applies again only to what is still open on that charge.

```bash
bk --company acme txn post -d "Invoice 102" -r INV-102 --debit 1100:300 --credit 4000:300 \
  -m '{"customer":"Globex"}'
bk --company acme txn post -d "Globex payment" --debit 1000:100 --credit 1100:100 \
  -m '{"customer":"Globex","applies_to":"INV-102"}'
# Or by transaction id:
bk --company acme txn post -d "Globex payment" --debit 1000:100 --credit 1100:100 \
  --meta applies_to=txn:57
```

Posting (`txn post`, `txn propose`, MCP `txn_post`/`txn_propose`) and JSON import (`txn import`, MCP `txn_import`) never reject an `applies_to` value, since a link may precede its charge. When the stored metadata carries one, the result adds `settlement_link`: `key`, the `value` as written, `targets[]` with each `link` and its `resolved` transaction (or `null`), and plain-language `warnings` for a target that matches nothing, an integer fallback, or an invalid value. Import resolves links after the whole batch, so a payment may come before its invoice in the file. In a dry run, a target that resolves to a row of the same batch is reported as that row, `{"batch_row": 2, "reference": "INV-9", "resolved_by": "reference"}`, with no transaction id and no advice naming one, because the row is rolled back. A credential that may post or propose but not read transactions (`txn.show`) gets each target's `resolved_by` only, with `transaction_id` kept when the link itself named the id (`explicit_id`, `integer_fallback`), and the note sets `details_withheld: true`; the target's reference, date and amount are left out. Table output prints the same as `[note]` and `[warn]` lines on stderr, for import as for posting, so stdout stays parseable. A skipped duplicate writes nothing and has no note. Custom `--link-key` keys are not checked at write time.

A link that cannot be honoured is ignored, a `[warn]` line is printed on stderr (unless `--quiet`), the table lists it under "Unmatched links", and JSON reports it in `unmatched_links` with its `source` (`allocation`, `payment_link` or `metadata`), `fallback` (what the settlement was applied by instead: `allocation`, `payment_link`, `metadata` or `fifo`) and `allocation` (the allocation's `id`, `document_id`, `document_number`, `charge_transaction_id`, `amount`/`amount_display` and `status`: `active`, `after_as_of` or `reversed`; `null` for links). Each entry names the transaction the link resolved to in `resolved` (`transaction_id`, `reference`, `date`, `amount` with `amount_display` and `currency` for the transaction's total, and `resolved_by`: `reference`, `explicit_id`, `integer_fallback` or `payment_link`), or `null` when it names none, so `not_a_charge` reads as "resolved to transaction 122, which is not a charge on this account". The reasons are: `not_found` (no transaction with that reference/id), `not_on_account` (the transaction has no entries on this account in this currency), `not_a_charge` (it is a settlement or nets to zero on this account), `charge_after_settlement` (the charge is dated after the settlement), `after_as_of` (the charge is dated after `--as-of`), `other_counterparty` (the charge belongs to another counterparty group), `other_account` (the charge is on another of the selected accounts), `invalid` (the value is not a non-empty string, a positive integer, or an array of those, or it is a `txn:` string that is neither a canonical id nor a stored reference), `disagrees_with_payment_link` (a metadata link naming other transactions than the settlement's applied payment links), `reversed_direction` (a payment link from a charge to this settlement), `link_after_as_of` (a payment link recorded after `--as-of`), `allocated_after_as_of` (an allocation effective after `--as-of`), `allocation_reversed` (an allocation revoked on or before `--as-of`), `charge_reversed` (the charge was reversed with `txn reverse` on or before `--as-of`). A link to a charge that is already fully settled is not an error: the amount simply falls back to FIFO.

**Credits, refunds and reversals.** On a receivable, every credit-side net movement is a settlement: payments, credit notes and write-offs. Under `fifo` it reduces the oldest open charge; under `specific`, allocate a credit to its document (`document credit` does this) or link it to the invoice (e.g. `{"applies_to":"INV-102"}`, or `txn link CREDIT INVOICE --kind payment`) and it cancels that invoice. A `txn reverse` reversal needs no link: it and the transaction it reverses cancel out, so reversing an invoice removes it and reversing a payment reopens what it paid at the original age. Every debit-side net movement is a charge: invoices, refunds paid out to the customer, and payment chargebacks (bounced payments). A charge first consumes any unapplied credit, so refunding an overpayment clears the credit; a chargeback that is not absorbed becomes a new open item aged from its own date. Payables mirror this with the sides swapped: bills and vendor refunds received are charges (credits), payments and vendor credit notes are settlements (debits).

**Net credit.** When settlements exceed the open charges the counterparty (or the account) is in *net credit*: the customer has prepaid or overpaid (for payables: we have prepaid or overpaid the vendor). Its open buckets are zero and the excess is shown as `Unapplied Credit`; `Net` (= total open - unapplied credit) is negative. The table marks it `CR` (e.g. `-150.00 CR`) and adds a legend line; CSV has a negative `net`; JSON has a negative `net` and `"net_credit": true`.

**Output.** Table output has columns for each bucket, `Total Open`, `Unapplied Credit` and `Net`, and these rows:
- without `--group-by`: one row per account (an `Account` column with code and name), then `Total`;
- with `--group-by` and one account: one row per counterparty, then `Total`;
- with `--group-by` and several accounts: per account, its counterparty rows and a `Subtotal` row (`Account` and `Counterparty` columns), then `Total`; with `--group-across-accounts`, the combined counterparty rows first, then one `Subtotal` per account, then `Total`.

With `--detail`, an "Open items" table follows for each counterparty (or each account when ungrouped): date, transaction id, reference, description, age (days), bucket, original amount, open amount and the settlements applied (one line each: `txn ID DATE AMOUNT by allocation`, `... by link` or `... FIFO`), plus an `Account` column with several accounts.

CSV (amounts in minor units) is one flat table in the same row order. Columns: `row_type, account, counterparty`, then (with `--detail` only) `transaction_id, date, reference, description, age_days, bucket, original_amount, open_amount`, then one column per bucket, `total_open, unapplied_credit, net, allocated_settlements, allocated_amount, linked_settlements, linked_amount, fifo_settlements, fifo_amount`, then (with `--detail` only) `applied`. `row_type` is `counterparty` (`account` is empty for rows combined across accounts), `account` (an account's only row when ungrouped, otherwise its subtotal; subtotals appear only with several accounts), or `total` (`account` and `counterparty` empty). With `--detail`, `item` rows (one per open charge; its open amount appears in its bucket column and in `total_open`, the settlements applied to it in the matching columns, and `applied` as `ID:AMOUNT:allocation|link|fifo` entries joined by `;`) precede the row that totals them.

### `bk report budget-variance`

Compare budgeted amounts to actual spending/revenue.

```bash
bk --company acme report budget-variance --year 2026
bk --company acme report budget-variance --year 2026 --month 3
bk --company acme report budget-variance --year 2026 --from 1 --to 6
bk --company acme report budget-variance --year 2026 --type expense
bk --company acme report budget-variance --year 2026 --include-unbudgeted
```

**Flags:**
- `--year YEAR` (required)
- `--month N`: Single month (mutually exclusive with `--from`/`--to`)
- `--from N`, `--to N`: Month range, 1-12 (defaults to full year)
- `--type TYPE`: Filter by account type
- `--currency CODE`: Currency of the budgets and actuals (env: `BEANKEEPER_CURRENCY`;
  inferred from the company's transactions when omitted, see above)
- `--include-unbudgeted`: Show accounts with actuals but no budget

**Variance logic:**
- Expense accounts: variance = budget - actual (positive = favorable, underspent)
- Revenue accounts: variance = actual - budget (positive = favorable, exceeded target)
- Status: `FAV`, `UNFAV`, or `ON BUDGET`

### Multi-column reports: `--period` and `--compare`

`report income-statement` and `report trial-balance` accept two options that
turn the single-column report into a multi-column one. Missing `--to` defaults
to today, and missing `--from` defaults to January 1 of the effective end year.
The options cannot be combined (usage error, exit code 2). Without either option
the output is unchanged.

```bash
# One column per month, plus a Total column and a Net Income row per month
bk --company acme report income-statement --from 2026-01-01 --to 2026-06-30 --period month

# Quarterly trial-balance activity, expense accounts only
bk --company acme report trial-balance --from 2026-01-01 --to 2026-12-31 --period quarter --type expense

# This quarter vs. the same quarter last year, with change and change %
bk --company acme report income-statement --from 2026-04-01 --to 2026-06-30 --compare prior-year

# This quarter vs. the previous quarter
bk --company acme report income-statement --from 2026-04-01 --to 2026-06-30 --compare prior-period
```

**Flags:**
- `--period month|quarter|year`: One column per calendar period between
  `--from` and `--to`, plus a `Total` column. The first and last periods are
  clipped to the range. Columns are labelled `2026-01`, `2026-Q1`, `2026`.
  At most 120 columns.
- `--compare prior-year|prior-period`: Adds a column for an earlier range,
  plus `Change` (current - prior) and `Change %` (relative to the absolute
  prior amount; `n/a` when the prior amount is 0).
  - `prior-year`: the same dates one year earlier (Feb 29 becomes Feb 28).
  - `prior-period`: the range of equal length ending the day before `--from`.
    When the range is whole calendar months it shifts back by that many
    months (Q2 compares with Q1, March with February).

**Amounts:** every cell is the account's net activity in that window on its
normal side (debit - credit for assets and expenses, credit - debit for
liabilities, equity and revenue), so a positive number is a "normal" balance.
Trial-balance columns show activity within each window, not cumulative
balances. The income statement adds `Total Revenue`, `Total Expenses` and
`Net Income` rows; the trial balance adds `Total Debits` and `Total Credits`
rows (raw debit/credit totals per window).

### `bk report reconciliation --account CODE`

Reconcile one account against a bank, card or carrier statement using entry
clearings (recorded with `bk txn clear`). Not to be confused with
`bk txn reconcile`, which finds orphaned intercompany correlations.

```bash
bk --company acme report reconciliation --account 1000
bk --company acme report reconciliation --account 1000 --to 2026-03-31
bk --company acme report reconciliation --account 1000 --to 2026-03-31 \
  --statement-balance 1234.56
bk --company acme report reconciliation --account 2100 --currency USD   # credit card

# Check one statement's cleared set against its total
bk --company acme report reconciliation --account 1200 \
  --statement STMT-2026-03 --statement-balance 1500

# Outstanding receivables for one carrier, grouped by policy
bk --company acme report reconciliation --account 1200 \
  --filter-metadata carrier=Acme --group-by-metadata policy
```

**Flags:**
- `--account CODE` (required): Account to reconcile
- `--to YYYY-MM-DD`: As-of date, inclusive (default: today). Point in time: only entries dated on or before it count; a clearing counts toward the cleared balance when `cleared_date <= --to`, and toward the reconciled balance only when it is reconciled and `reconciled_date <= --to`. So an item cleared later shows as uncleared as of an earlier date, and a clearing reconciled later shows as cleared but not reconciled (also with `--statement`)
- `--statement-balance AMT`: Statement ending balance in major units (e.g. `1234.56`, may be negative), on the account's normal side
- `--statement ID`: The cleared and reconciled balances count only this statement's clearings, so `--statement-balance` checks that statement alone. Outstanding items still reflect every statement's clearings
- `--filter-metadata KEY=VALUE` (repeatable, AND-ed): Only entries whose transaction metadata has top-level `KEY` equal to `VALUE` (same rule as `txn list`: strings exactly, numbers and booleans by their JSON text; null, arrays, objects and non-JSON metadata never match). Applies to every balance and the item list
- `--group-by-metadata KEY` (alias `--group-by`): Group outstanding items by top-level `KEY`, with per-group counts and subtotals; items without the key (or with null, blank or nested values) go to `(unassigned)`, listed last
- `--currency CODE`: Only entries of transactions in this currency. If omitted, the company's single transaction currency is used (USD if it has no transactions); if the company has several currencies, the command fails with `VALIDATION` and `--currency` is required

**Output:**
- Book balance (all entries), cleared balance (sum of clearings; only `--statement`'s when given), total cleared balance (all statements), and reconciled balance (reconciled clearings), all on the account's normal side (debit-normal for asset/expense, credit-normal for liability/equity/revenue)
- The outstanding entries, i.e. not fully cleared: entry id, transaction id, date, **reference**, description, **metadata**, amount, **cleared amount**, **remaining amount** (JSON also has `reconciled_amount` and the item's `clearings` as of `--to`). Partially cleared items are counted (`partially_cleared_count`) and flagged. Invariant: `book - total cleared = uncleared total` (the sum of the items' signed remaining amounts)
- With `--statement-balance`: the statement balance, `difference = statement - cleared`, and `reconciled: yes/no` (yes when the difference is zero)

**CSV:** one header row
`row_type,entry_id,transaction_id,date,reference,description,amount,cleared_amount,remaining_amount,currency,group,metadata`,
then one `entry` row per outstanding entry (`group` filled when grouping;
`metadata` as compact JSON or the raw text), one `group` row per group
(`description` and `group` = the value, `remaining_amount` = subtotal), then
`summary` rows whose `description` names the metric and whose `amount` holds
it (`book_balance`, `cleared_balance`, `total_cleared_balance`,
`reconciled_balance`, `uncleared_total`, plus `statement_balance`,
`difference`, and `reconciled` (`1`/`0`) when a statement balance is given).
Amounts are signed minor units.

#### AR/AP statement settlement mode

Use `--mode settlement` for carrier commissions or vendor settlement statements.
The default `--mode bank` keeps the bank behavior above. Settlement mode requires
`--statement` and an asset (AR) or liability (AP) account. `--statement-balance`
is the statement's **net payments**, rather than a bank ending balance.
`--link-key KEY` changes the payment link key from `applies_to` (settlement only).

```sh
bk --company agency report reconciliation --mode settlement --account 1210 \
  --statement S1 --statement-balance 1620 --to 2026-10-31
```

Entries are netted per transaction on the selected account and currency, as in
aging. Debits are charges for AR, credits for AP. `cleared_balance` sums only
charge clearings on this statement, plus signed charge-reversal clearings.
Clearing the payment entry cannot cancel that total.
`difference = statement_balance - cleared_balance`; `reconciled` means this
comparison is zero, even when short pays remain open. Overpayments and duplicate
lines above the charge applications leave a difference when included in the
statement net.

Typed payment links (`txn link PAYMENT CHARGE --kind payment`) count as links
and take precedence over metadata for the targets they validly resolve to,
exactly as in aging: a disagreeing metadata link next to an applied payment
link adds the reason `disagrees_with_payment_link`, and when no payment link
applies, the metadata link does. A payment link from a charge to the payment
adds `reversed_direction`. Unlike aging, settlement mode counts every active
payment link whatever date it was recorded, and it does not read document
allocations. Metadata links use aging's
specific-identification syntax and resolution rules:
`txn:<id>` strings and JSON integers are transaction ids (a stored reference
equal to the `txn:` string wins), other strings are references (a `#` prefix is
part of the reference), a canonical positive integer string falls back to an id
only when no transaction in the company has that reference, and arrays apply in
link order. Each applied or unmatched settlement lists its
`links[]`, each with `source` (`payment_link` or `metadata`), `link`, the
`resolved` transaction (as in aging) and the `reason` it was not applied
(`null` when it was). Links must name a charge
on the same account/currency, dated no later than the payment and `--to`.
Settlement mode does not apply unmatched payments or excess FIFO to unrelated
charges. Missing/invalid links and unusable targets are listed with reasons in
`unmatched_settlements`; partially usable arrays retain their reasons in
`applied_settlements`. Unmatched credits are never open charges.

For each charge, `expected` is the original net charge minus `txn reverse`
charge reversals through `--to`. `applied_this_statement` is its charge clearing
on the selected statement. `applied_total` is the greater of all charge clearings
(net of charge-reversal clearings) and linked payment allocations through `--to`,
so posting a payment and clearing its charge do not count twice. `remaining` is
`max(expected - applied_total, 0)`. `short_pay` is that remainder for a charge
with application on this statement; `overpay = max(applied_total - expected, 0)`.
For arrays, payments fill linked charges in order; excess stays on the last valid
charge and is shown explicitly. Separate duplicate postings remain visible;
posting retries with the same reference still use normal idempotency.

Open charges keep their original reference, date, metadata and `age_days`.
Charge reversals appear in `negative_charges`, dated and statement-scoped to
the reversal itself. Reversing a payment creates a new positive charge, as in
aging. Matching runs before metadata filtering. Filters select charges by their
metadata, and linked payments follow them even if payment metadata lacks the
filter key. Groups subtotal open charges using original metadata. Unmatched
credits use their own metadata for filtering. Charge and payment explanations
cover the account through `--to`, including other statements; only
`applied_this_statement` and the comparison are statement-scoped.

The JSON envelope, common fields and 12 CSV columns remain. `uncleared_entries`
contains only open charges; `uncleared_total` sums their remaining amounts. The
bank-only `book_balance - total_cleared_balance` invariant does not apply.
`book_balance` remains the filtered ledger balance; clearing balances contain
charge-side clearings. JSON adds `mode`, `link_key`, `charges`, `negative_charges`,
`applied_settlements`, and `unmatched_settlements` only in settlement mode.
CSV adds `charge`, `negative_charge`, `applied_settlement`, and
`unmatched_settlement` rows alongside `entry`, `group` and `summary` rows.
For charge rows, `amount` is expected, `cleared_amount` is applied this statement,
and `remaining_amount` is remaining. For settlement rows, `amount` is the
positive credit and `remaining_amount` its excess; reasons are appended to
`description`. Table output includes charges, applied settlements and unmatched
settlements sections.

### `bk report cash-flow`

Cash flow statement for a period using the direct method.

```bash
bk --company acme report cash-flow --from 2026-01-01 --to 2026-12-31
bk --company acme report cash-flow --from 2026-01-01 --to 2026-03-31 \
  --cash-account 1000 --cash-account 1010
bk --company acme report cash-flow --from 2026-01-01 --to 2026-12-31 --currency EUR
```

**Flags:**
- `--from DATE`, `--to DATE` (inclusive, `YYYY-MM-DD`): the end defaults to today; the start defaults to January 1 of the effective end year
- `--cash-account CODE` (repeatable): accounts to treat as cash; each must exist and be an asset
- `--currency CODE`: report currency. Defaults to the company's only transaction currency; if the company has several, `--currency` is required (validation error); with no transactions, USD

**Default cash accounts:** Without `--cash-account`, reports include accounts explicitly classified as `cash` or `cash_equivalent`, independent of their names. Bundled templates classify their cash accounts. New custom accounts default to `non_cash`.

Classify a wallet with `bk --company acme account classify 1050 cash`, or a money-market cash equivalent with `bk --company acme account classify 1060 cash_equivalent`. MCP offers the same operation as `account_classify` with `company`, `code`, and `cash_class`.

The result includes an audit receipt; undo it with `bk --company acme audit undo RECEIPT` or `audit_undo`. Reclassifying to `non_cash` also records a new audited change.

Existing books retain their former cash selection through a one-time migration; classify any omitted assets explicitly. Summary and cash-flow use the same stored classification, and renaming an account never changes its cash membership. `--cash-account` remains an explicit replacement selection. Cash equivalents use ledger book values, never invented market prices. A cash-flow report with no classified accounts returns a validation error with classification guidance. Transfers between cash accounts net to zero and are excluded.

**Method:**
- Only transactions dated in the range, in the report currency, whose cash entries have a non-zero net movement are included. Transfers between two cash accounts net to zero and are excluded.
- Each non-cash entry of such a transaction is attributed directly to its account: a credit to the counter-account is an inflow, a debit an outflow. Per transaction these sum exactly to the net cash movement, so split transactions need no allocation.
- Sections by counter-account type: revenue/expense = **Operating**; non-cash asset (receivables, inventory, equipment, ...) = **Investing**; liability/equity = **Financing**. The schema has no current/non-current distinction, so working-capital assets land in Investing.
- Opening cash = cash balance before `--from`; closing cash = cash balance through `--to`, computed independently. `opening + net change = closing` is checked and a mismatch is flagged (`[!!] MISMATCH` in the table, `reconciled: false` in JSON).
- CSV columns: `row_type,section,code,name,account_type,amount` with `row_type` `line`, `subtotal` or `summary` (amounts in minor units).

## Categorization rules

`bk rule` manages company-scoped mappings applied automatically during CSV and
OFX/QFX bank imports. Supply `--company` or `BEANKEEPER_COMPANY`.

```bash
bk --company acme rule create --contains Starbucks --account 5000 --priority 10
bk --company acme rule list --json
bk --company acme rule list --format csv
bk --company acme rule match --description 'Starbucks 102' --json
bk --company acme rule amend "$RULE_ID" --contains Starbucks --account 5100 --priority 10
bk --company acme rule create --contains 'ACME STORE' --direction inflow --account 4900
bk --company acme rule create --description-regex '^stripe[ -]payout' \
  --bank-account 1010 --amount-eq 291.00 --currency USD --account 4900
bk --company acme rule create --direction outflow --amount-gt 500 --account 1500 --priority 5
bk --company acme rule apply --account 9000 --from 2026-01-01 --dry-run
bk --company acme rule delete "$RULE_ID" --force
```

- `create --account CODE [conditions] [actions] [--priority INTEGER]`: stores a
  rule with a `rule_...` TypeID. Give at least one condition:
  - `--contains TEXT`: the pattern is trimmed, must be nonempty, and is
    normalized using Unicode lowercase.
  - `--description-regex PATTERN`: a case-insensitive Rust regular
    expression searched within the description. Use anchors for an exact
    start or end. The pattern must be nonblank and at most 512 bytes.
  - `--bank-account CODE`: match only activity from this source bank or
    card account. The code must name an active asset or liability account in
    this book, different from the destination. For existing postings,
    the source must be the single asset or liability entry on the opposite
    side of the categorized line.
  - `--direction inflow|outflow`: inflow when money arrived in the bank
    account, outflow when it left.
  - `--amount-eq`, `--amount-gt`, `--amount-lt AMOUNT`: the positive line
    amount in major units, exact or exclusive bounds. `--currency CODE`
    defaults to the book's only currency. A line in another currency does
    not match.
  - `--counterparty ID`: the transaction's linked counterparty, or when it
    has none, the counterparty's name appearing in the description. Both
    sides are split into words of letters and digits and compared without
    case or accents (Unicode NFKD with combining marks removed), so "Café
    Ñandú" matches "CAFE NANDU MERIDA". Every word of the name must appear as
    a whole word of the description, together and in the same order, and the
    name must have at least one word of three or more letters or digits.
    "AT&T", "BP" or "3M" therefore match only through a link, and `create`
    and `amend` return a `warnings` entry for such a name (printed on stderr
    in table output).

  A rule fires when all of its conditions hold. Actions run when it fires:
  `--set-counterparty ID` links an unlinked transaction to that counterparty,
  and `--set-project ID` attributes the categorized line, which must be on an
  income or expense account in the project's currency. The destination
  account must exist in this company. Priority defaults to `0`; negative
  values are supported. JSON rules add `bank_account`, `description_regex`,
  `direction`, `currency`, `amount_eq`,
  `amount_gt`, `amount_lt` (minor units with `_display` companions),
  `counterparty`, `set_counterparty` and `set_project` only when set.
- `list`: returns rules in evaluation order, highest priority first, then
  ascending rule ID. JSON `data` is an array of `{id, company_slug, contains,
  account_code, priority}` objects. A rule that cannot fire because its
  account, source bank account, counterparty or project is archived adds
  `inactive`, a list of `{target, id}` with `target` `account`, `bank_account`,
  `set_counterparty` or `set_project`.
  Table and CSV output has the columns `id`, `contains`, `account_code`,
  `priority`, `conditions` (every condition in plain words, so a rule without
  `contains` still shows what it matches), `actions` and `inactive`. `create`
  and `amend` return a one-element array, with `warnings` when the rule can
  match its counterparty only through a link. Amended rules also carry
  `supersedes` with the prior rule ID. Creating or amending a rule with
  `--set-counterparty` or `--set-project` needs the capability
  `counterparty associate` and `project split` need (bookkeeping access for a
  direct credential, correction proposals for a propose-only one); otherwise
  it returns `FORBIDDEN` (exit 7). Rules without actions need only posting
  access.
- `amend ID --account CODE [conditions] [actions] [--priority INTEGER]`
  supersedes an active rule with the full replacement terms, including the
  default priority when omitted. Use the returned ID for subsequent changes.
- `match --description TEXT [--direction D] [--amount AMOUNT [--currency CODE]]
  [--counterparty ID]` checks the same rule order without posting. A condition
  on a fact you leave out does not hold. JSON returns
  `{"outcome":"match","rule":{...}}` or `{"outcome":"no_match"}`.
- `apply --account CODE [--from DATE] [--to DATE] [--rule ID] [--dry-run]
  [--selection-token TOKEN] [--posting-reference REF [--on-conflict skip]]`
  checks every line on a category or suspense account in the date range
  against one rule or every active rule. Rules are not applied to asset or
  liability accounts, which hold the bank or card side of each transaction:
  such an account returns `RULE_STATEMENT_ACCOUNT` (exit 3) with
  `details.account` and `details.account_type`. To move lines that sit on
  one, use `txn bulk recategorize`. A line's direction comes from the
  transaction's single bank-side line (the one asset or liability line
  besides it): the line is an inflow or outflow only when it is on the
  opposite side of that line. With no bank-side line, more than one, or a
  line on the same side (such as a fee beside the bank line), a direction
  condition does not hold. Each line a rule fires for moves to the
  rule's account through the audited recategorize path, then gets the rule's
  actions. A move is dated on the line's date, or on the day the line's last
  move was undone when that is later, so applying again after an undo needs
  no extra input; such a line's `effect` carries `move_date` and the result
  counts them in `moves_dated_after_undo`. A line in a closed period is
  listed in `blocked` and never moved into another period. A line already on the rule's account gets only the actions it is
  missing (`change: "actions_only"`). Lines a single-line guard refuses, such
  as reconciled or closed-period lines or a rule account already on the
  transaction, are left out and listed in `blocked` (`count`, at most 10
  `lines` with `transaction_id`, `entry_id`, `date`, `code`, `reason`, and
  `truncated`) in both the dry run and the apply. The result has the shape of
  `txn bulk recategorize`, with `action` `apply_rules`, `moves`,
  `actions_only`, `not_matched`, `unchanged`, `blocked`, `inactive_rules`, and
  each line's `rule`, `change`, `effect` (the planned destination, link and
  project), `set_counterparty`, `set_project`, `counterparty_receipt_id`,
  `project_receipt_id` and `skipped_actions`. The `selection_token` covers each
  changed line's rule version, destination and actions. The batch is atomic
  and selects at most 500 lines; an exact retry returns the original lines
  and rule effects. The batch `receipt_id` is the receipt of the first moved
  line. When no line moves (every changed line got actions only), there is no
  batch receipt: the result has `no_batch_receipt: "actions_only"` and each
  link or attribution has its own receipt on its line. Undoing the batch
  receipt reverses every moved line and nets out its project attribution in
  the month the reversal is dated. It does not remove counterparty links:
  those made on moved lines are listed in `remaining_counterparty_links`
  (`transaction`, `counterparty`, `receipt`), and links and attributions made
  on actions-only lines are not part of the batch and are not listed. Undo
  cannot remove a link (its receipt returns
  `UNDO_UNSUPPORTED`); change one with `counterparty associate` and another
  counterparty, and change an attribution with `project split`. A rule with
  actions is refused with `FORBIDDEN` for a credential that cannot link
  counterparties or attribute projects. Propose-only access queues one
  proposal that freezes each line's rule version, destination and actions; an
  approver other than the proposer applies exactly those, and approval fails
  whole with `SELECTION_CHANGED` if any changed.
- `delete ID [--force]`: removes only this company's rule. Prompts on interactive
  stdin unless forced. JSON `data` is `{deleted: ID}`. Unknown or inactive IDs
  return `NOT_FOUND` (exit 5).

Matching lowercases the entire imported description and finds a literal
substring; `%`, `_`, and regex characters are ordinary text. CSV uses its mapped
description column. OFX combines `NAME` and `MEMO`. The first match selects the
contra account, preserving the bank account, direction, amount, currency, and
source reference. Both inflows and outflows are eligible. Unmatched rows use the
required `--suspense` account. A rule selecting the bank itself causes an import
validation error (CSV rolls back the batch; OFX records a per-row error).
Account tax defaults are inherited by the actual selected entries.

Rules apply to dry runs. CSV and OFX results name the firing rule in each
line's `rule` field and report what its actions did: `set_counterparty`,
`set_project`, `counterparty_receipt_id`, `project_receipt_id` (applied runs
only) and `skipped_actions`, each `{action, reason, message}` with `reason`
`currency` (the project uses another currency), `permission` (the credential
cannot link counterparties or attribute projects), `linked_elsewhere`,
`attributed_elsewhere`, `proposed` (the posting awaits approval) or
`statement_batch` (a reviewed setup statement batch). A skipped action never
fails the import; the line is still categorized. Bank-feed posting and
`ledger_setup_statement_import` with a direct credential run the same actions
(a propose-only one reports them as `proposed`), and bank-feed review names
the suggesting rule in `suggested_rule`. The reviewed setup path
(`ledger_setup_statement_preview`, then `ledger_setup_statement_commit`)
posts exactly the previewed journals and runs no actions: each previewed row
and each created row of the commit receipt reports `rule` and
`skipped_actions` with reason `statement_batch`. After the commit, run
`rule apply` on the rule's account to add the missing links and projects.
Table output prints each row's rule effects and skipped actions, and every
`inactive_rules` message, after the import summary. A result adds `inactive_rules`
when a rule that would have matched first cannot fire because its account,
counterparty or project is archived: each notice has `rule_id`,
`account_code`, `reasons` (`{target, id}`), `lines` and `message`. JSON
journal batches remain explicit and ignore rules.
Generated CSV references are computed before categorization, so adding or
removing rules does not duplicate existing transactions. Previously posted
transactions remain unchanged. Updates are atomic with audit snapshots
(`--entity rule`, actions `create`, `rule_supersede`, `rule_deactivate`, and
`rule_delete`). Use `bk --company COMPANY rule undo RULE_ID` to deactivate an
original rule with a signed `ledger/admin` credential. The rule record and its
account reference are retained. See the [JSON response](json-api.md#rule-undo).

| MCP tool | Arguments |
|---|---|
| `rule_list` | `company` |
| `rule_create` | `company`, `account`, at least one of `contains`, `direction`, `amount_eq`, `amount_gt`, `amount_lt`, `counterparty`; optional `currency`, `set_counterparty`, `set_project`, integer `priority` |
| `rule_amend` | `company`, `id`, then the `rule_create` terms |
| `rule_match` | `company`, `description`, optional `direction`, `amount`, `currency`, `counterparty` |
| `rule_apply` | `company`, `account`, optional `from`, `to`, `rule`, `dry_run`, `selection_token`, `posting_reference`, `on_conflict` |
| `rule_undo` | `company`, created rule `id` |
| `rule_delete` | `company`, `id` |

## Standing bookkeeping and inform preferences

Use `bk --company COMPANY bookkeeping-policy show` to read both instructions.
Use `bk --company COMPANY bookkeeping-policy set sales-tax=VALUE` or
`bk --company COMPANY bookkeeping-policy set processor-fees=VALUE` to set one.

| Policy kind | Values |
|---|---|
| `sales-tax` | `unset`, `track-liability`, `marketplace-remitted`, `not-applicable` |
| `processor-fees` | `unset`, `separate-expense`, `net-from-revenue` |

Use `bk --company COMPANY inform-preference show` or
`bk --company COMPANY inform-preference set VALUE`. Values are `per-change`
(the default), `daily-digest` and `weekly-digest`.

| MCP tool | Arguments | Result |
|---|---|---|
| `bookkeeping_policy_show` | `company` | `{sales_tax, processor_fees}` |
| `bookkeeping_policy_set` | `company`, `policy` with `{kind, value}` | `{sales_tax, processor_fees}` |
| `inform_preference_show` | `company` | `{preference}` |
| `inform_preference_set` | `company`, `preference` | `{preference}` |

Setting changes take effect immediately and audit both values under
`bookkeeping_policy` or `inform_preference`. Restore an earlier value with the
same set operation. Repeating a configured value leaves the audit history
unchanged. These settings record the owner's instructions for the agent and
leave posted transactions and capability enforcement intact.

## Audit

The ledger is append-only: posted transactions are never edited or deleted
(corrections go through reversing entries). The few operations that *do* change
existing rows in place each append an immutable record to the audit trail,
capturing the actor (`--actor` / `BK_ACTOR`), a timestamp, and JSON before/after
snapshots. The recorded operations are:

| Action | Recorded when |
|--------|---------------|
| `status_change` | `bk txn clear` adds, promotes or removes an entry's clearings. `before`/`after` hold the derived entry `status` and `cleared_amount`; `after` adds `op` (`clear`, `reconcile`, `unclear`) and `clearings` (id, amount, cleared_date, reconciled_date, statement, status of the affected rows). Skips record nothing |
| `metadata_set`, `metadata_unset` | `bk txn meta set/unset` records one whole-object snapshot pair and receipt per changed batch. |
| `metadata_restore` | `bk audit undo` restores prior annotations and links to the original receipt. |
| `reverse` | `bk txn reverse` posts and links a reversal |
| `correlate` | `bk txn post --correlate` links a partner transaction |
| `proposal_approve`, `proposal_reject` | Approval, rejection or withdrawal snapshots, filter with `--entity proposal` |
| `limit_set` | Spend limit set/clear snapshots, filter with `--entity spend_limit` |
| `budget_set` | `bk budget set` creates or revises a budget (prior amount captured) |
| `budget_delete` | `bk budget delete` removes a budget |
| `account_delete` | `bk account delete` removes an account |
| `company_delete` | `bk company delete` removes a company |

### `bk audit log`

List recorded changes, most recent first. Does not require `--company` (scans
all by default).

```bash
bk audit log                                      # 50 most recent changes
bk audit log --company acme                        # one company
bk audit log --by-actor month-end                  # one recorded actor label
bk audit log --entity entry                        # clearance/reconciliation history
bk audit log --action company-delete --limit 100   # last 100 company deletions
bk audit log --json                                # full before/after snapshots
```

**Flags:**
- `--company SLUG`: Restrict to one company
- `--by-actor NAME` and `--agent URI`: Match the recorded label and verified URI respectively. Both filters apply when supplied together.
- `--entity KIND`: One of `entry`, `transaction`, `budget`, `account`, `company`
- `--action KIND`: One of `metadata_set`, `metadata_unset`, `metadata_restore`, `status-change`, `correlate`, `reverse`, `budget-set`, `budget-delete`, `account-delete`, `company-delete`
- `--limit N` (default: 50), `--offset N` (default: 0)

JSON keeps the row array and adds `meta.pagination` (`limit`, `offset`, `returned`,
`total`, `has_more`). Table mode signals more rows on stderr unless quiet.
Continue with `--offset`; the total uses the same agent/company/entity/action filters.
Audit JSON also includes parsed `before_display` and `after_display` snapshots
with decimal monetary companions; original snapshot strings and hashes remain
unchanged. See [amount conventions](json-api.md#amount-conventions).

### `bk audit receipts` and `bk audit undo`

```sh
bk --company acme --json audit receipts --cursor 40 --limit 10
bk --company acme --json audit receipts --continuation "$next"
bk --company acme --json audit undo 52
```

Set `next` to the `continuation` from the previous page. Save `through` as
the next cursor once `continuation` is null. In direct mode a signed agent can
reverse a posting or restore annotations or a prior account label. Account
archiving and grouped setup undo require a signed `ledger/admin` credential.
In proposal-only mode the agent submits eligible corrections for a signed approver.
[Receipt paging, result fields, and error codes](json-api.md#audit-receipts)

## Agent spend limits

```sh
bk agent limit set URI --company acme --currency USD --max-post 500 --daily-limit 2000
bk agent limit show URI [--company acme]
bk agent limit clear URI [--company acme]
```

`set` requires a company, currency and at least one nonnegative major-unit cap.
It replaces that currency's row; omitted caps become unlimited. `show` returns
rows, optionally scoped by company. `clear` removes all currency rows in scope,
or all companies when no company flag/environment default is set. Set/clear
requires `ledger/admin` under enforcement and records `limit_set`; show requires
`ledger/read`. JSON rows contain `agent_uri`, `company_slug`, `currency`,
`max_post`, `daily_limit` and monetary display strings; clear returns `{cleared:N}`.

All live tokens for one URI share company/currency limits. `max-post` measures
total debits including splits. `daily-limit` sums posted debits on the transaction
`date`, including approved requests charged to the proposer. Pending requests
consume nothing; backdated/future-dated posts use their specified date's bucket.
No rows means no amount cap. With any row for an agent/company, postings in an
unconfigured currency fail closed with `FORBIDDEN` (exit 7). Imports, loan,
investment and schedule posts use the same atomic check. Configured limits apply
to verified agents even with enforcement off; named actors without tokens have
no URI bucket. See [identity documentation](../../agent-identity.md#spend-limits-and-proposals)
for bootstrap, ownership and migration details.

## Agent identity

- `bk key init`: create one local root in an **encrypted** existing ledger.
  Returns public `kid`, `trust_root`, `public_key`; refuses reinitialization.
- `bk agent issue --name PREFIX --public-key BASE64 [--caps PATH,...] [--ttl 8h]`:
  issue an attestation for the supplied Ed25519 public key. `--generate-key`
  replaces `--public-key` and prints the agent private seed once as hex.
  Names are lowercase TypeID prefixes. The URI path is `ledger`, allowing sibling
  grants. Bare `ledger` is rejected. Capabilities default to `ledger/read,ledger/post` and must be under
  `ledger`. TTL accepts positive `s`, `m`, `h`, `d` values, maximum `30d`.
- `bk agent list`: list public claims and nullable `revoked_at`, without tokens
  or private keys.
- `bk agent revoke URI_OR_JTI`: revoke one token or all current tokens for a URI.
  Repeating is a no-op. Unknown targets return `NOT_FOUND`.
- `bk audit log --agent URI`: select audit rows attributed to that verified URI.

All support `--json`. Issue data includes `agent_uri`, `token_jti`, `agent_key`,
`capabilities`, `issued_at`, `expires_at`, `token`, plus `private_key` only when
requested. JSON envelopes add `meta.agent` when a valid token is supplied.
`txn show`/`list` and audit rows expose nullable `agent_uri`/`token_jti`;
audit rows expose their recorded `hash_version`. Schema v27 writes version 7.
Audit filters also support entities `key`, `agent` and actions `create`,
`key-init`, `token-issue`, `token-revoke`, `attach` (JSON uses underscores).

`bk mcp serve` accepts the global token flag/environment variable per process.
Stdio verifies it at startup and on every call, including live revocations. HTTP
uses it only when the request has no Authorization header; every HTTP request
requires a verified token even with enforcement off. Tool arguments do not accept
tokens. While enforcement is off, CLI and stdio still accept tokenless named actors.

Tokens remain bearer credentials without proof of agent private-key possession.
Capability checks apply when this ledger enables enforcement. `init` rejects
supplied tokens before modifying files; initialize the new
ledger and root without one. Root keys travel with full encrypted DB backups,
not accounting exports. There is no recovery or rotation command in this phase.
See [identity setup and limits](../../agent-identity.md).

## Investment lots

`security create SYMBOL --name NAME [--currency USD]`, `security list`, and
`security price SYMBOL --date DATE --price AMOUNT` maintain company-scoped
securities and append-only prices. `investment buy SYMBOL --quantity Q --cost C
--date DATE --asset ACCOUNT --cash ACCOUNT [--reference KEY]` creates a purchase
lot. `investment sell SYMBOL --quantity Q --proceeds P --date DATE --asset ACCOUNT
--cash ACCOUNT --gain REVENUE_ACCOUNT [--method fifo|lifo|specific] [--lot LOT_ID]
[--reference KEY]` relieves lots and records gain/loss in one transaction.
`investment lots SYMBOL` includes original and remaining basis/quantities;
`investment holdings [--as-of DATE]` reports valuations without postings.

All commands require a company and support table/JSON/CSV output. MCP mirrors
them as `security_create`, `security_list`, `security_price`, `investment_buy`,
`investment_sell`, `investment_lots`, and `investment_holdings`. The three reads
remain available with `mcp serve --read-only`. See the [full investment guide](../../investments.md)
for account setup, exact quantities, rounding, date ordering, and phase-one limits.


## Capability policy

```sh
bk policy show
bk policy set --enforce on
bk --agent-token "$ADMIN_TOKEN" policy set --enforce off
```

Enforcement defaults off, including for upgraded ledgers. Before enabling, issue
and save a token with `ledger/read,ledger/admin`. A named actor can enable while
off; afterward all ledger commands require tokens and policy changes require
`ledger/admin`. `policy show` requires `ledger/read`. JSON data is
`{"enforce": true, "updated_at": "<UTC timestamp>"}`. Changes append atomic
`policy_change` before/after audit snapshots, filterable with
`audit log --entity policy --action policy_change`. Repeating a state is a no-op.

| Required capability | Commands |
| --- | --- |
| `ledger/read` | List/show, report, export, verify, audit log, agent list, policy show, loan schedule |
| `ledger/post` | txn post/import/attach/meta set/unset, investment buy/sell, security create/price, loan pay, schedule create/run/cancel, rule create/amend/delete, bookkeeping-policy set, inform-preference set |
| `ledger/propose` | txn propose, list/withdraw owned proposals |
| `ledger/approve` | List all proposals, txn approve/reject |
| `ledger/reverse` | Reverse postings and undo eligible audit receipts |
| `ledger/reconcile` | statement clearing and reconciliation in direct mode |
| `ledger/budget` | budget set/delete |
| `ledger/admin` | company/account create/delete, key init, agent issue/revoke, agent limit set/clear, policy set, backup/restore |

Matching uses leaf requirements and path segments. Neither `ledger/admin` nor
`ledger/post` grants sibling capabilities; issue their explicit union when
needed. Bare `ledger` grants are rejected at issuance and acceptance. A missing
or rejected token produces `UNAUTHORIZED` (exit 6). A verified token lacking the
required grant produces `FORBIDDEN` (exit 7), naming that grant without secrets.

New-ledger `init` rejects supplied tokens. To overwrite an enforced ledger,
first disable enforcement with an admin token; `init --force` checks the actual
`--path`/`--db` destination with the existing passphrase. Unreadable ledgers are
not overwritten. `loan schedule` is a standalone calculation and does not open
a ledger.

Stdio MCP filters tools by token grants at startup; HTTP filters discovery by
the current request's token and policy. Both recheck policy and grants on every call. `--read-only` removes all writes even with broader grants. Restart stdio MCP to refresh discovery after a policy change.
Back up before the schema v18 migration: v1/v2 audit hashes are preserved, but
new v3 audit rows block older binaries from appending, even with enforcement off.
See [identity setup and limits](../../agent-identity.md).

### What changed: comparisons and explanations

`income-statement`, `trial-balance`, `trend`, `cash-flow`, `balance` and
`balance-sheet` accept `--compare previous|year-ago|YYYY-MM-DD..YYYY-MM-DD`.
`prior-period` and `prior-year` remain aliases. `--explain-change ACCOUNT_CODE`
requires comparison and returns ranked transactions and payees for that line.
The MCP `report` tool accepts strings `compare` and `explain_change` with the
same semantics. For spending by category select `trend --metric spending`.

[Full comparison contract](../../comparisons.md) covers date defaults, activity
versus snapshots, currency handling, zero bases, movers, CSV rows and Desktop
links. `--period` remains exclusive with `--compare` on income/trial reports;
trend comparison compares the full selected range rather than calendar buckets.

## Customers and vendors

A counterparty belongs to one company. Its `party_` ID distinguishes records
that share a display name and remains stable across name changes. Use
`customer`, `vendor`, or `both` as the role. Optional payment terms are
calendar days from issue, from 0 through 365. The directory does not store
tax identifiers.

```sh
bk --company acme counterparty create --name "Clearwater" --role both --payment-terms 30
bk --company acme counterparty list --search Clear --limit 20
bk --company acme counterparty show PARTY_ID
bk --company acme counterparty amend PARTY_ID --name "Clearwater North" --clear-payment-terms
bk --company acme counterparty associate PARTY_ID 42
bk --company acme counterparty archive PARTY_ID
```

Use the same associate command for new and historical postings. It records
an association with an audit receipt without changing journal entries.
A later association replaces the current one and records both values.
Archive retains history while blocking new associations. Show can still
find an archived record, and list includes it only with `--include-archived`.
Mutations require `ledger/admin` when enforcement applies. Read operations
require `ledger/read`. List and suggestion pages provide `next_offset` in JSON.

Preview links for unassociated transactions with
`counterparty suggest --label customer` or `--label vendor`. The preview
uses ASCII case-insensitive name matching and shows every candidate up to
the per-item cap. It makes no changes, including for a unique candidate.
Use the explicit ID and transaction number to apply a selected association.

Aging and financial summary preserve their original behavior by default.
Pass `report aging --group-by-counterparty` or
`summary --group-by-counterparty` to match settlements within each linked
counterparty. Unassociated rows fall back to customer/vendor
metadata and appear under legacy labels in aging. With aging, supply
`--group-by-metadata KEY` alongside the new option to choose a different
legacy field. Aging still measures from transaction dates. The party profile
and associations used by grouping are the current records.

MCP exposes `counterparty_create`, `counterparty_amend`,
`counterparty_archive`, `counterparty_associate`, `counterparty_list`,
`counterparty_show`, and `counterparty_suggest`. Amendment takes a `patch`
object. Omit a field to keep it. For optional contact fields, use
`"clear"` or `{"set": value}`. Pass `group_by_counterparty: true` to the
`report` aging or `financial_summary` tools to opt in.

## Import finalized payroll

A payroll provider adapter can export aggregate employer totals to this JSON
format. Use currency minor units throughout the file. Each included component
has a positive amount and a corresponding account code. Omit components with
a zero amount. The supplied control total must agree with both journal sides.

```json
{
  "run": {
    "key": {
      "provider": "provider-adapter",
      "organization": "employer-key",
      "run": "finalized-run-key"
    },
    "revision": 1,
    "kind": "regular",
    "period": {"start": "2026-01-01", "end": "2026-01-14"},
    "pay_date": "2026-01-16",
    "currency": "USD",
    "total_minor": 10000,
    "components": [
      {"component": "gross_wages", "amount_minor": 10000},
      {"component": "net_pay", "amount_minor": 8000},
      {"component": "tax_withholdings", "amount_minor": 2000}
    ]
  },
  "accounts": [
    {"component": "gross_wages", "code": "5000"},
    {"component": "net_pay", "code": "2000"},
    {"component": "tax_withholdings", "code": "2100"}
  ]
}
```

Debit components are `gross_wages`, `reimbursements`, `employer_taxes`,
`employer_benefits`, and `provider_fees`. Map those to expense accounts.
Credit components are `net_pay`, `tax_withholdings`, `benefit_withholdings`,
and `funding_clearing`. Map those to liability accounts. Combine taxes paid by
the employer and employee into the tax liability where appropriate. Use
`off_cycle` for a distinct, separately finalized payroll run.

MCP exposes the same reviewed workflow. `payroll_preview` takes `company` and `export_json`, the aggregate export encoded as a JSON string. Pass those fields and the reviewed `digest` to `payroll_import`. `payroll_show` takes `company` and `payroll`. `payroll_fund` also takes `liability_entry`, `payment_transaction`, `payment_entry`, and `amount_minor`. Preview and show use ledger read access. Import uses direct posting or proposal permissions, and fund uses reconciliation access. Omit individual employee data from exports.


```sh
bk --company acme --json payroll preview --file payroll.json
bk --company acme --json payroll import --file payroll.json --digest REVIEWED_DIGEST
bk --company acme --json payroll show --payroll PAYROLL_ID
bk --company acme --json payroll fund --payroll PAYROLL_ID \
  --liability-entry 20 --payment-transaction 18 --payment-entry 42 \
  --amount-minor 2500
```

Preview prints the journal and its review digest. Import rechecks the exact
plan and returns its payroll TypeID plus the posting or proposal ID. An exact
retry returns the recorded result. A changed revision of an already imported
run requires a separately keyed correction. A run with kind `reversal`
takes an additional `reverses` object with the original provider,
organization and run keys. The new journal must exactly mirror the original
and have a posting date on or after it.

Record or categorize the bank withdrawal using the normal ledger workflow so
it debits the payroll liability. The funding command applies a portion of
that posted debit to a posted payroll credit on the same account. A debit
may fund multiple runs up to its amount, and a run may be funded in
installments. Funding allocation links existing entries and leaves their
statement reconciliation state intact. The show command lists allocations
and outstanding balances per liability entry. Payroll calculation, payment
execution and payroll forms remain with the provider.

### Several runs in one file

Replace the top-level `run` object with a `runs` array to review and import many
runs with one digest. Each item is `{"run": {...}}` or `{"gusto": {...}}` in the
single-run format, and all items share `accounts`:

```json
{
  "runs": [
    {"run": {"key": {"provider": "provider-adapter", "organization": "employer-key", "run": "2026-01a"}, "...": "..."}},
    {"run": {"key": {"provider": "provider-adapter", "organization": "employer-key", "run": "2026-01b"}, "...": "..."}}
  ],
  "accounts": [{"component": "gross_wages", "code": "5000"}]
}
```

Preview returns one `digest`, the `run_count`, `totals` per account and side to
compare with the provider's report, and the journal of each run. Import posts or
proposes every run or none, and returns the payroll ID of each. Runs already
imported with the same content are returned with `existing: true`, so a file
can grow through the year. Run keys must be distinct, all runs must use one
currency, and the file limit is 64 KiB.

### Gusto aggregate totals

For simple US wage runs, the same commands accept a local Gusto totals export.
Replace the top-level `run` object with `gusto`, and keep `accounts` alongside
it. The Gusto object takes `processed: true`, `organization`, `run_id`,
`revision`, `period`, `check_date`, `kind` (`regular` or `off_cycle`), and
a `totals` object with these decimal-string fields from the
[Gusto payroll totals](https://docs.gusto.com/embedded-payroll/reference/get-v1-companies-company_id-payrolls-payroll_id):

- `gross_pay`, `net_pay`, `employee_taxes`, and `employer_taxes`.
- `reimbursements`, `benefits`, `employee_benefits_deductions`,
  `other_deductions`, `employee_cash_tips`, `employee_paycheck_tips`,
  `imputed_pay`, `owners_draw`, and `deferred_payroll_taxes`. Each must be zero
  for this adapter. Use the reviewed aggregate format for more complex runs.

Supply aggregate totals only. The adapter does not need employee records or
provider credentials. It recognizes gross wages and employer tax expense
against net pay and combined employee and employer taxes payable.

### Gusto annual summary

An annual summary has no per-run amounts, so the export must say how the totals
divide. Replace `run` with `gusto_summary`:

```json
{
  "gusto_summary": {
    "organization": "employer-key",
    "year": 2025,
    "revision": 1,
    "totals": {
      "gross_pay": "200.00",
      "net_pay": "140.00",
      "employee_taxes": "40.00",
      "employer_taxes": "15.00",
      "employee_benefits_deductions": "20.00"
    },
    "split": {
      "equal": [
        {"run_id": "2025-01a", "period": {"start": "2025-01-01", "end": "2025-01-15"}, "check_date": "2025-01-15"},
        {"run_id": "2025-01b", "period": {"start": "2025-01-16", "end": "2025-01-31"}, "check_date": "2025-01-31"}
      ]
    }
  },
  "accounts": [
    {"component": "gross_wages", "code": "5000"},
    {"component": "employer_taxes", "code": "5200"},
    {"component": "net_pay", "code": "2000"},
    {"component": "tax_withholdings", "code": "2100"},
    {"component": "benefit_withholdings", "code": "2200"}
  ]
}
```

- `split.equal` states that every run was identical. Each total must divide
  exactly by the number of runs. A remainder is refused rather than assigned to
  a run. Journal memos say `1/24 of 2025 annual total`, so these amounts stay
  distinguishable from figures Gusto reported for a run.
- `split.listed` takes the same fields plus `totals` for each run. The listed
  runs must add up to every annual total.

Gross pay must equal net pay, employee taxes and employee benefit deductions
combined, and every check date must fall in `year`. Employee benefit deductions
go to `benefit_withholdings`. Preview and import then work as for a batch. Use
Gusto's own run IDs where you have them: importing the finalized run later under
the same ID is then refused instead of posting its wages twice.

## Invoices and bills

A draft gives an invoice or bill its company-scoped number and stable `doc_`
ID. Its revision changes on amendment. An issued record keeps the original
contact details, due date, terms and exact line amounts. Use the book profile's
base currency. A legacy company with no profile uses its sole journal currency
or USD when empty.

```sh
bk --company acme document draft --terms '{
  "kind":"invoice", "number":"INV-001", "counterparty_id":"PARTY_ID",
  "control_account":"1100",
  "lines":[{"description":"Design work","quantity":"1.5","unit_price_minor":10000,"account":"4000"}]
}'
bk --company acme document issue DOC_ID --date 2026-02-01
bk --company acme document print DOC_ID
bk --company acme document aging --as-of 2026-03-15
bk --company acme document allocate 42 --date 2026-03-15 --allocations   '[{"document_id":"DOC_ID","amount_minor":5000}]'
```

A line uses an exact decimal quantity and integer minor-unit price.
Round half up per line before totaling. An invoice credits revenue and debits
the receivable control. A bill debits expense or asset accounts and credits
the payable control. Supply `due_date` in the terms to override party terms.
Issue creates one journal. Retrying the same document and issue date returns
the issued record without creating another journal.

Allocate a posted payment to one or more documents that share the same
counterparty, account, and currency. A pre-existing conflicting association is
rejected. If the source has no association, the allocation records it using
the selected documents. Any unassigned payment capacity is returned in
`unapplied_minor`. Effectiveness begins on the requested date, which may not
precede the source or issue dates. Use `document allocations` for the historical
record and `document revoke ID --date YYYY-MM-DD` to remove a payment allocation
without editing its journal. Reconciled payments and closed dates are protected.

Credit an open balance with `document credit --credit` and an object containing
`document_id`, a credit `number`, the original one-based `line`, positive
`amount_minor`, and effective `date`. The credit creates a reversing journal
against that line and a linked allocation. To credit a previously paid amount,
first revoke the applicable payment allocation. General journal reversal and
recategorization reject protected open-item postings.

In propose-only mode, issuing, allocating, crediting, and revoking return a
frozen proposal instead of posting. A separate signed reviewer uses
`document approve` or `document reject`. The reviewed issue captures the draft
revision, party details, currency, and due date. A changed draft or party must
be submitted again. Approval retries return the first approval result.

`document aging` reads typed documents and uses their due dates.
`report aging` remains the general-ledger view using posting dates. Choose the
typed report for document due dates. The two views overlap on postings created
by invoices and bills, so their totals should not be combined. Both honour
allocations, so for documents whose payments are allocated they agree on what
each invoice or bill still owes.

To record that a payment paid an invoice or bill, ask which documents it covers
and allocate it with `document allocate` (MCP `document_allocate`): one call
applies one payment to several documents, and account aging applies each
allocation exactly. Journal-only charges that have no document take an
`applies_to` link in the payment's metadata when it is posted, or
`txn link PAYMENT CHARGE --kind payment` afterwards; see
[`bk report aging`](#bk-report-aging).

## Cash basis and cash forecast

An income statement uses journal dates unless you select cash basis:

```sh
bk --company acme --json report income-statement --basis cash \
  --from 2026-02-01 --to 2026-02-28 --compare previous
```

Cash basis recognizes simple classified-cash journals through their original
revenue and expense lines. Repeat `--card-account ACCOUNT` to designate card
liabilities. Direct expenses and allocated bill payments on these accounts
are recognized on the charge date. Paying the card balance is a transfer.
Invoice and bill payments are otherwise recognized on
the effective dates of their explicit allocations. A partial payment is
split over remaining lines in exact minor units. Credits reduce the open
amount eligible for recognition. Reversing an allocation removes the
cash recognition on its effective reversal date. The existing accrual
statement and cash-flow statement keep their behavior.

Unsupported mixed journals or settlements fail the cash-basis report by
default. Use `--allow-incomplete` to inspect a partial result and see
which transaction IDs need review. The initial cash-basis report covers
classified cash, designated card liabilities, and typed document settlements. Use the accrual report
and source schedules for accounting policies outside those inputs.

A forecast projects movement after a selected cash balance date:

```sh
bk --company acme --json report cash-forecast --as-of 2026-02-01 \
  --through 2026-03-31 --cadence monthly
```

The forecast includes future posted movements, unposted schedule
occurrences, and invoice and bill balances still open after applying
allocations posted through the horizon. Transfers between selected cash
accounts net to zero. Overdue items without an expected date remain
visible as unscheduled. Identical amounts on the same date between an
open item and a schedule appear as possible overlaps for review. Confirm a
scheduled payment for a specific invoice or bill using the emitted source IDs:

```sh
bk --company acme --json report cash-forecast --as-of 2026-02-01 \
  --through 2026-03-31 \
  --link-source 'scheduled:sched_…:2026-02-08=open-item:doc_…'
```

A confirmed link counts the occurrence at its scheduled date. Only the excess
open balance remains at the document's due date. An occurrence can cover one
document, and several distinct occurrences can cover one document up to its
outstanding balance. For an already posted payment, use the document allocation
workflow. Forecast links appear in the output and apply only to the requested
projection. Scenario adjustments can then move, resize or omit its cash events.

Add an adjustment for an emitted `source_id` to compare a scenario against
the baseline. Repeat `--adjust` for different sources. Supported forms are
`SOURCE=move:YYYY-MM-DD`, `SOURCE=amount:VALUE` in major currency units,
`SOURCE=unschedule`, and `SOURCE=omit`. Adjustments do not post transactions
or change documents. The report shows the lowest daily closing balance
and the first date cash is projected to fall below zero.

MCP uses the same report request. Set `basis: "cash"` for
`kind: "income-statement"` and pass `card_accounts` as an array when used.
For forecasts, use `kind: "cash-forecast"` with
`as_of`, `through`, and optional `cadence`, `adjust`, and `link_sources` arrays.
Each `link_sources` string uses the same syntax as `--link-source`.

## Project accounting

Projects belong to a company and an active customer. Reports, rates and
budgets use integer minor units. Split amounts are decimal strings in the
posting currency's major units. The project currency must match the posting.
The split amount belongs to one journal entry, so different lines on one
transaction can have different allocations. Any remaining amount stays in the
report's unallocated row.

Select the line with `--transaction-id` or `--reference` plus `--account`. If
the account occurs on more than one line of that transaction, the command fails
with `AMBIGUOUS_ENTRY`. The error's `details.entry_ids` lists the candidates.
Repeat the command with one of them as the positional entry ID. An entry ID on
its own still selects the line. Pass `--project` to attribute the full line
amount, with optional `--billable billable`, or pass `--splits` for exact
shares. A split amount with more decimal places than the currency allows is
rejected rather than rounded. The deprecated `amount_minor` field is still
accepted in place of `amount`.

```bash
bk --company acme project create --terms '{
  "code":"oak","name":"Oak installation","customer":"party_…","currency":"USD"
}'
bk --company acme project split --reference INV-1042 --account 5000 \
  --date 2026-01-14 --project project_… --billable billable
bk --company acme project split 42 --transaction-id 17 --account 5000 \
  --date 2026-01-14 --splits '[
  {"project":"project_…","amount":"42.00","billable":"billable"},
  {"project":"project_…","amount":"8.50"}
]'
bk --company acme project record --work '{
  "project":"project_…","date":"2026-01-14","description":"Installation",
  "minutes":90,"rate_minor":12000
}'
bk --company acme project approve timeentry_… --date 2026-01-15
bk --company acme project unbilled project_… --from 2026-01-01 --through 2026-01-31
bk --company acme project budget --budget '{
  "project":"project_…","month":"2026-01","amount_minor":15000
}'
bk --company acme --json project report --month 2026-01 --currency USD --detail
```

Enter the hourly rate in minor units. Each time line multiplies the rate by
minutes, divides by 60 and rounds half up to one minor unit. Omit the rate to
record internal work. For billing, pass the source
objects returned by `project unbilled` in the `sources` array of the
`project draft-invoice --invoice` JSON object, alongside `project`, `number`,
`receivable_account`, `revenue_account`, `from` and `through`. Add an optional
`tax` object with a VAT code and price mode for all draft lines. Issue the
returned document ID with `bk document issue` on or after the end of that
window. Issue claims the selected sources in the same database transaction as
its journal. Before issue, `project cancel-invoice` leaves those sources
available to other drafts. After issue, a full `document credit` of a line
releases its source on the date of the final credit, including VAT when
applicable. A partial credit leaves that source claimed.

The report recognizes revenue and expenses from posted journal entries, applies
the last distribution effective at month end, and shows approved unbilled
sources separately. A journal reversal carries its latest project split into
the reversing entry, with expense sources blocked while billed. Archiving
retains the project's reports and prior work.
