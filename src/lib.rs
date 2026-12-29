//! Shopee affiliate price sync (`integration` plugin).
//!
//! On a schedule the core calls `on_schedule`; the plugin reads the catalog
//! through `read_products`, filters affiliate non-archived products whose
//! variant SKUs match `SHOPEE-<itemId>` or `SHOPEE-<itemId>-<suffix>`, queries
//! up to 10 distinct items per hourly run against `productOfferV2`, and emits
//! `upsert_product` price updates without `parent_sku` or `title`.

use chrono::DateTime;
use serde_json::Value;

mod shopee;

use shopee::ItemOffer;

/// The core delivers at most 50 actions per call.
pub const MAX_ACTIONS_PER_RUN: usize = 50;
// shortcut: 10 items per hourly run, raise when the core allows longer runs or persists a cursor
pub const MAX_ITEMS_PER_RUN: usize = 10;

/// One affiliate variant selected from `read_products`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedVariant {
    pub sku: String,
    pub item_id: i64,
    pub price_cents: Option<i64>,
}

/// All tracked variants sharing the same Shopee `item_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemGroup {
    pub item_id: i64,
    pub variants: Vec<TrackedVariant>,
}

/// Outcome of mapping one `ItemOffer` onto an `ItemGroup`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupActionOutcome {
    Actions(Vec<Value>),
    ManualPriceRange { item_id: i64, count: usize },
}

/// Parses `SHOPEE-<itemId>` or `SHOPEE-<itemId>-<suffix>` (trimmed, uppercase).
/// `itemId` must be ASCII digits only, `> 0`, and fit in `i64`.
pub fn parse_shopee_item_id(raw_sku: &str) -> Option<i64> {
    let sku = raw_sku.trim().to_ascii_uppercase();
    let rest = sku.strip_prefix("SHOPEE-")?;
    let (digits, suffix) = match rest.split_once('-') {
        Some((d, s)) => (d, Some(s)),
        None => (rest, None),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if let Some(s) = suffix {
        if s.is_empty() {
            return None;
        }
    }
    let item_id: i64 = digits.parse().ok()?;
    if item_id <= 0 {
        return None;
    }
    Some(item_id)
}

/// Reads one `read_products` page, keeping only `product_type == "affiliate"`
/// and `status != "archived"` products and variants with valid `SHOPEE-<id>` SKUs.
pub fn collect_variants(page: &Value) -> Vec<TrackedVariant> {
    let empty = Vec::new();
    let products = page.get("products").and_then(Value::as_array).unwrap_or(&empty);
    let mut out = Vec::new();
    for product in products {
        let is_affiliate = product.get("product_type").and_then(Value::as_str) == Some("affiliate");
        let is_archived = product.get("status").and_then(Value::as_str) == Some("archived");
        if !is_affiliate || is_archived {
            continue;
        }
        let no_variants = Vec::new();
        let variants = product
            .get("variants")
            .and_then(Value::as_array)
            .unwrap_or(&no_variants);
        for variant in variants {
            let Some(raw_sku) = variant.get("sku").and_then(Value::as_str) else {
                continue;
            };
            let sku = raw_sku.trim().to_ascii_uppercase();
            let Some(item_id) = parse_shopee_item_id(&sku) else {
                continue;
            };
            let price_cents = variant.get("price_cents").and_then(Value::as_i64);
            out.push(TrackedVariant {
                sku,
                item_id,
                price_cents,
            });
        }
    }
    out
}

/// Groups variants by `item_id`, preserving first-seen item and variant order.
pub fn group_by_item_id(variants: Vec<TrackedVariant>) -> Vec<ItemGroup> {
    let mut groups: Vec<ItemGroup> = Vec::new();
    for variant in variants {
        if let Some(group) = groups.iter_mut().find(|g| g.item_id == variant.item_id) {
            group.variants.push(variant);
        } else {
            groups.push(ItemGroup {
                item_id: variant.item_id,
                variants: vec![variant],
            });
        }
    }
    groups
}

/// Stateless hourly round-robin selector:
/// `start = ((unix_now / 3600) * max_items) % n`, walking circularly without repeats.
pub fn select_batch<T>(items: &[T], unix_now: i64, max_items: usize) -> Vec<&T> {
    let n = items.len();
    if n == 0 || max_items == 0 {
        return Vec::new();
    }
    let hour = unix_now.div_euclid(3600) as u64;
    let start = (hour.wrapping_mul(max_items as u64) % n as u64) as usize;
    let count = n.min(max_items);
    (0..count).map(|i| &items[(start + i) % n]).collect()
}

/// Maps one `ItemOffer` onto its group's variants:
/// - Single variant: uses `price_min_cents`.
/// - Multiple variants: updates all only when `price_min_cents == price_max_cents`;
///   otherwise returns `ManualPriceRange` so prices stay untouched.
/// - Emits actions only when the price changed from the current `price_cents`.
pub fn actions_for_group(group: &ItemGroup, offer: &ItemOffer) -> GroupActionOutcome {
    if group.variants.len() > 1 && offer.price_min_cents != offer.price_max_cents {
        return GroupActionOutcome::ManualPriceRange {
            item_id: group.item_id,
            count: group.variants.len(),
        };
    }
    let target_price = offer.price_min_cents;
    let actions = group
        .variants
        .iter()
        .filter(|v| v.price_cents != Some(target_price))
        .map(|v| shopee::offer_to_sync(&v.sku, target_price))
        .collect();
    GroupActionOutcome::Actions(actions)
}

/// Parses the RFC 3339 `now` string supplied by the core into Unix seconds.
pub fn parse_now_timestamp(input: &Value) -> Result<i64, String> {
    let raw = input
        .get("now")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing now timestamp in on_schedule input".to_string())?;
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.timestamp())
        .map_err(|e| format!("invalid now timestamp: {e}"))
}

