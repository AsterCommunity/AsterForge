//! Lists of accounts: what a product filters them by, a set of ids it contributes, the order and
//! cursor of a page, and what a page and a label hold.
//!
//! One side orders and pages; the other contributes a set of account ids:
//!
//! - **Forge orders** (a sort key of the account table): [`AccountStore::page_in`] with an
//!   [`AccountFilter`], and an [`AccountScope`] for the product's own conditions (a role, a team).
//! - **The product orders** (a column of its own, say storage used): its own query, with
//!   [`AccountFilter::restrict`] on its account column, then [`AccountStore::find_many_in`] for
//!   the account fields of the page.
//!
//! Every list sees live accounts only. Run the count, the page and the product's own reads in one
//! `aster_forge_db::transaction::with_read_snapshot`, so they agree.
//!
//! [`AccountStore::page_in`]: super::AccountStore::page_in
//! [`AccountStore::find_many_in`]: super::AccountStore::find_many_in

use aster_forge_db::sort::SortOrder;
use chrono::{DateTime, Utc};
use sea_orm::Condition;
use sea_orm::sea_query::{IntoColumnRef, SelectStatement};

use super::model::{Account, AccountStatus, DeletedAccount};
use super::rows;
use crate::{AccountId, AccountPublicId};

/// The largest page [`AccountStore::page_in`](super::AccountStore::page_in) and
/// [`AccountStore::page_deleted_in`](super::AccountStore::page_deleted_in) return.
pub const PAGE_LIMIT_MAX: u64 = 100;

/// The longest search term, in bytes: the longest address.
pub const SEARCH_TERM_MAX_BYTES: usize = 254;

/// [`EmailStanding`](super::EmailStanding) without the time of the proof: what an administrator
/// filters accounts by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StandingKind {
    /// Registered and not activated yet.
    AwaitingActivation,
    /// Prepared and not claimed yet.
    AwaitingClaim,
    /// Nobody vouched for the address.
    Unchecked,
    /// Accepted without a mail.
    Assumed,
    /// Proven by its owner.
    Proven,
}

impl StandingKind {
    /// The stored and logged name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AwaitingActivation => "awaiting_activation",
            Self::AwaitingClaim => "awaiting_claim",
            Self::Unchecked => "unchecked",
            Self::Assumed => "assumed",
            Self::Proven => "proven",
        }
    }
}

/// Which columns an [`AccountSearch`] looks in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SearchFields {
    Username,
    UsernameOrEmail,
}

/// A substring search over usernames, or usernames and addresses. The stored values are
/// lowercase, so the term is lowercased once; `%`, `_` and `\` in it match themselves.
///
/// The search scans the live accounts (one row per user); there is no search index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountSearch {
    pub(super) term: String,
    pub(super) fields: SearchFields,
}

impl AccountSearch {
    /// Usernames or addresses that contain `term`. `None` for a term that is empty after
    /// trimming, or longer than [`SEARCH_TERM_MAX_BYTES`].
    #[must_use]
    pub fn username_or_email(term: &str) -> Option<Self> {
        Self::new(term, SearchFields::UsernameOrEmail)
    }

    /// Usernames that contain `term`. `None` as for [`Self::username_or_email`].
    #[must_use]
    pub fn username(term: &str) -> Option<Self> {
        Self::new(term, SearchFields::Username)
    }

    fn new(term: &str, fields: SearchFields) -> Option<Self> {
        let term = term.trim();
        if term.is_empty() || term.len() > SEARCH_TERM_MAX_BYTES {
            return None;
        }
        Some(Self {
            term: term.to_lowercase(),
            fields,
        })
    }
}

/// What a list or a count keeps of the live accounts. Every condition that is set must hold; the
/// default keeps them all.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountFilter {
    /// Only accounts with this status.
    pub status: Option<AccountStatus>,
    /// Only accounts whose address has this standing.
    pub standing: Option<StandingKind>,
    /// Only accounts the search finds.
    pub search: Option<AccountSearch>,
}

impl AccountFilter {
    /// `column IN (SELECT id FROM <accounts> WHERE <live> AND <filter>)`, for the product's own
    /// query over a column that holds account ids: the list the product orders itself.
    ///
    /// ```ignore
    /// let ids = users::Entity::find()
    ///     .filter(filter.restrict(users::Column::Id))
    ///     .order_by_desc(users::Column::StorageUsed)
    ///     .limit(50)
    ///     .all(&snapshot)
    ///     .await?;
    /// ```
    #[must_use]
    pub fn restrict(&self, column: impl IntoColumnRef) -> Condition {
        rows::restrict(self, column)
    }
}

/// A set of account ids from the product's own tables (`SELECT id FROM users WHERE role = ?`,
/// `SELECT user_id FROM team_members WHERE team_id = ?`), for a list Forge orders. The query
/// must select exactly one column of account ids.
///
/// It becomes `id IN (<select>)` beside the live filter and the [`AccountFilter`], and nothing
/// else: it cannot widen the list to deleted accounts, add a column or change the order.
#[derive(Clone, Debug)]
pub struct AccountScope(SelectStatement);

impl AccountScope {
    /// The accounts whose id `select` returns.
    #[must_use]
    pub const fn ids(select: SelectStatement) -> Self {
        Self(select)
    }

    pub(super) fn into_select(self) -> SelectStatement {
        self.0
    }
}

