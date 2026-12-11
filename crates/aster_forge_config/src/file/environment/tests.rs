use super::EnvironmentKeys;

const KEY: &[&str] = &["auth", "mfa_secret_key"];

fn keys(names: &[&str]) -> EnvironmentKeys {
    EnvironmentKeys::from_names("ASTER", names.iter().copied())
}

/// Every spelling config-rs reads as `auth.mfa_secret_key`.
#[test]
fn every_spelling_config_rs_reads_sets_the_key() {
    for name in [
        "ASTER__AUTH__MFA_SECRET_KEY",
        "aster__auth__mfa_secret_key",
        "Aster__Auth__Mfa_Secret_Key",
        "ASTER__auth__MFA_secret_KEY",
        "ASTER__AUTH.MFA_SECRET_KEY",
        "aster__auth.mfa_secret_key",
    ] {
        assert!(keys(&[name]).sets(KEY), "{name}");
    }
}

/// Names config-rs does not read as the key.
#[test]
fn other_names_do_not_set_the_key() {
    for name in [
        // The prefix needs the separator: config-rs skips these.
        "ASTER_AUTH__MFA_SECRET_KEY",
        "ASTER.AUTH.MFA_SECRET_KEY",
        "ASTERAUTH__MFA_SECRET_KEY",
        "OTHER__AUTH__MFA_SECRET_KEY",
        // Another key.
        "ASTER__AUTH__MFA_SECRET_KEY_OLD",
        "ASTER__AUTH__MASTER_KEY",
        "ASTER__AUTH_MFA_SECRET_KEY",
        // Three underscores: `__` then `_`, so `auth._mfa_secret_key`.
        "ASTER__AUTH___MFA_SECRET_KEY",
        // Only the table.
        "ASTER__AUTH",
    ] {
        assert!(!keys(&[name]).sets(KEY), "{name}");
    }
}

/// A variable below a key sets it, as a table: renaming `[old]` must refuse `ASTER__OLD__X`.
#[test]
fn a_variable_below_a_table_sets_the_table() {
    let set = keys(&["ASTER__OLD__VALUE"]);
    assert!(set.sets(&["old"]));
    assert!(set.sets(&["old", "value"]));
    assert!(!set.sets(&["ol"]));
    assert!(!set.sets(&["old", "value", "deeper"]));
}

/// Unicode lowercasing, as `str::to_lowercase` (config-rs's) does it. A path with a non-ASCII
/// letter does not parse, so config-rs sets it as one literal top-level key. A name that is not
/// Unicode is skipped.
#[test]
fn lowercasing_literal_keys_and_non_unicode_names() {
    let set = keys(&["ASTER__\u{c9}TAT__KEY"]);
    assert!(!set.sets(&["\u{e9}tat", "key"]));
    assert!(!set.sets(&["\u{e9}tat"]));
    assert!(set.sets(&["\u{e9}tat.key"]));
    // Keys are case-sensitive and variables only set lowercase ones.
    assert!(!keys(&["ASTER__AUTH__MFA_SECRET_KEY"]).sets(&["AUTH", "MFA_SECRET_KEY"]));
    assert!(!keys(&["ASTER__AUTH__KEY"]).sets(&["Auth", "Key"]));
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        let invalid = std::ffi::OsString::from_vec(b"ASTER__AUTH__MFA_SECRET_KEY\xff".to_vec());
        assert_eq!(
            EnvironmentKeys::from_names("ASTER", [invalid]),
            EnvironmentKeys::default()
        );
    }
}

/// An array subscript sets an element of the key, as config-rs's path parser reads it.
#[test]
fn array_subscripts_set_their_array() {
    for name in [
        "ASTER__OLD[0]",
        "ASTER__OLD[ -1 ]",
        "aster__old[0].name",
        "ASTER__OLD[0]__NAME",
        "ASTER__OLD[0][1]",
    ] {
        assert!(keys(&[name]).sets(&["old"]), "{name}");
    }
    assert!(!keys(&["ASTER__OLD[0].NAME"]).sets(&["old", "name"]));
    for name in [
        // Another key.
        "ASTER__OLDER[0]",
        // Not a subscript: one literal key `old[x]`, `old[]` or `old[0`.
        "ASTER__OLD[X]",
        "ASTER__OLD[]",
        "ASTER__OLD[0",
        "ASTER__OLD[0]X",
    ] {
        assert!(!keys(&[name]).sets(&["old"]), "{name}");
    }
}

/// An empty segment does not parse either: `a..b` is one literal key.
#[test]
fn an_empty_segment_is_a_literal_key() {
    let set = keys(&["ASTER__OLD____VALUE"]);
    assert!(!set.sets(&["old"]));
    assert!(set.sets(&["old..value"]));
}

