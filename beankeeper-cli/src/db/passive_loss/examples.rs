//! Worked examples published by the IRS, and rules checked against them.

use serde_json::{Value, json};

use super::{
    limit::{self, Form8582, LossKind, Losses, Part, Row},
    roll::{self, Books, YearRoll},
    *,
};
use crate::db::tax_facts::cents::Cents;

/// Amounts of one row: part, net income, net loss and carried loss.
type Amounts = (Part, Cents, Cents, Cents);

fn row(activity: usize, (part, income, loss, prior): Amounts) -> Row {
    let kind = LossKind {
        source: LossSource::Operations,
        active: part == Part::Iv,
    };
    let losses = |amount: Cents| {
        (amount != 0)
            .then_some((kind, amount))
            .into_iter()
            .collect::<Losses>()
    };
    Row {
        activity,
        part,
        income: BTreeMap::from([(LossSource::Operations, income)]),
        current: losses(loss),
        prior: losses(prior),
    }
}

fn form(rows: &[Amounts], status: FilingStatus, income: Cents) -> Form8582 {
    let rows = rows
        .iter()
        .enumerate()
        .map(|(index, amounts)| row(index, *amounts));
    limit::complete(rows.collect(), status, Some(income))
}

fn unallowed(form: &Form8582) -> Vec<Cents> {
    form.rows.iter().map(|row| row.unallowed).collect()
}

#[test]
fn publication_925_divides_a_disallowed_loss_in_proportion() {
    // Terry: activities A and B lose 9,000 and 16,000, and C earns 4,000.
    let rows = [
        (Part::V, 0, 900_000, 0),
        (Part::V, 0, 1_600_000, 0),
        (Part::V, 400_000, 0, 0),
    ];
    let form = form(&rows, FilingStatus::Single, 0);
    assert_eq!(unallowed(&form), [756_000, 1_344_000, 0]);
    assert_eq!(form.allowed(), 400_000);
}

#[test]
fn publication_925_phases_out_the_special_allowance() {
    // 120,000 of income leaves 15,000 of the allowance for a 31,000 loss.
    let rows = [(Part::Iv, 0, 3_100_000, 0)];
    let result = form(&rows, FilingStatus::Single, 12_000_000);
    assert_eq!(result.allowed(), 1_500_000);
    assert_eq!(unallowed(&result), [1_600_000]);

    // 70,000 of wages and 15,000 of passive income absorb a 26,000 loss.
    let rows = [(Part::Iv, 0, 2_600_000, 0), (Part::V, 1_500_000, 0, 0)];
    let result = form(&rows, FilingStatus::Single, 7_000_000);
    assert_eq!(
        result.special.map(|special| special.allowed),
        Some(1_100_000)
    );
    assert_eq!(unallowed(&result), [0, 0]);
}

#[test]
fn form_8582_line_4_is_the_smaller_loss() {
    let rows = [(Part::Iv, 0, 300_000, 0), (Part::V, 10_000, 0, 0)];
    let result = form(&rows, FilingStatus::MarriedJoint, 0);
    assert_eq!(result.special.map(|special| special.loss), Some(290_000));
}

#[test]
fn form_8582_part_ix_keeps_the_character_of_each_loss() {
    // Two kinds of loss, 1,000 carried and 3,000 current, share 3,130 of
    // unallowed loss. The other activity nets 1,100 against 230.
    let kind = |source| LossKind {
        source,
        active: false,
    };
    let rows = vec![
        Row {
            current: Losses::from([(kind(LossSource::PropertySale), 300_000)]),
            prior: Losses::from([(kind(LossSource::Operations), 100_000)]),
            ..row(0, (Part::V, 0, 0, 0))
        },
        Row {
            current: Losses::from([(kind(LossSource::PropertySale), 23_000)]),
            ..row(1, (Part::V, 110_000, 0, 0))
        },
    ];
    let form = limit::complete(rows, FilingStatus::Single, Some(0));
    assert_eq!(form.allowed(), 110_000);
    assert_eq!(
        form.rows[0].suspended,
        Losses::from([
            (kind(LossSource::Operations), 78_250),
            (kind(LossSource::PropertySale), 234_750),
        ])
    );
    assert!(form.rows[1].suspended.is_empty());
}

