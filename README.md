# Kedai

A point-of-sale back office and browser POS written in Rust: items with variants, multi-store stock,
purchase orders and transfers, employees with roles and timecards, customers with loyalty points, a
POS for sales, refunds and shifts, ten sales reports, API tokens with a REST API, and webhooks.

## Run it

```bash
cargo run --release
```

Then open http://127.0.0.1:3000, choose **Create a business account**, and you're in. The POS is at
**Open POS** in the top bar.

| Setting | Default | Meaning |
|---|---|---|
| `KEDAI_DB` | `sqlite://kedai.db` | SQLite database file (created and migrated on start) |
| `KEDAI_ADDR` | `127.0.0.1:3000` | Listen address |
| `RUST_LOG` | `kedai=info` | Log level |

Signing up creates the owner account (POS PIN `0000`), Owner / Administrator / Manager / Cashier roles,
one store, one POS device, Cash and Card payment types and three dining options. Shifts are on by
default, so open a shift on the POS before the first sale (or turn shifts off in Settings → Features).

## What's in it

| Area | Screens |
|---|---|
| Reports | Sales summary (with chart), by item, by category, by employee, by payment type, receipts (with cancel), by modifier, discounts, taxes, shifts. Every report filters by date, store and employee and exports CSV. |
| Items | Item list (search, category, stock filters, CSV export), item editor with up to three options and variants, per-store availability, price and stock, composite items, taxes and modifiers; categories, modifiers, discounts. |
| Inventory | Purchase orders (receive, partial receive, weighted average cost), transfer orders, stock adjustments, inventory counts, productions and disassembly, suppliers, inventory history, inventory valuation. |
| Employees | Employee list with PINs and store access, access rights (roles and permissions), timecards, total hours worked. |
| Customers | Customer base with search, detail and receipts, points adjustment, CSV import and export. |
| POS | Item grid with categories, search and barcode entry, variants, modifiers, variable prices and weights, notes, customers and loyalty points, discounts, split payments with change, refunds, printable receipts, shifts with pay in / pay out, time clock, cashier switching by PIN. |
| Integrations | API tokens, REST API (see [docs/API.md](docs/API.md)), webhooks with test delivery. |
| Settings | Features, payment types, loyalty, taxes, receipt, dining options, stores, POS devices, account. |

## How it's built

- **axum 0.8** web server, **maud** server-rendered HTML, a little vanilla JS (`static/app.js`, `static/pos.js`).
- **SQLite** through **sqlx** (runtime queries). Schema in `migrations/`. Money is stored as integer minor
  units; quantities are floats so items can be sold by weight.
- `src/sales.rs` is the single sale / refund / cancel engine. The POS asks it for live quotes, so the
  ticket total and the saved receipt always use the same rules.
- `src/stock.rs` is the only code that changes stock; every change is written to `stock_movements`, which
  feeds inventory history and valuation.
- Each back-office section is one file in `src/routes/`. Conventions are in [docs/CONVENTIONS.md](docs/CONVENTIONS.md).

```bash
cargo test     # unit and report tests
```

## Not included

Card-terminal and online payment integrations, subscription billing, e-invoicing integrations, kitchen
printers and customer displays, and a native mobile POS app.
