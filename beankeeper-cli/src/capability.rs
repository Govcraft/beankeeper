//! Shared CLI and MCP capability requirements. Unknown operations fail closed.

/// Explicit grants beneath the ledger or UI identity path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    Read,
    Post,
    Propose,
    Approve,
    Reverse,
    Reconcile,
    /// Create vendor payment instructions for independent review.
    DisbursementDraft,
    /// Review or reject a vendor payment instruction.
    DisbursementApprove,
    /// Submit approved instructions and reconcile authenticated evidence.
    DisbursementDispatch,
    Budget,
    Admin,
    /// Signed access to restricted 1099 identity details.
    TaxDetails,
    /// Scoped authority for an active ledger setup session.
    Setup,
    /// Configure books and accounts and submit onboarding postings in the signed write mode.
    Chart,
    /// Host navigation authority, issued to a separate UI-scoped identity.
    Navigate,
}

impl Capability {
    pub(crate) fn from_path(path: &str) -> Option<Self> {
        [
            Self::Read,
            Self::Post,
            Self::Propose,
            Self::Approve,
            Self::Reverse,
            Self::Reconcile,
            Self::DisbursementDraft,
            Self::DisbursementApprove,
            Self::DisbursementDispatch,
            Self::Budget,
            Self::Admin,
            Self::TaxDetails,
            Self::Setup,
            Self::Chart,
            Self::Navigate,
        ]
        .into_iter()
        .find(|capability| capability.path() == path)
    }
    pub(crate) const fn is_disbursement_write(self) -> bool {
        matches!(
            self,
            Self::DisbursementDraft | Self::DisbursementApprove | Self::DisbursementDispatch
        )
    }

    /// The leaf path required by an operation.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::Read => "ledger/read",
            Self::Propose => "ledger/propose",
            Self::Approve => "ledger/approve",
            Self::Post => "ledger/post",
            Self::Reverse => "ledger/reverse",
            Self::Reconcile => "ledger/reconcile",
            Self::DisbursementDraft => "ledger/disbursement-draft",
            Self::DisbursementApprove => "ledger/disbursement-approve",
            Self::DisbursementDispatch => "ledger/disbursement-dispatch",
            Self::Budget => "ledger/budget",
            Self::Admin => "ledger/admin",
            Self::TaxDetails => "ledger/tax-details",
            Self::Setup => "ledger/setup",
            Self::Chart => "ledger/chart",
            Self::Navigate => "ui/navigate",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{error::CliError, operation::Operation};
    use clap::CommandFactory;

    #[test]
    fn every_cli_operation_has_an_explicit_requirement() -> Result<(), CliError> {
        fn visit(command: &clap::Command, prefix: &str) -> Result<(), CliError> {
            for child in command.get_subcommands() {
                let name = if prefix.is_empty() {
                    child.get_name().to_owned()
                } else {
                    format!("{prefix}.{}", child.get_name())
                };
                if child.has_subcommands() {
                    visit(child, &name)?;
                } else if name != "mcp.serve" {
                    name.parse::<Operation>()?.primary_capability()?;
                }
            }
            Ok(())
        }
        visit(&crate::cli::Cli::command(), "")?;
        assert!("unknown.mutation".parse::<Operation>().is_err());
        for (operation, expected) in [
            ("txn_post", Capability::Post),
            ("txn_meta_set", Capability::Post),
            ("txn.reverse", Capability::Reverse),
            ("txn_reconcile", Capability::Read),
            ("account_create", Capability::Admin),
            ("backup", Capability::Admin),
            ("restore", Capability::Admin),
            ("report.schedule-c", Capability::Read),
            ("report.form-1065", Capability::Read),
            ("report.1099", Capability::Read),
            ("report", Capability::Read),
        ] {
            assert_eq!(
                operation.parse::<Operation>()?.primary_capability()?,
                expected
            );
        }
        Ok(())
    }
}
