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
| `KEDAI_BACKUP_DIR` | `backups/` next to the database | Where daily backups go |
| `KEDAI_BACKUP_KEEP` | `14` | How many daily backups to keep |
| `PUBLIC_URL` | unset | The site's public address, used for the e-invoice request QR on receipts |
| `MYINVOIS_CLIENT_ID`, `MYINVOIS_CLIENT_SECRET`, `MYINVOIS_CERT_PATH`, `MYINVOIS_CERT_PASSWORD` | unset | LHDN MyInvois API access and signing certificate (see [docs/EINVOICE.md](docs/EINVOICE.md)) |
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
| POS | Scan-first item grid with categories and search, scale-label weight barcodes, variants, modifiers, variable prices, notes, customers and loyalty points, discounts, hold sale, tips, 5-sen cash rounding, split payments with change, card approval codes, DuitNow QR, refunds, shifts with pay in / pay out, time clock, cashier switching by PIN. **Works offline**: keeps selling without internet and syncs safely later. Prints to Bluetooth, USB or serial thermal printers and opens the cash drawer (see [docs/PRINTERS.md](docs/PRINTERS.md)), or to any printer through the browser. Installable on a tablet's home screen. |
| E-invoice | LHDN MyInvois: taxpayer setup, monthly consolidated e-invoices, buyer-requested e-invoices from a QR on the receipt, submission and status (see [docs/EINVOICE.md](docs/EINVOICE.md)). |
| Integrations | API tokens (stored hashed), REST API (see [docs/API.md](docs/API.md)), webhooks with test delivery. |
| Settings | Features, payment types (cash rounding, tips), loyalty, taxes (by dining option), receipt, open tickets, dining options, stores, POS devices, account and language. |

## How it's built

- **axum 0.8** web server, **maud** server-rendered HTML, a little vanilla JS (`static/app.js`, `static/pos.js`).
- **SQLite** through **sqlx** (runtime queries). Schema in `migrations/`. Money is stored as integer minor
  units; quantities are floats so items can be sold by weight.
- `src/sales.rs` is the single sale / refund / cancel engine. The POS asks it for live quotes, so the
  ticket total and the saved receipt always use the same rules.
- The till works offline: a service worker (`static/pos-sw.js`) caches it, sales made without internet are
  kept in the browser and uploaded to `/pos/sync`, which records each exactly once (by its client id) with
  the time, price and receipt number the customer saw.
- Daily backups (`src/backup.rs`) and a `/health` check for the host.
- `src/stock.rs` is the only code that changes stock; every change is written to `stock_movements`, which
  feeds inventory history and valuation.
- `src/i18n.rs` holds the translation system: English text is the key and each module keeps its own Malay table.
- Each back-office section is one file in `src/routes/`. Conventions are in [docs/CONVENTIONS.md](docs/CONVENTIONS.md).

```bash
cargo test     # unit and report tests
```

Icons are from Google's Material Icons (Apache License 2.0). The Sini Mart name and logo belong to their owner.

## Not included

Integrated card terminals and dynamic (amount-carrying) DuitNow QR: both need a merchant account with a
payment provider and its SDK. Until then, card payments use a standalone terminal (with the approval code
recorded) and DuitNow uses the shop's static QR. Also not included: subscription billing, kitchen printers,
customer displays and a native mobile app (the till is a web app that can be installed on a tablet).
