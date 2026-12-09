//! Per-method request planning and response composition.
//!
//! Each module plans one method family (PUT, PATCH, LOCK, COPY/MOVE/DELETE, PROPFIND/PROPPATCH,
//! the `DeltaV` methods) or a rule several methods share (conditional requests, traversal budgets,
//! resource path rules), on top of [`crate::wire`] and the product [`crate::ports`].

pub mod conditional;
pub mod deltav;
pub mod lock;
pub mod mutation;
pub mod patch;
pub mod property;
pub mod put;
pub mod resource;
pub mod traversal;