#[cfg(target_arch = "wasm32")]
mod wasm {
    use super::*;
    use extism_pdk::*;
    use serde_json::json;
    use shopee::Credentials;

    /// `read_products` pages are small; this caps how many the plugin walks.
    const MAX_PAGES_PER_RUN: usize = 20;

    #[host_fn]
    extern "ExtismHost" {
        fn read_products(input: String) -> String;
    }

    fn read_page(cursor: Option<&str>) -> Result<Value, Error> {
        let mut input = json!({ "limit": 100 });
        if let Some(cursor) = cursor {
            input["cursor"] = Value::String(cursor.to_string());
        }
        let out = unsafe { read_products(input.to_string())? };
        Ok(serde_json::from_str(&out)?)
    }

    fn fetch_item_offer(
        creds: &Credentials,
        item_id: i64,
        timestamp: i64,
    ) -> Result<Option<ItemOffer>, shopee::OfferError> {
        let (url, headers, body) = shopee::build_live_request(creds, item_id, timestamp);
        let mut req = HttpRequest::new(url);
        req.method = Some("POST".to_string());
        for (k, v) in headers {
            req.headers.insert(k, v);
        }
        let resp = extism_pdk::http::request(&req, Some(body)).map_err(|e| shopee::OfferError {
            code: None,
            message: format!("http error: {e}"),
        })?;
        if resp.status_code() != 200 {
            return Err(shopee::OfferError {
                code: None,
                message: format!("affiliate api answered HTTP {}", resp.status_code()),
            });
        }
        shopee::parse_item_offer_response(item_id, &resp.body())
    }

