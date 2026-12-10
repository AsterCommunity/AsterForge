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

/// The product side of the mail outbox dispatcher ([`aster_forge_mail::MailOutboxConsumer`]):
/// the sender, the rendering of one claimed row, and the sent and failed audits.
pub struct MailOutboxHandler {
    mail_sender: std::sync::Arc<dyn aster_forge_mail::MailSender>,
}

impl aster_forge_mail::MailOutboxHandler for MailOutboxHandler {
    type Error = crate::errors::AppError;

    fn sender(&self) -> std::sync::Arc<dyn aster_forge_mail::MailSender> {
        self.mail_sender.clone()
    }

    async fn deliver(
        &self,
        delivery: aster_forge_mail::MailOutboxDelivery<aster_forge_mail::MailOutboxEntry>,
    ) -> Result<()> {
        deliver_one(delivery).await
    }

    // The subject and the recipient are message content and personal data: log the row id and
    // template code, never them.
    async fn on_sent(
        &self,
        context: aster_forge_mail::MailOutboxDispatchContext,
        attempt_count: i32,
        _subject: String,
    ) {
        aster_forge_logging::info!(
            mail_outbox_id = context.id,
            template_code = %context.template_code,
            attempt = attempt_count,
            "mail sent"
        );
    }

    // `error_message` is Forge's fixed description (kind and SMTP reply code).
    async fn on_failed(
        &self,
        context: aster_forge_mail::MailOutboxDispatchContext,
        attempt_count: i32,
        error_message: String,
    ) {
        aster_forge_logging::warn!(
            mail_outbox_id = context.id,
            attempt = attempt_count,
            error = %error_message,
            "mail delivery permanently failed"
        );
    }
}

/// The mail outbox dispatcher over `store`. Run it with `aster_forge_tasks::run_task_consumer`
/// to send while the service runs; the runtime component below drains it at shutdown.
pub fn mail_outbox_consumer(
    store: aster_forge_mail::MailOutboxStore,
    mail_sender: std::sync::Arc<dyn aster_forge_mail::MailSender>,
) -> aster_forge_mail::MailOutboxConsumer<MailOutboxHandler> {
    aster_forge_mail::MailOutboxConsumer::new(
        store,
        MAIL_OUTBOX_DISPATCH_CONFIG,
        MailOutboxHandler { mail_sender },
        aster_forge_tasks::TaskWakeup::default(),
    )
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
        aster_forge_runtime::ShutdownResourceComponent<
            aster_forge_mail::MailOutboxConsumer<super::MailOutboxHandler>,
        >,
    > {
        aster_forge_mail::mail_outbox_component(
            super::mail_outbox_consumer(state.mail_outbox.clone(), state.mail_sender.clone()),
            |consumer| async move {
                consumer.drain().await?;
                Ok(())
            },
        )
    }
}
