//! Product audit service boundary.
//!
//! Keep product audit action enums, detail schemas, presentation, permissions, and API filters in
//! the product repository. Forge owns only the lifecycle component and shared audit log mechanics.

pub mod runtime {
    //! Audit runtime component integration.

    /// Creates the audit runtime component used by the product entrypoint.
    pub fn audit_runtime_component(
        state: &crate::runtime::AppState,
    ) -> aster_forge_runtime::RuntimeComponentBundleRegistration<
        impl aster_forge_runtime::RuntimeComponentBundle + use<>,
    > {
        aster_forge_audit::audit_component_with_writer(
            (),
            state.audit_writer.clone(),
            std::time::Duration::from_secs(5),
            // The shutdown record waits for the mail outbox to drain.
            &[aster_forge_mail::MAIL_OUTBOX_COMPONENT],
            |()| async {
                aster_forge_logging::info!("server start audit placeholder");
                Ok(())
            },
            |()| async {
                aster_forge_logging::info!("server shutdown audit placeholder");
                Ok(())
            },
        )
    }
}
