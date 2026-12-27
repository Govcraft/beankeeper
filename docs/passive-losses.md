# Passive loss limits for rentals

Beankeeper works out how much of a rental loss an owner can deduct this year and
how much waits for later years. It reads rent and costs from the posted ledger,
divides shared costs between rental and personal days, then completes Form 8582
(Passive Activity Loss Limitations) with the $25,000 special allowance.

Supported years are calendar 2025 and 2026, in US dollars, for an individual's
return. The form's lines and dollar limits are the same in both years. The
worksheet prepares figures for a tax preparer. It does not file a return.

## Record the properties once

The setup says which accounts belong to each property and which losses earlier
returns did not allow. Take those losses from Part VII, column (c), of the prior
Form 8582.

```sh
bk --company acme passive-loss setup --input setup.json
```

```json
{
  "first_year": 2025,
  "activities": [
    {
      "id": "elm",
      "name": "12 Elm Street",
      "kind": "rental_real_estate",
      "accounts": [
        {"account": "4000", "item": "rents"},
        {"account": "5010", "item": "mortgage_interest"},
        {"account": "5020", "item": "taxes"}
      ],
      "suspended": [{"amount_minor": 320000, "active_participation": true}]
    },
    {
      "id": "lake",
      "name": "Lake house",
      "kind": "rental_real_estate",
      "accounts": [
        {"account": "4100", "item": "rents"},
        {"account": "5100", "item": "commissions", "rental_only": true},
        {"account": "5110", "item": "mortgage_interest"},
        {"account": "5140", "item": "depreciation"}
      ]
    }
  ],
  "outside_accounts": ["4900"]
}
```

- Every `_minor` figure is an integer in cents.
- `kind` is `rental_real_estate`, `other_rental` (equipment, vehicles) or
  `business`. Include every passive activity on the return, also those kept
  outside this ledger, because income from one absorbs losses of another.
- Give each property its own accounts. A shared account cannot be split.
- `item` follows the lines of Schedule E. Record gross rent as `rents` and
  platform fees as `commissions`.
- `rental_only` marks a cost of renting alone, such as host fees. It stays fully
  deductible when the owner also uses the property.
- List accounts that belong to no property in `outside_accounts`, and year-end
  closing entries in `excluded_transactions`.

## Add each year's facts

Record only what the ledger does not hold.

```sh
bk --company acme passive-loss year --input year-2025.json
```

```json
{
  "year": 2025,
  "filing_status": "married_joint",
  "other_modified_agi_minor": 12000000,
  "activities": [
    {
      "activity": "elm",
      "participation": "active",
      "customer_use": {"kind": "long_term"},
      "adjustments": [
        {"item": "depreciation", "amount_minor": -1000000, "note": "Preparer's schedule"}
      ]
    },
    {
      "activity": "lake",
      "participation": "active",
      "customer_use": {"kind": "stays", "days": 120, "stays": 12},
      "dwelling_days": {"rented": 120, "personal": 14}
    }
  ]
}
```

- `other_modified_agi_minor` is modified adjusted gross income from everything
  except these activities. The worksheet adds the activities itself.
- `participation` is `active` for an owner of at least 10% who makes management
  decisions, `material` for one who meets a material participation test, or
  `none`.
- `customer_use` decides whether the property is a rental at all. When guests
  stay 7 days or less on average, or 30 days or less with significant services
  such as daily cleaning, it is a business and gets no special allowance.
- `dwelling_days` divides shared costs. Count days rented at a fair price, not
  days that were only available, and count each day once.
- In `adjustments`, positive cents raise income and negative cents are a cost or
  loss. Give the rental part only, because adjustments are not divided by days.
- `entirely_disposed` releases suspended losses when the whole property was sold
  to an unrelated buyer in a taxable sale. Record the Form 4797 gain or loss as
  `property_sale`.
- `real_estate_professional` applies when the owner spends more than 750 hours
  and more than half of all working time in real property businesses.

