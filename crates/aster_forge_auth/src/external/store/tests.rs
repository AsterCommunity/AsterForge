//! The stores on every backend (`SQLite` always; `PostgreSQL` and `MySQL` with
//! `database-container-tests`). Tables are created only by the domain's migrations, through
//! `run_product_migrations`. The link, sign-in and flow methods are crate-private, so the tests
//! live in the crate.

mod events;
mod flows;
mod identities;
