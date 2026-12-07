//! UCP catalog search `filters` and cursor `pagination` (UCP `2026-08-25`
//! `search_filters.json`, `pagination.json`), applied to what the catalog
//! provider returned for the query. Shared by the REST and MCP bindings.
//!
//! The provider answers a search with every match, in its own order; this
//! module filters that list and cuts one page out of it. A cursor is the
//! offset of the next page, bound to the query and filters it came from, so
//! it cannot continue a different search. Paging relies on the provider
//! returning matches in a stable order.

use base64::Engine;
use provider_contracts::CatalogItem;
use sha2::{Digest, Sha256};

use crate::dto::{UcpPaginationRequestDto, UcpPaginationResponseDto, UcpSearchFiltersDto};

/// Page size when the request names none (UCP recommends 10).
pub const DEFAULT_PAGE_SIZE: usize = 10;
/// Largest page served, whatever the request asks for.
pub const MAX_PAGE_SIZE: usize = 100;

const CURSOR_VERSION: &str = "v1";

/// One page of a catalog search.
#[derive(Debug)]
pub struct CatalogPage {
    pub items: Vec<CatalogItem>,
    pub pagination: UcpPaginationResponseDto,
}

/// Why a page could not be served.
#[derive(Debug, PartialEq, Eq)]
pub enum PageError {
    /// `pagination.limit` below 1.
    InvalidLimit,
    /// A cursor this deployment did not issue, or issued for another search.
    InvalidCursor,
}

impl PageError {
    pub fn code(&self) -> &'static str {
        match self {
            PageError::InvalidLimit => "INVALID_LIMIT",
            PageError::InvalidCursor => "INVALID_CURSOR",
        }
    }

    pub fn message(&self) -> &'static str {
        match self {
            PageError::InvalidLimit => "pagination.limit must be at least 1",
            PageError::InvalidCursor => {
                "pagination.cursor is not a cursor from a previous page of this search"
            }
        }
    }
}

/// Does `item` pass `filters`? Every filter given must hold (AND); within
/// `categories`, any one listed value is enough (OR).
fn matches(item: &CatalogItem, filters: &UcpSearchFiltersDto) -> bool {
    let in_category = filters.categories.is_empty()
        || filters
            .categories
            .iter()
            .any(|wanted| item.categories.iter().any(|have| have == wanted));
    let price = filters.price.as_ref();
    let above_min = price
        .and_then(|p| p.min)
        .is_none_or(|min| item.price_minor >= min);
    let below_max = price
        .and_then(|p| p.max)
        .is_none_or(|max| item.price_minor <= max);
    in_category && above_min && below_max
}

/// What a cursor is bound to: the query and the filters, hashed.
fn binding(query: Option<&str>, filters: &UcpSearchFiltersDto) -> String {
    let mut hasher = Sha256::new();
    hasher.update(query.unwrap_or_default().as_bytes());
    hasher.update([0x1f]);
    hasher.update(serde_json::to_vec(filters).unwrap_or_default());
    hasher.finalize()[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn encode_cursor(offset: usize, binding: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(format!("{CURSOR_VERSION}.{offset}.{binding}"))
}

fn decode_cursor(cursor: &str, binding: &str) -> Result<usize, PageError> {
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .map_err(|_| PageError::InvalidCursor)?;
    let raw = String::from_utf8(raw).map_err(|_| PageError::InvalidCursor)?;
    let mut parts = raw.splitn(3, '.');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(CURSOR_VERSION), Some(offset), Some(bound)) if bound == binding => {
            offset.parse().map_err(|_| PageError::InvalidCursor)
        }
        _ => Err(PageError::InvalidCursor),
    }
}

/// Filter `items` (the provider's matches for `query`) and cut the page
/// `pagination` asks for.
pub fn catalog_page(
    items: Vec<CatalogItem>,
    query: Option<&str>,
    filters: &UcpSearchFiltersDto,
    pagination: &UcpPaginationRequestDto,
) -> Result<CatalogPage, PageError> {
    let limit = match pagination.limit {
        None => DEFAULT_PAGE_SIZE,
        Some(limit) if limit < 1 => return Err(PageError::InvalidLimit),
        Some(limit) => usize::try_from(limit)
            .unwrap_or(MAX_PAGE_SIZE)
            .min(MAX_PAGE_SIZE),
    };
    let binding = binding(query, filters);
    let offset = match &pagination.cursor {
        Some(cursor) => decode_cursor(cursor, &binding)?,
        None => 0,
    };
    let matching: Vec<CatalogItem> = items
        .into_iter()
        .filter(|item| matches(item, filters))
        .collect();
    let total_count = matching.len();
    let end = offset.saturating_add(limit).min(total_count);
    let has_next_page = end < total_count;
    let items = matching
        .into_iter()
        .skip(offset)
        .take(end.saturating_sub(offset))
        .collect();
    Ok(CatalogPage {
        items,
        pagination: UcpPaginationResponseDto {
            cursor: has_next_page.then(|| encode_cursor(end, &binding)),
            has_next_page,
            total_count: Some(total_count),
        },
    })
}

/// Count a served page: searches that used filters, and pages with a next.
pub fn record_page(filters: &UcpSearchFiltersDto, page: &CatalogPage) {
    if !filters.categories.is_empty() || filters.price.is_some() {
        orchestrator_observability::incr("ucp_catalog_search_filtered_total");
    }
    if page.pagination.has_next_page {
        orchestrator_observability::incr("ucp_catalog_search_next_page_total");
    }
}

/// Count a refused page.
pub fn record_page_error(error: &PageError) {
    match error {
        PageError::InvalidCursor => {
            orchestrator_observability::incr("ucp_catalog_search_invalid_cursor_total")
        }
        PageError::InvalidLimit => {
            orchestrator_observability::incr("ucp_catalog_search_invalid_limit_total")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::UcpPriceFilterDto;

    fn item(n: i64) -> CatalogItem {
        CatalogItem {
            id: format!("i{n}"),
            title: format!("Item {n}"),
            price_minor: n,
            categories: Vec::new(),
        }
    }

    #[test]
    fn a_cursor_is_bound_to_its_search_and_survives_only_unchanged() {
        let filters = UcpSearchFiltersDto::default();
        let first = catalog_page(
            (1..=3).map(item).collect(),
            Some("q"),
            &filters,
            &UcpPaginationRequestDto {
                cursor: None,
                limit: Some(2),
            },
        )
        .unwrap();
        let cursor = first.pagination.cursor.unwrap();
        assert_eq!(decode_cursor(&cursor, &binding(Some("q"), &filters)), Ok(2));
        assert_eq!(
            decode_cursor(&cursor, &binding(Some("other"), &filters)),
            Err(PageError::InvalidCursor)
        );
        let priced = UcpSearchFiltersDto {
            price: Some(UcpPriceFilterDto {
                min: Some(1),
                max: None,
            }),
            ..UcpSearchFiltersDto::default()
        };
        assert_eq!(
            decode_cursor(&cursor, &binding(Some("q"), &priced)),
            Err(PageError::InvalidCursor)
        );
    }

    #[test]
    fn a_cursor_past_the_end_is_an_empty_last_page() {
        let filters = UcpSearchFiltersDto::default();
        let page = catalog_page(
            (1..=3).map(item).collect(),
            None,
            &filters,
            &UcpPaginationRequestDto {
                cursor: Some(encode_cursor(10, &binding(None, &filters))),
                limit: None,
            },
        )
        .unwrap();
        assert!(page.items.is_empty());
        assert!(!page.pagination.has_next_page);
        assert_eq!(page.pagination.total_count, Some(3));
    }
}