A setup or a year replaces the earlier version as a whole. Read the current one
with `passive-loss show`, then pass its receipt as `--expected-receipt`. Both
stay in the audit history and are checked by `bk verify`.

## Depreciation

Depreciation reaches the worksheet through the ledger. Register the building
with `fixed-asset register --tax-basis`, point its expense account at the
property, and run `fixed-asset tax-post` for each year. Keep land out of the
building's cost.

When the owner also uses the property, give the asset the same days, so that the
rental share is not rounded to a percentage:

```sh
bk --company acme fixed-asset tax-set "$ASSET_ID" --class residential-rental \
  --business-use-year 2025=120/134 --business-use-year 2026=150/160
```

The worksheet reports depreciation that is not posted yet and any asset whose
share differs from the days recorded. If the books keep a separate book life,
enter the difference from `fixed-asset tax-worksheet` as an adjustment.

## Read the worksheet

```sh
bk --company acme --json passive-loss worksheet --year 2026
```

The worksheet starts from the setup's opening losses and rolls every year
forward, so a correction in 2025 also changes 2026. Nothing computed is stored.

- `complete` is true when nothing is unresolved for this or an earlier tracked
  year. Until then the figures are provisional, and `unresolved` names each
  account, property and amount to settle.
- `notices` are points for the preparer, such as short stays that rule out the
  special allowance.
- Each activity lists its `items` with the Schedule E line, the total, the
  personal part and the deductible part. `net_before_limits_minor` is the result
  before the limits and `net_after_limits_minor` the result after them.
- `totals.personal_minor` is the cost of personal use. It leaves out
  depreciation, which is posted for the rental share only.
- `totals.suspended_minor` is the loss carried to next year. Each activity's
  `suspended` list has the form a new setup takes.
- `form_8582` holds the form's lines and, for each activity, Parts IV to VIII.

## Rules applied

- Personal use: shared costs are divided by days rented over all days used. The
  personal part of each property is rounded once, then spread over its costs.
- Used as a home: with personal use above 14 days and above 10% of the rented
  days, costs are limited to rent in the order of Publication 527, Worksheet
  5-1, and the rest carries forward. The passive loss rules do not apply that
  year. The worksheet asks for `itemized_minor` when the result depends on what
  Schedule A would allow. The rent and costs of a home rented for fewer than 15
  days are not reported, but a gain or loss on its sale is.
- Special allowance: up to $25,000 of losses from rental real estate with active
  participation. It falls by half of modified adjusted gross income above
  $100,000 and ends at $150,000. A married person filing separately gets half of
  each figure after living apart all year, and none otherwise.
- Suspended losses: a loss keeps its property, its source and whether it arose
  with active participation. Unallowed losses are spread over properties in
  proportion, as in Parts VI and VII.
- Sales: when an entire activity is sold and shows an overall loss, all of it is
  allowed and lowers the income that limits the other rentals.
- Material participation: losses of a business, or of a real estate
  professional's rental, are deductible. Losses suspended earlier are then
  allowed only up to that activity's income.

## Not covered

Work these out separately: at-risk limits (Form 6198), excess business losses
(Form 461), publicly traded partnerships, installment sales of an activity,
passive activity credits, commercial revitalization deductions, and estates and
trusts. Days when the owner or family stayed at a fair price divide costs as
rented days, but the test for use as a home does not add them to personal days.
Whether an owner materially participates is recorded, not decided here.

Owner basis limits come first for a partnership or S corporation interest. See
[owner basis](owner-basis.md).

## MCP

`passive_loss_setup` and `passive_loss_year` record facts and need
`ledger/approve`. `passive_loss_worksheet` and `passive_loss_show` only read.
They take the same JSON as the commands above.

## Sources

[Form 8582 instructions](https://www.irs.gov/instructions/i8582) ·
[Publication 925](https://www.irs.gov/publications/p925) ·
[Publication 527](https://www.irs.gov/publications/p527) ·
[Schedule E instructions](https://www.irs.gov/instructions/i1040se)
