//! Fingerprint-addressed template naming shared by the `PostgreSQL` and `MySQL` services.
//!
//! A template database is named `<product>_tpl_<fingerprint>_<created unix seconds>` (a
//! `PostgreSQL` build in progress: `<product>_tpb_…`). The name alone carries everything
//! reclamation needs (family and creation time), so a builder that dies at any step leaves a
//! database the sweep can judge without metadata written after creation.

use crate::docker::Fnv64;

/// Version of the template layout; part of every template fingerprint, so a change to how Forge
/// builds or publishes templates never reuses an old one.
const TEMPLATE_FORMAT: &str = "forge-test-template/2";
/// Longest product name: `<product>_tpl_<16 hex>_<20 digits>` stays within `PostgreSQL`'s
/// 63-byte identifier limit.
const MAX_PRODUCT_LEN: usize = 20;
const FINGERPRINT_HEX_LEN: usize = 16;

/// Identity of a schema template.
#[derive(Clone, Copy, Debug)]
pub struct TemplateSpec<'a> {
    product: &'a str,
    fingerprint: &'a str,
}

impl<'a> TemplateSpec<'a> {
    /// `product` names the template family (`[a-z0-9]`, 1 to 20 bytes, for example
    /// `asterdrive`). `fingerprint` identifies the schema contents: typically a hash of the
    /// product's migration sources computed at build time. Forge adds its own template format
    /// version and the backend, so the producer version need not be part of it.
    ///
    /// # Panics
    ///
    /// Panics when `product` is invalid or `fingerprint` is empty.
    #[must_use]
    pub fn new(product: &'a str, fingerprint: &'a str) -> Self {
        assert!(
            !product.is_empty()
                && product.len() <= MAX_PRODUCT_LEN
                && product
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()),
            "template product must be 1-{MAX_PRODUCT_LEN} lowercase ASCII letters or digits: \
             {product:?}"
        );
        assert!(
            !fingerprint.is_empty(),
            "template fingerprint must not be empty"
        );
        Self {
            product,
            fingerprint,
        }
    }
}

/// Names of one template family (one product and fingerprint).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TemplateNames {
    /// `<product>_`, the prefix every template of the product shares.
    pub(crate) product_prefix: String,
    /// `<product>_tpl_<fingerprint>`: published templates are `<family>_<created>`.
    pub(crate) family: String,
    /// `<product>_tpb_<fingerprint>`: `PostgreSQL` builds are `<build_family>_<created>`.
    pub(crate) build_family: String,
}

impl TemplateNames {
    /// The published name of a template of this family created at `created`.
    pub(crate) fn published_at(&self, created: u64) -> String {
        format!("{}_{created}", self.family)
    }

    /// The build name of a template of this family created at `created`.
    #[cfg(any(feature = "postgres-core", test))]
    pub(crate) fn building_at(&self, created: u64) -> String {
        format!("{}_{created}", self.build_family)
    }
}

pub(crate) fn template_names(spec: &TemplateSpec<'_>, backend: &str) -> TemplateNames {
    let mut hash = Fnv64::new();
    hash.write(TEMPLATE_FORMAT);
    hash.write(backend);
    hash.write(spec.product);
    hash.write(spec.fingerprint);
    let fingerprint = format!("{:0width$x}", hash.finish(), width = FINGERPRINT_HEX_LEN);
    TemplateNames {
        product_prefix: format!("{}_", spec.product),
        family: format!("{}_tpl_{fingerprint}", spec.product),
        build_family: format!("{}_tpb_{fingerprint}", spec.product),
    }
}

/// What a template database name says about its state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TemplateKind {
    /// `_tpl_`: published (`PostgreSQL`), or published once its ready marker is set (`MySQL`).
    Published,
    /// `_tpb_`: a `PostgreSQL` build in progress, or left by a dead builder.
    Building,
}

/// A template database name, parsed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ParsedTemplate {
    pub(crate) kind: TemplateKind,
    /// The published family `<product>_tpl_<fingerprint>` (also for a build).
    pub(crate) family: String,
    /// Creation time (Unix seconds).
    pub(crate) created: u64,
}

