//! Shopee affiliate price sync (`integration` plugin).
//!
//! On a schedule the core calls `on_schedule`; the plugin reads the catalog
//! through `read_products`, creates a default variant for affiliate products
//! that only have a Shopee `affiliate_url` (and no variants yet), and updates
//! prices for affiliate products whose variant SKUs match `SHOPEE-<itemId>` or
//! `SHOPEE-<itemId>-<suffix>`.

use std::collections::HashSet;

use chrono::DateTime;
use serde_json::Value;

mod shopee;

use shopee::ItemOffer;

/// The core delivers at most 50 actions per call.
pub const MAX_ACTIONS_PER_RUN: usize = 50;
// shortcut: 10 items per hourly run (up to 5 new link candidates), raise when the core allows longer runs or persists a cursor
pub const MAX_ITEMS_PER_RUN: usize = 10;
pub const MAX_NEW_CANDIDATES_PER_RUN: usize = 5;

/// One affiliate variant selected from `read_products` for price sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedVariant {
    pub product_id: Option<String>,
    pub sku: String,
    pub item_id: i64,
    pub price_cents: Option<i64>,
}

/// One affiliate product with no variants and an allowed Shopee `affiliate_url`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLinkCandidate {
    pub product_id: String,
    pub affiliate_url: String,
}

/// All tracked variants for one `(product_id, item_id)` pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductItemGroup {
    pub product_id: Option<String>,
    pub item_id: i64,
    pub variants: Vec<TrackedVariant>,
}

/// Result of scanning `read_products` pages.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CatalogScan {
    pub tracked_variants: Vec<TrackedVariant>,
    pub new_candidates: Vec<NewLinkCandidate>,
    pub existing_skus: HashSet<String>,
}

/// Outcome of mapping one `ItemOffer` onto a `ProductItemGroup`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupActionOutcome {
    Actions(Vec<Value>),
    ManualPriceRange {
        product_id: Option<String>,
        item_id: i64,
        count: usize,
    },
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