/// The prefix matches in any case too.
#[test]
fn the_prefix_is_case_insensitive() {
    let set = EnvironmentKeys::from_names("aster", ["ASTER__AUTH__MFA_SECRET_KEY"]);
    assert!(set.sets(KEY));
}

fn collisions(names: &[&str]) -> Vec<(String, Vec<String>)> {
    keys(names)
        .collisions()
        .map(|collision| {
            (
                collision.key().to_string(),
                collision
                    .names()
                    .iter()
                    .map(|name| (*name).to_owned())
                    .collect(),
            )
        })
        .collect()
}

const NO_COLLISIONS: [(String, Vec<String>); 0] = [];

fn collision(key: &str, names: &[&str]) -> (String, Vec<String>) {
    (
        key.to_owned(),
        names.iter().map(|name| (*name).to_owned()).collect(),
    )
}

/// Every pair of spellings config-rs reads as one key collides (the issue's repro is the first).
#[test]
fn two_spellings_of_one_key_collide() {
    for other in [
        "aster__auth.jwt_secret",
        "aster__auth__jwt_secret",
        "Aster__Auth__Jwt_Secret",
        "ASTER__AUTH.JWT_SECRET",
    ] {
        assert_eq!(
            collisions(&["ASTER__AUTH__JWT_SECRET", other]),
            [{
                let mut names = ["ASTER__AUTH__JWT_SECRET", other];
                names.sort_unstable();
                collision("auth.jwt_secret", &names)
            }],
            "{other}"
        );
    }
    // Three spellings are one collision naming all three, sorted.
    assert_eq!(
        collisions(&[
            "aster__auth.jwt_secret",
            "ASTER__AUTH__JWT_SECRET",
            "Aster__Auth__Jwt_Secret"
        ]),
        [collision(
            "auth.jwt_secret",
            &[
                "ASTER__AUTH__JWT_SECRET",
                "Aster__Auth__Jwt_Secret",
                "aster__auth.jwt_secret"
            ]
        )]
    );
}

/// Different keys, names outside the prefix and one name given twice do not collide.
#[test]
fn distinct_keys_and_ignored_names_do_not_collide() {
    assert_eq!(
        collisions(&[
            "ASTER__AUTH__JWT_SECRET",
            "ASTER__AUTH__MASTER_KEY",
            "ASTER__AUTH__JWT_SECRET_OLD",
            "ASTER__SERVER__PORT",
            // Not read by config-rs under this prefix.
            "ASTER_AUTH__JWT_SECRET",
            "OTHER__AUTH__JWT_SECRET",
            // Three underscores: `auth._jwt_secret`, another key.
            "ASTER__AUTH___JWT_SECRET",
        ]),
        NO_COLLISIONS
    );
    assert_eq!(
        collisions(&["ASTER__AUTH__JWT_SECRET", "ASTER__AUTH__JWT_SECRET"]),
        NO_COLLISIONS
    );
    assert_eq!(collisions(&[]), NO_COLLISIONS);
}

/// A key and something below it collide at the outer key: config-rs sets both in iteration
/// order, so whether the table or the value wins is random. Siblings below one table do not.
#[test]
fn a_key_and_a_key_below_it_collide_at_the_outer_key() {
    assert_eq!(
        collisions(&[
            "ASTER__OLD",
            "ASTER__OLD__X",
            "ASTER__OLD[0]",
            "ASTER__OTHER"
        ]),
        [collision(
            "old",
            &["ASTER__OLD", "ASTER__OLD[0]", "ASTER__OLD__X"]
        )]
    );
    assert_eq!(
        collisions(&[
            "ASTER__DB__HOST",
            "ASTER__DB__PORT",
            "ASTER__DB__POOL__SIZE"
        ]),
        NO_COLLISIONS
    );
    // Nested: `db.pool` and `db.pool.size` collide; `db.host` stays out of it.
    assert_eq!(
        collisions(&[
            "ASTER__DB__HOST",
            "ASTER__DB__POOL",
            "ASTER__DB__POOL__SIZE"
        ]),
        [collision(
            "db.pool",
            &["ASTER__DB__POOL", "ASTER__DB__POOL__SIZE"]
        )]
    );
    // `old` and `older` share a prefix of characters, not of segments.
    assert_eq!(
        collisions(&["ASTER__OLD", "ASTER__OLDER__X"]),
        NO_COLLISIONS
    );
    // Elements of one array: `old[0]` and `old[0].name` collide, `old[1]` does not join them.
    assert_eq!(
        collisions(&["ASTER__OLD[0]", "aster__old[0].name", "ASTER__OLD[1]"]),
        [collision(
            "old[0]",
            &["ASTER__OLD[0]", "aster__old[0].name"]
        )]
    );
    // Separate groups are reported separately, in key order.
    assert_eq!(
        collisions(&[
            "ASTER__B",
            "ASTER__A__X",
            "aster__b",
            "ASTER__A",
            "ASTER__C"
        ]),
        [
            collision("a", &["ASTER__A", "ASTER__A__X"]),
            collision("b", &["ASTER__B", "aster__b"])
        ]
    );
}