    #[plugin_fn]
    pub fn on_schedule(Json(input): Json<Value>) -> FnResult<Json<Value>> {
        let config = input.get("config").cloned().unwrap_or(Value::Null);
        let creds = Credentials::from_config(&config).map_err(Error::msg)?;
        let unix_now = parse_now_timestamp(&input).map_err(Error::msg)?;

        let mut variants = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES_PER_RUN {
            let page = read_page(cursor.as_deref())?;
            variants.extend(collect_variants(&page));
            let more = page.get("has_more").and_then(Value::as_bool).unwrap_or(false);
            cursor = page
                .get("next_cursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            if !more || cursor.is_none() {
                break;
            }
        }

        let groups = group_by_item_id(variants);
        let batch = select_batch(&groups, unix_now, MAX_ITEMS_PER_RUN);
        let mut actions = Vec::new();

        for group in &batch {
            if actions.len() >= MAX_ACTIONS_PER_RUN {
                break;
            }
            match fetch_item_offer(&creds, group.item_id, unix_now) {
                Ok(None) => {
                    info!(
                        "affiliate-shopee: itemId {} returned no nodes; keeping current price",
                        group.item_id
                    );
                }
                Ok(Some(offer)) => match actions_for_group(group, &offer) {
                    GroupActionOutcome::Actions(mut group_actions) => {
                        let remaining = MAX_ACTIONS_PER_RUN - actions.len();
                        group_actions.truncate(remaining);
                        actions.extend(group_actions);
                    }
                    GroupActionOutcome::ManualPriceRange { item_id, count } => {
                        info!(
                            "affiliate-shopee: itemId {} has {} variants and differing priceMin/priceMax; pricing stays manual",
                            item_id, count
                        );
                    }
                },
                Err(err) => {
                    let detail = err.display();
                    if err.is_fatal() {
                        if actions.is_empty() {
                            return Err(WithReturnCode(
                                Error::msg(format!("affiliate-shopee: {detail}")),
                                1,
                            ));
                        }
                        warn!(
                            "affiliate-shopee: stopping batch after fatal error ({detail}); returning {} actions already collected",
                            actions.len()
                        );
                        break;
                    }
                    warn!(
                        "affiliate-shopee: itemId {} failed ({detail}); continuing",
                        group.item_id
                    );
                }
            }
        }

        info!(
            "affiliate-shopee: {} groups, queried {}, {} actions",
            groups.len(),
            batch.len(),
            actions.len()
        );
        Ok(Json(json!({ "ok": true, "actions": actions })))
    }

