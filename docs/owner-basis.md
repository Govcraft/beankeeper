# Owner basis for S corporations and partnerships

Beankeeper computes each shareholder's or partner's tax basis from the posted
ledger. For an S corporation it follows Form 7203 (stock and loan basis) and
Schedule M-2 (accumulated adjustments account, other adjustments account, and
earnings and profits). For a partnership it follows the partner basis worksheet
in the Schedule K-1 (Form 1065) instructions, including each partner's share of
partnership liabilities.

Supported years are calendar 2025 and 2026, in US dollars. The rules were
checked against the 2025 IRS instructions and the draft 2026 instructions, which
do not change these calculations. The worksheet prepares figures for a tax
preparer. It does not file a return.

## Record the owners once

The setup says who owns the business, what the prior return carried in, and
which accounts hold each owner's money. Take opening figures from the prior
year's return: Form 7203 lines 15 and 31, Schedule M-2 line 8, or the partner's
basis worksheet. A new business starts at zero.

```sh
bk --company acme owner-basis setup --input setup.json
```

```json
{
  "entity": {
    "kind": "s_corporation",
    "accumulated_adjustments_minor": 1000000,
    "earnings_and_profits_minor": 300000
  },
  "first_year": 2025,
  "owners": [
    {
      "id": "ann",
      "name": "Ann",
      "interests": [{"from": "2020-01-01", "units": 60}],
      "opening_basis_minor": 1200000,
      "contribution_accounts": ["3100"],
      "distribution_accounts": ["3110"],
      "loans": [{"id": "note-1", "kind": "formal_note", "account": "2500"}]
    },
    {
      "id": "bo",
      "name": "Bo",
      "interests": [{"from": "2020-01-01", "units": 40}],
      "opening_basis_minor": 200000,
      "distribution_accounts": ["3210"]
    }
  ],
  "accounts": [
    {"account": "4100", "item": "interest"},
    {"account": "5100", "item": "ordinary_income", "nondeductible_percent": 50},
    {"account": "5200", "item": "nondeductible_expenses"},
    {"account": "5900", "item": "book_only"}
  ]
}
```

- Every `_minor` figure is an integer in cents.
- Give each owner separate equity accounts for contributions and distributions,
  and give each shareholder loan its own liability account.
- Revenue and expense accounts that are not listed count as ordinary business
  income. The worksheet marks them `assumed`, so check that list.
- `book_only` leaves an account out, for example book depreciation that tax
  depreciation replaces.
- `nondeductible_percent` splits one account, such as 50 for business meals.
- Put opening balance journals dated in a tracked year, and year-end closing
  entries, in `excluded_transactions`.
- For a partnership use `"entity": {"kind": "partnership"}`. `opening_basis_minor`
  is the outside basis including the share of liabilities, and
  `opening_liabilities_minor` is that share.
- The earliest `interests` date starts the first tax year of a business formed
  during the year.
- When units change hands, add an `interests` row that starts the day after the
  sale. The seller still counts as the owner on the day of the sale.

## Add each year's facts

Record only what the ledger does not hold.

```sh
bk --company acme owner-basis year --input year-2025.json
```

```json
{
  "year": 2025,
  "adjustments": [
    {"item": "ordinary_income", "amount_minor": -650000, "note": "Form 4562 line 22"}
  ],
  "liabilities": [
    {"account": "2100", "sharing": {"kind": "recourse", "bearers": [{"owner": "pat", "units": 1}]}},
    {"account": "2200", "sharing": {"kind": "nonrecourse"}},
    {"account": "2300", "sharing": {"kind": "excluded", "reason": "Accrued expense, cash basis"}}
  ]
}
```

- In `adjustments`, positive cents raise income and negative cents are a
  deduction, loss or expense.
- `liabilities` is for partnerships. Classify every liability account with a
  balance on December 31, each year. A liability that one partner guarantees is
  usually `recourse` to that partner. The balance itself comes from the ledger.
- `allocations` sets partner shares that do not follow the units. It is required
  for every item in a year when partner units change.
