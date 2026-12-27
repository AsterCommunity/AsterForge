//! Helpers shared by the external sign-in tests: reading accounts, audit scalars, links and the
//! provider policy, and the mail-step page's link format.

use super::*;

pub(super) async fn account_by(world: &World, email: &str) -> Account {
    world
        .accounts
        .find_by_email_in(&world.db, &NormalizedEmail::parse(email).expect("email"))
        .await
        .expect("find")
        .expect("an account")
}

pub(super) async fn has_password(world: &World, id: AccountId) -> bool {
    world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            format!(
                "SELECT password_hash FROM aster_forge_auth_accounts WHERE id = {}",
                id.get()
            ),
        ))
        .await
        .expect("query")
        .expect("a row")
        .try_get_by_index::<Option<String>>(0)
        .expect("hash")
        .is_some()
}

/// One value `sql` reads.
pub(super) async fn scalar<T: sea_orm::TryGetable>(world: &World, sql: String) -> T {
    world
        .db
        .query_one_raw(Statement::from_string(world.db.get_database_backend(), sql))
        .await
        .expect("query")
        .expect("a row")
        .try_get_by_index::<T>(0)
        .expect("a value")
}

/// How many identities with `subject` are linked.
pub(super) async fn links_of(world: &World, subject: &str) -> i64 {
    scalar(
        world,
        format!(
            "SELECT COUNT(*) FROM aster_forge_external_auth_identities WHERE subject = '{subject}'"
        ),
    )
    .await
}

/// How many pending flows `subject` has stored.
pub(super) async fn pending_flows_of(world: &World, subject: &str) -> i64 {
    scalar(
        world,
        format!(
            "SELECT COUNT(*) FROM aster_forge_external_auth_pending_flows WHERE subject = '{subject}'"
        ),
    )
    .await
}

/// The provider address the pending flow of `subject` kept (m2: only one the provider vouches
/// for).
pub(super) async fn pending_email_of(world: &World, subject: &str) -> Option<String> {
    scalar(
        world,
        format!(
            "SELECT provider_email FROM aster_forge_external_auth_pending_flows \
             WHERE subject = '{subject}'"
        ),
    )
    .await
}

/// The test product's mail-step page.
pub(super) const LINK_PAGE: crate::flows::LinkPage =
    crate::flows::LinkPage::new("/auth/external/confirm");

/// A link URL's origin and fragment, after checking its page.
pub(super) fn split_link(url: &str) -> (&str, &str) {
    url.split_once("/auth/external/confirm#")
        .expect("the origin, the page, then the fragment")
}

/// The origin of a link URL.
pub(super) fn origin_of(url: &str) -> String {
    split_link(url).0.to_owned()
}

/// The value of `key` in a link URL's fragment.
pub(super) fn fragment_value(url: &str, key: &str) -> String {
    split_link(url)
        .1
        .split('&')
        .find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
        .expect("the key")
        .to_owned()
}
