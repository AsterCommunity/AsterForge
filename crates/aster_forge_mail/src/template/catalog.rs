//! The template catalog: variable metadata, template definitions, the registry and the
//! catalog products build from registrars, and their validation.

use std::collections::HashSet;
use std::error::Error;
use std::fmt;

use crate::MailTemplateCode;

/// Variable metadata exposed to product admin UIs.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct TemplateVariableItem {
    /// Placeholder token displayed in UI, such as `{{username}}`.
    pub token: String,
    /// Product-owned i18n label key.
    pub label_i18n_key: String,
    /// Product-owned i18n description key.
    pub description_i18n_key: String,
}

/// Variable metadata for one registered template.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct TemplateVariableGroup {
    /// Product-owned configuration category.
    pub category: String,
    /// Stable product template code.
    pub template_code: String,
    /// Product-owned i18n group label key.
    pub label_i18n_key: String,
    /// Variables accepted by the template.
    pub variables: Vec<TemplateVariableItem>,
}

/// One placeholder accepted by a template.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TemplateVariableSpec {
    /// Placeholder key without braces.
    pub key: &'static str,
    /// Product-owned i18n label key.
    pub label_i18n_key: &'static str,
    /// Product-owned i18n description key.
    pub description_i18n_key: &'static str,
}

impl TemplateVariableSpec {
    /// Creates a variable spec.
    #[must_use]
    pub const fn new(
        key: &'static str,
        label_i18n_key: &'static str,
        description_i18n_key: &'static str,
    ) -> Self {
        Self {
            key,
            label_i18n_key,
            description_i18n_key,
        }
    }
}

/// Registered metadata for one product mail template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailTemplateDefinition {
    /// The product's template code, the one its outbox rows store.
    pub code: MailTemplateCode,
    /// Product-owned configuration category.
    pub category: &'static str,
    /// Product-owned i18n group label key.
    pub label_i18n_key: &'static str,
    /// Variables accepted by the template.
    pub variables: &'static [TemplateVariableSpec],
}

impl MailTemplateDefinition {
    /// Creates a registered template definition.
    #[must_use]
    pub const fn new(
        code: MailTemplateCode,
        category: &'static str,
        label_i18n_key: &'static str,
        variables: &'static [TemplateVariableSpec],
    ) -> Self {
        Self {
            code,
            category,
            label_i18n_key,
            variables,
        }
    }

    /// Converts this definition into API-facing variable metadata.
    #[must_use]
    pub fn variable_group(&self) -> TemplateVariableGroup {
        TemplateVariableGroup {
            category: self.category.to_string(),
            template_code: self.code.to_string(),
            label_i18n_key: self.label_i18n_key.to_string(),
            variables: self
                .variables
                .iter()
                .map(|variable| TemplateVariableItem {
                    token: format!("{{{{{}}}}}", variable.key),
                    label_i18n_key: variable.label_i18n_key.to_string(),
                    description_i18n_key: variable.description_i18n_key.to_string(),
                })
                .collect(),
        }
    }
}

/// A product-owned template registry.
#[derive(Debug, Clone, Copy)]
pub struct MailTemplateRegistry {
    definitions: &'static [MailTemplateDefinition],
}

impl MailTemplateRegistry {
    /// Creates a registry from static product definitions.
    #[must_use]
    pub const fn new(definitions: &'static [MailTemplateDefinition]) -> Self {
        Self { definitions }
    }

    /// Returns registered definitions in product order.
    #[must_use]
    pub const fn definitions(&self) -> &'static [MailTemplateDefinition] {
        self.definitions
    }

    /// Returns variable groups in product registration order.
    pub fn variable_groups(&self) -> Vec<TemplateVariableGroup> {
        self.definitions
            .iter()
            .map(MailTemplateDefinition::variable_group)
            .collect()
    }

    /// Looks up a template definition by code.
    #[must_use]
    pub fn get(&self, code: &str) -> Option<&'static MailTemplateDefinition> {
        self.definitions
            .iter()
            .find(|definition| definition.code.as_str() == code)
    }

    /// Validates that this static registry has unique template codes and variable keys.
    ///
    /// # Errors
    ///
    /// Returns [`MailTemplateRegistryError`] when template codes or variable definitions are invalid.
    pub fn validate(&self) -> Result<(), MailTemplateRegistryError> {
        validate_definitions(self.definitions.iter())
    }
}

/// Runtime-composed template registry built from product and subsystem registrations.
///
/// Products still own template codes, default subject/body content, runtime configuration keys,
/// payload types, URLs, and localization. This crate only provides the shared mechanics around a
/// registered template catalog: variable metadata, placeholder substitution, HTML escaping, and
/// text fallback generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailTemplateCatalog {
    definitions: Vec<&'static MailTemplateDefinition>,
}

