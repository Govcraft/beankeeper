//! Proves that the rows, their signs, and their account are right.
//!
//! Adding up to the closing balance is not enough, because two errors can
//! cancel out. Whatever the balances cannot settle must be settled by
//! something else the statement prints, or the statement is refused.

use std::{
    collections::{BTreeSet, HashSet},
    ops::Range,
};

use beankeeper::types::{Currency, Money};

use super::{
    BalanceStatus, OtherAccount, PdfStatement, PdfStatementError, ReadOptions, StatementCheck,
    StatementRow, UnreadLine,
    amounts::{Mark, PrintedAmount},
    explain,
    layout::{BalanceKind, Flow, OwedSign},
    reader::{Movement, PrintedBalance, ReadRow, Reading, Scope, SectionTitle},
};
use crate::output::amounts::format_minor_grouped;

/// Sums of row groups to compare before the statement counts as too divided to
/// prove.
const MOST_SUMS: usize = 100_000;

/// The rows of one account and the balances printed for it.
struct Selected {
    rows: Vec<ReadRow>,
    unread: Vec<UnreadLine>,
    /// Opening and closing balances with the number of selected rows before each.
    balances: Vec<(BalanceKind, PrintedAmount, usize)>,
    /// Signs that the balance is owed, and whether the account's kind says so.
    owed: (Vec<OwedSign>, Option<bool>),
    /// Every balance found is a total over accounts.
    only_totals: bool,
    account: Option<String>,
    others: Vec<OtherAccount>,
}

/// What decided a row's direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Basis {
    /// A column or a CR or DR mark.
    Printed,
    /// Only the title above it.
    Section,
    /// Its sign, and what a positive amount means.
    Sign,
}

impl Reading {
    /// Pick one account's rows and check them against everything printed.
    ///
    /// # Errors
    ///
    /// Returns [`PdfStatementError`] when the account is not certain or two
    /// rows have the same reference.
    pub(super) fn settle(
        mut self,
        options: &ReadOptions<'_>,
        owed: bool,
    ) -> Result<PdfStatement, PdfStatementError> {
        let signs = Signs::of(&self.rows, &self.sections, options);
        let amounts = self
            .rows
            .iter()
            .map(|row| signs.inflow(row.movement).0)
            .collect::<Vec<_>>();
        explain::check_amounts(&mut self, &amounts);
        let sections = std::mem::take(&mut self.sections);
        let totals = std::mem::take(&mut self.totals);
        let periods = self.periods;
        let selected = self.select(options.statement_account)?;
        let signs = Signs::of(&selected.rows, &sections, options);
        let (amounts, bases): (Vec<_>, Vec<_>) = selected
            .rows
            .iter()
            .map(|row| signs.inflow(row.movement))
            .unzip();
        let mut references = HashSet::new();
        for reference in selected
            .rows
            .iter()
            .filter_map(|row| row.reference.as_ref())
        {
            if !references.insert(reference) {
                return Err(PdfStatementError::DuplicateReference {
                    reference: reference.to_string(),
                });
            }
        }
        let proof = Proof {
            rows: &selected.rows,
            amounts: &amounts,
            bases: &bases,
            owed,
            currency: options.currency,
            periods,
        };
        let mut check = proof.balances(&selected.balances);
        check.problems.extend(proof.order_problem());
        check.problems.extend(proof.repetition_problem());
        check
            .problems
            .extend(proof.account_type_problem(&selected.owed, options));
        if selected.only_totals {
            check.problems.push(
                "The only balances found are totals, which may cover more than one account."
                    .to_owned(),
            );
        }
        let stepwise = proof.running_balances(&mut check);
        if !stepwise {
            check.problems.extend(proof.cancelling_problem());
            check
                .problems
                .extend(proof.sign_problem(&sections, options));
            check
                .problems
                .extend(proof.section_problem(&sections, &totals));
        }
        check.unread_lines = selected.unread;
        check.account = selected.account;
        check.other_accounts = selected.others;
        let rows = selected
            .rows
            .into_iter()
            .zip(amounts)
            .map(|(row, amount)| StatementRow {
                date: row.date,
                description: row.description,
                amount,
                reference: row.reference,
            })
            .collect();
        Ok(PdfStatement { rows, check })
    }