#[test]
fn the_allowance_follows_filing_status_and_income() {
    use FilingStatus::{MarriedJoint, MarriedSeparateApart, MarriedSeparateTogether, Single};
    for (status, income, allowed) in [
        (Single, 10_000_000, 2_500_000),
        (Single, 14_999_900, 50),
        (MarriedJoint, 15_000_000, 0),
        (MarriedJoint, 11_234_567, 1_882_717),
        (Single, -5_000_000, 2_500_000),
        (MarriedSeparateApart, 5_000_000, 1_250_000),
        (MarriedSeparateApart, 6_000_000, 750_000),
        (MarriedSeparateApart, 7_500_000, 0),
        (MarriedSeparateTogether, 0, 0),
    ] {
        let result = form(&[(Part::Iv, 0, 4_000_000, 0)], status, income);
        assert_eq!(result.allowed(), allowed, "{status:?} {income}");
    }
}

#[test]
fn every_cent_is_either_allowed_or_carried_forward() {
    let mut seed = 7_u32;
    let mut next = |limit: u32| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        Cents::from((seed >> 8) % limit)
    };
    for _ in 0..2_000 {
        let rows: Vec<Amounts> = (0..=next(5))
            .map(|_| {
                let part = if next(2) == 0 { Part::Iv } else { Part::V };
                let result = next(6_000_001) - 3_500_000;
                (
                    part,
                    result.max(0),
                    (-result).max(0),
                    next(3) * next(900_001),
                )
            })
            .collect();
        let income = next(20_000_000);
        let form = form(&rows, FilingStatus::Single, income);
        let gains: Cents = rows.iter().map(|row| row.1).sum();
        let special = form.special.map_or(0, |special| special.allowed);
        if form.combined() < 0 {
            assert_eq!(form.allowed(), gains + special);
        } else {
            assert_eq!(unallowed(&form).iter().sum::<Cents>(), 0);
        }
        for result in &form.rows {
            assert!((0..=result.row.overall_loss()).contains(&result.unallowed));
            assert_eq!(result.suspended.values().sum::<Cents>(), result.unallowed);
            assert!(result.suspended.values().all(|amount| *amount > 0));
        }
    }
}

/// Compute consecutive years from 2025 without a ledger.
fn years(setup: Value, facts: impl IntoIterator<Item = Value>) -> Vec<PassiveWorksheet> {
    let setup: PassiveSetup =
        serde_json::from_value(setup).unwrap_or_else(|error| panic!("{error}"));
    let books = Books {
        activity: Vec::new(),
        foreign: Vec::new(),
        assets: Vec::new(),
    };
    let mut carried = roll::opening(&setup);
    facts
        .into_iter()
        .map(|facts| {
            let facts: PassiveYearFacts =
                serde_json::from_value(facts).unwrap_or_else(|error| panic!("{error}"));
            assert!(facts.validate(&setup).is_ok());
            let roll = YearRoll::new(&setup, facts.year, Some(&facts), &books);
            let (worksheet, next) = roll
                .compute(&carried)
                .unwrap_or_else(|error| panic!("{error}"));
            carried = next;
            worksheet
        })
        .collect()
}

fn setup(activities: &Value) -> Value {
    json!({"first_year": 2025, "activities": activities})
}

fn amount(item: &str, amount: i64) -> Value {
    json!({"item": item, "amount_minor": amount, "note": "Example"})
}

/// A long-term rental with active participation and the given amounts.
fn rental(id: &str, adjustments: &[Value]) -> Value {
    json!({
        "activity": id, "participation": "active",
        "customer_use": {"kind": "long_term"}, "adjustments": adjustments
    })
}

fn facts(year: u16, income: i64, activities: &[Value]) -> Value {
    json!({
        "year": year, "filing_status": "single",
        "other_modified_agi_minor": income, "activities": activities
    })
}

fn with(mut value: Value, key: &str, field: Value) -> Value {
    value[key] = field;
    value
}

fn line(form: &FormSheet, number: &str) -> Option<i64> {
    form.lines
        .iter()
        .find(|line| line.line == number)
        .map(|line| line.amount_minor)
}

fn kinds(findings: &[PassiveFinding]) -> Vec<PassiveFindingKind> {
    findings.iter().map(|finding| finding.kind).collect()
}

