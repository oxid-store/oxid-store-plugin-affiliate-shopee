//! Isolated Shopee Affiliate provider client.
//!
//! Everything this plugin knows about the provider lives here: endpoints, the
//! GraphQL `productOfferV2` shape, the mock used while the real API is out of
//! reach, and the mapping from an offer to a `ProductSync` action the core
//! understands. `lib.rs` only moves data between the core and this module.
//!
//! Money is integer cents (`i64`) everywhere. No floats, no exceptions.

use serde_json::{json, Value};

/// Live GraphQL endpoint of the Shopee Affiliate Open API. Named in
/// `manifest.json` `permissions`, the only host this plugin may call.
pub const LIVE_GRAPHQL_URL: &str = "https://open-api.affiliate.shopee.com/graphql";

/// Credentials read from the plugin settings (never logged).
pub struct Credentials {
    pub affiliate_id: String,
    pub secret_key: String,
    pub sandbox: bool,
}

impl Credentials {
    /// Reads the settings the core hands to `on_schedule` / `self_test`.
    /// `sandbox` defaults to `true` so a fresh install makes no network calls.
    pub fn from_config(config: &Value) -> Result<Self, String> {
        let text = |key: &str| {
            config
                .get(key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_string()
        };
        let affiliate_id = text("affiliate_id");
        let secret_key = text("secret_key");
        if affiliate_id.is_empty() {
            return Err("fill in affiliate_id".to_string());
        }
        if secret_key.is_empty() {
            return Err("fill in secret_key".to_string());
        }
        Ok(Self { affiliate_id, secret_key, sandbox: config_bool(config, "sandbox", true) })
    }

    /// True while there is no point calling the provider: sandbox mode, or the
    /// documented throwaway credentials used to exercise the flow.
    pub fn use_mock(&self) -> bool {
        if self.sandbox {
            return true;
        }
        let looks_fake = |s: &str| {
            let s = s.trim().to_lowercase();
            s == "test" || s == "fake" || s == "changeme" || s.starts_with("test-")
        };
        looks_fake(&self.affiliate_id) || looks_fake(&self.secret_key)
    }
}

/// Reads a boolean setting, accepting the bool and the usual string forms the
/// Admin may store. Missing key falls back to `default`.
pub fn config_bool(config: &Value, key: &str, default: bool) -> bool {
    match config.get(key) {
        None => default,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or_default() != 0,
        Some(Value::String(s)) => {
            matches!(s.trim().to_lowercase().as_str(), "true" | "1" | "yes" | "on")
        }
        _ => default,
    }
}

/// One affiliate offer matched to one store variant. Prices are integer cents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub sku: String,
    pub price_cents: i64,
    pub stock_quantity: Option<i32>,
}

/// Mock fixture: exact offers for the SKUs the README and the tests use.
const MOCK_FIXTURE: [(&str, i64, i32); 2] =
    [("CAMISETA-P", 4990, 12), ("CAMISETA-M", 5490, 7)];

/// Stand-in for the provider while its API answers sit behind a login nobody
/// has here. Deterministic per SKU so a scheduled run is idempotent: the same
/// catalog always maps to the same actions.
pub fn mock_offers(skus: &[String]) -> Vec<Offer> {
    skus.iter()
        .map(|sku| {
            let key = sku.trim().to_uppercase();
            if let Some((_, price, stock)) =
                MOCK_FIXTURE.iter().find(|(s, _, _)| *s == key)
            {
                Offer { sku: key, price_cents: *price, stock_quantity: Some(*stock) }
            } else {
                let sum: u64 = key.bytes().map(u64::from).sum();
                Offer {
                    sku: key,
                    price_cents: 1990 + (sum % 5000) as i64,
                    stock_quantity: Some((10 + sum % 20) as i32),
                }
            }
        })
        .collect()
}

