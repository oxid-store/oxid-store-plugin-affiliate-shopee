# Shopee Affiliate Sync

`integration` plugin for OxidStore that reads affiliate products via
`read_products`, queries the Shopee Affiliate Open API (`productOfferV2`) by
`itemId`, and emits `upsert_product` price updates (never creating variants or
modifying stock).

> **Upgrade notice for 0.1.0 users:** version 0.1.0 shipped with a draft
> behavior that overwrote prices and stock across the entire catalog, including
> physical products. If you ran 0.1.0, review your product prices and stock in
> **Admin → Audit Log** and restore any unintended changes.

## What it asks the owner (review screen)

| Grant | Why |
| :--- | :--- |
| `capabilities.read: products` | Read affiliate products, SKUs, and current prices |
| Host `open-api.affiliate.shopee.com.br` | Shopee Affiliate Open API GraphQL endpoint |
| Action `upsert_product` | Updates price only (`sku` and `price_cents`, no `parent_sku` or `title`) |
| Settings `affiliate_id` (App ID), `secret_key` | Credentials for SHA256 request signing; `secret_key` is encrypted and never logged |

## SKU format and finding the `itemId`

Only products with `product_type == "affiliate"` and `status != "archived"` are
processed. Variants must use one of these SKU formats (trimmed, uppercase):

- `SHOPEE-<itemId>`
- `SHOPEE-<itemId>-<suffix>`

`<itemId>` must contain digits only, be greater than `0`, and fit in a signed
64-bit integer (`i64`). Everything else (including physical products and plain
SKUs) is ignored.

To find the `itemId` in a Shopee listing URL:

- `https://shopee.com.br/...-i.<shopId>.<itemId>` → use `<itemId>`
- `https://shopee.com.br/product/<shopId>/<itemId>` → use `<itemId>`

## Pricing rule

`productOfferV2` only returns the listing's lowest (`priceMin`) and highest
(`priceMax`) price, not per-variation prices:

- **Single variant** for an `itemId`: receives `priceMin`.
- **Multiple variants** for an `itemId`: all receive the price only when
  `priceMin == priceMax`; if they differ, none are changed and the plugin logs
  that pricing for those options is manual.
- Unchanged prices do not emit an action.
- Actions omit `parent_sku` and `title`, so unknown SKUs are refused by the
  core instead of creating variants.
- Prices are integer cents (`i64`) everywhere.

## Rate limit and hourly rotation

The core limits each plugin call to 10 seconds and at most 50 actions. This
plugin queries up to **10 distinct `itemId`s per hourly run** using stateless
round-robin rotation:

```text
start = ((unix_now / 3600) * 10) % total_items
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

The test suite covers SKU parsing, product/variant filtering, independent
SHA256 signing vector verification, `priceMin`/`priceMax` parsing (strings,
numbers, trailing zeros, rejections), GraphQL errors with HTTP 200, single vs.
multi-variant rules, unchanged price skipping, and hourly round-robin rotation.
