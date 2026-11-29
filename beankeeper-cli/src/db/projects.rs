//! Projects, dated work and allocation-based job financial reports.

mod attribution;
mod ids;
mod model;
mod read;

pub(crate) use attribution::resolve_attribution;
pub use attribution::{
    Allocation, Attribution, LineFields, LineSelectionError, LineSelector, SplitAmount,
    SplitRequest, TransactionSelector, pick_line,
};
pub use ids::{ProjectId, ProjectSplitId, TimeEntryId};
pub use model::*;
pub use read::*;
