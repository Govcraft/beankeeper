# Audit integrity

Schema v12 adds storage protections and tamper detection. Opening an older
ledger migrates it automatically in one atomic savepoint. Back up your ledger
before upgrading; older binaries cannot write the new audit format.

SQLite triggers reject deletion or replacement of transactions and entries.
They reject changes to every existing transaction column except `metadata`,
and every existing entry column except `status`. Audit rows cannot be changed,
deleted, replaced, or appended without linking to the preceding row. These
checks also cover SQL `INSERT OR REPLACE` with recursive triggers disabled.
Metadata and clearing changes through the supported APIs remain audited.
The triggers do not authenticate callers or require an audit record for raw SQL
writes to the allowed mutable fields.

All shared `post_transaction` callers, including CLI post, CSV/JSON/OFX imports,
demo data, and reversal posting, store the resolved actor in `posted_by` and
append a `create` record. Explicit `--actor` takes precedence over `BK_ACTOR`,
then `USER`/`USERNAME`, then `cli`. The creation record contains a snapshot of
the immutable transaction fields and entries ordered by entry ID. Posting,
correlation, creation auditing, and any outer reversal or import batch commit
or roll back together. Skipped retries and dry runs add no persisted records.

`bk txn show` displays the poster; JSON show/list output includes `posted_by`.
`bk audit log --action create` shows creation records. JSON audit rows add
`prev_hash` and `row_hash`. Existing filters and descending ID order still apply.

## Hash format

The genesis predecessor is 64 ASCII zeroes. Both hashes are lowercase
hexadecimal SHA-256 digests. For each row in ascending audit ID order:

```text
row_hash = SHA-256(UTF-8(prev_hash) || UTF-8(canonical_row))
```

`canonical_row` is a compact JSON array serialized by `serde_json` in this order:

```text
["beankeeper.audit.v1", id, changed_at, actor, company_slug,
 entity, entity_id, action, before, after]
```

Nulls remain JSON nulls. `before` and `after` are the exact stored strings,
including whitespace, escaped as JSON strings. IDs and timestamps participate
in the digest. The version tag and JSON boundaries distinguish null, empty
strings, separators, and Unicode values without ambiguous concatenation.

The migration preserves all existing audit IDs, timestamps, actors, and snapshot
strings, then backfills the chain before installing triggers. Historical ID gaps
are preserved. Rebuilding the audit table establishes its current maximum ID as
the AUTOINCREMENT baseline. Legacy transactions keep `posted_by = NULL`;
no historical creator or missing creation event is invented. Migration cannot
establish whether data was altered before the upgrade.

## Verification and limits

`bk verify` reads one database snapshot and checks:

- Every audit predecessor and recomputed digest, reporting the first broken row.
- The final audit ID against SQLite's AUTOINCREMENT high-water mark to detect
  removal of the tail, including an emptied chain. Appending through the normal
  path after tail removal is rejected.
- Every transaction has at least two entries, positive amounts, valid directions,
  matching company ownership, a supported currency, and equal debits and credits.
  Totals use 128-bit integers. Currency is stored once on the parent transaction,
  so all its entries share that currency.
- Newly audited postings match their creation snapshots and poster.
- The current policy, period locks, proposal resolutions, spend limits and
  statement batches match their audit records. Transaction relationship links
  resolve to the expected records.
- SQLite foreign keys and database integrity.

