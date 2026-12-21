//! Shopee affiliate price sync (`integration` plugin).
//!
//! Every `schedule_minutes` the core calls `on_schedule`; the plugin reads the
//! catalog through `read_products`, asks the provider for its offers and pays
//! the store back with `upsert_product` (price per variation) and
//! `set_variant_stock`. While `sandbox` is on — the default — offers come from
//! the mock in `shopee.rs` and no network call happens.
//!
//! The provider surface is isolated in `shopee.rs` on purpose: the swap to
//! the live API is one clearly marked function (`fetch_live_offers`).

use serde_json::{json, Value};

mod shopee;

use shopee::{config_bool, Credentials, Offer};

/// The core delivers at most 50 actions per call; the extra variants wait for
/// the next scheduled run.
pub const MAX_ACTIONS_PER_RUN: usize = 50;
/// `read_products` pages are small; this caps how many the plugin walks.
const MAX_PAGES_PER_RUN: usize = 20;

/// Turns a store product slug into the `parent_sku` that groups its variants:
/// uppercased, runs of other characters collapsed to one dash.
pub fn slug_to_parent_sku(slug: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in slug.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_uppercase());
            dash = false;
        } else if !out.is_empty() && !dash {
            out.push('-');
            dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// Reads one `read_products` page: `(parent_sku, variant_sku)` pairs, oldest
/// first as the core returns them. Products without variants carry nothing.
pub fn collect_variants(page: &Value) -> Vec<(String, String)> {
    let empty = Vec::new();
    let products = page.get("products").and_then(Value::as_array).unwrap_or(&empty);
    let mut pairs = Vec::new();
    for product in products {
        let slug = product.get("slug").and_then(Value::as_str).unwrap_or("");
        let parent = slug_to_parent_sku(slug);
        if parent.is_empty() {
            continue;
        }
        let no_variants = Vec::new();
        let variants =
            product.get("variants").and_then(Value::as_array).unwrap_or(&no_variants);
        for variant in variants {
            if let Some(sku) = variant.get("sku").and_then(Value::as_str) {
                let sku = sku.trim().to_uppercase();
                if !sku.is_empty() {
                    pairs.push((parent.clone(), sku));
                }
            }
        }
    }
    pairs
}

/// Pure pipeline, shared by the scheduled run and the tests: pairs each offer
/// with its product and emits `upsert_product` plus `set_variant_stock`,
/// capped at `MAX_ACTIONS_PER_RUN`.
pub fn build_actions(pairs: &[(String, String)], offers: &[Offer]) -> Vec<Value> {
    let mut actions = Vec::new();
    for ((parent_sku, _), offer) in pairs.iter().zip(offers.iter()) {
        if actions.len() >= MAX_ACTIONS_PER_RUN {
            break;
        }
        actions.push(shopee::offer_to_sync(parent_sku, offer));
        if actions.len() >= MAX_ACTIONS_PER_RUN {
            break;
        }
        if let Some(stock) = shopee::offer_to_stock(offer) {
            actions.push(stock);
        }
    }
    actions
}

#[cfg(target_arch = "wasm32")]
mod wasm {
    use super::*;
    use extism_pdk::*;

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

    // ==== PONTO DE TROCA — REAL_CALL ====
    // Live provider call. Only runs when the settings say so
    // (`Credentials::use_mock` is false: sandbox off plus real-looking keys).
    // Add the provider `sign` header here, computed over `body` with
    // `creds.secret_key`, following the signing rule of the affiliate docs —
    // and keep it out of every log. The mock path in `shopee.rs` stays for
    // tests and for sandbox installs.
    fn fetch_live_offers(creds: &Credentials, skus: &[String]) -> Result<Vec<Offer>, Error> {
        let (url, headers, body) = shopee::build_live_request(skus);
        let mut req = HttpRequest::new(url);
        req.method = Some("POST".to_string());
        for (k, v) in headers {
            req.headers.insert(k, v);
        }
        // sign: insert "x-sign" computed from creds.affiliate_id,
        // creds.secret_key and body here (provider signing rule).
        req.headers.insert(
            "x-affiliate-id".to_string(),
            creds.affiliate_id.clone(),
        );
        let resp = extism_pdk::http::request(&req, Some(body))?;
        if resp.status_code() != 200 {
            return Err(Error::msg(format!(
                "affiliate api answered {}",
                resp.status_code()
            )));
        }
        shopee::parse_live_response(&resp.body()).map_err(Error::msg)
    }

    #[plugin_fn]
    pub fn on_schedule(Json(input): Json<Value>) -> FnResult<Json<Value>> {
        let config = input.get("config").cloned().unwrap_or(Value::Null);
        let creds = Credentials::from_config(&config)
            .map_err(|e| Error::msg(e))?;
        let sandbox = config_bool(&config, "sandbox", true);

        let mut pairs = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES_PER_RUN {
            let page = read_page(cursor.as_deref())?;
            pairs.extend(collect_variants(&page));
            let more = page.get("has_more").and_then(Value::as_bool).unwrap_or(false);
            cursor = page
                .get("next_cursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            if !more || cursor.is_none() {
                break;
            }
        }

        let skus: Vec<String> = pairs.iter().map(|(_, sku)| sku.clone()).collect();
        let offers = if creds.use_mock() {
            shopee::mock_offers(&skus)
        } else {
            fetch_live_offers(&creds, &skus)?
        };
        let actions = build_actions(&pairs, &offers);

        info!(
            "affiliate-shopee: {} variants, {} actions (sandbox={})",
            pairs.len(),
            actions.len(),
            sandbox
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
    fn slug_becomes_parent_sku() {
        assert_eq!(slug_to_parent_sku("camiseta-basica"), "CAMISETA-BASICA");
        assert_eq!(slug_to_parent_sku("  jarra 2l! "), "JARRA-2L");
        assert_eq!(slug_to_parent_sku("---"), "");
    }

    #[test]
    fn variants_are_collected_oldest_first() {
        let page = json!({
            "products": [
                { "slug": "camiseta", "variants": [
                    { "sku": "camiseta-p" }, { "sku": " " }, { "sku": "CAMISETA-M" },
                ]},
                { "slug": "", "variants": [{ "sku": "ORPHAN" }] },
                { "slug": "caneca", "variants": [] },
            ],
            "has_more": false,
        });
        assert_eq!(
            collect_variants(&page),
            vec![
                ("CAMISETA".to_string(), "CAMISETA-P".to_string()),
                ("CAMISETA".to_string(), "CAMISETA-M".to_string()),
            ]
        );
    }

    #[test]
    fn pipeline_emits_price_round_trip_per_variant() {
        let pairs = vec![
            ("CAMISETA".to_string(), "CAMISETA-P".to_string()),
            ("CAMISETA".to_string(), "CAMISETA-M".to_string()),
        ];
        let skus: Vec<String> = pairs.iter().map(|(_, s)| s.clone()).collect();
        let actions = build_actions(&pairs, &shopee::mock_offers(&skus));
        assert_eq!(
            actions,
            vec![
                json!({ "type": "upsert_product", "sku": "CAMISETA-P",
                        "parent_sku": "CAMISETA", "price_cents": 4990 }),
                json!({ "type": "set_variant_stock", "sku": "CAMISETA-P",
                        "stock_quantity": 12 }),
                json!({ "type": "upsert_product", "sku": "CAMISETA-M",
                        "parent_sku": "CAMISETA", "price_cents": 5490 }),
                json!({ "type": "set_variant_stock", "sku": "CAMISETA-M",
                        "stock_quantity": 7 }),
            ]
        );
    }

    #[test]
    fn pipeline_caps_at_fifty_actions() {
        let pairs: Vec<(String, String)> = (0..100)
            .map(|i| ("P".to_string(), format!("SKU-{i}")))
            .collect();
        let skus: Vec<String> = pairs.iter().map(|(_, s)| s.clone()).collect();
        let actions = build_actions(&pairs, &shopee::mock_offers(&skus));
        assert_eq!(actions.len(), MAX_ACTIONS_PER_RUN);
    }
}
