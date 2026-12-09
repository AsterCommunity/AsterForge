//! Product-neutral mail template registration and rendering helpers.

mod catalog;
mod render;
mod text;

pub use catalog::{
    MailTemplateCatalog, MailTemplateCatalogBuilder, MailTemplateDefinition, MailTemplateRegistrar,
    MailTemplateRegistry, MailTemplateRegistryError, TemplateVariableGroup, TemplateVariableItem,
    TemplateVariableSpec,
};
pub use render::{RenderedMail, TemplatePlaceholderSet, render_placeholders, render_template};
pub use text::html_to_text;

#[cfg(test)]
mod tests;