#[test]
fn form_8582_instructions_report_a_sale_with_an_overall_gain() {
    // Example 1: a 15,525 gain covers a 2,800 loss and 12,650 carried.
    let house = json!([{
        "id": "house", "name": "House", "kind": "rental_real_estate",
        "suspended": [{"amount_minor": 1_265_000, "active_participation": true}]
    }]);
    let amounts = [
        amount("other_expenses", -280_000),
        amount("property_sale", 1_552_500),
    ];
    let sold = with(rental("house", &amounts), "entirely_disposed", json!(true));
    let sheets = years(setup(&house), [facts(2025, 20_000_000, &[sold])]);
    let form = &sheets[0].form_8582;
    assert_eq!(line(form, "1a"), Some(1_552_500));
    assert_eq!(line(form, "1b"), Some(280_000));
    assert_eq!(line(form, "1c"), Some(1_265_000));
    assert_eq!(line(form, "3"), Some(7_500));
    assert_eq!(sheets[0].activities[0].allowed_loss_minor, 1_545_000);
    assert_eq!(sheets[0].totals.net_after_limits_minor, 7_500);
}

#[test]
fn form_8582_instructions_release_losses_when_an_activity_is_sold() {
    // Example 2: a 2,000 gain less 3,330 current and 1,115 carried losses.
    let partnership = json!([{
        "id": "wells", "name": "Oil and gas partnership", "kind": "business",
        "suspended": [{"amount_minor": 111_500, "active_participation": false}]
    }]);
    let sold = json!({
        "activity": "wells", "participation": "none", "entirely_disposed": true,
        "adjustments": [amount("other_expenses", -333_000), amount("property_sale", 200_000)]
    });
    let sheets = years(setup(&partnership), [facts(2025, 20_000_000, &[sold])]);
    assert_eq!(sheets[0].form_8582.activities.len(), 0);
    assert_eq!(sheets[0].activities[0].allowed_loss_minor, 444_500);
    assert_eq!(sheets[0].totals.net_after_limits_minor, -244_500);
    assert_eq!(sheets[0].totals.suspended_minor, 0);
}

#[test]
fn a_released_loss_lowers_the_income_that_limits_other_rentals() {
    let houses = json!([
        {"id": "kept", "name": "Kept", "kind": "rental_real_estate"},
        {"id": "sold", "name": "Sold", "kind": "rental_real_estate"}
    ]);
    let kept = rental("kept", &[amount("repairs", -3_000_000)]);
    let sold = rental("sold", &[amount("property_sale", -1_000_000)]);
    let sold = with(sold, "entirely_disposed", json!(true));
    let sheets = years(setup(&houses), [facts(2026, 13_000_000, &[kept, sold])]);
    // 130,000 less the 10,000 released loss leaves a 15,000 allowance.
    assert_eq!(line(&sheets[0].form_8582, "6"), Some(12_000_000));
    assert_eq!(sheets[0].totals.net_after_limits_minor, -2_500_000);
    assert_eq!(sheets[0].totals.suspended_minor, 1_500_000);
}

#[test]
fn suspended_losses_offset_later_income() {
    let houses = json!([{"id": "a", "name": "A", "kind": "rental_real_estate"}]);
    let sheets = years(
        setup(&houses),
        [
            facts(
                2025,
                16_000_000,
                &[rental("a", &[amount("repairs", -900_000)])],
            ),
            facts(
                2026,
                16_000_000,
                &[rental("a", &[amount("rents", 400_000)])],
            ),
        ],
    );
    assert_eq!(sheets[0].totals.net_after_limits_minor, 0);
    assert_eq!(sheets[0].totals.suspended_minor, 900_000);
    let next = &sheets[1].activities[0];
    assert_eq!(next.carried_in_minor, 900_000);
    assert_eq!(next.allowed_loss_minor, 400_000);
    assert_eq!(next.net_after_limits_minor, 0);
    assert_eq!(next.suspended_minor, 500_000);
    assert!(next.suspended[0].active_participation);
}

#[test]
fn short_stays_lose_the_allowance_unless_the_owner_materially_participates() {
    let cabin = json!([{"id": "cabin", "name": "Cabin", "kind": "rental_real_estate"}]);
    let run = |days: u32, services: &str, participation: &str| {
        let use_ = json!({"kind": "stays", "days": days, "stays": 20, "services": services});
        let cabin_facts = rental("cabin", &[amount("repairs", -500_000)]);
        let cabin_facts = with(cabin_facts, "customer_use", use_);
        let cabin_facts = with(cabin_facts, "participation", json!(participation));
        years(setup(&cabin), [facts(2025, 9_000_000, &[cabin_facts])]).remove(0)
    };
    for (days, services, participation, treatment, suspended) in [
        (140, "ordinary", "active", Treatment::Passive, 500_000),
        (
            140,
            "ordinary",
            "material",
            Treatment::MaterialParticipation,
            0,
        ),
        (141, "ordinary", "active", Treatment::ActiveRental, 0),
        (141, "ordinary", "material", Treatment::ActiveRental, 0),
        (141, "ordinary", "none", Treatment::Passive, 500_000),
        (600, "significant", "active", Treatment::Passive, 500_000),
        (601, "significant", "active", Treatment::ActiveRental, 0),
        (900, "extraordinary", "active", Treatment::Passive, 500_000),
    ] {
        let sheet = run(days, services, participation);
        assert_eq!(
            sheet.activities[0].treatment, treatment,
            "{days} {services}"
        );
        assert_eq!(sheet.totals.suspended_minor, suspended, "{days} {services}");
    }
}