/// Turns a decimal price string such as `"19.90"` into integer cents without
/// touching floats. Returns `None` for anything that is not a plain
/// non-negative decimal with at most two fraction digits.
pub fn decimal_price_to_cents(raw: &str) -> Option<i64> {
    let raw = raw.trim().replace(',', ".");
    if raw.is_empty() || raw.starts_with('-') || raw.starts_with('+') {
        return None;
    }
    let mut parts = raw.split('.');
    let whole = parts.next()?;
    let frac = parts.next().unwrap_or("");
    if parts.next().is_some() || whole.is_empty() || frac.len() > 2 {
        return None;
    }
    if !whole.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let cents: i64 = whole.parse().ok()?;
    let frac_cents: i64 = match frac.len() {
        0 => 0,
        1 => frac.parse::<i64>().ok()? * 10,
        _ => frac.parse().ok()?,
    };
    cents.checked_mul(100)?.checked_add(frac_cents)
}

/// Builds the `upsert_product` action for one offer. `parent_sku` groups the
/// variants of one product; unknown SKUs join the product of their
/// `parent_sku` instead of going on sale.
pub fn offer_to_sync(parent_sku: &str, offer: &Offer) -> Value {
    json!({
        "type": "upsert_product",
        "sku": offer.sku,
        "parent_sku": parent_sku,
        "price_cents": offer.price_cents,
    })
}

/// Builds the `set_variant_stock` action for one offer, when it carries stock.
pub fn offer_to_stock(offer: &Offer) -> Option<Value> {
    offer.stock_quantity.map(|stock_quantity| {
        json!({
            "type": "set_variant_stock",
            "sku": offer.sku,
            "stock_quantity": stock_quantity,
        })
    })
}

// ---------------------------------------------------------------------------
// PONTO DE TROCA — REAL_CALL: live provider call.
// ---------------------------------------------------------------------------
// `mock_offers` above answers today. To go live, keep every signature in this
// module and swap the *source* of the offers: replace the `mock_offers` call
// in `lib.rs` with `fetch_live_offers`, implemented as:
//
// 1. `let (url, headers, body) = build_live_request(creds, &skus);`
// 2. `let resp = extism_pdk::http::request(&req, Some(body))?;`
//    (core allows only the `permissions` hosts; the body is signed with
//    `secret_key` — never logged)
// 3. `parse_live_response(&resp.body())`
//
// Nothing else changes: mapping and tests below stay valid because the live
// path returns the same `Offer` values.

/// Builds a `productOfferV2` GraphQL request for the live path. Returns the
/// URL, the headers (without the signature) and the JSON body. The exact
/// signing rule ships with the provider credentials; add the `sign` header at
/// the marked line in `lib.rs::fetch_live_offers`, computed over `body`.
pub fn build_live_request(skus: &[String]) -> (String, Vec<(String, String)>, String) {
    let body = json!({
        "query": "query offers($q: String!) { productOfferV2(keyword: $q, limit: 50) { nodes { sku price stock } } }",
        "variables": { "q": skus.join(" ") },
    });
    let headers = vec![
        ("content-type".to_string(), "application/json".to_string()),
        ("x-affiliate-id".to_string(), "see fetch_live_offers".to_string()),
    ];
    (LIVE_GRAPHQL_URL.to_string(), headers, body.to_string())
}

