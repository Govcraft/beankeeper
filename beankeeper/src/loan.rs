//! Pure loan schedules in integer minor currency units.
//!
//! Rates are nominal annual percentages divided by twelve. The annuity payment
//! is calculated as an exact rational using arbitrary-size integers, then rounded
//! half up. Monthly interest uses the same rounding. The last payment absorbs
//! the remainder; small loans can pay off early. A lender's own fixed payment can
//! replace the annuity payment, and a lender's printed schedule can be checked and
//! used as is. No ledger state is involved, so callers must supply the original
//! terms or the lender's rows for each calculation.

use std::{fmt, str::FromStr};

use chrono::NaiveDate;
use num_bigint::BigUint;

use crate::types::Amount;

const RATE_SCALE: u32 = 10_000;
const MONTHLY_DENOMINATOR: u32 = 1_200 * RATE_SCALE;

/// An invalid loan input or an amount outside the supported integer range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoanError {
    /// Principal must be positive.
    InvalidPrincipal,
    /// Rate must be a plain percentage from 0 to 100, with at most four decimals.
    InvalidRate,
    /// Term must be between one and 1,200 months inclusive.
    InvalidTerm,
    /// A fixed payment must be positive and cover each month's interest.
    InvalidPayment,
    /// A fixed payment does not repay the principal within 1,200 months.
    NotRepaid,
    /// A lender's schedule has no payments.
    EmptySchedule,
    /// A lender's payment is not positive, or one of its parts is negative.
    InvalidLenderPayment {
        /// One-based payment number.
        number: u32,
    },
    /// A lender's principal and interest do not add up to the payment.
    UnbalancedPayment {
        /// One-based payment number.
        number: u32,
    },
    /// A lender's balance is not the previous balance less principal.
    BalanceMismatch {
        /// One-based payment number.
        number: u32,
    },
    /// A lender's payment is due before the payment above it.
    OutOfOrder {
        /// One-based payment number.
        number: u32,
    },
    /// A payment or total exceeds the `i128` minor-unit amount range.
    Overflow,
}

impl fmt::Display for LoanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidLenderPayment { number } => {
                return write!(
                    f,
                    "payment {number} must be positive, with no negative principal, interest or balance"
                );
            }
            Self::UnbalancedPayment { number } => {
                return write!(
                    f,
                    "payment {number}: principal and interest do not add up to the payment"
                );
            }
            Self::BalanceMismatch { number } => {
                return write!(
                    f,
                    "payment {number}: balance is not the previous balance less principal"
                );
            }
            Self::OutOfOrder { number } => {
                return write!(f, "payment {number} is due before the previous payment");
            }
            Self::InvalidPrincipal => "loan principal must be positive",
            Self::InvalidRate => {
                "annual rate must be from 0 to 100 percent with at most four decimal places"
            }
            Self::InvalidTerm => "loan term must be from 1 to 1200 months",
            Self::InvalidPayment => {
                "fixed loan payment must be positive and cover each month's interest"
            }
            Self::NotRepaid => "fixed loan payment does not repay the loan within 1200 months",
            Self::EmptySchedule => "lender schedule has no payments",
            Self::Overflow => "loan payment or total exceeds the supported amount range",
        })
    }
}

impl std::error::Error for LoanError {}

/// A nominal annual interest rate in ten-thousandths of a percentage point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnnualRate(u32);

impl AnnualRate {
    /// Construct a rate from units of 0.0001 percent (65,000 means 6.5%).
    ///
    /// # Errors
    /// Rejects rates above 100 percent.
    pub fn new(units: u32) -> Result<Self, LoanError> {
        if units > 100 * RATE_SCALE {
            return Err(LoanError::InvalidRate);
        }
        Ok(Self(units))
    }
}

impl FromStr for AnnualRate {
    type Err = LoanError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
        if whole.is_empty()
            || !whole.bytes().all(|b| b.is_ascii_digit())
            || !fraction.bytes().all(|b| b.is_ascii_digit())
            || fraction.len() > 4
            || (value.contains('.') && fraction.is_empty())
        {
            return Err(LoanError::InvalidRate);
        }
        let whole: u32 = whole.parse().map_err(|_| LoanError::InvalidRate)?;
        let fraction: u32 = format!("{fraction:0<4}")
            .parse()
            .map_err(|_| LoanError::InvalidRate)?;
        let units = whole
            .checked_mul(RATE_SCALE)
            .and_then(|whole| whole.checked_add(fraction))
            .ok_or(LoanError::InvalidRate)?;
        Self::new(units)
    }
}

impl fmt::Display for AnnualRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:04}", self.0 / RATE_SCALE, self.0 % RATE_SCALE)
    }
}