    /// The account to import: the only one, or the one the caller named.
    fn choose(&self, wanted: Option<&str>) -> Result<Option<usize>, PdfStatementError> {
        let found = self
            .rows
            .iter()
            .filter_map(|row| row.account)
            .chain(
                self.balances
                    .iter()
                    .filter_map(|balance| match balance.scope {
                        Scope::Account(index) => Some(index),
                        Scope::Unknown | Scope::Total => None,
                    }),
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let Some(wanted) = wanted else {
            return match found[..] {
                [] => Ok(None),
                [only] => Ok(Some(only)),
                _ => Err(PdfStatementError::SeveralAccounts {
                    accounts: self.accounts.names(&found),
                }),
            };
        };
        match self.accounts.matching(&found, wanted)[..] {
            [only] => Ok(Some(only)),
            [] => Err(PdfStatementError::UnknownAccount {
                wanted: wanted.to_owned(),
                accounts: self.accounts.names(&found),
            }),
            ref several => Err(PdfStatementError::SeveralAccounts {
                accounts: self.accounts.names(several),
            }),
        }
    }

    /// Whether rows without an account heading above them belong to the only
    /// account named. It must be named by the page where they end, and none of
    /// its other rows may be on that page, as when its name is in the footer.
    fn claims_unnamed(&self, account: usize) -> bool {
        let Some(last) = self
            .rows
            .iter()
            .filter(|row| row.account.is_none())
            .map(|row| row.page)
            .max()
        else {
            return true;
        };
        self.first_named
            .iter()
            .any(|&(index, page)| index == account && page <= last)
            && self
                .rows
                .iter()
                .all(|row| row.account.is_none() || row.page != last)
    }

    fn select(self, wanted: Option<&str>) -> Result<Selected, PdfStatementError> {
        let chosen = self.choose(wanted)?;
        let accounts = self
            .rows
            .iter()
            .filter_map(|row| row.account)
            .chain(self.first_named.iter().map(|&(index, _)| index))
            .collect::<BTreeSet<_>>();
        let has_data = |index: usize| {
            self.rows.iter().any(|row| row.account == Some(index))
                || self
                    .balances
                    .iter()
                    .any(|balance| balance.scope == Scope::Account(index))
        };
        let is_only = accounts
            .iter()
            .all(|&index| Some(index) == chosen || !has_data(index));
        let claims = is_only && chosen.is_none_or(|index| self.claims_unnamed(index));
        let others = accounts
            .iter()
            .filter(|&&index| Some(index) != chosen && has_data(index))
            .map(|&index| OtherAccount {
                account: self.accounts.name(index),
                rows: self
                    .rows
                    .iter()
                    .filter(|row| row.account == Some(index))
                    .count(),
            })
            .collect();
        let keeps = |account: Option<usize>| chosen.is_none() || account == chosen;
        // The number of kept rows before each position.
        let mut kept = vec![0];
        let owed = self
            .owed
            .iter()
            .filter(|(account, _)| account.is_none() || is_only || *account == chosen)
            .map(|&(_, sign)| sign)
            .collect();
        let owed = (owed, chosen.and_then(|index| self.accounts.is_owed(index)));
        let mut unread = self
            .unread
            .into_iter()
            .filter(|unread| unread.account.is_none() || is_only || keeps(unread.account))
            .map(|unread| unread.line)
            .collect::<Vec<_>>();
        let mut rows = Vec::new();
        for row in self.rows {
            if keeps(row.account) || (claims && row.account.is_none()) {
                rows.push(row);
            } else if row.account.is_none() {
                unread.push(UnreadLine {
                    page: row.page,
                    text: row.text,
                    problem: Some("no heading above it says which account it belongs to"),
                });
            }
            kept.push(rows.len());
        }
        let only_totals = is_only
            && !self.balances.is_empty()
            && self
                .balances
                .iter()
                .all(|balance| balance.scope == Scope::Total);
        let balances = self
            .balances
            .into_iter()
            .filter(|balance| {
                is_only || chosen.is_some_and(|index| balance.scope == Scope::Account(index))
            })
            .map(
                |PrintedBalance {
                     kind, amount, at, ..
                 }| (kind, amount, kept[at]),
            )
            .collect();
        Ok(Selected {
            rows,
            unread,
            balances,
            owed,
            only_totals,
            account: chosen.map(|index| self.accounts.name(index)),
            others,
        })
    }
}

/// The rows of one account with their amounts as money into the account.
struct Proof<'a> {
    rows: &'a [ReadRow],
    amounts: &'a [i64],
    bases: &'a [Basis],
    owed: bool,
    currency: Currency,
    /// How many different statement periods the document prints.
    periods: usize,
}

