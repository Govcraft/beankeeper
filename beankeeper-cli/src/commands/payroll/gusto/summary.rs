//! Adapter for Gusto's annual payroll summary, which has no per-run amounts.
//!
//! The export has to say how the annual totals divide. Either every total is an
//! exact multiple of the run count, or each run's own totals are listed and must
//! add up to the annual figures. No remainder is ever assigned to a run.

use std::num::NonZeroU32;

use beankeeper::types::Currency;
use chrono::{Datelike, NaiveDate};
use serde::Deserialize;

use super::{WageTotals, add, minor};
use crate::{
    error::CliError,
    payroll::{AnnualShare, FinalizedRun, PayPeriod, PayrollError, ProviderKey, RunKey, RunKind},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::commands::payroll) struct AnnualSummary {
    organization: ProviderKey,
    year: i32,
    revision: NonZeroU32,
    totals: SummaryTotals,
    split: Split,
}

/// The caller's explicit division of the annual totals into pay runs.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Split {
    Equal(Vec<ScheduledRun>),
    Listed(Vec<ListedRun>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduledRun {
    run_id: ProviderKey,
    period: PayPeriod,
    check_date: NaiveDate,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListedRun {
    run_id: ProviderKey,
    period: PayPeriod,
    check_date: NaiveDate,
    totals: SummaryTotals,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SummaryTotals {
    gross_pay: String,
    net_pay: String,
    employee_taxes: String,
    employer_taxes: String,
    employee_benefits_deductions: String,
}

impl From<ListedRun> for ScheduledRun {
    fn from(run: ListedRun) -> Self {
        Self {
            run_id: run.run_id,
            period: run.period,
            check_date: run.check_date,
        }
    }
}

impl TryFrom<&SummaryTotals> for WageTotals {
    type Error = CliError;

    fn try_from(totals: &SummaryTotals) -> Result<Self, Self::Error> {
        Ok(Self {
            gross_pay: minor(&totals.gross_pay)?,
            net_pay: minor(&totals.net_pay)?,
            employee_taxes: minor(&totals.employee_taxes)?,
            employer_taxes: minor(&totals.employer_taxes)?,
            employee_benefits_deductions: minor(&totals.employee_benefits_deductions)?,
        })
    }
}

impl WageTotals {
    const fn fields(self) -> [(&'static str, i64); 5] {
        [
            ("gross_pay", self.gross_pay),
            ("net_pay", self.net_pay),
            ("employee_taxes", self.employee_taxes),
            ("employer_taxes", self.employer_taxes),
            (
                "employee_benefits_deductions",
                self.employee_benefits_deductions,
            ),
        ]
    }

    fn require_balanced(self) -> Result<(), CliError> {
        let paid = add(
            add(self.net_pay, self.employee_taxes)?,
            self.employee_benefits_deductions,
        )?;
        if self.gross_pay != paid {
            return Err(CliError::Validation(format!(
                "Gusto annual gross pay is {} cents, but net pay, employee taxes and benefit deductions total {paid}",
                self.gross_pay
            )));
        }
        Ok(())
    }

    /// Divide every total by the run count, refusing any remainder.
    fn equal_share(self, runs: usize) -> Result<Self, CliError> {
        let divisor = i64::try_from(runs)
            .map_err(|_| CliError::Validation("Gusto annual summary lists too many runs".into()))?;
        let share = |field: &str, amount: i64| match amount.checked_rem(divisor) {
            Some(0) => Ok(amount / divisor),
            Some(_) => Err(CliError::Validation(format!(
                "Gusto annual {field} of {amount} cents does not divide equally into {runs} runs; list each run's totals under split.listed"
            ))),
            None => Err(PayrollError::EmptyBatch.into()),
        };
        Ok(Self {
            gross_pay: share("gross_pay", self.gross_pay)?,
            net_pay: share("net_pay", self.net_pay)?,
            employee_taxes: share("employee_taxes", self.employee_taxes)?,
            employer_taxes: share("employer_taxes", self.employer_taxes)?,
            employee_benefits_deductions: share(
                "employee_benefits_deductions",
                self.employee_benefits_deductions,
            )?,
        })
    }

    fn require_sum_of(self, runs: &[Self]) -> Result<(), CliError> {
        for (index, (field, annual)) in self.fields().into_iter().enumerate() {
            let listed = runs
                .iter()
                .try_fold(0, |total, run| add(total, run.fields()[index].1))?;
            if listed != annual {
                return Err(CliError::Validation(format!(
                    "listed runs total {listed} cents of {field}, but the Gusto annual summary has {annual}"
                )));
            }
        }
        Ok(())
    }
}

impl TryFrom<AnnualSummary> for Vec<FinalizedRun> {
    type Error = CliError;

    fn try_from(summary: AnnualSummary) -> Result<Self, Self::Error> {
        let AnnualSummary {
            organization,
            year,
            revision,
            totals,
            split,
        } = summary;
        let annual = WageTotals::try_from(&totals)?;
        annual.require_balanced()?;
        let (schedule, amounts, share) = match split {
            Split::Equal(schedule) => {
                let runs = schedule.len();
                let amounts = vec![annual.equal_share(runs)?; runs];
                (schedule, amounts, Some(AnnualShare { year, runs }))
            }
            Split::Listed(listed) => {
                let amounts = listed
                    .iter()
                    .map(|run| WageTotals::try_from(&run.totals))
                    .collect::<Result<Vec<_>, _>>()?;
                annual.require_sum_of(&amounts)?;
                let schedule = listed.into_iter().map(Into::into).collect();
                (schedule, amounts, None)
            }
        };
        schedule
            .into_iter()
            .zip(amounts)
            .map(|(run, wages)| {
                if run.check_date.year() != year {
                    return Err(CliError::Validation(format!(
                        "payroll run {} has check date {}, outside summary year {year}",
                        run.run_id, run.check_date
                    )));
                }
                Ok(FinalizedRun {
                    key: RunKey {
                        provider: "gusto".parse()?,
                        organization: organization.clone(),
                        run: run.run_id,
                    },
                    revision,
                    kind: RunKind::Regular,
                    period: run.period,
                    pay_date: run.check_date,
                    currency: Currency::USD,
                    total_minor: wages.control_total()?,
                    components: wages.components()?,
                    reverses: None,
                    share,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn totals(gross: &str, net: &str, withheld: &str, employer: &str, deductions: &str) -> Value {
        json!({
            "gross_pay": gross, "net_pay": net, "employee_taxes": withheld,
            "employer_taxes": employer, "employee_benefits_deductions": deductions
        })
    }

    fn scheduled(run: &str, month: &str) -> Value {
        json!({
            "run_id": run,
            "period": {"start": format!("2025-{month}-01"), "end": format!("2025-{month}-15")},
            "check_date": format!("2025-{month}-15")
        })
    }

    fn convert(totals: &Value, split: &Value) -> Result<Vec<FinalizedRun>, CliError> {
        let summary: AnnualSummary = serde_json::from_value(json!({
            "organization": "example-company", "year": 2025, "revision": 1,
            "totals": totals, "split": split
        }))
        .map_err(|error| CliError::General(error.to_string()))?;
        summary.try_into()
    }

    fn refusal(totals: &Value, split: &Value) -> Result<String, Box<dyn std::error::Error>> {
        match convert(totals, split) {
            Ok(_) => Err("summary was accepted".into()),
            Err(error) => Ok(error.to_string()),
        }
    }

    #[test]
    fn equal_split_divides_every_total_exactly_and_marks_the_share() -> TestResult {
        let runs = convert(
            &totals("200.00", "140.00", "40.00", "15.00", "20.00"),
            &json!({"equal": [scheduled("a", "01"), scheduled("b", "02")]}),
        )?;
        assert_eq!(runs.len(), 2);
        for run in runs {
            assert_eq!(run.total_minor.minor_units(), 10_750);
            assert_eq!(
                run.share,
                Some(AnnualShare {
                    year: 2025,
                    runs: 2
                })
            );
        }
        Ok(())
    }

    #[test]
    fn equal_split_refuses_a_remainder_and_an_empty_schedule() -> TestResult {
        let uneven = totals("200.01", "140.01", "40.00", "15.00", "20.00");
        let split = json!({"equal": [scheduled("a", "01"), scheduled("b", "02")]});
        assert!(refusal(&uneven, &split)?.contains("gross_pay of 20001 cents"));
        assert!(refusal(&uneven, &json!({"equal": []}))?.contains("at least one run"));
        Ok(())
    }

    #[test]
    fn listed_runs_must_add_up_to_the_annual_totals() -> TestResult {
        let annual = totals("200.01", "140.01", "40.00", "15.00", "20.00");
        let listed = |net: &str, withheld: &str| {
            let mut first = scheduled("a", "01");
            first["totals"] = totals("100.00", "70.00", "20.00", "7.50", "10.00");
            let mut second = scheduled("b", "02");
            second["totals"] = totals("100.01", net, withheld, "7.50", "10.00");
            json!({"listed": [first, second]})
        };
        let runs = convert(&annual, &listed("70.01", "20.00"))?;
        assert!(runs.iter().all(|run| run.share.is_none()));
        assert_eq!(runs[1].total_minor.minor_units(), 10_751);
        assert!(refusal(&annual, &listed("70.00", "20.01"))?.contains("14000 cents of net_pay"));
        Ok(())
    }

    #[test]
    fn summary_refuses_unbalanced_totals_and_checks_from_another_year() -> TestResult {
        let split = json!({"equal": [scheduled("a", "01")]});
        assert!(
            refusal(
                &totals("200.00", "140.00", "40.00", "15.00", "0.00"),
                &split
            )?
            .contains("total 18000")
        );
        let mut late = scheduled("a", "01");
        late["check_date"] = json!("2026-01-02");
        assert!(
            refusal(
                &totals("200.00", "140.00", "40.00", "15.00", "20.00"),
                &json!({"equal": [late]})
            )?
            .contains("outside summary year 2025")
        );
        Ok(())
    }
}