/// The column a page of accounts is sorted by; ties are broken by the id in the same direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountSortKey {
    /// The id alone.
    Id,
    /// The username.
    Username,
    /// The address.
    Email,
    /// The status (`active` before `disabled` ascending).
    Status,
    /// The creation time.
    CreatedAt,
}

/// The order of a page: a sort key and its direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccountOrder {
    /// The sort key.
    pub key: AccountSortKey,
    /// The direction of the key and of the id that breaks ties.
    pub direction: SortOrder,
}

impl Default for AccountOrder {
    /// Newest first: the creation time, then the id, descending.
    fn default() -> Self {
        Self {
            key: AccountSortKey::CreatedAt,
            direction: SortOrder::Desc,
        }
    }
}

/// An account's value of one [`AccountSortKey`]. The variant names the key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountSortValue {
    /// [`AccountSortKey::Id`]: the id alone orders the accounts.
    Id,
    /// [`AccountSortKey::Username`].
    Username(String),
    /// [`AccountSortKey::Email`].
    Email(String),
    /// [`AccountSortKey::Status`].
    Status(AccountStatus),
    /// [`AccountSortKey::CreatedAt`].
    CreatedAt(DateTime<Utc>),
}

impl AccountSortValue {
    /// The key this is a value of.
    #[must_use]
    pub const fn key(&self) -> AccountSortKey {
        match self {
            Self::Id => AccountSortKey::Id,
            Self::Username(_) => AccountSortKey::Username,
            Self::Email(_) => AccountSortKey::Email,
            Self::Status(_) => AccountSortKey::Status,
            Self::CreatedAt(_) => AccountSortKey::CreatedAt,
        }
    }

    fn of(key: AccountSortKey, account: &Account) -> Self {
        match key {
            AccountSortKey::Id => Self::Id,
            AccountSortKey::Username => Self::Username(account.username().to_owned()),
            AccountSortKey::Email => Self::Email(account.email().to_owned()),
            AccountSortKey::Status => Self::Status(account.status()),
            AccountSortKey::CreatedAt => Self::CreatedAt(account.created_at()),
        }
    }
}

/// A position in one [`AccountOrder`]: the next page holds the accounts strictly after the one
/// whose sort value is `value` and whose id is `id`. It is valid only in the order it was made in
/// ([`Self::order`]). A product that sends it to a client encodes the three fields and builds it
/// again from them; the username and address in a value are the client's to see anyway, since the
/// page showed them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountCursor {
    /// The direction of the order.
    pub direction: SortOrder,
    /// The sort value of the last account of the previous page.
    pub value: AccountSortValue,
    /// Its id.
    pub id: AccountId,
}

impl AccountCursor {
    pub(super) fn at(order: AccountOrder, account: &Account) -> Self {
        Self {
            direction: order.direction,
            value: AccountSortValue::of(order.key, account),
            id: account.id(),
        }
    }

    /// The order this cursor is a position in.
    #[must_use]
    pub const fn order(&self) -> AccountOrder {
        AccountOrder {
            key: self.value.key(),
            direction: self.direction,
        }
    }
}

/// One page of [`AccountStore::page_in`](super::AccountStore::page_in).
#[derive(Clone, Debug)]
pub struct AccountPageQuery<'a> {
    /// The accounts to list.
    pub filter: &'a AccountFilter,
    /// The product's set of ids the accounts must be in, if any.
    pub scope: Option<AccountScope>,
    /// The order.
    pub order: AccountOrder,
    /// The page size, clamped to `1..=`[`PAGE_LIMIT_MAX`].
    pub limit: u64,
    /// `None` for the first page, else the previous page's [`AccountPage::next_cursor`], a
    /// position in `order`.
    pub cursor: Option<&'a AccountCursor>,
}

/// A page of live accounts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountPage {
    /// The accounts, in the query's order.
    pub items: Vec<Account>,
    /// Every account the filter and scope keep; the cursor does not change it.
    pub total: u64,
    /// Where the next page starts; `None` on the last page.
    pub next_cursor: Option<AccountCursor>,
}

impl AccountPage {
    /// The ids of the page's accounts, in order: for the product's reads of its own rows.
    #[must_use]
    pub fn ids(&self) -> Vec<AccountId> {
        self.items.iter().map(Account::id).collect()
    }
}

/// A position in the list of deleted accounts, newest deletion first: the next page holds the
/// accounts deleted strictly before `deleted_at`, or then with a smaller id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeletedCursor {
    /// When the last account of the previous page was deleted.
    pub deleted_at: DateTime<Utc>,
    /// Its id.
    pub id: AccountId,
}

/// A page of [`AccountStore::page_deleted_in`](super::AccountStore::page_deleted_in).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeletedPage {
    /// The deleted accounts, newest deletion first.
    pub items: Vec<DeletedAccount>,
    /// Every deleted account.
    pub total: u64,
    /// Where the next page starts; `None` on the last page.
    pub next_cursor: Option<DeletedCursor>,
}

/// What history shows for an account, live or deleted: the name an audit entry or a share was
/// made under. `Debug` hides the username.
#[derive(Clone, PartialEq, Eq)]
pub struct AccountLabel {
    /// The id.
    pub id: AccountId,
    /// The public id.
    pub public_id: AccountPublicId,
    /// The username, or the released name of a deleted account.
    pub username: String,
    /// Whether the account is deleted.
    pub deleted: bool,
}

impl std::fmt::Debug for AccountLabel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AccountLabel")
            .field("id", &self.id)
            .field("deleted", &self.deleted)
            .finish_non_exhaustive()
    }
}
