# Sini Mart code conventions

Sini Mart (crate name `kedai`) is a POS back office in Rust: axum 0.8 + sqlx 0.8 (SQLite, runtime queries,
no compile-time query macros) + maud 0.27 server-rendered HTML. One binary. See `README.md` for the product
scope and `migrations/` for the schema. The product name shown to users is **Sini Mart**; never show
"Kedai" or the name of any other POS product in the UI.

## Translation (English and Bahasa Melayu)
Every piece of user-visible text goes through the business's language (`ctx.biz.language`, `en` | `ms`):
- Fixed text: `ctx.t("Item list")`. Text with values: `ctx.tf("{} items imported.", &[&n])` (`{}` filled in order).
  Keys must be string literals (`&'static str`). Translate before passing text into helpers like `ui::empty`.
- Each module has `pub const MS: crate::i18n::Dict = &[("English", "Melayu"), ...];` at the bottom of its file.
  Add a Malay entry for **every** key your file uses. Use natural Malaysian retail Malay (e.g. "Ringkasan jualan",
  "Senarai item", "Inventori", "Pekerja", "Pelanggan", "Tetapan", "Resit", "Pesanan belian", "Pembekal",
  "Syif", "Diskaun", "Cukai", "Simpan", "Batal", "Padam"). Words shared by every screen are in `i18n::COMMON`
  (Save, Cancel, Delete, Name, Store, Total, Price, Cost, ...): don't repeat those.
- Not translated: data (item names...), CSV column headers, JSON APIs, log messages.
- `cargo test` checks that no translation is blank.

## Running
```
KEDAI_DB=sqlite:///tmp/kedai-dev.db KEDAI_ADDR=127.0.0.1:3000 cargo run
```
Sign up at `/register` (creates a business, Owner/Administrator/Manager/Cashier roles, the owner employee
with PIN 0000, one store, one POS device "POS 1", payment types Cash and Card, three dining options).
`sqlite3` and `curl` are available for seeding and smoke tests.

## Shared modules (don't edit unless you own them)
| Module | What it gives you |
|---|---|
| `auth` | `Ctx` extractor (signed-in user + business). `ctx.require("perm")?`, `ctx.can()`, `ctx.require_pos()?`, `ctx.money(minor)`, `ctx.amount(minor)` (for inputs), `ctx.parse_money(&str)`, `ctx.dt(ts)`, `ctx.date(ts)`, `ctx.tz()`, `ctx.biz` (business settings), `auth::PERMISSIONS`, `auth::hash_password`, `auth::validate_password`, `auth::new_token` |
| `ui` | `ui::page(&ctx, title, active_nav_href, body)`, `ui::store_options`, `ui::options`, `ui::range_filter`, `ui::range_qs`, `ui::pager`, `ui::empty`, `ui::post_button`, `ui::urlenc`, `ui::csv::{row, download}`; `ui::NAV` is the sidebar |
| `db` | `db::stores`, `db::employees`, `db::suppliers`, `db::categories` (all `(id, name)`), `db::store_belongs`, `db::next_doc_no(&mut *tx, biz)`, `db::variant_picks(db, biz, stock_only)` -> `VariantPick { variant_id, item_name, .., label() }`, `db::variant_label` |
| `stock` | **The only way to change stock.** `stock::apply(&mut *tx, Move { .. })`, `stock::set_level`, `stock::level`, `stock::for_sale`, `stock::unit_cost`. Each call writes a `stock_movements` row. |
| `money` | `fmt_amount`, `fmt_money`, `parse_money`, `fmt_qty`, `parse_qty`, `fmt_pct`, `round` |
| `timeutil` | `now()`, `RangeQuery` (query params from, to, store, employee, period, search, page), `Range::from_query(&q, ctx.tz())` (`start`/`end` unix bounds, end exclusive), `fmt_duration`, `bucket_start`, `bucket_label`, `local_date`, `day_start` |
| `webhooks` | `webhooks::fire(&st, ctx.business_id, "event", json!(...))`, `webhooks::deliver`, `webhooks::EVENTS` |
| `error` | `AppResult<T>`, `AppError::{NotFound, Forbidden}`, `error::bad("message")` for validation errors. `?` works on sqlx/anyhow errors. |
| `sales` | Sale and refund engine used by the POS (owned by the lead). |

