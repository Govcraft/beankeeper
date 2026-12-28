//! The accounts a statement covers, so rows of two accounts never mix.

use std::fmt;

use super::text::Word;

/// The kinds of account a heading can name without a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccountKind {
    Checking,
    Savings,
    MoneyMarket,
    Certificate,
    CreditLine,
    Loan,
}

impl AccountKind {
    fn read(names: &[String]) -> Option<Self> {
        let has = |wanted: &str| names.iter().any(|name| name == wanted);
        if has("line") && has("credit") {
            Some(Self::CreditLine)
        } else if has("money") && has("market") {
            Some(Self::MoneyMarket)
        } else if has("certificate") {
            Some(Self::Certificate)
        } else if has("savings") {
            Some(Self::Savings)
        } else if has("checking") {
            Some(Self::Checking)
        } else if has("loan") {
            Some(Self::Loan)
        } else {
            None
        }
    }

    /// Whether the balance is money the customer owes.
    const fn is_owed(self) -> bool {
        matches!(self, Self::CreditLine | Self::Loan)
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Checking => "checking",
            Self::Savings => "savings",
            Self::MoneyMarket => "money market",
            Self::Certificate => "certificate",
            Self::CreditLine => "line of credit",
            Self::Loan => "loan",
        }
    }
}

/// An account as a statement names it. The number may be partly hidden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StatementAccount {
    kind: Option<AccountKind>,
    digits: String,
}

impl fmt::Display for StatementAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = self.kind.map_or("account", AccountKind::label);
        match self.digits.len() {
            0 => f.write_str(kind),
            length => write!(
                f,
                "{kind} ending {}",
                &self.digits[length.saturating_sub(4)..]
            ),
        }
    }
}

/// Words that place an account number in a sentence instead of a heading.
const SENTENCE: [&str; 12] = [
    "to", "from", "transfer", "linked", "primary", "about", "routing", "payment", "into", "for",
    "and", "by",
];

impl StatementAccount {
    /// Read the account a line names, such as "Savings - 1000000002",
    /// "Account number: xxxx1234", or "Business Checking".
    pub(super) fn read(words: &[Word]) -> Option<Self> {
        let words = words
            .iter()
            .flat_map(|word| split_number(&word.text))
            .collect::<Vec<_>>();
        let names = words.iter().map(|word| name(word)).collect::<Vec<_>>();
        if words.iter().any(|word| word.contains(char::is_numeric)) {
            (0..words.len()).find_map(|index| Self::numbered(&words, &names, index))
        } else {
            Self::named(&names)
        }
    }

    /// Read the number that starts at `index` when an account label precedes it.
    fn numbered(words: &[&str], names: &[String], index: usize) -> Option<Self> {
        let count = words[index..]
            .iter()
            .take_while(|word| is_number(word))
            .count();
        let end = index + count;
        let digits = words[index..end]
            .iter()
            .flat_map(|word| word.chars())
            .filter(char::is_ascii_digit)
            .collect::<String>();
        if digits.len() < 4 {
            return None;
        }
        let fillers = (0..index)
            .rev()
            .take_while(|&before| is_filler(words[before], &names[before]))
            .count();
        let label = &names[..index - fillers];
        let ends_with = |wanted: &[&str]| {
            label
                .last()
                .is_some_and(|name| wanted.contains(&name.as_str()))
        };
        let typed = ends_with(&[
            "account",
            "acct",
            "checking",
            "savings",
            "market",
            "certificate",
            "loan",
        ]) || label.ends_with(&["of".into(), "credit".into()]);
        let tail = words[end..]
            .iter()
            .zip(&names[end..])
            .find(|(_, name)| !name.is_empty());
        let dashed = digits.len() >= 8
            && index > 0
            && matches!(words[index - 1], "-" | "–" | "—")
            && label.iter().any(|name| name.contains(char::is_alphabetic))
            && tail.is_none_or(|(_, name)| name == "continued");
        let year = digits.len() == 4
            && fillers == 0
            && (digits.starts_with("19") || digits.starts_with("20"));
        let sentence = label.len() > 8
            || label.iter().any(|name| SENTENCE.contains(&name.as_str()))
            || tail.is_some_and(|(word, name)| {
                word.starts_with(char::is_lowercase)
                    && !matches!(
                        name.as_str(),
                        "continued" | "page" | "statement" | "through"
                    )
            });
        ((typed || dashed) && !year && !sentence).then(|| Self {
            kind: AccountKind::read(label),
            digits,
        })
    }