- `owners` records basis from ownership changes, such as the price paid to
  another owner or the basis of units sold.
- `earnings_and_profits_first` records a section 1368(e)(3) election for the year.

Tax depreciation from [fixed assets](fixed-assets.md#tax-depreciation) reaches
basis through the ledger. Post it with `fixed-asset tax-post
--section-179-account`, and give that account the item `section_179`. When the
books keep a separate book life, mark the book depreciation account `book_only`
and enter the `fixed-asset tax-worksheet` totals as adjustments. After a sale,
use an adjustment to move the section 1231 part of the gain out of
`ordinary_income`.

A setup or a year replaces the earlier version as a whole. Read the current one
with `owner-basis show`, then pass its receipt as `--expected-receipt`. Both
stay in the audit history and are checked by `bk verify`.

## Read the worksheet

```sh
bk --company acme --json owner-basis worksheet --year 2026
```

The worksheet starts from the setup's opening figures and rolls every year
forward, so a correction in 2025 also changes 2026. Nothing computed is stored.

- `complete` is true when nothing is unresolved for this or an earlier tracked
  year. Until then the figures are provisional, and `unresolved` names each
  account, owner and amount to settle.
- `notices` are points for the preparer that need no change, such as
  distributions that do not match share ownership.
- Each owner's `lines` carry the IRS line numbers. `result` holds the year-end
  basis, dividends, gain on excess distributions and suspended losses.
- For a partnership, `report form-1065` puts the same figures on the return and
  on each partner's Schedule K-1. See [Form 1065](form-1065.md).
- `corporation` holds Schedule M-2 and Schedule K lines 16c, 16d, 16e and 17c.
- `accounts` and each owner's `movements` show the postings behind the figures.
  Reversed and recategorized lines that cancel within the year are left out.

## Rules applied

- Shareholders: income and contributions first, then distributions, then
  nondeductible expenses, then losses. Losses beyond stock basis use loan basis,
  and the rest is suspended by item. A net increase restores loan basis before
  stock basis, repaid loans first. An election under Regulations section
  1.1367-1(g) reverses the order of losses and nondeductible expenses. Set its
  first year in `losses_first_from`.
- Loans: only money the shareholder personally lent counts. A guarantee gives no
  loan basis. Unwritten advances are netted for the year, and are followed like a
  note once they end a year above $25,000.
- Distributions: the accumulated adjustments account first, then earnings and
  profits as a dividend, then the other adjustments account. The rest reduces
  stock basis, and any excess is capital gain. A net loss for the year does not
  reduce the accumulated adjustments account until after distributions.
- Partners: contributions, income and a higher share of liabilities first, then
  distributions and relief from liabilities, then nondeductible expenses, then
  losses in proportion. Business interest is limited as its own class.
- Ownership changes: S corporation items are prorated by day. Partner items need
  explicit `allocations`.

## Not covered

Work these out separately and record the effect as an owner adjustment where it
changes basis: at-risk limits, the section 163(j) interest
limit and excess business interest, closing-of-the-books elections of an S
corporation, redemptions, deemed dividends, previously taxed income, oil and gas
depletion, and gain or loss on the sale of an interest. Property distributions
use the amount posted.

Losses that basis allows can still be limited as passive. Basis comes first, then
[passive loss limits](passive-losses.md) on the owner's own return.

## MCP

`owner_basis_setup` and `owner_basis_year` record facts and need
`ledger/approve`. `owner_basis_worksheet` and `owner_basis_show` only read. They
take the same JSON as the commands above.

## Sources

[Form 7203 instructions](https://www.irs.gov/instructions/i7203) ·
[Form 1120-S instructions](https://www.irs.gov/instructions/i1120s) ·
[Partner's instructions for Schedule K-1](https://www.irs.gov/instructions/i1065sk1) ·
[Publication 541](https://www.irs.gov/publications/p541) ·
[S corporation stock and debt basis](https://www.irs.gov/businesses/small-businesses-self-employed/s-corporation-stock-and-debt-basis)