/// Parses a database name of this product's templates; `None` for anything else.
pub(crate) fn parse_template_name(product_prefix: &str, name: &str) -> Option<ParsedTemplate> {
    let rest = name.strip_prefix(product_prefix)?;
    let (kind, rest) = rest.split_at_checked(4)?;
    let kind = match kind {
        "tpl_" => TemplateKind::Published,
        "tpb_" => TemplateKind::Building,
        _ => return None,
    };
    let (fingerprint, created) = rest.split_once('_')?;
    let valid_fingerprint = fingerprint.len() == FINGERPRINT_HEX_LEN
        && fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    let valid_created = !created.is_empty()
        && created.len() <= 20
        && created.bytes().all(|byte| byte.is_ascii_digit());
    if !(valid_fingerprint && valid_created) {
        return None;
    }
    Some(ParsedTemplate {
        kind,
        family: format!("{product_prefix}tpl_{fingerprint}"),
        created: created.parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_stable_scoped_and_fit_both_backends() {
        let spec = TemplateSpec::new("asterdrive", "migration-src-0123");
        let names = template_names(&spec, "postgres");
        assert_eq!(names, template_names(&spec, "postgres"), "deterministic");
        assert!(names.family.starts_with("asterdrive_tpl_"));
        assert!(names.build_family.starts_with("asterdrive_tpb_"));
        let longest_product = "a".repeat(MAX_PRODUCT_LEN);
        let longest = template_names(&TemplateSpec::new(&longest_product, "x"), "postgres");
        assert!(longest.published_at(u64::MAX).len() <= 63);
        assert!(longest.building_at(u64::MAX).len() <= 63);
        assert_ne!(
            names.family,
            template_names(&spec, "mysql").family,
            "backend is part of the fingerprint"
        );
        assert_ne!(
            names.family,
            template_names(
                &TemplateSpec::new("asterdrive", "migration-src-0124"),
                "postgres"
            )
            .family,
            "fingerprint change, new family"
        );
    }

    #[test]
    fn template_names_round_trip_with_their_creation_time() {
        let names = template_names(&TemplateSpec::new("asterdrive", "v1"), "postgres");
        for (name, kind) in [
            (names.published_at(1_700_000_000), TemplateKind::Published),
            (names.building_at(1_700_000_000), TemplateKind::Building),
        ] {
            assert_eq!(
                parse_template_name("asterdrive_", &name),
                Some(ParsedTemplate {
                    kind,
                    family: names.family.clone(),
                    created: 1_700_000_000,
                })
            );
        }
        assert_eq!(
            parse_template_name("asterdrive_", &names.published_at(u64::MAX))
                .map(|parsed| parsed.created),
            Some(u64::MAX)
        );
    }

    #[test]
    fn foreign_names_are_not_templates() {
        for name in [
            "asterdrive_pg_template_0123456789abcdef",
            "asterdrive_tpl_0123456789abcdef",
            "asterdrive_tpl_0123456789abcde_1700000000",
            "asterdrive_tpl_0123456789ABCDEF_1700000000",
            "asterdrive_tpl_0123456789abcdef_",
            "asterdrive_tpl_0123456789abcdef_17x",
            "asterdrive_tpl_0123456789abcdef_1700000000_x",
            "asterdrive_tpx_0123456789abcdef_1700000000",
            "other_tpl_0123456789abcdef_1700000000",
            "asterdrive_tp",
            "forge_t_1700000000_0123456789ab",
        ] {
            assert_eq!(parse_template_name("asterdrive_", name), None, "{name}");
        }
    }

    #[test]
    fn invalid_specs_are_rejected() {
        for product in ["", "Aster", "aster_drive", "aster-drive", &"a".repeat(21)] {
            assert!(
                std::panic::catch_unwind(|| TemplateSpec::new(product, "fp")).is_err(),
                "{product:?}"
            );
        }
        assert!(std::panic::catch_unwind(|| TemplateSpec::new("aster", "")).is_err());
    }
}
