<p align="center"><img src="static/brand/logo-banner.png" alt="Sini Mart" width="360"></p>

# Sini Mart POS

A retail point-of-sale back office and browser POS written in Rust, in English and Bahasa Melayu: items with
variants and per-store stock, purchase orders and transfers, employees with roles and timecards, customers
with loyalty points, a POS for sales, refunds, open tickets and shifts, ten sales reports, API tokens with a
REST API, and webhooks.

## Run it

```bash
cargo run --release
```

Then open http://127.0.0.1:3000, choose **Create a business account** (pick English or Bahasa Melayu), and
you're in. The POS is behind **Open POS** in the top bar.

| Setting | Default | Meaning |
|---|---|---|
| `KEDAI_DB` | `sqlite://kedai.db` | SQLite database file (created and migrated on start) |
| `KEDAI_ADDR` | `127.0.0.1:3000` | Listen address. Without it, a `PORT` variable (set by most hosts) listens on `0.0.0.0:$PORT`. |
| `SMTP_HOST`, `SMTP_PORT`, `SMTP_USERNAME`, `SMTP_PASSWORD`, `SMTP_FROM`, `SMTP_TLS` | unset (`SMTP_PORT` 587, `SMTP_TLS` `starttls`; also `tls` or `none`) | Outgoing email for sending purchase orders to suppliers. Without them, a prefilled email link is offered instead. |
| `RUST_LOG` | `kedai=info` | Log level |

Signing up creates the owner account (POS PIN `0000`), Owner / Administrator / Manager / Cashier roles, one
store, one POS device, Cash and Card payment types and three dining options. Shifts are on by default, so
open a shift on the POS before the first sale, or turn shifts off in Settings → Features.

## Deploy

[![Deploy to Render](https://render.com/images/deploy-to-render-button.svg)](https://render.com/deploy?repo=https://github.com/celechrom/kedai-pos)

The repository includes a `Dockerfile` and a Render blueprint (`render.yaml`): use the button above, or on
render.com choose **New → Blueprint** and pick this repository. It runs one web service in Singapore with a
1 GB persistent disk at `/data` for the SQLite database (a paid instance type is needed for the disk). The
first build compiles Rust and takes several minutes. Back up `/data/kedai.db` from the Render shell.

## What's in it

| Area | Screens |
|---|---|
| Reports | Sales summary (chart, tips), by item, by category, by employee, by payment type, receipts (with cancel), by modifier, discounts, taxes, shifts. Date, store and employee filters, a column picker, CSV export. |
| Items | Item list, item editor with variants, per-store availability, price and stock, composite items, taxes and modifiers, POS tile colour and shape or photo; CSV import and export; barcode label printing; item history; categories, modifiers, discounts. |
| Inventory | Purchase orders (receive, partial receive, average cost, print/PDF, email to supplier, CSV import), transfer orders, stock adjustments, inventory counts, productions and disassembly, suppliers, inventory history, inventory valuation. |
| Employees | Employee list with PINs and store access, access rights (roles and permissions), timecards, total hours worked. |
| Customers | Customer base with search, detail and receipts, points adjustment, CSV import and export. |
| POS | Item grid with categories, search and barcode entry, variants, modifiers, variable prices and weights, notes, customers and loyalty points, discounts, open tickets with saved names, tips, cash rounding, split payments with change, refunds, printable receipts, shifts with pay in / pay out, time clock, cashier switching by PIN. |
| Integrations | API tokens (stored hashed), REST API (see [docs/API.md](docs/API.md)), webhooks with test delivery. |
| Settings | Features, payment types (cash rounding, tips), loyalty, taxes (by dining option), receipt, open tickets, dining options, stores, POS devices, account and language. |

## How it's built

- **axum 0.8** web server, **maud** server-rendered HTML, a little vanilla JS (`static/app.js`, `static/pos.js`).
- **SQLite** through **sqlx** (runtime queries). Schema in `migrations/`. Money is stored as integer minor
  units; quantities are floats so items can be sold by weight.
- `src/sales.rs` is the single sale / refund / cancel engine. The POS asks it for live quotes, so the
  ticket total and the saved receipt always use the same rules.
- `src/stock.rs` is the only code that changes stock; every change is written to `stock_movements`, which
  feeds inventory history and valuation.
- `src/i18n.rs` holds the translation system: English text is the key and each module keeps its own Malay table.
- Each back-office section is one file in `src/routes/`. Conventions are in [docs/CONVENTIONS.md](docs/CONVENTIONS.md).

```bash
cargo test     # unit and report tests
```

Icons are from Google's Material Icons (Apache License 2.0). The Sini Mart name and logo belong to their owner.

## Not included

Card-terminal and online payment integrations, subscription billing, e-invoicing integrations, kitchen
printers and customer displays, and a native mobile POS app.
