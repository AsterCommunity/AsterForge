//! Product audit service boundary.
//!
//! Keep product audit action enums, detail schemas, presentation, permissions, and API filters in
//! the product repository. Forge owns only the lifecycle component and shared audit log mechanics.

pub mod runtime {
    //! Audit runtime component integration.

    /// Creates the audit runtime component used by the product entrypoint.
    pub fn audit_runtime_component(
        state: &crate::runtime::AppState,
    ) -> aster_forge_audit::AuditComponent<()> {
        aster_forge_audit::AuditComponent::new(
            state.audit_writer.clone(),
            // The shutdown record waits for the mail outbox to drain.
            &[aster_forge_mail::MAIL_OUTBOX_COMPONENT],
            (),
            lifecycle_entry,
        )
    }

    /// The product's server start and shutdown entries: its own action codes and details.
    /// `None` until the product defines them.
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "the signature is `aster_forge_audit::LifecycleRecord<()>`"
    )]
    fn lifecycle_entry(
        (): &(),
        _event: aster_forge_audit::ServerLifecycle,
    ) -> Option<aster_forge_audit::AuditLogCreate> {
        None
    }
}