## Module pattern
Each section is one file in `src/routes/` exposing `pub fn router() -> Router<AppState>` with **absolute**
paths (it's merged, not nested). Paths use axum 0.8 syntax: `/inventory/suppliers/{id}`.

```rust
use axum::{extract::{Path, Query, State}, response::{Html, IntoResponse, Redirect, Response}, routing::{get, post}, Router};
use axum_extra::extract::Form;          // supports repeated keys -> Vec<String>
use maud::html;

async fn list(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let rows = sqlx::query_as::<_, Row>("SELECT ... WHERE business_id = ?").bind(ctx.business_id).fetch_all(&st.db).await?;
    Ok(ui::page(&ctx, "Suppliers", "/inventory/suppliers", html! { ... }))
}
```

Rules:
- First line of every handler: the permission check (`ctx.require(..)?`).
- **Always scope by `business_id`**, and check that every id coming from a path or form belongs to the
  business before using it (return `AppError::NotFound` otherwise).
- Writes that touch more than one row run in a transaction: `let mut tx = st.db.begin().await?; ... tx.commit().await?;`
  and pass `&mut *tx` to helpers taking `&mut SqliteConnection`.
- After a successful POST, `Redirect::to(..)` (303). Validation failures: `return Err(bad("..."))`.
- Money in the DB is integer minor units. Show with `ctx.money(x)`; prefill inputs with `ctx.amount(x)`;
  parse with `ctx.parse_money(&s)`. Quantities are `f64`: `money::parse_qty`, `money::fmt_qty`.
- Checkboxes arrive as `Option<String>` (present = checked).
- `bool` columns decode straight from SQLite INTEGER; nullable columns are `Option<T>`.
- `active_nav_href` must equal an href in `ui::NAV` so the sidebar highlights it (detail and edit pages
  use their list's href).

## Look and feel
Use the classes in `static/app.css`, no new CSS files:
- List page: `div.toolbar` (search form, `span.spacer`, `a.btn.primary` "+ Add ..."), then
  `div.table-wrap > table.data` (`td.num` for numbers), or `ui::empty(..)` when there are no rows, then `ui::pager`.
- Forms: `form.stack`, `label.field > span + input`, `.grid2` / `.grid3` rows, `div.form-actions` with
  `button.btn.primary` and an `a.btn` Cancel link. Delete with `ui::post_button(url, "Delete", "danger", Some("Delete this ...?"))`.
- Detail pages: `div.card` blocks; `div.kpis > div.kpi > div.label + div.value` for headline numbers.
- Status labels: `span.badge` (+ `.ok`, `.warn`, `.danger`, `.accent`).
- Line editors (documents with item lines): wrap in `div data-line-editor`, a `table.data data-lines` whose
  rows repeat the same field names (e.g. `variant_id`, `qty`, `cost`), a `template data-line-template`
  holding one empty `<tr>`, a `button.btn type="button" data-add-line` and per-row
  `button.btn.small.danger type="button" data-remove-line`. On submit, parse the repeated fields as
  `Vec<String>` in order and skip rows with no variant selected.

## Working alongside others
Other people edit other files in this crate at the same time.
- Edit only the files you own. Don't touch `Cargo.toml`, `main.rs`, `routes/mod.rs`, shared modules,
  `static/`, `migrations/` or other sections' files. Need a helper? Write a private one in your file.
  Think a shared change is needed? Say so in your final report instead of making it.
- `cargo check` may show errors in files you don't own while someone else is mid-edit: ignore those, fix
  only yours. If the build is blocked by someone else's file, wait a minute and retry.
- For a running smoke test use your own port and database file so you don't collide with others.

## Schema additions (migration 0004)
- `businesses.feat_open_tickets`, `businesses.language` (`en` | `ms`).
- `payment_types.rounding` (cash rounding step in minor units: 0, 5, 10, 50, 100), `tips_enabled`, `tips_presets` ("10,15,20").
- `receipts.tip` and `receipts.rounding` (signed). **Money collected = total + tip + rounding**, and a receipt's
  `receipt_payments` add up to exactly that. Net sales, gross profit and taxes exclude tips and rounding.
  Refunds always have tip = 0 and rounding = 0.
- `tax_dining_exempt (tax_id, dining_option_id)`: the tax isn't charged on tickets with that dining option.
- `predefined_tickets` (names offered when saving an open ticket, per store) and `open_tickets` (parked POS tickets).
- `items.shape` (square | circle | hexagon | octagon), `items.use_image`, `item_images (item_id, content_type, data, updated_at)`.
- `report_columns (employee_id, report, hidden)`: per-user hidden report columns.
- `receipt_line_taxes` (migration 0002): per-line tax breakdown; `receipt_taxes` stays the per-receipt total.

## Brand
Main colour `#ff7518` (CSS `--brand`, with dark text `--brand-ink` on it), accent `#0b5cad` (`--accent`) for links,
active states and charts. Logo files are in `static/brand/`.