`bk verify` prints the evidence in text. `bk --json verify` and the MCP
`verify` tool share the same [structured payload](beankeeper/references/json-api.md#verify).
It includes the schema version, row counts, each check's name and outcome,
and debit and credit totals for every company, grouped by transaction currency.
The audit report contains the head hash, length, and first and last IDs.
The head and IDs are null when the chain is empty.

Verification stops at the first failing check and names the relevant row,
transaction or company when available. Failures use the `DATABASE` error
envelope and CLI exit code 4.

This is local tamper evidence, without a signing key or external checkpoint.
An administrator who can remove triggers can also recompute a replacement chain,
rewrite its high-water mark, or restore a complete older database. Verification
cannot distinguish those histories. For pre-v12 transactions it can check the
accounting invariants, but has no creation snapshot for detecting a balanced
rewrite made after bypassing the triggers. Raw SQL metadata or clearance edits
are allowed by storage protections and cannot be attributed by the chain.

## Schema v13 agent attribution

Schema v13 preserves every existing v1 hash and snapshot, with null
`agent_uri`/`token_jti` and `hash_version = 1`. Rows written by schema v13 through v17 use `hash_version = 2`.
Their canonical tuple is the v1 tuple with tag `beankeeper.audit.v2`, followed
by `agent_uri` and `token_jti` in that order, including JSON nulls for named-only
writes. The predecessor/hash construction stays the same, and v2 rows extend
the v1 tail. Migration checks the old chain and tail atomically and adds no
invented identity or anchor. New transaction identity columns are immutable.

V2 creation snapshots include both identity fields. `verify` compares them to
the transaction and audit row; v1 snapshots keep their original shape. Company
and account creation, attachments and key/token management now append audit
records too. Root private keys, complete tokens and generated agent private keys
are excluded from snapshots. Token revocation/expiry leaves old hashes valid.
The token signature attests claims; Phase 1 has no signatures over ledger writes
or proof of agent private-key possession. See [agent identity](agent-identity.md).

## Posted annotation edits

Schema v15 adds `metadata_set` and `metadata_unset` audit actions. Its atomic
audit-table rebuild verifies the chain before and after migration and preserves
all historical hashes, IDs, timestamps, identity fields, indexes, and protections.
`txn meta set/unset` changes only transaction metadata, with one whole-object
before/after record per changed batch in the same savepoint. No-op requests do
not append history. The four built-in relationship keys (`correlate`, `reverses`,
`reversed_by`, `applies_to`) cannot be edited by these commands. Financial data
and creation snapshots are unchanged; the new rows extend the existing chain.

## Same-book transaction links

Each link records a directed pair of transactions and a typed relationship under
the `transaction_link` audit entity. Its `link_create` receipt commits to the
company, endpoints, and kind. A `link_undo` receipt references that exact
creation and removes the link from active reads. Both records remain available
to verify the history. Same-book links are separate from intercompany
correlations and do not modify posting metadata or entries.

## Scheduled obligations

Schema v16 adds company-scoped schedules and template entries, plus audit entity
`schedule` and actions `schedule_cancel` and `schedule_run`. The migration verifies
the existing hash chain before and after rebuilding its constraints, preserving
historical hashes, IDs, identity fields, indexes, and triggers.

Template creation records the complete validated template. Cancellation and
posting progress record before/after snapshots in the same savepoint as their
changes. The runner obtains SQLite's writer lock before reading progress and
posts each due occurrence through the ordinary transaction creation path. A failed
posting or audit append rolls back the entire run, including progress. Repeating
a successful run creates no new postings or audit rows; previews write neither.
Pending and cancelled templates do not participate in posted ledger balances.


## Schema v18 capability policy

Schema v18 preserves historical v1/v2 audit rows and snapshots verbatim and adds
`policy` events with action `policy_change`. New appends require `hash_version =
3`, with the same ordered tuple as v2 except the domain tag is
`beankeeper.audit.v3`. This writer barrier prevents older binaries from appending
without enforcing capability grants. `verify` supports mixed v1/v2/v3 chains;
v2/v3 creation snapshots retain both identity fields.

The singleton policy defaults off without an invented audit event. Policy
changes and their before/after snapshots are atomic. Storage triggers prohibit
deletion/replacement and require a matching audit record for updates. Policy
reads compare the current state with its latest snapshot and fail closed if it
is missing or inconsistent. `verify` performs that check too.

Back up the full database before upgrading. Migration verifies the old chain
and tail before and after the atomic rebuild, preserves indexes and protections,
and rolls back on failure. After schema v18, older binaries cannot append,
including when enforcement is off. Tokens remain bearer credentials; this does
not add signatures over writes or defend against arbitrary database/key access.


## Schema v20 period cutoffs

Schema v20 preserves all existing v1/v2/v3 hashes and adds company-scoped `period`
audit events (`period_close`, `period_reopen`). New appends require `hash_version
= 4` and the `beankeeper.audit.v4` domain tag, retaining the v3 ordered fields.
The writer barrier prevents v19 and older binaries from posting without checking
cutoffs, even with capability enforcement off.

Close and reopen pair the current cutoff state with before/after snapshots in
one savepoint. Storage triggers require those snapshots for insert/update and
prohibit deletion/replacement. Reads compare persisted state with its latest
audit snapshot; verification also finds histories whose state row was removed.
A database insert trigger additionally rejects transactions in closed dates.
Existing transactions remain intact. Reopen requires a nonempty reason and
records the actor, verified identity if present, timestamp, and previous cutoff.

Migration verifies the historical hash chain and tail before and after rebuilding
the audit table atomically. It restores policy/proposal triggers and rolls back
all schema changes on failure. Back up before upgrading to v20.

## Schema v25 client hints

The CLI and stdio MCP can record a `client_hint` when a write runs with no
verified identity and known runtime markers are present. Detection uses only
environment variable names, including names whose values are empty. The first
matching group wins in this order:

| Runtime | Marker names |
| --- | --- |
| Claude Code | `CLAUDECODE`, `CLAUDE_CODE_ENTRYPOINT` |
| Codex | `CODEX_THREAD_ID`, `CODEX_CI`, `CODEX_SANDBOX` |
| Gemini CLI | `GEMINI_CLI` |
| Cursor Agent | `CURSOR_AGENT` |
| Generic | `AI_AGENT` |

The hint includes the matched names from that group and leaves `actor` and
`posted_by` independent. It carries no identity or authorization. The CLI
and stdio server can print an attribution notice to stderr after a successful
write command. `--quiet` suppresses the notice.

New appends use the `beankeeper.audit.v5` domain tag and add one final field to
the v4 tuple. That field is `null` or the ordered JSON array
`[false, "env", runtime, marker_names]`. This representation fixes the field
order independently of JSON object serialization. Migration checks the chain
before and after the atomic rebuild, retaining v1 through v4 rows and hashes.
`bk verify` checks mixed chains and includes v5 hints in their integrity check.

## Schema v26 receipts and owner undo

Embedded hosts can call `db::audit::receipts::list_receipts` with a company,
an exclusive `AuditCursor`, and a positive `ReceiptPageLimit`. Process receipts
in ascending order with `continue_receipts` on the same ledger. Use the
page's `through()` value as the next starting cursor after consuming the entire
range. Each range captures one committed audit head. Later writes appear
in the next range.

A reversal or approved proposal and its explicitly linked posting creation
appear in a single receipt in that company. The later action anchors the
receipt. An intercompany correlation stays in its own company's audit range.
The receipt exposes a typed target, UTC timestamp, actor label, and verified
agent identity or unverified client hint. Its change enum describes account
creation, deletion and archival, posting creation, reversal and correlation,
and proposal resolution. Other actions retain their target and attribution.
An undecodable snapshot fails the receipt read. The receipt exposes recorded
source references and typed posting and undo links where applicable.

Call `undo_receipt` with a `Granted<OwnerUndo>`, the company, and the
receipt ID. The grant requires a live signed `ledger/admin` credential, even
with enforcement off. A retry returns the original `UndoOutcome` and does not
append another audit event. The error codes are `UNDO_UNSUPPORTED` for a
change with no undo and `UNDO_INELIGIBLE` when current ledger state prevents it.
`UndoIneligibility` distinguishes closed periods, blocked reversals, newer account
creations, and inactive accounts.

Posting undo adds a balanced mirror dated the later of today and the original
posting date, subject to the period lock and existing reversal eligibility.
An account creation undo archives the account. Existing rules and entries
keep their references, and archived accounts remain in historical reports.
Matching for automatic categorization skips rules that target archived accounts.
Only audited reversals can post to those accounts.

Schema v26 initializes existing accounts as active. The nullable `undo_of`
and `related_posting` columns reference audit rows and transactions. A unique
undo link keeps retries idempotent. New v6 audit hashes include both columns
after the client hint. Migration backfills posting links from legacy snapshots
once and records a digest in a v6 audit event when it backfills any links.
Verification checks that digest and the typed relationships without changing
historical IDs, snapshots, hashes or attribution. The `account_archives`
check compares archive state with its audit history. Desktop owns the last-seen
cursor and receipt presentation.

## Schema v27 standing settings and rule amendments

Schema v27 adds append-only company settings revisions and a superseded rule ID.
New writes use the `beankeeper.audit.v7` domain and retain every v6 hash field,
including the client hint, undo link, and related posting link. The before and
after snapshots commit to the changed setting or both versions of an amended
rule, including its lineage. Migration preserves existing audit rows, hashes,
and receipt links. Verification reads each row with its recorded hash version,
so v6 and v7 rows verify in the same chain.

## Schema v28 rule creation undo

An owner can undo the creation of a current categorization rule through
`bk rule undo`, MCP `rule_undo`, or the Rust `undo_rule_creation` API. The
`rule_deactivate` audit event is the rule's inactive state. It links to the
original creation through `undo_of`, and the original rule row stays in the
ledger. Rule listing, matching, amendments, and legacy deletion operate on
current rules. A retained rule still references its original account.

Schema v28 extends the accepted audit actions and keeps the v7 hash payload.
The migration retains existing rows, hashes, and receipt links. Verification
checks that each deactivation references the same company's creation and that
the rule row is still present.

## Ledger restore events

Schema v38 adds `ledger_restored` events. Each event extends the physical audit
chain and records the selected backup's SHA-256 identifier, the audit ID where
the restored bookkeeping history ends, and the ID and SHA-256 of the verified
pre-restore snapshot. An undo records the original restore receipt in `undo_of`
within the event payload and appends another restore event.

Verification always checks the entire physical chain. Checks that reconcile the
audit with current books follow the history selected by the last restore.
Historical audit references to postings remain readable after those postings
leave the live books. New posting references must resolve when appended, and
verification checks references in the current bookkeeping history. Restoring
keeps the live high-water marks for bookkeeping IDs so later writes cannot
reuse IDs already present in history.

## Schema v57 bulk correction receipts

A bulk recategorization records one ordinary `recategorize` receipt per moved
line, so each receipt keeps the hash format, posting link, and verification of
the single form. Each receipt's payload also carries a `batch` object with a
shared key, the line's position, and the batch size. The first receipt also
stores the bulk request, which an exact retry by reference must match.

An undo of any receipt in the batch reverses every line still in effect in
one write. Each line's reversal links back to that line's receipt through
`undo_of`, so a retry returns the recorded outcome. A line already reversed
another way, for example with `txn reverse`, is skipped and listed in
`already_reversed`, so a batch can be partly reversed. An exact retry of the
bulk request reads each member's state and reports `members_in_effect` and
`members_reversed`, and `batch_undone` only once no move is still in effect.
Schema v57 adds no tables. It stops older binaries, which would undo only one
line, from opening a ledger that may hold batch receipts or bulk proposals.

## Schema v58 rule conditions

Schema v58 rebuilds `categorization_rules` with optional `direction`, amount
(`amount_currency` with `amount_eq`, `amount_gt` or `amount_lt`) and
`counterparty_id` conditions, and optional `set_counterparty` and
`set_project` actions. `contains` becomes nullable. Checks require at least
one condition and a currency exactly when an amount bound is present. Existing
rows are copied unchanged, so they stay description-only rules with the same
IDs, priorities and `supersedes` links, and the guards on deactivated rules are
recreated. Rule versions stay append-only: an amendment inserts a new row and
records `rule_supersede`, and rule audit snapshots carry the new fields.

`rule apply` reuses the v57 batch format with the request kind `apply_rules`.
Each moved line gets an ordinary `recategorize` receipt. A rule's counterparty
link and project attribution record their own `counterparty` and `project`
receipts in the same write. Each move's `batch` tag also records the rule
version and the actions it planned and skipped, so an exact retry reports the
same rule effects and receipts. Undoing the batch reverses every moved line and
mirrors their project attributions onto the reversals. Counterparty links have
no undo and stay in place; the undo result lists the links made on moved
lines in `remaining_counterparty_links`. A rule never replaces an existing
link. Lines already on the rule's account get only their missing actions;
those `counterparty` and `project` receipts are not members of the batch, are
not listed by its undo, and leave a batch of actions only without a batch
receipt (`no_batch_receipt`). The batch receipt is the first move's receipt.

A move is dated on the line's date, or on the date of the line's last
recategorize undo when that is later, which the recategorize guard requires.
The move's `recategorize` receipt then records that date in its request. A line
in a closed period is refused before the date is chosen, so a move never
carries a line into another period.

A bulk proposal stores its frozen lines with each line's previewed effect: the
linked counterparty for an association, the current project attribution for an
attribution, and the rule version, destination and actions for `rule apply`.
Approval re-plans each line and applies it only if the effect is unchanged;
otherwise the whole approval fails with `SELECTION_CHANGED`. A stored proposal
without a frozen selection still decodes and is refused on approval.
