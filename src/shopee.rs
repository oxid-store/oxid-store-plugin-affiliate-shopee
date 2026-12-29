//! Isolated Shopee Affiliate provider client.
//!
//! Everything this plugin knows about the provider lives here: endpoint,
//! SHA256 request signing, Shopee URL parsing / short-link redirect extraction,
//! the GraphQL `productOfferV2` query/response shapes, and the mapping to
//! `upsert_product` actions. `lib.rs` only moves data between the core and
//! this module.
//!
//! Money is integer cents (`i64`) everywhere. No floats, no exceptions.

use std::fmt::Write as _;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Live GraphQL endpoint of the Shopee Affiliate Open API. Named in
/// `manifest.json` `permissions`.
pub const LIVE_GRAPHQL_URL: &str = "https://open-api.affiliate.shopee.com.br/graphql";

/// Exact hosts allowed for affiliate links.
const SHORT_HOST: &str = "s.shopee.com.br";
const LONG_HOSTS: [&str; 2] = ["shopee.com.br", "www.shopee.com.br"];

/// Max length kept when formatting a GraphQL error message.
const MAX_ERROR_MESSAGE_CHARS: usize = 200;

/// Credentials read from the plugin settings (never logged).
pub struct Credentials {
    pub affiliate_id: String,
    pub secret_key: String,
}

impl Credentials {
    /// Reads the settings the core hands to `on_schedule` / `self_test`.
    /// Unknown older keys are ignored.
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
        Ok(Self {
            affiliate_id,
            secret_key,
        })
    }
}

/// Price range returned by `productOfferV2` for one Shopee item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemOffer {
    pub item_id: i64,
    pub price_min_cents: i64,
    pub price_max_cents: i64,
}

/// Error returned while querying or parsing a single item offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferError {
    pub code: Option<i64>,
    pub message: String,
}

impl OfferError {
    /// True for API errors that apply to the whole run (bad credentials or
    /// signature, rate limit, or no API access).
    pub fn is_fatal(&self) -> bool {
        matches!(self.code, Some(10020 | 10030 | 10035))
    }