/// The number of monthly payments, from one through 1,200.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoanTerm(u32);

impl LoanTerm {
    const MAX: Self = Self(1_200);

    /// Validate a term in months.
    ///
    /// # Errors
    /// Rejects zero or more than 1,200 months.
    pub fn new(months: u32) -> Result<Self, LoanError> {
        if !(1..=Self::MAX.0).contains(&months) {
            return Err(LoanError::InvalidTerm);
        }
        Ok(Self(months))
    }

    /// Find how many fixed monthly payments repay a loan.
    ///
    /// # Errors
    /// Rejects nonpositive principal, a payment below the first month's interest,
    /// and a payment that leaves a balance after 1,200 months.
    pub fn to_repay(
        principal: Amount,
        annual_rate: AnnualRate,
        payment: Amount,
    ) -> Result<Self, LoanError> {
        let payments = LoanTerms::new(principal, annual_rate, Self::MAX)?
            .schedule_with_payment(payment)?
            .payments;
        match payments.last() {
            Some(last) if last.payment <= payment => Self::new(last.number),
            _ => Err(LoanError::NotRepaid),
        }
    }

    /// Return the term in months.
    #[must_use]
    pub const fn months(self) -> u32 {
        self.0
    }
}

/// Original loan terms. Amounts are currency-neutral integer minor units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoanTerms {
    principal: Amount,
    annual_rate: AnnualRate,
    term: LoanTerm,
}

impl LoanTerms {
    /// Construct original loan terms.
    ///
    /// # Errors
    /// Rejects nonpositive principal.
    pub fn new(
        principal: Amount,
        annual_rate: AnnualRate,
        term: LoanTerm,
    ) -> Result<Self, LoanError> {
        if !principal.is_positive() {
            return Err(LoanError::InvalidPrincipal);
        }
        Ok(Self {
            principal,
            annual_rate,
            term,
        })
    }

    /// Calculate an amortization schedule without changing any ledger state.
    ///
    /// # Errors
    /// Returns [`LoanError::Overflow`] if a payment or total exceeds `i128`.
    pub fn schedule(self) -> Result<AmortizationSchedule, LoanError> {
        self.amortize(self.regular_payment()?)
    }

    /// Calculate a schedule from the lender's fixed payment instead of the
    /// annuity payment. The last payment of the term still clears the balance,
    /// so it can be smaller or larger than the others.
    ///
    /// # Errors
    /// Returns [`LoanError::InvalidPayment`] if the payment is not positive or
    /// does not cover a month's interest, and [`LoanError::Overflow`] if a payment
    /// or total exceeds `i128`.
    pub fn schedule_with_payment(self, payment: Amount) -> Result<AmortizationSchedule, LoanError> {
        if !payment.is_positive() {
            return Err(LoanError::InvalidPayment);
        }
        self.amortize(payment)
    }

    fn amortize(self, regular_payment: Amount) -> Result<AmortizationSchedule, LoanError> {
        let mut balance = self.principal;
        let mut total_interest = Amount::ZERO;
        let mut payments = Vec::new();
        for number in 1..=self.term.0 {
            let interest = rounded_ratio(
                big_amount(balance)? * self.annual_rate.0,
                &BigUint::from(MONTHLY_DENOMINATOR),
            )?;
            let payoff = balance.checked_add(interest).ok_or(LoanError::Overflow)?;
            let payment = if number == self.term.0 {
                payoff
            } else if regular_payment < interest {
                return Err(LoanError::InvalidPayment);
            } else {
                regular_payment.min(payoff)
            };
            let principal = payment.checked_sub(interest).ok_or(LoanError::Overflow)?;
            balance = balance.checked_sub(principal).ok_or(LoanError::Overflow)?;
            total_interest = total_interest
                .checked_add(interest)
                .ok_or(LoanError::Overflow)?;
            payments.push(LoanPayment {
                number,
                due_on: None,
                payment,
                principal,
                interest,
                balance,
            });
            if balance.is_zero() {
                break;
            }
        }
        let total_paid = self
            .principal
            .checked_add(total_interest)
            .ok_or(LoanError::Overflow)?;
        Ok(AmortizationSchedule {
            regular_payment,
            total_interest,
            total_paid,
            payments,
        })
    }

    fn regular_payment(self) -> Result<Amount, LoanError> {
        let principal = big_amount(self.principal)?;
        let rounded = if self.annual_rate.0 == 0 {
            rounded_ratio(principal, &BigUint::from(self.term.0))?
        } else {
            // P*r*(1+r)^n / ((1+r)^n - 1), with r = rate/denominator.
            let base = BigUint::from(MONTHLY_DENOMINATOR);
            let growth = BigUint::from(MONTHLY_DENOMINATOR + self.annual_rate.0).pow(self.term.0);
            let numerator = principal * self.annual_rate.0 * &growth;
            let denominator = &base * (growth - base.pow(self.term.0));
            rounded_ratio(numerator, &denominator)?
        };
        Ok(rounded.max(Amount::new(1)))
    }
}

