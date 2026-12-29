# Changelog

User-visible changes to the Beankeeper CLI (`bk`) are recorded here, grouped by
Added, Changed, and Fixed. CLI versions follow Semantic Versioning. GitHub binary
releases use `beankeeper-cli-vX.Y.Z`; library releases have independent versions.

## [Unreleased]

### Added

- `bk fixed-asset tax-set`, `tax-show`, `tax-worksheet` and `tax-post`, with matching MCP tools, calculate US federal tax depreciation (MACRS) for 2025 and 2026 from the IRS Publication 946 tables. They cover the half-year, mid-quarter and mid-month conventions, section 179, the special depreciation allowance, passenger automobile limits, business and rental use, Form 4562 amounts by line, and Form 4797 gain character on disposals.
- `bk fixed-asset register --tax-basis` keeps an asset on the tax basis: the ledger carries its tax depreciation instead of a book life, and `dispose` posts the final year's amount.
- `bk owner-basis setup`, `year`, `worksheet` and `show`, with MCP tools `owner_basis_setup`, `owner_basis_year`, `owner_basis_worksheet` and `owner_basis_show`, track the tax basis of S corporation shareholders and partners for 2025 and 2026. Shareholders get Form 7203 stock and loan basis, an S corporation gets Schedule M-2 with the dividend part of its distributions, and partners get outside basis with their share of partnership liabilities. Suspended losses carry forward by item. See [owner basis](docs/owner-basis.md).
- `bk report form-1065` and MCP `report` kind `form-1065` prepare a partnership return for 2025 or 2026 from the owner basis setup: Form 1065 page 1, Schedules K, M-1 and M-2, self-employment earnings, and each partner's Schedule K-1 with guaranteed payments, liabilities and tax-basis capital. The setup accepts a Form 1065 `line` per account and each partner's `role`, `opening_capital_minor` and `guaranteed_payments`. See [Form 1065](docs/form-1065.md).
- `bk verify` checks owner basis records against the audit history as `owner_basis`.
- `bk passive-loss setup`, `year`, `worksheet` and `show`, with MCP tools `passive_loss_setup`, `passive_loss_year`, `passive_loss_worksheet` and `passive_loss_show`, limit losses of rentals and other passive activities for 2025 and 2026. The worksheet lists income and costs by Schedule E line, divides shared costs by rented and personal days, and completes Form 8582 with the $25,000 special allowance. It recognizes short stays, use as a home, real estate professionals and full disposals. Unallowed losses carry forward by property. See [passive losses](docs/passive-losses.md).
- `bk verify` checks passive loss records against the audit history as `passive_loss`.
- `bk fixed-asset tax-set` and MCP `fixed_asset_tax_set` accept business use as days, such as `120/134`, so a rental share is not rounded to a percentage.
- `bk contractor-tax profile` and MCP `contractor_tax_profile` record a vendor classification with `missing` or `masked` W-9 status without storing a full taxpayer ID. The worksheet can classify those vendors. It sets `missing_w9` when no W-9 is on file; a `masked` W-9 counts as on file.
- `bk fixed-asset register --opening-date` and MCP `opening_date` register an asset owned before the books start with its original acquisition and in-service dates. The acquisition transaction must carry the opening date, and book charges start after it.
- Contractor-tax reviews accept `service_use: rent` and the worksheet totals Form 1099-MISC Box 1 rent separately from 1099-NEC. Rent paid to a corporation is excluded.
- `bk loan schedule` and `bk loan pay` can follow the lender: `--payment` sets its fixed monthly payment, and `--lender-schedule` reads its printed schedule from CSV and uses every split and due date as is.
- `bk period close --allow-future` and `allow_future` on MCP `period_close` close a period through a date after today. Without it, a later date still returns `FUTURE_PERIOD_CUTOFF`, and the message now names the option.
- `bk payroll preview` and `import`, with MCP `payroll_preview` and `payroll_import`, accept a `runs` array, so many payroll runs share one file, one review digest and one all-or-nothing import. Preview adds totals per account.
- `bk payroll preview` and `import` accept a Gusto annual summary as `gusto_summary`. The export states the split: `equal` is refused unless every total divides exactly by the number of runs, and `listed` runs must add up to the annual totals.
- MCP tools `loan_schedule` and `loan_pay` calculate a loan schedule and record one payment from the loan terms or the lender's schedule as CSV text. With propose-only access, `loan_pay` returns a pending proposal.

### Fixed

- `bk loan pay` with a propose-only agent credential saves a proposal for approval, as `txn post` does. It returned `FORBIDDEN` before.
- `reconcile statement` accepts any closing date, such as a card that closes on the 18th, instead of only a calendar month-end. The statement starts the day after the previous one unless both close at a month-end, and `--period-start` (MCP `period_start`) sets another first day. Overlapping statements are refused.
- `reconcile list` and the summary's `unreconciled_months` follow each account's closing day and no longer ask about accounts that the books show cannot get a statement: the cost and accumulated depreciation accounts of registered fixed assets, inventory accounts, liabilities from payroll imports, and VAT accounts. `reconcile list` names those once in `accounts_without_statements`. Every other account keeps its reminders, as does any account that is classified as cash, has a bank feed, or has cleared or reconciled activity.
- A failed command with `--json` writes its error envelope to stdout as well as stderr, so scripts that read stdout see the error. Stderr is unchanged. `2>&1` still yields one envelope, and `mcp serve` keeps stdout for its protocol.
- When `bk txn import` cannot tell a file's format, the error names `--input-format` instead of `--format`.
- `txn recategorize --to-account` applies the destination account's default tax category when `--tax-category` is omitted, matching `--split`. `report tax-summary` then includes those recategorized amounts.
- `report 1099` counts reportable vendor outflows only: customer receipts and credit-card or processor-settled lines are excluded. A transaction on an account classified as cash counts only when more cash left than arrived, and a linked party whose only role is customer is not used as the vendor. Grouping prefers `vendor_id`, then a linked counterparty, then a whitespace-normalized payee. The default threshold is $600 through 2025 and $2,000 from 2026.
- `report 1099` leaves out the company's own transfers: payments to a card or loan account that receives statements, with the bank withdrawal behind them, and transactions linked as a `transfer`. It also leaves out payments reviewed in `contractor-tax` as outside the 1099 boxes, such as a refundable deposit, or as settled by card or processor. A payment counts when the books do not show that it is not a vendor's.
- `report 1099` names every payment it does not count. JSON adds `left_out`, with the payee, reason, total and transaction IDs, and `recorded_payees` on each vendor. Vendors under the threshold are included. `left_out_totals` gives a count and total for each reason, as do the table and CSV standard error. Over MCP, `left_out` omits rows where no money left an account unless the new `detail` input is true; `left_out_totals` still counts them.
- The contractor-tax worksheet counts payments to a vendor classified as `unknown` toward the reportable totals, because nothing shows that the vendor is exempt. They were left unresolved before. The evidence reason is still `unknown_classification`, and `other` still goes to the preparer.
- Contractor-tax review names the cash-classification step when a direct payment leaves an unclassified bank account.
- Reversing or refunding a reviewed rent payment lowers the contractor-tax worksheet's Form 1099-MISC rent total. A reversal lowered the Form 1099-NEC total before.
- `fixed-asset register` accepts an acquisition whose cost debit was established by `txn recategorize`, following the live correction, and explains genuine rejections.
- `bk loan schedule` never opens, creates, or migrates a ledger, and a closed stdout pipe exits cleanly.

### Changed