#[test]
fn a_loss_without_active_participation_never_gets_the_allowance() {
    let house = json!([{"id": "a", "name": "A", "kind": "rental_real_estate"}]);
    let idle = with(
        rental("a", &[amount("repairs", -300_000)]),
        "participation",
        json!("none"),
    );
    let sheets = years(
        setup(&house),
        [
            facts(2025, 5_000_000, &[idle]),
            facts(
                2026,
                5_000_000,
                &[rental("a", &[amount("repairs", -100_000)])],
            ),
        ],
    );
    let form = &sheets[1].form_8582;
    assert_eq!(line(form, "1b"), Some(100_000));
    assert_eq!(line(form, "2c"), Some(300_000));
    assert_eq!(sheets[1].totals.net_after_limits_minor, -100_000);
    assert_eq!(sheets[1].totals.suspended_minor, 300_000);
}

#[test]
fn real_estate_professionals_deduct_losses_in_full() {
    let house = json!([{
        "id": "a", "name": "A", "kind": "rental_real_estate",
        "suspended": [{"amount_minor": 200_000, "active_participation": true}]
    }]);
    let run = |amounts: &[Value]| {
        let house_facts = with(rental("a", amounts), "participation", json!("material"));
        let year = facts(2025, 30_000_000, &[house_facts]);
        let year = with(year, "real_estate_professional", json!(true));
        years(setup(&house), [year]).remove(0)
    };
    let loss = run(&[amount("repairs", -700_000)]);
    assert_eq!(
        loss.activities[0].treatment,
        Treatment::RealEstateProfessional
    );
    assert_eq!(loss.totals.net_after_limits_minor, -700_000);
    // The earlier passive loss still waits for income.
    assert_eq!(loss.totals.suspended_minor, 200_000);
    let income = run(&[amount("rents", 150_000)]);
    assert_eq!(income.totals.net_after_limits_minor, 0);
    assert_eq!(income.totals.suspended_minor, 50_000);
}

#[test]
fn recharacterized_income_cannot_absorb_other_passive_losses() {
    let activities = json!([
        {"id": "office", "name": "Office let to own firm", "kind": "rental_real_estate"},
        {"id": "house", "name": "House", "kind": "rental_real_estate"}
    ]);
    let office = with(
        rental("office", &[amount("rents", 1_000_000)]),
        "nonpassive_income_reason",
        json!("Rented to a business the owner runs"),
    );
    let house = rental("house", &[amount("repairs", -800_000)]);
    let sheets = years(
        setup(&activities),
        [facts(2025, 20_000_000, &[office, house])],
    );
    assert_eq!(sheets[0].totals.net_after_limits_minor, 1_000_000);
    assert_eq!(sheets[0].totals.suspended_minor, 800_000);
}

#[test]
fn a_home_deducts_costs_only_up_to_its_rent() {
    let cabin = json!([{
        "id": "cabin", "name": "Cabin", "kind": "rental_real_estate",
        "home_carryover": {"operating_minor": 20_000}
    }]);
    let days = |rented: u16, personal: u16| {
        let amounts = [
            amount("rents", 1_000_000),
            amount("taxes", -300_000),
            amount("repairs", -400_000),
            amount("depreciation", -500_000),
        ];
        let days = json!({"rented": rented, "personal": personal});
        with(rental("cabin", &amounts), "dwelling_days", days)
    };
    let later = rental("cabin", &[amount("rents", 100_000)]);
    let sheets = years(
        setup(&cabin),
        [facts(2025, 0, &[days(100, 30)]), facts(2026, 0, &[later])],
    );
    let cabin_sheet = &sheets[0].activities[0];
    assert_eq!(cabin_sheet.treatment, Treatment::HomeUse);
    assert_eq!(cabin_sheet.net_after_limits_minor, 0);
    assert_eq!(cabin_sheet.suspended_minor, 0);
    // 7,000 of costs and 200 carried leave 2,800 for 5,000 of depreciation.
    assert_eq!(
        cabin_sheet.home_carryover,
        Some(HomeCarryover {
            operating_minor: 0,
            depreciation_minor: 220_000
        })
    );
    assert_eq!(kinds(&sheets[0].notices), [PassiveFindingKind::HomeUse]);
    // The carryover stays limited to rent in a year without personal use.
    let later = &sheets[1].activities[0];
    assert_eq!(later.home_carryover_used_minor, 100_000);
    assert_eq!(later.net_before_limits_minor, 0);
}