fn big_amount(amount: Amount) -> Result<BigUint, LoanError> {
    u128::try_from(amount.minor_units())
        .map(BigUint::from)
        .map_err(|_| LoanError::Overflow)
}

fn rounded_ratio(numerator: BigUint, denominator: &BigUint) -> Result<Amount, LoanError> {
    let rounded = (numerator + denominator / 2_u32) / denominator;
    i128::try_from(rounded)
        .map(Amount::new)
        .map_err(|_| LoanError::Overflow)
}

/// One monthly payment, with all monetary fields in minor units.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LoanPayment {
    /// One-based payment number.
    pub number: u32,
    /// Due date printed by the lender. Calculated schedules have none.
    pub due_on: Option<NaiveDate>,
    /// Total payment, equal to principal plus interest.
    pub payment: Amount,
    /// Reduction in the liability balance.
    pub principal: Amount,
    /// Interest expense for this month.
    pub interest: Amount,
    /// Remaining principal after payment.
    pub balance: Amount,
}

/// One row of a lender's schedule, with all monetary fields in minor units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LenderPayment {
    /// Date the payment is due.
    pub due_on: NaiveDate,
    /// Total payment.
    pub payment: Amount,
    /// Part of the payment that reduces the balance.
    pub principal: Amount,
    /// Part of the payment that is interest.
    pub interest: Amount,
    /// Remaining principal after payment.
    pub balance: Amount,
}

/// Payments in order, with their totals.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AmortizationSchedule {
    /// Rounded annuity payment with a minimum of one minor unit, the supplied
    /// fixed payment, or the first payment of a lender's schedule.
    pub regular_payment: Amount,
    /// Sum of the interest in every payment.
    pub total_interest: Amount,
    /// Sum of every payment.
    pub total_paid: Amount,
    /// Payments through payoff, at most the requested term. A lender's schedule
    /// can end before payoff.
    pub payments: Vec<LoanPayment>,
}

impl AmortizationSchedule {
    /// Check a lender's schedule and keep its amounts exactly as printed.
    ///
    /// # Errors
    /// Rejects an empty schedule or more than 1,200 payments, and names the first
    /// payment that is not positive, does not split into principal and interest,
    /// does not follow from the previous balance, or is out of date order.
    /// Returns [`LoanError::Overflow`] if a total exceeds `i128`.
    pub fn from_lender(rows: &[LenderPayment]) -> Result<Self, LoanError> {
        let first = rows.first().ok_or(LoanError::EmptySchedule)?;
        let mut previous_balance = first
            .balance
            .checked_add(first.principal)
            .ok_or(LoanError::Overflow)?;
        let mut previous_due = first.due_on;
        let mut total_interest = Amount::ZERO;
        let mut total_paid = Amount::ZERO;
        let mut payments = Vec::with_capacity(rows.len());
        for (number, row) in (1..).zip(rows) {
            LoanTerm::new(number)?;
            row.check(number, previous_balance, previous_due)?;
            previous_balance = row.balance;
            previous_due = row.due_on;
            total_interest = total_interest
                .checked_add(row.interest)
                .ok_or(LoanError::Overflow)?;
            total_paid = total_paid
                .checked_add(row.payment)
                .ok_or(LoanError::Overflow)?;
            payments.push(LoanPayment {
                number,
                due_on: Some(row.due_on),
                payment: row.payment,
                principal: row.principal,
                interest: row.interest,
                balance: row.balance,
            });
        }
        Ok(Self {
            regular_payment: first.payment,
            total_interest,
            total_paid,
            payments,
        })
    }
}

impl LenderPayment {
    fn check(
        &self,
        number: u32,
        previous_balance: Amount,
        previous_due: NaiveDate,
    ) -> Result<(), LoanError> {
        if !self.payment.is_positive()
            || self.principal.is_negative()
            || self.interest.is_negative()
            || self.balance.is_negative()
        {
            return Err(LoanError::InvalidLenderPayment { number });
        }
        if self.principal.checked_add(self.interest) != Some(self.payment) {
            return Err(LoanError::UnbalancedPayment { number });
        }
        if previous_balance.checked_sub(self.principal) != Some(self.balance) {
            return Err(LoanError::BalanceMismatch { number });
        }
        if self.due_on < previous_due {
            return Err(LoanError::OutOfOrder { number });
        }
        Ok(())
    }
}
