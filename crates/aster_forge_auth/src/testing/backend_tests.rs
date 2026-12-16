//! One test per case and backend, generated from one list of cases. Shared by the unit tests
//! (`crate::testing`) and the integration tests (`tests/database_support`), each with its own
//! `Backend`.

/// Expands a list of cases into a `sqlite`, a `postgres` and a `mysql` module that hold one
/// `#[tokio::test]` per case, named after it (`postgres::<case>`), which awaits
/// `<case>(Backend::<backend>)` of the invoking module. The cases in `every` run on every
/// backend; those in `servers` on `PostgreSQL` and `MySQL` only (feature
/// `database-container-tests`). A case's attributes (`#[cfg(...)]`) go on each of its tests.
///
/// Every backend's tests come from the same list, so no backend can miss a case. A case function
/// left out of the list is never called: `dead_code` names it, and `-D warnings` refuses it.
///
/// Each test is its own future, so none grows with the number of cases, and a failure is
/// reported per case. The tests run in parallel: each case opens its own database
/// (`Backend::open`), on the containers its suite shares; a `MySQL` case first waits for its turn
/// ([`Backend::mysql_turn`]).
macro_rules! backend_tests {
    (
        every: [$($(#[$every_meta:meta])* $every:ident),* $(,)?]
        $(, servers: [$($(#[$server_meta:meta])* $server:ident),* $(,)?])? $(,)?
    ) => {
        mod sqlite {
            $(
                $(#[$every_meta])*
                #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
                async fn $every() {
                    super::$every(super::Backend::Sqlite).await;
                }
            )*
        }

        #[cfg(feature = "database-container-tests")]
        mod postgres {
            $(
                $(#[$every_meta])*
                #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
                async fn $every() {
                    super::$every(super::Backend::Postgres).await;
                }
            )*
            $($(
                $(#[$server_meta])*
                #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
                async fn $server() {
                    super::$server(super::Backend::Postgres).await;
                }
            )*)?
        }

        #[cfg(feature = "database-container-tests")]
        mod mysql {
            $(
                $(#[$every_meta])*
                #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
                async fn $every() {
                    let _turn = super::Backend::mysql_turn().await;
                    super::$every(super::Backend::MySql).await;
                }
            )*
            $($(
                $(#[$server_meta])*
                #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
                async fn $server() {
                    let _turn = super::Backend::mysql_turn().await;
                    super::$server(super::Backend::MySql).await;
                }
            )*)?
        }
    };
}

pub(crate) use backend_tests;

#[cfg(feature = "database-container-tests")]
impl super::Backend {
    /// A turn to run one case on `MySQL`, held for the case. The cases share one server, whose
    /// throughput stops growing at about three cases at once and falls well past it (#538:
    /// `tests/mfa.rs`'s 51 cases took 77 s with 3 or with 6 test threads; uncapped, the
    /// containers set took 874 s with 12 test threads, against 581 s before the split), so at
    /// most [`MYSQL_CASES`] run at once. `PostgreSQL` and `SQLite` cases don't wait.
    pub(crate) async fn mysql_turn() -> tokio::sync::SemaphorePermit<'static> {
        static TURNS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MYSQL_CASES);
        TURNS
            .acquire()
            .await
            .expect("the semaphore is never closed")
    }
}

/// How many `MySQL` cases run at once (see [`Backend::mysql_turn`]).
#[cfg(feature = "database-container-tests")]
const MYSQL_CASES: usize = 3;