/// Parses a live `productOfferV2` reply into offers. Expected node shape:
/// `{ "sku": "CAMISETA-P", "price": "49.90", "stock": 12 }`. Price arrives as
/// a decimal string and is converted with `decimal_price_to_cents`, so a
/// provider float never becomes one of ours.
pub fn parse_live_response(body: &[u8]) -> Result<Vec<Offer>, String> {
    let reply: Value =
        serde_json::from_slice(body).map_err(|e| format!("bad provider reply: {e}"))?;
    let nodes = reply
        .pointer("/data/productOfferV2/nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| "provider reply has no data.productOfferV2.nodes".to_string())?;
    nodes
        .iter()
        .map(|n| {
            let sku = n
                .get("sku")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_uppercase())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "provider node without sku".to_string())?;
            let price = n.get("price").and_then(Value::as_str).unwrap_or("");
            let price_cents = decimal_price_to_cents(price)
                .ok_or_else(|| format!("provider price is not a decimal: {price:?}"))?;
            if price_cents <= 0 {
                return Err("provider price must be positive".to_string());
            }
            Ok(Offer {
                sku,
                price_cents,
                stock_quantity: n
                    .get("stock")
                    .and_then(Value::as_i64)
                    .and_then(|s| i32::try_from(s).ok()),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Value {
        json!({ "affiliate_id": "123", "secret_key": "s3cr3t", "sandbox": true })
    }

    #[test]
    fn credentials_default_to_sandbox() {
        let creds = Credentials::from_config(&json!({
            "affiliate_id": "123", "secret_key": "s3cr3t",
        }))
        .unwrap();
        assert!(creds.sandbox);
        assert!(creds.use_mock());
    }

    #[test]
    fn credentials_reject_blanks() {
        assert!(Credentials::from_config(&json!({ "secret_key": "x" })).is_err());
        assert!(Credentials::from_config(&json!({ "affiliate_id": "x" })).is_err());
        assert!(Credentials::from_config(&config()).is_ok());
    }

    #[test]
    fn fake_keys_stay_offline_even_outside_sandbox() {
        let creds = Credentials::from_config(&json!({
            "affiliate_id": "test", "secret_key": "test", "sandbox": false,
        }))
        .unwrap();
        assert!(creds.use_mock());
    }

    #[test]
    fn real_keys_outside_sandbox_go_live() {
        let creds = Credentials::from_config(&json!({
            "affiliate_id": "live-99", "secret_key": "live-secret", "sandbox": false,
        }))
        .unwrap();
        assert!(!creds.use_mock());
    }

    #[test]
    fn decimal_strings_become_cents_without_floats() {
        assert_eq!(decimal_price_to_cents("49.90"), Some(4990));
        assert_eq!(decimal_price_to_cents("49.9"), Some(4990));
        assert_eq!(decimal_price_to_cents("49"), Some(4900));
        assert_eq!(decimal_price_to_cents("0.99"), Some(99));
        assert_eq!(decimal_price_to_cents(" 19.90 "), Some(1990));
        assert_eq!(decimal_price_to_cents(""), None);
        assert_eq!(decimal_price_to_cents("-5.00"), None);
        assert_eq!(decimal_price_to_cents("19.999"), None);
        assert_eq!(decimal_price_to_cents("abc"), None);
        assert_eq!(decimal_price_to_cents("19.9.0"), None);
    }

    #[test]
    fn mock_is_deterministic_and_matches_fixture() {
        let skus = vec!["camiseta-p".to_string(), "CAMISETA-M".to_string()];
        let first = mock_offers(&skus);
        let second = mock_offers(&skus);
        assert_eq!(first, second);
        assert_eq!(
            first[0],
            Offer { sku: "CAMISETA-P".to_string(), price_cents: 4990, stock_quantity: Some(12) }
        );
        assert_eq!(first[1].price_cents, 5490);
        assert!(first.iter().all(|o| o.price_cents > 0));
    }

    #[test]
    fn response_maps_to_product_sync_with_parent_sku() {
        let body = br#"{"data":{"productOfferV2":{"nodes":[
            {"sku":"CAMISETA-P","price":"49.90","stock":12},
            {"sku":"CAMISETA-M","price":"54.90","stock":7}
        ]}}}"#;
        let offers = parse_live_response(body).unwrap();
        assert_eq!(offers.len(), 2);
        let sync = offer_to_sync("CAMISETA", &offers[0]);
        assert_eq!(
            sync,
            json!({
                "type": "upsert_product",
                "sku": "CAMISETA-P",
                "parent_sku": "CAMISETA",
                "price_cents": 4990,
            })
        );
        let stock = offer_to_stock(&offers[0]).unwrap();
        assert_eq!(
            stock,
            json!({
                "type": "set_variant_stock",
                "sku": "CAMISETA-P",
                "stock_quantity": 12,
            })
        );
    }

    #[test]
    fn live_response_rejects_bad_prices() {
        let zero = br#"{"data":{"productOfferV2":{"nodes":[{"sku":"X","price":"0.00"}]}}}"#;
        assert!(parse_live_response(zero).is_err());
        let text = br#"{"data":{"productOfferV2":{"nodes":[{"sku":"X","price":"free"}]}}}"#;
        assert!(parse_live_response(text).is_err());
        let missing = br#"{"data":{}}"#;
        assert!(parse_live_response(missing).is_err());
    }
}