    /// Read a heading that names only the kind of account.
    fn named(names: &[String]) -> Option<Self> {
        let names = names
            .iter()
            .filter(|name| !name.is_empty())
            .cloned()
            .collect::<Vec<_>>();
        let kind = AccountKind::read(&names)?;
        let last = names.last()?.as_str();
        let heading = names.len() <= 5
            && matches!(
                last,
                "checking"
                    | "savings"
                    | "market"
                    | "certificate"
                    | "credit"
                    | "loan"
                    | "account"
                    | "continued"
                    | "summary"
                    | "statement"
                    | "activity"
                    | "details"
                    | "transactions"
            )
            && !names.iter().any(|name| {
                SENTENCE.contains(&name.as_str())
                    || matches!(name.as_str(), "your" | "with" | "or" | "the" | "total")
            });
        heading.then_some(Self {
            kind: Some(kind),
            digits: String::new(),
        })
    }

    pub(super) const fn is_numbered(&self) -> bool {
        !self.digits.is_empty()
    }

    /// Whether both name one account. A hidden number shows only its last digits.
    fn same_number(&self, other: &Self) -> bool {
        !self.digits.is_empty()
            && !other.digits.is_empty()
            // Two kinds of account can share the last digits of their numbers.
            && (self.kind.is_none() || other.kind.is_none() || self.kind == other.kind)
            && (self.digits.ends_with(&other.digits) || other.digits.ends_with(&self.digits))
    }

    fn same_kind(&self, other: &Self) -> bool {
        self.kind.is_some()
            && self.kind == other.kind
            && (self.digits.is_empty() || other.digits.is_empty())
    }

    /// Whether a heading below this account's heading only adds detail to it,
    /// such as "Account number: 1234" below "Business Checking".
    fn continues(&self, heading: &Self) -> bool {
        self.same_number(heading)
            || self.same_kind(heading)
            || (self.digits.is_empty() != heading.digits.is_empty()
                && self.kind.is_some() != heading.kind.is_some())
    }

    fn absorb(&mut self, heading: Self) {
        self.kind = self.kind.or(heading.kind);
        if heading.digits.len() > self.digits.len() {
            self.digits = heading.digits;
        }
    }

    /// Whether the caller's number, last digits, or kind means this account.
    fn answers_to(&self, wanted: &str) -> bool {
        let digits = wanted
            .chars()
            .filter(char::is_ascii_digit)
            .collect::<String>();
        if digits.is_empty() {
            self.kind
                .is_some_and(|kind| kind.label().eq_ignore_ascii_case(wanted.trim()))
        } else {
            !self.digits.is_empty()
                && (self.digits.ends_with(&digits) || digits.ends_with(&self.digits))
        }
    }
}

/// Every account the document names, and the one whose rows are being read.
#[derive(Debug, Default)]
pub(super) struct Accounts {
    known: Vec<StatementAccount>,
    pub(super) current: Option<usize>,
}

impl Accounts {
    /// Whether a heading names an account that is already known.
    pub(super) fn knows(&self, heading: &StatementAccount) -> bool {
        self.is_current(heading)
            || self
                .known
                .iter()
                .any(|known| known.same_number(heading) || known.same_kind(heading))
    }

    /// Whether a heading names the account whose rows are being read.
    pub(super) fn is_current(&self, heading: &StatementAccount) -> bool {
        self.current
            .is_some_and(|current| self.known[current].continues(heading))
    }

    /// Whether some account is known by its number, so a heading that names
    /// only a kind of account does not say which one it means.
    pub(super) fn has_numbered(&self) -> bool {
        self.known.iter().any(StatementAccount::is_numbered)
    }

    /// Continue below an account's heading. Returns whether the account changed.
    pub(super) fn enter(&mut self, heading: StatementAccount) -> bool {
        if let Some(current) = self.current
            && self.known[current].continues(&heading)
        {
            self.known[current].absorb(heading);
            return false;
        }
        self.current = Some(self.find_or_add(heading));
        true
    }

