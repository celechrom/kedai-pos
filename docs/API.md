# Sini Mart REST API (v1)

The API lets other apps read a business's catalog, stock, staff, customers and receipts, and create or
update customers. It lives under `/api/v1/`, speaks JSON only and never uses cookies.

The same endpoint list is shown in the back office at **Integrations → API tokens → API reference**
(`/integrations/api`, built from `ENDPOINTS` in `src/routes/api.rs`). Keep this file, that list and the
router in sync.

## Authentication

Create a token in the back office (**Integrations → API tokens**, permission `integrations`). The full
token is shown once, right after it is created; afterwards only a masked form (`f23f…44f6`) is listed.
Send it on every request:

```
Authorization: Bearer <token>
```

```
curl -H "Authorization: Bearer $KEDAI_TOKEN" http://localhost:3000/api/v1/stores
```

- A missing, malformed or unknown/deleted token answers `401` with a `WWW-Authenticate: Bearer` header.
- Every successful call updates the token's **Last used** time.
- A token only sees its own business. Ids that belong to another business (in the path, or as
  `store_id`) answer `404`, exactly as ids that don't exist.
- Deleting a token revokes it immediately.

## Conventions

| Topic | Rule |
|---|---|
| Money | Every amount (`price`, `cost`, `gross`, `net`, `total`, `amount`, `points`, ...) is an **integer in minor units** of the business currency: with 2 decimals, `1250` means 12.50. `GET /api/v1/business` returns `currency_decimals`. |
| Quantities | `quantity`, `in_stock`, `low_stock`, `optimal_stock`, `refunded_qty` are decimal numbers (items can be sold by weight). |
| Percentages | `rate` (taxes) and `percent` (discounts) are percentages, e.g. `6.0` = 6 %. |
| Times | Unix seconds, UTC. |
| Nulls | Optional values are `null` rather than omitted. |
| Errors | `{"error": "message"}` with a matching status code (see [Errors](#errors)). |

### Pagination

Every list endpoint takes:

| Parameter | Meaning |
|---|---|
| `limit` | Page size, default `50`, at least `1`; values above `250` are treated as `250`. |
| `cursor` | Opaque cursor from the previous page's `next_cursor`. Omit for the first page. |

and answers:

```json
{ "data": [ ... ], "next_cursor": "42" }
```

Rows come in ascending id order. Pass `next_cursor` back as `cursor` until it is `null`. Cursors are
id-based, so rows created while you page through still show up (at the end) and none are repeated.

### Errors

| Status | When |
|---|---|
| `400` | Bad query parameter (`limit=x`, `cursor=-1`, `created_from=yesterday`) or malformed JSON body |
| `401` | Missing or invalid token |
| `404` | Unknown id, an id of another business, or an unknown `/api/v1/...` path |
| `405` | Known path, unsupported method |
| `415` | Body sent without `Content-Type: application/json` |
| `422` | JSON is valid but a field is wrong (wrong type, `name` missing or empty, bad email, too long) |
| `500` | Server error (logged) |

```json
{ "error": "invalid or revoked API token" }
```

## Endpoints

| Method | Path | Parameters |
|---|---|---|
| GET | [`/api/v1/business`](#get-apiv1business) | |
| GET | [`/api/v1/stores`](#get-apiv1stores) | `limit`, `cursor` |
| GET | [`/api/v1/employees`](#get-apiv1employees) | `limit`, `cursor` |
| GET | [`/api/v1/categories`](#get-apiv1categories) | `limit`, `cursor` |
| GET | [`/api/v1/payment_types`](#get-apiv1payment_types) | `limit`, `cursor` |
| GET | [`/api/v1/taxes`](#get-apiv1taxes) | `limit`, `cursor` |
| GET | [`/api/v1/discounts`](#get-apiv1discounts) | `limit`, `cursor` |
| GET | [`/api/v1/modifiers`](#get-apiv1modifiers) | `limit`, `cursor` |
| GET | [`/api/v1/suppliers`](#get-apiv1suppliers) | `limit`, `cursor` |
| GET | [`/api/v1/items`](#get-apiv1items) | `limit`, `cursor` |
| GET | [`/api/v1/items/{id}`](#get-apiv1itemsid) | |
| GET | [`/api/v1/inventory`](#get-apiv1inventory) | `store_id`, `limit`, `cursor` |
| GET | [`/api/v1/customers`](#get-apiv1customers) | `limit`, `cursor` |
| GET | [`/api/v1/customers/{id}`](#get-apiv1customersid) | |
| POST | [`/api/v1/customers`](#post-apiv1customers) | JSON body |
| PUT | [`/api/v1/customers/{id}`](#put-apiv1customersid) | JSON body |
| GET | [`/api/v1/receipts`](#get-apiv1receipts) | `created_from`, `created_to`, `store_id`, `limit`, `cursor` |
| GET | [`/api/v1/receipts/{id}`](#get-apiv1receiptsid) | |

---

### GET /api/v1/business

The token's business. Use `currency_decimals` to turn minor units into amounts.

```json
{
  "id": 1,
  "name": "Kopi Satu",
  "country": "MY",
  "currency_symbol": "RM",
  "currency_decimals": 2,
  "utc_offset_minutes": 480
}
```

### GET /api/v1/stores

```json
{
  "data": [
    {
      "id": 1,
      "name": "Kopi Satu",
      "address": "",
      "city": "Kuala Lumpur",
      "region": "",
      "postcode": "",
      "phone": "",
      "description": "",
      "created_at": 1764370000
    }
  ],
  "next_cursor": null
}
```

### GET /api/v1/employees

PINs and passwords are never returned. `store_ids` lists the stores the employee can work in (every store
when `all_stores` is true or the employee is the owner).

```json
{
  "data": [
    {
      "id": 3,
      "name": "Cashier Ali",
      "email": "ali@example.test",
      "phone": "",
      "role": { "id": 4, "name": "Cashier" },
      "is_owner": false,
      "active": true,
      "all_stores": false,
      "store_ids": [3],
      "created_at": 1764370000
    }
  ],
  "next_cursor": null
}
```

`email` may be `null`.

### GET /api/v1/categories

```json
{ "data": [ { "id": 1, "name": "Drinks", "color": "#3f51b5" } ], "next_cursor": null }
```

### GET /api/v1/payment_types

`method` is one of `cash`, `card`, `check`, `other`.

```json
{ "data": [ { "id": 1, "name": "Cash", "method": "cash", "sort": 0 } ], "next_cursor": null }
```

### GET /api/v1/taxes

`kind` is `added` (charged on top of the price) or `included` (already inside the price).

```json
{ "data": [ { "id": 1, "name": "SST", "rate": 6.0, "kind": "added" } ], "next_cursor": null }
```

### GET /api/v1/discounts

`kind` is `percent` (then `percent` is set and `amount` is null) or `amount` (then `amount` is set, in
minor units, and `percent` is null). `restricted` discounts need a permitted employee at the POS.

```json
{
  "data": [
    { "id": 1, "name": "Staff 10%", "kind": "percent", "percent": 10.0, "amount": null, "restricted": true },
    { "id": 2, "name": "RM5 off", "kind": "amount", "percent": null, "amount": 500, "restricted": false }
  ],
  "next_cursor": null
}
```

### GET /api/v1/modifiers

Modifiers with their options; option `price` is added to the line price.

```json
{
  "data": [
    {
      "id": 1,
      "name": "Milk",
      "sort": 0,
      "options": [
        { "id": 1, "name": "Oat milk", "price": 200, "sort": 0 },
        { "id": 2, "name": "Soy milk", "price": 150, "sort": 1 }
      ]
    }
  ],
  "next_cursor": null
}
```

### GET /api/v1/suppliers

```json
{
  "data": [
    {
      "id": 1,
      "name": "Bean Co",
      "contact": "",
      "email": "orders@bean.test",
      "phone": "",
      "website": "",
      "address": "",
      "note": "",
      "created_at": 1764370000
    }
  ],
  "next_cursor": null
}
```

### GET /api/v1/items

Live (not deleted) items, each with its category, taxes, modifier ids and variants. Every item has at
least one variant.

- `sold_by`: `each` or `weight`.
- `option_names`: the item's option names (up to three); each variant's `options` pairs them with values.
- Variant `price`: base price in minor units, or `null` for a variable price entered at the POS.
- Variant `stores`: one entry per store of the business. `price` is the store's price override (`null` =
  use the variant price), `available` says whether it is sold there, `in_stock` is the current stock.

```json
{
  "data": [
    {
      "id": 1,
      "name": "Latte",
      "description": "",
      "category": { "id": 1, "name": "Drinks", "color": "#3f51b5" },
      "supplier_id": 1,
      "sold_by": "each",
      "track_stock": true,
      "is_composite": false,
      "color": "#9e9e9e",
      "option_names": ["Size"],
      "taxes": [ { "id": 1, "name": "SST", "rate": 6.0, "kind": "added" } ],
      "modifier_ids": [1],
      "variants": [
        {
          "id": 2,
          "sku": "LAT-L",
          "barcode": "9550002",
          "price": 1050,
          "cost": 260,
          "options": [ { "name": "Size", "value": "Large" } ],
          "stores": [
            { "store_id": 1, "available": true, "price": null, "in_stock": 25.0, "low_stock": 5.0, "optimal_stock": 40.0 },
            { "store_id": 3, "available": false, "price": 1100, "in_stock": 0.0, "low_stock": null, "optimal_stock": null }
          ]
        }
      ],
      "created_at": 1764370000,
      "updated_at": 1764370000
    }
  ],
  "next_cursor": "1"
}
```

`category` is `null` for uncategorised items; `supplier_id` may be `null`.

### GET /api/v1/items/{id}

One item, same shape as a list entry. Deleted items answer `404`.

### GET /api/v1/inventory

Stock level per variant and store, for live items that track stock. One row per (variant, store),
ordered by `variant_id` then `store_id`; a variant never stocked in a store shows `in_stock: 0.0`.
Optional `store_id` limits the rows to one store (`404` if it isn't one of the business's stores).
`limit` counts rows; the cursor has the form `<variant_id>_<store_id>`.

`GET /api/v1/inventory?limit=2`

```json
{
  "data": [
    { "variant_id": 1, "item_id": 1, "store_id": 1, "in_stock": 40.0, "low_stock": 10.0, "optimal_stock": 60.0 },
    { "variant_id": 1, "item_id": 1, "store_id": 3, "in_stock": 0.0, "low_stock": null, "optimal_stock": null }
  ],
  "next_cursor": "1_3"
}
```

### GET /api/v1/customers

`points` (loyalty balance, 1 point = 1 minor unit) and `total_spent` are minor units. `visits`,
`first_visit`, `last_visit`, `points` and `total_spent` are maintained by sales and are read-only here.

```json
{
  "data": [
    {
      "id": 1,
      "name": "Siti Aminah",
      "email": "siti@example.test",
      "phone": "+60123456789",
      "address": "",
      "city": "",
      "region": "",
      "postcode": "",
      "code": "C001",
      "note": "",
      "points": 120,
      "visits": 3,
      "total_spent": 4770,
      "first_visit": 1764380000,
      "last_visit": 1764400000,
      "created_at": 1764370000
    }
  ],
  "next_cursor": null
}
```

### GET /api/v1/customers/{id}

One customer, same shape as a list entry.

### POST /api/v1/customers

Creates a customer and fires the `customers.updated` webhook with the new customer as `data`.
Body (`Content-Type: application/json`); all fields are strings:

| Field | Rule |
|---|---|
| `name` | Required, not empty, up to 200 characters |
| `email` | Optional; when not empty it must look like an email address |
| `phone`, `address`, `city`, `region`, `postcode`, `code`, `note` | Optional |

Values are trimmed. Other fields (`id`, `points`, `visits`, ...) are ignored.

```
curl -X POST -H "Authorization: Bearer $KEDAI_TOKEN" -H "Content-Type: application/json" \
     -d '{"name": "Nur Aisyah", "email": "nur@example.test", "phone": "+60111", "code": "C010"}' \
     http://localhost:3000/api/v1/customers
```

Answers `201 Created` with a `Location: /api/v1/customers/4` header and the customer:

```json
{
  "id": 4,
  "name": "Nur Aisyah",
  "email": "nur@example.test",
  "phone": "+60111",
  "address": "",
  "city": "",
  "region": "",
  "postcode": "",
  "code": "C010",
  "note": "",
  "points": 0,
  "visits": 0,
  "total_spent": 0,
  "first_visit": null,
  "last_visit": null,
  "created_at": 1795910455
}
```

### PUT /api/v1/customers/{id}

Updates a customer and fires `customers.updated`. Same fields as `POST`; **fields you omit (or send as
`null`) keep their current values**, and `""` clears a field (except `name`, which can't be empty).
Answers `200` with the updated customer.

```
curl -X PUT -H "Authorization: Bearer $KEDAI_TOKEN" -H "Content-Type: application/json" \
     -d '{"city": "Petaling Jaya", "note": "Prefers oat milk"}' \
     http://localhost:3000/api/v1/customers/4
```

```json
{
  "id": 4,
  "name": "Nur Aisyah",
  "email": "nur@example.test",
  "phone": "+60111",
  "address": "",
  "city": "Petaling Jaya",
  "region": "",
  "postcode": "",
  "code": "C010",
  "note": "Prefers oat milk",
  "points": 0,
  "visits": 0,
  "total_spent": 0,
  "first_visit": null,
  "last_visit": null,
  "created_at": 1795910455
}
```

### GET /api/v1/receipts

Receipts with their lines (and each line's modifiers), discounts, taxes and payments.

| Parameter | Meaning |
|---|---|
| `created_from` | Unix seconds, inclusive: `created_at >= created_from` |
| `created_to` | Unix seconds, exclusive: `created_at < created_to` |
| `store_id` | Only this store (`404` if it isn't one of the business's stores) |
| `limit`, `cursor` | Pagination |

Receipt fields:

- `kind`: `sale` or `refund`; a refund has `refund_of` (the sale's id). All amounts are positive, also on refunds.
- `gross` = sum of line gross; `discount` = all discounts including redeemed points; `net` = `gross - discount`;
  `tax_added` = taxes charged on top; `tax_included` = taxes inside prices; `total` = `net + tax_added`
  (the amount paid); `cost` = cost of goods.
- `cancelled`: the receipt was cancelled in the back office.
- Line `unit_price` is the variant price before modifiers; line `gross` includes the modifiers. A line
  modifier's `amount` is its price times the line quantity. `refunded_qty` is how much of the line has
  been refunded.
- Tax `taxable` is the amount the tax was calculated on.

```json
{
  "data": [
    {
      "id": 1,
      "number": "1-1001",
      "kind": "sale",
      "refund_of": null,
      "store_id": 1,
      "device_id": 1,
      "employee_id": 1,
      "customer_id": 1,
      "dining_option_id": 1,
      "shift_id": null,
      "created_at": 1764380000,
      "gross": 1900,
      "discount": 190,
      "net": 1710,
      "tax_added": 103,
      "tax_included": 0,
      "total": 1813,
      "cost": 460,
      "points_earned": 18,
      "points_redeemed": 0,
      "note": "",
      "cancelled": false,
      "lines": [
        {
          "id": 1,
          "item_id": 1,
          "variant_id": 2,
          "category_id": 1,
          "name": "Latte",
          "variant_name": "Large",
          "quantity": 1.0,
          "unit_price": 1250,
          "gross": 1250,
          "discount": 125,
          "net": 1125,
          "tax": 68,
          "cost": 260,
          "refunded_qty": 0.0,
          "note": "",
          "modifiers": [ { "modifier_id": 1, "option_id": 1, "name": "Oat milk", "amount": 200 } ]
        }
      ],
      "discounts": [ { "discount_id": 1, "name": "Staff 10%", "amount": 190 } ],
      "taxes": [ { "tax_id": 1, "name": "SST", "rate": 6.0, "kind": "added", "taxable": 1710, "amount": 103 } ],
      "payments": [ { "payment_type_id": 2, "name": "Card", "method": "card", "amount": 1813 } ]
    }
  ],
  "next_cursor": "1"
}
```

(The example shows one of the receipt's two lines.) `device_id`, `customer_id`, `dining_option_id`,
`shift_id`, `category_id`, `discount_id`, `tax_id`, `payment_type_id`, `modifier_id` and `option_id` may be
`null`; the names on receipts are copies taken at the time of sale.

### GET /api/v1/receipts/{id}

One receipt, same shape as a list entry.

## Webhooks

Configured in the back office (**Integrations → Webhooks**). For each enabled webhook subscribed to an
event, Sini Mart sends `POST <url>` with:

```json
{ "event": "customers.updated", "created_at": 1795910455, "data": { "id": 4, "name": "Nur Aisyah", "...": "..." } }
```

| Event | When | `data` (current senders) |
|---|---|---|
| `receipts.created` | A sale or refund is recorded at the POS | `{"receipt_id", "number", "kind", "total"}`; fetch the rest with `GET /api/v1/receipts/{receipt_id}` |
| `customers.updated` | A customer is created or changed | The customer object (as in `GET /api/v1/customers/{id}`) from the API and the back office; POS loyalty updates send `{"customer_id"}` |
| `items.updated` | An item is created, changed or deleted | `{"item_id", ...}` (`"deleted": true` on delete); fetch with `GET /api/v1/items/{item_id}` |
| `inventory.updated` | Stock changes | `{"item_id", ...}`; fetch levels with `GET /api/v1/inventory` |

Treat the ids as the contract and re-read the record through the API when you need more than the payload
carries. Answer with any `2xx` status. Deliveries are fire-and-forget with a 10 second timeout and no
retries; the webhook list shows the last delivery's status (`200 OK`, `404 Not Found`, `error: ...`) and
time. **Send test** posts a sample payload for the webhook's event (ids `0`, plus `"test": true`), even
when the webhook is disabled, and shows the result.
