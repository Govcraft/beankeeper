# Tax-oriented book exports

**Not tax advice. These are summaries of your books, not filed IRS forms or
e-file submissions.** No deduction limits, eligibility tests, or tax adjustments
are applied. `report 1099` excludes customer receipts and credit-card or
third-party-network settlements. Have your accountant review the categories,
unmatched activity, and vendor annotations before using the exports.

Both reports use existing entry tags and transaction metadata. No schema
migration is needed. They complement `report tax-summary`, which continues to
group tags verbatim.

## Dates, currency, and output

```sh
bk --company llc report schedule-c --from 2026-01-01 --to 2026-12-31
bk --company llc report schedule-c --to 2026-12-31 --output-format csv > schedule-c.csv
bk --company llc report 1099 --to 2026-12-31 --threshold 600 --json
bk --company llc report 1099 --to 2026-12-31 --threshold 0 --format csv > vendors.csv
```

Dates are inclusive. `--to` defaults to today; `--from` defaults to January 1 of
the effective end date's year. Invalid or reversed dates fail. Explicit future
end dates are allowed. Currency follows `tax-summary`: infer the company's sole
transaction currency, use USD for empty books, or require `--currency CODE` if
the company has transactions in multiple currencies, even outside the period.
There is no currency conversion.

Use global `--format table|json|csv` or `--json`, or the report-local
`--output-format table|json|csv`. The local option takes precedence. JSON uses the
standard `ok`/`meta`/`data` envelope, with command IDs `report.schedule-c` and
`report.1099`. Both `data` payloads include `from`, `to`, and `currency`.
JSON monetary fields are integer minor units with additive decimal `_display`
strings. CSV monetary fields are integer minor units, with currency and period
columns. Tables display decimal major units. Empty reports have empty JSON arrays
and CSV headers; no activity is invented.

## Schedule C convention

Use **`sched-c:<line>`**, for example `sched-c:18`. Matching is ASCII
case-insensitive (`SCHED-C:24B` also matches); whitespace and other prefixes are
not normalized. Tags remain unchanged in storage. Explicit `--tax` values take
precedence over account defaults at posting time:

```sh
bk --company llc account create 5000 "Office expense" --type expense \
  --default-tax-category sched-c:18
bk --company llc txn post -d "Office supplies" --date 2026-06-01 \
  --debit 5000:45.50 --credit 1000:45.50
```

The following static mapping uses the input lines on the
[2026 IRS Schedule C](https://www.irs.gov/pub/irs-pdf/f1040sc.pdf).
It does not calculate form subtotals or infer categories from account names.
Confirm the line meanings for the filing year. In particular, **24a is travel,
24b is meals, 27a is the energy efficient commercial buildings deduction, and
27b is other expenses** on this form. Existing tags retain those literal IDs;
the report does not reinterpret earlier-year numbering.

| Line | Book category |
| --- | --- |
| 1 | Gross receipts or sales |
| 2 | Returns and allowances |
| 4 | Cost of goods sold |
| 6 | Other income |
| 8 | Advertising |
| 9 | Car and truck expenses |
| 10 | Commissions and fees |
| 11 | Contract labor |
| 12 | Depletion |
| 13 | Depreciation and section 179 expense deduction |
| 14 | Employee benefit programs |
| 15 | Insurance other than health |
| 16a | Mortgage interest |
| 16b | Vehicle loan interest |
| 16c | Other interest |
| 17 | Legal and professional services |
| 18 | Office expense |
| 19 | Pension and profit-sharing plans |
| 20a | Rent or lease: vehicles, machinery, equipment |
| 20b | Rent or lease: other business property |
| 21 | Repairs and maintenance |
| 22 | Supplies |
| 23 | Taxes and licenses |
| 24a | Travel |
| 24b | Deductible meals |
| 25 | Utilities |
| 26 | Wages |
| 27a | Energy efficient commercial buildings deduction |
| 27b | Other expenses |

The `lines` array has one row per supported line with activity, sorted in form
order, with `line`, `title`, canonical `tax_category`, `debit_total`,
`credit_total`, and `net`. Net is **credits minus debits for income lines 1 and
6** and **debits minus credits for all other supported lines**, including income
reductions 2 and 4. Refunds reduce the respective net; rows remain present when
net is zero. Amounts are book totals, including full tagged meal amounts without
applying a deductibility percentage.

Every tagged entry is included, regardless of account type. Unsupported tags,
including `misc-research` or `sched-c:999`, appear in `unmapped`, grouped by
original category and account. Untagged revenue/expense entries appear in
`untagged`, grouped by account. Untagged balance-sheet entries are excluded to
avoid presenting the other leg of every payment as uncategorized income or
expense. Unmatched rows include account code, name (`title`), type, both totals,
and net on the account's normal side (credit-positive for revenue, liabilities,
and equity; debit-positive for assets and expenses).

CSV is a single rectangular table with a `section` column (`lines`, `unmapped`,
`untagged`), carrying every JSON activity row, including unmatched sections.
`account_code` and `account_type` are empty/null for mapped lines; `line` is
empty/null for unmatched rows. Tables label all three sections even when empty.

## 1099-style vendor convention

CSV and OFX statement imports store the statement description as `payee`, so
`report 1099` can total imported vendor payments. Annotate or correct payees
when the statement text is not the vendor name you want grouped:



```sh
bk --company llc txn post -d "Contractor payment" --date 2026-06-01 \
  --debit 5000:700 --credit 1000:700 \
  --meta 'payee=Jordan Key' --meta 'tin=001-02-0003' \
  --meta 'payee_address=12 Main St'
bk --company llc txn list --filter-metadata 'payee=Jordan Key' --json
```