/// Function exported by a product subsystem to register its mail templates.
pub type MailTemplateRegistrar = fn(&mut MailTemplateCatalogBuilder);

impl MailTemplateCatalog {
    /// Creates an empty catalog builder.
    #[must_use]
    pub fn builder() -> MailTemplateCatalogBuilder {
        MailTemplateCatalogBuilder::new()
    }

    /// Builds a catalog from subsystem registrar functions.
    ///
    /// Each registrar receives the same builder and can add one or more static template
    /// definitions. This keeps product bootstrapping declarative without forcing subsystems to
    /// share a concrete registry type.
    ///
    /// # Errors
    ///
    /// Returns [`MailTemplateRegistryError`] when any registrar adds an invalid or duplicate template.
    pub fn from_registrars(
        registrars: &[MailTemplateRegistrar],
    ) -> Result<Self, MailTemplateRegistryError> {
        let mut builder = Self::builder();
        for registrar in registrars {
            registrar(&mut builder);
        }
        builder.build()
    }

    /// Returns registered definitions in registration order.
    #[must_use]
    pub fn definitions(&self) -> &[&'static MailTemplateDefinition] {
        &self.definitions
    }

    /// Returns variable groups in registration order.
    #[must_use]
    pub fn variable_groups(&self) -> Vec<TemplateVariableGroup> {
        self.definitions
            .iter()
            .map(|definition| definition.variable_group())
            .collect()
    }

    /// Looks up a template definition by code.
    #[must_use]
    pub fn get(&self, code: &str) -> Option<&'static MailTemplateDefinition> {
        self.definitions
            .iter()
            .copied()
            .find(|definition| definition.code.as_str() == code)
    }
}

/// Builder used by products to assemble a mail template catalog from multiple subsystems.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailTemplateCatalogBuilder {
    definitions: Vec<&'static MailTemplateDefinition>,
}

impl MailTemplateCatalogBuilder {
    /// Creates an empty builder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers one template definition.
    pub fn register(&mut self, definition: &'static MailTemplateDefinition) -> &mut Self {
        self.definitions.push(definition);
        self
    }

    /// Registers all definitions from a static slice.
    pub fn register_all(&mut self, definitions: &'static [MailTemplateDefinition]) -> &mut Self {
        self.definitions.extend(definitions.iter());
        self
    }

    /// Builds a catalog after validating duplicate template codes and variable keys.
    ///
    /// # Errors
    ///
    /// Returns [`MailTemplateRegistryError`] when the accumulated template catalog is invalid.
    pub fn build(self) -> Result<MailTemplateCatalog, MailTemplateRegistryError> {
        validate_definitions(self.definitions.iter().copied())?;
        Ok(MailTemplateCatalog {
            definitions: self.definitions,
        })
    }
}

/// Validation error returned when a template registry has ambiguous registrations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailTemplateRegistryError {
    /// The same template code was registered more than once.
    DuplicateTemplateCode {
        /// Duplicated template code.
        code: MailTemplateCode,
    },
    /// A variable key is empty for a template.
    EmptyVariableKey {
        /// Template code containing the empty variable key.
        template_code: MailTemplateCode,
    },
    /// The same variable key was registered more than once for one template.
    DuplicateVariableKey {
        /// Template code containing the duplicated variable key.
        template_code: MailTemplateCode,
        /// Duplicated variable key.
        key: &'static str,
    },
}

impl fmt::Display for MailTemplateRegistryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateTemplateCode { code } => {
                write!(
                    formatter,
                    "mail template code `{code}` is registered more than once"
                )
            }
            Self::EmptyVariableKey { template_code } => write!(
                formatter,
                "mail template `{template_code}` contains an empty variable key"
            ),
            Self::DuplicateVariableKey { template_code, key } => write!(
                formatter,
                "mail template `{template_code}` registers variable `{key}` more than once"
            ),
        }
    }
}

impl Error for MailTemplateRegistryError {}

fn validate_definitions<'a, I>(definitions: I) -> Result<(), MailTemplateRegistryError>
where
    I: IntoIterator<Item = &'a MailTemplateDefinition>,
{
    let mut template_codes = HashSet::new();

    for definition in definitions {
        if !template_codes.insert(&definition.code) {
            return Err(MailTemplateRegistryError::DuplicateTemplateCode {
                code: definition.code.clone(),
            });
        }

        let mut variable_keys = HashSet::new();
        for variable in definition.variables {
            if variable.key.is_empty() {
                return Err(MailTemplateRegistryError::EmptyVariableKey {
                    template_code: definition.code.clone(),
                });
            }
            if !variable_keys.insert(variable.key) {
                return Err(MailTemplateRegistryError::DuplicateVariableKey {
                    template_code: definition.code.clone(),
                    key: variable.key,
                });
            }
        }
    }

    Ok(())
}