/// Scans one `read_products` page into tracked variants, new link-only
/// candidates, and all existing variant SKUs (across every product type).
pub fn collect_catalog_page(page: &Value, scan: &mut CatalogScan) {
    let empty = Vec::new();
    let products = page
        .get("products")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    for product in products {
        let product_id = product
            .get("product_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let is_affiliate =
            product.get("product_type").and_then(Value::as_str) == Some("affiliate");
        let is_archived = product.get("status").and_then(Value::as_str) == Some("archived");
        let no_variants = Vec::new();
        let variants = product
            .get("variants")
            .and_then(Value::as_array)
            .unwrap_or(&no_variants);

        for variant in variants {
            if let Some(raw_sku) = variant.get("sku").and_then(Value::as_str) {
                let sku = raw_sku.trim().to_ascii_uppercase();
                if !sku.is_empty() {
                    scan.existing_skus.insert(sku.clone());
                    if is_affiliate && !is_archived {
                        if let Some(item_id) = parse_shopee_item_id(&sku) {
                            let price_cents = variant.get("price_cents").and_then(Value::as_i64);
                            scan.tracked_variants.push(TrackedVariant {
                                product_id: product_id.clone(),
                                sku,
                                item_id,
                                price_cents,
                            });
                        }
                    }
                }
            }
        }

        if is_affiliate && !is_archived && variants.is_empty() {
            if let (Some(pid), Some(url)) = (
                product_id,
                product
                    .get("affiliate_url")
                    .and_then(Value::as_str)
                    .map(str::trim),
            ) {
                if shopee::is_allowed_shopee_url(url) {
                    scan.new_candidates.push(NewLinkCandidate {
                        product_id: pid,
                        affiliate_url: url.to_string(),
                    });
                }
            }
        }
    }
}

/// Groups variants by `(product_id, item_id)` so the single/multi-variant rule
/// applies per product, preserving first-seen group and variant order.
pub fn group_by_product_and_item(variants: Vec<TrackedVariant>) -> Vec<ProductItemGroup> {
    let mut groups: Vec<ProductItemGroup> = Vec::new();
    for variant in variants {
        if let Some(group) = groups
            .iter_mut()
            .find(|g| g.product_id == variant.product_id && g.item_id == variant.item_id)
        {
            group.variants.push(variant);
        } else {
            groups.push(ProductItemGroup {
                product_id: variant.product_id.clone(),
                item_id: variant.item_id,
                variants: vec![variant],
            });
        }
    }
    groups
}

/// Collects distinct `item_id`s from groups in first-seen order.
pub fn distinct_item_ids(groups: &[ProductItemGroup]) -> Vec<i64> {
    let mut out = Vec::new();
    for group in groups {
        if !out.contains(&group.item_id) {
            out.push(group.item_id);
        }
    }
    out
}

/// Computes `(new_budget, update_budget)` for one run. Unused new slots go to
/// updates.
pub fn plan_budgets(
    total_new: usize,
    total_updates: usize,
    max_total: usize,
    max_new: usize,
) -> (usize, usize) {
    let new_limit = total_new.min(max_new).min(max_total);
    let update_limit = total_updates.min(max_total.saturating_sub(new_limit));
    (new_limit, update_limit)
}

/// Picks the SKU for a newly created variant. If `SHOPEE-<itemId>` is already
/// present in `used_skus`, appends the first 8 uppercase characters of
/// `product_id`. Always records the chosen SKU in `used_skus`.
pub fn choose_new_sku(
    item_id: i64,
    product_id: &str,
    used_skus: &mut HashSet<String>,
) -> String {
    let base = format!("SHOPEE-{item_id}");
    let chosen = if used_skus.contains(&base) {
        let suffix: String = product_id
            .chars()
            .take(8)
            .map(|c| c.to_ascii_uppercase())
            .collect();
        format!("SHOPEE-{item_id}-{suffix}")
    } else {
        base
    };
    used_skus.insert(chosen.clone());
    chosen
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

/// Maps one `ItemOffer` onto its `(product_id, item_id)` group's variants:
/// - Single variant: uses `price_min_cents`.
/// - Multiple variants: updates all only when `price_min_cents == price_max_cents`;
///   otherwise returns `ManualPriceRange` so prices stay untouched.
/// - Emits actions only when the price changed from the current `price_cents`.
pub fn actions_for_group(group: &ProductItemGroup, offer: &ItemOffer) -> GroupActionOutcome {
    if group.variants.len() > 1 && offer.price_min_cents != offer.price_max_cents {
        return GroupActionOutcome::ManualPriceRange {
            product_id: group.product_id.clone(),
            item_id: group.item_id,
            count: group.variants.len(),
        };
    }
    let target_price = offer.price_min_cents;
    let actions = group
        .variants
        .iter()
        .filter(|v| v.price_cents != Some(target_price))
        .map(|v| shopee::offer_to_sync(v.product_id.as_deref(), &v.sku, target_price))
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
    use std::collections::HashMap;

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

    fn resolve_item_id(url: &str) -> Result<i64, String> {
        if let Some(id) = shopee::parse_item_id_from_url(url) {
            return Ok(id);
        }
        if !shopee::is_short_shopee_url(url) {
            return Err("unsupported affiliate_url format".to_string());
        }
        let mut req = HttpRequest::new(url);
        req.method = Some("GET".to_string());
        let resp = extism_pdk::http::request::<String>(&req, None)
            .map_err(|e| format!("short link http error: {e}"))?;
        let status = resp.status_code();
        if !shopee::is_redirect_status(status) {
            return Err(format!("short link answered HTTP {status}, expected 3xx"));
        }
        let html = String::from_utf8_lossy(&resp.body()).into_owned();
        shopee::extract_redirect_item_id(&html)
            .ok_or_else(|| "could not extract Shopee itemId from redirect body".to_string())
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

        let mut scan = CatalogScan::default();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES_PER_RUN {
            let page = read_page(cursor.as_deref())?;
            collect_catalog_page(&page, &mut scan);
            let more = page.get("has_more").and_then(Value::as_bool).unwrap_or(false);
            cursor = page
                .get("next_cursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            if !more || cursor.is_none() {
                break;
            }
        }

        let groups = group_by_product_and_item(scan.tracked_variants);
        let update_item_ids = distinct_item_ids(&groups);
        let (new_limit, update_limit) = plan_budgets(
            scan.new_candidates.len(),
            update_item_ids.len(),
            MAX_ITEMS_PER_RUN,
            MAX_NEW_CANDIDATES_PER_RUN,
        );
        let new_batch = select_batch(&scan.new_candidates, unix_now, new_limit);
        let update_batch = select_batch(&update_item_ids, unix_now, update_limit);

        let mut offer_cache: HashMap<i64, Option<ItemOffer>> = HashMap::new();
        let mut actions = Vec::new();
        let mut fatal_stop = false;

        let mut get_offer = |item_id: i64, actions: &mut Vec<Value>| -> Result<Option<ItemOffer>, Option<Error>> {
            if let Some(cached) = offer_cache.get(&item_id) {
                return Ok(cached.clone());
            }
            match fetch_item_offer(&creds, item_id, unix_now) {
                Ok(found) => {
                    offer_cache.insert(item_id, found.clone());
                    Ok(found)
                }
                Err(err) => {
                    let detail = err.display();
                    if err.is_fatal() {
                        if actions.is_empty() {
                            return Err(Some(Error::msg(format!("affiliate-shopee: {detail}"))));
                        }
                        warn!(
                            "affiliate-shopee: stopping batch after fatal error ({detail}); returning {} actions already collected",
                            actions.len()
                        );
                        return Err(None);
                    }
                    warn!(
                        "affiliate-shopee: itemId {} failed ({detail}); continuing",
                        item_id
                    );
                    Ok(None)
                }
            }
        };

        for candidate in &new_batch {
            if actions.len() >= MAX_ACTIONS_PER_RUN {
                break;
            }
            let item_id = match resolve_item_id(&candidate.affiliate_url) {
                Ok(id) => id,
                Err(reason) => {
                    warn!(
                        "affiliate-shopee: product {} link skipped ({reason})",
                        candidate.product_id
                    );
                    continue;
                }
            };
            match get_offer(item_id, &mut actions) {
                Ok(Some(offer)) => {
                    let sku = choose_new_sku(item_id, &candidate.product_id, &mut scan.existing_skus);
                    actions.push(shopee::offer_to_create(
                        &candidate.product_id,
                        &sku,
                        offer.price_min_cents,
                    ));
                }
                Ok(None) => {
                    info!(
                        "affiliate-shopee: product {} (itemId {}) returned no nodes; skipping creation",
                        candidate.product_id, item_id
                    );
                }
                Err(Some(err)) => return Err(WithReturnCode(err, 1)),
                Err(None) => {
                    fatal_stop = true;
                    break;
                }
            }
        }

        if !fatal_stop {
            for item_id in &update_batch {
                if actions.len() >= MAX_ACTIONS_PER_RUN {
                    break;
                }
                let item_id = **item_id;
                let offer = match get_offer(item_id, &mut actions) {
                    Ok(Some(offer)) => offer,
                    Ok(None) => {
                        info!(
                            "affiliate-shopee: itemId {} returned no nodes; keeping current price",
                            item_id
                        );
                        continue;
                    }
                    Err(Some(err)) => return Err(WithReturnCode(err, 1)),
                    Err(None) => break,
                };
                for group in groups.iter().filter(|g| g.item_id == item_id) {
                    if actions.len() >= MAX_ACTIONS_PER_RUN {
                        break;
                    }
                    match actions_for_group(group, &offer) {
                        GroupActionOutcome::Actions(mut group_actions) => {
                            let remaining = MAX_ACTIONS_PER_RUN - actions.len();
                            group_actions.truncate(remaining);
                            actions.extend(group_actions);
                        }
                        GroupActionOutcome::ManualPriceRange {
                            product_id,
                            item_id,
                            count,
                        } => {
                            info!(
                                "affiliate-shopee: product {:?} itemId {} has {} variants and differing priceMin/priceMax; pricing stays manual",
                                product_id, item_id, count
                            );
                        }
                    }
                }
            }
        }

        info!(
            "affiliate-shopee: {} new candidates ({} queried), {} update items ({} queried), {} actions",
            scan.new_candidates.len(),
            new_batch.len(),
            update_item_ids.len(),
            update_batch.len(),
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
    fn collect_handles_old_core_without_affiliate_url_and_skips_products_with_variants() {
        let page = json!({
            "products": [
                {
                    "product_id": "p-phys",
                    "product_type": "physical",
                    "status": "active",
                    "variants": [{ "sku": "SHOPEE-999", "price_cents": 1000 }]
                },
                {
                    "product_id": "p-old-core",
                    "product_type": "affiliate",
                    "status": "active",
                    "variants": []
                },
                {
                    "product_id": "p-has-var",
                    "product_type": "affiliate",
                    "status": "active",
                    "affiliate_url": "https://s.shopee.com.br/abc",
                    "variants": [{ "sku": "MANUAL-SKU", "price_cents": 2000 }]
                },
                {
                    "product_id": "p-archived",
                    "product_type": "affiliate",
                    "status": "archived",
                    "affiliate_url": "https://s.shopee.com.br/def",
                    "variants": []
                },
                {
                    "product_id": "p-new-ok",
                    "product_type": "affiliate",
                    "status": "active",
                    "affiliate_url": "https://s.shopee.com.br/xyz",
                    "variants": []
                },
                {
                    "product_id": "p-new-bad-host",
                    "product_type": "affiliate",
                    "status": "active",
                    "affiliate_url": "https://evilshopee.com.br/product/1/2",
                    "variants": []
                }
            ]
        });

        let mut scan = CatalogScan::default();
        collect_catalog_page(&page, &mut scan);

        assert!(scan.tracked_variants.is_empty());
        assert_eq!(
            scan.new_candidates,
            vec![NewLinkCandidate {
                product_id: "p-new-ok".to_string(),
                affiliate_url: "https://s.shopee.com.br/xyz".to_string(),
            }]
        );
        assert!(scan.existing_skus.contains("SHOPEE-999"));
        assert!(scan.existing_skus.contains("MANUAL-SKU"));
    }

    #[test]
    fn duplicate_sku_gets_eight_char_product_id_suffix() {
        let mut used = HashSet::new();
        used.insert("SHOPEE-555".to_string());

        let first = choose_new_sku(555, "abcdef12-3456-7890", &mut used);
        assert_eq!(first, "SHOPEE-555-ABCDEF12");

        let fresh = choose_new_sku(777, "11223344-5566", &mut used);
        assert_eq!(fresh, "SHOPEE-777");

        let second_same_item = choose_new_sku(777, "99aabbcc-ddee", &mut used);
        assert_eq!(second_same_item, "SHOPEE-777-99AABBCC");
    }

    #[test]
    fn two_products_same_item_id_each_update_independently() {
        let page = json!({
            "products": [
                {
                    "product_id": "prod-a",
                    "product_type": "affiliate",
                    "status": "active",
                    "variants": [{ "sku": "SHOPEE-200", "price_cents": 5000 }]
                },
                {
                    "product_id": "prod-b",
                    "product_type": "affiliate",
                    "status": "active",
                    "variants": [{ "sku": "SHOPEE-200-B", "price_cents": 5500 }]
                }
            ]
        });
        let mut scan = CatalogScan::default();
        collect_catalog_page(&page, &mut scan);
        let groups = group_by_product_and_item(scan.tracked_variants);
        assert_eq!(groups.len(), 2);
        assert_eq!(distinct_item_ids(&groups), vec![200]);

        let offer = ItemOffer {
            item_id: 200,
            price_min_cents: 3990,
            price_max_cents: 4990,
        };
        assert_eq!(
            actions_for_group(&groups[0], &offer),
            GroupActionOutcome::Actions(vec![json!({
                "type": "upsert_product",
                "product_id": "prod-a",
                "sku": "SHOPEE-200",
                "price_cents": 3990,
            })])
        );
        assert_eq!(
            actions_for_group(&groups[1], &offer),
            GroupActionOutcome::Actions(vec![json!({
                "type": "upsert_product",
                "product_id": "prod-b",
                "sku": "SHOPEE-200-B",
                "price_cents": 3990,
            })])
        );
    }

    #[test]
    fn multi_variant_in_same_product_stays_manual_when_range_differs() {
        let group = ProductItemGroup {
            product_id: Some("prod-x".to_string()),
            item_id: 20,
            variants: vec![
                TrackedVariant {
                    product_id: Some("prod-x".to_string()),
                    sku: "SHOPEE-20-P".to_string(),
                    item_id: 20,
                    price_cents: Some(5000),
                },
                TrackedVariant {
                    product_id: Some("prod-x".to_string()),
                    sku: "SHOPEE-20-M".to_string(),
                    item_id: 20,
                    price_cents: Some(4500),
                },
            ],
        };
        assert_eq!(
            actions_for_group(
                &group,
                &ItemOffer {
                    item_id: 20,
                    price_min_cents: 3990,
                    price_max_cents: 4990,
                }
            ),
            GroupActionOutcome::ManualPriceRange {
                product_id: Some("prod-x".to_string()),
                item_id: 20,
                count: 2
            }
        );
    }

    #[test]
    fn budget_and_round_robin_share_unused_new_slots() {
        assert_eq!(plan_budgets(0, 20, 10, 5), (0, 10));
        assert_eq!(plan_budgets(2, 20, 10, 5), (2, 8));
        assert_eq!(plan_budgets(8, 20, 10, 5), (5, 5));
        assert_eq!(plan_budgets(8, 2, 10, 5), (5, 2));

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
        assert_eq!(
            select_batch::<i64>(&[], 0, MAX_ITEMS_PER_RUN),
            Vec::<&i64>::new()
        );
    }

    #[test]
    fn unchanged_price_emits_no_action() {
        let single = ProductItemGroup {
            product_id: Some("prod-1".to_string()),
            item_id: 10,
            variants: vec![TrackedVariant {
                product_id: Some("prod-1".to_string()),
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
    fn parses_rfc3339_now_timestamp() {
        let input = json!({ "now": "2026-12-29T15:00:00Z" });
        assert!(parse_now_timestamp(&input).is_ok());
        assert!(parse_now_timestamp(&json!({})).is_err());
    }
}