    pub fn display(&self) -> String {
        match self.code {
            Some(c) => format!("code {c}: {}", self.message),
            None => self.message.clone(),
        }
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut out = String::new();
    for (i, ch) in text.chars().enumerate() {
        if i >= max {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// Splits an `https://` URL into `(lowercased_host, path)` after stripping
/// query and fragment. Rejects non-https schemes, empty hosts, userinfo,
/// ports, backslashes, or whitespace in the authority.
pub fn split_https_url(raw: &str) -> Option<(String, &str)> {
    let url = raw.trim();
    if url.len() < 8 || !url[..8].eq_ignore_ascii_case("https://") {
        return None;
    }
    let rest = &url[8..];
    let without_qf = match rest.find(['?', '#']) {
        Some(idx) => &rest[..idx],
        None => rest,
    };
    let (authority, path) = match without_qf.find('/') {
        Some(idx) => (&without_qf[..idx], &without_qf[idx..]),
        None => (without_qf, ""),
    };
    if authority.is_empty()
        || authority.contains(['@', ':', '\\'])
        || authority.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some((authority.to_ascii_lowercase(), path))
}

/// True when `url` is an `https://` URL whose exact host is `s.shopee.com.br`.
pub fn is_short_shopee_url(url: &str) -> bool {
    matches!(split_https_url(url), Some((host, _)) if host == SHORT_HOST)
}

/// True when `url` is an `https://` URL whose exact host is one of the allowed
/// Shopee affiliate hosts (`s.shopee.com.br`, `shopee.com.br`, `www.shopee.com.br`).
pub fn is_allowed_shopee_url(url: &str) -> bool {
    matches!(
        split_https_url(url),
        Some((host, _)) if host == SHORT_HOST || LONG_HOSTS.contains(&host.as_str())
    )
}

fn parse_positive_i64_digits(raw: &str) -> Option<i64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let val: i64 = raw.parse().ok()?;
    if val <= 0 {
        return None;
    }
    Some(val)
}

/// Extracts the Shopee `itemId` from a long `shopee.com.br` or
/// `www.shopee.com.br` `https://` URL. Ignores query strings and fragments.
///
/// Supported path shapes:
/// - `/product/<shop>/<item>`
/// - `/<any>/<shop>/<item>` (last two segments numeric)
/// - `...-i.<shop>.<item>`
pub fn parse_item_id_from_url(raw: &str) -> Option<i64> {
    let (host, path) = split_https_url(raw)?;
    if !LONG_HOSTS.contains(&host.as_str()) {
        return None;
    }
    let trimmed = path.trim_end_matches('/');
    let segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();

    if segments.len() >= 3 {
        let shop = segments[segments.len() - 2];
        let item = segments[segments.len() - 1];
        if parse_positive_i64_digits(shop).is_some() {
            if let Some(id) = parse_positive_i64_digits(item) {
                return Some(id);
            }
        }
    }

    let last = *segments.last()?;
    let (_, ids) = last.rsplit_once("-i.")?;
    let (shop, item) = ids.split_once('.')?;
    if item.contains('.') || parse_positive_i64_digits(shop).is_none() {
        return None;
    }
    parse_positive_i64_digits(item)
}

/// Extracts the first `href="..."` from a 3xx redirect HTML body whose exact
/// host is `shopee.com.br` or `www.shopee.com.br`, decodes `&amp;`, and parses
/// the `itemId`.
pub fn extract_redirect_item_id(html: &str) -> Option<i64> {
    let lower = html.to_ascii_lowercase();
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find("href=\"") {
        let value_start = cursor + rel + "href=\"".len();
        let Some(rel_end) = html[value_start..].find('"') else {
            break;
        };
        let value_end = value_start + rel_end;
        let decoded = html[value_start..value_end].replace("&amp;", "&");
        if let Some((host, _)) = split_https_url(&decoded) {
            if LONG_HOSTS.contains(&host.as_str()) {
                return parse_item_id_from_url(&decoded);
            }
        }
        cursor = value_end + 1;
    }
    None
}

/// Returns true for HTTP redirect statuses returned by `s.shopee.com.br`.
pub fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Turns a positive decimal price string such as `"19.90"` or `"29.900"` into
/// integer cents without touching floats. Accepts trailing zeros beyond two
/// fraction digits; rejects other extra digits, zero, and negative values.
pub fn decimal_price_to_cents(raw: &str) -> Option<i64> {
    let raw = raw.trim().replace(',', ".");
    if raw.is_empty() || raw.starts_with('-') || raw.starts_with('+') {
        return None;
    }
    let mut parts = raw.split('.');
    let whole = parts.next()?;
    let mut frac = parts.next().unwrap_or("");
    if parts.next().is_some() || whole.is_empty() {
        return None;
    }
    if !whole.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if frac.len() > 2 {
        if !frac[2..].bytes().all(|b| b == b'0') {
            return None;
        }
        frac = &frac[..2];
    }
    let whole_val: i64 = whole.parse().ok()?;
    let frac_cents: i64 = match frac.len() {
        0 => 0,
        1 => frac.parse::<i64>().ok()? * 10,
        _ => frac.parse().ok()?,
    };
    let total = whole_val.checked_mul(100)?.checked_add(frac_cents)?;
    if total <= 0 {
        return None;
    }
    Some(total)
}

fn value_to_price_cents(value: &Value) -> Option<i64> {
    match value {
        Value::String(s) => decimal_price_to_cents(s),
        Value::Number(n) => decimal_price_to_cents(&n.to_string()),
        _ => None,
    }
}

fn value_to_item_id(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().filter(|id| *id > 0),
        Value::String(s) => s.trim().parse::<i64>().ok().filter(|id| *id > 0),
        _ => None,
    }
}

/// Computes lowercase hex `sha256(app_id + timestamp + body + secret)`.
/// Plain concatenation (not HMAC), matching the Shopee Affiliate Open API spec.
pub fn sign_request(app_id: &str, timestamp: i64, body: &str, secret: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(app_id.as_bytes());
    hasher.update(timestamp.to_string().as_bytes());
    hasher.update(body.as_bytes());
    hasher.update(secret.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Builds the signed `productOfferV2` GraphQL request for one `itemId`.
/// Returns `(url, headers, exact_body_bytes_as_string)`.
pub fn build_live_request(
    creds: &Credentials,
    item_id: i64,
    timestamp: i64,
) -> (String, Vec<(String, String)>, String) {
    let query = format!(
        "{{ productOfferV2(itemId: {item_id}, page: 1, limit: 1) {{ nodes {{ itemId priceMin priceMax }} }} }}"
    );
    let body = json!({ "query": query }).to_string();
    let signature = sign_request(&creds.affiliate_id, timestamp, &body, &creds.secret_key);
    let auth = format!(
        "SHA256 Credential={}, Timestamp={}, Signature={}",
        creds.affiliate_id, timestamp, signature
    );
    let headers = vec![
        ("content-type".to_string(), "application/json".to_string()),
        ("authorization".to_string(), auth),
    ];
    (LIVE_GRAPHQL_URL.to_string(), headers, body)
}

/// Parses a `productOfferV2` reply for a single requested `item_id`.
///
/// - `Err(OfferError)` when `errors` is present (even on HTTP 200), the JSON
///   is invalid, the returned `itemId` does not match, or prices are invalid.
/// - `Ok(None)` when `nodes` is empty.
/// - `Ok(Some(ItemOffer))` when a valid matching offer is returned.
pub fn parse_item_offer_response(
    expected_item_id: i64,
    body: &[u8],
) -> Result<Option<ItemOffer>, OfferError> {
    let reply: Value = serde_json::from_slice(body).map_err(|e| OfferError {
        code: None,
        message: format!("bad provider reply: {e}"),
    })?;

    if let Some(errors) = reply.get("errors").and_then(Value::as_array) {
        if !errors.is_empty() {
            let first = &errors[0];
            let code = first.pointer("/extensions/code").and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            });
            let msg = first
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("graphql error");
            return Err(OfferError {
                code,
                message: truncate_chars(msg, MAX_ERROR_MESSAGE_CHARS),
            });
        }
    }

    let nodes = reply
        .pointer("/data/productOfferV2/nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| OfferError {
            code: None,
            message: "provider reply has no data.productOfferV2.nodes".to_string(),
        })?;

    let Some(node) = nodes.first() else {
        return Ok(None);
    };

    let returned_id = node
        .get("itemId")
        .and_then(value_to_item_id)
        .ok_or_else(|| OfferError {
            code: None,
            message: "provider node missing valid itemId".to_string(),
        })?;

    if returned_id != expected_item_id {
        return Err(OfferError {
            code: None,
            message: format!(
                "provider returned itemId {returned_id}, expected {expected_item_id}"
            ),
        });
    }

    let price_min_cents = node
        .get("priceMin")
        .and_then(value_to_price_cents)
        .ok_or_else(|| OfferError {
            code: None,
            message: "provider node missing valid priceMin".to_string(),
        })?;

    let price_max_cents = node
        .get("priceMax")
        .and_then(value_to_price_cents)
        .ok_or_else(|| OfferError {
            code: None,
            message: "provider node missing valid priceMax".to_string(),
        })?;

    Ok(Some(ItemOffer {
        item_id: returned_id,
        price_min_cents,
        price_max_cents,
    }))
}

/// Builds the `upsert_product` price update action. Includes `product_id` when
/// available and omits `title`/`parent_sku` so unknown SKUs are refused.
pub fn offer_to_sync(product_id: Option<&str>, sku: &str, price_cents: i64) -> Value {
    let mut action = json!({
        "type": "upsert_product",
        "sku": sku,
        "price_cents": price_cents,
    });
    if let Some(pid) = product_id {
        if !pid.is_empty() {
            action["product_id"] = Value::String(pid.to_string());
        }
    }
    action
}

/// Builds the `upsert_product` action that creates a single default variant on
/// a link-only affiliate product.
pub fn offer_to_create(product_id: &str, sku: &str, price_cents: i64) -> Value {
    json!({
        "type": "upsert_product",
        "product_id": product_id,
        "sku": sku,
        "variant_title": "Padrão",
        "price_cents": price_cents,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_reject_blanks_and_ignore_old_keys() {
        assert!(Credentials::from_config(&json!({ "secret_key": "x" })).is_err());
        assert!(Credentials::from_config(&json!({ "affiliate_id": "x" })).is_err());
        let creds = Credentials::from_config(&json!({
            "affiliate_id": " 123456 ",
            "secret_key": " s3cr3t ",
            "legacy_flag": true
        }))
        .unwrap();
        assert_eq!(creds.affiliate_id, "123456");
        assert_eq!(creds.secret_key, "s3cr3t");
    }

    #[test]
    fn url_parsing_supports_all_three_formats_and_ignores_query_fragment() {
        assert_eq!(
            parse_item_id_from_url("https://shopee.com.br/product/1087841378/21199027010"),
            Some(21199027010)
        );
        assert_eq!(
            parse_item_id_from_url(
                "https://www.shopee.com.br/opaanlp/1087841378/21199027010?__mobile__=1#top"
            ),
            Some(21199027010)
        );
        assert_eq!(
            parse_item_id_from_url(
                "https://shopee.com.br/Fone-Bluetooth-i.1087841378.21199027010?sp_atk=abc#frag"
            ),
            Some(21199027010)
        );
        assert_eq!(
            parse_item_id_from_url("https://shopee.com.br/product/1087841378/21199027010/"),
            Some(21199027010)
        );
        assert_eq!(
            parse_item_id_from_url("https://shopee.com.br/opaanlp/1087841378/0"),
            None
        );
        assert_eq!(
            parse_item_id_from_url("https://shopee.com.br/opaanlp/abc/21199027010"),
            None
        );
        assert_eq!(
            parse_item_id_from_url("https://s.shopee.com.br/abc123"),
            None
        );
    }

    #[test]
    fn url_host_check_rejects_fake_and_insecure_hosts() {
        assert!(is_allowed_shopee_url("https://s.shopee.com.br/9ABC123"));
        assert!(is_allowed_shopee_url("https://shopee.com.br/product/1/2"));
        assert!(is_allowed_shopee_url("https://www.shopee.com.br/product/1/2"));
        assert!(is_short_shopee_url("https://s.shopee.com.br/9ABC123"));
        assert!(!is_short_shopee_url("https://shopee.com.br/product/1/2"));

        assert!(!is_allowed_shopee_url("https://shopee.com.br.evil.com/product/1/2"));
        assert!(!is_allowed_shopee_url("https://evilshopee.com.br/product/1/2"));
        assert!(!is_allowed_shopee_url("https://evil.com/?next=https://shopee.com.br/product/1/2"));
        assert!(!is_allowed_shopee_url("https://shopee.com.br@evil.com/product/1/2"));
        assert!(!is_allowed_shopee_url("https://shopee.com.br:8443/product/1/2"));
        assert!(!is_allowed_shopee_url("http://shopee.com.br/product/1/2"));
        assert_eq!(
            parse_item_id_from_url("https://shopee.com.br.evil.com/product/1/2"),
            None
        );
        assert_eq!(
            parse_item_id_from_url("https://evilshopee.com.br/product/1/2"),
            None
        );
    }

    #[test]
    fn extract_redirect_handles_real_301_html_body() {
        let html = r#"<a href="https://shopee.com.br/opaanlp/1087841378/21199027010?__mobile__=1&amp;exp_group=rollout&amp;gads_t_sig=xyz">Moved Permanently</a>."#;
        assert_eq!(extract_redirect_item_id(html), Some(21199027010));

        let fake_first = r#"<a href="https://shopee.com.br.evil.com/product/1/2">bad</a><a href="https://www.shopee.com.br/product/1087841378/21199027010?a=1&amp;b=2">ok</a>"#;
        assert_eq!(extract_redirect_item_id(fake_first), Some(21199027010));

        assert_eq!(extract_redirect_item_id("<html>no link</html>"), None);
        for status in [301, 302, 303, 307, 308] {
            assert!(is_redirect_status(status));
        }
        assert!(!is_redirect_status(200));
        assert!(!is_redirect_status(404));
    }

    #[test]
    fn decimal_strings_become_cents_without_floats() {
        assert_eq!(decimal_price_to_cents("49.90"), Some(4990));
        assert_eq!(decimal_price_to_cents("49.9"), Some(4990));
        assert_eq!(decimal_price_to_cents("49"), Some(4900));
        assert_eq!(decimal_price_to_cents("29.900"), Some(2990));
        assert_eq!(decimal_price_to_cents("29.9000"), Some(2990));
        assert_eq!(decimal_price_to_cents("0.99"), Some(99));
        assert_eq!(decimal_price_to_cents(" 19.90 "), Some(1990));
        assert_eq!(decimal_price_to_cents("0"), None);
        assert_eq!(decimal_price_to_cents("0.00"), None);
        assert_eq!(decimal_price_to_cents(""), None);
        assert_eq!(decimal_price_to_cents("-5.00"), None);
        assert_eq!(decimal_price_to_cents("19.999"), None);
        assert_eq!(decimal_price_to_cents("29.901"), None);
        assert_eq!(decimal_price_to_cents("abc"), None);
        assert_eq!(decimal_price_to_cents("19.9.0"), None);
    }

    #[test]
    fn signature_matches_independent_sha256_vector() {
        // Independent vector:
        // printf '%s' '1234561700000000{"query":"{ productOfferV2(itemId: 42, page: 1, limit: 1) { nodes { itemId priceMin priceMax } } }"}mysecret' | sha256sum
        let body = r#"{"query":"{ productOfferV2(itemId: 42, page: 1, limit: 1) { nodes { itemId priceMin priceMax } } }"}"#;
        let expected = "38110e128e810dce50a3fdad49ab28d2e0f31d24c468d51bf283aefbf68f6f48";
        assert_eq!(sign_request("123456", 1_700_000_000, body, "mysecret"), expected);
    }

    #[test]
    fn build_live_request_signs_exact_body_and_hides_secret() {
        let creds = Credentials {
            affiliate_id: "123456".to_string(),
            secret_key: "mysecret".to_string(),
        };
        let (url, headers, body) = build_live_request(&creds, 42, 1_700_000_000);
        assert_eq!(url, "https://open-api.affiliate.shopee.com.br/graphql");
        assert_eq!(
            body,
            r#"{"query":"{ productOfferV2(itemId: 42, page: 1, limit: 1) { nodes { itemId priceMin priceMax } } }"}"#
        );
        let auth = headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert_eq!(
            auth,
            "SHA256 Credential=123456, Timestamp=1700000000, Signature=38110e128e810dce50a3fdad49ab28d2e0f31d24c468d51bf283aefbf68f6f48"
        );
        assert!(!auth.contains("mysecret"));
        assert!(!body.contains("mysecret"));
    }

    #[test]
    fn parse_accepts_string_and_number_prices_and_item_id() {
        let with_strings = br#"{"data":{"productOfferV2":{"nodes":[
            {"itemId":"12345","priceMin":"49.900","priceMax":"59.9"}
        ]}}}"#;
        assert_eq!(
            parse_item_offer_response(12345, with_strings).unwrap(),
            Some(ItemOffer {
                item_id: 12345,
                price_min_cents: 4990,
                price_max_cents: 5990,
            })
        );

