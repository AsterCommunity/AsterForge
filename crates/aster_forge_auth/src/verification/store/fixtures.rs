//! Values of the store's types for the crate's unit tests that never reach a database (the
//! lifecycle's, whose events carry a found link).

use aster_forge_utils::reverse_dns::ReverseDns;

use super::super::secret::IssueId;
use super::super::subject::{VerificationPurpose, VerificationSubject};
use super::FoundLink;

/// A link as `find_link` would have found it: a flow's, with no target, under one fixed issue.
pub(crate) fn found_link() -> FoundLink {
    FoundLink {
        purpose: VerificationPurpose::new(ReverseDns::new("com.astercosm.forge.auth.test")),
        subject: VerificationSubject::flow(&[0; 32]),
        target: None,
        issue_id: IssueId::stored("0".repeat(32)),
    }
}
