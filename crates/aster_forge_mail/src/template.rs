//! Product-neutral mail template registration and rendering helpers.
//!
//! Products still own template codes, default subject/body content, runtime configuration keys,
//! payload types, URLs, and localization. This module only provides the shared mechanics around a
//! registered template catalog: variable metadata, placeholder substitution, HTML escaping, and
//! text fallback generation.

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
