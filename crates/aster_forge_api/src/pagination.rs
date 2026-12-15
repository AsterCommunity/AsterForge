//! Bounded pagination queries, offset responses and page-loading mechanics.
use crate::ApiSchema;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::num::NonZeroU64;
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::{IntoParams, ToSchema};
/// Default page size for folder-list style endpoints.
pub const DEFAULT_FOLDER_LIMIT: u64 = 200;
/// Default page size for file-list style endpoints.
pub const DEFAULT_FILE_LIMIT: u64 = 100;
/// Default page size for cursor-based endpoints.
pub const DEFAULT_PAGE_LIMIT: u64 = 100;
/// Maximum accepted page size for offset and cursor pagination.
pub const MAX_PAGE_SIZE: u64 = 1000;

/// Query parameters for limit/offset pagination.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct LimitOffsetQuery {
    /// Requested page size.
    pub limit: Option<u64>,
    /// Requested offset from the beginning of the result set.
    pub offset: Option<u64>,
}

impl LimitOffsetQuery {
    /// Returns the requested limit clamped to `[1, max]`, or `default` when absent.
    #[must_use]
    pub fn limit_or(&self, default: u64, max: u64) -> u64 {
        self.limit.map_or(default, |v| v.clamp(1, max))
    }

    /// Returns the requested offset, or zero when absent.
    #[must_use]
    pub fn offset(&self) -> u64 {
        self.offset.unwrap_or(0)
    }
}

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

/// Serialized offset page response.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct OffsetPage<T: Serialize + ApiSchema> {
    /// Items in the current page.
    pub items: Vec<T>,
    /// Total number of items matching the query.
    pub total: u64,
    /// Effective page size.
    pub limit: u64,
    /// Offset used for this page.
    pub offset: u64,
}

impl<T: Serialize + ApiSchema> OffsetPage<T> {
    /// Creates a new offset page.
    #[must_use]
    pub fn new(items: Vec<T>, total: u64, limit: u64, offset: u64) -> Self {
        Self {
            items,
            total,
            limit,
            offset,
        }
    }
}

/// Loads an offset page by clamping `limit`, invoking `fetch`, and wrapping the result.
///
/// # Errors
///
/// Returns the error produced by `fetch`, the caller's own type.
pub async fn load_offset_page<T, E, F, Fut>(
    limit: u64,
    offset: u64,
    max_limit: u64,
    fetch: F,
) -> std::result::Result<OffsetPage<T>, E>
where
    T: Serialize + ApiSchema,
    F: FnOnce(u64, u64) -> Fut,
    Fut: Future<Output = std::result::Result<(Vec<T>, u64), E>>,
{
    let limit = limit.clamp(1, max_limit);
    let (items, total) = fetch(limit, offset).await?;
    Ok(OffsetPage::new(items, total, limit, offset))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn queries_preserve_large_offsets_and_clamp_limits_without_integer_loss() {
        let query = LimitOffsetQuery {
            limit: Some(u64::MAX),
            offset: Some(u64::MAX),
        };
        assert_eq!(query.limit_or(20, MAX_PAGE_SIZE), MAX_PAGE_SIZE);
        assert_eq!(query.offset(), u64::MAX);
        assert_eq!(
            LimitQuery {
                limit: Some(u64::MAX)
            }
            .limit()
            .get(),
            MAX_PAGE_SIZE
        );
        assert_eq!(LimitQuery { limit: Some(0) }.limit_or(20, 1).get(), 1);
        let page = OffsetPage::new(Vec::<u8>::new(), u64::MAX, MAX_PAGE_SIZE, u64::MAX);
        assert_eq!(
            serde_json::to_value(page).unwrap(),
            json!({"items":[],"total":u64::MAX,"limit":MAX_PAGE_SIZE,"offset":u64::MAX})
        );
    }
    #[test]
    fn limit_offset_query_applies_defaults_and_bounds() {
        let query = LimitOffsetQuery {
            limit: None,
            offset: None,
        };
        assert_eq!(query.limit_or(50, 100), 50);
        assert_eq!(query.offset(), 0);

        let query = LimitOffsetQuery {
            limit: Some(0),
            offset: Some(25),
        };
        assert_eq!(query.limit_or(50, 100), 1);
        assert_eq!(query.offset(), 25);

        let query = LimitOffsetQuery {
            limit: Some(500),
            offset: Some(10),
        };
        assert_eq!(query.limit_or(50, 100), 100);
    }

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

    #[test]
    fn offset_page_serializes_expected_shape() {
        let page = OffsetPage::new(vec!["a", "b"], 10, 2, 4);
        let value = serde_json::to_value(page).unwrap();

        assert_eq!(
            value,
            json!({
                "items": ["a", "b"],
                "total": 10,
                "limit": 2,
                "offset": 4
            })
        );
    }

    #[tokio::test]
    async fn load_offset_page_clamps_limit_and_forwards_offset() {
        let page = load_offset_page(500, 30, 100, |limit, offset| async move {
            assert_eq!(limit, 100);
            assert_eq!(offset, 30);
            Ok::<_, std::convert::Infallible>((vec![1, 2, 3], 9))
        })
        .await
        .unwrap();

        assert_eq!(page.items, vec![1, 2, 3]);
        assert_eq!(page.total, 9);
        assert_eq!(page.limit, 100);
        assert_eq!(page.offset, 30);
    }

    #[tokio::test]
    async fn load_offset_page_propagates_the_callers_fetch_error() {
        #[derive(Debug, PartialEq, Eq)]
        struct FetchFailed;

        let error = load_offset_page::<u8, _, _, _>(10, 0, 100, |_limit, _offset| async {
            Err(FetchFailed)
        })
        .await
        .unwrap_err();

        assert_eq!(error, FetchFailed);
    }
}