/// One of several statements in a file, with its rows and its balances.
struct Statement {
    rows: Range<usize>,
    openings: Vec<(i128, usize)>,
    closings: Vec<i128>,
}

impl Proof<'_> {
    /// The change of the printed balance over some rows. A card's balance grows
    /// when money goes out.
    fn change(&self, rows: Range<usize>) -> i128 {
        let sum = self.amounts[rows]
            .iter()
            .map(|&amount| i128::from(amount))
            .sum::<i128>();
        if self.owed { -sum } else { sum }
    }

    fn show(&self, minor: i128) -> String {
        format_minor_grouped(minor, self.currency)
    }

    /// Split consecutive statements in one file. A new one starts at an
    /// opening balance that repeats the last closing balance below its rows.
    fn statements(&self, printed: &[(BalanceKind, PrintedAmount, usize)]) -> Vec<Statement> {
        let empty = |start| Statement {
            rows: start..self.rows.len(),
            openings: Vec::new(),
            closings: Vec::new(),
        };
        let mut statements = vec![empty(0)];
        for (kind, amount, at) in printed {
            let value = balance(amount, self.owed);
            if *kind == BalanceKind::Opening
                && let Some(last) = statements.last_mut()
                && last.closings.first() == Some(&value)
                && *at > last.rows.start
                // A repeated summary prints the same opening balance again.
                && last.openings.first().is_some_and(|&(opening, _)| opening != value)
            {
                last.rows.end = *at;
                statements.push(empty(*at));
            }
            if let Some(last) = statements.last_mut() {
                match kind {
                    BalanceKind::Opening => last.openings.push((value, *at)),
                    BalanceKind::Closing => last.closings.push(value),
                }
            }
        }
        statements
    }

    /// Why the balances of the statements in the file contradict each other.
    fn balance_problem(&self, statements: &[Statement]) -> Option<String> {
        let contradiction = |name: &str, first: i128, other: i128| {
            format!(
                "The statement prints two {name} balances, {} and {}, so it may hold more than one account.",
                self.show(first),
                self.show(other)
            )
        };
        for statement in statements {
            let start = statement.rows.start;
            if let Some(&(first, _)) = statement.openings.first()
                // Some statements carry the balance forward to the top of each page.
                && let Some(&(other, _)) = statement.openings.iter().find(|&&(value, at)| {
                    value != first && value != first + self.change(start..at)
                })
            {
                return Some(contradiction("opening", first, other));
            }
            if let Some(&first) = statement.closings.first()
                && let Some(&other) = statement.closings.iter().find(|&&value| value != first)
            {
                return Some(contradiction("closing", first, other));
            }
        }
        // Statements of one account follow each other in balance and in time.
        let dates = |statement: &Statement| {
            self.rows[statement.rows.clone()]
                .iter()
                .map(|row| row.date)
                .collect::<BTreeSet<_>>()
        };
        let consecutive = statements.windows(2).all(|pair| {
            let (earlier, later) = (dates(&pair[0]), dates(&pair[1]));
            pair[0].closings.first() == pair[1].openings.first().map(|(value, _)| value)
                && earlier.last() < later.first()
        });
        let balanced = statements.iter().all(|statement| {
            let opening = statement.openings.first().map(|&(value, _)| value);
            opening.map(|opening| opening + self.change(statement.rows.clone()))
                == statement.closings.first().copied()
        });
        (statements.len() > 1 && !(consecutive && balanced && self.periods >= statements.len()))
            .then(|| {
                "The file prints balances for several statements, and they do not prove that the statements follow each other in one account.".to_owned()
            })
    }

    /// Check the rows against the opening and closing balances, which must
    /// not contradict themselves.
    fn balances(&self, printed: &[(BalanceKind, PrintedAmount, usize)]) -> StatementCheck {
        let statements = self.statements(printed);
        let problems = self.balance_problem(&statements).into_iter().collect();
        let opening = statements
            .first()
            .and_then(|statement| statement.openings.first())
            .map(|&(opening, _)| opening);
        let closing = statements
            .last()
            .and_then(|statement| statement.closings.first())
            .copied();
        let net = self.change(0..self.rows.len());
        let (balance_check, reversed) = match (opening, closing) {
            (Some(opening), Some(closing)) if opening + net == closing => {
                (BalanceStatus::Matched, false)
            }
            (Some(opening), Some(closing)) => (BalanceStatus::Mismatched, opening - net == closing),
            _ => (BalanceStatus::NotFound, false),
        };
        let money = |minor| Money::from_minor(minor, self.currency);
        StatementCheck {
            balance_check,
            opening: opening.map(money),
            closing: closing.map(money),
            expected: opening.map(|opening| money(opening + net)),
            reversed,
            problems,
            unread_lines: Vec::new(),
            account: None,
            other_accounts: Vec::new(),
        }
    }

    /// A card statement read for a bank account, or the reverse, can match with
    /// every sign turned around.
    fn account_type_problem(
        &self,
        (signs, kind): &(Vec<OwedSign>, Option<bool>),
        options: &ReadOptions<'_>,
    ) -> Option<String> {
        let code = options.account.0;
        if self.owed {
            let is_owed =
                kind.unwrap_or(signs.contains(&OwedSign::Mention) || OwedSign::is_certain(signs));
            return (!is_owed).then(|| {
                format!(
                    "Account {code} is a liability, but nothing in the statement says that its balance is owed, as on a card or a loan."
                )
            });
        }
        let confirmed = options.positive_is_certain && options.positive_is_inflow;
        let is_owed = kind.unwrap_or(OwedSign::is_certain(signs) && !confirmed);
        is_owed.then(|| {
            format!(
                "Account {code} is an asset, but the statement looks like one for a card or a loan. Import it to a liability account, or if it is a bank account, confirm that positive amounts are money in (--positive-amount inflow)."
            )
        })
    }

    /// Dates that start again below a line that names no kind of transaction
    /// can be the rows of another account.
    fn order_problem(&self) -> Option<String> {
        let pairs = || self.rows.windows(2);
        let falls = |pair: &[ReadRow]| pair[1].date < pair[0].date;
        let rises = |pair: &[ReadRow]| pair[1].date > pair[0].date;
        // Some banks print the newest row first.
        let newest_first = pairs()
            .filter(|pair| pair[1].above.is_none() && falls(pair))
            .count()
            > pairs()
                .filter(|pair| pair[1].above.is_none() && rises(pair))
                .count();
        let restart = pairs()
            .filter(|pair| {
                if newest_first {
                    rises(pair)
                } else {
                    falls(pair)
                }
            })
            .find_map(|pair| {
                let above = pair[1].above.as_ref()?;
                (!above.names_transactions).then_some((&pair[1], above))
            });
        restart.map(|(row, above)| {
            let below = if above.title.is_empty() {
                String::new()
            } else {
                format!(" below '{}'", above.title)
            };
            format!(
                "The dates start again{below}, which may be another account, at page {}: {}",
                row.page, row.text
            )
        })
    }

    /// Rows between two other lines, or several such groups together, that add
    /// up to zero match the balances whether or not they belong to them. Only
    /// a running balance shows that they do.
    fn cancelling_problem(&self) -> Option<String> {
        let mut groups: Vec<(&ReadRow, bool, i128)> = Vec::new();
        for (row, &amount) in self.rows.iter().zip(self.amounts) {
            match groups.last_mut().filter(|_| row.above.is_none()) {
                Some((_, moves, sum)) => {
                    *moves |= amount != 0;
                    *sum += i128::from(amount);
                }
                None => groups.push((row, amount != 0, amount.into())),
            }
        }
        // Every sum that some of the groups so far add up to.
        let mut sums = BTreeSet::from([0]);
        let (row, ..) = groups
            .into_iter()
            .filter(|(_, moves, _)| *moves)
            .find(|(_, _, sum)| {
                if sums.contains(&-sum) {
                    return true;
                }
                let more = sums.iter().map(|other| other + sum).collect::<Vec<_>>();
                sums.extend(more);
                sums.len() > MOST_SUMS
            })?;
        Some(format!(
            "Some groups of rows add up to zero, so the balances cannot show that they belong to this account and have posted. The last group starts at page {}: {}",
            row.page, row.text
        ))
    }

    /// The same rows printed twice match balances that do not change.
    fn repetition_problem(&self) -> Option<String> {
        let half = self.rows.len() / 2;
        let is_same = |(first, second): (&ReadRow, &ReadRow)| {
            first.date == second.date
                && first.description == second.description
                && first.movement == second.movement
        };
        (half > 1
            && self.rows.len() == half * 2
            && self.rows[..half]
                .iter()
                .zip(&self.rows[half..])
                .all(is_same))
        .then(|| "The statement prints all of its rows twice.".to_owned())
    }

    /// Check every running balance. Returns whether they prove each row.
    fn running_balances(&self, check: &mut StatementCheck) -> bool {
        let printed = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| Some((index, balance(row.balance.as_ref()?, self.owed))))
            .collect::<Vec<_>>();
        let minor = |money: Option<Money>| money.map(|money| money.amount().minor_units());
        let (Some(opening), Some(closing)) = (minor(check.opening), minor(check.closing)) else {
            return false;
        };
        if printed.is_empty() {
            return false;
        }
        let oldest_first =
            |&(index, value): &(usize, i128)| opening + self.change(0..index + 1) == value;
        let newest_first =
            |&(index, value): &(usize, i128)| closing - self.change(0..index) == value;
        if printed.iter().all(oldest_first) || printed.iter().all(newest_first) {
            return check.is_matched() && printed.len() == self.rows.len();
        }
        if let Some(&(index, _)) = printed.iter().find(|entry| !oldest_first(entry)) {
            let row = &self.rows[index];
            check.problems.push(format!(
                "The running balance does not follow from the rows at page {}: {}",
                row.page, row.text
            ));
        }
        false
    }

    /// When the signed rows add up to zero, the balances match whichever way
    /// the signs are read, so something else must say what positive means.
    fn sign_problem(&self, sections: &[SectionTitle], options: &ReadOptions<'_>) -> Option<String> {
        // The caller's word counts when a positive amount then raises the
        // balance, which is how banks and card issuers print amounts.
        let certain = options.positive_is_certain && options.positive_is_inflow != self.owed;
        let signed = || {
            self.rows
                .iter()
                .zip(self.amounts)
                .zip(self.bases)
                .filter(|((_, amount), basis)| **basis == Basis::Sign && **amount != 0)
                .map(|((row, amount), _)| (row, *amount))
        };
        if certain
            || signed().next().is_none()
            || signed().map(|(_, amount)| i128::from(amount)).sum::<i128>() != 0
        {
            return None;
        }
        let mut agrees = signed().filter_map(|(row, amount)| {
            let flow = row.movement.section_flow(sections)?;
            Some((flow == Flow::In) == (amount > 0))
        });
        let corroborated = agrees.next().is_some_and(|first| first) && agrees.all(|agrees| agrees);
        (!corroborated).then(|| {
            let (direction, value) = if self.owed { ("out", "outflow") } else { ("in", "inflow") };
            format!(
                "The signed amounts add up to zero, so the balances cannot show what a positive amount means. If it is money {direction}, say so (--positive-amount {value}); otherwise import a CSV or OFX export."
            )
        })
    }

    /// Rows that only a title directs can be wrong both ways and cancel out,
    /// unless the statement's own totals prove one of the directions.
    fn section_problem(&self, sections: &[SectionTitle], totals: &[(Flow, i64)]) -> Option<String> {
        let directed = self
            .rows
            .iter()
            .zip(self.amounts)
            .zip(self.bases)
            .filter(|((_, amount), basis)| **basis == Basis::Section && **amount != 0)
            .map(|((row, amount), _)| (row.movement.section(), *amount))
            .collect::<Vec<_>>();
        let toward = |flow: Flow| {
            directed
                .iter()
                .filter(move |(_, amount)| (*amount > 0) == (flow == Flow::In))
        };
        let is_printed = |flow: Flow, sum: i64| totals.contains(&(flow, sum.abs()));
        let proven = |flow: Flow| {
            let groups = toward(flow)
                .map(|(section, _)| *section)
                .collect::<BTreeSet<_>>();
            is_printed(flow, toward(flow).map(|(_, amount)| amount).sum())
                || groups.into_iter().all(|group| {
                    group.is_some_and(|index| sections[index].flow == Some(flow))
                        && is_printed(
                            flow,
                            toward(flow)
                                .filter(|(section, _)| *section == group)
                                .map(|(_, amount)| amount)
                                .sum(),
                        )
                })
        };
        (!proven(Flow::In) && !proven(Flow::Out)).then(|| {
            "Only section titles say which amounts are money in and which are money out, and the totals of those sections were not found to confirm them.".to_owned()
        })
    }
}