        let with_numbers = br#"{"data":{"productOfferV2":{"nodes":[
            {"itemId":12345,"priceMin":29.9,"priceMax":29.90}
        ]}}}"#;
        assert_eq!(
            parse_item_offer_response(12345, with_numbers).unwrap(),
            Some(ItemOffer {
                item_id: 12345,
                price_min_cents: 2990,
                price_max_cents: 2990,
            })
        );
    }

    #[test]
    fn parse_handles_empty_nodes_and_mismatched_item_id() {
        let empty = br#"{"data":{"productOfferV2":{"nodes":[]}}}"#;
        assert_eq!(parse_item_offer_response(10, empty).unwrap(), None);

        let wrong_id = br#"{"data":{"productOfferV2":{"nodes":[
            {"itemId":"99","priceMin":"10.00","priceMax":"10.00"}
        ]}}}"#;
        assert!(parse_item_offer_response(10, wrong_id).is_err());
    }

    #[test]
    fn parse_handles_graphql_errors_with_http_200() {
        let body = br#"{"errors":[{"message":"Invalid Signature","extensions":{"code":10020}}],"data":null}"#;
        let err = parse_item_offer_response(10, body).unwrap_err();
        assert_eq!(err.code, Some(10020));
        assert!(err.is_fatal());
        assert!(err.display().contains("10020"));
        assert!(err.display().contains("Invalid Signature"));

        let rate_limit = br#"{"errors":[{"message":"Rate limit","extensions":{"code":10030}}]}"#;
        assert!(parse_item_offer_response(10, rate_limit).unwrap_err().is_fatal());

        let no_access = br#"{"errors":[{"message":"No access","extensions":{"code":10035}}]}"#;
        assert!(parse_item_offer_response(10, no_access).unwrap_err().is_fatal());

        let other = br#"{"errors":[{"message":"Item unavailable","extensions":{"code":11001}}]}"#;
        let err = parse_item_offer_response(10, other).unwrap_err();
        assert!(!err.is_fatal());
    }

    #[test]
    fn offer_to_sync_includes_product_id_and_omits_parent_sku_and_title() {
        let action = offer_to_sync(Some("prod-123"), "SHOPEE-12345", 4990);
        assert_eq!(
            action,
            json!({
                "type": "upsert_product",
                "product_id": "prod-123",
                "sku": "SHOPEE-12345",
                "price_cents": 4990,
            })
        );
        assert!(action.get("parent_sku").is_none());
        assert!(action.get("title").is_none());
    }

    #[test]
    fn offer_to_create_emits_expected_shape() {
        assert_eq!(
            offer_to_create("prod-abc", "SHOPEE-12345", 3990),
            json!({
                "type": "upsert_product",
                "product_id": "prod-abc",
                "sku": "SHOPEE-12345",
                "variant_title": "Padrão",
                "price_cents": 3990,
            })
        );
    }
}
