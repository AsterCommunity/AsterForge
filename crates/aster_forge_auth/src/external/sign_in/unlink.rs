//! Unlinking a provider's identity from a signed-in account: [`ExternalFlows::unlink_in`].

use crate::Precedes;
use crate::accounts::Held;
use crate::external::store::{IdentityId, Unlink};
use crate::flows::IdentityAudit;
use crate::stage::Identity;

use super::{ExternalFlowError, ExternalFlows, ExternalHooks};

impl<H: ExternalHooks> ExternalFlows<H> {
    /// Unlinks the identity `identity` from the account `held` locks, in the product's
    /// transaction: the product locked the account and its session first
    /// (`AccountStore::lock_session`, with the recency its route asks for), and Forge moves to
    /// the identity stage itself. The identity is deleted and [`AccountEvent::IdentityUnlinked`]
    /// is audited, naming its provider, namespace and subject ([`FlowAudit::identity`]). No
    /// mail: the owner removed a way to sign in. Whether the account keeps another way to sign
    /// in is the product's rule, checked before this call.
    ///
    /// [`Unlink::NotLinked`] for an unknown id, another account's identity or one already
    /// unlinked: nothing written, no audit.
    ///
    /// # Errors
    ///
    /// [`ExternalFlowError::Store`] and [`ExternalFlowError::Flow`]; return them from the
    /// transaction callback so the transaction rolls back.
    ///
    /// [`AccountEvent::IdentityUnlinked`]: crate::accounts::lifecycle::AccountEvent::IdentityUnlinked
    /// [`FlowAudit::identity`]: crate::flows::FlowAudit::identity
    pub async fn unlink_in<S: Precedes<Identity>>(
        &self,
        held: Held<'_, S>,
        identity: IdentityId,
        context: &H::Context,
    ) -> Result<Unlink, ExternalFlowError<H::Error>> {
        let held = held.advance::<Identity>();
        let Some(unlinked) = self
            .stores
            .identities
            .unlink_row_in(&held, identity)
            .await?
        else {
            return Ok(Unlink::NotLinked);
        };
        self.accounts
            .identity_unlinked_in(
                &held,
                IdentityAudit::new(
                    unlinked.provider,
                    unlinked.namespace.as_str(),
                    unlinked.subject.as_str(),
                ),
                context,
            )
            .await?;
        Ok(Unlink::Unlinked)
    }
}