    #[plugin_fn]
    pub fn self_test(Json(input): Json<Value>) -> FnResult<Json<Value>> {
        // Read-only on purpose: the core may call this before the new package
        // may use the network, so it never calls the provider.
        let config = input.get("config").cloned().unwrap_or(Value::Null);
        match Credentials::from_config(&config) {
            Ok(_) => Ok(Json(json!({ "ok": true }))),
            Err(e) => Ok(Json(json!({ "ok": false, "error": e }))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sku_parsing_accepts_only_valid_shopee_item_ids() {
        assert_eq!(parse_shopee_item_id("SHOPEE-12345"), Some(12345));
        assert_eq!(parse_shopee_item_id(" shopee-98765-azul "), Some(98765));
        assert_eq!(parse_shopee_item_id("SHOPEE-1-P"), Some(1));
        assert_eq!(parse_shopee_item_id("SHOPEE-0"), None);
        assert_eq!(parse_shopee_item_id("SHOPEE-000"), None);
        assert_eq!(parse_shopee_item_id("SHOPEE-"), None);
        assert_eq!(parse_shopee_item_id("SHOPEE-123-"), None);
        assert_eq!(parse_shopee_item_id("SHOPEE-12A3"), None);
        assert_eq!(parse_shopee_item_id("SHOPEE-99999999999999999999999"), None);
        assert_eq!(parse_shopee_item_id("CAMISETA-P"), None);
    }

    #[test]
    fn filter_ignores_physical_products_archived_and_plain_skus() {
        let page = json!({
            "products": [
                {
                    "product_type": "physical",
                    "status": "active",
                    "variants": [{ "sku": "SHOPEE-1", "price_cents": 1000 }]
                },
                {
                    "product_type": "affiliate",
                    "status": "archived",
                    "variants": [{ "sku": "SHOPEE-2", "price_cents": 2000 }]
                },
                {
                    "product_type": "affiliate",
                    "status": "active",
                    "variants": [
                        { "sku": "NORMAL-SKU", "price_cents": 3000 },
                        { "sku": " shopee-100 ", "price_cents": 4990 },
                        { "sku": "shopee-200-p", "price_cents": 5000 },
                        { "sku": "shopee-200-m", "price_cents": 5500 },
                    ]
                }
            ]
        });

        let variants = collect_variants(&page);
        let groups = group_by_item_id(variants);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].item_id, 100);
        assert_eq!(groups[0].variants.len(), 1);
        assert_eq!(groups[0].variants[0].sku, "SHOPEE-100");
        assert_eq!(groups[0].variants[0].price_cents, Some(4990));

        assert_eq!(groups[1].item_id, 200);
        assert_eq!(groups[1].variants.len(), 2);
        assert_eq!(groups[1].variants[0].sku, "SHOPEE-200-P");
        assert_eq!(groups[1].variants[1].sku, "SHOPEE-200-M");
    }

    #[test]
    fn single_and_multi_variant_price_rules() {
        let single = ItemGroup {
            item_id: 10,
            variants: vec![TrackedVariant {
                sku: "SHOPEE-10".to_string(),
                item_id: 10,
                price_cents: Some(5000),
            }],
        };
        let offer_range = ItemOffer {
            item_id: 10,
            price_min_cents: 3990,
            price_max_cents: 4990,
        };
        assert_eq!(
            actions_for_group(&single, &offer_range),
            GroupActionOutcome::Actions(vec![json!({
                "type": "upsert_product",
                "sku": "SHOPEE-10",
                "price_cents": 3990,
            })])
        );

        let multi = ItemGroup {
            item_id: 20,
            variants: vec![
                TrackedVariant {
                    sku: "SHOPEE-20-P".to_string(),
                    item_id: 20,
                    price_cents: Some(5000),
                },
                TrackedVariant {
                    sku: "SHOPEE-20-M".to_string(),
                    item_id: 20,
                    price_cents: Some(4500),
                },
            ],
        };
        assert_eq!(
            actions_for_group(&multi, &ItemOffer {
                item_id: 20,
                price_min_cents: 3990,
                price_max_cents: 4990,
            }),
            GroupActionOutcome::ManualPriceRange { item_id: 20, count: 2 }
        );
        assert_eq!(
            actions_for_group(&multi, &ItemOffer {
                item_id: 20,
                price_min_cents: 4500,
                price_max_cents: 4500,
            }),
            GroupActionOutcome::Actions(vec![json!({
                "type": "upsert_product",
                "sku": "SHOPEE-20-P",
                "price_cents": 4500,
            })])
        );
    }

    #[test]
    fn unchanged_price_emits_no_action() {
        let single = ItemGroup {
            item_id: 10,
            variants: vec![TrackedVariant {
                sku: "SHOPEE-10".to_string(),
                item_id: 10,
                price_cents: Some(3990),
            }],
        };
        let offer = ItemOffer {
            item_id: 10,
            price_min_cents: 3990,
            price_max_cents: 3990,
        };
        assert_eq!(
            actions_for_group(&single, &offer),
            GroupActionOutcome::Actions(vec![])
        );
    }

    #[test]
    fn hourly_round_robin_covers_all_items_without_repeats() {
        let items: Vec<i64> = (1..=25).collect();
        let mut seen = Vec::new();
        for hour in 0..3 {
            let batch = select_batch(&items, hour * 3600, MAX_ITEMS_PER_RUN);
            assert_eq!(batch.len(), MAX_ITEMS_PER_RUN);
            let mut unique = batch.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(unique.len(), batch.len());
            seen.extend(batch.into_iter().copied());
        }
        for id in &items {
            assert!(seen.contains(id), "item {id} was not visited");
        }

        let small = vec![1, 2, 3];
        assert_eq!(select_batch(&small, 0, MAX_ITEMS_PER_RUN), vec![&1, &2, &3]);
        assert_eq!(select_batch::<i64>(&[], 0, MAX_ITEMS_PER_RUN), Vec::<&i64>::new());
    }

    #[test]
    fn parses_rfc3339_now_timestamp() {
        let input = json!({ "now": "2026-12-29T15:00:00Z" });
        assert!(parse_now_timestamp(&input).is_ok());
        assert!(parse_now_timestamp(&json!({})).is_err());
    }
}
