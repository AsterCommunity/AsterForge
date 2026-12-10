//! A registry whose settings are declared by domain: groups in child modules, listed by the
//! registry their parent module declares.

use std::collections::HashMap;

use crate::system::ConfigValueLookup;

mod product {
    crate::define_config_registry! {
        /// The product's settings, declared by its domains.
        pub static REGISTRY: ConfigRegistry<Product> = [site::SITE, auth::AUTH, mail::MAIL];
    }

    pub mod site {
        use super::Product;

        crate::define_config_group! {
            pub const SITE: ConfigGroup<Product>;
            pub const SITE_NAME: String = ("site_name", || "Aster".to_owned()).in_category("site");
            pub const SIGNUP_OPEN: bool = ("signup_open", || true).in_category("site");
        }
    }

    pub mod auth {
        use aster_forge_utils::setting::Switch;

        use super::Product;
        use super::site::SIGNUP_OPEN;
        use crate::ConfigCoreError;
        use crate::system::ConfigValueLookup;

        /// Refuses an invitation-only switch while sign-up is closed: reads a key of another
        /// group of the same registry.
        fn needs_signup(
            lookup: &dyn ConfigValueLookup<Product>,
            key: &str,
            value: &str,
        ) -> crate::Result<()> {
            let open = SIGNUP_OPEN
                .read(lookup)
                .map_err(|error| ConfigCoreError::rejected_value(key, error))?;
            if value == "true" && !open {
                return Err(ConfigCoreError::rejected_value(key, SignupClosed));
            }
            Ok(())
        }

        #[derive(Debug, thiserror::Error)]
        #[error("sign-up is closed")]
        struct SignupClosed;

        crate::define_config_group! {
            pub(in crate::system::registry::tests) const AUTH: ConfigGroup<Product>;
            pub const INVITE_ONLY: Switch = ("invite_only", || Switch::from(false))
                .validated_with(needs_signup);
        }
    }

    pub mod mail {
        use super::Product;

        crate::define_config_group! {
            pub(crate) const MAIL: ConfigGroup<Product>;
            pub const SENDER: String = ("mail_sender", String::new).in_category("mail");
        }
    }
}

/// Every group's definitions, group by group in the listed order, each in declaration order.
#[test]
fn the_registry_holds_every_group_in_listed_order() {
    let keys: Vec<_> = product::REGISTRY
        .definitions()
        .map(super::super::ConfigDefinition::key)
        .collect();
    assert_eq!(
        keys,
        ["site_name", "signup_open", "invite_only", "mail_sender"]
    );
    assert_eq!(product::REGISTRY.definitions().len(), 4);
    for key in keys {
        assert!(product::REGISTRY.contains_key(key), "{key}");
    }
    assert_eq!(
        product::REGISTRY
            .default_seed_records()
            .unwrap()
            .into_iter()
            .map(|row| row.key)
            .collect::<Vec<_>>(),
        ["site_name", "signup_open", "invite_only", "mail_sender"]
    );
}

/// A group's key reads the registry's values, and its validator reads another group's key.
#[test]
fn a_group_reads_and_validates_against_the_other_groups() {
    let closed = product::REGISTRY.lookup(HashMap::from([(
        "signup_open".to_owned(),
        "false".to_owned(),
    )]));
    assert!(!product::site::SIGNUP_OPEN.read(&closed).unwrap());
    assert!(
        product::REGISTRY
            .normalize_value(&closed, "invite_only", "true")
            .is_err()
    );
    let open = product::REGISTRY.lookup(HashMap::<String, String>::new());
    assert_eq!(
        product::REGISTRY
            .normalize_value(&open, "invite_only", " true ")
            .unwrap()
            .as_str(),
        "true"
    );
    assert_eq!(product::site::SITE_NAME.read(&open).unwrap(), "Aster");
    let _: &dyn ConfigValueLookup<product::Product> = &open;
}

/// A checked value of a later group carries its index in the whole registry, which names its
/// own definition: the store finds the definition by that index.
#[test]
fn a_checked_value_indexes_the_whole_registry() {
    let lookup = product::REGISTRY.lookup(HashMap::<String, String>::new());
    for (index, key) in ["site_name", "signup_open", "invite_only", "mail_sender"]
        .into_iter()
        .enumerate()
    {
        let checked = product::REGISTRY
            .normalize_value(&lookup, key, "true")
            .unwrap();
        assert_eq!(checked.index(), index, "{key}");
        #[cfg(feature = "store")]
        assert_eq!(
            super::super::StoreRegistry::definition_at(&product::REGISTRY, index)
                .map(super::super::ConfigDefinition::key),
            Some(key)
        );
    }
    #[cfg(feature = "store")]
    assert!(super::super::StoreRegistry::definition_at(&product::REGISTRY, 4).is_none());
}