impl Movement {
    pub(super) const fn section(self) -> Option<usize> {
        match self {
            Self::Signed { section, .. } => section,
            Self::Moved(..) => None,
        }
    }

    fn section_flow(self, sections: &[SectionTitle]) -> Option<Flow> {
        sections.get(self.section()?)?.flow
    }
}

/// How the statement as a whole prints the direction of its amounts.
struct Signs<'a> {
    sections: &'a [SectionTitle],
    /// Some amount carries a minus sign, so an unsigned one is positive.
    signed: bool,
    /// The direction of unmarked rows when the bank marks only the other one.
    unmarked: Option<Flow>,
    positive_is_inflow: bool,
}

impl<'a> Signs<'a> {
    fn of(rows: &[ReadRow], sections: &'a [SectionTitle], options: &ReadOptions<'_>) -> Self {
        let has = |test: fn(i64, Option<Mark>) -> bool| {
            rows.iter().any(|row| match row.movement {
                Movement::Signed { minor, mark, .. } => test(minor, mark),
                Movement::Moved(..) => false,
            })
        };
        let marks = (
            has(|_, mark| mark == Some(Mark::Credit)),
            has(|_, mark| mark == Some(Mark::Debit)),
        );
        Self {
            sections,
            signed: has(|minor, mark| minor < 0 && mark.is_none()),
            unmarked: match marks {
                (true, false) => Some(Flow::Out),
                (false, true) => Some(Flow::In),
                _ => None,
            },
            positive_is_inflow: options.positive_is_inflow,
        }
    }

