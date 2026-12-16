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
/// (`Backend::open`), on the containers its suite shares, and migrates it under a lock of its own
/// (`lock()`).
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
                    super::$every(super::Backend::MySql).await;
                }
            )*
            $($(
                $(#[$server_meta])*
                #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
                async fn $server() {
                    super::$server(super::Backend::MySql).await;
                }
            )*)?
        }
    };
}

pub(crate) use backend_tests;