    /// The account a summary row names, without going below its heading.
    pub(super) fn find_or_add(&mut self, account: StatementAccount) -> usize {
        let found = self
            .known
            .iter()
            .position(|known| known.same_number(&account))
            .or_else(|| {
                self.known
                    .iter()
                    .position(|known| known.same_kind(&account))
            });
        if let Some(index) = found {
            self.known[index].absorb(account);
            return index;
        }
        self.known.push(account);
        self.known.len() - 1
    }

    /// Whether the account's kind says that its balance is owed, if it says.
    pub(super) fn is_owed(&self, index: usize) -> Option<bool> {
        self.known[index].kind.map(AccountKind::is_owed)
    }

    pub(super) fn name(&self, index: usize) -> String {
        self.known[index].to_string()
    }

    pub(super) fn names(&self, indexes: &[usize]) -> String {
        indexes
            .iter()
            .map(|&index| self.name(index))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The accounts among `indexes` that the caller's choice can mean.
    pub(super) fn matching(&self, indexes: &[usize], wanted: &str) -> Vec<usize> {
        indexes
            .iter()
            .copied()
            .filter(|&index| self.known[index].answers_to(wanted))
            .collect()
    }
}

fn name(text: &str) -> String {
    text.trim_matches(|character: char| !character.is_alphanumeric())
        .to_lowercase()
}

/// Separate a label from the number printed right behind it, as in "Acct#1234".
fn split_number(text: &str) -> Vec<&str> {
    text.find(['#', '-', ':'])
        .filter(|&at| {
            at > 1
                && text[..at].chars().all(char::is_alphabetic)
                && text[at + 1..].contains(|character: char| character.is_ascii_digit())
        })
        .map_or_else(|| vec![text], |at| vec![&text[..at], &text[at + 1..]])
}

/// Part of an account number: digits, with separators and hidden places.
fn is_number(text: &str) -> bool {
    let text = text.trim_matches(['(', ')', ',', ';', ':', '#', '.']);
    text.contains(|character: char| character.is_ascii_digit())
        && text.chars().all(|character| {
            character.is_ascii_digit()
                || matches!(character, '-' | '*' | 'x' | 'X' | '•' | '.' | '…')
        })
}

fn is_filler(text: &str, name: &str) -> bool {
    matches!(
        name,
        "" | "number" | "no" | "num" | "nbr" | "ending" | "ends" | "in" | "with"
    ) || text
        .chars()
        .all(|character| matches!(character, 'x' | 'X' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Option<String> {
        let words = text
            .split_whitespace()
            .map(|text| Word {
                text: text.to_owned(),
                left: 0.0,
                right: 0.0,
            })
            .collect::<Vec<_>>();
        StatementAccount::read(&words).map(|account| account.to_string())
    }

    #[test]
    fn headings_name_accounts() {
        for (text, name) in [
            ("Savings - 1000000002", "savings ending 0002"),
            ("Checking - 1000000001 (continued)", "checking ending 0001"),
            ("Example Reserve - 1000000003", "account ending 0003"),
            (
                "Business Line of Credit 2000-000004",
                "line of credit ending 0004",
            ),
            (
                "JO DOE Account Number: XXXX XXXX 1234 5678",
                "account ending 5678",
            ),
            ("Acct# xxx1234 Page 2 of 3", "account ending 1234"),
            ("Example Checking ending in 1234", "checking ending 1234"),
            ("EVERYDAY CHECKING", "checking"),
            ("Money Market Account", "money market"),
        ] {
            assert_eq!(read(text).as_deref(), Some(name), "{text}");
        }
    }

    #[test]
    fn other_lines_name_no_account() {
        for text in [
            "Routing number: 123456789",
            "Transfer to Savings 1000000002",
            "Primary Account: 1000000001",
            "Checking 2026",
            "Your account 1000000001 will be closed",
            "Call 1-800-555-0100 about your account",
            "Thank you for checking",
            "Example Savings Bank",
            "Deposits and other credits",
        ] {
            assert_eq!(read(text), None, "{text}");
        }
    }
}