    /// Signed minor units, where positive is money into the account, and what
    /// that direction rests on.
    fn inflow(&self, movement: Movement) -> (i64, Basis) {
        let toward = |flow, minor: i64| match flow {
            Flow::In => minor.abs(),
            Flow::Out => -minor.abs(),
        };
        match movement {
            Movement::Moved(flow, minor) => (toward(flow, minor), Basis::Printed),
            Movement::Signed {
                minor,
                mark: Some(mark),
                ..
            } => {
                let flow = match mark {
                    Mark::Credit => Flow::In,
                    Mark::Debit => Flow::Out,
                };
                (toward(flow, minor), Basis::Printed)
            }
            // The caller said what positive means, which outranks the layout.
            Movement::Signed { minor, .. } if !self.positive_is_inflow => (-minor, Basis::Sign),
            Movement::Signed { minor, .. } if self.signed => (minor, Basis::Sign),
            Movement::Signed { minor, .. } => {
                match (self.unmarked, movement.section_flow(self.sections)) {
                    (Some(flow), _) => (toward(flow, minor), Basis::Printed),
                    (None, Some(flow)) => (toward(flow, minor), Basis::Section),
                    (None, None) => (minor, Basis::Section),
                }
            }
        }
    }
}

/// A printed balance in the account's normal direction.
fn balance(amount: &PrintedAmount, owed: bool) -> i128 {
    let magnitude = i128::from(amount.minor).abs();
    match amount.mark {
        None => amount.minor.into(),
        Some(Mark::Credit) if owed => -magnitude,
        Some(Mark::Debit) if !owed => -magnitude,
        Some(Mark::Credit | Mark::Debit) => magnitude,
    }
}
