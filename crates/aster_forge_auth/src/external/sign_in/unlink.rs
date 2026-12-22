//! Unlinking a provider's identity from a signed-in account: [`ExternalFlows::unlink_in`].

use crate::external::store::{IdentityId, Unlink};
use crate::flows::IdentityAudit;
use crate::sessions::HeldSession;
use crate::stage::Identity;

use super::{ExternalFlowError, ExternalFlows, ExternalHooks};

impl<H: ExternalHooks> ExternalFlows<H> {
    /// Unlinks the identity `identity` from the account and live session `held` locks, in the
    /// product's transaction: the product locked both with `AccountStore::lock_session` (with
    /// the recency its route asks for), and Forge moves to the identity stage itself. Removing a
    /// way in takes the same [`HeldSession`] proof as adding one: a bare `Held` or `AuthTxn`
    /// does not compile; the caller must still check that the account keeps another way to sign
    /// in.
    ///
    /// ```compile_fail,E0308
    /// use aster_forge_auth::accounts::Held;
    /// use aster_forge_auth::external::sign_in::{ExternalFlows, ExternalHooks};
    /// # fn call<H: ExternalHooks>(flows: &ExternalFlows<H>, held: Held<'_>) {
    /// let _ = flows.unlink_in(held, todo!(), todo!());
    /// # }
    /// ```
    ///
    /// ```
    /// use aster_forge_auth::external::sign_in::{ExternalFlows, ExternalHooks};
    /// use aster_forge_auth::sessions::HeldSession;
    /// # fn call<H: ExternalHooks>(flows: &ExternalFlows<H>, held: HeldSession<'_>) {
    /// let _ = flows.unlink_in(held, todo!(), todo!());
    /// # }
    /// ```
    ///
    /// The identity is deleted and [`AccountEvent::IdentityUnlinked`]
    /// is audited, naming its provider, namespace and subject ([`FlowAudit::identity`]). No
    /// mail: the owner removed a way to sign in.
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
    pub async fn unlink_in(
        &self,
        held: HeldSession<'_>,
        identity: IdentityId,
        context: &H::Context,
    ) -> Result<Unlink, ExternalFlowError<H::Error>> {
        let held = held.into_held().advance::<Identity>();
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
