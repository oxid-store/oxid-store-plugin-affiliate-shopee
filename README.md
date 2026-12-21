# Shopee Affiliate Sync

`integration` plugin: on a schedule it reads the catalog through
`read_products`, asks the Shopee Affiliate Open API (`productOfferV2`) for its
offers and pays the store back with `upsert_product` (price per variation,
grouped by `parent_sku`) and `set_variant_stock`.

Status: scaffold. While the provider answers sit behind a login nobody has
here, offers come from the deterministic mock in
[`src/shopee.rs`](src/shopee.rs); the swap to the live call is one marked
function (`fetch_live_offers` in [`src/lib.rs`](src/lib.rs), `REAL_CALL`).

## What it asks the owner (review screen)

| Grant | Why |
| :--- | :--- |
| `capabilities.read: products` | Read variants and SKUs to ask the provider for (no cost) |
| Host `open-api.affiliate.shopee.com` | The affiliate GraphQL API; the only host called, and only with `sandbox` off |
| Actions `upsert_product`, `set_variant_stock` | Write back price and stock; the owner approves them like any action |
| Settings `affiliate_id`, `secret_key`, `sandbox` (default on) | Credentials are `secret` and never logged; sandbox makes zero network calls |

## Build the `.oxid`

```bash
./build.sh   # needs Docker only; writes dist/affiliate-shopee.oxid
```

It runs `cargo build --release --target wasm32-unknown-unknown` in
`rust:1.85-slim` and zips `manifest.json` + `plugin.wasm` at the archive root.

## Try it against the sandbox (fake key, no network)

1. Upload `dist/affiliate-shopee.oxid` in **Admin → Plugins** and install it.
2. Fill `affiliate_id = test`, `secret_key = test`, keep **Sandbox** on.
   (`test`/`fake` keys always stay offline, even with Sandbox off.)
3. Activate. Every 60 minutes (minimum allowed is 5) `on_schedule` reads up
   to 20 `read_products` pages, maps each variant SKU to a mock offer and
   returns at most 50 actions — `upsert_product` first, then
   `set_variant_stock` per variant.

Price round-trip for a known SKU via Admin/MCP (sandbox, fake key):

```bash
# scheduled run emits, for a CAMISETA-P variant at 49.90:
{"type": "upsert_product", "sku": "CAMISETA-P",
 "parent_sku": "CAMISETA", "price_cents": 4990}
# the core applies the price; a zero or negative price is refused.
```

`parent_sku` is the product slug uppercased (`camiseta-basica` →
`CAMISETA-BASICA`): variants of one product share it, and unknown SKUs join
the product of their `parent_sku` instead of going on sale.

## Going live

1. Turn **Sandbox** off, fill the real `affiliate_id`/`secret_key`.
2. Replace the `mock_offers` call with `fetch_live_offers` (marked
   `PONTO DE TROCA — REAL_CALL`): add the provider `sign` header over the
   `productOfferV2` body with `secret_key`, following the affiliate signing
   rule. Confirm the node shape in `parse_live_response` against the provider
   docs — price must arrive as a decimal string so it becomes cents in
   `decimal_price_to_cents`, never through a float.
3. `cargo test`, `./build.sh`, install the update and approve the host: the
   update stays off until the owner turns it on again.

Money is integer cents (`i64`) end to end. Never commit real credentials:
settings live in the Admin only.

## Tests

```bash
cargo test --locked   # mapping response→ProductSync, cents parsing, pipeline cap
```

The suite covers: decimal→cents without floats (and its rejections),
mock determinism, live-response→`upsert_product` with `parent_sku`,
`set_variant_stock`, the 50-action cap, and sandbox defaults. The wasm
exports are thin wiring over the tested pure functions.
