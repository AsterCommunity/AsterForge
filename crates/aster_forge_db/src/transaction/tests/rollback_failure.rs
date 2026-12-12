//! Inject definite commit or rollback errors through `SeaORM`'s transaction boundary.
//! `SQLx` 0.9.1 now recognizes SQL ROLLBACK statements and treats a later rollback
//! as success, so raw SQL is no longer a reliable failure injection mechanism.
//! The injected errors carry no driver code, so they are unclassified: a failed
//! commit is therefore reported as an unknown outcome.
use super::super::begin_transaction::{Begin, BeginFuture, direct};
use sea_orm::{
    AccessMode, ConnectionTrait, DbBackend, DbErr, ExecResult, IsolationLevel, QueryResult,
    Statement, TransactionError, TransactionOptions, TransactionSession, TransactionTrait,
};
use std::{future::Future, pin::Pin};

/// A connection whose transactions fail exactly where scripted.
#[derive(Clone, Copy)]
pub(crate) struct Scripted {
    pub(super) commit_fails: bool,
    pub(super) rollback_fails: bool,
}

pub(super) const FAILING_ROLLBACK: Scripted = Scripted {
    commit_fails: false,
    rollback_fails: true,
};

pub(super) const FAILING_COMMIT: Scripted = Scripted {
    commit_fails: true,
    rollback_fails: false,
};

impl super::super::sealed::Sealed for Scripted {}

impl super::super::RootConnection for Scripted {}

impl super::super::BeginTransaction for Scripted {}

impl Begin for Scripted {
    fn begin_transaction(&self, options: TransactionOptions) -> BeginFuture<'_, Self> {
        direct(self, options)
    }
}

#[async_trait::async_trait]
impl ConnectionTrait for Scripted {
    fn get_database_backend(&self) -> DbBackend {
        DbBackend::Sqlite
    }
    async fn execute_raw(&self, _: Statement) -> Result<ExecResult, DbErr> {
        Err(DbErr::Custom("unexpected execute".into()))
    }
    async fn execute_unprepared(&self, _: &str) -> Result<ExecResult, DbErr> {
        Err(DbErr::Custom("unexpected execute".into()))
    }
    async fn query_one_raw(&self, _: Statement) -> Result<Option<QueryResult>, DbErr> {
        Err(DbErr::Custom("unexpected query".into()))
    }
    async fn query_all_raw(&self, _: Statement) -> Result<Vec<QueryResult>, DbErr> {
        Err(DbErr::Custom("unexpected query".into()))
    }
}

#[async_trait::async_trait]
impl TransactionSession for Scripted {
    async fn commit(self) -> Result<(), DbErr> {
        if self.commit_fails {
            Err(DbErr::Custom("connection lost during commit".into()))
        } else {
            Ok(())
        }
    }
    async fn rollback(self) -> Result<(), DbErr> {
        if self.rollback_fails {
            Err(DbErr::Custom("secret-rollback-canary".into()))
        } else {
            Ok(())
        }
    }
}

#[async_trait::async_trait]
impl TransactionTrait for Scripted {
    type Transaction = Self;
    async fn begin(&self) -> Result<Self, DbErr> {
        Ok(*self)
    }
    async fn begin_with_config(
        &self,
        _: Option<IsolationLevel>,
        _: Option<AccessMode>,
    ) -> Result<Self, DbErr> {
        Ok(*self)
    }
    async fn begin_with_options(&self, _: TransactionOptions) -> Result<Self, DbErr> {
        Ok(*self)
    }
    async fn transaction<F, T, E>(&self, _: F) -> Result<T, TransactionError<E>>
    where
        F: for<'c> FnOnce(&'c Self) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'c>>
            + Send,
        T: Send,
        E: std::fmt::Display + std::fmt::Debug + Send,
    {
        Err(TransactionError::Connection(DbErr::Custom(
            "unexpected nested transaction".into(),
        )))
    }
    async fn transaction_with_config<F, T, E>(
        &self,
        _: F,
        _: Option<IsolationLevel>,
        _: Option<AccessMode>,
    ) -> Result<T, TransactionError<E>>
    where
        F: for<'c> FnOnce(&'c Self) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'c>>
            + Send,
        T: Send,
        E: std::fmt::Display + std::fmt::Debug + Send,
    {
        Err(TransactionError::Connection(DbErr::Custom(
            "unexpected nested transaction".into(),
        )))
    }
}