/// Names that do not parse are literal top-level keys: they collide only with the same literal
/// key, never with the path they look like (Drive's old normalizer conflated these).
#[test]
fn literal_keys_collide_only_with_themselves() {
    assert_eq!(collisions(&["ASTER__OLD[X]", "ASTER__OLD"]), NO_COLLISIONS);
    assert_eq!(
        collisions(&["ASTER__OLD____VALUE", "ASTER__OLD__VALUE"]),
        NO_COLLISIONS
    );
    assert_eq!(
        collisions(&["ASTER__OLD[X]", "aster__old[x]"]),
        [collision("old[x]", &["ASTER__OLD[X]", "aster__old[x]"])]
    );
    assert_eq!(
        collisions(&["ASTER__\u{c9}TAT__KEY", "aster__\u{e9}tat.key"]),
        [collision(
            "\u{e9}tat.key",
            &["ASTER__\u{c9}TAT__KEY", "aster__\u{e9}tat.key"]
        )]
    );
}

/// The message names the variables and the key; `sets` still answers for every variable.
#[test]
fn the_collision_message_and_sets_agree() {
    let set = keys(&["ASTER__OLD", "aster__old[0]", "ASTER__OLD__X"]);
    let collision = set.collisions().next().unwrap();
    assert_eq!(
        collision.to_string(),
        "the environment variables ASTER__OLD, ASTER__OLD__X and aster__old[0] collide on old; \
         keep one"
    );
    assert!(set.sets(&["old"]));
    assert!(set.sets(&["old", "x"]));
    assert_eq!(set.collisions().count(), 1);
}

/// A negative subscript counts from the end of an array whose length the names do not tell, so
/// it may be any element: it collides with every non-negative one, and links them into one
/// collision. Two non-negative or two negative subscripts are distinct elements.
#[test]
fn negative_subscripts_may_alias_any_element() {
    assert_eq!(
        collisions(&["ASTER__OLD[-1]", "ASTER__OLD[0]"]),
        [collision("old[-1]", &["ASTER__OLD[-1]", "ASTER__OLD[0]"])]
    );
    // `[-1]` links `[0]` and `[1]`, which do not collide on their own.
    assert_eq!(
        collisions(&["ASTER__OLD[0]", "ASTER__OLD[1]"]),
        NO_COLLISIONS
    );
    assert_eq!(
        collisions(&["ASTER__OLD[0]", "ASTER__OLD[1]", "ASTER__OLD[-1]"]),
        [collision(
            "old[-1]",
            &["ASTER__OLD[-1]", "ASTER__OLD[0]", "ASTER__OLD[1]"]
        )]
    );
    assert_eq!(
        collisions(&["ASTER__OLD[-1]", "ASTER__OLD[-2]"]),
        NO_COLLISIONS
    );
    // `[0]` links two keys that came before it, each in its own group so far: the groups merge
    // into one collision, named by the first key.
    assert_eq!(
        collisions(&["ASTER__OLD[-2]", "ASTER__OLD[-1]", "ASTER__OLD[0]"]),
        [collision(
            "old[-2]",
            &["ASTER__OLD[-1]", "ASTER__OLD[-2]", "ASTER__OLD[0]"]
        )]
    );
    // Below an element too, and only within one array.
    assert_eq!(
        collisions(&["ASTER__OLD[-1].NAME", "aster__old[2].name"]),
        [collision(
            "old[-1].name",
            &["ASTER__OLD[-1].NAME", "aster__old[2].name"]
        )]
    );
    assert_eq!(
        collisions(&["ASTER__OLD[-1].NAME", "ASTER__OLD[2].PATH"]),
        NO_COLLISIONS
    );
    assert_eq!(
        collisions(&["ASTER__OLD[-1]", "ASTER__OTHER[0]"]),
        NO_COLLISIONS
    );
    // The whole array and a negative element: the array is first in key order.
    assert_eq!(
        collisions(&["ASTER__OLD", "ASTER__OLD[-1]"]),
        [collision("old", &["ASTER__OLD", "ASTER__OLD[-1]"])]
    );
}