- Ledger schema v62 stores fixed asset tax facts and tax depreciation journals. Make and verify a backup before upgrading.
- Ledger schema v63 stores owner basis setups and yearly facts, and v64 stores passive loss setups and yearly facts. Restore a pre-upgrade backup before opening the ledger with an older binary.
- Ledger schema v65 stores statement reconciliations for any date range. Restore a pre-upgrade backup before opening the ledger with an older binary.

## [0.47.1] - 2026-12-28

This release only fixes statement imports. The ledger schema stays at v61, so
no migration runs and 0.47.0 can still open the same ledger.

### Added

- `bk txn import`, `bk setup statement-import` and `bk setup statement-preview` accept `--import-skipped KEY`, and MCP `txn_import`, `ledger_setup_statement_import` and `ledger_setup_statement_preview` accept `import_skipped`, to post a skipped row that is a separate transaction. Each key posts one row, once, however often the import is repeated.

### Fixed

- Imports no longer hide a second purchase that has the same date, description and amount as a row from an earlier file. Without a bank reference it looks like a repeat, so it is still skipped, but every import now lists it under `skipped_rows` with the transaction it matched and the key that imports it. Overlapping files stay safe: nothing more is posted unless you confirm it. To find purchases that earlier versions skipped, preview one fresh export of the whole period: see [Skipped rows](docs/beankeeper/references/commands.md#skipped-rows).
- CSV and OFX imports list a row whose bank reference already belongs to a transaction with other details, instead of only counting it as skipped.
- A categorization rule added or changed since the last statement no longer makes `bk setup statement-import`, `ledger_setup_statement_import` and the setup statement preview refuse an overlapping file. A bank reference that returns with another date, amount, direction or description is still refused.

## [0.47.0] - 2026-12-26

This release advances the ledger schema to v61. CSV statement import accepts
`$0.00` cash rows, investment trades can settle against cash already imported
from a brokerage statement, `txn reverse` restores investment lots, and the
contractor-tax worksheet supports tax year 2026. Make and verify a backup before
upgrading. Restore a pre-upgrade backup before opening the ledger with an older
binary.

### Added

- CSV statement import accepts `$0.00` cash rows, records their references for replay, and continues with the rest of the file. Zero-cash rows such as RSU deposits, staking rewards, and wallet transfers no longer abort the import.
- Investment buys and sells accept `--settlement imported --from-transaction ID` so a trade can settle against cash already imported from a brokerage statement. `--settlement noncash --offset ACCOUNT` records RSU vests and staking rewards without moving cash.
- `txn reverse` and MCP `txn_reverse` reverse investment trades when the trade is the latest lot event for that security and account, restoring sold lots or exhausting an unsold purchase.
- Contractor-tax worksheet, preview, and export support tax year 2026 with the IRS `$2,000` Form 1099-NEC threshold.

### Fixed

- CSV and OFX statement imports store the statement description as `payee` metadata, matching bank-feed posting, so `report 1099` is no longer empty after a statement import.

### Changed

- Ledger schema v61 stores zero-cash statement references, lot restorations, and investment trade reversals.

## [0.46.0] - 2026-12-04

This release advances the ledger schema to v60. Period closes save a balance
certificate that `bk verify` checks, a posting retry that reuses a reference
with a different journal returns `REFERENCE_CONFLICT`, and agents can look up
transactions by reference, post intercompany pairs in one call, chart one
expense account and scope categorization rules to a source account. Schema v59
adds the close certificates; closes made before it still verify and are
reported as closed before certificates existed. Schema v60 stores the new rule
conditions and preserves existing rule history. Make and verify a backup before
upgrading. Restore a pre-upgrade backup before opening the ledger with an older
binary.

### Added

- Each period close (`bk period close`, MCP `period_close`, and the close made when a statement reconciliation completes) saves a certificate in its audit record: the cutoff, every account's balance per currency from postings dated on or before the cutoff, per-currency trial totals and the audit head. While the period is closed, `bk verify` recomputes the certificate and reports any difference as ledger corruption, naming the account, currency and both figures. Closes made before schema v59 still pass and are listed in `uncertified_period_closes`. ([#406](https://github.com/Govcraft/beankeeper/issues/406))
- Closing again after a reopen keeps the earlier certificate and returns `close_diff`, with a plain-language summary and, for each changed account and currency, the before, after and change figures and a link to the matching Desktop register. Table output prints the summary, and CSV output adds a `close_diff` column when there is one. ([#406](https://github.com/Govcraft/beankeeper/issues/406))
- Look up a transaction by exact company-scoped reference in `txn show` and MCP `txn_show`. The MCP tool accepts either `id` or `reference`. ([#415](https://github.com/Govcraft/beankeeper/pull/415))
- Post reciprocal intercompany journals with one atomic CLI or MCP call. Exact retries return the existing pair. ([#415](https://github.com/Govcraft/beankeeper/pull/415))
- Chart spending and refunds for one expense account with `report trend --account` or MCP `report`. ([#415](https://github.com/Govcraft/beankeeper/pull/415))
- Scope categorization rules by source bank or card account and description regex, with the existing exact and ranged amount conditions. Explicit leading account tags route statement rows to validated accounts. Invalid tags identify the row and stop the import. ([#415](https://github.com/Govcraft/beankeeper/pull/415))
- Recategorize the live destination of an earlier correction and keep both audit receipts. Undo the latest move first. ([#415](https://github.com/Govcraft/beankeeper/pull/415))
- `docs/mcp/tools.v1.json` pins every MCP tool name, input schema and named error code. A test fails on drift until the snapshot is regenerated on purpose. ([#409](https://github.com/Govcraft/beankeeper/issues/409))
- A replayable seeded test runs generated sequences of bookkeeping operations and checks ledger integrity after each one. This is test-only; no tool or ledger behavior changes. ([#408](https://github.com/Govcraft/beankeeper/issues/408))

### Changed

- Period close refuses a cutoff after today, in local time, with the named error `FUTURE_PERIOD_CUTOFF`. ([#406](https://github.com/Govcraft/beankeeper/issues/406))
- Entry-filtered transaction lists identify the posting lines that match all filters. Reference, description and metadata searches follow recategorizations through multiple steps. ([#415](https://github.com/Govcraft/beankeeper/pull/415))
- Financial summaries identify unresolved suspense and uncategorized entries as of the report date, with entry IDs, directions, amounts and references. ([#415](https://github.com/Govcraft/beankeeper/pull/415))
- Ledger schema v60 stores the new rule conditions and preserves existing rule history. ([#415](https://github.com/Govcraft/beankeeper/pull/415))
- The MCP contract snapshot adds the named error codes `FUTURE_PERIOD_CUTOFF` and `REFERENCE_CONFLICT`, the paired-posting tool, and the new rule, trend and transaction lookup inputs. These additions leave existing tool names and inputs as they were.

### Fixed

- With `on_conflict=skip`, `bk txn post`, MCP `txn_post` and JSON journal import return the existing transaction only when the date, currency, description and posting lines match. A changed journal returns `REFERENCE_CONFLICT` before any posting or proposal is written, and an import names the conflicting row and rolls back the batch. Previously a changed retry reported "skipped" and kept the original posting. ([#407](https://github.com/Govcraft/beankeeper/issues/407))

## [0.45.1] - 2026-11-30

This patch changes only what the MCP server publishes about its tools. The
ledger schema stays at v58 and no tool, input or ledger behavior changed.

### Added

- `beankeeper_cli::mcp::drop_uncallable_mentions` lets a host that lists fewer ledger tools than it received drop the description sentences that name the tools it left out, as the CLI already does for its own lists.

### Changed

- The MCP descriptions of `contractor_tax_preview`, `contractor_tax_worksheet`, `inform_preference_show`, `project_create`, `tax_report`, `tax_list`, `audit_receipts`, `financial_summary` and `bank_feed_post` now say what each returns, its defaults and refusals, and which neighboring tool to use instead. `contractor_tax_preview` explains which older 1099 annotations it lists, and `audit_receipts` no longer mentions a ledger input it does not have. No tool, input or ledger behavior changed.

## [0.45.0] - 2026-11-30

This release changes only what the MCP server publishes about its tools, so
agents can fill every call from the published schemas. The ledger schema stays
at v58 and no tool, input or ledger behavior changed.

### Changed

- Every MCP tool input now carries a description in its published schema: what the value is and its format, which tool returns an ID, revision, token or digest, and the default. Tool descriptions say when to use a tool instead of its neighbors, what a change fixes or locks, and how it is corrected. The top-level `kind` and `target` selectors of `report` and `txn_clear` are described too. A connection whose grant lists fewer tools drops each routing sentence that names a tool it does not list, and wrapped doc comment lines publish as one line. No tool, input or ledger behavior changed. ([#400](https://github.com/Govcraft/beankeeper/issues/400))

## [0.44.0] - 2026-11-28

This release advances the ledger schema to v58. It adds bulk corrections,
richer categorization rules that can be applied to posted lines, split
recategorization, and aging that follows the invoice each payment covers. Make
and verify a backup before upgrading. Restore a pre-upgrade backup before
opening the ledger with an older binary.

### Added

- Account aging reports how much was matched by document allocation, by link and oldest-first, in `matching` (JSON: `scope`, `allocated`, `linked`, `fifo`), a `Matching:` line with a note when any amount was matched FIFO (table), and lists the settlements applied to each open charge (`applied[]` with `by` `allocation`, `link` or `fifo`, and a table and CSV column with `--detail`). Each distinct settlement counts once, also across accounts, and under `--filter-metadata` (`scope: "shown_items"`) every level counts only the amounts applied to the items it shows. ([#386](https://github.com/Govcraft/beankeeper/issues/386))
- Aging, settlement reconciliation and summary attention honour `txn link PAYMENT CHARGE --kind payment` as a link from the payment to the charge, with the same checks as `applies_to`. A payment link applies only to the targets it validly resolves to; when one applies, a metadata link naming other transactions is reported as `disagrees_with_payment_link` (or `invalid`), and when none applies, each is reported with its own reason and the metadata link applies. A payment link from a charge to a settlement is reported as `reversed_direction` with the fix. Unmatched entries add `source` and `fallback` (what the settlement was applied by instead). ([#386](https://github.com/Govcraft/beankeeper/issues/386))
- Account aging and the summary's aged items honour document allocations: each active allocation applies exactly its amount to the allocated invoice or bill before any link or FIFO matching, so `report aging --account <control>` and `document aging` agree on what each allocated document still owes. A refund recorded through payment collection is the exception: account aging shows it as its own open charge dated on the refund. Under `--group-by-metadata` an allocation between an untagged document and a tagged payment is reported as `other_counterparty`; use `--group-by-counterparty`. An allocation not in force at the as-of date is reported in `unmatched_links` with `source: "allocation"`, an `allocation` object and reason `allocated_after_as_of` or `allocation_reversed`; `--method fifo` ignores allocations. ([#388](https://github.com/Govcraft/beankeeper/issues/388))
- `txn link` and MCP `txn_link` refuse a `payment` link recorded the wrong way round (charge to payment on a shared receivable or payable account) with a validation error that names the order to use, and record a link whose direction cannot be told, or differs between two shared accounts, with a `warnings` entry. ([#386](https://github.com/Govcraft/beankeeper/issues/386))
- Link a payment to a transaction ID unambiguously with `"applies_to":"txn:122"`. Posting, proposal and import results report in `settlement_link` what an `applies_to` value resolves to now, with warnings, and never reject the write. A dry-run import names a target in the same batch by its row and reference, a credential that may post but not read transactions sees only how each target resolved, and table output writes the notes to stderr. ([#387](https://github.com/Govcraft/beankeeper/issues/387))
- Let a local agent preview or import a statement by naming a file saved in the `imports` folder beside the ledger, instead of pasting its contents. Links, paths and remote connections are refused with a typed `STATEMENT_FILE` error, previews report `row_count`, and `bk setup statement-import` accepts a file path. The `file` input is offered only on a local connection (`bk mcp` over stdio or a private loopback `bk mcp serve`); remote servers and embedding hosts keep inline `content` only. ([#379](https://github.com/Govcraft/beankeeper/issues/379))
- Split one posted line across several accounts in a single recategorization with `txn_recategorize` `split` lines or repeated `bk txn recategorize --split ACCOUNT:AMOUNT[:MEMO]` with `--tax ACCOUNT=CATEGORY`, posting one journal with one receipt that undoes as a unit. A line kept on the source account keeps the source line's tax category. ([#383](https://github.com/Govcraft/beankeeper/issues/383))
- Attribute a posted line to projects by transaction ID or reference plus account, with decimal major-unit amounts or one project for the full line. Set `project` on `txn_import` journal entries to record splits in the same batch. `txn post` and `txn import` results now list entry IDs. A skipped import replay records no split and reports the existing transaction, its entries and whether each requested project is already on the line. An ambiguous account returns `AMBIGUOUS_ENTRY` with the candidate entry IDs, and `amount_minor` remains accepted. ([#380](https://github.com/Govcraft/beankeeper/issues/380))
- Correct many transactions in one audited call with `bk txn bulk recategorize|associate|attribute` and the matching MCP tools. Lines are selected with the `txn list` filters, which must include a narrowing filter, and are limited to 500 per batch. A dry run reports the matched count, debit, credit and net totals per currency, the listed lines it leaves out in `excluded`, and a `selection_token`; passing the token back applies exactly those lines or returns `SELECTION_CHANGED` without writing. Recategorizations post under one receipt that a single undo reverses, skipping moves already reversed another way, and an exact retry by `posting_reference` reports the recorded batch in every mode. Bulk association skips transactions linked to another counterparty unless `replace_existing` is set and counts each outcome. Proposal-only access queues one proposal that freezes the matched lines, and the proposer cannot approve it. ([#377](https://github.com/Govcraft/beankeeper/issues/377))
- Match categorization rules on direction (inflow or outflow), amount (exact, greater than, less than) and counterparty, alone or with a description substring. A rule fires when all of its conditions hold. A counterparty name matches an unlinked description when every word of the name appears as a whole word of the description, together and in order, compared without case or accents, and the name has at least one word of three or more letters or digits; `rule create` and `rule amend` return a `warnings` entry for a name that can match only through a link. An amount condition never matches a line in another currency. Creating or amending a rule with `set_counterparty` or `set_project` needs the access that linking and attributing need directly. ([#378](https://github.com/Govcraft/beankeeper/issues/378))
- Let a categorization rule also link a counterparty and attribute the line to a project. CSV, OFX, bank-feed and `ledger_setup_statement_import` imports run the actions of the rule that categorizes a line and report `rule`, `set_counterparty`, `set_project`, `counterparty_receipt_id`, `project_receipt_id` and `skipped_actions`; table output prints them and any `inactive_rules` notice. An action is skipped and reported, and never fails the import, when the project uses another currency, the credential cannot link counterparties or attribute projects, the transaction is linked or the line attributed elsewhere, the posting is only proposed, or the row belongs to a reviewed setup statement batch (`statement_batch`), whose preview and commit post exactly the previewed journals. Bank-feed review names the suggesting rule in `suggested_rule`. ([#378](https://github.com/Govcraft/beankeeper/issues/378))
- Apply one rule, or every active rule, to lines already posted on a category or suspense account with `bk rule apply` and the MCP `rule_apply` tool. A line is an inflow or outflow only when it is on the opposite side of its transaction's single bank-side line. Rules are not applied to asset or liability accounts, which return `RULE_STATEMENT_ACCOUNT`; `txn bulk recategorize` moves lines sitting on one. A dry run shows what each line would be moved to, linked to and attributed to, and its `selection_token` covers each line's rule version, destination and actions. Lines a guard refuses, such as reconciled or closed-period lines, are left out and listed in `blocked`; lines already on the rule's account get only their missing actions (`actions_only`). Moves post under the first move's receipt, which a single undo reverses; a batch that only adds actions has no batch receipt and reports `no_batch_receipt`. Undo keeps counterparty links and lists those made on moved lines in `remaining_counterparty_links`. Applying again after an undo dates each move on that undo's day when it is later than the line's date and reports it as `move_date`. A rule with actions is refused for a credential that cannot link counterparties or attribute projects, and proposal-only access freezes the planned moves for an independent approver. ([#378](https://github.com/Govcraft/beankeeper/issues/378))
- Report the rule that categorized each line in CSV and OFX import results. ([#378](https://github.com/Govcraft/beankeeper/issues/378))
- Report rules that cannot fire because their account, counterparty or project is archived. `rule list` marks them in `inactive`, and imports, bank-feed review and `rule apply` return an `inactive_rules` notice when such a rule would have matched a line. ([#378](https://github.com/Govcraft/beankeeper/issues/378))
- Replace attributions to other projects with `bk txn bulk attribute --replace-existing` and MCP `replace_existing`. Results count `newly_attributed`, `already_attributed`, `replaced` and `skipped_attributed_elsewhere`. ([#377](https://github.com/Govcraft/beankeeper/issues/377))

### Changed

- Advance the ledger schema from v55 to v58 for split recategorization receipts, bulk batch receipts and proposals, and rule conditions and actions. Existing rules keep matching exactly as before. Earlier releases refuse a migrated book instead of misreading it, so back up before upgrading. ([#383](https://github.com/Govcraft/beankeeper/issues/383), [#377](https://github.com/Govcraft/beankeeper/issues/377), [#378](https://github.com/Govcraft/beankeeper/issues/378))
- Bulk selection tokens and frozen proposals cover each line's current counterparty link or project attribution, so a change since the dry run returns `SELECTION_CHANGED`, and proposal summaries state the link and attribution counts. A proposal frozen before this change must be proposed again. ([#377](https://github.com/Govcraft/beankeeper/issues/377))
- A bulk correction refused by single-line guards lists every blocking line with its transaction, entry, date and reason in `details.blocked_lines`, with `blocked_count` and `blocked_truncated`, under the first line's error code. ([#377](https://github.com/Govcraft/beankeeper/issues/377))
- Show recategorized lines under their current account. `txn list` and `txn_list` calls with an entry filter (`account`, `tax_category`, `direction`, or an amount bound) hide a moved line and its offsetting correction line unless `include_recategorized` is set; with a date window the pair is hidden only when both transactions fall inside it, and a correction also matches description, reference and metadata filters through the transaction it corrects and names it in `recategorizes`. For example, `txn list --direction credit` now lists the correction instead of a moved sale. `txn show` marks moved lines with their destination and correcting transaction, and `report balance` and `report ledger` add activity totals net of corrections. ([#381](https://github.com/Govcraft/beankeeper/issues/381))
- Date demo books over the current month and the two months before it, and record their sales and purchases as typed invoices and bills for fictional customers and vendors with payments applied by allocation. Typed invoices and bills post without a tax category, so the tax examples (a `sched-c:1` retainer, `income`, `supplies` and `cogs`) are journals in the current month and year-to-date tax reports show them on any day, including 1 January. The walkthrough budget moves from rent to office supplies so this month's actuals are visible, and tailored books record their purpose and functional currency so multi-currency books can issue new invoices. `bk init --demo --as-of YYYY-MM-DD` and the optional `as_of` argument of `demo_ledger_create` end the books on a chosen date. Embedded hosts pass a `DemoAnchor` to `create_demo_ledger` and `create_demo_ledger_from_profile`; `demo_ledger_create` returns the date as `as_of`. ([#385](https://github.com/Govcraft/beankeeper/issues/385))
- `report aging` honours document allocations and payment links by default (`--method specific`); use `--method fifo` to apply every settlement to the oldest charges. Books without allocations or links age exactly as before. CSV adds `allocated_settlements, allocated_amount, linked_settlements, linked_amount, fifo_settlements, fifo_amount` after `net` on every row, and an `applied` column with `--detail`. ([#386](https://github.com/Govcraft/beankeeper/issues/386))
- A payment link counts in aging and summary attention from the date its audit receipt was recorded, so a report for an earlier as-of date is unchanged by a later link and reports it as `link_after_as_of`. An undone link counts at no date. Settlement reconciliation still counts every active link. ([#386](https://github.com/Govcraft/beankeeper/issues/386))
- Aging and settlement reconciliation name the transaction each link resolved to and how (`reference`, `explicit_id` or `integer_fallback`). A digits-only link now matches a reference anywhere in the company before falling back to a transaction ID. ([#387](https://github.com/Govcraft/beankeeper/issues/387))
- Reserve the `txn:` reference prefix. Posting, proposing, JSON and CSV imports, statement imports and their MCP tools reject a new transaction reference that starts with `txn:` in any case, so a `txn:<id>` link cannot collide with a reference created from this release on. Existing references are unchanged, and a stored reference that equals a link string exactly still wins over the transaction ID. ([#387](https://github.com/Govcraft/beankeeper/issues/387))
- MCP tool descriptions, the `report` aging and reconciliation schemas and the server instructions explain aging `method` and `link_key` and say which tool records an invoice payment: `document_allocate` for typed invoices and bills (account aging and document aging both honour it), and for journal-only charges an `applies_to` link when the payment is posted or `txn_link` kind payment afterwards, with `source_id` the payment and `target_id` the charge. The `txn post` `--reference` help and the posting and import tool descriptions name the reserved `txn:` prefix. ([#388](https://github.com/Govcraft/beankeeper/issues/388))

### Fixed

- Match `%`, `_` and `\` literally in `txn list` and `txn_list` `description` and `metadata` filters instead of treating them as wildcards. ([#377](https://github.com/Govcraft/beankeeper/issues/377))
- A retry of a bulk batch that was partly reversed reports `members_in_effect` and `members_reversed` and says how many moves are still in effect, and sets `batch_undone` only when none are. ([#377](https://github.com/Govcraft/beankeeper/issues/377))
- Publish the MCP `report` `kind` and `txn_clear` `target` fields as required top-level properties so clients that ignore `oneOf` can choose a variant. (#382)
- Stop marking the optional MCP `txn_list` `direction` filter as required. (#382)
- Describe the MCP `txn_list` `limit` bounds and default instead of storage-engine behavior. (#382)
- Aging, settlement reconciliation and summary attention no longer read a `#`-prefixed link such as `"#122"` as a transaction ID; it is only a reference. ([#387](https://github.com/Govcraft/beankeeper/issues/387))
- A zero-padded link such as `"0122"` is only a reference and never falls back to a transaction ID. ([#387](https://github.com/Govcraft/beankeeper/issues/387))
- Account aging and the summary's aged items cancel a transaction reversed with `txn reverse` against its reversal when both are dated on or before the as-of date. Reversing a recent invoice no longer marks an older one paid, reversing a payment reopens what it paid at the original age, and a link to a reversed charge is reported as `charge_reversed`. ([#386](https://github.com/Govcraft/beankeeper/issues/386))

### Known limitations

- `txn bulk associate` and `txn bulk attribute` have no single-step undo. Confirm the dry run before applying; change a link with `counterparty associate` and an attribution with `project split`.
- Undoing a `rule apply` batch reverses its moves, which nets out their project attributions in the month the reversals are dated, and keeps the counterparty links its rules made, listed in `remaining_counterparty_links`. Links and attributions on lines given actions only are not part of the batch.
- The reviewed setup statement path (`ledger_setup_statement_preview` and `ledger_setup_statement_commit`) runs no rule actions and reports them skipped with reason `statement_batch`. Run `rule apply` after the commit.
- In account aging, the part of a payment beyond what its allocations and links cover is matched oldest-first, and a refund recorded through payment collection appears as its own open charge. Settlement reconciliation does not read document allocations.
- `applies_to` can be set only when a payment is posted. Link a payment already posted with `txn link PAYMENT CHARGE --kind payment`.
- A file whose transaction references start with `txn:` is rejected on import, because that prefix is now reserved.

## [0.43.0] - 2026-11-28

This release advances the ledger schema to v55. It adds reviewed statements,
agent-reported Stripe evidence, and new proposal types for maintaining
accounting records. Make and verify a backup before upgrading. Restore a
pre-upgrade backup before opening the ledger with an older binary.

### Added

- Give managed agents access to clearing entries and completing monthly statements. Approval mode freezes exact entries and balances for independent review. ([#367](https://github.com/Govcraft/beankeeper/issues/367))
- Discover and refresh owner-authorized bank feeds through normal agent access and stage provider revisions for review.
- Let agents update and archive counterparties, archive projects, set project budgets, and classify accounts for cash reports. Proposal-only access queues reviewed changes.
- Reconcile payments, refunds, payouts, and disputes from facts read through Stripe MCP. Preserve evidence provenance and bank confirmation, with independent approval when configured. (#369)

## [0.42.0] - 2026-11-28

This release advances the ledger schema from v51 to v52 for bookkeeping
proposals. Make and verify a backup with your current binary before
upgrading. Older binaries refuse to open an upgraded ledger. To use an older
binary again, restore a pre-upgrade backup. See the [backup and restore guide](README.md#backup-and-restore).

### Fixed

- Let agents create and link customers, vendors, and projects using their usual posting access. In proposal-only mode, route those changes for approval before applying them.
- Include the intercompany link check in read-only MCP connections.

## [0.41.0] - 2026-11-27

This release advances the ledger schema from v39 to v51. Make and verify a
backup with your current binary before upgrading. Older binaries refuse to
write to an upgraded ledger. Restore a pre-upgrade backup if you need to use
the older binary on that data. See the [backup and restore guide](README.md#backup-and-restore).

### Added

- Run a cross-company income statement or balance sheet for selected books in one ledger and currency. The CLI and MCP return company detail, combined totals before eliminations, and intercompany link evidence. ([#362](https://github.com/Govcraft/beankeeper/issues/362))
- Import historical balanced JSON journal batches through MCP with the same atomic posting, dry-run, and duplicate handling as the CLI journal import. ([#364](https://github.com/Govcraft/beankeeper/issues/364))
- Manage company-scoped customers and vendors with stable identifiers, payment terms, and audited links to postings. (#332)
- Draft, issue and print invoices and bills. Allocate payments and credits, review proposed changes, and age outstanding amounts by due date. (#333)
- Connect and sync read-only Plaid bank and card feeds. Review staged revisions, link existing journals, and post or propose reviewed items through CLI or MCP. (#334, #357)
- Run cash-basis income statements for supported cash, card and document settlements, with transaction-level explanations of gaps. (#335)
- Configure effective-dated UK VAT codes for GBP invoices and bills, preserve the rate on issue and credit, and reconcile the VAT register. (#336)
- Collect invoices with Stripe Checkout. Reconcile verified receipts, grouped payouts, fees and refunds. Review disputes and resolve receipts held by a closed accounting period. (#337)
- Approve, dispatch and reconcile reviewed vendor disbursements, including returns and recovery after a timeout. The release archive includes the Wise bridge for supported zero-fee domestic USD ACH transfers. (#338)
- Track fixed assets, straight-line book depreciation and disposals. (#339)
- Track project costs, time, budgets, profitability and unbilled work, and prepare invoices from approved sources. (#340)
- Stage receipts and host-supplied OCR findings, review expense claims and reconcile reimbursements. (#341)
- Track perpetual FIFO inventory, including receipts, shipments, counts, returns, valuation and links to invoices or bills. (#342)
- Preview and import reviewed aggregate payroll journals, then match actual withdrawals against payroll liabilities through CLI or MCP. (#343, #357)
- Forecast cash from posted movements, open items and schedules. Link a scheduled payment to a specific document and compare alternative scenarios. (#344)
- Prepare the 2025 US Form 1099-NEC worksheet, with redacted review and signed access to encrypted W-9 details and preparer exports. (#345)
- Discover typed MCP operation and tool pairs before setup, filtered by verified effective grants. (#329)

### Fixed

- Serialize the first SQLCipher initialization so concurrent encrypted ledger opens complete reliably. (#330)

## [0.40.0] - 2026-11-27

Released as [beankeeper-cli-v0.40.0](https://github.com/Govcraft/beankeeper/releases/tag/beankeeper-cli-v0.40.0).
This release includes the changes previously tracked under 0.28.0 through
0.39.0, none of which shipped separately, plus later work collected under
Unreleased. It advances the ledger schema from v20 (in 0.27.0) to v39; each
migration makes older binaries refuse to append to an upgraded ledger. Back
up the full database before upgrading.

### Added

- Library hosts can list the MCP ledger tools for an access level with `LedgerAccess::tools()` without opening a ledger, so desktop clients see the same tools before and after setup. (#323)

- CLI and MCP chart series expose typed semantic roles for assets, liabilities, net worth, and other report quantities without changing exact amounts. (#319)

- Classify cash and cash-equivalent assets through CLI/MCP with audited undo so summary and cash-flow include wallets independently of account names. ([#317](https://github.com/Govcraft/beankeeper/issues/317))

- Embedded hosts can authorize writes per ledger across CLI and MCP, with structured denials that identify the ledger and explain why it is read-only. ([#313](https://github.com/Govcraft/beankeeper/issues/313))

- Embedded MCP hosts can read typed CLI ledger bindings and resume SSE streams when serving a single preopened ledger. ([#310](https://github.com/Govcraft/beankeeper/issues/310))

- Restore and undo bookkeeping snapshots through `bk` and MCP while preserving live identity, revocations, enforcement, and audit history. `bk restore` updates an existing ledger in place. Use `bk recover` to restore a full snapshot to a new file. ([#306](https://github.com/Govcraft/beankeeper/issues/306))

- Embedded Rust hosts can require a verified pre-migration snapshot before upgrading a ledger, and `bk backup` preserves the source schema version. ([#305](https://github.com/Govcraft/beankeeper/issues/305))

- Embedded Rust hosts can convert `&CliError` to `EnvelopeError` and preserve the CLI and MCP error code, message, and structured details. ([#303](https://github.com/Govcraft/beankeeper/issues/303))

- Track native foreign-currency balances and post auditable, undoable revaluations through the CLI and MCP. ([#292](https://github.com/Govcraft/beankeeper/issues/292))

- Post, import, and report in active ISO 4217 currencies with defined decimal minor units through the CLI and MCP. ([#296](https://github.com/Govcraft/beankeeper/issues/296))

- Link related transactions in the same book with a typed relationship through the CLI or MCP and undo it with one audit receipt. ([#291](https://github.com/Govcraft/beankeeper/issues/291))

- Reconcile monthly account statements through CLI and MCP, undo with an audit receipt, and see outstanding months in financial summaries. ([#290](https://github.com/Govcraft/beankeeper/issues/290))

- Move a posted line between accounts through the CLI or MCP and undo the move with one audit receipt. ([#289](https://github.com/Govcraft/beankeeper/issues/289))

- Generate verified synthetic demo books tailored to a typed profile from the CLI or an authenticated MCP host. ([#293](https://github.com/Govcraft/beankeeper/issues/293))

- Settle unique pending card holds during bank imports and flag stale authorizations in financial summaries through the CLI and MCP. ([#281](https://github.com/Govcraft/beankeeper/issues/281))

- Record and settle pending card holds through CLI or MCP, see posted and available balances, and undo settlements in one audited step. ([#280](https://github.com/Govcraft/beankeeper/issues/280))

- Rename account labels from the CLI or MCP with one-step owner undo and sign-off for propose-only bookkeepers. ([#283](https://github.com/Govcraft/beankeeper/issues/283))

- Bookkeepers can set up books and accounts, post opening balances, and import statements on their normal CLI or MCP connection with one-step owner undo. ([#273](https://github.com/Govcraft/beankeeper/issues/273))

- Embedded Rust hosts can read the linked build's expected ledger schema
  version without opening a database.
  ([#250](https://github.com/Govcraft/beankeeper/issues/250))

- Embedded hosts can stage a private replacement credential, then register it
  and revoke the exact prior token in one owner-attributed transaction. Token
  status by ID lets a host recover after interruption.
  ([#256](https://github.com/Govcraft/beankeeper/issues/256))

- Create, list, supersede, remove, and preview company categorization rules from
  either CLI or MCP. Amendments preserve both rule versions in the audit trail.

- Save and amend standing sales-tax, processor-fee, and inform preferences from
  either interface. Schema v27 adds audit hash version 7 and preserves earlier
  hashes. ([#253](https://github.com/Govcraft/beankeeper/issues/253))

- Embedded hosts can page through company audit receipts and undo a posting or
  account creation with a verified owner grant. Posting undo appends a linked
  reversal. Account undo archives the account and retains its history. Schema
  v26 stores receipt links as foreign keys, preserves prior audit hashes, and
  migrates accounts as active. Receipt summaries and undo errors are typed.
  ([#249](https://github.com/Govcraft/beankeeper/issues/249))

- Embedded MCP hosts can register separate books that accept the startup
  ledger's verified bearer and keep its signed grants, posting mode, and audit
  identity. Hosts can detach named ledgers after active requests drain. Named
  results identify their ledger in MCP metadata and CLI JSON.
  ([#252](https://github.com/Govcraft/beankeeper/issues/252))

- Embedded hosts can attest a local owner and read a typed financial summary
  on enforced books. The read provides attributed access data to the host's
  audit sink and works with a read-only ledger snapshot.
  ([#260](https://github.com/Govcraft/beankeeper/issues/260))

- Embedded hosts can read the financial summary's inclusive current and
  comparison date windows and plain-language highlights directly from the typed
  response. ([#257](https://github.com/Govcraft/beankeeper/issues/257))

- Record an unverified runtime hint on CLI and stdio MCP audit rows when known
  environment markers are present and the caller has no verified token.
  Schema v25 adds hash version 5 and preserves earlier hashes.
  ([#242](https://github.com/Govcraft/beankeeper/issues/242))

- Authenticated MCP clients can select a registered ledger for each request on
  an existing HTTP session. Beankeeper verifies the bearer and applies its
  signed write mode against that ledger. Hosts can register opened ledgers
  while clients are connected, and local CLI commands use the same target names.
  ([#246](https://github.com/Govcraft/beankeeper/issues/246))

- Signed per-agent write modes let the bookkeeper preset post directly by
  default. Issue a grant with `--write-mode propose-only` to make `bk txn post`
  and MCP `txn_post` reserve pending proposals. The owner can undo a direct
  post with an immediate audited reversal in either interface.
  ([#244](https://github.com/Govcraft/beankeeper/issues/244))

- MCP `company_create` uses the same audited insert as CLI and setup book
  creation. All creation commands and tools trim company names and require
  a nonblank name. An MCP `company_delete` call confirms and audits deletion
  of an eligible company. Companies with retained data keep their history.
  ([#234](https://github.com/Govcraft/beankeeper/issues/234))

- Trusted hosts can initialize a separate, optionally encrypted demo ledger
  through `create_demo_ledger`. The initializer refuses preexisting files.
  ([#234](https://github.com/Govcraft/beankeeper/issues/234))

- Read-only `bk summary` and `financial_summary` MCP snapshots with matching JSON
  envelopes: standing balances, period comparisons, spending movers, attention
  counts/totals, plain-language highlights, chartable data and optional Desktop
  targets. Missing invoice due dates are explicit; age-based open items are
  reported separately. ([#116](https://github.com/Govcraft/beankeeper/issues/116))

- Period comparisons and what-changed answers for income statements, trial
  balances, spending/net-worth trends, cash flow, account balances and balance
  sheets through CLI and MCP. `--compare previous|year-ago|START..END` returns
  ranked movers, chartable current/prior/change values, nullable percentages,
  plain summaries and optional Desktop register links. `--explain-change CODE`
  ranks signed transaction and recorded-payee contributions. Existing
  `prior-period` and `prior-year` names remain accepted. (#117)

- Optional version 1 `data.chart` projections via `--json --chart` and MCP
  `chart: true` for financial summaries, spending trends/categories, net-worth
  history, cash flow and period/comparison reports. Exact decimal strings,
  currency units and Desktop detail targets let agents draw their own charts.
  Charts default to eight categories/series plus Other; `--chart-all` / `chart_all`
  returns all categories without changing source report fields.
  ([#118](https://github.com/Govcraft/beankeeper/issues/118))

### Changed

- Clarify the README’s open-source core and source-available Desktop licensing, link the developer site, and name ARM64 CLI artifacts explicitly. (#325)

- Summary and statement lists name the accounts and monthly statements needing checks, newest first, across CLI and MCP. (#318)

- Return typed ledger schema mismatches to Rust hosts, require a verified snapshot for migrations, and report automatic upgrades and the verified backup path in standalone CLI JSON and MCP. ([#309](https://github.com/Govcraft/beankeeper/issues/309))

- CLI and MCP transaction lists and counts hide both sides of audited reversals by default, with an option to include them. ([#294](https://github.com/Govcraft/beankeeper/issues/294))

- CLI and MCP reject invalid calendar dates and blank audit actor filters at input parsing with `VALIDATION`, and share typed local-day report defaults. ([#255](https://github.com/Govcraft/beankeeper/issues/255))

- Regular PRs can record a change under Unreleased without a version bump. Release PRs still require a matching dated section for the proposed CLI tag. ([#268](https://github.com/Govcraft/beankeeper/issues/268))

- Owners can undo categorization rule creation through the CLI or MCP. The rule and an audit receipt remain on record. ([#267](https://github.com/Govcraft/beankeeper/issues/267))

- Read grouped audit receipts and undo eligible changes immediately from the CLI or MCP with the owner's signed grant. ([#262](https://github.com/Govcraft/beankeeper/issues/262))

- CLI, MCP, and embedded hosts can execute the same typed ledger requests.
  MCP discovery generates schemas and capability hints from the operation
  catalog. Omitted transaction posting currency follows
  `BEANKEEPER_CURRENCY` when set and otherwise defaults to USD.
  ([#240](https://github.com/Govcraft/beankeeper/issues/240))

- CLI and MCP `verify` return local verification evidence, including per-company
  currency totals, audit-chain head and row counts. Integrity errors name the
  first failing check and identify the affected record where available.
  ([#235](https://github.com/Govcraft/beankeeper/issues/235))

- Comparison CSV uses a `row_type` column for accounts, totals, movers and
  explanation rows. Non-comparison output formats are unchanged.

### Fixed

- Embedded hosts can allow audited receipt and rule undo in read-only books through the same write policy for CLI and MCP. ([#315](https://github.com/Govcraft/beankeeper/issues/315))

- Let existing bookkeepers reverse postings and undo eligible receipts through CLI and MCP, with pending corrections only for propose-only credentials. ([#287](https://github.com/Govcraft/beankeeper/issues/287))

- Existing propose-only bookkeepers can configure books and accounts directly and submit openings and statement rows through transaction sign-off on the CLI and MCP. ([#275](https://github.com/Govcraft/beankeeper/issues/275))

- MCP tool schemas describe nested objects and arrays inline, and clients such as Claude Desktop can send those arguments as JSON text. ([#277](https://github.com/Govcraft/beankeeper/issues/277))

- Tag posted transactions through MCP using an object such as `{"status":"pending"}`, with clear validation errors and one-step annotation undo through CLI or MCP. ([#279](https://github.com/Govcraft/beankeeper/issues/279))

- Demo books credit generated activity to `demo` and record the initializer's
  actor on company creation and one `demo_seed` audit event. Generated postings
  carry the reserved `beankeeper_source` metadata key. Schema v24 preserves
  existing audit rows and hashes. ([#243](https://github.com/Govcraft/beankeeper/issues/243))

- CLI and MCP clearing accept signed statement amounts. Point-in-time reports
  accept an as-of date alias and reject requests that supply both date names.
  MCP discovery explains report options and how to request account balances.
  Same-company correlation errors point to the audited reversal and metadata
  tools. Audit history pages have a 100-row maximum and return a continuation
  offset when more rows remain.
  ([#236](https://github.com/Govcraft/beankeeper/issues/236))

- MCP writes honor the configured actor and use the verified agent URI when no
  label is configured, matching CLI attribution. Filter audit rows by actor
  with `audit_log.actor` or `bk audit log --by-actor`. ([#233](https://github.com/Govcraft/beankeeper/issues/233))

- Transaction list and count interpret amount filters in one currency. They
  infer a sole transaction currency and require an explicit choice when the
  company uses several. Applies to both CLI and MCP.
  ([#155](https://github.com/Govcraft/beankeeper/issues/155))

- Multi-column and cash-flow aggregation reject arithmetic overflow instead of
  silently saturating amounts used in comparison answers.

## [0.27.0] - 2026-11-20

Released as [beankeeper-cli-v0.27.0](https://github.com/Govcraft/beankeeper/releases/tag/beankeeper-cli-v0.27.0).
This release includes the changes previously tracked under 0.24.0, 0.25.0,
0.26.0 and 0.26.1, none of which shipped separately. It adds three schema
migrations (v18, v19, v20); each makes older binaries refuse to append to an
upgraded ledger. Back up the full database before upgrading.

### Added

- Per-ledger capability enforcement through `bk policy show` and
  `bk policy set --enforce on|off`, defaulting to off. Once enabled, CLI and MCP
  require valid tokens and explicit read/post/reverse/reconcile/budget/admin
  grants. Missing credentials return `UNAUTHORIZED` (exit 6); insufficient
  grants return `FORBIDDEN` (exit 7). Policy changes are audited.
  ([#72](https://github.com/Govcraft/beankeeper/issues/72))
- Authenticated MCP Streamable HTTP at `/mcp` with `bk mcp serve --http`,
  defaulting to `127.0.0.1:8750`. `--bind` selects an address; non-loopback binds
  require `--allow-remote` and serve plaintext HTTP without TLS.
- Every HTTP request verifies an `Authorization: Bearer` agent token, even when
  ledger enforcement is off. Process credentials are a fallback for absent
  headers. Discovery and tool authorization use the current requesting token and
  policy, with live expiry/revocation checks and the existing read-only ceiling.
  Stdio remains the default.
  ([#74](https://github.com/Govcraft/beankeeper/issues/74))
- Per-agent, per-company/currency spend limits through `agent limit set/show/clear`,
  enforced inside the shared posting savepoint. Total debits measure each posting;
  transaction-date daily buckets include approved proposals charged to the proposer.
- Pending posting review with `txn propose/proposals/approve/reject`, the `withdraw`
  alias, and matching MCP tools. Sibling `ledger/propose` and `ledger/approve` grants
  control ownership and review; approval posts atomically with approver attribution,
  a reserved proposal link, and the complete proposer request in the audit trail.
  ([#73](https://github.com/Govcraft/beankeeper/issues/73))
- Company-scoped period close/reopen/list commands and MCP tools. Inclusive
  cutoffs reject backdated posts, imports, schedule occurrences, loan payments,
  investment trades, reversals, and proposal approvals. Reopen requires an
  audited reason; close/reopen require `ledger/admin` under enforcement.
  ([#102](https://github.com/Govcraft/beankeeper/issues/102))
- Public `beankeeper_cli::mcp::http_router` factory for embedding the authenticated
  `/mcp` endpoint beside host application routes on one listener. Hosts supply
  transport configuration and control cancellation; the CLI keeps its existing
  credential, capability, read-only and bind behavior.
  ([#106](https://github.com/Govcraft/beankeeper/issues/106))
- Public `beankeeper_cli::mcp::http_router_with_passphrase` factory for sharing
  one resolved in-memory secret with a read-only snapshot across platforms.
  The existing CLI-source factory delegates to it and preserves authentication.
  ([#109](https://github.com/Govcraft/beankeeper/issues/109))
- UI-scoped `ui/navigate` tokens and authenticated HTTP host tool composition
  through `http_router_with_host_tools` and `HostToolHandler`. Host discovery
  and calls require explicit current-request grants, live verification, and
  the read-only ceiling; existing ledger tokens retain their scope.
  ([#110](https://github.com/Govcraft/beankeeper/issues/110))
- Release archives and `checksums-sha256.txt` receive Sigstore keyless signing
  bundles (`<artifact>.sigstore`) and GitHub build provenance attestations.
  The installer verifies both bundles when cosign is available and stops on
  verification failures; without cosign it warns and checks SHA-256 only.
  ([#103](https://github.com/Govcraft/beankeeper/issues/103))

### Changed

- Schema v18 preserves historical audit hashes and adds default-off policy
  storage. New v3 audit records block older binaries from appending, including
  when enforcement is off.
- MCP discovery reflects startup grants, with live policy and capability checks
  on every call. Bare `ledger` grants are rejected. Forced initialization cannot
  overwrite an enforced or unreadable ledger. Backup and restore require
  `ledger/admin` when source enforcement is on; restore also requires destination
  enforcement to be disabled before replacement.
- Schema v19 preserves policy and historical audit hashes while adding proposals,
  reference reservations, spend buckets and audited resolutions/limit changes.
- Importers preserve authorization error codes on spend denial. Posting dates are
  canonicalized so alternate date spellings cannot split the same day's bucket.
- Schema v20 preserves existing policy, proposals, and historical audit hashes.
  New v4 audit records prevent older binaries from appending. `verify`, backup,
  and restore detect missing or changed period lock state.
- The CLI is no longer published to crates.io (`publish = false`); it ships only
  as GitHub Release binaries through `install.sh`, AUR, or manual download. The
  release workflow publishes only the `beankeeper` library, and `cargo binstall`
  metadata was removed.
- Feature and docs PRs keep crate and skill versions unchanged and collect notes
  under Unreleased. Tagged release preflight requires a matching dated changelog
  section; versions are assigned once during release preparation.
  ([#91](https://github.com/Govcraft/beankeeper/issues/91))

### Fixed

- MCP `--read-only` now hides `txn_reconcile` along with all other write tools.
- Refreshed `init --demo` with Q1 2025 examples for budgets, import rules,
  recurring schedules, investment purchases and a partial sale, mapped tax
  expenses and contractor payments, a funded loan and first payment, and a
  short-pay settlement. The README walkthrough uses matching dates and covers
  these examples; `--demo` help now describes multi-company data.
  ([#84](https://github.com/Govcraft/beankeeper/issues/84))

## [0.23.0] - 2026-11-20

Released as [beankeeper-cli-v0.23.0](https://github.com/Govcraft/beankeeper/releases/tag/beankeeper-cli-v0.23.0),
including the changes tracked under 0.21.0 and 0.22.0 below.

### Added

- `bk report schedule-c` groups canonical `sched-c:<line>` entry tags into
  Schedule C lines and keeps unmapped tags and untagged income/expense activity
  visible for review.
- `bk report 1099` (alias `1099-nec`) summarizes vendor payments from transaction
  `payee` metadata, preserves optional TIN/address details, and supports a
  configurable minimum total. Each annotated transaction contributes its full
  debit total, counted once even with split debit entries.
- Both tax reports support table, JSON, and CSV output, share `tax-summary`
  date/currency rules, and expose matching JSON payloads through the MCP `report`
  tool. These are bookkeeping summaries, not filed tax forms; no deduction limits
  or payment-method exclusions are applied. See the
  [tax export conventions](docs/tax-exports.md).
  ([#80](https://github.com/Govcraft/beankeeper/pull/80))

## [0.22.0] - 2026-11-20

Shipped as part of CLI 0.23.0; no separate 0.22.0 GitHub release was cut.

### Added

- `bk backup` creates a consistent snapshot of the entire ledger, including
  committed WAL data, and verifies it before publishing. `bk restore` verifies
  a snapshot before replacing an explicitly selected database. Both commands
  support encrypted ledgers with the original passphrase and require `--force`
  to replace an existing destination.
  ([#79](https://github.com/Govcraft/beankeeper/pull/79))
- Snapshots include attachment records, but not the receipt or invoice files
  stored outside the database. Back up those files separately and preserve the
  paths referenced by attachment records when restoring on another machine.

## [0.21.0] - 2026-11-20

This catch-up section covers changes since the published CLI 0.10.0 baseline
through CLI 0.21.0. The intermediate source versions are grouped here rather than
presented as separate GitHub releases. These changes shipped as part of CLI
0.23.0; no separate 0.21.0 GitHub release was cut. See the
[release procedure](docs/RELEASE.md).

### Added

- Local MCP server over stdio, with ledger tools for AI assistants and optional
  read-only mode: `bk mcp serve`.
  ([#58](https://github.com/Govcraft/beankeeper/pull/58))
- Hash-chained audit records, immutable posting protections, recorded posting
  actors, and expanded `bk verify` checks for the audit chain, posting snapshots,
  and accounting invariants. The chain provides tamper evidence against stored
  state, without an external trust anchor.
  ([#59](https://github.com/Govcraft/beankeeper/pull/59))
- Audited, linked transaction reversals with `bk txn reverse`.
  ([#52](https://github.com/Govcraft/beankeeper/pull/52))
- Optional verified `agent://` identity, local token issuance and revocation,
  and attribution in CLI/MCP output and audit records. Phase 1 records
  capabilities without enforcing them; tokens remain optional.
  ([#63](https://github.com/Govcraft/beankeeper/pull/63))
- CSV and JSON transaction imports alongside OFX, with validation, dry runs,
  references for safe retries, and atomic posting.
  ([#54](https://github.com/Govcraft/beankeeper/pull/54))
- Persistent, company-scoped bank-import categorization rules and rule testing.
  ([#64](https://github.com/Govcraft/beankeeper/pull/64))
- Audited transaction metadata annotations through `bk txn meta`, including
  filtering while protecting relationship keys.
  ([#65](https://github.com/Govcraft/beankeeper/pull/65))
- Recurring transaction templates and explicit schedule runs, with dry runs,
  due-date handling, and duplicate prevention.
  ([#67](https://github.com/Govcraft/beankeeper/pull/67))
- Loan amortization schedules and balanced, audited principal/interest payment
  splits through `bk loan schedule` and `bk loan pay`.
  ([#68](https://github.com/Govcraft/beankeeper/pull/68))
- Historical spending and net-worth trends by month, quarter, or year.
  ([#66](https://github.com/Govcraft/beankeeper/pull/66))
- AR/AP settlement reconciliation against charge applications, including
  statement selection and configurable metadata links.
  ([#61](https://github.com/Govcraft/beankeeper/pull/61))
- Investment securities, prices, fractional-share lots, FIFO/LIFO/specific lot
  sales, realized gains, and historical holdings valuation, with CLI/MCP support.
  ([#70](https://github.com/Govcraft/beankeeper/pull/70))

### Changed

- Schedule runs require `--allow-large-run` when more than 1,000 occurrences are
  due; dry runs still allow reviewing the full batch before posting.
  ([#71](https://github.com/Govcraft/beankeeper/pull/71))
- JSON monetary fields retain integer minor units and add decimal-string display
  companions. Transaction and audit lists expose pagination totals and whether
  more rows exist; table output signals truncation on stderr.
  ([#62](https://github.com/Govcraft/beankeeper/pull/62))
- Building from source requires Rust 1.91 or newer; stable Linux/macOS quality
  checks and a separate minimum-version check run in CI.
  ([#48](https://github.com/Govcraft/beankeeper/pull/48),
  [#51](https://github.com/Govcraft/beankeeper/pull/51),
  [#63](https://github.com/Govcraft/beankeeper/pull/63))

### Fixed

- Response-format flags work after subcommands; commands reject unknown
  companies and missing databases before operating; deletion validates dependent
  ledger data; initialization honors configured encryption passphrase sources.
  Report date defaults and currency-unit amount messages are consistent, and
  list counts go to stderr so stdout remains usable by scripts.
  ([#48](https://github.com/Govcraft/beankeeper/pull/48))
- Release archives include README and both license files; the installer checks
  the installed executable's reported version.
  ([#48](https://github.com/Govcraft/beankeeper/pull/48),
  [#43](https://github.com/Govcraft/beankeeper/issues/43))
