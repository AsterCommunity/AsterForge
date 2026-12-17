//! [`AccountImport::fix`]: one legacy row changed so the import takes it.

use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::PreflightConnection;
use sea_orm::ConnectionTrait;
use sea_orm_migration::prelude::{Alias, Expr, ExprTrait as _, Query, SchemaManager};

use super::error::AccountFixError;
use super::report::{AccountFix, ImportProblem};
use super::source::SourceRow;
use super::{AccountImport, PublicIdSource, judge, source};
use crate::{AccountId, AccountPublicId};

impl AccountImport {
    /// Changes one legacy row so the import takes it: the operator's tool for a refusal, applied
    /// before the upgrade so nobody edits the database by hand. It runs against the live legacy
    /// schema (while [`Self::check`] may run on a copy), in one transaction: the row is locked
    /// first, a new username or address is parsed as the import would and refused when it is
    /// another row's, then the value and `updated_at` (read from `clock` after the lock) are
    /// written. A row the old version writes at the same moment without a lock on this one is
    /// not seen; run it while the old version is stopped or quiet, and [`Self::check`] again.
    ///
    /// # Errors
    ///
    /// [`AccountFixError::InvalidName`] before any database access;
    /// [`AccountFixError::AlreadyMoved`] once the legacy table was moved;
    /// [`AccountFixError::NotFound`] for an unknown id; [`AccountFixError::Refused`] when the new
    /// value would be refused; [`AccountFixError::NoPublicId`] for
    /// [`AccountFix::NewPublicId`] with generated public ids; [`AccountFixError::Clock`] for an
    /// unstorable reading; [`AccountFixError::Database`] when a statement fails. Nothing changed
    /// then.
    pub async fn fix(
        &self,
        manager: &SchemaManager<'_>,
        // `Clock`, not `TxnClock`: the raw lock on the legacy row has no witness (#622).
        clock: &Clock,
        account: AccountId,
        fix: AccountFix,
    ) -> Result<(), AccountFixError> {
        self.check_names()
            .map_err(|name| AccountFixError::InvalidName { name })?;
        if !source::not_moved(self, &PreflightConnection::new(manager)).await? {
            return Err(AccountFixError::AlreadyMoved);
        }
        let column = fix.field_column(self.public_id)?;
        with_transaction(manager.get_connection(), async |txn| {
            // The lock: the row, read for update (`SQLite` serialises the writers).
            let mut lock = Query::select();
            lock.column(Alias::new("id"))
                .from(Alias::new(self.users))
                .and_where(Expr::col(Alias::new("id")).eq(account.get()));
            #[expect(
                clippy::disallowed_methods,
                reason = "a raw statement on the product's legacy users table, named at run time: no entity, so no Model to witness the lock (#622); it runs in this fix's own with_transaction, and the one row by its id is the only lock that transaction takes"
            )]
            lock.lock_exclusive();
            if txn.query_one(&lock).await?.is_none() {
                return Err(AccountFixError::NotFound { account });
            }
            // Read after the row lock: the update below is to the row this transaction holds, so
            // nothing after the reading waits.
            let now = clock
                .now_unlocked(WaitBound::NoLock)
                .map_err(AccountFixError::Clock)?;
            // Built from `txn`, never from `manager`: the rows the new value is judged against are
            // read in this transaction, after the row lock. On `SQLite` a read through `manager`
            // fails: this transaction holds the only connection.
            let in_txn = SchemaManager::new(txn);
            let legacy = source::rows(self, &PreflightConnection::new(&in_txn)).await?;
            let value = self.new_value(&legacy, account, fix)?;
            #[expect(
                clippy::disallowed_methods,
                reason = "one legacy account row by id, under the row lock the transaction took just before"
            )]
            let mut update = Query::update();
            update
                .table(Alias::new(self.users))
                .value(Alias::new(column), Expr::val(value))
                .value(Alias::new("updated_at"), Expr::val(now))
                .and_where(Expr::col(Alias::new("id")).eq(account.get()));
            txn.execute(&update).await?;
            Ok::<_, AccountFixError>(())
        })
        .await?;
        aster_forge_logging::info!(
            table = self.users,
            account = account.get(),
            column,
            "legacy account fixed"
        );
        Ok(())
    }

    /// The stored value `fix` writes, parsed and checked against the other legacy rows.
    fn new_value(
        &self,
        legacy: &[SourceRow],
        account: AccountId,
        fix: AccountFix,
    ) -> Result<sea_orm::Value, AccountFixError> {
        let others = || legacy.iter().filter(|row| row.id != account.get());
        let taken = |holder: Option<&SourceRow>| match holder {
            Some(by) => Err(AccountFixError::Refused {
                problem: ImportProblem::Taken {
                    by: AccountId::new(by.id),
                },
            }),
            None => Ok(()),
        };
        Ok(match fix {
            AccountFix::Username(name) => {
                let name = judge::username(self.policy, Some(&name))
                    .map_err(|problem| AccountFixError::Refused { problem })?;
                taken(others().find(|row| {
                    judge::username(self.policy, row.username.as_deref())
                        .is_ok_and(|other| other.as_str() == name.as_str())
                }))?;
                name.into_string().into()
            }
            AccountFix::Email(address) => {
                let address = judge::email(Some(&address))
                    .map_err(|problem| AccountFixError::Refused { problem })?;
                taken(others().find(|row| {
                    judge::email(row.email.as_deref())
                        .is_ok_and(|other| other.as_str() == address.as_str())
                }))?;
                address.into_string().into()
            }
            AccountFix::Status(status) => status.as_str().into(),
            AccountFix::ResetSessionVersion => 1_i64.into(),
            AccountFix::NewPublicId => AccountPublicId::generate()
                .get()
                .simple()
                .to_string()
                .into(),
        })
    }
}

impl AccountFix {
    /// The legacy column this fix writes.
    fn field_column(&self, public_id: PublicIdSource) -> Result<&'static str, AccountFixError> {
        Ok(match self {
            Self::Username(_) => "username",
            Self::Email(_) => "email",
            Self::Status(_) => "status",
            Self::ResetSessionVersion => "session_version",
            Self::NewPublicId => match public_id {
                PublicIdSource::Generate => return Err(AccountFixError::NoPublicId),
                PublicIdSource::Column(column) => column,
            },
        })
    }
}
