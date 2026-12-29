# Shopee Affiliate Sync

`integration` plugin for OxidStore that creates and updates prices of affiliate
products using the Shopee Affiliate Open API (`productOfferV2`).

> **Upgrade notice for 0.1.0 users:** version 0.1.0 shipped with a draft
> behavior that overwrote prices and stock across the entire catalog, including
> physical products. If you ran 0.1.0, review your product prices and stock in
> **Admin → Audit Log** and restore any unintended changes.

## What it asks the owner (review screen)

| Grant | Why |
| :--- | :--- |
| `capabilities.read: products` | Read affiliate products, `affiliate_url`, SKUs, and current prices |
| Host `open-api.affiliate.shopee.com.br` | Shopee Affiliate Open API GraphQL endpoint |
| Host `s.shopee.com.br` | Follow short affiliate links (without auth headers) to extract the `itemId` |
| Action `upsert_product` | Creates the default variant for link-only products and updates prices |
| Settings `affiliate_id` (App ID), `secret_key` | Credentials for SHA256 request signing; `secret_key` is encrypted and never logged |

## Primary flow: paste the Shopee affiliate link

> **Requires OxidStore `0.0.26` or newer** for automatic variant creation from
> `affiliate_url`. On older cores without `affiliate_url`, no link candidates
> are processed and SKU-based price sync keeps working as before.

1. Create an **affiliate** product (not archived) with no variants and paste
   the Shopee link in `affiliate_url`.
2. Accepted `https://` hosts (exact match only): `s.shopee.com.br`,
   `shopee.com.br`, and `www.shopee.com.br`.
3. For long links, the plugin extracts `itemId` from:
   - `https://shopee.com.br/product/<shopId>/<itemId>`
   - `https://shopee.com.br/<any>/<shopId>/<itemId>` (last two segments numeric)
   - `https://shopee.com.br/...-i.<shopId>.<itemId>`
4. For `s.shopee.com.br` short links, it sends a `GET` with no body and no
   authorization header, expects a `301`/`302`/`303`/`307`/`308` response, and
   extracts the first `shopee.com.br` / `www.shopee.com.br` `href` from the HTML
   body.
5. It queries `productOfferV2` and creates a **single** default variant
   (`"variant_title": "Padrão"`) priced at `priceMin`, because the API does not
   report prices per variation.
6. The generated SKU is `SHOPEE-<itemId>`. If that SKU already exists anywhere
   in the catalog (or was already emitted in the same run), it appends the first
   8 uppercase characters of `product_id`: `SHOPEE-<itemId>-<PREFIX8>`.

Products that already have any variant never get another variant created.

## Alternative: manual SKU

You can still manage variants manually using one of these SKU formats (trimmed,
uppercase) on non-archived `product_type == "affiliate"` products:

- `SHOPEE-<itemId>`
- `SHOPEE-<itemId>-<suffix>`

`<itemId>` must contain digits only, be greater than `0`, and fit in a signed
64-bit integer (`i64`).

## Pricing rule

`productOfferV2` only returns the listing's lowest (`priceMin`) and highest
(`priceMax`) price, not per-variation prices. The rule applies **per product +
`itemId`**:

- **Single variant** in that product for the `itemId`: receives `priceMin`.
- **Multiple variants** in that product for the `itemId`: all receive the price
  only when `priceMin == priceMax`; if they differ, none are changed and the
  plugin logs that pricing for those options is manual.
- Two different products pointing to the same `itemId` (each with one variant)
  both update independently, while the API is queried only once per run for
  that `itemId`.
- Unchanged prices do not emit an action.
- Price updates include `product_id`, `sku`, and `price_cents` (no `title` or
  `parent_sku`).
- Prices are integer cents (`i64`) everywhere.

## Rate limit and hourly rotation

The core limits each plugin call to 10 seconds and at most 50 actions. Each
hourly run queries up to **10 distinct items** total:

- Up to **5 new link candidates** (round-robin per hour).
- Remaining slots go to **existing SKU updates** (round-robin per hour). Unused
  new-candidate slots are automatically given to updates.

```text
start = ((unix_now / 3600) * limit) % total_items
```

Error codes `10020` (credential/signature), `10030` (rate limit), and `10035`
(no API access) stop the batch immediately; if no actions were collected yet,
the run returns an error. Other per-item errors and empty `nodes` are logged
and keep the current price.

## Build the `.oxid`

```bash
./build.sh   # needs Docker only; writes dist/affiliate-shopee.oxid
```

It runs `cargo build --release --target wasm32-unknown-unknown` in
`rust:1.85-slim` and zips `manifest.json` + `plugin.wasm` at the archive root.

## Tests

```bash
cargo test
```

The test suite covers URL parsing (3 formats, query/fragment stripping), exact
host validation, real 301 HTML redirect extraction, SKU parsing, old cores
without `affiliate_url`, duplicate SKU suffixing, two products sharing an
`itemId`, per-product single/multi-variant pricing rules, budget allocation and
round-robin rotation, SHA256 signing vector verification, `priceMin`/`priceMax`
parsing, and GraphQL errors with HTTP 200.