#[test]
fn a_home_rented_under_15_days_reports_only_its_sale() {
    let cabin = json!([{"id": "cabin", "name": "Cabin", "kind": "rental_real_estate"}]);
    let amounts = [
        amount("rents", 300_000),
        amount("taxes", -200_000),
        amount("depreciation", -100_000),
        amount("property_sale", 5_000_000),
    ];
    let run = |rented: u16| {
        let days = json!({"rented": rented, "personal": 100});
        let cabin_facts = with(rental("cabin", &amounts), "dwelling_days", days);
        let sold = with(cabin_facts, "entirely_disposed", json!(true));
        years(setup(&cabin), [facts(2025, 5_000_000, &[sold])]).remove(0)
    };
    let sheet = run(14);
    assert!(sheet.complete);
    assert_eq!(sheet.activities[0].treatment, Treatment::Unreported);
    assert_eq!(kinds(&sheet.notices), [PassiveFindingKind::Unreported]);
    assert_eq!(sheet.activities[0].operations_minor, 0);
    assert_eq!(sheet.activities[0].property_sale_minor, 5_000_000);
    assert_eq!(sheet.totals.net_before_limits_minor, 5_000_000);
    assert_eq!(sheet.totals.net_after_limits_minor, 5_000_000);
    // One more rented day reports the rental as well.
    let sheet = run(15);
    assert_eq!(sheet.activities[0].treatment, Treatment::HomeUse);
    assert_eq!(sheet.totals.net_after_limits_minor, 5_000_000);
    assert_eq!(sheet.activities[0].items[0].deductible_minor, 300_000);
}

#[test]
fn a_dwelling_cannot_be_used_for_more_days_than_the_year_has() {
    let house = json!([{"id": "a", "name": "A", "kind": "rental_real_estate"}]);
    let setup: PassiveSetup =
        serde_json::from_value(setup(&house)).unwrap_or_else(|error| panic!("{error}"));
    for (rented, personal, accepted) in [(300, 65, true), (300, 66, false), (0, 366, false)] {
        let days = json!({"rented": rented, "personal": personal});
        let year = facts(2025, 0, &[with(rental("a", &[]), "dwelling_days", days)]);
        let year: PassiveYearFacts =
            serde_json::from_value(year).unwrap_or_else(|error| panic!("{error}"));
        let checked = year.validate(&setup);
        assert_eq!(
            checked.is_ok(),
            accepted,
            "{rented} {personal}: {checked:?}"
        );
    }
}

#[test]
fn personal_days_decide_whether_a_dwelling_is_a_home() {
    let days = |rented, personal| DwellingDays {
        rented,
        personal,
        itemized_minor: None,
    };
    assert!(!days(100, 14).is_home());
    assert!(days(100, 15).is_home());
    assert!(!days(200, 20).is_home());
    assert!(days(200, 21).is_home());
}

#[test]
fn missing_facts_leave_the_worksheet_incomplete() {
    let house = json!([
        {"id": "a", "name": "A", "kind": "rental_real_estate"},
        {"id": "b", "name": "B", "kind": "rental_real_estate",
         "suspended": [{"amount_minor": 1_000, "active_participation": true}]}
    ]);
    let year = json!({
        "year": 2025, "filing_status": "married_joint",
        "activities": [{"activity": "a", "participation": "active",
                        "adjustments": [amount("repairs", -300_000)]}]
    });
    let sheets = years(setup(&house), [year]);
    assert!(!sheets[0].complete);
    assert_eq!(
        kinds(&sheets[0].unresolved),
        [
            PassiveFindingKind::CustomerUseMissing,
            PassiveFindingKind::ActivityFactsMissing,
            PassiveFindingKind::ModifiedAgiMissing,
        ]
    );
}
