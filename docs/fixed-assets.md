# Fixed assets

Use the register for equipment, buildings and other fixed assets. Each asset
carries either straight-line book depreciation or federal tax depreciation in
the ledger, and either kind can have a [tax worksheet](#tax-depreciation). Set up a cost asset account, an accumulated-depreciation contra
asset account, and a depreciation expense account. Dedicated control accounts
make the register-to-journal comparison easier to interpret.

```sh
bk --company acme fixed-asset register --name Lathe --currency USD \
  --acquired-on 2026-01-15 --in-service 2026-01-15 \
  --cost-minor 10500 --salvage-minor 500 --life-months 3 \
  --cost-account 1200 --accumulated-account 1210 --expense-account 5100 \
  --offset-account 1000 --reference lathe-purchase

bk --company acme fixed-asset preview "$ASSET_ID" --through 2026-03-31
bk --company acme fixed-asset depreciate "$ASSET_ID" --through 2026-03-31
bk --company acme fixed-asset show "$ASSET_ID" --as-of 2026-03-31
bk --company acme fixed-asset list --as-of 2026-03-31

bk --company acme fixed-asset dispose "$ASSET_ID" --date 2026-04-16 \
  --proceeds-minor 5000 --proceeds-account 1000 \
  --gain-account 4900 --loss-account 5900
```

Amounts named `*_minor` are in the currency's minor units. For example,
10500 means 105.00 USD. For an existing purchase or opening journal, supply
`--acquisition-transaction ID` instead of the offset and reference. That
transaction must match the asset's acquisition date, currency, exact cost
debit and, if nonzero, the `--opening-depreciation-minor` credit. Each journal
can be registered against one asset.

For an asset owned before the books start, keep its original dates and give the
opening journal's date as `--opening-date`:

```sh
bk --company acme fixed-asset register --name Truck --currency USD \
  --acquired-on 2019-07-01 --in-service 2019-07-01 --opening-date 2024-12-31 \
  --cost-minor 4200000 --opening-depreciation-minor 3850000 --life-months 6 \
  --cost-account 1200 --accumulated-account 1210 --expense-account 5100 \
  --acquisition-transaction "$OPENING_JOURNAL_ID"
```

The opening depreciation covers everything before the opening date, and
`--life-months` is the life left at that date. New charges start with the first
whole calendar month after it, so the truck's first charge is dated
January 31, 2025. The asset joins the as-of list on its opening date. The
original dates are also the defaults for [tax facts](#record-the-tax-facts).

Depreciation begins with the first whole calendar month. If service begins on
January 15, the first charge is dated the last day of February. The calculation
rounds cumulative depreciation down to the currency's minor unit at each
month-end. The final charge reaches salvage value exactly. Rerunning through
the same date cannot post an extra charge. The entire batch rolls back if any
new charge is dated in a closed period.

Before disposing of an asset, post all due depreciation through the last
month-end strictly before the disposal date. Dispose after the most recent
recorded depreciation movement. Omit both proceeds flags for scrapping. The
journal credits gross cost, debits accumulated depreciation, records any
proceeds and posts the difference between proceeds and book value as gain or
loss. The register shows zero remaining book value and retains the original
terms and movements. The as-of list compares active cost and accumulated
depreciation with the corresponding ledger accounts. A difference can reflect
unregistered purchases or manual adjustments on those accounts.

The MCP equivalents are `fixed_asset_register`, `fixed_asset_show`,
`fixed_asset_list`, `fixed_asset_preview`, `fixed_asset_depreciate`,
`fixed_asset_dispose`, `fixed_asset_tax_set`, `fixed_asset_tax_show`,
`fixed_asset_tax_worksheet`, and `fixed_asset_tax_post`. For the MCP show, preview and depreciation tools, use
`date` for the cutoff. Mutations require direct posting authority. Generic
transaction reversal and recategorization cannot change registered acquisition
and movement journals independently of the register. Opening registration,
depreciation, and disposal use the ledger's audit and backup/restore paths.

## Tax depreciation

Beankeeper calculates federal MACRS depreciation for calendar tax years 2025
and 2026 from the percentage tables in IRS Publication 946, to the cent. It
covers the mid-quarter test, section 179, the special depreciation allowance
("bonus"), passenger automobile limits, business and rental use, and the
character of gain on a sale.

First choose what the ledger carries when you register the asset. The choice is
permanent:

| Registration | Ledger depreciation | Tax depreciation |
|---|---|---|
| `--life-months 60` | Monthly straight line, posted with `depreciate` | Calculated in the worksheet only |
| `--tax-basis` | Yearly tax amounts, posted with `tax-post` | The same amounts, so book and tax agree |

Use `--tax-basis` for books kept on the income tax basis, where the balance
sheet shows tax cost and accumulated tax depreciation.

```sh
bk --company acme fixed-asset register --name Laptop --currency USD \
  --acquired-on 2025-03-10 --in-service 2025-03-10 \
  --cost-minor 240000 --tax-basis \
  --cost-account 1200 --accumulated-account 1210 --expense-account 5100 \
  --offset-account 1000 --reference laptop-purchase

bk --company acme fixed-asset tax-set "$ASSET_ID" \
  --class 5-year --special-allowance elect-out
bk --company acme fixed-asset tax-show "$ASSET_ID"
bk --company acme fixed-asset tax-worksheet --year 2025
bk --company acme fixed-asset tax-post --year 2025
```

### Record the tax facts

`tax-set` replaces all of an asset's tax facts, so give the complete set each
time. Earlier revisions stay in the audit trail.

| Flag | Meaning |
|---|---|
| `--class` | `3-year`, `5-year`, `7-year`, `10-year`, `15-year`, `20-year`, `qualified-improvement`, `residential-rental` (27.5 years), `nonresidential-real` (39 years), `residential-rental-ads` (30 years) or `nonresidential-real-ads` (40 years) |
| `--special-allowance` | `allowed`, `elect-out`, `elect-40` or `not-qualified`. Required except for buildings |
| `--straight-line` | Elect straight line over the class's recovery period |
| `--section-179-minor` | Section 179 deduction elected in the first year |
| `--basis-minor` | Depreciable basis without land. Defaults to the registered cost |
| `--acquired-on`, `--placed-in-service` | Tax dates, when they differ from the register. Use the written binding contract date as the acquisition date if it is earlier |
| `--business-use-percent` | Business or rental share, such as `80` or `62.5`, or rented days over days used, such as `120/134` |
| `--business-use-year 2026=60` | A different share in one year, as a percentage or as days. Repeatable |
| `--vehicle` | `passenger-auto` (6,000 pounds or less) or `heavy-suv` |
| `--prior-through-year`, `--prior-depreciation-minor`, `--prior-convention` | Depreciation already claimed on filed returns |

With `allowed`, the acquisition date sets the percentage: 100% for property
acquired after January 19, 2025, and otherwise 40% if placed in service in 2025
or 20% in 2026. An asset on the tax basis that was placed in service before 2025
needs its prior depreciation, which must equal the opening depreciation in the
register.

### Read the worksheet

`tax-worksheet` covers every asset with tax facts for one year and lists any
that lack them. It returns:

- each asset's convention, rate, section 179, special allowance, regular
  depreciation and accumulated depreciation at year end;
- the mid-quarter test for each year property was placed in service;
- the section 179 dollar limit and, with `--business-income-minor` and
  `--section-179-carryover-minor`, the income limit and carryover;
- Form 4562 amounts by line;
- each sale's gain or loss, split into ordinary income under section 1245,
  section 1231 gain or loss, and unrecaptured section 1250 gain; and
- year-end cost and accumulated depreciation, compared with the ledger.

### Post tax depreciation

`tax-post` posts one journal per tax-basis asset, dated December 31. Post the
years in order. Running it again posts only differences. For example, a large
fourth-quarter purchase can move the whole year to the mid-quarter convention,
and the next run corrects the assets already posted. Use
`--section-179-account` to debit section 179 to its own expense account, which
helps when a partnership or S corporation reports it separately.

`dispose` posts the final year's depreciation for a tax-basis asset itself and
takes back any December charge already posted for a later date, so the disposal
journal shows the tax gain or loss.

### Limits

Check these cases with a tax preparer, because Beankeeper refuses them or does
not calculate them:

- Fiscal years and short tax years, and currencies other than USD.
- Alternative depreciation for equipment, including vehicles used 50% or less
  for business, and recapture when business use falls to 50% or less.
- Changing business use on an asset with section 179 or a special allowance.
- The special allowance for property acquired before September 28, 2017. Enter
  the remaining basis with `not-qualified`.
- Sales whose character needs more facts, such as 15-year and 20-year property
  and qualified improvements. The worksheet reports their gain as
  `needs_review`.
- State depreciation.

For rentals, [passive loss limits](passive-losses.md) decide how much of the
resulting loss is deductible this year.

The full elected section 179 amount reduces the asset's basis even when the
income limit defers part of the deduction, so accumulated depreciation includes
all of it.
