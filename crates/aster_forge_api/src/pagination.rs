//! Bounded page sizes and the query parameters of the one page shape.
use serde::Deserialize;
use std::num::NonZeroU64;
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::{IntoParams, ToSchema};
/// Default page size for file-list style endpoints.
pub const DEFAULT_FILE_LIMIT: u64 = 100;
/// Default page size for cursor-based endpoints.
pub const DEFAULT_PAGE_LIMIT: u64 = 100;
/// Maximum accepted page size for cursor pagination.
pub const MAX_PAGE_SIZE: u64 = 1000;

/// A cursor page's size: the requested size, at least 1 and at most the endpoint's maximum.
///
/// [`LimitQuery::limit_or`] builds it from a request, a store cuts it to its own ceiling with
/// [`Self::at_most`], and [`CursorPage::from_overfetch`](crate::CursorPage::from_overfetch) cuts the
/// page to it. A page is never empty by size: the next page starts after its last item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct PageLimit(NonZeroU64);

impl PageLimit {
    /// `requested`, clamped to `1..=max`; a `max` of 0 counts as 1.
    pub const fn new(requested: u64, max: u64) -> Self {
        let size = if requested > max { max } else { requested };
        match NonZeroU64::new(size) {
            Some(size) => Self(size),
            None => Self(NonZeroU64::MIN),
        }
    }

    /// The page size.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }

    /// The rows a store reads for this page: one more than it holds (saturating at `u64::MAX`),
    /// so the page knows whether another follows
    /// ([`CursorPage::from_overfetch`](crate::CursorPage::from_overfetch)).
    #[must_use]
    pub const fn overfetch(self) -> u64 {
        self.0.get().saturating_add(1)
    }

    /// This size, cut to `max`: a store's own ceiling on what a caller asked for.
    pub const fn at_most(self, max: u64) -> Self {
        Self::new(self.get(), max)
    }
}

/// Query parameters for limit-only cursor pagination.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct LimitQuery {
    /// Requested page size.
    pub limit: Option<u64>,
}

impl LimitQuery {
    /// The page size: the requested limit, or `default` when absent, clamped to `1..=max`.
    pub const fn limit_or(&self, default: u64, max: u64) -> PageLimit {
        let requested = match self.limit {
            Some(limit) => limit,
            None => default,
        };
        PageLimit::new(requested, max)
    }

    /// The page size against the crate's defaults ([`DEFAULT_PAGE_LIMIT`], [`MAX_PAGE_SIZE`]).
    pub const fn limit(&self) -> PageLimit {
        self.limit_or(DEFAULT_PAGE_LIMIT, MAX_PAGE_SIZE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_query_applies_defaults_and_bounds() {
        let query = LimitQuery { limit: None };
        assert_eq!(query.limit_or(50, 100).get(), 50);
        assert_eq!(query.limit().get(), DEFAULT_PAGE_LIMIT);
        assert_eq!(
            query.limit_or(500, 100).get(),
            100,
            "the default is clamped too"
        );
        assert_eq!(query.limit_or(0, 100).get(), 1);

        let query = LimitQuery { limit: Some(0) };
        assert_eq!(query.limit_or(50, 100).get(), 1);

        let query = LimitQuery { limit: Some(500) };
        assert_eq!(query.limit_or(50, 100).get(), 100);
        assert_eq!(
            LimitQuery {
                limit: Some(u64::MAX)
            }
            .limit()
            .get(),
            MAX_PAGE_SIZE
        );
    }

    #[test]
    fn page_limit_is_one_to_the_maximum() {
        for (requested, max, size) in [
            (0, 100, 1),
            (1, 100, 1),
            (2, 100, 2),
            (99, 100, 99),
            (100, 100, 100),
            (101, 100, 100),
            (u64::MAX, 100, 100),
            (7, 1, 1),
            (7, 0, 1),
            (0, 0, 1),
            (u64::MAX, u64::MAX, u64::MAX),
        ] {
            let limit = PageLimit::new(requested, max);
            assert_eq!(limit.get(), size, "{requested} under {max}");
            assert_eq!(limit.overfetch(), size.saturating_add(1));
        }
        assert_eq!(PageLimit::new(80, 100).at_most(50).get(), 50);
        assert_eq!(PageLimit::new(30, 100).at_most(50).get(), 30);
        assert_eq!(PageLimit::new(30, 100).at_most(0).get(), 1);
    }

    #[test]
    fn limit_query_deserializes_from_the_query_string() {
        let parse = serde_urlencoded::from_str::<LimitQuery>;
        assert_eq!(parse("").unwrap().limit_or(50, 100).get(), 50);
        assert_eq!(parse("limit=0").unwrap().limit_or(50, 100).get(), 1);
        assert_eq!(parse("limit=100").unwrap().limit_or(50, 100).get(), 100);
        assert_eq!(parse("limit=101").unwrap().limit_or(50, 100).get(), 100);
        assert_eq!(
            parse("limit=18446744073709551615")
                .unwrap()
                .limit_or(50, 100)
                .get(),
            100
        );
        for malformed in [
            "limit=",
            "limit=abc",
            "limit=-1",
            "limit=1.5",
            "limit=18446744073709551616",
        ] {
            assert!(parse(malformed).is_err(), "{malformed}");
        }
    }
}
