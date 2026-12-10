//! Product mail outbox boundary.
//!
//! Forge owns the shared outbox state machine. Product code should keep template payloads,
//! rendering, business URLs, and audit hooks here.

use crate::errors::Result;

const MAIL_OUTBOX_DISPATCH_CONFIG: aster_forge_mail::MailOutboxDispatchConfig =
    aster_forge_mail::MailOutboxDispatchConfig::new(
        20,
        32,
        aster_forge_mail::MailOutboxRetryPolicy::new(6, aster_forge_mail::DEFAULT_ERROR_MAX_LEN),
    );

/// Dispatches due mail outbox rows using the Forge DB-backed state machine.
pub async fn dispatch_due_with(
    store: &aster_forge_mail::MailOutboxStore,
    mail_sender: &std::sync::Arc<dyn aster_forge_mail::MailSender>,
) -> Result<aster_forge_mail::DispatchStats> {
    store
        .dispatch_due(
            &MAIL_OUTBOX_DISPATCH_CONFIG,
            mail_sender,
            deliver_one,
            // The subject and the recipient are message content and personal data: log the
            // row id and template code, never them.
            |context, attempt_count, _subject| async move {
                aster_forge_logging::info!(
                    mail_outbox_id = context.id,
                    template_code = %context.template_code,
                    attempt = attempt_count,
                    "mail sent"
                );
            },
            // `error_message` is Forge's fixed description (kind and SMTP reply code).
            |context, attempt_count, error_message| async move {
                aster_forge_logging::warn!(
                    mail_outbox_id = context.id,
                    attempt = attempt_count,
                    error = %error_message,
                    "mail delivery permanently failed"
                );
            },
        )
        .await
}

/// The runtime mail settings. Replace this placeholder with the product's runtime configuration:
/// with no SMTP host, every send fails as not configured and the outbox retries it.
pub fn mail_settings() -> aster_forge_mail::MailRuntimeSettings {
    aster_forge_mail::MailRuntimeSettings {
        smtp_host: String::new(),
        smtp_port: aster_forge_mail::DEFAULT_MAIL_SMTP_PORT,
        smtp_username: String::new(),
        smtp_password: String::new(),
        from_address: "noreply@example.invalid".to_string(),
        from_name: env!("CARGO_PKG_NAME").to_string(),
        encryption_enabled: aster_forge_mail::DEFAULT_MAIL_SECURITY,
    }
}

async fn deliver_one(
    delivery: aster_forge_mail::MailOutboxDelivery<aster_forge_mail::MailOutboxEntry>,
) -> Result<()> {
    // Replace this placeholder with product template rendering and runtime mail settings.
    let row = delivery.row();
    let rendered = aster_forge_mail::RenderedMail {
        subject: format!("{} notification", row.template_code.as_str()),
        text_body: row.payload_json.as_ref().to_string(),
        html_body: format!("<pre>{}</pre>", row.payload_json.as_ref()),
    };
    let settings = mail_settings();
    // The delivery sends to the row's recipient with the row's idempotency key, so every
    // redelivery carries the same Message-ID; only this send marks the row sent.
    delivery.send(&settings, rendered).await?;
    Ok(())
}

pub mod runtime {
    //! Mail outbox runtime component integration.

    /// Creates the mail outbox runtime component used by the product entrypoint.
    pub fn mail_runtime_component(
        state: &crate::runtime::AppState,
    ) -> aster_forge_runtime::RuntimeComponentBundleRegistration<
        aster_forge_runtime::ShutdownResourceComponent<MailOutboxRuntimeResources>,
    > {
        aster_forge_mail::mail_outbox_component(
            MailOutboxRuntimeResources {
                store: state.mail_outbox.clone(),
                mail_sender: state.mail_sender.clone(),
            },
            |resources| async move {
                super::dispatch_due_with(&resources.store, &resources.mail_sender).await?;
                Ok(())
            },
        )
    }

    /// Minimal resources needed for shutdown drain.
    pub struct MailOutboxRuntimeResources {
        store: aster_forge_mail::MailOutboxStore,
        mail_sender: std::sync::Arc<dyn aster_forge_mail::MailSender>,
    }
}