- `vendor_id`: optional nonempty string. When present, payments group by this
  identifier even if statement descriptions differ.
- Linked counterparties: when `vendor_id` is absent, a transaction associated
  with a counterparty groups by that party ID. A party whose only role is
  `customer` is not used.
- `payee`: nonempty string used when neither `vendor_id` nor a counterparty is
  set. Grouping collapses surrounding and repeated whitespace. Missing, null,
  and non-string payees are omitted unless a vendor ID or counterparty is
  present.
- `tin`: optional nonempty string, preserved exactly, including leading zeros.
  There is no tax-ID format validation. Empty/whitespace strings or null are
  treated as absent; other JSON types fail validation.
- `payee_address`: optional string with the same empty/type rules as `tin`.

Each eligible posted transaction contributes its **total debit amount** in the
selected period/currency. Split debit legs add to the total but count as one
payment. When a transaction uses an account classified as cash, it is included
only if more cash left than arrived. Otherwise it is included when it credits an
asset, or when it credits equity for an expense, as an owner can pay a vendor
from outside the books. That second rule cannot tell a customer paying an
invoice from a purchase, so classify bank accounts with
`bk account classify CODE cash` first. Credit-card and other
liability-settled purchases are excluded, as are rows whose metadata
`payment_method` or `method` is `payment_card`, `third_party_network`, `card`,
or `tpso`. Refunds and accruals that do not credit an asset are omitted.

Payments that only move the company's own money are left out too:

- A payment into your own card or loan account. The account must show that it
  receives statements: a bank feed, a reconciled statement, or lines cleared with
  `bk txn clear --statement`. An account that holds typed bills never qualifies,
  and neither does a payment to a linked vendor, a `vendor_id`, or a payee that
  the books charge for something.
- The bank withdrawal behind such a payment when it passes through a clearing
  account: the same account and amount, within seven days, and only one payee it
  could belong to.
- Transactions joined by `bk txn link SOURCE TARGET --kind transfer`.

A ledger cannot tell a refundable deposit from other asset purchases. Review it
with [`contractor-tax review`](contractor-tax.md) and
`"service_use":"outside_box_one"`, and the report leaves it out. A review with
method `payment_card` or `third_party_network` does the same.

If the books do not show that a payment is not a vendor's, it counts. A vendor's
advance stays on the list, and applying it to the bill does not count again. If
the advance was linked as a transfer or reviewed as `outside_box_one`, applying it
to the bill is what counts.

JSON lists every payment that is not counted in `left_out`, whatever the
threshold. Each row has `payee` (null when none is recorded), `reason`,
`payment_count`, `total`, `total_display`, `recorded_payees` and
`transaction_ids`. The table ends with a count and total for each reason, and
CSV output writes the same note to standard error. Reasons:

| `reason` | Meaning |
|---|---|
| `below_threshold` | The vendor's total is under `--threshold` |
| `no_payee` | Nothing on the posting names a payee |
| `card_or_processor` | `payment_method`, `method` or a review says a card or processor paid |
| `outside_box_one` | A review put the payment outside the 1099 boxes |
| `linked_transfer` | One side of a `transfer` link |
| `own_transfer` | Money moved between classified cash accounts |
| `card_or_loan_payment` | Your own card or loan was paid |
| `advance_applied` | An advance already counted was applied to a bill |
| `money_received` | A customer receipt or a refund |
| `charged_to_liability` | A card purchase or an unpaid bill |
| `no_payment` | No account shows money leaving |

A posting without a payee is listed only when money left an account.

`left_out_totals` has one row per reason with `payment_count`, `total` and
`total_display`, and covers every payment left out. Over MCP, `left_out` omits
the `charged_to_liability`, `money_received` and `no_payment` rows, where no
money left an account, unless the call sets `detail` to true. The totals still
count them. `--json` always lists every row.

Missing payees do not affect Schedule C or `tax-summary` inclusion.

The `vendors` array contains `payee`, nullable `tin` and `payee_address`,
`payment_count`, `total`, `meets_threshold`, and `recorded_payees`, sorted by
exact payee string. `recorded_payees` holds the payee text on the payments, which
differs from `payee` when a linked party or `vendor_id` groups them.
Missing optional details can be filled by another payment to the same payee.
Conflicting nonempty TINs or addresses for a payee fail the whole report with a
validation error rather than silently choosing a value. Correct annotations with
`txn meta set` before exporting. Error messages identify the payee and field,
without printing conflicting TIN/address values.

`--threshold` is a nonnegative decimal in major units of the report currency,
with no more than that currency's supported decimal places. When omitted, the
default follows the report end date's calendar year: **600** through 2025 and
**2000** from 2026, matching the IRS information-return amounts used by
`contractor-tax`. Only vendors whose total is **greater than or equal to** the
threshold are returned, so returned rows have `meets_threshold: true`. Use
`--threshold 0` to list everyone. JSON includes the effective integer
`threshold` and `threshold_display`; CSV repeats the threshold on each row.
`1099-nec` is an alias for `1099`.

## MCP

The existing read-only-capable `report` tool accepts:

```json
{"company":"llc","kind":"schedule-c","to":"2026-12-31"}
{"company":"llc","kind":"1099","to":"2026-12-31","threshold":"600.00"}
```

Both accept optional `from`, `to`, and `currency`. Vendor `threshold` is an
optional decimal **string**; `1099-nec` is also accepted. MCP returns the same
`data` payload as CLI JSON, including decimal display fields. Exports contain
any annotated TINs and addresses, so choose their destination accordingly.
