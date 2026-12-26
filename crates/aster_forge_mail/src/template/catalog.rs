//! The template catalog: variable metadata, template definitions, and the catalog products
//! build from registrars, validated when it is built.

use std::collections::HashSet;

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

/// The product's mail templates, built from its subsystems' registrars and validated when built
/// (one code per template, one key per variable): the one template registry (#615). Build it
/// once at startup, so an invalid registration refuses to start.
///
/// Products still own template codes, default subject/body content, runtime configuration keys,
/// payload types, URLs, and localization. This crate only provides the shared mechanics around a
/// registered template catalog: variable metadata, placeholder substitution, and text fallback
/// generation. Placeholder values are inserted as they are given; a product escapes its own
/// HTML values with `aster_forge_utils::html::escape_html` before rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailTemplateCatalog {
    definitions: Vec<&'static MailTemplateDefinition>,
}

/// Function exported by a product subsystem to register its mail templates.
pub type MailTemplateRegistrar = fn(&mut MailTemplateCatalogBuilder);

impl MailTemplateCatalog {
    /// Builds the catalog from subsystem registrar functions, in order.
    ///
    /// Each registrar receives the same builder and can add one or more static template
    /// definitions. This keeps product bootstrapping declarative without forcing subsystems to
    /// share a concrete registry type.
    ///
    /// # Errors
    ///
    /// Returns [`MailTemplateCatalogError`] when any registrar adds an invalid or duplicate
    /// template.
    pub fn from_registrars(
        registrars: &[MailTemplateRegistrar],
    ) -> Result<Self, MailTemplateCatalogError> {
        Ok(Self {
            definitions: collect_and_validate(registrars)?,
        })
    }

    /// Runs the registrars and validates their definitions without keeping the catalog: the
    /// validate-only entry point for a product that builds the catalog lazily (`OnceLock`) and
    /// wants an invalid registration to refuse startup before anything uses it.
    ///
    /// It applies the same rules as [`Self::from_registrars`], which is
    /// `from_registrars(registrars).map(|_| ())`: a catalog that passes here builds there.
    ///
    /// # Errors
    ///
    /// Returns [`MailTemplateCatalogError`] when any registrar adds an invalid or duplicate
    /// template.
    pub fn validate_registrars(
        registrars: &[MailTemplateRegistrar],
    ) -> Result<(), MailTemplateCatalogError> {
        collect_and_validate(registrars).map(|_| ())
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

/// What a [`MailTemplateRegistrar`] adds its templates to; only
/// [`MailTemplateCatalog::from_registrars`] makes one.
#[derive(Debug)]
pub struct MailTemplateCatalogBuilder {
    definitions: Vec<&'static MailTemplateDefinition>,
}

impl MailTemplateCatalogBuilder {
    /// Registers a subsystem's definitions, in order. A subsystem with one template registers a
    /// one-element `static` array: a `MailTemplateDefinition` constant is not promoted to
    /// `'static`, because its code may own a string.
    pub fn register_all(&mut self, definitions: &'static [MailTemplateDefinition]) -> &mut Self {
        self.definitions.extend(definitions.iter());
        self
    }
}

/// Why [`MailTemplateCatalog::from_registrars`] refused the registrations. `Display` names the
/// template code and variable key: both are the product's own constants.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MailTemplateCatalogError {
    /// The same template code was registered more than once.
    #[error("mail template code `{code}` is registered more than once")]
    DuplicateTemplateCode {
        /// Duplicated template code.
        code: MailTemplateCode,
    },
    /// A variable key is empty for a template.
    #[error("mail template `{template_code}` contains an empty variable key")]
    EmptyVariableKey {
        /// Template code containing the empty variable key.
        template_code: MailTemplateCode,
    },
    /// The same variable key was registered more than once for one template.
    #[error("mail template `{template_code}` registers variable `{key}` more than once")]
    DuplicateVariableKey {
        /// Template code containing the duplicated variable key.
        template_code: MailTemplateCode,
        /// Duplicated variable key.
        key: &'static str,
    },
}

/// Runs each registrar on a fresh builder and validates what they added, returning the
/// definitions in registration order.
fn collect_and_validate(
    registrars: &[MailTemplateRegistrar],
) -> Result<Vec<&'static MailTemplateDefinition>, MailTemplateCatalogError> {
    let mut builder = MailTemplateCatalogBuilder {
        definitions: Vec::new(),
    };
    for registrar in registrars {
        registrar(&mut builder);
    }
    validate_definitions(builder.definitions.iter().copied())?;
    Ok(builder.definitions)
}

fn validate_definitions<'a, I>(definitions: I) -> Result<(), MailTemplateCatalogError>
where
    I: IntoIterator<Item = &'a MailTemplateDefinition>,
{
    let mut template_codes = HashSet::new();

    for definition in definitions {
        if !template_codes.insert(&definition.code) {
            return Err(MailTemplateCatalogError::DuplicateTemplateCode {
                code: definition.code.clone(),
            });
        }

        let mut variable_keys = HashSet::new();
        for variable in definition.variables {
            if variable.key.is_empty() {
                return Err(MailTemplateCatalogError::EmptyVariableKey {
                    template_code: definition.code.clone(),
                });
            }
            if !variable_keys.insert(variable.key) {
                return Err(MailTemplateCatalogError::DuplicateVariableKey {
                    template_code: definition.code.clone(),
                    key: variable.key,
                });
            }
        }
    }

    Ok(())
}
