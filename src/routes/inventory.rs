//! Inventory: suppliers, purchase orders, transfer orders, stock adjustments, inventory counts,
//! productions, inventory history and inventory valuation. Purchase and transfer orders have printable
//! A4 pages (the browser's "Save as PDF" makes the PDF) and CSV line import; purchase orders can be
//! emailed to the supplier.
//!
//! Every stock change goes through `crate::stock` inside a transaction and fires `inventory.updated`.
//!
//! Emailing purchase orders uses SMTP, configured by environment variables (read when an email is sent):
//!
//! | Variable        | Meaning |
//! |-----------------|---------|
//! | `SMTP_HOST`     | SMTP server, e.g. `smtp.example.com`. Email sending is off while unset. |
//! | `SMTP_PORT`     | Port, default `587` (STARTTLS). |
//! | `SMTP_TLS`      | Optional: `starttls` (default, encryption required), `tls` (implicit TLS, usually port 465) or `none` (no encryption: only for a relay on the same machine or a trusted network). |
//! | `SMTP_USERNAME` | Login name (optional: no login when unset). |
//! | `SMTP_PASSWORD` | Login password. |
//! | `SMTP_FROM`     | Sender, e.g. `orders@example.com` or `Kedai Ali <orders@example.com>`. Required. A bare address is shown with the business name. |
//!
//! Replies go to the signed-in user's email. Without SMTP, or when the supplier has no email address, the
//! screen offers a `mailto:` link with the order summary instead.

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use axum::{
    extract::{Multipart, Path, Query, State},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use axum_extra::extract::Form;
use maud::{html, Markup, PreEscaped, DOCTYPE};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{SqliteConnection, SqlitePool};

use crate::{
    auth::Ctx,
    db::{self, VariantPick},
    error::{bad, AppError, AppResult},
    money::{self, fmt_pct, fmt_qty, parse_qty},
    state::AppState,
    stock::{self, Move},
    timeutil::{self, Range, RangeQuery},
    ui::{self, csv},
    webhooks,
};

const PAGE: i64 = 50;
const EPS: f64 = 1e-9;
const MAX_QTY: f64 = 1e9;

pub fn router() -> Router<AppState> {
    Router::new()
        // suppliers
        .route("/inventory/suppliers", get(suppliers_list).post(supplier_create))
        .route("/inventory/suppliers/new", get(supplier_new))
        .route("/inventory/suppliers/{id}", get(supplier_edit).post(supplier_update))
        .route("/inventory/suppliers/{id}/delete", post(supplier_delete))
        // purchase orders
        .route("/inventory/purchase-orders", get(po_list).post(po_create))
        .route("/inventory/purchase-orders/new", get(po_new))
        .route("/inventory/purchase-orders/{id}", get(po_detail))
        .route("/inventory/purchase-orders/{id}/edit", get(po_edit).post(po_update))
        .route("/inventory/purchase-orders/{id}/approve", post(po_approve))
        .route("/inventory/purchase-orders/{id}/receive", get(po_receive_page).post(po_receive))
        .route("/inventory/purchase-orders/{id}/cancel", post(po_cancel))
        .route("/inventory/purchase-orders/{id}/delete", post(po_delete))
        .route("/inventory/purchase-orders/{id}/csv", get(po_csv))
        .route("/inventory/purchase-orders/{id}/print", get(po_print))
        .route("/inventory/purchase-orders/{id}/email", post(po_email))
        .route("/inventory/purchase-orders/{id}/import", get(po_import_page).post(po_import_submit))
        // transfer orders
        .route("/inventory/transfers", get(to_list).post(to_create))
        .route("/inventory/transfers/new", get(to_new))
        .route("/inventory/transfers/{id}", get(to_detail))
        .route("/inventory/transfers/{id}/edit", get(to_edit).post(to_update))
        .route("/inventory/transfers/{id}/send", post(to_send))
        .route("/inventory/transfers/{id}/receive", post(to_receive))
        .route("/inventory/transfers/{id}/delete", post(to_delete))
        .route("/inventory/transfers/{id}/print", get(to_print))
        .route("/inventory/transfers/{id}/import", get(to_import_page).post(to_import_submit))
        // stock adjustments
        .route("/inventory/adjustments", get(adj_list).post(adj_create))
        .route("/inventory/adjustments/new", get(adj_new))
        .route("/inventory/adjustments/{id}", get(adj_detail))
        // inventory counts
        .route("/inventory/counts", get(cnt_list).post(cnt_create))
        .route("/inventory/counts/new", get(cnt_new))
        .route("/inventory/counts/{id}", get(cnt_detail).post(cnt_save))
        .route("/inventory/counts/{id}/delete", post(cnt_delete))
        .route("/inventory/counts/{id}/lines", post(cnt_add_line))
        .route("/inventory/counts/{id}/lines/{line_id}/delete", post(cnt_remove_line))
        .route("/inventory/counts/{id}/remove-uncounted", post(cnt_remove_uncounted))
        // productions
        .route("/inventory/productions", get(prod_list).post(prod_create))
        .route("/inventory/productions/new", get(prod_new))
        .route("/inventory/productions/{id}", get(prod_detail))
        // history and valuation
        .route("/inventory/history", get(history))
        .route("/inventory/history.csv", get(history_csv))
        .route("/inventory/valuation", get(valuation))
        .route("/inventory/valuation.csv", get(valuation_csv))
}

// =====================================================================================================
// Shared helpers
// =====================================================================================================

/// Query parameters used by the document lists (all optional strings so bad input never 400s).
#[derive(Debug, Default, Deserialize)]
struct ListQ {
    search: Option<String>,
    page: Option<String>,
    status: Option<String>,
    supplier: Option<String>,
    store: Option<String>,
    from: Option<String>,
    to: Option<String>,
    reason: Option<String>,
    kind: Option<String>,
    category: Option<String>,
    low: Option<String>,
}

impl ListQ {
    fn page(&self) -> i64 {
        self.page.as_deref().and_then(|p| p.trim().parse::<i64>().ok()).unwrap_or(0).clamp(0, 1_000_000)
    }
    fn search(&self) -> &str {
        self.search.as_deref().map(str::trim).unwrap_or("")
    }
}

fn opt_id(s: &Option<String>) -> Option<i64> {
    s.as_deref().and_then(|v| v.trim().parse().ok())
}

/// The value of `s` when it is one of `allowed`.
fn pick_str(s: &Option<String>, allowed: &[(&'static str, &'static str)]) -> Option<&'static str> {
    let v = s.as_deref()?.trim();
    allowed.iter().find(|(k, _)| *k == v).map(|(k, _)| *k)
}

/// English label of a stored value (CSV exports).
fn label_of(v: &str, list: &[(&'static str, &'static str)]) -> String {
    list.iter().find(|(k, _)| *k == v).map(|(_, l)| l.to_string()).unwrap_or_else(|| v.to_string())
}

/// Translated label of a stored value (screens).
fn tlabel(ctx: &Ctx, v: &str, list: &[(&'static str, &'static str)]) -> String {
    list.iter().find(|(k, _)| *k == v).map(|(_, l)| ctx.t(l).to_string()).unwrap_or_else(|| v.to_string())
}

/// "?a=1&b=x" from non-empty pairs ("" when none).
fn qs(pairs: &[(&str, String)]) -> String {
    let parts: Vec<String> =
        pairs.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{k}={}", ui::urlenc(v))).collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!("?{}", parts.join("&"))
    }
}

fn opt_s(v: Option<i64>) -> String {
    v.map(|v| v.to_string()).unwrap_or_default()
}

/// "1001" from "PO1001", "po1001" or "1001".
fn doc_number(search: &str) -> Option<i64> {
    search.trim().trim_start_matches(|c: char| c.is_ascii_alphabetic()).trim().parse().ok()
}

fn signed(q: f64) -> String {
    if q > EPS {
        format!("+{}", fmt_qty(q))
    } else {
        fmt_qty(q)
    }
}

fn badge(label: &str, class: &str) -> Markup {
    html! { span class=(format!("badge {class}")) { (label) } }
}

/// Variant columns shared by every line query: `i.name AS item_name, v.opt1, v.opt2, v.opt3, v.sku`.
#[derive(Debug, Clone, sqlx::FromRow)]
struct VInfo {
    item_name: String,
    opt1: String,
    opt2: String,
    opt3: String,
    sku: String,
}

impl VInfo {
    fn variant_name(&self) -> String {
        db::variant_label(&self.opt1, &self.opt2, &self.opt3)
    }
    fn label(&self) -> String {
        let v = self.variant_name();
        let mut s = self.item_name.clone();
        if !v.is_empty() {
            s.push_str(&format!(" ({v})"));
        }
        if !self.sku.is_empty() {
            s.push_str(&format!(" · {}", self.sku));
        }
        s
    }
    fn name_only(&self) -> String {
        let v = self.variant_name();
        if v.is_empty() {
            self.item_name.clone()
        } else {
            format!("{} ({v})", self.item_name)
        }
    }
}

/// Small key/value block for document headers. Keys are already translated.
fn facts(items: &[(&str, Markup)]) -> Markup {
    html! {
        div.grid3 {
            @for (k, v) in items {
                div { div.muted { (k) } div { (v) } }
            }
        }
    }
}

/// Fills the unit cost from the chosen item and shows the stock of the store picked in
/// `select[data-stock-store]` for each line.
const LINE_SCRIPT: &str = r#"(function () {
  function fill(tr) {
    if (!tr) return;
    var sel = tr.querySelector('select[name=variant_id]');
    if (!sel) return;
    var o = sel.options[sel.selectedIndex];
    var c = tr.querySelector('input[name=cost]');
    if (c && (!c.value || c.getAttribute('data-auto')) && o && o.getAttribute('data-cost')) {
      c.value = o.getAttribute('data-cost');
      c.setAttribute('data-auto', '1');
    }
    var s = tr.querySelector('[data-src-stock]');
    if (s) {
      var st = document.querySelector('select[data-stock-store]');
      var sid = st ? st.value : '';
      var txt = '';
      if (o && o.value) {
        txt = '0';
        (o.getAttribute('data-stock') || '').split(',').forEach(function (p) {
          var kv = p.split(':');
          if (kv.length === 2 && kv[0] === sid) txt = kv[1];
        });
      }
      s.textContent = txt;
    }
  }
  document.addEventListener('change', function (e) {
    var t = e.target;
    if (!t.matches) return;
    if (t.matches('select[name=variant_id]')) fill(t.closest('tr'));
    if (t.matches('select[data-stock-store]')) document.querySelectorAll('table[data-lines] tbody tr').forEach(fill);
  });
  document.addEventListener('input', function (e) {
    if (e.target.matches && e.target.matches('input[name=cost]')) e.target.removeAttribute('data-auto');
  });
})();"#;

fn line_script() -> Markup {
    html! { script { (PreEscaped(LINE_SCRIPT)) } }
}

/// `variant_id -> "storeId:qty,storeId:qty"` for the line editors' stock column.
async fn stock_attr_map(db: &SqlitePool, biz: i64) -> anyhow::Result<HashMap<i64, String>> {
    let rows: Vec<(i64, i64, f64)> = sqlx::query_as(
        "SELECT vs.variant_id, vs.store_id, vs.in_stock FROM variant_stores vs JOIN stores s ON s.id = vs.store_id \
         WHERE s.business_id = ?",
    )
    .bind(biz)
    .fetch_all(db)
    .await?;
    let mut m: HashMap<i64, String> = HashMap::new();
    for (v, s, q) in rows {
        let e = m.entry(v).or_default();
        if !e.is_empty() {
            e.push(',');
        }
        e.push_str(&format!("{s}:{}", fmt_qty(q)));
    }
    Ok(m)
}

/// Stock of one variant in one store from the attribute map.
fn stock_in(map: &HashMap<i64, String>, variant_id: i64, store_id: Option<i64>) -> String {
    let Some(sid) = store_id else { return String::new() };
    let prefix = format!("{sid}:");
    map.get(&variant_id)
        .and_then(|s| s.split(',').find_map(|p| p.strip_prefix(prefix.as_str()).map(str::to_string)))
        .unwrap_or_else(|| "0".into())
}

fn variant_select(ctx: &Ctx, picks: &[VariantPick], selected: Option<i64>, stock: Option<&HashMap<i64, String>>) -> Markup {
    html! {
        select name="variant_id" {
            option value="" { (ctx.t("Choose an item…")) }
            @for p in picks {
                option value=(p.variant_id) selected[selected == Some(p.variant_id)]
                    data-cost=(ctx.amount(p.cost))
                    data-stock=[stock.map(|m| m.get(&p.variant_id).cloned().unwrap_or_default())] { (p.label()) }
            }
        }
    }
}

/// Line editor markup (see CONVENTIONS.md): rows, an empty template row and the add button.
/// `headers` are already translated.
fn line_editor(ctx: &Ctx, headers: &[&str], rows: Vec<Markup>, template: Markup) -> Markup {
    html! {
        div data-line-editor {
            div.table-wrap {
                table.data data-lines {
                    thead { tr { @for h in headers { th { (h) } } th {} } }
                    tbody { @for r in rows { (r) } }
                }
            }
            template data-line-template { (template) }
            p { button.btn type="button" data-add-line { (ctx.t("+ Add line")) } }
        }
    }
}

fn no_items_notice(ctx: &Ctx, picks: &[VariantPick], composite: bool) -> Markup {
    html! {
        @if picks.is_empty() {
            p.notice {
                @if composite {
                    (ctx.t("There are no composite items that track stock yet."))
                } @else {
                    (ctx.t("There are no items that track stock yet."))
                }
                " " a href="/items" { (ctx.t("Create them in Items first.")) }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum QtyRule {
    Positive,
    NonNegative,
    /// The line has no quantity field (partial counts).
    None,
}

struct LineIn {
    variant_id: i64,
    qty: f64,
    cost: Option<i64>,
}

/// Parses the repeated `variant_id` / `qty` / `cost` fields of a line editor. Rows with no item are skipped;
/// item ids must be in `allowed` (else 404). Callers decide whether no lines at all is allowed.
fn parse_lines(
    ctx: &Ctx,
    vids: &[String],
    qtys: &[String],
    costs: &[String],
    allowed: &HashMap<i64, VariantPick>,
    rule: QtyRule,
) -> AppResult<Vec<LineIn>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (i, raw) in vids.iter().enumerate() {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let vid: i64 = raw.parse().map_err(|_| AppError::NotFound)?;
        if !allowed.contains_key(&vid) {
            return Err(AppError::NotFound);
        }
        if !seen.insert(vid) {
            return Err(bad(ctx.t("Each item can appear only once in a document. Combine the duplicate lines.")));
        }
        let qty = if rule == QtyRule::None {
            0.0
        } else {
            let q = qtys.get(i).map(String::as_str).unwrap_or("");
            let q = parse_qty(q).ok_or_else(|| bad(ctx.t("Enter a valid quantity on every line.")))?;
            if rule == QtyRule::Positive && q <= 0.0 {
                return Err(bad(ctx.t("Quantities must be greater than zero.")));
            }
            if q < 0.0 {
                return Err(bad(ctx.t("Quantities can't be negative.")));
            }
            if q > MAX_QTY {
                return Err(bad(ctx.t("That quantity is too large.")));
            }
            q
        };
        let cost = match costs.get(i).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            None => None,
            Some(s) => {
                let c = ctx.parse_money(s).ok_or_else(|| bad(ctx.t("Enter costs as amounts, like 12.50.")))?;
                if c < 0 {
                    return Err(bad(ctx.t("Costs can't be negative.")));
                }
                Some(c)
            }
        };
        out.push(LineIn { variant_id: vid, qty, cost });
    }
    Ok(out)
}

fn need_lines<T>(ctx: &Ctx, lines: &[T]) -> AppResult<()> {
    if lines.is_empty() {
        Err(bad(ctx.t("Add at least one item.")))
    } else {
        Ok(())
    }
}

async fn picks_map(db: &SqlitePool, biz: i64) -> anyhow::Result<(Vec<VariantPick>, HashMap<i64, VariantPick>)> {
    let picks = db::variant_picks(db, biz, true).await?;
    let map = picks.iter().map(|p| (p.variant_id, p.clone())).collect();
    Ok((picks, map))
}

/// Composite items that track stock and have components (for productions).
async fn composite_picks(db: &SqlitePool, biz: i64) -> anyhow::Result<Vec<VariantPick>> {
    Ok(sqlx::query_as::<_, VariantPick>(
        "SELECT v.id AS variant_id, i.id AS item_id, i.name AS item_name, v.opt1, v.opt2, v.opt3, v.sku, v.cost, i.track_stock \
         FROM variants v JOIN items i ON i.id = v.item_id \
         WHERE i.business_id = ? AND i.deleted = 0 AND i.track_stock = 1 AND i.is_composite = 1 \
           AND EXISTS (SELECT 1 FROM composite_components c WHERE c.variant_id = v.id) \
         ORDER BY i.name, v.sort, v.id",
    )
    .bind(biz)
    .fetch_all(db)
    .await?)
}

/// A store id from a form field. `missing` is the (translated) message when nothing was chosen.
async fn require_store(db: &SqlitePool, biz: i64, raw: &str, missing: &str) -> AppResult<i64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(bad(missing));
    }
    let id: i64 = raw.parse().map_err(|_| AppError::NotFound)?;
    if !db::store_belongs(db, biz, id).await? {
        return Err(AppError::NotFound);
    }
    Ok(id)
}

/// Updates the variant's cost to the weighted average of the stock on hand (all stores) and the units being
/// received. Call before applying the stock change. Uses the received cost when stock on hand is ≤ 0.
async fn average_in(conn: &mut SqliteConnection, biz: i64, variant_id: i64, qty: f64, unit_cost: i64) -> anyhow::Result<()> {
    let (cur_cost, on_hand): (i64, f64) = sqlx::query_as(
        "SELECT v.cost, (SELECT TOTAL(vs.in_stock) FROM variant_stores vs JOIN stores s ON s.id = vs.store_id \
                          WHERE vs.variant_id = v.id AND s.business_id = ?2) \
         FROM variants v WHERE v.id = ?1 AND v.business_id = ?2",
    )
    .bind(variant_id)
    .bind(biz)
    .fetch_one(&mut *conn)
    .await?;
    let new_cost = if on_hand <= 0.0 || on_hand + qty <= 0.0 {
        unit_cost
    } else {
        money::round((on_hand * cur_cost as f64 + qty * unit_cost as f64) / (on_hand + qty))
    };
    if new_cost != cur_cost {
        sqlx::query("UPDATE variants SET cost = ? WHERE id = ? AND business_id = ?")
            .bind(new_cost)
            .bind(variant_id)
            .bind(biz)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

async fn variant_cost(conn: &mut SqliteConnection, variant_id: i64) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar("SELECT cost FROM variants WHERE id = ?").bind(variant_id).fetch_one(&mut *conn).await?)
}

fn change_json(store_id: i64, variant_id: i64, qty: f64, after: f64) -> Value {
    json!({ "store_id": store_id, "variant_id": variant_id, "quantity_change": qty, "stock_after": after })
}

fn fire_inventory(st: &AppState, ctx: &Ctx, document: &str, id: i64, number: String, action: &str, changes: Vec<Value>) {
    webhooks::fire(
        st,
        ctx.business_id,
        "inventory.updated",
        json!({ "document": document, "id": id, "number": number, "action": action, "employee_id": ctx.employee_id, "changes": changes }),
    );
}

/// A store's name and address (print pages).
#[derive(sqlx::FromRow)]
struct StoreInfo {
    name: String,
    address: String,
    city: String,
    region: String,
    postcode: String,
    phone: String,
}

impl StoreInfo {
    /// Address lines without empty parts: street, "postcode city", region.
    fn address_lines(&self) -> Vec<String> {
        let mut out: Vec<String> = self.address.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
        let pc = [self.postcode.trim(), self.city.trim()].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" ");
        if !pc.is_empty() {
            out.push(pc);
        }
        if !self.region.trim().is_empty() {
            out.push(self.region.trim().to_string());
        }
        out
    }
}

async fn load_store_info(db: &SqlitePool, biz: i64, id: i64) -> AppResult<StoreInfo> {
    sqlx::query_as::<_, StoreInfo>(
        "SELECT name, address, city, region, postcode, phone FROM stores WHERE id = ? AND business_id = ?",
    )
    .bind(id)
    .bind(biz)
    .fetch_optional(db)
    .await?
    .ok_or(AppError::NotFound)
}

// =====================================================================================================
// Suppliers
// =====================================================================================================

#[derive(sqlx::FromRow)]
struct Supplier {
    id: i64,
    name: String,
    contact: String,
    email: String,
    phone: String,
    website: String,
    address: String,
    note: String,
}

#[derive(sqlx::FromRow)]
struct SupplierRow {
    id: i64,
    name: String,
    contact: String,
    email: String,
    phone: String,
    po_count: i64,
}

async fn load_supplier(db: &SqlitePool, biz: i64, id: i64) -> AppResult<Supplier> {
    sqlx::query_as::<_, Supplier>(
        "SELECT id, name, contact, email, phone, website, address, note FROM suppliers WHERE id = ? AND business_id = ?",
    )
    .bind(id)
    .bind(biz)
    .fetch_optional(db)
    .await?
    .ok_or(AppError::NotFound)
}

async fn suppliers_list(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ListQ>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let search = q.search().to_string();
    let page = q.page();
    let like = format!("%{search}%");
    let mut rows: Vec<SupplierRow> = sqlx::query_as(
        "SELECT s.id, s.name, s.contact, s.email, s.phone, \
                (SELECT COUNT(*) FROM purchase_orders p WHERE p.supplier_id = s.id) AS po_count \
         FROM suppliers s WHERE s.business_id = ?1 \
           AND (?2 = '' OR s.name LIKE ?3 OR s.contact LIKE ?3 OR s.email LIKE ?3 OR s.phone LIKE ?3) \
         ORDER BY s.name COLLATE NOCASE, s.id LIMIT ?4 OFFSET ?5",
    )
    .bind(ctx.business_id)
    .bind(&search)
    .bind(&like)
    .bind(PAGE + 1)
    .bind(page * PAGE)
    .fetch_all(&st.db)
    .await?;
    let has_more = rows.len() as i64 > PAGE;
    rows.truncate(PAGE as usize);
    let base = format!("/inventory/suppliers{}", qs(&[("search", search.clone())]));
    let body = html! {
        div.toolbar {
            form.inline method="get" action="/inventory/suppliers" {
                input type="search" name="search" value=(search) placeholder=(ctx.t("Search suppliers"));
                " "
                button.btn type="submit" { (ctx.t("Search")) }
            }
            span.spacer {}
            a.btn.primary href="/inventory/suppliers/new" { (ctx.t("+ Add supplier")) }
        }
        @if rows.is_empty() {
            @if search.is_empty() {
                (ui::empty(ctx.t("No suppliers yet. Add the companies you buy stock from."), Some((ctx.t("+ Add supplier"), "/inventory/suppliers/new"))))
            } @else {
                (ui::empty(ctx.t("No suppliers match your search."), None))
            }
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Name")) } th { (ctx.t("Contact person")) } th { (ctx.t("Phone")) } th { (ctx.t("Email")) }
                        th.num { (ctx.t("Purchase orders")) }
                    } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { a href=(format!("/inventory/suppliers/{}", r.id)) { (r.name) } }
                                td { (r.contact) }
                                td { (r.phone) }
                                td { (r.email) }
                                td.num { (r.po_count) }
                            }
                        }
                    }
                }
            }
        }
        (ui::pager(&base, page, has_more))
    };
    Ok(ui::page(&ctx, ctx.t("Suppliers"), "/inventory/suppliers", body))
}

fn supplier_form(ctx: &Ctx, s: Option<&Supplier>) -> Markup {
    let v = |f: fn(&Supplier) -> &str| s.map(f).unwrap_or("").to_string();
    let action = s.map(|s| format!("/inventory/suppliers/{}", s.id)).unwrap_or_else(|| "/inventory/suppliers".into());
    html! {
        div.card {
            form.stack method="post" action=(action) {
                label.field { span { (ctx.t("Name")) } input name="name" value=(v(|s| &s.name)) required maxlength="200" autofocus; }
                div.grid2 {
                    label.field { span { (ctx.t("Contact person")) } input name="contact" value=(v(|s| &s.contact)) maxlength="200"; }
                    label.field { span { (ctx.t("Email")) } input type="email" name="email" value=(v(|s| &s.email)) maxlength="200"; }
                }
                div.grid2 {
                    label.field { span { (ctx.t("Phone")) } input name="phone" value=(v(|s| &s.phone)) maxlength="100"; }
                    label.field { span { (ctx.t("Website")) } input name="website" value=(v(|s| &s.website)) maxlength="300"; }
                }
                label.field { span { (ctx.t("Address")) } textarea name="address" rows="2" maxlength="1000" { (v(|s| &s.address)) } }
                label.field { span { (ctx.t("Note")) } textarea name="note" rows="3" maxlength="2000" { (v(|s| &s.note)) } }
                div.form-actions {
                    button.btn.primary type="submit" { (ctx.t("Save")) }
                    a.btn href="/inventory/suppliers" { (ctx.t("Cancel")) }
                }
            }
        }
        @if let Some(s) = s {
            div.card {
                h2 { (ctx.t("Delete supplier")) }
                p.muted { (ctx.t("Suppliers used by purchase orders can't be deleted.")) }
                (ui::post_button(&format!("/inventory/suppliers/{}/delete", s.id), ctx.t("Delete supplier"), "danger", Some(ctx.t("Delete this supplier?"))))
            }
        }
    }
}

async fn supplier_new(ctx: Ctx) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    Ok(ui::page(&ctx, ctx.t("New supplier"), "/inventory/suppliers", supplier_form(&ctx, None)))
}

async fn supplier_edit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let s = load_supplier(&st.db, ctx.business_id, id).await?;
    Ok(ui::page(&ctx, &ctx.tf("Edit supplier: {}", &[&s.name]), "/inventory/suppliers", supplier_form(&ctx, Some(&s))))
}

#[derive(Deserialize)]
struct SupplierForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    contact: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    phone: String,
    #[serde(default)]
    website: String,
    #[serde(default)]
    address: String,
    #[serde(default)]
    note: String,
}

impl SupplierForm {
    fn validate(&self, ctx: &Ctx) -> AppResult<()> {
        if self.name.trim().is_empty() {
            return Err(bad(ctx.t("Enter the supplier's name.")));
        }
        let email = self.email.trim();
        if !email.is_empty() && !email.contains('@') {
            return Err(bad(ctx.t("Enter a valid email address or leave it empty.")));
        }
        let long = [&self.name, &self.contact, &self.email, &self.phone, &self.website].iter().any(|s| s.len() > 300)
            || self.address.len() > 1000
            || self.note.len() > 2000;
        if long {
            return Err(bad(ctx.t("One of the fields is too long.")));
        }
        Ok(())
    }
}

async fn supplier_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<SupplierForm>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    f.validate(&ctx)?;
    sqlx::query(
        "INSERT INTO suppliers (business_id, name, contact, email, phone, website, address, note, created_at) \
         VALUES (?,?,?,?,?,?,?,?,?)",
    )
    .bind(ctx.business_id)
    .bind(f.name.trim())
    .bind(f.contact.trim())
    .bind(f.email.trim())
    .bind(f.phone.trim())
    .bind(f.website.trim())
    .bind(f.address.trim())
    .bind(f.note.trim())
    .bind(timeutil::now())
    .execute(&st.db)
    .await?;
    Ok(Redirect::to("/inventory/suppliers"))
}

async fn supplier_update(
    ctx: Ctx,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<SupplierForm>,
) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    load_supplier(&st.db, ctx.business_id, id).await?;
    f.validate(&ctx)?;
    sqlx::query(
        "UPDATE suppliers SET name = ?, contact = ?, email = ?, phone = ?, website = ?, address = ?, note = ? \
         WHERE id = ? AND business_id = ?",
    )
    .bind(f.name.trim())
    .bind(f.contact.trim())
    .bind(f.email.trim())
    .bind(f.phone.trim())
    .bind(f.website.trim())
    .bind(f.address.trim())
    .bind(f.note.trim())
    .bind(id)
    .bind(ctx.business_id)
    .execute(&st.db)
    .await?;
    Ok(Redirect::to("/inventory/suppliers"))
}

async fn supplier_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let s = load_supplier(&st.db, ctx.business_id, id).await?;
    let used: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM purchase_orders WHERE supplier_id = ? AND business_id = ?")
        .bind(id)
        .bind(ctx.business_id)
        .fetch_one(&st.db)
        .await?;
    if used == 1 {
        return Err(bad(ctx.tf("{} is used by 1 purchase order and can't be deleted.", &[&s.name])));
    }
    if used > 1 {
        return Err(bad(ctx.tf("{} is used by {} purchase orders and can't be deleted.", &[&s.name, &used])));
    }
    sqlx::query("DELETE FROM suppliers WHERE id = ? AND business_id = ?").bind(id).bind(ctx.business_id).execute(&st.db).await?;
    Ok(Redirect::to("/inventory/suppliers"))
}

// =====================================================================================================
// Purchase orders
// =====================================================================================================

const PO_STATUSES: &[(&str, &str)] =
    &[("draft", "Draft"), ("pending", "Pending"), ("partial", "Partially received"), ("closed", "Closed")];

fn po_badge(ctx: &Ctx, s: &str) -> Markup {
    let class = match s {
        "pending" => "accent",
        "partial" => "warn",
        "closed" => "ok",
        _ => "",
    };
    badge(&tlabel(ctx, s, PO_STATUSES), class)
}

#[derive(sqlx::FromRow)]
struct Po {
    id: i64,
    number: i64,
    supplier_id: i64,
    store_id: i64,
    status: String,
    expected_on: String,
    notes: String,
    created_at: i64,
    closed_at: Option<i64>,
    supplier: String,
    supplier_email: String,
    store: String,
    creator: Option<String>,
}

#[derive(sqlx::FromRow)]
struct PoLine {
    id: i64,
    variant_id: i64,
    quantity: f64,
    received: f64,
    cost: i64,
    #[sqlx(flatten)]
    v: VInfo,
}

impl PoLine {
    fn remaining(&self) -> f64 {
        (self.quantity - self.received).max(0.0)
    }
    fn amount(&self) -> i64 {
        money::round(self.quantity * self.cost as f64)
    }
}

async fn load_po(db: &SqlitePool, biz: i64, id: i64) -> AppResult<Po> {
    sqlx::query_as::<_, Po>(
        "SELECT p.id, p.number, p.supplier_id, p.store_id, p.status, p.expected_on, p.notes, p.created_at, p.closed_at, \
                s.name AS supplier, s.email AS supplier_email, st.name AS store, e.name AS creator \
         FROM purchase_orders p JOIN suppliers s ON s.id = p.supplier_id JOIN stores st ON st.id = p.store_id \
         LEFT JOIN employees e ON e.id = p.created_by \
         WHERE p.id = ? AND p.business_id = ?",
    )
    .bind(id)
    .bind(biz)
    .fetch_optional(db)
    .await?
    .ok_or(AppError::NotFound)
}

async fn po_lines(conn: &mut SqliteConnection, po_id: i64) -> anyhow::Result<Vec<PoLine>> {
    Ok(sqlx::query_as::<_, PoLine>(
        "SELECT l.id, l.variant_id, l.quantity, l.received, l.cost, i.name AS item_name, v.opt1, v.opt2, v.opt3, v.sku \
         FROM purchase_order_lines l JOIN variants v ON v.id = l.variant_id JOIN items i ON i.id = v.item_id \
         WHERE l.po_id = ? ORDER BY l.id",
    )
    .bind(po_id)
    .fetch_all(&mut *conn)
    .await?)
}

#[derive(sqlx::FromRow)]
struct PoListRow {
    id: i64,
    number: i64,
    status: String,
    expected_on: String,
    created_at: i64,
    supplier: String,
    store: String,
    ordered: f64,
    received: f64,
    total: f64,
}

async fn po_list(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ListQ>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let status = pick_str(&q.status, PO_STATUSES);
    let supplier = opt_id(&q.supplier);
    let store = opt_id(&q.store);
    let search = q.search().to_string();
    let page = q.page();
    let mut rows: Vec<PoListRow> = sqlx::query_as(
        "SELECT p.id, p.number, p.status, p.expected_on, p.created_at, s.name AS supplier, st.name AS store, \
                (SELECT TOTAL(quantity) FROM purchase_order_lines WHERE po_id = p.id) AS ordered, \
                (SELECT TOTAL(received) FROM purchase_order_lines WHERE po_id = p.id) AS received, \
                (SELECT TOTAL(quantity * cost) FROM purchase_order_lines WHERE po_id = p.id) AS total \
         FROM purchase_orders p JOIN suppliers s ON s.id = p.supplier_id JOIN stores st ON st.id = p.store_id \
         WHERE p.business_id = ?1 AND (?2 IS NULL OR p.status = ?2) AND (?3 IS NULL OR p.supplier_id = ?3) \
           AND (?4 IS NULL OR p.store_id = ?4) AND (?5 = '' OR p.number = ?6 OR s.name LIKE ?7 OR p.notes LIKE ?7) \
         ORDER BY p.id DESC LIMIT ?8 OFFSET ?9",
    )
    .bind(biz)
    .bind(status)
    .bind(supplier)
    .bind(store)
    .bind(&search)
    .bind(doc_number(&search))
    .bind(format!("%{search}%"))
    .bind(PAGE + 1)
    .bind(page * PAGE)
    .fetch_all(&st.db)
    .await?;
    let has_more = rows.len() as i64 > PAGE;
    rows.truncate(PAGE as usize);
    let suppliers = db::suppliers(&st.db, biz).await?;
    let stores = db::stores(&st.db, biz).await?;
    let filtered = status.is_some() || supplier.is_some() || store.is_some() || !search.is_empty();
    let base = format!(
        "/inventory/purchase-orders{}",
        qs(&[
            ("status", status.unwrap_or("").to_string()),
            ("supplier", opt_s(supplier)),
            ("store", opt_s(store)),
            ("search", search.clone())
        ])
    );
    let body = html! {
        div.toolbar {
            form.filters method="get" action="/inventory/purchase-orders" {
                label { span { (ctx.t("Status")) }
                    select name="status" {
                        option value="" { (ctx.t("All statuses")) }
                        @for (k, l) in PO_STATUSES { option value=(k) selected[status == Some(*k)] { (ctx.t(l)) } }
                    }
                }
                label { span { (ctx.t("Supplier")) } select name="supplier" { (ui::options(&suppliers, supplier, Some(ctx.t("All suppliers")))) } }
                label { span { (ctx.t("Store")) } select name="store" { (ui::store_options(&stores, store, Some(ctx.t("All stores")))) } }
                label { span { (ctx.t("Search")) } input type="search" name="search" value=(search) placeholder=(ctx.t("Number, supplier, note")); }
                button.btn type="submit" { (ctx.t("Apply")) }
            }
            span.spacer {}
            a.btn.primary href="/inventory/purchase-orders/new" { (ctx.t("+ Add purchase order")) }
        }
        @if rows.is_empty() {
            @if filtered {
                (ui::empty(ctx.t("No purchase orders match these filters."), None))
            } @else {
                (ui::empty(ctx.t("No purchase orders yet. Order stock from your suppliers and receive it into a store."), Some((ctx.t("+ Add purchase order"), "/inventory/purchase-orders/new"))))
            }
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Purchase order #")) } th { (ctx.t("Date")) } th { (ctx.t("Supplier")) } th { (ctx.t("Store")) }
                        th { (ctx.t("Status")) } th.num { (ctx.t("Received")) } th { (ctx.t("Expected on")) } th.num { (ctx.t("Total")) }
                    } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { a href=(format!("/inventory/purchase-orders/{}", r.id)) { "PO" (r.number) } }
                                td { (ctx.date(r.created_at)) }
                                td { (r.supplier) }
                                td { (r.store) }
                                td { (po_badge(&ctx, &r.status)) }
                                td.num { (ctx.tf("{} of {}", &[&fmt_qty(r.received), &fmt_qty(r.ordered)])) }
                                td { (r.expected_on) }
                                td.num { (ctx.money(money::round(r.total))) }
                            }
                        }
                    }
                }
            }
        }
        (ui::pager(&base, page, has_more))
    };
    Ok(ui::page(&ctx, ctx.t("Purchase orders"), "/inventory/purchase-orders", body))
}

#[derive(Deserialize)]
struct PoForm {
    #[serde(default)]
    supplier_id: String,
    #[serde(default)]
    store_id: String,
    #[serde(default)]
    expected_on: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    variant_id: Vec<String>,
    #[serde(default)]
    qty: Vec<String>,
    #[serde(default)]
    cost: Vec<String>,
    #[serde(default)]
    action: String,
}

struct PoValid {
    supplier_id: i64,
    store_id: i64,
    expected_on: String,
    notes: String,
    /// (variant_id, quantity, unit cost)
    lines: Vec<(i64, f64, i64)>,
}

/// `allow_empty`: drafts may be saved without lines (to import them from CSV afterwards).
async fn validate_po(ctx: &Ctx, st: &AppState, f: &PoForm, allow_empty: bool) -> AppResult<PoValid> {
    let biz = ctx.business_id;
    let sup = f.supplier_id.trim();
    if sup.is_empty() {
        return Err(bad(ctx.t("Choose a supplier.")));
    }
    let supplier_id: i64 = sup.parse().map_err(|_| AppError::NotFound)?;
    let ok: Option<i64> = sqlx::query_scalar("SELECT id FROM suppliers WHERE id = ? AND business_id = ?")
        .bind(supplier_id)
        .bind(biz)
        .fetch_optional(&st.db)
        .await?;
    if ok.is_none() {
        return Err(AppError::NotFound);
    }
    let store_id = require_store(&st.db, biz, &f.store_id, ctx.t("Choose the destination store.")).await?;
    let expected_on = f.expected_on.trim().to_string();
    if !expected_on.is_empty() && chrono::NaiveDate::parse_from_str(&expected_on, "%Y-%m-%d").is_err() {
        return Err(bad(ctx.t("Enter the expected date as YYYY-MM-DD.")));
    }
    if f.notes.len() > 2000 {
        return Err(bad(ctx.t("The notes are too long.")));
    }
    let (_, map) = picks_map(&st.db, biz).await?;
    let lines: Vec<(i64, f64, i64)> = parse_lines(ctx, &f.variant_id, &f.qty, &f.cost, &map, QtyRule::Positive)?
        .into_iter()
        .map(|l| (l.variant_id, l.qty, l.cost.unwrap_or_else(|| map[&l.variant_id].cost)))
        .collect();
    if !allow_empty {
        need_lines(ctx, &lines)?;
    }
    Ok(PoValid { supplier_id, store_id, expected_on, notes: f.notes.trim().to_string(), lines })
}

async fn insert_po_lines(conn: &mut SqliteConnection, po_id: i64, lines: &[(i64, f64, i64)]) -> anyhow::Result<()> {
    for (vid, qty, cost) in lines {
        sqlx::query("INSERT INTO purchase_order_lines (po_id, variant_id, quantity, cost) VALUES (?,?,?,?)")
            .bind(po_id)
            .bind(vid)
            .bind(qty)
            .bind(cost)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// One line of the purchase order form, as shown in its inputs.
struct FormLine {
    variant_id: i64,
    qty: String,
    cost: String,
}

/// What the purchase order form shows: a saved order, or what was just submitted (autofill re-renders it).
struct PoFormState {
    supplier_id: Option<i64>,
    store_id: Option<i64>,
    expected_on: String,
    notes: String,
    lines: Vec<FormLine>,
}

impl PoFormState {
    fn from_po(ctx: &Ctx, po: Option<&Po>, lines: &[PoLine]) -> Self {
        PoFormState {
            supplier_id: po.map(|p| p.supplier_id),
            store_id: po.map(|p| p.store_id),
            expected_on: po.map(|p| p.expected_on.clone()).unwrap_or_default(),
            notes: po.map(|p| p.notes.clone()).unwrap_or_default(),
            lines: lines
                .iter()
                .map(|l| FormLine { variant_id: l.variant_id, qty: fmt_qty(l.quantity), cost: ctx.amount(l.cost) })
                .collect(),
        }
    }

    /// Keeps the submitted values as typed; rows without a known item are dropped.
    fn from_form(f: &PoForm, allowed: &HashMap<i64, VariantPick>) -> Self {
        let lines = f
            .variant_id
            .iter()
            .enumerate()
            .filter_map(|(i, raw)| {
                let vid: i64 = raw.trim().parse().ok()?;
                allowed.contains_key(&vid).then(|| FormLine {
                    variant_id: vid,
                    qty: f.qty.get(i).map(|s| s.trim().to_string()).unwrap_or_default(),
                    cost: f.cost.get(i).map(|s| s.trim().to_string()).unwrap_or_default(),
                })
            })
            .collect();
        PoFormState {
            supplier_id: f.supplier_id.trim().parse().ok(),
            store_id: f.store_id.trim().parse().ok(),
            expected_on: f.expected_on.trim().to_string(),
            notes: f.notes.clone(),
            lines,
        }
    }
}

async fn po_form_page(
    ctx: &Ctx,
    st: &AppState,
    po: Option<&Po>,
    state: &PoFormState,
    notice: Option<String>,
) -> AppResult<Html<String>> {
    let biz = ctx.business_id;
    let suppliers = db::suppliers(&st.db, biz).await?;
    let stores = db::stores(&st.db, biz).await?;
    let (picks, _) = picks_map(&st.db, biz).await?;
    let action = po.map(|p| format!("/inventory/purchase-orders/{}/edit", p.id)).unwrap_or_else(|| "/inventory/purchase-orders".into());
    let cancel = po.map(|p| format!("/inventory/purchase-orders/{}", p.id)).unwrap_or_else(|| "/inventory/purchase-orders".into());
    let title = po
        .map(|p| ctx.tf("Edit purchase order {}", &[&format!("PO{}", p.number)]))
        .unwrap_or_else(|| ctx.t("New purchase order").to_string());
    let is_draft = po.map(|p| p.status == "draft").unwrap_or(true);
    let row = |l: Option<&FormLine>| -> Markup {
        html! {
            tr {
                td { (variant_select(ctx, &picks, l.map(|l| l.variant_id), None)) }
                td { input type="number" name="qty" step="any" min="0" value=[l.map(|l| l.qty.as_str())] placeholder="0"; }
                td { input type="text" inputmode="decimal" name="cost" value=[l.map(|l| l.cost.as_str())] placeholder=(ctx.t("Item cost")); }
                td { button.btn.small.danger type="button" data-remove-line title=(ctx.t("Remove line")) { "✕" } }
            }
        }
    };
    let mut rows: Vec<Markup> = state.lines.iter().map(|l| row(Some(l))).collect();
    if rows.is_empty() {
        rows.push(row(None));
    }
    let body = html! {
        @if suppliers.is_empty() {
            p.notice { (ctx.t("Add a supplier first:")) " " a href="/inventory/suppliers/new" { (ctx.t("+ Add supplier")) } }
        }
        (no_items_notice(ctx, &picks, false))
        @if let Some(n) = &notice { p.notice { (n) } }
        div.card {
            form.stack method="post" action=(action) {
                div.grid2 {
                    label.field { span { (ctx.t("Supplier")) }
                        select name="supplier_id" required { (ui::options(&suppliers, state.supplier_id, Some(ctx.t("Choose a supplier…")))) }
                    }
                    label.field { span { (ctx.t("Destination store")) }
                        select name="store_id" required { (ui::store_options(&stores, state.store_id, None)) }
                    }
                }
                div.grid2 {
                    label.field { span { (ctx.t("Expected on")) } input type="date" name="expected_on" value=(state.expected_on); }
                    label.field { span { (ctx.t("Notes")) } textarea name="notes" rows="2" maxlength="2000" { (state.notes) } }
                }
                h2 { (ctx.t("Items")) }
                p.muted {
                    (ctx.t("Unit cost defaults to the item's current cost when left empty."))
                    " "
                    (ctx.t("Autofill low stock adds this supplier's items that are at or below their low stock level in the destination store."))
                }
                @if po.is_none() {
                    p.muted { (ctx.t("To add many items at once, save a draft, then use Import CSV on the order's page.")) }
                }
                (line_editor(ctx, &[ctx.t("Item"), ctx.t("Quantity"), ctx.t("Unit cost")], rows, row(None)))
                div.form-actions {
                    @if is_draft {
                        button.btn type="submit" name="action" value="draft" { (ctx.t("Save draft")) }
                        button.btn.primary type="submit" name="action" value="create" { (ctx.t("Create")) }
                    } @else {
                        button.btn.primary type="submit" name="action" value="save" { (ctx.t("Save")) }
                    }
                    button.btn type="submit" name="action" value="autofill" formnovalidate { (ctx.t("Autofill low stock")) }
                    a.btn href=(cancel) { (ctx.t("Cancel")) }
                }
            }
        }
        (line_script())
    };
    Ok(ui::page(ctx, &title, "/inventory/purchase-orders", body))
}

/// Reorder quantity for a low-stock variant: up to the optimal stock, else one above the low stock level; at least 1.
fn reorder_qty(in_stock: f64, low_stock: f64, optimal: Option<f64>) -> f64 {
    let q = match optimal {
        Some(o) => o - in_stock,
        None => low_stock - in_stock + 1.0,
    };
    let q = if q.is_finite() { q.max(1.0) } else { 1.0 };
    ((q * 1000.0).round() / 1000.0).min(MAX_QTY)
}

/// "Autofill low stock": re-renders the form with what was entered plus every stock-tracked variant whose item's
/// supplier is the chosen one and whose stock in the chosen store is at or below its low stock level.
async fn po_autofill(ctx: &Ctx, st: &AppState, po: Option<&Po>, f: &PoForm) -> AppResult<Html<String>> {
    let biz = ctx.business_id;
    let (_, map) = picks_map(&st.db, biz).await?;
    let mut state = PoFormState::from_form(f, &map);
    let notice = match (state.supplier_id, state.store_id) {
        (Some(supplier_id), Some(store_id)) => {
            let supplier: String = sqlx::query_scalar("SELECT name FROM suppliers WHERE id = ? AND business_id = ?")
                .bind(supplier_id)
                .bind(biz)
                .fetch_optional(&st.db)
                .await?
                .ok_or(AppError::NotFound)?;
            let store: String = sqlx::query_scalar("SELECT name FROM stores WHERE id = ? AND business_id = ?")
                .bind(store_id)
                .bind(biz)
                .fetch_optional(&st.db)
                .await?
                .ok_or(AppError::NotFound)?;
            let low: Vec<(i64, f64, f64, Option<f64>, i64)> = sqlx::query_as(
                "SELECT v.id, vs.in_stock, vs.low_stock, vs.optimal_stock, v.cost \
                 FROM variants v JOIN items i ON i.id = v.item_id \
                 JOIN variant_stores vs ON vs.variant_id = v.id AND vs.store_id = ?2 \
                 WHERE v.business_id = ?1 AND i.business_id = ?1 AND i.deleted = 0 AND i.track_stock = 1 \
                   AND i.supplier_id = ?3 AND vs.low_stock IS NOT NULL AND vs.in_stock <= vs.low_stock \
                 ORDER BY i.name COLLATE NOCASE, v.sort, v.id",
            )
            .bind(biz)
            .bind(store_id)
            .bind(supplier_id)
            .fetch_all(&st.db)
            .await?;
            let have: HashSet<i64> = state.lines.iter().map(|l| l.variant_id).collect();
            let (mut added, mut already) = (0usize, 0usize);
            for (vid, in_stock, low_stock, optimal, cost) in low {
                if !map.contains_key(&vid) {
                    continue;
                }
                if have.contains(&vid) {
                    already += 1;
                    continue;
                }
                let q = reorder_qty(in_stock, low_stock, optimal);
                state.lines.push(FormLine { variant_id: vid, qty: fmt_qty(q), cost: ctx.amount(cost) });
                added += 1;
            }
            if added > 0 {
                let mut n = ctx.tf("Low stock items added: {}.", &[&added]);
                if already > 0 {
                    n.push(' ');
                    n.push_str(&ctx.tf("Already on the order: {}.", &[&already]));
                }
                n.push(' ');
                n.push_str(ctx.t("Check the quantities, then save."));
                n
            } else if already > 0 {
                ctx.t("All low stock items from this supplier are already on the order.").to_string()
            } else {
                ctx.tf("Nothing from {} needs reordering for {}: no items are at or below their low stock level.", &[&supplier, &store])
            }
        }
        _ => ctx.t("Choose a supplier and a destination store first, then use Autofill low stock.").to_string(),
    };
    po_form_page(ctx, st, po, &state, Some(notice)).await
}

async fn po_new(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    po_form_page(&ctx, &st, None, &PoFormState::from_po(&ctx, None, &[]), None).await
}

async fn po_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<PoForm>) -> AppResult<Response> {
    ctx.require("inventory")?;
    if f.action == "autofill" {
        return Ok(po_autofill(&ctx, &st, None, &f).await?.into_response());
    }
    let status = if f.action == "create" { "pending" } else { "draft" };
    let v = validate_po(&ctx, &st, &f, status == "draft").await?;
    let mut tx = st.db.begin().await?;
    let number = db::next_doc_no(&mut *tx, ctx.business_id).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO purchase_orders (business_id, number, supplier_id, store_id, status, expected_on, notes, created_by, created_at) \
         VALUES (?,?,?,?,?,?,?,?,?) RETURNING id",
    )
    .bind(ctx.business_id)
    .bind(number)
    .bind(v.supplier_id)
    .bind(v.store_id)
    .bind(status)
    .bind(&v.expected_on)
    .bind(&v.notes)
    .bind(ctx.employee_id)
    .bind(timeutil::now())
    .fetch_one(&mut *tx)
    .await?;
    insert_po_lines(&mut tx, id, &v.lines).await?;
    tx.commit().await?;
    Ok(Redirect::to(&format!("/inventory/purchase-orders/{id}")).into_response())
}

async fn po_edit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let po = load_po(&st.db, ctx.business_id, id).await?;
    if po.status != "draft" && po.status != "pending" {
        return Err(bad(ctx.t("Only draft and pending purchase orders can be edited.")));
    }
    let mut conn = st.db.acquire().await?;
    let lines = po_lines(&mut conn, id).await?;
    drop(conn);
    po_form_page(&ctx, &st, Some(&po), &PoFormState::from_po(&ctx, Some(&po), &lines), None).await
}

async fn po_update(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<PoForm>) -> AppResult<Response> {
    ctx.require("inventory")?;
    let po = load_po(&st.db, ctx.business_id, id).await?;
    if po.status != "draft" && po.status != "pending" {
        return Err(bad(ctx.t("Only draft and pending purchase orders can be edited.")));
    }
    if f.action == "autofill" {
        return Ok(po_autofill(&ctx, &st, Some(&po), &f).await?.into_response());
    }
    let status = if po.status == "draft" && f.action != "create" { "draft" } else { "pending" };
    let v = validate_po(&ctx, &st, &f, status == "draft").await?;
    let mut tx = st.db.begin().await?;
    let res = sqlx::query(
        "UPDATE purchase_orders SET supplier_id = ?, store_id = ?, status = ?, expected_on = ?, notes = ? \
         WHERE id = ? AND business_id = ? AND status IN ('draft', 'pending') \
           AND NOT EXISTS (SELECT 1 FROM purchase_order_lines WHERE po_id = ? AND received > 0)",
    )
    .bind(v.supplier_id)
    .bind(v.store_id)
    .bind(status)
    .bind(&v.expected_on)
    .bind(&v.notes)
    .bind(id)
    .bind(ctx.business_id)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() != 1 {
        return Err(bad(ctx.t("This purchase order can no longer be edited.")));
    }
    sqlx::query("DELETE FROM purchase_order_lines WHERE po_id = ?").bind(id).execute(&mut *tx).await?;
    insert_po_lines(&mut tx, id, &v.lines).await?;
    tx.commit().await?;
    Ok(Redirect::to(&format!("/inventory/purchase-orders/{id}")).into_response())
}

/// One-off notices on document pages after a redirect (`?emailed=1`, `?imported=3&skipped=1`).
#[derive(Deserialize, Default)]
struct DocQ {
    emailed: Option<String>,
    imported: Option<String>,
    skipped: Option<String>,
}

impl DocQ {
    fn imported(&self) -> Option<(i64, i64)> {
        let n = self.imported.as_deref()?.trim().parse::<i64>().ok()?.clamp(0, 1_000_000);
        let s = self.skipped.as_deref().and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0).clamp(0, 1_000_000);
        Some((n, s))
    }
}

fn import_notice(ctx: &Ctx, q: &DocQ) -> Markup {
    html! {
        @if let Some((n, s)) = q.imported() {
            p.notice {
                (ctx.tf("Items added from CSV: {}.", &[&n]))
                @if s > 0 { " " (ctx.tf("Lines skipped: {}.", &[&s])) }
            }
        }
    }
}

async fn po_detail(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Query(q): Query<DocQ>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let po = load_po(&st.db, ctx.business_id, id).await?;
    let mut conn = st.db.acquire().await?;
    let lines = po_lines(&mut conn, id).await?;
    drop(conn);
    let total_qty: f64 = lines.iter().map(|l| l.quantity).sum();
    let total_rcv: f64 = lines.iter().map(|l| l.received).sum();
    let total: i64 = lines.iter().map(|l| l.amount()).sum();
    let received_value: i64 = lines.iter().map(|l| money::round(l.received * l.cost as f64)).sum();
    let editable = po.status == "draft" || po.status == "pending";
    let receivable = po.status == "pending" || po.status == "partial";
    let cancelled = po.status == "closed" && lines.iter().any(|l| l.remaining() > EPS);
    let base = format!("/inventory/purchase-orders/{id}");
    let email_confirm = if po.supplier_email.trim().is_empty() {
        ctx.t("Email this purchase order to the supplier?").to_string()
    } else {
        ctx.tf("Email this purchase order to {}?", &[&po.supplier_email.trim()])
    };
    let body = html! {
        div.toolbar {
            a.btn href="/inventory/purchase-orders" { "← " (ctx.t("Purchase orders")) }
            span.spacer {}
            a.btn href=(format!("{base}/print")) target="_blank" rel="noopener" { (ctx.t("Print")) }
            (ui::post_button(&format!("{base}/email"), ctx.t("Email to supplier"), "", Some(email_confirm.as_str())))
            a.btn href=(format!("{base}/csv")) { (ctx.t("Download CSV")) }
            @if editable {
                a.btn href=(format!("{base}/import")) { (ctx.t("Import CSV")) }
                a.btn href=(format!("{base}/edit")) { (ctx.t("Edit")) }
            }
            @if po.status == "draft" {
                (ui::post_button(&format!("{base}/approve"), ctx.t("Approve"), "", None))
                (ui::post_button(&format!("{base}/delete"), ctx.t("Delete"), "danger", Some(ctx.t("Delete this draft purchase order?"))))
            }
            @if receivable {
                (ui::post_button(&format!("{base}/cancel"), ctx.t("Cancel remaining"), "", Some(ctx.t("Close this order and cancel the items not received yet?"))))
                a.btn.primary href=(format!("{base}/receive")) { (ctx.t("Receive")) }
            }
        }
        @if q.emailed.is_some() && !po.supplier_email.trim().is_empty() {
            p.notice { (ctx.tf("Purchase order emailed to {}.", &[&po.supplier_email.trim()])) }
        }
        (import_notice(&ctx, &q))
        div.card {
            (facts(&[
                (ctx.t("Status"), po_badge(&ctx, &po.status)),
                (ctx.t("Supplier"), html! { a href=(format!("/inventory/suppliers/{}", po.supplier_id)) { (po.supplier) } }),
                (ctx.t("Destination store"), html! { (po.store) }),
                (ctx.t("Ordered on"), html! { (ctx.date(po.created_at)) }),
                (ctx.t("Expected on"), html! { @if po.expected_on.is_empty() { span.muted { "—" } } @else { (po.expected_on) } }),
                (ctx.t("Ordered by"), html! { (po.creator.clone().unwrap_or_default()) }),
            ]))
            @if let Some(c) = po.closed_at {
                p.muted { (ctx.tf("Closed {}", &[&ctx.dt(c)])) @if cancelled { " · " (ctx.t("remaining items cancelled")) } }
            }
            @if !po.notes.is_empty() { p { strong { (ctx.t("Notes")) ": " } (po.notes) } }
        }
        div.kpis {
            div.kpi { div.label { (ctx.t("Ordered")) } div.value { (fmt_qty(total_qty)) } }
            div.kpi { div.label { (ctx.t("Received")) } div.value { (fmt_qty(total_rcv)) } }
            div.kpi { div.label { (ctx.t("Received value")) } div.value { (ctx.money(received_value)) } }
            div.kpi { div.label { (ctx.t("Total")) } div.value { (ctx.money(total)) } }
        }
        @if lines.is_empty() {
            (ui::empty(ctx.t("This purchase order has no items yet. Edit it to add items, or import them from a CSV file."), None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Item")) } th.num { (ctx.t("Ordered")) } th.num { (ctx.t("Received")) }
                        th.num { (ctx.t("Unit cost")) } th.num { (ctx.t("Amount")) }
                    } }
                    tbody {
                        @for l in &lines {
                            tr {
                                td { (l.v.label()) }
                                td.num { (fmt_qty(l.quantity)) }
                                td.num {
                                    (fmt_qty(l.received))
                                    @if po.status == "closed" && l.remaining() > EPS {
                                        " " span.muted { "(" (ctx.tf("{} cancelled", &[&fmt_qty(l.remaining())])) ")" }
                                    }
                                }
                                td.num { (ctx.money(l.cost)) }
                                td.num { (ctx.money(l.amount())) }
                            }
                        }
                    }
                    tfoot { tr {
                        td { (ctx.t("Total")) } td.num { (fmt_qty(total_qty)) } td.num { (fmt_qty(total_rcv)) } td {} td.num { (ctx.money(total)) }
                    } }
                }
            }
        }
    };
    Ok(ui::page(&ctx, &ctx.tf("Purchase order {}", &[&format!("PO{}", po.number)]), "/inventory/purchase-orders", body))
}

async fn po_approve(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    load_po(&st.db, ctx.business_id, id).await?;
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM purchase_order_lines WHERE po_id = ?").bind(id).fetch_one(&st.db).await?;
    if n == 0 {
        return Err(bad(ctx.t("Add at least one item.")));
    }
    let res = sqlx::query("UPDATE purchase_orders SET status = 'pending' WHERE id = ? AND business_id = ? AND status = 'draft'")
        .bind(id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    if res.rows_affected() != 1 {
        return Err(bad(ctx.t("Only draft purchase orders can be approved.")));
    }
    Ok(Redirect::to(&format!("/inventory/purchase-orders/{id}")))
}

async fn po_cancel(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    load_po(&st.db, ctx.business_id, id).await?;
    let res = sqlx::query(
        "UPDATE purchase_orders SET status = 'closed', closed_at = ? WHERE id = ? AND business_id = ? AND status IN ('pending', 'partial')",
    )
    .bind(timeutil::now())
    .bind(id)
    .bind(ctx.business_id)
    .execute(&st.db)
    .await?;
    if res.rows_affected() != 1 {
        return Err(bad(ctx.t("Only pending or partially received purchase orders can be closed.")));
    }
    Ok(Redirect::to(&format!("/inventory/purchase-orders/{id}")))
}

async fn po_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let po = load_po(&st.db, ctx.business_id, id).await?;
    if po.status != "draft" {
        return Err(bad(ctx.t("Only draft purchase orders can be deleted.")));
    }
    sqlx::query("DELETE FROM purchase_orders WHERE id = ? AND business_id = ? AND status = 'draft'")
        .bind(id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/inventory/purchase-orders"))
}

async fn po_receive_page(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let po = load_po(&st.db, ctx.business_id, id).await?;
    if po.status != "pending" && po.status != "partial" {
        return Err(bad(ctx.t("Only pending or partially received purchase orders can be received.")));
    }
    let mut conn = st.db.acquire().await?;
    let lines = po_lines(&mut conn, id).await?;
    drop(conn);
    let base = format!("/inventory/purchase-orders/{id}");
    let body = html! {
        div.card {
            (facts(&[
                (ctx.t("Supplier"), html! { (po.supplier) }),
                (ctx.t("Destination store"), html! { (po.store) }),
                (ctx.t("Status"), po_badge(&ctx, &po.status)),
            ]))
        }
        form.stack method="post" action=(format!("{base}/receive")) {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Item")) } th.num { (ctx.t("Ordered")) } th.num { (ctx.t("Received")) }
                        th.num { (ctx.t("Remaining")) } th.num { (ctx.t("Unit cost")) } th { (ctx.t("Receive now")) }
                    } }
                    tbody {
                        @for l in &lines {
                            @let rem = l.remaining();
                            tr {
                                td { (l.v.label()) input type="hidden" name="line_id" value=(l.id); }
                                td.num { (fmt_qty(l.quantity)) }
                                td.num { (fmt_qty(l.received)) }
                                td.num { (fmt_qty(rem)) }
                                td.num { (ctx.money(l.cost)) }
                                td {
                                    @if rem > EPS {
                                        input type="number" name="qty" step="any" min="0" max=(fmt_qty(rem)) placeholder=(fmt_qty(rem));
                                    } @else {
                                        input type="hidden" name="qty" value="";
                                        span.muted { (ctx.t("Received")) }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            p.muted { (ctx.t("Received items are added to the store's stock and update each item's average cost.")) }
            div.form-actions {
                button.btn.primary type="submit" name="action" value="receive" { (ctx.t("Receive")) }
                button.btn type="submit" name="action" value="all" { (ctx.t("Receive all remaining")) }
                a.btn href=(base) { (ctx.t("Cancel")) }
            }
        }
    };
    Ok(ui::page(&ctx, &ctx.tf("Receive {}", &[&format!("PO{}", po.number)]), "/inventory/purchase-orders", body))
}

#[derive(Deserialize)]
struct ReceiveForm {
    #[serde(default)]
    line_id: Vec<String>,
    #[serde(default)]
    qty: Vec<String>,
    #[serde(default)]
    action: String,
}

async fn po_receive(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<ReceiveForm>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let po = load_po(&st.db, biz, id).await?;
    let mut tx = st.db.begin().await?;
    let status: String = sqlx::query_scalar("SELECT status FROM purchase_orders WHERE id = ? AND business_id = ?")
        .bind(id)
        .bind(biz)
        .fetch_one(&mut *tx)
        .await?;
    if status != "pending" && status != "partial" {
        return Err(bad(ctx.t("Only pending or partially received purchase orders can be received.")));
    }
    let lines = po_lines(&mut tx, id).await?;
    let by_id: HashMap<i64, &PoLine> = lines.iter().map(|l| (l.id, l)).collect();
    // line id -> quantity received now
    let mut recv: Vec<(i64, f64)> = Vec::new();
    if f.action == "all" {
        for l in &lines {
            if l.remaining() > EPS {
                recv.push((l.id, l.remaining()));
            }
        }
    } else {
        let mut seen = HashSet::new();
        for (i, raw) in f.line_id.iter().enumerate() {
            let lid: i64 = raw.trim().parse().map_err(|_| AppError::NotFound)?;
            let line = by_id.get(&lid).ok_or(AppError::NotFound)?;
            if !seen.insert(lid) {
                return Err(bad(ctx.t("A line was sent twice.")));
            }
            let q = f.qty.get(i).map(|s| s.trim()).unwrap_or("");
            if q.is_empty() {
                continue;
            }
            let q = parse_qty(q).ok_or_else(|| bad(ctx.t("Enter valid quantities.")))?;
            if q < 0.0 {
                return Err(bad(ctx.t("Quantities can't be negative.")));
            }
            if q == 0.0 {
                continue;
            }
            if q > line.remaining() + EPS {
                return Err(bad(ctx.tf("You can receive at most {} of {}.", &[&fmt_qty(line.remaining()), &line.v.name_only()])));
            }
            recv.push((lid, q));
        }
    }
    if recv.is_empty() {
        return Err(bad(ctx.t("Enter the quantity received for at least one item.")));
    }
    let mut changes = Vec::new();
    for (lid, q) in &recv {
        let line = by_id[lid];
        average_in(&mut tx, biz, line.variant_id, *q, line.cost).await?;
        let after = stock::apply(
            &mut tx,
            Move {
                business_id: biz,
                store_id: po.store_id,
                variant_id: line.variant_id,
                employee_id: Some(ctx.employee_id),
                reason: "receive",
                ref_kind: "purchase_order",
                ref_id: Some(id),
                qty: *q,
                cost: line.cost,
            },
        )
        .await?;
        sqlx::query("UPDATE purchase_order_lines SET received = received + ? WHERE id = ? AND po_id = ?")
            .bind(q)
            .bind(lid)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        changes.push(change_json(po.store_id, line.variant_id, *q, after));
    }
    let open: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM purchase_order_lines WHERE po_id = ? AND received < quantity - 1e-9")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if open == 0 {
        sqlx::query("UPDATE purchase_orders SET status = 'closed', closed_at = ? WHERE id = ?")
            .bind(timeutil::now())
            .bind(id)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query("UPDATE purchase_orders SET status = 'partial' WHERE id = ?").bind(id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    fire_inventory(&st, &ctx, "purchase_order", id, format!("PO{}", po.number), "receive", changes);
    Ok(Redirect::to(&format!("/inventory/purchase-orders/{id}")))
}

/// CSV export of a purchase order (column headers and labels stay in English).
async fn po_csv(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Response> {
    ctx.require("inventory")?;
    let po = load_po(&st.db, ctx.business_id, id).await?;
    let mut conn = st.db.acquire().await?;
    let lines = po_lines(&mut conn, id).await?;
    drop(conn);
    let s = |v: &str| v.to_string();
    let mut out = String::new();
    out.push_str(&csv::row(&[s("Purchase order"), format!("PO{}", po.number)]));
    out.push_str(&csv::row(&[s("Supplier"), po.supplier.clone()]));
    out.push_str(&csv::row(&[s("Destination store"), po.store.clone()]));
    out.push_str(&csv::row(&[s("Status"), label_of(&po.status, PO_STATUSES)]));
    out.push_str(&csv::row(&[s("Ordered on"), ctx.date(po.created_at)]));
    out.push_str(&csv::row(&[s("Expected on"), po.expected_on.clone()]));
    out.push_str(&csv::row(&[s("Notes"), po.notes.clone()]));
    out.push_str("\r\n");
    out.push_str(&csv::row(&[s("Item"), s("Variant"), s("SKU"), s("Ordered"), s("Received"), s("Unit cost"), s("Amount")]));
    let mut total = 0;
    for l in &lines {
        let amount = l.amount();
        total += amount;
        out.push_str(&csv::row(&[
            l.v.item_name.clone(),
            l.v.variant_name(),
            l.v.sku.clone(),
            fmt_qty(l.quantity),
            fmt_qty(l.received),
            ctx.amount(l.cost),
            ctx.amount(amount),
        ]));
    }
    out.push_str(&csv::row(&[s("Total"), s(""), s(""), s(""), s(""), s(""), ctx.amount(total)]));
    Ok(csv::download(&format!("PO{}.csv", po.number), out))
}

// =====================================================================================================
// Printable documents (print pages and the purchase order email share the same markup)
// =====================================================================================================

// Inline styles, so the same markup works on the A4 print page and in email clients.
const DOC_FONT: &str = "font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;\
                        color:#1d2330;font-size:13px;line-height:1.45;";
const DOC_MUTED: &str = "color:#667085;";
const DOC_LABEL: &str = "font-size:11px;font-weight:700;text-transform:uppercase;letter-spacing:.04em;color:#667085;margin:0 0 4px;";
const DOC_TH: &str = "text-align:left;padding:7px 8px;border-bottom:2px solid #1d2330;font-size:11px;font-weight:700;\
                      text-transform:uppercase;letter-spacing:.04em;color:#475467;";
const DOC_TH_NUM: &str = "text-align:right;padding:7px 8px;border-bottom:2px solid #1d2330;font-size:11px;font-weight:700;\
                          text-transform:uppercase;letter-spacing:.04em;color:#475467;white-space:nowrap;";
const DOC_TD: &str = "text-align:left;padding:7px 8px;border-bottom:1px solid #e3e6eb;vertical-align:top;";
const DOC_TD_NUM: &str = "text-align:right;padding:7px 8px;border-bottom:1px solid #e3e6eb;vertical-align:top;\
                          white-space:nowrap;font-variant-numeric:tabular-nums;";
const DOC_TOTAL: &str = "text-align:right;padding:9px 8px;font-weight:700;white-space:nowrap;font-variant-numeric:tabular-nums;";
const DOC_TOTAL_LABEL: &str = "text-align:left;padding:9px 8px;font-weight:700;";
const DOC_BOX: &str = "border:1px solid #e3e6eb;border-radius:6px;padding:10px 12px;margin:0 0 16px;";

/// Business name and document title/number/status, over an orange rule.
fn doc_header(ctx: &Ctx, kind: &str, number: &str, status: &str, sub: Option<&str>) -> Markup {
    html! {
        table width="100%" role="presentation" cellpadding="0" cellspacing="0"
            style="border-collapse:collapse;margin:0 0 18px;border-bottom:3px solid #ff7518;" {
            tr {
                td style="vertical-align:bottom;padding:0 0 12px;" {
                    div style="font-size:22px;font-weight:700;line-height:1.2;" { (ctx.biz.name) }
                    @if let Some(s) = sub { div style=(DOC_MUTED) { (s) } }
                }
                td style="vertical-align:bottom;text-align:right;padding:0 0 12px;" {
                    div style=(DOC_LABEL) { (kind) }
                    div style="font-size:22px;font-weight:700;line-height:1.2;" { (number) }
                    div style=(DOC_MUTED) { (status) }
                }
            }
        }
    }
}

/// Two side-by-side address blocks (supplier / deliver to, from / to).
fn doc_parties(left: (&str, Markup), right: (&str, Markup)) -> Markup {
    html! {
        table width="100%" role="presentation" cellpadding="0" cellspacing="0" style="border-collapse:collapse;margin:0 0 16px;" {
            tr {
                td style="vertical-align:top;width:50%;padding:0 16px 0 0;" { div style=(DOC_LABEL) { (left.0) } (left.1) }
                td style="vertical-align:top;width:50%;padding:0;" { div style=(DOC_LABEL) { (right.0) } (right.1) }
            }
        }
    }
}

/// A row of labelled values (dates, people).
fn doc_facts(items: &[(&str, String)]) -> Markup {
    html! {
        table width="100%" role="presentation" cellpadding="0" cellspacing="0"
            style="border-collapse:collapse;margin:0 0 16px;border:1px solid #e3e6eb;" {
            tr {
                @for (k, v) in items {
                    td style="vertical-align:top;padding:8px 10px;" { div style=(DOC_LABEL) { (k) } div { (v) } }
                }
            }
        }
    }
}

fn doc_notes(ctx: &Ctx, notes: &str) -> Markup {
    html! {
        div style=(DOC_BOX) {
            div style=(DOC_LABEL) { (ctx.t("Notes")) }
            div style="white-space:pre-wrap;" { (notes) }
        }
    }
}

fn store_block(ctx: &Ctx, s: &StoreInfo) -> Markup {
    html! {
        div style="font-weight:700;" { (s.name) }
        @for l in s.address_lines() { div { (l) } }
        @if !s.phone.trim().is_empty() { div { (ctx.t("Phone")) ": " (s.phone.trim()) } }
    }
}

fn item_cell(v: &VInfo) -> Markup {
    let vn = v.variant_name();
    html! {
        (v.item_name)
        @if !vn.is_empty() { br; span style=(DOC_MUTED) { (vn) } }
    }
}

const PRINT_CSS: &str = r#"
@page { size: A4; margin: 14mm 12mm; }
html { background: #e9ebef; }
body { margin: 0; }
.bar { display: flex; flex-wrap: wrap; gap: 8px 12px; align-items: center; justify-content: center; padding: 14px 16px 0;
  font: 14px/1.4 -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; color: #475467; }
.bar button, .bar a { font: inherit; font-weight: 600; padding: 8px 14px; border-radius: 8px; border: 1px solid #d0d5dd;
  background: #fff; color: #1d2330; text-decoration: none; cursor: pointer; }
.bar button.primary { background: #ff7518; border-color: #ff7518; color: #1d2330; }
.sheet { background: #fff; width: 210mm; min-height: 297mm; margin: 14px auto 24px; padding: 14mm 12mm; box-sizing: border-box;
  box-shadow: 0 1px 4px rgba(16, 24, 40, .18); }
thead { display: table-header-group; }
tr { page-break-inside: avoid; break-inside: avoid; }
@media screen and (max-width: 820px) { .sheet { width: auto; min-height: 0; margin: 10px; padding: 16px; } }
@media print {
  html { background: #fff; }
  .bar { display: none; }
  .sheet { width: auto; min-height: 0; margin: 0; padding: 0; box-shadow: none; }
}
"#;

/// A standalone A4 page around a document. Opens the print dialog once loaded ("Save as PDF" makes the PDF).
fn print_page(ctx: &Ctx, title: &str, back: &str, doc: Markup) -> Html<String> {
    let markup = html! {
        (DOCTYPE)
        html lang=(ctx.lang()) {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) }
                style { (PreEscaped(PRINT_CSS)) }
            }
            body {
                div.bar {
                    button.primary type="button" onclick="window.print()" { (ctx.t("Print or save as PDF")) }
                    a href=(back) { (ctx.t("Back")) }
                    span { (ctx.t("To keep a PDF, choose Save as PDF as the printer.")) }
                }
                div.sheet { (doc) }
                script { (PreEscaped("window.addEventListener('load',function(){setTimeout(function(){window.print();},300);});")) }
            }
        }
    };
    Html(markup.into_string())
}

/// Everything a purchase order document shows.
struct PoDoc {
    po: Po,
    supplier: Supplier,
    store: StoreInfo,
    lines: Vec<PoLine>,
}

impl PoDoc {
    fn number(&self) -> String {
        format!("PO{}", self.po.number)
    }
    fn total(&self) -> i64 {
        self.lines.iter().map(|l| l.amount()).sum()
    }
}

async fn load_po_doc(db: &SqlitePool, biz: i64, id: i64) -> AppResult<PoDoc> {
    let po = load_po(db, biz, id).await?;
    let supplier = load_supplier(db, biz, po.supplier_id).await?;
    let store = load_store_info(db, biz, po.store_id).await?;
    let mut conn = db.acquire().await?;
    let lines = po_lines(&mut conn, id).await?;
    drop(conn);
    Ok(PoDoc { po, supplier, store, lines })
}

fn po_document(ctx: &Ctx, d: &PoDoc) -> Markup {
    let po = &d.po;
    let s = &d.supplier;
    let total_qty: f64 = d.lines.iter().map(|l| l.quantity).sum();
    let total_rcv: f64 = d.lines.iter().map(|l| l.received).sum();
    let mut facts: Vec<(&str, String)> = vec![
        (ctx.t("Ordered on"), ctx.date(po.created_at)),
        (ctx.t("Expected on"), if po.expected_on.is_empty() { "—".to_string() } else { po.expected_on.clone() }),
    ];
    if let Some(c) = po.creator.as_ref().filter(|c| !c.is_empty()) {
        facts.push((ctx.t("Ordered by"), c.clone()));
    }
    if let Some(c) = po.closed_at {
        facts.push((ctx.t("Closed on"), ctx.date(c)));
    }
    let supplier = html! {
        div style="font-weight:700;" { (s.name) }
        @if !s.contact.trim().is_empty() { div { (s.contact.trim()) } }
        @for l in s.address.lines().map(str::trim).filter(|l| !l.is_empty()) { div { (l) } }
        @if !s.phone.trim().is_empty() { div { (ctx.t("Phone")) ": " (s.phone.trim()) } }
        @if !s.email.trim().is_empty() { div { (ctx.t("Email")) ": " (s.email.trim()) } }
        @if !s.website.trim().is_empty() { div { (s.website.trim()) } }
    };
    html! {
        div style=(DOC_FONT) {
            (doc_header(ctx, ctx.t("Purchase order"), &d.number(), &tlabel(ctx, &po.status, PO_STATUSES), Some(&d.store.name)))
            (doc_parties((ctx.t("Supplier"), supplier), (ctx.t("Deliver to"), store_block(ctx, &d.store))))
            (doc_facts(&facts))
            table width="100%" cellpadding="0" cellspacing="0" style="border-collapse:collapse;margin:0 0 16px;" {
                thead { tr {
                    th style=(DOC_TH_NUM) { "#" }
                    th style=(DOC_TH) { (ctx.t("Item")) }
                    th style=(DOC_TH) { (ctx.t("SKU")) }
                    th style=(DOC_TH_NUM) { (ctx.t("Ordered")) }
                    th style=(DOC_TH_NUM) { (ctx.t("Received")) }
                    th style=(DOC_TH_NUM) { (ctx.t("Unit cost")) }
                    th style=(DOC_TH_NUM) { (ctx.t("Amount")) }
                } }
                tbody {
                    @for (i, l) in d.lines.iter().enumerate() {
                        tr {
                            td style=(DOC_TD_NUM) { (i + 1) }
                            td style=(DOC_TD) { (item_cell(&l.v)) }
                            td style=(DOC_TD) { (l.v.sku) }
                            td style=(DOC_TD_NUM) { (fmt_qty(l.quantity)) }
                            td style=(DOC_TD_NUM) { (fmt_qty(l.received)) }
                            td style=(DOC_TD_NUM) { (ctx.money(l.cost)) }
                            td style=(DOC_TD_NUM) { (ctx.money(l.amount())) }
                        }
                    }
                    @if d.lines.is_empty() {
                        tr { td colspan="7" style=(DOC_TD) { span style=(DOC_MUTED) { (ctx.t("No items yet.")) } } }
                    }
                }
                tfoot { tr {
                    td colspan="3" style=(DOC_TOTAL_LABEL) { (ctx.t("Total")) }
                    td style=(DOC_TOTAL) { (fmt_qty(total_qty)) }
                    td style=(DOC_TOTAL) { (fmt_qty(total_rcv)) }
                    td style=(DOC_TOTAL) {}
                    td style=(DOC_TOTAL) { (ctx.money(d.total())) }
                } }
            }
            @if !po.notes.trim().is_empty() { (doc_notes(ctx, po.notes.trim())) }
        }
    }
}

async fn po_print(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let d = load_po_doc(&st.db, ctx.business_id, id).await?;
    let title = format!("{} · {}", d.number(), ctx.biz.name);
    Ok(print_page(&ctx, &title, &format!("/inventory/purchase-orders/{id}"), po_document(&ctx, &d)))
}

// =====================================================================================================
// Emailing a purchase order to the supplier
// =====================================================================================================

#[derive(Clone, Copy, PartialEq, Debug)]
enum SmtpTls {
    /// Plain connection upgraded with STARTTLS (required).
    StartTls,
    /// TLS from the first byte (SMTPS).
    Wrapper,
    /// No encryption (local relays only).
    Plain,
}

/// SMTP settings from the environment (see the module docs). No Debug: it holds the password.
#[derive(Clone)]
struct SmtpConfig {
    host: String,
    port: u16,
    tls: SmtpTls,
    username: Option<String>,
    password: String,
    from: String,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum SmtpSetupError {
    BadTls,
    BadPort,
}

/// `Ok(None)` when email sending isn't set up (no `SMTP_HOST` or `SMTP_FROM`).
fn smtp_config_from(get: impl Fn(&str) -> Option<String>) -> Result<Option<SmtpConfig>, SmtpSetupError> {
    let val = |k: &str| get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let (Some(host), Some(from)) = (val("SMTP_HOST"), val("SMTP_FROM")) else { return Ok(None) };
    let tls = match val("SMTP_TLS").map(|v| v.to_ascii_lowercase()).as_deref() {
        None | Some("starttls") => SmtpTls::StartTls,
        Some("tls") | Some("ssl") | Some("smtps") => SmtpTls::Wrapper,
        Some("none") | Some("off") | Some("plain") => SmtpTls::Plain,
        Some(_) => return Err(SmtpSetupError::BadTls),
    };
    let port = match val("SMTP_PORT") {
        None if tls == SmtpTls::Wrapper => 465,
        None => 587,
        Some(p) => p.parse::<u16>().ok().filter(|p| *p > 0).ok_or(SmtpSetupError::BadPort)?,
    };
    Ok(Some(SmtpConfig { host, port, tls, username: val("SMTP_USERNAME"), password: get("SMTP_PASSWORD").unwrap_or_default(), from }))
}

async fn smtp_send(cfg: &SmtpConfig, msg: lettre::Message) -> Result<(), String> {
    use lettre::{
        transport::smtp::{
            authentication::Credentials,
            client::{Tls, TlsParameters},
        },
        AsyncSmtpTransport, AsyncTransport, Tokio1Executor,
    };
    let mut b = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(cfg.host.as_str())
        .port(cfg.port)
        .timeout(Some(Duration::from_secs(20)));
    b = match cfg.tls {
        SmtpTls::Plain => b.tls(Tls::None),
        SmtpTls::StartTls => b.tls(Tls::Required(TlsParameters::new(cfg.host.clone()).map_err(|e| e.to_string())?)),
        SmtpTls::Wrapper => b.tls(Tls::Wrapper(TlsParameters::new(cfg.host.clone()).map_err(|e| e.to_string())?)),
    };
    if let Some(user) = &cfg.username {
        b = b.credentials(Credentials::new(user.clone(), cfg.password.clone()));
    }
    let transport: AsyncSmtpTransport<Tokio1Executor> = b.build();
    match tokio::time::timeout(Duration::from_secs(60), transport.send(msg)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("timed out".into()),
    }
}

/// Plain-text version of a purchase order (email text part and the mailto: body). Lists at most `max_lines` lines.
fn po_text(ctx: &Ctx, d: &PoDoc, greet: &str, max_lines: usize) -> String {
    let po = &d.po;
    let mut t = String::new();
    t.push_str(&ctx.tf("Hello {},", &[&greet]));
    t.push_str("\n\n");
    t.push_str(&ctx.tf("Please find our purchase order {} below.", &[&d.number()]));
    t.push_str("\n\n");
    t.push_str(&format!("{} {} · {}\n", ctx.t("Purchase order"), d.number(), ctx.biz.name));
    let mut deliver = vec![d.store.name.clone()];
    deliver.extend(d.store.address_lines());
    t.push_str(&format!("{}: {}\n", ctx.t("Deliver to"), deliver.join(", ")));
    t.push_str(&format!("{}: {}\n", ctx.t("Ordered on"), ctx.date(po.created_at)));
    if !po.expected_on.is_empty() {
        t.push_str(&format!("{}: {}\n", ctx.t("Expected on"), po.expected_on));
    }
    t.push('\n');
    for (i, l) in d.lines.iter().take(max_lines).enumerate() {
        let sku = if l.v.sku.is_empty() { String::new() } else { format!(" [{}]", l.v.sku) };
        t.push_str(&format!(
            "{}. {}{} — {} × {} = {}\n",
            i + 1,
            l.v.name_only(),
            sku,
            fmt_qty(l.quantity),
            ctx.money(l.cost),
            ctx.money(l.amount())
        ));
    }
    if d.lines.len() > max_lines {
        t.push_str(&ctx.tf("…and {} more lines.", &[&(d.lines.len() - max_lines)]));
        t.push('\n');
    }
    t.push_str(&format!("{}: {}\n", ctx.t("Total"), ctx.money(d.total())));
    if !po.notes.trim().is_empty() {
        t.push_str(&format!("\n{}: {}\n", ctx.t("Notes"), po.notes.trim()));
    }
    t.push_str(&format!("\n{}\n{}\n{}\n", ctx.t("Thank you."), ctx.name, ctx.biz.name));
    t
}

/// The order lines as CSV (email attachment). Headers stay in English; it can be imported back.
fn po_lines_csv(ctx: &Ctx, d: &PoDoc) -> String {
    let s = |v: &str| v.to_string();
    let mut out = csv::row(&[s("SKU"), s("Item"), s("Variant"), s("Quantity"), s("Received"), s("Unit cost"), s("Amount")]);
    for l in &d.lines {
        out.push_str(&csv::row(&[
            l.v.sku.clone(),
            l.v.item_name.clone(),
            l.v.variant_name(),
            fmt_qty(l.quantity),
            fmt_qty(l.received),
            ctx.amount(l.cost),
            ctx.amount(l.amount()),
        ]));
    }
    out
}

fn po_email_html(ctx: &Ctx, d: &PoDoc, greet: &str) -> String {
    html! {
        (DOCTYPE)
        html lang=(ctx.lang()) {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (d.number()) }
            }
            body style="margin:0;padding:0;background:#f4f5f7;" {
                div style="max-width:780px;margin:0 auto;padding:20px 12px;" {
                    div style=(DOC_FONT) {
                        p { (ctx.tf("Hello {},", &[&greet])) }
                        p { (ctx.tf("Please find our purchase order {} below. The order lines are also attached as a CSV file.", &[&d.number()])) }
                    }
                    div style="background:#ffffff;border:1px solid #e3e6eb;border-radius:8px;padding:20px;margin:12px 0;" {
                        (po_document(ctx, d))
                    }
                    div style=(DOC_FONT) {
                        p { (ctx.t("Thank you.")) br; (ctx.name) br; (ctx.biz.name) }
                    }
                }
            }
        }
    }
    .into_string()
}

fn build_po_email(ctx: &Ctx, d: &PoDoc, cfg: &SmtpConfig, to: lettre::Address, subject: &str, greet: &str) -> Result<lettre::Message, String> {
    use lettre::message::{header::ContentType, Attachment, Mailbox, MultiPart};
    let mut from: Mailbox = cfg.from.parse().map_err(|_| "SMTP_FROM".to_string())?;
    if from.name.as_deref().map(str::trim).unwrap_or("").is_empty() {
        from.name = Some(ctx.biz.name.clone());
    }
    let mut b = lettre::Message::builder().from(from).to(Mailbox::new(Some(d.supplier.name.clone()), to)).subject(subject);
    if let Ok(reply) = ctx.email.trim().parse::<lettre::Address>() {
        b = b.reply_to(Mailbox::new(Some(ctx.name.clone()), reply));
    }
    let csv_type = ContentType::parse("text/csv; charset=utf-8").map_err(|e| e.to_string())?;
    b.multipart(
        MultiPart::mixed()
            .multipart(MultiPart::alternative_plain_html(po_text(ctx, d, greet, usize::MAX), po_email_html(ctx, d, greet)))
            .singlepart(Attachment::new(format!("{}.csv", d.number())).body(po_lines_csv(ctx, d), csv_type)),
    )
    .map_err(|e| e.to_string())
}

/// `mailto:` link with subject and body. Line breaks become CRLF as RFC 6068 asks.
fn mailto(to: &str, subject: &str, body: &str) -> String {
    let plain = !to.is_empty() && to.chars().all(|c| c.is_ascii_alphanumeric() || "@.-_+".contains(c));
    let to = if plain { to.to_string() } else { ui::urlenc(to) };
    let body = body.replace("\r\n", "\n").replace('\n', "\r\n");
    format!("mailto:{to}?subject={}&body={}", ui::urlenc(subject), ui::urlenc(&body))
}

/// Lines listed in the mailto: body (long links get cut off by some email apps).
const MAILTO_LINES: usize = 25;

async fn po_email(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Response> {
    ctx.require("inventory")?;
    let d = load_po_doc(&st.db, ctx.business_id, id).await?;
    let base = format!("/inventory/purchase-orders/{id}");
    let number = d.number();
    let subject = ctx.tf("Purchase order {} from {}", &[&number, &ctx.biz.name]);
    let to_raw = d.supplier.email.trim().to_string();
    let greet = if d.supplier.contact.trim().is_empty() { d.supplier.name.clone() } else { d.supplier.contact.trim().to_string() };

    // Try to send it; otherwise explain why and offer the mailto: fallback.
    let email_problem = to_raw.is_empty() || to_raw.parse::<lettre::Address>().is_err();
    let mut setup_missing = false;
    let mut can_retry = false;
    let (message, is_error): (String, bool) = if to_raw.is_empty() {
        (ctx.tf("{} has no email address yet. Add one to the supplier, or send the order from your own email app.", &[&d.supplier.name]), false)
    } else if email_problem {
        (ctx.tf("The supplier's email address ({}) doesn't look right. Correct it on the supplier's page, or send the order from your own email app.", &[&to_raw]), true)
    } else {
        match smtp_config_from(|k| std::env::var(k).ok()) {
            Ok(None) => {
                setup_missing = true;
                (ctx.t("Email sending isn't set up on this server yet, so Sini Mart can't send the order itself. Send it from your own email app instead.").to_string(), false)
            }
            Err(e) => {
                let why = match e {
                    SmtpSetupError::BadTls => ctx.t("SMTP_TLS must be starttls, tls or none."),
                    SmtpSetupError::BadPort => ctx.t("SMTP_PORT must be a port number."),
                };
                (ctx.tf("Email sending is set up incorrectly: {}", &[&why]), true)
            }
            Ok(Some(cfg)) => {
                let to = to_raw.parse::<lettre::Address>().map_err(|_| AppError::NotFound)?;
                match build_po_email(&ctx, &d, &cfg, to, &subject, &greet) {
                    Err(e) if e == "SMTP_FROM" => (ctx.t("Email sending is set up incorrectly: SMTP_FROM isn't a valid email address.").to_string(), true),
                    Err(e) => (ctx.tf("The email couldn't be prepared: {}", &[&e]), true),
                    Ok(msg) => match smtp_send(&cfg, msg).await {
                        Ok(()) => {
                            tracing::info!(business = ctx.business_id, po = id, "purchase order emailed to supplier");
                            return Ok(Redirect::to(&format!("{base}?emailed=1")).into_response());
                        }
                        Err(e) => {
                            tracing::warn!(business = ctx.business_id, po = id, "purchase order email failed: {e}");
                            can_retry = true;
                            (ctx.tf("The email couldn't be sent: {}", &[&e]), true)
                        }
                    },
                }
            }
        }
    };

    let text = po_text(&ctx, &d, &greet, MAILTO_LINES);
    let link = mailto(&to_raw, &subject, &text);
    let body = html! {
        div.toolbar {
            a.btn href=(base) { "← " (ctx.tf("Purchase order {}", &[&number])) }
        }
        @if is_error { p.alert { (message) } } @else { p.notice { (message) } }
        div.card {
            h2 { (ctx.t("Send it from your email app")) }
            p.muted {
                (ctx.t("This opens a new email to the supplier with the subject and a summary of the order filled in. To attach a PDF, open the print page and save it as a PDF first."))
            }
            div.form-actions {
                a.btn.primary href=(link) { (ctx.t("Open in email app")) }
                a.btn href=(format!("{base}/print")) target="_blank" rel="noopener" { (ctx.t("Print or save as PDF")) }
                @if email_problem {
                    a.btn href=(format!("/inventory/suppliers/{}", d.supplier.id)) { (ctx.t("Edit supplier")) }
                }
                @if can_retry {
                    (ui::post_button(&format!("{base}/email"), ctx.t("Try again"), "", None))
                }
            }
            details {
                summary { (ctx.t("Email text")) }
                pre style="white-space:pre-wrap;font:inherit;" { (text) }
            }
        }
        @if setup_missing {
            p.muted {
                (ctx.t("To send emails straight from Sini Mart, the server administrator sets SMTP_HOST, SMTP_PORT, SMTP_USERNAME, SMTP_PASSWORD and SMTP_FROM."))
            }
        }
    };
    Ok(ui::page(&ctx, &ctx.tf("Email purchase order {}", &[&number]), "/inventory/purchase-orders", body).into_response())
}

// =====================================================================================================
// CSV line import (purchase orders and transfer orders)
// =====================================================================================================
//
// Text format: one item per line, `SKU,Quantity[,Cost]`. The header line is optional; when present its
// column names decide the columns (so a purchase order's CSV export or email attachment imports back).
// Commas, semicolons or tabs (pasted spreadsheet cells) separate the columns. The SKU column also matches
// barcodes. Lines for the same item are added together, and items already on the document get the
// quantity added to their line.

const IMPORT_MAX_BYTES: usize = 1024 * 1024;
const IMPORT_MAX_ROWS: usize = 5000;

const SKU_NAMES: &[&str] = &["sku", "barcode", "sku/barcode", "code", "item code", "product code", "kod", "kod item"];
const QTY_NAMES: &[&str] = &["quantity", "qty", "ordered", "order quantity", "kuantiti"];
const COST_NAMES: &[&str] = &["cost", "unit cost", "purchase cost", "cost price", "kos", "kos seunit"];

#[derive(Debug, Clone, Copy, PartialEq)]
enum CsvProblem {
    NoSku,
    BadQty,
    BadCost,
    NotFound,
    NotTracked,
    Ambiguous,
}

impl CsvProblem {
    fn text(self, ctx: &Ctx) -> &'static str {
        match self {
            CsvProblem::NoSku => ctx.t("No SKU or barcode."),
            CsvProblem::BadQty => ctx.t("The quantity must be a number greater than zero."),
            CsvProblem::BadCost => ctx.t("The cost isn't a valid amount."),
            CsvProblem::NotFound => ctx.t("No item has this SKU or barcode."),
            CsvProblem::NotTracked => ctx.t("This item doesn't track stock."),
            CsvProblem::Ambiguous => ctx.t("More than one item has this SKU or barcode."),
        }
    }
}

/// A usable CSV line (not matched to an item yet).
#[derive(Debug, Clone, PartialEq)]
struct CsvRow {
    line: usize,
    text: String,
    code: String,
    qty: f64,
    cost: Option<i64>,
}

/// A line that can't be imported, with its line number in the text.
#[derive(Debug, Clone, PartialEq)]
struct CsvSkip {
    line: usize,
    text: String,
    problem: CsvProblem,
}

#[derive(Debug, Default, PartialEq)]
struct CsvParsed {
    rows: Vec<CsvRow>,
    skipped: Vec<CsvSkip>,
    header: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum CsvError {
    Empty,
    TooLarge,
    TooManyRows,
}

impl CsvError {
    fn text(self, ctx: &Ctx) -> &'static str {
        match self {
            CsvError::Empty => ctx.t("Choose a CSV file or paste CSV text."),
            CsvError::TooLarge => ctx.t("The CSV text is too large (at most 1 MB)."),
            CsvError::TooManyRows => ctx.t("The CSV text has too many lines (at most 5,000)."),
        }
    }
}

/// Splits one CSV record on `delim`, honouring double quotes ("a, b" and "" for a quote). Fields are trimmed.
fn csv_fields(line: &str, delim: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    cur.push('"');
                    chars.next();
                } else {
                    quoted = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' && cur.trim().is_empty() {
            cur.clear();
            quoted = true;
        } else if c == delim {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out.into_iter().map(|s| s.trim().to_string()).collect()
}

/// Tab when the line has tabs (pasted spreadsheet cells), semicolon when it has semicolons but no commas, else comma.
fn csv_delimiter(line: &str) -> char {
    if line.contains('\t') {
        '\t'
    } else if line.contains(';') && !line.contains(',') {
        ';'
    } else {
        ','
    }
}

/// Cost cell: "4.50", "RM4.50", "RM 4.50", "$4". Negative costs are invalid.
fn parse_cost_cell(s: &str, decimals: u32) -> Option<i64> {
    let t = s.trim().trim_start_matches(|c: char| c.is_alphabetic() || c == '$' || c.is_whitespace());
    money::parse_money(t, decimals).filter(|v| *v >= 0)
}

fn shorten(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() > 120 {
        format!("{}…", s.chars().take(120).collect::<String>())
    } else {
        s.to_string()
    }
}

/// Parses import text into usable rows and skipped lines (line numbers count every line, blank ones too).
fn parse_import_csv(text: &str, decimals: u32) -> Result<CsvParsed, CsvError> {
    if text.len() > IMPORT_MAX_BYTES {
        return Err(CsvError::TooLarge);
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<(usize, &str)> =
        text.lines().enumerate().map(|(i, l)| (i + 1, l.trim_end_matches('\r'))).filter(|(_, l)| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return Err(CsvError::Empty);
    }
    if lines.len() > IMPORT_MAX_ROWS + 1 {
        return Err(CsvError::TooManyRows);
    }
    let delim = csv_delimiter(lines[0].1);
    let mut out = CsvParsed::default();
    let (mut sku_i, mut qty_i, mut cost_i) = (0usize, 1usize, Some(2usize));
    let first: Vec<String> = csv_fields(lines[0].1, delim).into_iter().map(|c| c.to_lowercase()).collect();
    let find = |names: &[&str]| first.iter().position(|c| names.contains(&c.as_str()));
    if find(SKU_NAMES).is_some() || find(QTY_NAMES).is_some() {
        out.header = true;
        sku_i = find(SKU_NAMES).unwrap_or(0);
        qty_i = find(QTY_NAMES).unwrap_or(1);
        cost_i = find(COST_NAMES);
    }
    for &(no, raw) in &lines[usize::from(out.header)..] {
        let f = csv_fields(raw, delim);
        if f.iter().all(|c| c.is_empty()) {
            continue;
        }
        let skip = |problem| CsvSkip { line: no, text: shorten(raw), problem };
        let code = f.get(sku_i).cloned().unwrap_or_default();
        if code.is_empty() {
            out.skipped.push(skip(CsvProblem::NoSku));
            continue;
        }
        let Some(qty) = f.get(qty_i).and_then(|q| parse_qty(q)).filter(|q| *q > 0.0 && *q <= MAX_QTY) else {
            out.skipped.push(skip(CsvProblem::BadQty));
            continue;
        };
        let cost = match cost_i.and_then(|i| f.get(i)).filter(|c| !c.is_empty()) {
            None => None,
            Some(c) => match parse_cost_cell(c, decimals) {
                Some(v) => Some(v),
                None => {
                    out.skipped.push(skip(CsvProblem::BadCost));
                    continue;
                }
            },
        };
        out.rows.push(CsvRow { line: no, text: shorten(raw), code, qty, cost });
    }
    Ok(out)
}

/// Finds variants by SKU (exact, then ignoring case) or barcode.
#[derive(Default)]
struct VariantMatcher {
    sku: HashMap<String, Vec<(i64, bool)>>,
    sku_ci: HashMap<String, Vec<(i64, bool)>>,
    barcode: HashMap<String, Vec<(i64, bool)>>,
}

impl VariantMatcher {
    /// From (variant id, sku, barcode, tracks stock).
    fn new(rows: Vec<(i64, String, String, bool)>) -> Self {
        let mut m = VariantMatcher::default();
        for (id, sku, barcode, track) in rows {
            let (sku, barcode) = (sku.trim().to_string(), barcode.trim().to_string());
            if !sku.is_empty() {
                m.sku_ci.entry(sku.to_lowercase()).or_default().push((id, track));
                m.sku.entry(sku).or_default().push((id, track));
            }
            if !barcode.is_empty() {
                m.barcode.entry(barcode).or_default().push((id, track));
            }
        }
        m
    }

    fn find(&self, code: &str) -> Result<i64, CsvProblem> {
        let pick = |v: &Vec<(i64, bool)>| -> Result<i64, CsvProblem> {
            let mut ids = v.clone();
            ids.sort_unstable();
            ids.dedup();
            match ids.as_slice() {
                [(id, true)] => Ok(*id),
                [(_, false)] => Err(CsvProblem::NotTracked),
                _ => Err(CsvProblem::Ambiguous),
            }
        };
        let code = code.trim();
        if let Some(v) = self.sku.get(code) {
            return pick(v);
        }
        if let Some(v) = self.sku_ci.get(&code.to_lowercase()) {
            return pick(v);
        }
        if let Some(v) = self.barcode.get(code) {
            return pick(v);
        }
        Err(CsvProblem::NotFound)
    }
}

/// One item to add: the CSV lines it came from, added together.
#[derive(Debug, Clone, PartialEq)]
struct PlanRow {
    lines: Vec<usize>,
    variant_id: i64,
    qty: f64,
    /// Last cost given for the item, if any.
    cost: Option<i64>,
}

#[derive(Debug, Default, PartialEq)]
struct ImportPlan {
    rows: Vec<PlanRow>,
    skipped: Vec<CsvSkip>,
}

fn plan_import(parsed: CsvParsed, m: &VariantMatcher) -> ImportPlan {
    let mut rows: Vec<PlanRow> = Vec::new();
    let mut at: HashMap<i64, usize> = HashMap::new();
    let mut skipped = parsed.skipped;
    for r in parsed.rows {
        match m.find(&r.code) {
            Ok(vid) => match at.get(&vid) {
                Some(&i) => {
                    let p = &mut rows[i];
                    p.lines.push(r.line);
                    p.qty += r.qty;
                    if r.cost.is_some() {
                        p.cost = r.cost;
                    }
                }
                None => {
                    at.insert(vid, rows.len());
                    rows.push(PlanRow { lines: vec![r.line], variant_id: vid, qty: r.qty, cost: r.cost });
                }
            },
            Err(problem) => skipped.push(CsvSkip { line: r.line, text: r.text, problem }),
        }
    }
    skipped.sort_by_key(|s| s.line);
    ImportPlan { rows, skipped }
}

async fn variant_matcher(db: &SqlitePool, biz: i64) -> anyhow::Result<VariantMatcher> {
    let rows: Vec<(i64, String, String, bool)> = sqlx::query_as(
        "SELECT v.id, v.sku, v.barcode, i.track_stock FROM variants v JOIN items i ON i.id = v.item_id \
         WHERE v.business_id = ?1 AND i.business_id = ?1 AND i.deleted = 0",
    )
    .bind(biz)
    .fetch_all(db)
    .await?;
    Ok(VariantMatcher::new(rows))
}

/// 64-bit FNV-1a, to tell whether the text changed between preview and confirm.
fn fnv(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

struct ImportInput {
    text: String,
    step: String,
    checksum: String,
}

/// Reads the import form (multipart: `file`, `csv`, `step`, `checksum`). A chosen file wins over pasted text.
async fn read_import_input(ctx: &Ctx, mut mp: Multipart) -> AppResult<ImportInput> {
    let unreadable = || bad(ctx.t("The upload couldn't be read. Try again."));
    let (mut text, mut file, mut step, mut checksum) = (String::new(), None::<String>, String::new(), String::new());
    while let Some(field) = mp.next_field().await.map_err(|_| unreadable())? {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "csv" => text = field.text().await.map_err(|_| unreadable())?,
            "file" => {
                let bytes = field.bytes().await.map_err(|_| unreadable())?;
                if !bytes.is_empty() {
                    file = Some(String::from_utf8_lossy(&bytes).into_owned());
                }
            }
            "step" => step = field.text().await.map_err(|_| unreadable())?,
            "checksum" => checksum = field.text().await.map_err(|_| unreadable())?,
            _ => {}
        }
    }
    let text = match file {
        Some(f) if !f.trim().is_empty() => f,
        _ => text,
    };
    Ok(ImportInput { text: text.replace("\r\n", "\n").replace('\r', "\n"), step, checksum })
}

#[derive(Clone, Copy, PartialEq)]
enum ImportKind {
    Po,
    Transfer,
}

/// The document lines are imported into.
struct ImportDoc {
    kind: ImportKind,
    /// "PO1001" / "TO1002"
    label: String,
    back: String,
    action: String,
    nav: &'static str,
    /// variant -> (quantity, unit cost) already on the document
    existing: HashMap<i64, (f64, i64)>,
    /// Transfers: the source store, for the stock column.
    stock_store: Option<i64>,
}

fn import_title(ctx: &Ctx, doc: &ImportDoc) -> String {
    ctx.tf("Import lines into {}", &[&doc.label])
}

fn import_form_page(ctx: &Ctx, doc: &ImportDoc, err: Option<&str>, text: &str) -> Html<String> {
    let sample = match doc.kind {
        ImportKind::Po => "SKU,Quantity,Cost\nCOF-250,24,18.50\nTEA-100,12",
        ImportKind::Transfer => "SKU,Quantity\nCOF-250,6\nTEA-100,4",
    };
    let body = html! {
        div.toolbar { a.btn href=(doc.back) { "← " (doc.label) } }
        @if let Some(e) = err { p.alert { (e) } }
        div.card {
            p { (ctx.t("Add items from a CSV file or from text you paste, one item per line:")) }
            pre { code { (sample) } }
            ul.muted {
                li { (ctx.t("Columns: SKU (or barcode), quantity and, optionally, unit cost. The header line is optional.")) }
                @if doc.kind == ImportKind::Po {
                    li { (ctx.t("Lines without a cost use the item's current cost.")) }
                } @else {
                    li { (ctx.t("Transfers don't use a cost column; it is ignored.")) }
                }
                li { (ctx.t("Items already on the order get the imported quantity added to their line.")) }
                li { (ctx.t("You can also copy the columns from a spreadsheet and paste them here.")) }
                li { (ctx.t("You'll see a preview before anything is added.")) }
            }
        }
        form.stack method="post" action=(doc.action) enctype="multipart/form-data" {
            label.field {
                span { (ctx.t("CSV file")) }
                input type="file" name="file" accept=".csv,.txt,text/csv,text/plain";
            }
            label.field {
                span { (ctx.t("Or paste CSV text")) }
                textarea name="csv" rows="10" spellcheck="false" placeholder="SKU,Quantity" { "\n" (text) }
            }
            div.form-actions {
                button.btn.primary type="submit" name="step" value="preview" { (ctx.t("Preview")) }
                a.btn href=(doc.back) { (ctx.t("Cancel")) }
            }
        }
    };
    ui::page(ctx, &import_title(ctx, doc), doc.nav, body)
}

fn import_preview_page(
    ctx: &Ctx,
    doc: &ImportDoc,
    plan: &ImportPlan,
    picks: &HashMap<i64, VariantPick>,
    stock: &HashMap<i64, String>,
    text: &str,
    notice: Option<&str>,
) -> Html<String> {
    let is_po = doc.kind == ImportKind::Po;
    let unit_cost = |r: &PlanRow| -> i64 {
        r.cost
            .or_else(|| doc.existing.get(&r.variant_id).map(|e| e.1))
            .unwrap_or_else(|| picks.get(&r.variant_id).map(|p| p.cost).unwrap_or(0))
    };
    let amount: i64 = plan.rows.iter().map(|r| money::round(r.qty * unit_cost(r) as f64)).sum();
    let body = html! {
        div.toolbar { a.btn href=(doc.back) { "← " (doc.label) } }
        @if let Some(n) = notice { p.notice { (n) } }
        div.kpis {
            div.kpi { div.label { (ctx.t("Items to add")) } div.value { (plan.rows.len()) } }
            div.kpi { div.label { (ctx.t("Lines skipped")) } div.value { (plan.skipped.len()) } }
            @if is_po { div.kpi { div.label { (ctx.t("Amount added")) } div.value { (ctx.money(amount)) } } }
        }
        @if !plan.skipped.is_empty() {
            div.card {
                h2 { (ctx.t("Lines that can't be added")) }
                p.muted { (ctx.t("These lines are skipped. Correct them in the text below and preview again, or add the other items without them.")) }
                div.table-wrap {
                    table.data {
                        thead { tr { th.num { (ctx.t("Line")) } th { (ctx.t("Text")) } th { (ctx.t("Problem")) } } }
                        tbody {
                            @for s in &plan.skipped {
                                tr { td.num { (s.line) } td { code { (s.text) } } td { (s.problem.text(ctx)) } }
                            }
                        }
                    }
                }
            }
        }
        @if plan.rows.is_empty() {
            p.alert { (ctx.t("None of the lines match an item that tracks stock, so there is nothing to add.")) }
        } @else {
            div.card {
                h2 { (ctx.t("Items to add")) }
                div.table-wrap {
                    table.data {
                        thead { tr {
                            th { (ctx.t("Line")) } th { (ctx.t("Item")) } th.num { (ctx.t("Quantity")) }
                            @if is_po { th.num { (ctx.t("Unit cost")) } } @else { th.num { (ctx.t("Source stock")) } }
                            th.num { (ctx.t("On the order now")) } th.num { (ctx.t("After import")) }
                        } }
                        tbody {
                            @for r in &plan.rows {
                                @let now = doc.existing.get(&r.variant_id).map(|e| e.0);
                                tr {
                                    td { (r.lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join(", ")) }
                                    td { (picks.get(&r.variant_id).map(|p| p.label()).unwrap_or_default()) }
                                    td.num { (fmt_qty(r.qty)) }
                                    @if is_po {
                                        td.num { (ctx.money(unit_cost(r))) }
                                    } @else {
                                        td.num { (stock_in(stock, r.variant_id, doc.stock_store)) }
                                    }
                                    td.num { @if let Some(q) = now { (fmt_qty(q)) } @else { span.muted { "—" } } }
                                    td.num { (fmt_qty(now.unwrap_or(0.0) + r.qty)) }
                                }
                            }
                        }
                    }
                }
            }
        }
        form.stack method="post" action=(doc.action) enctype="multipart/form-data" {
            input type="hidden" name="checksum" value=(fnv(text.trim()));
            label.field {
                span { (ctx.t("CSV text")) }
                textarea name="csv" rows="8" spellcheck="false" { "\n" (text) }
            }
            div.form-actions {
                @if !plan.rows.is_empty() {
                    button.btn.primary type="submit" name="step" value="confirm" { (ctx.tf("Add items ({})", &[&plan.rows.len()])) }
                }
                button.btn type="submit" name="step" value="preview" { (ctx.t("Preview again")) }
                a.btn href=(doc.back) { (ctx.t("Cancel")) }
            }
        }
    };
    ui::page(ctx, &import_title(ctx, doc), doc.nav, body)
}

/// Parses and matches the text. The inner `Err` is a message for the form page.
async fn prepare_import(ctx: &Ctx, st: &AppState, text: &str) -> AppResult<Result<ImportPlan, &'static str>> {
    let parsed = match parse_import_csv(text, ctx.decimals()) {
        Ok(p) => p,
        Err(e) => return Ok(Err(e.text(ctx))),
    };
    let m = variant_matcher(&st.db, ctx.business_id).await?;
    Ok(Ok(plan_import(parsed, &m)))
}

async fn po_import_doc(ctx: &Ctx, st: &AppState, id: i64) -> AppResult<ImportDoc> {
    let po = load_po(&st.db, ctx.business_id, id).await?;
    if po.status != "draft" && po.status != "pending" {
        return Err(bad(ctx.t("Lines can only be imported into draft or pending purchase orders.")));
    }
    let rows: Vec<(i64, f64, i64)> =
        sqlx::query_as("SELECT variant_id, quantity, cost FROM purchase_order_lines WHERE po_id = ? ORDER BY id")
            .bind(id)
            .fetch_all(&st.db)
            .await?;
    let mut existing = HashMap::new();
    for (v, q, c) in rows {
        existing.entry(v).or_insert((q, c));
    }
    Ok(ImportDoc {
        kind: ImportKind::Po,
        label: format!("PO{}", po.number),
        back: format!("/inventory/purchase-orders/{id}"),
        action: format!("/inventory/purchase-orders/{id}/import"),
        nav: "/inventory/purchase-orders",
        existing,
        stock_store: None,
    })
}

async fn po_import_page(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let doc = po_import_doc(&ctx, &st, id).await?;
    Ok(import_form_page(&ctx, &doc, None, ""))
}

async fn po_import_submit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, mp: Multipart) -> AppResult<Response> {
    ctx.require("inventory")?;
    let doc = po_import_doc(&ctx, &st, id).await?;
    let input = read_import_input(&ctx, mp).await?;
    let plan = match prepare_import(&ctx, &st, &input.text).await? {
        Ok(p) => p,
        Err(msg) => return Ok(import_form_page(&ctx, &doc, Some(msg), &input.text).into_response()),
    };
    let (_, picks) = picks_map(&st.db, ctx.business_id).await?;
    let confirmed = input.step == "confirm" && input.checksum == fnv(input.text.trim());
    if confirmed && !plan.rows.is_empty() {
        let mut tx = st.db.begin().await?;
        let ok: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM purchase_orders WHERE id = ?1 AND business_id = ?2 AND status IN ('draft', 'pending') \
               AND NOT EXISTS (SELECT 1 FROM purchase_order_lines WHERE po_id = ?1 AND received > 0)",
        )
        .bind(id)
        .bind(ctx.business_id)
        .fetch_optional(&mut *tx)
        .await?;
        if ok.is_none() {
            return Err(bad(ctx.t("Lines can only be imported into draft or pending purchase orders.")));
        }
        for r in &plan.rows {
            let cur: Option<(i64, f64)> =
                sqlx::query_as("SELECT id, quantity FROM purchase_order_lines WHERE po_id = ? AND variant_id = ? ORDER BY id LIMIT 1")
                    .bind(id)
                    .bind(r.variant_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            if cur.map(|c| c.1).unwrap_or(0.0) + r.qty > MAX_QTY {
                return Err(bad(ctx.t("That quantity is too large.")));
            }
            match cur {
                Some((lid, _)) => {
                    sqlx::query("UPDATE purchase_order_lines SET quantity = quantity + ?, cost = COALESCE(?, cost) WHERE id = ? AND po_id = ?")
                        .bind(r.qty)
                        .bind(r.cost)
                        .bind(lid)
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                }
                None => {
                    let cost = r.cost.unwrap_or_else(|| picks.get(&r.variant_id).map(|p| p.cost).unwrap_or(0));
                    insert_po_lines(&mut tx, id, &[(r.variant_id, r.qty, cost)]).await?;
                }
            }
        }
        tx.commit().await?;
        return Ok(Redirect::to(&format!(
            "/inventory/purchase-orders/{id}?imported={}&skipped={}",
            plan.rows.len(),
            plan.skipped.len()
        ))
        .into_response());
    }
    let notice = (input.step == "confirm" && !confirmed)
        .then(|| ctx.t("The CSV text changed after the preview. Check this preview, then add the items."));
    Ok(import_preview_page(&ctx, &doc, &plan, &picks, &HashMap::new(), &input.text, notice).into_response())
}

async fn to_import_doc(ctx: &Ctx, st: &AppState, id: i64) -> AppResult<ImportDoc> {
    let t = load_transfer(&st.db, ctx.business_id, id).await?;
    if t.status != "draft" {
        return Err(bad(ctx.t("Lines can only be imported into draft transfer orders.")));
    }
    let rows: Vec<(i64, f64)> =
        sqlx::query_as("SELECT variant_id, quantity FROM transfer_order_lines WHERE transfer_id = ? ORDER BY id")
            .bind(id)
            .fetch_all(&st.db)
            .await?;
    let mut existing = HashMap::new();
    for (v, q) in rows {
        existing.entry(v).or_insert((q, 0));
    }
    Ok(ImportDoc {
        kind: ImportKind::Transfer,
        label: format!("TO{}", t.number),
        back: format!("/inventory/transfers/{id}"),
        action: format!("/inventory/transfers/{id}/import"),
        nav: "/inventory/transfers",
        existing,
        stock_store: Some(t.from_store_id),
    })
}

async fn to_import_page(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let doc = to_import_doc(&ctx, &st, id).await?;
    Ok(import_form_page(&ctx, &doc, None, ""))
}

async fn to_import_submit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, mp: Multipart) -> AppResult<Response> {
    ctx.require("inventory")?;
    let doc = to_import_doc(&ctx, &st, id).await?;
    let input = read_import_input(&ctx, mp).await?;
    let plan = match prepare_import(&ctx, &st, &input.text).await? {
        Ok(p) => p,
        Err(msg) => return Ok(import_form_page(&ctx, &doc, Some(msg), &input.text).into_response()),
    };
    let (_, picks) = picks_map(&st.db, ctx.business_id).await?;
    let confirmed = input.step == "confirm" && input.checksum == fnv(input.text.trim());
    if confirmed && !plan.rows.is_empty() {
        let mut tx = st.db.begin().await?;
        let ok: Option<i64> = sqlx::query_scalar("SELECT id FROM transfer_orders WHERE id = ? AND business_id = ? AND status = 'draft'")
            .bind(id)
            .bind(ctx.business_id)
            .fetch_optional(&mut *tx)
            .await?;
        if ok.is_none() {
            return Err(bad(ctx.t("Lines can only be imported into draft transfer orders.")));
        }
        for r in &plan.rows {
            let cur: Option<(i64, f64)> = sqlx::query_as(
                "SELECT id, quantity FROM transfer_order_lines WHERE transfer_id = ? AND variant_id = ? ORDER BY id LIMIT 1",
            )
            .bind(id)
            .bind(r.variant_id)
            .fetch_optional(&mut *tx)
            .await?;
            if cur.map(|c| c.1).unwrap_or(0.0) + r.qty > MAX_QTY {
                return Err(bad(ctx.t("That quantity is too large.")));
            }
            match cur {
                Some((lid, _)) => {
                    sqlx::query("UPDATE transfer_order_lines SET quantity = quantity + ? WHERE id = ? AND transfer_id = ?")
                        .bind(r.qty)
                        .bind(lid)
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                }
                None => insert_transfer_lines(&mut tx, id, &[(r.variant_id, r.qty)]).await?,
            }
        }
        tx.commit().await?;
        return Ok(Redirect::to(&format!("/inventory/transfers/{id}?imported={}&skipped={}", plan.rows.len(), plan.skipped.len()))
            .into_response());
    }
    let stock = stock_attr_map(&st.db, ctx.business_id).await?;
    let notice = (input.step == "confirm" && !confirmed)
        .then(|| ctx.t("The CSV text changed after the preview. Check this preview, then add the items."));
    Ok(import_preview_page(&ctx, &doc, &plan, &picks, &stock, &input.text, notice).into_response())
}

// =====================================================================================================
// Transfer orders
// =====================================================================================================

const TO_STATUSES: &[(&str, &str)] = &[("draft", "Draft"), ("in_transit", "In transit"), ("received", "Received")];

fn to_badge(ctx: &Ctx, s: &str) -> Markup {
    let class = match s {
        "in_transit" => "accent",
        "received" => "ok",
        _ => "",
    };
    badge(&tlabel(ctx, s, TO_STATUSES), class)
}

#[derive(sqlx::FromRow)]
struct Transfer {
    id: i64,
    number: i64,
    from_store_id: i64,
    to_store_id: i64,
    status: String,
    notes: String,
    created_at: i64,
    received_at: Option<i64>,
    from_store: String,
    to_store: String,
    creator: Option<String>,
}

#[derive(sqlx::FromRow)]
struct TransferLine {
    variant_id: i64,
    quantity: f64,
    from_stock: f64,
    to_stock: f64,
    #[sqlx(flatten)]
    v: VInfo,
}

async fn load_transfer(db: &SqlitePool, biz: i64, id: i64) -> AppResult<Transfer> {
    sqlx::query_as::<_, Transfer>(
        "SELECT t.id, t.number, t.from_store_id, t.to_store_id, t.status, t.notes, t.created_at, t.received_at, \
                fs.name AS from_store, ts.name AS to_store, e.name AS creator \
         FROM transfer_orders t JOIN stores fs ON fs.id = t.from_store_id JOIN stores ts ON ts.id = t.to_store_id \
         LEFT JOIN employees e ON e.id = t.created_by \
         WHERE t.id = ? AND t.business_id = ?",
    )
    .bind(id)
    .bind(biz)
    .fetch_optional(db)
    .await?
    .ok_or(AppError::NotFound)
}

async fn transfer_lines(conn: &mut SqliteConnection, t: &Transfer) -> anyhow::Result<Vec<TransferLine>> {
    Ok(sqlx::query_as::<_, TransferLine>(
        "SELECT l.variant_id, l.quantity, i.name AS item_name, v.opt1, v.opt2, v.opt3, v.sku, \
                COALESCE((SELECT in_stock FROM variant_stores WHERE variant_id = l.variant_id AND store_id = ?2), 0.0) AS from_stock, \
                COALESCE((SELECT in_stock FROM variant_stores WHERE variant_id = l.variant_id AND store_id = ?3), 0.0) AS to_stock \
         FROM transfer_order_lines l JOIN variants v ON v.id = l.variant_id JOIN items i ON i.id = v.item_id \
         WHERE l.transfer_id = ?1 ORDER BY l.id",
    )
    .bind(t.id)
    .bind(t.from_store_id)
    .bind(t.to_store_id)
    .fetch_all(&mut *conn)
    .await?)
}

#[derive(sqlx::FromRow)]
struct TransferListRow {
    id: i64,
    number: i64,
    status: String,
    created_at: i64,
    from_store: String,
    to_store: String,
    lines: i64,
    qty: f64,
}

async fn to_list(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ListQ>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let status = pick_str(&q.status, TO_STATUSES);
    let from = opt_id(&q.from);
    let to = opt_id(&q.to);
    let page = q.page();
    let mut rows: Vec<TransferListRow> = sqlx::query_as(
        "SELECT t.id, t.number, t.status, t.created_at, fs.name AS from_store, ts.name AS to_store, \
                (SELECT COUNT(*) FROM transfer_order_lines WHERE transfer_id = t.id) AS lines, \
                (SELECT TOTAL(quantity) FROM transfer_order_lines WHERE transfer_id = t.id) AS qty \
         FROM transfer_orders t JOIN stores fs ON fs.id = t.from_store_id JOIN stores ts ON ts.id = t.to_store_id \
         WHERE t.business_id = ?1 AND (?2 IS NULL OR t.status = ?2) AND (?3 IS NULL OR t.from_store_id = ?3) \
           AND (?4 IS NULL OR t.to_store_id = ?4) \
         ORDER BY t.id DESC LIMIT ?5 OFFSET ?6",
    )
    .bind(biz)
    .bind(status)
    .bind(from)
    .bind(to)
    .bind(PAGE + 1)
    .bind(page * PAGE)
    .fetch_all(&st.db)
    .await?;
    let has_more = rows.len() as i64 > PAGE;
    rows.truncate(PAGE as usize);
    let stores = db::stores(&st.db, biz).await?;
    let filtered = status.is_some() || from.is_some() || to.is_some();
    let base = format!(
        "/inventory/transfers{}",
        qs(&[("status", status.unwrap_or("").to_string()), ("from", opt_s(from)), ("to", opt_s(to))])
    );
    let body = html! {
        div.toolbar {
            form.filters method="get" action="/inventory/transfers" {
                label { span { (ctx.t("Status")) }
                    select name="status" {
                        option value="" { (ctx.t("All statuses")) }
                        @for (k, l) in TO_STATUSES { option value=(k) selected[status == Some(*k)] { (ctx.t(l)) } }
                    }
                }
                label { span { (ctx.t("Source store")) } select name="from" { (ui::store_options(&stores, from, Some(ctx.t("All stores")))) } }
                label { span { (ctx.t("Destination store")) } select name="to" { (ui::store_options(&stores, to, Some(ctx.t("All stores")))) } }
                button.btn type="submit" { (ctx.t("Apply")) }
            }
            span.spacer {}
            a.btn.primary href="/inventory/transfers/new" { (ctx.t("+ Add transfer order")) }
        }
        @if stores.len() < 2 {
            p.notice {
                (ctx.t("Transfers move stock between stores. Add a second store to use them:"))
                " " a href="/settings/stores" { (ctx.t("Settings → Stores")) }
            }
        }
        @if rows.is_empty() {
            @if filtered {
                (ui::empty(ctx.t("No transfer orders match these filters."), None))
            } @else {
                (ui::empty(ctx.t("No transfer orders yet."), Some((ctx.t("+ Add transfer order"), "/inventory/transfers/new"))))
            }
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Transfer order #")) } th { (ctx.t("Date")) } th { (ctx.t("Source store")) }
                        th { (ctx.t("Destination store")) } th { (ctx.t("Status")) } th.num { (ctx.t("Items")) } th.num { (ctx.t("Quantity")) }
                    } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { a href=(format!("/inventory/transfers/{}", r.id)) { "TO" (r.number) } }
                                td { (ctx.date(r.created_at)) }
                                td { (r.from_store) }
                                td { (r.to_store) }
                                td { (to_badge(&ctx, &r.status)) }
                                td.num { (r.lines) }
                                td.num { (fmt_qty(r.qty)) }
                            }
                        }
                    }
                }
            }
        }
        (ui::pager(&base, page, has_more))
    };
    Ok(ui::page(&ctx, ctx.t("Transfer orders"), "/inventory/transfers", body))
}

#[derive(Deserialize)]
struct TransferForm {
    #[serde(default)]
    from_store_id: String,
    #[serde(default)]
    to_store_id: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    variant_id: Vec<String>,
    #[serde(default)]
    qty: Vec<String>,
    #[serde(default)]
    action: String,
}

async fn to_form_page(ctx: &Ctx, st: &AppState, t: Option<&Transfer>, lines: &[TransferLine]) -> AppResult<Html<String>> {
    let biz = ctx.business_id;
    let stores = db::stores(&st.db, biz).await?;
    let (picks, _) = picks_map(&st.db, biz).await?;
    let smap = stock_attr_map(&st.db, biz).await?;
    let from = t.map(|t| t.from_store_id).or_else(|| stores.first().map(|s| s.0));
    let to = t.map(|t| t.to_store_id).or_else(|| stores.iter().map(|s| s.0).find(|s| Some(*s) != from));
    let action = t.map(|t| format!("/inventory/transfers/{}/edit", t.id)).unwrap_or_else(|| "/inventory/transfers".into());
    let cancel = t.map(|t| format!("/inventory/transfers/{}", t.id)).unwrap_or_else(|| "/inventory/transfers".into());
    let title = t
        .map(|t| ctx.tf("Edit transfer order {}", &[&format!("TO{}", t.number)]))
        .unwrap_or_else(|| ctx.t("New transfer order").to_string());
    let row = |l: Option<&TransferLine>| -> Markup {
        html! {
            tr {
                td { (variant_select(ctx, &picks, l.map(|l| l.variant_id), Some(&smap))) }
                td.num { span data-src-stock { @if let Some(l) = l { (stock_in(&smap, l.variant_id, from)) } } }
                td { input type="number" name="qty" step="any" min="0" value=[l.map(|l| fmt_qty(l.quantity))] placeholder="0"; }
                td { button.btn.small.danger type="button" data-remove-line title=(ctx.t("Remove line")) { "✕" } }
            }
        }
    };
    let mut rows: Vec<Markup> = lines.iter().map(|l| row(Some(l))).collect();
    if rows.is_empty() {
        rows.push(row(None));
    }
    let body = html! {
        @if stores.len() < 2 {
            p.notice {
                (ctx.t("You need at least two stores to transfer stock. Add one in"))
                " " a href="/settings/stores" { (ctx.t("Settings → Stores")) }
            }
        }
        (no_items_notice(ctx, &picks, false))
        div.card {
            form.stack method="post" action=(action) {
                div.grid2 {
                    label.field { span { (ctx.t("Source store")) }
                        select name="from_store_id" required data-stock-store { (ui::store_options(&stores, from, None)) }
                    }
                    label.field { span { (ctx.t("Destination store")) }
                        select name="to_store_id" required { (ui::store_options(&stores, to, None)) }
                    }
                }
                label.field { span { (ctx.t("Notes")) } textarea name="notes" rows="2" maxlength="2000" { (t.map(|t| t.notes.as_str()).unwrap_or("")) } }
                h2 { (ctx.t("Items")) }
                @if t.is_none() {
                    p.muted { (ctx.t("To add many items at once, save a draft, then use Import CSV on the order's page.")) }
                }
                (line_editor(ctx, &[ctx.t("Item"), ctx.t("Source stock"), ctx.t("Quantity")], rows, row(None)))
                div.form-actions {
                    button.btn type="submit" name="action" value="draft" { (ctx.t("Save draft")) }
                    button.btn.primary type="submit" name="action" value="send" { (ctx.t("Save and send")) }
                    a.btn href=(cancel) { (ctx.t("Cancel")) }
                }
            }
        }
        (line_script())
    };
    Ok(ui::page(ctx, &title, "/inventory/transfers", body))
}

struct TransferValid {
    from: i64,
    to: i64,
    notes: String,
    lines: Vec<(i64, f64)>,
}

/// `allow_empty`: drafts may be saved without lines (to import them from CSV afterwards).
async fn validate_transfer(ctx: &Ctx, st: &AppState, f: &TransferForm, allow_empty: bool) -> AppResult<TransferValid> {
    let biz = ctx.business_id;
    let from = require_store(&st.db, biz, &f.from_store_id, ctx.t("Choose the source store.")).await?;
    let to = require_store(&st.db, biz, &f.to_store_id, ctx.t("Choose the destination store.")).await?;
    if from == to {
        return Err(bad(ctx.t("The source and destination stores must be different.")));
    }
    if f.notes.len() > 2000 {
        return Err(bad(ctx.t("The notes are too long.")));
    }
    let (_, map) = picks_map(&st.db, biz).await?;
    let lines: Vec<(i64, f64)> = parse_lines(ctx, &f.variant_id, &f.qty, &[], &map, QtyRule::Positive)?
        .into_iter()
        .map(|l| (l.variant_id, l.qty))
        .collect();
    if !allow_empty {
        need_lines(ctx, &lines)?;
    }
    Ok(TransferValid { from, to, notes: f.notes.trim().to_string(), lines })
}

async fn insert_transfer_lines(conn: &mut SqliteConnection, id: i64, lines: &[(i64, f64)]) -> anyhow::Result<()> {
    for (vid, qty) in lines {
        sqlx::query("INSERT INTO transfer_order_lines (transfer_id, variant_id, quantity) VALUES (?,?,?)")
            .bind(id)
            .bind(vid)
            .bind(qty)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Moves a transfer from `expected` status to `next`, applying the stock side of that step.
async fn transfer_step(ctx: &Ctx, st: &AppState, id: i64, send: bool) -> AppResult<()> {
    let biz = ctx.business_id;
    let t = load_transfer(&st.db, biz, id).await?;
    let (expected, next, reason, store, sign) = if send {
        ("draft", "in_transit", "transfer_out", t.from_store_id, -1.0)
    } else {
        ("in_transit", "received", "transfer_in", t.to_store_id, 1.0)
    };
    let mut tx = st.db.begin().await?;
    let now = timeutil::now();
    let res = sqlx::query(
        "UPDATE transfer_orders SET status = ?, received_at = CASE WHEN ? = 'received' THEN ? ELSE received_at END \
         WHERE id = ? AND business_id = ? AND status = ?",
    )
    .bind(next)
    .bind(next)
    .bind(now)
    .bind(id)
    .bind(biz)
    .bind(expected)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() != 1 {
        return Err(bad(if send {
            ctx.t("Only draft transfer orders can be sent.")
        } else {
            ctx.t("Only transfer orders in transit can be received.")
        }));
    }
    let lines: Vec<(i64, f64)> =
        sqlx::query_as("SELECT variant_id, quantity FROM transfer_order_lines WHERE transfer_id = ? ORDER BY id")
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
    if lines.is_empty() {
        return Err(bad(ctx.t("This transfer order has no items.")));
    }
    let mut changes = Vec::new();
    for (vid, qty) in lines {
        let cost = variant_cost(&mut tx, vid).await?;
        let after = stock::apply(
            &mut tx,
            Move {
                business_id: biz,
                store_id: store,
                variant_id: vid,
                employee_id: Some(ctx.employee_id),
                reason,
                ref_kind: "transfer",
                ref_id: Some(id),
                qty: sign * qty,
                cost,
            },
        )
        .await?;
        changes.push(change_json(store, vid, sign * qty, after));
    }
    tx.commit().await?;
    fire_inventory(st, ctx, "transfer", id, format!("TO{}", t.number), if send { "send" } else { "receive" }, changes);
    Ok(())
}

async fn to_new(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    to_form_page(&ctx, &st, None, &[]).await
}

async fn to_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<TransferForm>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let v = validate_transfer(&ctx, &st, &f, f.action != "send").await?;
    let mut tx = st.db.begin().await?;
    let number = db::next_doc_no(&mut *tx, ctx.business_id).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO transfer_orders (business_id, number, from_store_id, to_store_id, status, notes, created_by, created_at) \
         VALUES (?,?,?,?,'draft',?,?,?) RETURNING id",
    )
    .bind(ctx.business_id)
    .bind(number)
    .bind(v.from)
    .bind(v.to)
    .bind(&v.notes)
    .bind(ctx.employee_id)
    .bind(timeutil::now())
    .fetch_one(&mut *tx)
    .await?;
    insert_transfer_lines(&mut tx, id, &v.lines).await?;
    tx.commit().await?;
    if f.action == "send" {
        transfer_step(&ctx, &st, id, true).await?;
    }
    Ok(Redirect::to(&format!("/inventory/transfers/{id}")))
}

async fn to_edit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let t = load_transfer(&st.db, ctx.business_id, id).await?;
    if t.status != "draft" {
        return Err(bad(ctx.t("Only draft transfer orders can be edited.")));
    }
    let mut conn = st.db.acquire().await?;
    let lines = transfer_lines(&mut conn, &t).await?;
    drop(conn);
    to_form_page(&ctx, &st, Some(&t), &lines).await
}

async fn to_update(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<TransferForm>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    load_transfer(&st.db, ctx.business_id, id).await?;
    let v = validate_transfer(&ctx, &st, &f, f.action != "send").await?;
    let mut tx = st.db.begin().await?;
    let res = sqlx::query(
        "UPDATE transfer_orders SET from_store_id = ?, to_store_id = ?, notes = ? WHERE id = ? AND business_id = ? AND status = 'draft'",
    )
    .bind(v.from)
    .bind(v.to)
    .bind(&v.notes)
    .bind(id)
    .bind(ctx.business_id)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() != 1 {
        return Err(bad(ctx.t("Only draft transfer orders can be edited.")));
    }
    sqlx::query("DELETE FROM transfer_order_lines WHERE transfer_id = ?").bind(id).execute(&mut *tx).await?;
    insert_transfer_lines(&mut tx, id, &v.lines).await?;
    tx.commit().await?;
    if f.action == "send" {
        transfer_step(&ctx, &st, id, true).await?;
    }
    Ok(Redirect::to(&format!("/inventory/transfers/{id}")))
}

async fn to_send(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    transfer_step(&ctx, &st, id, true).await?;
    Ok(Redirect::to(&format!("/inventory/transfers/{id}")))
}

async fn to_receive(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    transfer_step(&ctx, &st, id, false).await?;
    Ok(Redirect::to(&format!("/inventory/transfers/{id}")))
}

async fn to_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let t = load_transfer(&st.db, ctx.business_id, id).await?;
    if t.status != "draft" {
        return Err(bad(ctx.t("Only draft transfer orders can be deleted.")));
    }
    sqlx::query("DELETE FROM transfer_orders WHERE id = ? AND business_id = ? AND status = 'draft'")
        .bind(id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/inventory/transfers"))
}

async fn to_detail(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Query(q): Query<DocQ>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let t = load_transfer(&st.db, ctx.business_id, id).await?;
    let mut conn = st.db.acquire().await?;
    let lines = transfer_lines(&mut conn, &t).await?;
    drop(conn);
    let total: f64 = lines.iter().map(|l| l.quantity).sum();
    let base = format!("/inventory/transfers/{id}");
    let body = html! {
        div.toolbar {
            a.btn href="/inventory/transfers" { "← " (ctx.t("Transfer orders")) }
            span.spacer {}
            a.btn href=(format!("{base}/print")) target="_blank" rel="noopener" { (ctx.t("Print")) }
            @if t.status == "draft" {
                a.btn href=(format!("{base}/import")) { (ctx.t("Import CSV")) }
                a.btn href=(format!("{base}/edit")) { (ctx.t("Edit")) }
                (ui::post_button(&format!("{base}/delete"), ctx.t("Delete"), "danger", Some(ctx.t("Delete this draft transfer order?"))))
                (ui::post_button(&format!("{base}/send"), ctx.t("Send"), "primary", Some(ctx.t("Send this transfer? The items are removed from the source store's stock."))))
            }
            @if t.status == "in_transit" {
                (ui::post_button(&format!("{base}/receive"), ctx.t("Receive"), "primary", Some(ctx.t("Receive this transfer? The items are added to the destination store's stock."))))
            }
        }
        (import_notice(&ctx, &q))
        div.card {
            (facts(&[
                (ctx.t("Status"), to_badge(&ctx, &t.status)),
                (ctx.t("Source store"), html! { (t.from_store) }),
                (ctx.t("Destination store"), html! { (t.to_store) }),
                (ctx.t("Created"), html! { (ctx.dt(t.created_at)) }),
                (ctx.t("Created by"), html! { (t.creator.clone().unwrap_or_default()) }),
                (ctx.t("Received"), html! { @if let Some(r) = t.received_at { (ctx.dt(r)) } @else { span.muted { "—" } } }),
            ]))
            @if !t.notes.is_empty() { p { strong { (ctx.t("Notes")) ": " } (t.notes) } }
        }
        @if lines.is_empty() {
            (ui::empty(ctx.t("This transfer order has no items yet. Edit it to add items, or import them from a CSV file."), None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Item")) } th.num { (ctx.t("Quantity")) }
                        th.num { (ctx.t("Source stock now")) } th.num { (ctx.t("Destination stock now")) }
                    } }
                    tbody {
                        @for l in &lines {
                            tr {
                                td { (l.v.label()) }
                                td.num { (fmt_qty(l.quantity)) }
                                td.num { (fmt_qty(l.from_stock)) }
                                td.num { (fmt_qty(l.to_stock)) }
                            }
                        }
                    }
                    tfoot { tr { td { (ctx.t("Total")) } td.num { (fmt_qty(total)) } td {} td {} } }
                }
            }
        }
    };
    Ok(ui::page(&ctx, &ctx.tf("Transfer order {}", &[&format!("TO{}", t.number)]), "/inventory/transfers", body))
}

fn transfer_document(ctx: &Ctx, t: &Transfer, from: &StoreInfo, to: &StoreInfo, lines: &[TransferLine]) -> Markup {
    let total: f64 = lines.iter().map(|l| l.quantity).sum();
    let mut facts: Vec<(&str, String)> = vec![(ctx.t("Created"), ctx.dt(t.created_at))];
    if let Some(c) = t.creator.as_ref().filter(|c| !c.is_empty()) {
        facts.push((ctx.t("Created by"), c.clone()));
    }
    facts.push((ctx.t("Received"), t.received_at.map(|r| ctx.dt(r)).unwrap_or_else(|| "—".into())));
    const SIGN_LINE: &str = "border-bottom:1px solid #1d2330;height:40px;";
    const SIGN_LABEL: &str = "font-size:11px;font-weight:700;text-transform:uppercase;letter-spacing:.04em;color:#667085;margin:4px 0 0;";
    html! {
        div style=(DOC_FONT) {
            (doc_header(ctx, ctx.t("Transfer order"), &format!("TO{}", t.number), &tlabel(ctx, &t.status, TO_STATUSES), None))
            (doc_parties((ctx.t("Source store"), store_block(ctx, from)), (ctx.t("Destination store"), store_block(ctx, to))))
            (doc_facts(&facts))
            table width="100%" cellpadding="0" cellspacing="0" style="border-collapse:collapse;margin:0 0 16px;" {
                thead { tr {
                    th style=(DOC_TH_NUM) { "#" }
                    th style=(DOC_TH) { (ctx.t("Item")) }
                    th style=(DOC_TH) { (ctx.t("SKU")) }
                    th style=(DOC_TH_NUM) { (ctx.t("Quantity")) }
                    th style=(DOC_TH_NUM) { (ctx.t("Checked")) }
                } }
                tbody {
                    @for (i, l) in lines.iter().enumerate() {
                        tr {
                            td style=(DOC_TD_NUM) { (i + 1) }
                            td style=(DOC_TD) { (item_cell(&l.v)) }
                            td style=(DOC_TD) { (l.v.sku) }
                            td style=(DOC_TD_NUM) { (fmt_qty(l.quantity)) }
                            td style=(DOC_TD_NUM) { span style="display:inline-block;width:14px;height:14px;border:1px solid #98a2b3;" {} }
                        }
                    }
                    @if lines.is_empty() {
                        tr { td colspan="5" style=(DOC_TD) { span style=(DOC_MUTED) { (ctx.t("No items yet.")) } } }
                    }
                }
                tfoot { tr {
                    td colspan="3" style=(DOC_TOTAL_LABEL) { (ctx.t("Total")) }
                    td style=(DOC_TOTAL) { (fmt_qty(total)) }
                    td style=(DOC_TOTAL) {}
                } }
            }
            @if !t.notes.trim().is_empty() { (doc_notes(ctx, t.notes.trim())) }
            table width="100%" role="presentation" cellpadding="0" cellspacing="0" style="border-collapse:collapse;margin:32px 0 0;" {
                tr {
                    td style="width:50%;padding:0 16px 0 0;vertical-align:bottom;" {
                        div style=(SIGN_LINE) {}
                        div style=(SIGN_LABEL) { (ctx.t("Sent by (name, signature, date)")) }
                    }
                    td style="width:50%;padding:0 0 0 16px;vertical-align:bottom;" {
                        div style=(SIGN_LINE) {}
                        div style=(SIGN_LABEL) { (ctx.t("Received by (name, signature, date)")) }
                    }
                }
            }
        }
    }
}

async fn to_print(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let t = load_transfer(&st.db, biz, id).await?;
    let from = load_store_info(&st.db, biz, t.from_store_id).await?;
    let to = load_store_info(&st.db, biz, t.to_store_id).await?;
    let mut conn = st.db.acquire().await?;
    let lines = transfer_lines(&mut conn, &t).await?;
    drop(conn);
    let title = format!("TO{} · {}", t.number, ctx.biz.name);
    Ok(print_page(&ctx, &title, &format!("/inventory/transfers/{id}"), transfer_document(&ctx, &t, &from, &to, &lines)))
}

// =====================================================================================================
// Stock adjustments
// =====================================================================================================

const ADJ_REASONS: &[(&str, &str)] =
    &[("receive", "Receive items"), ("loss", "Loss"), ("damage", "Damage"), ("count", "Inventory count")];

#[derive(sqlx::FromRow)]
struct AdjListRow {
    id: i64,
    number: i64,
    reason: String,
    notes: String,
    created_at: i64,
    store: String,
    lines: i64,
    qty: f64,
}

async fn adj_list(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ListQ>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let store = opt_id(&q.store);
    let reason = pick_str(&q.reason, ADJ_REASONS);
    let page = q.page();
    let mut rows: Vec<AdjListRow> = sqlx::query_as(
        "SELECT a.id, a.number, a.reason, a.notes, a.created_at, s.name AS store, \
                (SELECT COUNT(*) FROM stock_adjustment_lines WHERE adjustment_id = a.id) AS lines, \
                (SELECT TOTAL(quantity_change) FROM stock_adjustment_lines WHERE adjustment_id = a.id) AS qty \
         FROM stock_adjustments a JOIN stores s ON s.id = a.store_id \
         WHERE a.business_id = ?1 AND (?2 IS NULL OR a.store_id = ?2) AND (?3 IS NULL OR a.reason = ?3) \
         ORDER BY a.id DESC LIMIT ?4 OFFSET ?5",
    )
    .bind(biz)
    .bind(store)
    .bind(reason)
    .bind(PAGE + 1)
    .bind(page * PAGE)
    .fetch_all(&st.db)
    .await?;
    let has_more = rows.len() as i64 > PAGE;
    rows.truncate(PAGE as usize);
    let stores = db::stores(&st.db, biz).await?;
    let base = format!("/inventory/adjustments{}", qs(&[("store", opt_s(store)), ("reason", reason.unwrap_or("").to_string())]));
    let body = html! {
        div.toolbar {
            form.filters method="get" action="/inventory/adjustments" {
                label { span { (ctx.t("Store")) } select name="store" { (ui::store_options(&stores, store, Some(ctx.t("All stores")))) } }
                label { span { (ctx.t("Reason")) }
                    select name="reason" {
                        option value="" { (ctx.t("All reasons")) }
                        @for (k, l) in ADJ_REASONS { option value=(k) selected[reason == Some(*k)] { (ctx.t(l)) } }
                    }
                }
                button.btn type="submit" { (ctx.t("Apply")) }
            }
            span.spacer {}
            a.btn.primary href="/inventory/adjustments/new" { (ctx.t("+ Add stock adjustment")) }
        }
        @if rows.is_empty() {
            @if store.is_some() || reason.is_some() {
                (ui::empty(ctx.t("No stock adjustments match these filters."), None))
            } @else {
                (ui::empty(ctx.t("No stock adjustments yet. Record received items, losses, damage or recounts here."), Some((ctx.t("+ Add stock adjustment"), "/inventory/adjustments/new"))))
            }
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Adjustment #")) } th { (ctx.t("Date")) } th { (ctx.t("Store")) } th { (ctx.t("Reason")) }
                        th.num { (ctx.t("Items")) } th.num { (ctx.t("Quantity change")) } th { (ctx.t("Notes")) }
                    } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { a href=(format!("/inventory/adjustments/{}", r.id)) { "SA" (r.number) } }
                                td { (ctx.dt(r.created_at)) }
                                td { (r.store) }
                                td { (tlabel(&ctx, &r.reason, ADJ_REASONS)) }
                                td.num { (r.lines) }
                                td.num { (signed(r.qty)) }
                                td.muted { (r.notes) }
                            }
                        }
                    }
                }
            }
        }
        (ui::pager(&base, page, has_more))
    };
    Ok(ui::page(&ctx, ctx.t("Stock adjustments"), "/inventory/adjustments", body))
}

async fn adj_new(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let stores = db::stores(&st.db, biz).await?;
    let (picks, _) = picks_map(&st.db, biz).await?;
    let smap = stock_attr_map(&st.db, biz).await?;
    let row = || -> Markup {
        html! {
            tr {
                td { (variant_select(&ctx, &picks, None, Some(&smap))) }
                td.num { span data-src-stock {} }
                td { input type="number" name="qty" step="any" min="0" placeholder="0"; }
                td { input type="text" inputmode="decimal" name="cost" placeholder=(ctx.t("Item cost")); }
                td { button.btn.small.danger type="button" data-remove-line title=(ctx.t("Remove line")) { "✕" } }
            }
        }
    };
    let body = html! {
        (no_items_notice(&ctx, &picks, false))
        div.card {
            form.stack method="post" action="/inventory/adjustments" {
                div.grid2 {
                    label.field { span { (ctx.t("Store")) }
                        select name="store_id" required data-stock-store { (ui::store_options(&stores, stores.first().map(|s| s.0), None)) }
                    }
                    label.field { span { (ctx.t("Reason")) }
                        select name="reason" required {
                            @for (k, l) in ADJ_REASONS { option value=(k) { (ctx.t(l)) } }
                        }
                    }
                }
                label.field { span { (ctx.t("Notes")) } textarea name="notes" rows="2" maxlength="2000" {} }
                h2 { (ctx.t("Items")) }
                p.muted {
                    (ctx.t("Receive items: quantity added, at the cost given (defaults to the item's cost; updates the average cost)."))
                    " "
                    (ctx.t("Loss and Damage: quantity removed. Inventory count: the counted stock, which becomes the new stock level."))
                }
                (line_editor(&ctx, &[ctx.t("Item"), ctx.t("In stock"), ctx.t("Quantity"), ctx.t("Cost (receive only)")], vec![row()], row()))
                div.form-actions {
                    button.btn.primary type="submit" { (ctx.t("Adjust stock")) }
                    a.btn href="/inventory/adjustments" { (ctx.t("Cancel")) }
                }
            }
        }
        (line_script())
    };
    Ok(ui::page(&ctx, ctx.t("New stock adjustment"), "/inventory/adjustments", body))
}

#[derive(Deserialize)]
struct AdjForm {
    #[serde(default)]
    store_id: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    variant_id: Vec<String>,
    #[serde(default)]
    qty: Vec<String>,
    #[serde(default)]
    cost: Vec<String>,
}

async fn adj_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<AdjForm>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let store_id = require_store(&st.db, biz, &f.store_id, ctx.t("Choose the store.")).await?;
    let reason = pick_str(&Some(f.reason.clone()), ADJ_REASONS).ok_or_else(|| bad(ctx.t("Choose a reason.")))?;
    if f.notes.len() > 2000 {
        return Err(bad(ctx.t("The notes are too long.")));
    }
    let (_, map) = picks_map(&st.db, biz).await?;
    let rule = if reason == "count" { QtyRule::NonNegative } else { QtyRule::Positive };
    let lines = parse_lines(&ctx, &f.variant_id, &f.qty, &f.cost, &map, rule)?;
    need_lines(&ctx, &lines)?;
    let mut tx = st.db.begin().await?;
    let number = db::next_doc_no(&mut *tx, biz).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO stock_adjustments (business_id, number, store_id, reason, notes, created_by, created_at) \
         VALUES (?,?,?,?,?,?,?) RETURNING id",
    )
    .bind(biz)
    .bind(number)
    .bind(store_id)
    .bind(reason)
    .bind(f.notes.trim())
    .bind(ctx.employee_id)
    .bind(timeutil::now())
    .fetch_one(&mut *tx)
    .await?;
    let mut changes = Vec::new();
    for l in &lines {
        let mv = |qty: f64, cost: i64| Move {
            business_id: biz,
            store_id,
            variant_id: l.variant_id,
            employee_id: Some(ctx.employee_id),
            reason,
            ref_kind: "adjustment",
            ref_id: Some(id),
            qty,
            cost,
        };
        let (change, cost, after) = match reason {
            "receive" => {
                let cost = l.cost.unwrap_or(map[&l.variant_id].cost);
                average_in(&mut tx, biz, l.variant_id, l.qty, cost).await?;
                let after = stock::apply(&mut tx, mv(l.qty, cost)).await?;
                (l.qty, cost, after)
            }
            "count" => {
                let cost = variant_cost(&mut tx, l.variant_id).await?;
                let before = stock::level(&mut tx, l.variant_id, store_id).await?;
                let after = stock::set_level(&mut tx, mv(0.0, cost), l.qty).await?;
                (after - before, cost, after)
            }
            _ => {
                let cost = variant_cost(&mut tx, l.variant_id).await?;
                let after = stock::apply(&mut tx, mv(-l.qty, cost)).await?;
                (-l.qty, cost, after)
            }
        };
        sqlx::query(
            "INSERT INTO stock_adjustment_lines (adjustment_id, variant_id, quantity_change, cost, stock_after) VALUES (?,?,?,?,?)",
        )
        .bind(id)
        .bind(l.variant_id)
        .bind(change)
        .bind(cost)
        .bind(after)
        .execute(&mut *tx)
        .await?;
        if change.abs() > EPS {
            changes.push(change_json(store_id, l.variant_id, change, after));
        }
    }
    tx.commit().await?;
    fire_inventory(&st, &ctx, "adjustment", id, format!("SA{number}"), reason, changes);
    Ok(Redirect::to(&format!("/inventory/adjustments/{id}")))
}

#[derive(sqlx::FromRow)]
struct AdjLine {
    quantity_change: f64,
    cost: i64,
    stock_after: f64,
    #[sqlx(flatten)]
    v: VInfo,
}

async fn adj_detail(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let head: Option<(i64, String, String, i64, String, Option<String>)> = sqlx::query_as(
        "SELECT a.number, a.reason, a.notes, a.created_at, s.name, e.name \
         FROM stock_adjustments a JOIN stores s ON s.id = a.store_id LEFT JOIN employees e ON e.id = a.created_by \
         WHERE a.id = ? AND a.business_id = ?",
    )
    .bind(id)
    .bind(ctx.business_id)
    .fetch_optional(&st.db)
    .await?;
    let (number, reason, notes, created_at, store, creator) = head.ok_or(AppError::NotFound)?;
    let lines: Vec<AdjLine> = sqlx::query_as(
        "SELECT l.quantity_change, l.cost, l.stock_after, i.name AS item_name, v.opt1, v.opt2, v.opt3, v.sku \
         FROM stock_adjustment_lines l JOIN variants v ON v.id = l.variant_id JOIN items i ON i.id = v.item_id \
         WHERE l.adjustment_id = ? ORDER BY l.id",
    )
    .bind(id)
    .fetch_all(&st.db)
    .await?;
    let total_qty: f64 = lines.iter().map(|l| l.quantity_change).sum();
    let total_value: i64 = lines.iter().map(|l| money::round(l.quantity_change * l.cost as f64)).sum();
    let body = html! {
        div.toolbar {
            a.btn href="/inventory/adjustments" { "← " (ctx.t("Stock adjustments")) }
        }
        div.card {
            (facts(&[
                (ctx.t("Reason"), html! { (tlabel(&ctx, &reason, ADJ_REASONS)) }),
                (ctx.t("Store"), html! { (store) }),
                (ctx.t("Date"), html! { (ctx.dt(created_at)) }),
                (ctx.t("Adjusted by"), html! { (creator.unwrap_or_default()) }),
            ]))
            @if !notes.is_empty() { p { strong { (ctx.t("Notes")) ": " } (notes) } }
        }
        div.table-wrap {
            table.data {
                thead { tr {
                    th { (ctx.t("Item")) } th.num { (ctx.t("Quantity change")) } th.num { (ctx.t("Cost")) }
                    th.num { (ctx.t("Value of change")) } th.num { (ctx.t("Stock after")) }
                } }
                tbody {
                    @for l in &lines {
                        tr {
                            td { (l.v.label()) }
                            td.num { (signed(l.quantity_change)) }
                            td.num { (ctx.money(l.cost)) }
                            td.num { (ctx.money(money::round(l.quantity_change * l.cost as f64))) }
                            td.num { (fmt_qty(l.stock_after)) }
                        }
                    }
                }
                tfoot { tr { td { (ctx.t("Total")) } td.num { (signed(total_qty)) } td {} td.num { (ctx.money(total_value)) } td {} } }
            }
        }
    };
    Ok(ui::page(&ctx, &ctx.tf("Stock adjustment {}", &[&format!("SA{number}")]), "/inventory/adjustments", body))
}

// =====================================================================================================
// Inventory counts
// =====================================================================================================

const CNT_KINDS: &[(&str, &str)] = &[("full", "Full"), ("partial", "Partial")];
const CNT_STATUSES: &[(&str, &str)] = &[("in_progress", "In progress"), ("completed", "Completed")];

#[derive(sqlx::FromRow)]
struct Count {
    number: i64,
    store_id: i64,
    kind: String,
    status: String,
    notes: String,
    created_at: i64,
    completed_at: Option<i64>,
    store: String,
    creator: Option<String>,
}

#[derive(sqlx::FromRow)]
struct CountLine {
    id: i64,
    expected: f64,
    counted: Option<f64>,
    cost: i64,
    #[sqlx(flatten)]
    v: VInfo,
}

async fn load_count(db: &SqlitePool, biz: i64, id: i64) -> AppResult<Count> {
    sqlx::query_as::<_, Count>(
        "SELECT c.number, c.store_id, c.kind, c.status, c.notes, c.created_at, c.completed_at, s.name AS store, e.name AS creator \
         FROM inventory_counts c JOIN stores s ON s.id = c.store_id LEFT JOIN employees e ON e.id = c.created_by \
         WHERE c.id = ? AND c.business_id = ?",
    )
    .bind(id)
    .bind(biz)
    .fetch_optional(db)
    .await?
    .ok_or(AppError::NotFound)
}

#[derive(sqlx::FromRow)]
struct CountListRow {
    id: i64,
    number: i64,
    kind: String,
    status: String,
    created_at: i64,
    completed_at: Option<i64>,
    store: String,
    lines: i64,
    counted: i64,
}

fn count_badge(ctx: &Ctx, status: &str) -> Markup {
    if status == "completed" {
        badge(ctx.t("Completed"), "ok")
    } else {
        badge(ctx.t("In progress"), "accent")
    }
}

async fn cnt_list(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ListQ>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let store = opt_id(&q.store);
    let status = pick_str(&q.status, CNT_STATUSES);
    let page = q.page();
    let mut rows: Vec<CountListRow> = sqlx::query_as(
        "SELECT c.id, c.number, c.kind, c.status, c.created_at, c.completed_at, s.name AS store, \
                (SELECT COUNT(*) FROM inventory_count_lines WHERE count_id = c.id) AS lines, \
                (SELECT COUNT(*) FROM inventory_count_lines WHERE count_id = c.id AND counted IS NOT NULL) AS counted \
         FROM inventory_counts c JOIN stores s ON s.id = c.store_id \
         WHERE c.business_id = ?1 AND (?2 IS NULL OR c.store_id = ?2) AND (?3 IS NULL OR c.status = ?3) \
         ORDER BY c.id DESC LIMIT ?4 OFFSET ?5",
    )
    .bind(biz)
    .bind(store)
    .bind(status)
    .bind(PAGE + 1)
    .bind(page * PAGE)
    .fetch_all(&st.db)
    .await?;
    let has_more = rows.len() as i64 > PAGE;
    rows.truncate(PAGE as usize);
    let stores = db::stores(&st.db, biz).await?;
    let base = format!("/inventory/counts{}", qs(&[("store", opt_s(store)), ("status", status.unwrap_or("").to_string())]));
    let body = html! {
        div.toolbar {
            form.filters method="get" action="/inventory/counts" {
                label { span { (ctx.t("Store")) } select name="store" { (ui::store_options(&stores, store, Some(ctx.t("All stores")))) } }
                label { span { (ctx.t("Status")) }
                    select name="status" {
                        option value="" { (ctx.t("All statuses")) }
                        @for (k, l) in CNT_STATUSES { option value=(k) selected[status == Some(*k)] { (ctx.t(l)) } }
                    }
                }
                button.btn type="submit" { (ctx.t("Apply")) }
            }
            span.spacer {}
            a.btn.primary href="/inventory/counts/new" { (ctx.t("+ Add inventory count")) }
        }
        @if rows.is_empty() {
            @if store.is_some() || status.is_some() {
                (ui::empty(ctx.t("No inventory counts match these filters."), None))
            } @else {
                (ui::empty(ctx.t("No inventory counts yet. Count your stock and correct the levels in one step."), Some((ctx.t("+ Add inventory count"), "/inventory/counts/new"))))
            }
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Count #")) } th { (ctx.t("Created")) } th { (ctx.t("Store")) } th { (ctx.t("Type")) }
                        th { (ctx.t("Status")) } th.num { (ctx.t("Counted")) } th { (ctx.t("Completed")) }
                    } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { a href=(format!("/inventory/counts/{}", r.id)) { "IC" (r.number) } }
                                td { (ctx.date(r.created_at)) }
                                td { (r.store) }
                                td { (tlabel(&ctx, &r.kind, CNT_KINDS)) }
                                td { (count_badge(&ctx, &r.status)) }
                                td.num { (ctx.tf("{} of {}", &[&r.counted, &r.lines])) }
                                td { @if let Some(c) = r.completed_at { (ctx.date(c)) } }
                            }
                        }
                    }
                }
            }
        }
        (ui::pager(&base, page, has_more))
    };
    Ok(ui::page(&ctx, ctx.t("Inventory counts"), "/inventory/counts", body))
}

async fn cnt_new(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let stores = db::stores(&st.db, biz).await?;
    let (picks, _) = picks_map(&st.db, biz).await?;
    let smap = stock_attr_map(&st.db, biz).await?;
    let row = || -> Markup {
        html! {
            tr {
                td { (variant_select(&ctx, &picks, None, Some(&smap))) }
                td.num { span data-src-stock {} }
                td { button.btn.small.danger type="button" data-remove-line title=(ctx.t("Remove line")) { "✕" } }
            }
        }
    };
    let body = html! {
        (no_items_notice(&ctx, &picks, false))
        div.card {
            form.stack method="post" action="/inventory/counts" {
                div.grid2 {
                    label.field { span { (ctx.t("Store")) }
                        select name="store_id" required data-stock-store { (ui::store_options(&stores, stores.first().map(|s| s.0), None)) }
                    }
                    label.field { span { (ctx.t("Type")) }
                        select name="kind" {
                            option value="full" { (ctx.t("Full: every item that tracks stock")) }
                            option value="partial" { (ctx.t("Partial: only the items below")) }
                        }
                    }
                }
                label.field { span { (ctx.t("Notes")) } textarea name="notes" rows="2" maxlength="2000" {} }
                h2 { (ctx.t("Items for a partial count")) }
                p.muted { (ctx.t("The expected stock is taken from the store's current stock when the count is created.")) }
                (line_editor(&ctx, &[ctx.t("Item"), ctx.t("In stock")], vec![row()], row()))
                div.form-actions {
                    button.btn.primary type="submit" { (ctx.t("Create count")) }
                    a.btn href="/inventory/counts" { (ctx.t("Cancel")) }
                }
            }
        }
        (line_script())
    };
    Ok(ui::page(&ctx, ctx.t("New inventory count"), "/inventory/counts", body))
}

#[derive(Deserialize)]
struct CountCreateForm {
    #[serde(default)]
    store_id: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    variant_id: Vec<String>,
}

async fn cnt_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<CountCreateForm>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let store_id = require_store(&st.db, biz, &f.store_id, ctx.t("Choose the store.")).await?;
    let kind = pick_str(&Some(f.kind.clone()), CNT_KINDS).ok_or_else(|| bad(ctx.t("Choose full or partial.")))?;
    if f.notes.len() > 2000 {
        return Err(bad(ctx.t("The notes are too long.")));
    }
    let (picks, map) = picks_map(&st.db, biz).await?;
    let variants: Vec<i64> = if kind == "full" {
        picks.iter().map(|p| p.variant_id).collect()
    } else {
        let lines = parse_lines(&ctx, &f.variant_id, &[], &[], &map, QtyRule::None)?;
        need_lines(&ctx, &lines)?;
        lines.into_iter().map(|l| l.variant_id).collect()
    };
    if variants.is_empty() {
        return Err(bad(ctx.t("There are no items that track stock to count.")));
    }
    let mut tx = st.db.begin().await?;
    let number = db::next_doc_no(&mut *tx, biz).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO inventory_counts (business_id, number, store_id, kind, status, notes, created_by, created_at) \
         VALUES (?,?,?,?,'in_progress',?,?,?) RETURNING id",
    )
    .bind(biz)
    .bind(number)
    .bind(store_id)
    .bind(kind)
    .bind(f.notes.trim())
    .bind(ctx.employee_id)
    .bind(timeutil::now())
    .fetch_one(&mut *tx)
    .await?;
    for vid in variants {
        let expected = stock::level(&mut tx, vid, store_id).await?;
        sqlx::query("INSERT INTO inventory_count_lines (count_id, variant_id, expected) VALUES (?,?,?)")
            .bind(id)
            .bind(vid)
            .bind(expected)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(Redirect::to(&format!("/inventory/counts/{id}")))
}

async fn count_lines(db: &SqlitePool, biz: i64, count_id: i64) -> anyhow::Result<Vec<CountLine>> {
    Ok(sqlx::query_as::<_, CountLine>(
        "SELECT l.id, l.expected, l.counted, i.name AS item_name, v.opt1, v.opt2, v.opt3, v.sku, \
                COALESCE((SELECT m.cost FROM stock_movements m WHERE m.business_id = ?2 AND m.ref_kind = 'count' \
                          AND m.ref_id = l.count_id AND m.variant_id = l.variant_id ORDER BY m.id LIMIT 1), v.cost) AS cost \
         FROM inventory_count_lines l JOIN variants v ON v.id = l.variant_id JOIN items i ON i.id = v.item_id \
         WHERE l.count_id = ?1 ORDER BY i.name COLLATE NOCASE, v.sort, v.id",
    )
    .bind(count_id)
    .bind(biz)
    .fetch_all(db)
    .await?)
}

/// A variant found by the "add items" search on an in-progress count.
#[derive(sqlx::FromRow)]
struct CountPick {
    variant_id: i64,
    in_stock: f64,
    #[sqlx(flatten)]
    v: VInfo,
}

/// Stock-tracked variants matching `search` (name, option, SKU or exact barcode) that aren't on the count yet.
async fn count_search(db: &SqlitePool, biz: i64, count_id: i64, store_id: i64, search: &str) -> anyhow::Result<Vec<CountPick>> {
    Ok(sqlx::query_as::<_, CountPick>(
        "SELECT v.id AS variant_id, i.name AS item_name, v.opt1, v.opt2, v.opt3, v.sku, \
                COALESCE((SELECT in_stock FROM variant_stores WHERE variant_id = v.id AND store_id = ?3), 0.0) AS in_stock \
         FROM variants v JOIN items i ON i.id = v.item_id \
         WHERE v.business_id = ?1 AND i.business_id = ?1 AND i.deleted = 0 AND i.track_stock = 1 \
           AND NOT EXISTS (SELECT 1 FROM inventory_count_lines l WHERE l.count_id = ?2 AND l.variant_id = v.id) \
           AND (i.name LIKE ?5 OR v.sku LIKE ?5 OR v.barcode = ?4 OR v.opt1 LIKE ?5 OR v.opt2 LIKE ?5 OR v.opt3 LIKE ?5) \
         ORDER BY i.name COLLATE NOCASE, v.sort, v.id LIMIT 25",
    )
    .bind(biz)
    .bind(count_id)
    .bind(store_id)
    .bind(search)
    .bind(format!("%{search}%"))
    .fetch_all(db)
    .await?)
}

#[derive(Deserialize, Default)]
struct CountQ {
    search: Option<String>,
}

async fn cnt_detail(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Query(q): Query<CountQ>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let c = load_count(&st.db, ctx.business_id, id).await?;
    let lines = count_lines(&st.db, ctx.business_id, id).await?;
    let base = format!("/inventory/counts/{id}");
    let counted_n = lines.iter().filter(|l| l.counted.is_some()).count();
    let header = html! {
        div.card {
            (facts(&[
                (ctx.t("Status"), count_badge(&ctx, &c.status)),
                (ctx.t("Store"), html! { (c.store) }),
                (ctx.t("Type"), html! { (tlabel(&ctx, &c.kind, CNT_KINDS)) }),
                (ctx.t("Created"), html! { (ctx.dt(c.created_at)) }),
                (ctx.t("Created by"), html! { (c.creator.clone().unwrap_or_default()) }),
                (ctx.t("Completed"), html! { @if let Some(t) = c.completed_at { (ctx.dt(t)) } @else { span.muted { "—" } } }),
            ]))
            @if !c.notes.is_empty() { p { strong { (ctx.t("Notes")) ": " } (c.notes) } }
        }
    };
    let body = if c.status == "completed" {
        let mut diff_total = 0.0;
        let mut cost_total = 0i64;
        for l in &lines {
            if let Some(n) = l.counted {
                diff_total += n - l.expected;
                cost_total += money::round((n - l.expected) * l.cost as f64);
            }
        }
        html! {
            div.toolbar { a.btn href="/inventory/counts" { "← " (ctx.t("Inventory counts")) } }
            (header)
            div.kpis {
                div.kpi { div.label { (ctx.t("Items counted")) } div.value { (ctx.tf("{} of {}", &[&counted_n, &lines.len()])) } }
                div.kpi { div.label { (ctx.t("Difference")) } div.value { (signed(diff_total)) } }
                div.kpi { div.label { (ctx.t("Cost difference")) } div.value { (ctx.money(cost_total)) } }
            }
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Item")) } th.num { (ctx.t("Expected stock")) } th.num { (ctx.t("Counted")) }
                        th.num { (ctx.t("Difference")) } th.num { (ctx.t("Cost difference")) }
                    } }
                    tbody {
                        @for l in &lines {
                            tr {
                                td { (l.v.label()) }
                                td.num { (fmt_qty(l.expected)) }
                                @if let Some(n) = l.counted {
                                    td.num { (fmt_qty(n)) }
                                    td.num { (signed(n - l.expected)) }
                                    td.num { (ctx.money(money::round((n - l.expected) * l.cost as f64))) }
                                } @else {
                                    td.num.muted { (ctx.t("Not counted")) } td {} td {}
                                }
                            }
                        }
                    }
                    tfoot { tr { td { (ctx.t("Total")) } td {} td {} td.num { (signed(diff_total)) } td.num { (ctx.money(cost_total)) } } }
                }
            }
        }
    } else {
        let search = q.search.as_deref().map(str::trim).unwrap_or("").to_string();
        let found = if search.is_empty() {
            Vec::new()
        } else {
            count_search(&st.db, ctx.business_id, id, c.store_id, &search).await?
        };
        let uncounted: Vec<i64> = lines.iter().filter(|l| l.counted.is_none()).map(|l| l.id).collect();
        html! {
            div.toolbar {
                a.btn href="/inventory/counts" { "← " (ctx.t("Inventory counts")) }
                span.spacer {}
                @if !uncounted.is_empty() {
                    (ui::post_button(&format!("{base}/remove-uncounted"), ctx.t("Remove uncounted lines"), "", Some(ctx.t("Remove every line that has no counted quantity from this count?"))))
                }
                (ui::post_button(&format!("{base}/delete"), ctx.t("Delete"), "danger", Some(ctx.t("Delete this inventory count?"))))
            }
            (header)
            p.muted {
                (ctx.tf("{} of {} items counted.", &[&counted_n, &lines.len()]))
                " "
                (ctx.t("Lines left empty are not changed when the count is completed."))
            }
            form.stack method="post" action=(base) {
                div.table-wrap {
                    table.data {
                        thead { tr { th { (ctx.t("Item")) } th.num { (ctx.t("Expected stock")) } th { (ctx.t("Counted")) } th {} } }
                        tbody {
                            @for l in &lines {
                                tr {
                                    td { (l.v.label()) input type="hidden" name="line_id" value=(l.id); }
                                    td.num { (fmt_qty(l.expected)) }
                                    td { input type="number" name="counted" step="any" min="0" value=[l.counted.map(fmt_qty)]; }
                                    td {
                                        @if l.counted.is_none() {
                                            button.btn.small.danger type="submit" form=(format!("remove-line-{}", l.id)) title=(ctx.t("Remove line")) { "✕" }
                                        }
                                    }
                                }
                            }
                            @if lines.is_empty() {
                                tr { td colspan="4" { span.muted { (ctx.t("No items on this count yet. Add them below.")) } } }
                            }
                        }
                    }
                }
                div.form-actions {
                    button.btn type="submit" name="action" value="save" { (ctx.t("Save")) }
                    button.btn.primary type="submit" name="action" value="complete" data-confirm=(ctx.t("Complete the count? Stock levels are set to the counted quantities.")) { (ctx.t("Complete")) }
                    a.btn href="/inventory/counts" { (ctx.t("Back")) }
                }
            }
            @for lid in &uncounted {
                form id=(format!("remove-line-{lid}")) method="post" action=(format!("{base}/lines/{lid}/delete"))
                    data-confirm=(ctx.t("Remove this item from the count?")) {}
            }
            div.card id="add-items" {
                h2 { (ctx.t("Add items to this count")) }
                p.muted {
                    (ctx.t("The expected stock is the store's stock at the moment the item is added."))
                    " "
                    (ctx.t("Save the quantities you've entered before searching."))
                }
                form.inline method="get" action=(format!("{base}#add-items")) {
                    input type="search" name="search" value=(search) placeholder=(ctx.t("Item name, SKU or barcode"));
                    " "
                    button.btn type="submit" { (ctx.t("Search")) }
                }
                @if !search.is_empty() {
                    @if found.is_empty() {
                        p.muted { (ctx.t("No other items that track stock match your search.")) }
                    } @else {
                        div.table-wrap {
                            table.data {
                                thead { tr { th { (ctx.t("Item")) } th.num { (ctx.t("In stock")) } th { (ctx.t("Counted (optional)")) } } }
                                tbody {
                                    @for p in &found {
                                        tr {
                                            td { (p.v.label()) }
                                            td.num { (fmt_qty(p.in_stock)) }
                                            td {
                                                form.inline method="post" action=(format!("{base}/lines")) {
                                                    input type="hidden" name="variant_id" value=(p.variant_id);
                                                    input type="number" name="counted" step="any" min="0" placeholder=(ctx.t("Counted"));
                                                    " "
                                                    button.btn.small.primary type="submit" { (ctx.t("Add")) }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    Ok(ui::page(&ctx, &ctx.tf("Inventory count {}", &[&format!("IC{}", c.number)]), "/inventory/counts", body))
}

/// A counted quantity from a form field (empty = not counted).
fn parse_counted(ctx: &Ctx, raw: &str) -> AppResult<Option<f64>> {
    let v = raw.trim();
    if v.is_empty() {
        return Ok(None);
    }
    let q = parse_qty(v).ok_or_else(|| bad(ctx.t("Enter valid counted quantities.")))?;
    if q < 0.0 {
        return Err(bad(ctx.t("Counted quantities can't be negative.")));
    }
    if q > MAX_QTY {
        return Err(bad(ctx.t("That quantity is too large.")));
    }
    Ok(Some(q))
}

#[derive(Deserialize)]
struct CountSaveForm {
    #[serde(default)]
    line_id: Vec<String>,
    #[serde(default)]
    counted: Vec<String>,
    #[serde(default)]
    action: String,
}

async fn cnt_save(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<CountSaveForm>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let c = load_count(&st.db, biz, id).await?;
    if c.status != "in_progress" {
        return Err(bad(ctx.t("This count is completed and can't be changed.")));
    }
    let ids: HashSet<i64> = sqlx::query_scalar::<_, i64>("SELECT id FROM inventory_count_lines WHERE count_id = ?")
        .bind(id)
        .fetch_all(&st.db)
        .await?
        .into_iter()
        .collect();
    let mut updates: Vec<(i64, Option<f64>)> = Vec::new();
    for (i, raw) in f.line_id.iter().enumerate() {
        let lid: i64 = raw.trim().parse().map_err(|_| AppError::NotFound)?;
        if !ids.contains(&lid) {
            return Err(AppError::NotFound);
        }
        updates.push((lid, parse_counted(&ctx, f.counted.get(i).map(String::as_str).unwrap_or(""))?));
    }
    let complete = f.action == "complete";
    let mut tx = st.db.begin().await?;
    for (lid, counted) in &updates {
        sqlx::query("UPDATE inventory_count_lines SET counted = ? WHERE id = ? AND count_id = ?")
            .bind(counted)
            .bind(lid)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    if complete {
        let res = sqlx::query(
            "UPDATE inventory_counts SET status = 'completed', completed_at = ? WHERE id = ? AND business_id = ? AND status = 'in_progress'",
        )
        .bind(timeutil::now())
        .bind(id)
        .bind(biz)
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() != 1 {
            return Err(bad(ctx.t("This count is completed and can't be changed.")));
        }
        let lines: Vec<(i64, f64)> = sqlx::query_as(
            "SELECT variant_id, counted FROM inventory_count_lines WHERE count_id = ? AND counted IS NOT NULL ORDER BY id",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        if lines.is_empty() {
            return Err(bad(ctx.t("Enter at least one counted quantity before completing the count.")));
        }
        let mut changes = Vec::new();
        for (vid, counted) in lines {
            let cost = variant_cost(&mut tx, vid).await?;
            let before = stock::level(&mut tx, vid, c.store_id).await?;
            let after = stock::set_level(
                &mut tx,
                Move {
                    business_id: biz,
                    store_id: c.store_id,
                    variant_id: vid,
                    employee_id: Some(ctx.employee_id),
                    reason: "count",
                    ref_kind: "count",
                    ref_id: Some(id),
                    qty: 0.0,
                    cost,
                },
                counted,
            )
            .await?;
            if (after - before).abs() > EPS {
                changes.push(change_json(c.store_id, vid, after - before, after));
            }
        }
        tx.commit().await?;
        fire_inventory(&st, &ctx, "count", id, format!("IC{}", c.number), "complete", changes);
    } else {
        tx.commit().await?;
    }
    Ok(Redirect::to(&format!("/inventory/counts/{id}")))
}

#[derive(Deserialize)]
struct CountAddForm {
    #[serde(default)]
    variant_id: String,
    #[serde(default)]
    counted: String,
}

/// Adds a variant to an in-progress count, with the store's stock right now as the expected quantity.
async fn cnt_add_line(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<CountAddForm>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let c = load_count(&st.db, biz, id).await?;
    if c.status != "in_progress" {
        return Err(bad(ctx.t("This count is completed and can't be changed.")));
    }
    let raw = f.variant_id.trim();
    if raw.is_empty() {
        return Err(bad(ctx.t("Choose an item to add.")));
    }
    let vid: i64 = raw.parse().map_err(|_| AppError::NotFound)?;
    let (_, map) = picks_map(&st.db, biz).await?;
    if !map.contains_key(&vid) {
        return Err(AppError::NotFound);
    }
    let counted = parse_counted(&ctx, &f.counted)?;
    let mut tx = st.db.begin().await?;
    let open: Option<i64> = sqlx::query_scalar("SELECT id FROM inventory_counts WHERE id = ? AND business_id = ? AND status = 'in_progress'")
        .bind(id)
        .bind(biz)
        .fetch_optional(&mut *tx)
        .await?;
    if open.is_none() {
        return Err(bad(ctx.t("This count is completed and can't be changed.")));
    }
    let dup: Option<i64> = sqlx::query_scalar("SELECT id FROM inventory_count_lines WHERE count_id = ? AND variant_id = ?")
        .bind(id)
        .bind(vid)
        .fetch_optional(&mut *tx)
        .await?;
    if dup.is_some() {
        return Err(bad(ctx.t("This item is already on the count.")));
    }
    let expected = stock::level(&mut tx, vid, c.store_id).await?;
    sqlx::query("INSERT INTO inventory_count_lines (count_id, variant_id, expected, counted) VALUES (?,?,?,?)")
        .bind(id)
        .bind(vid)
        .bind(expected)
        .bind(counted)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Redirect::to(&format!("/inventory/counts/{id}")))
}

/// Removes one line without a counted quantity from an in-progress count.
async fn cnt_remove_line(ctx: Ctx, State(st): State<AppState>, Path((id, line_id)): Path<(i64, i64)>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let c = load_count(&st.db, ctx.business_id, id).await?;
    if c.status != "in_progress" {
        return Err(bad(ctx.t("This count is completed and can't be changed.")));
    }
    let counted: Option<Option<f64>> = sqlx::query_scalar("SELECT counted FROM inventory_count_lines WHERE id = ? AND count_id = ?")
        .bind(line_id)
        .bind(id)
        .fetch_optional(&st.db)
        .await?;
    match counted {
        None => return Err(AppError::NotFound),
        Some(Some(_)) => return Err(bad(ctx.t("Only lines without a counted quantity can be removed. Clear the quantity and save first."))),
        Some(None) => {}
    }
    sqlx::query(
        "DELETE FROM inventory_count_lines WHERE id = ? AND count_id = ? AND counted IS NULL \
           AND EXISTS (SELECT 1 FROM inventory_counts WHERE id = ? AND business_id = ? AND status = 'in_progress')",
    )
    .bind(line_id)
    .bind(id)
    .bind(id)
    .bind(ctx.business_id)
    .execute(&st.db)
    .await?;
    Ok(Redirect::to(&format!("/inventory/counts/{id}")))
}

/// Removes every line without a counted quantity from an in-progress count.
async fn cnt_remove_uncounted(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let c = load_count(&st.db, ctx.business_id, id).await?;
    if c.status != "in_progress" {
        return Err(bad(ctx.t("This count is completed and can't be changed.")));
    }
    sqlx::query(
        "DELETE FROM inventory_count_lines WHERE count_id = ? AND counted IS NULL \
           AND EXISTS (SELECT 1 FROM inventory_counts WHERE id = ? AND business_id = ? AND status = 'in_progress')",
    )
    .bind(id)
    .bind(id)
    .bind(ctx.business_id)
    .execute(&st.db)
    .await?;
    Ok(Redirect::to(&format!("/inventory/counts/{id}")))
}

async fn cnt_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let c = load_count(&st.db, ctx.business_id, id).await?;
    if c.status != "in_progress" {
        return Err(bad(ctx.t("Completed counts can't be deleted.")));
    }
    sqlx::query("DELETE FROM inventory_counts WHERE id = ? AND business_id = ? AND status = 'in_progress'")
        .bind(id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/inventory/counts"))
}

// =====================================================================================================
// Productions
// =====================================================================================================

const PROD_KINDS: &[(&str, &str)] = &[("production", "Production"), ("disassembly", "Disassembly")];

#[derive(sqlx::FromRow)]
struct ProdListRow {
    id: i64,
    number: i64,
    kind: String,
    notes: String,
    created_at: i64,
    store: String,
    lines: i64,
    qty: f64,
}

async fn prod_list(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ListQ>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let store = opt_id(&q.store);
    let kind = pick_str(&q.kind, PROD_KINDS);
    let page = q.page();
    let mut rows: Vec<ProdListRow> = sqlx::query_as(
        "SELECT p.id, p.number, p.kind, p.notes, p.created_at, s.name AS store, \
                (SELECT COUNT(*) FROM production_lines WHERE production_id = p.id) AS lines, \
                (SELECT TOTAL(quantity) FROM production_lines WHERE production_id = p.id) AS qty \
         FROM productions p JOIN stores s ON s.id = p.store_id \
         WHERE p.business_id = ?1 AND (?2 IS NULL OR p.store_id = ?2) AND (?3 IS NULL OR p.kind = ?3) \
         ORDER BY p.id DESC LIMIT ?4 OFFSET ?5",
    )
    .bind(biz)
    .bind(store)
    .bind(kind)
    .bind(PAGE + 1)
    .bind(page * PAGE)
    .fetch_all(&st.db)
    .await?;
    let has_more = rows.len() as i64 > PAGE;
    rows.truncate(PAGE as usize);
    let stores = db::stores(&st.db, biz).await?;
    let base = format!("/inventory/productions{}", qs(&[("store", opt_s(store)), ("kind", kind.unwrap_or("").to_string())]));
    let body = html! {
        div.toolbar {
            form.filters method="get" action="/inventory/productions" {
                label { span { (ctx.t("Store")) } select name="store" { (ui::store_options(&stores, store, Some(ctx.t("All stores")))) } }
                label { span { (ctx.t("Type")) }
                    select name="kind" {
                        option value="" { (ctx.t("All types")) }
                        @for (k, l) in PROD_KINDS { option value=(k) selected[kind == Some(*k)] { (ctx.t(l)) } }
                    }
                }
                button.btn type="submit" { (ctx.t("Apply")) }
            }
            span.spacer {}
            a.btn.primary href="/inventory/productions/new" { (ctx.t("+ Add production")) }
        }
        @if rows.is_empty() {
            @if store.is_some() || kind.is_some() {
                (ui::empty(ctx.t("No productions match these filters."), None))
            } @else {
                (ui::empty(ctx.t("No productions yet. Make composite items from their components, or take them apart again."), Some((ctx.t("+ Add production"), "/inventory/productions/new"))))
            }
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Production #")) } th { (ctx.t("Date")) } th { (ctx.t("Store")) } th { (ctx.t("Type")) }
                        th.num { (ctx.t("Items")) } th.num { (ctx.t("Quantity")) } th { (ctx.t("Notes")) }
                    } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { a href=(format!("/inventory/productions/{}", r.id)) { "PR" (r.number) } }
                                td { (ctx.dt(r.created_at)) }
                                td { (r.store) }
                                td { (tlabel(&ctx, &r.kind, PROD_KINDS)) }
                                td.num { (r.lines) }
                                td.num { (fmt_qty(r.qty)) }
                                td.muted { (r.notes) }
                            }
                        }
                    }
                }
            }
        }
        (ui::pager(&base, page, has_more))
    };
    Ok(ui::page(&ctx, ctx.t("Productions"), "/inventory/productions", body))
}

async fn prod_new(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let stores = db::stores(&st.db, biz).await?;
    let picks = composite_picks(&st.db, biz).await?;
    let smap = stock_attr_map(&st.db, biz).await?;
    let row = || -> Markup {
        html! {
            tr {
                td { (variant_select(&ctx, &picks, None, Some(&smap))) }
                td.num { span data-src-stock {} }
                td { input type="number" name="qty" step="any" min="0" placeholder="0"; }
                td { button.btn.small.danger type="button" data-remove-line title=(ctx.t("Remove line")) { "✕" } }
            }
        }
    };
    let body = html! {
        (no_items_notice(&ctx, &picks, true))
        div.card {
            form.stack method="post" action="/inventory/productions" {
                div.grid2 {
                    label.field { span { (ctx.t("Store")) }
                        select name="store_id" required data-stock-store { (ui::store_options(&stores, stores.first().map(|s| s.0), None)) }
                    }
                    label.field { span { (ctx.t("Type")) }
                        select name="kind" {
                            @for (k, l) in PROD_KINDS { option value=(k) { (ctx.t(l)) } }
                        }
                    }
                }
                label.field { span { (ctx.t("Notes")) } textarea name="notes" rows="2" maxlength="2000" {} }
                h2 { (ctx.t("Composite items")) }
                p.muted { (ctx.t("Production adds the composite item's stock and removes its components. Disassembly does the reverse.")) }
                (line_editor(&ctx, &[ctx.t("Item"), ctx.t("In stock"), ctx.t("Quantity")], vec![row()], row()))
                div.form-actions {
                    button.btn.primary type="submit" { (ctx.t("Save")) }
                    a.btn href="/inventory/productions" { (ctx.t("Cancel")) }
                }
            }
        }
        (line_script())
    };
    Ok(ui::page(&ctx, ctx.t("New production"), "/inventory/productions", body))
}

#[derive(Deserialize)]
struct ProdForm {
    #[serde(default)]
    store_id: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    variant_id: Vec<String>,
    #[serde(default)]
    qty: Vec<String>,
}

async fn prod_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<ProdForm>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let store_id = require_store(&st.db, biz, &f.store_id, ctx.t("Choose the store.")).await?;
    let kind = pick_str(&Some(f.kind.clone()), PROD_KINDS).ok_or_else(|| bad(ctx.t("Choose production or disassembly.")))?;
    if f.notes.len() > 2000 {
        return Err(bad(ctx.t("The notes are too long.")));
    }
    let picks = composite_picks(&st.db, biz).await?;
    let map: HashMap<i64, VariantPick> = picks.into_iter().map(|p| (p.variant_id, p)).collect();
    let lines = parse_lines(&ctx, &f.variant_id, &f.qty, &[], &map, QtyRule::Positive)?;
    need_lines(&ctx, &lines)?;
    let sign = if kind == "production" { 1.0 } else { -1.0 };
    let mut tx = st.db.begin().await?;
    let number = db::next_doc_no(&mut *tx, biz).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO productions (business_id, number, store_id, kind, notes, created_by, created_at) VALUES (?,?,?,?,?,?,?) RETURNING id",
    )
    .bind(biz)
    .bind(number)
    .bind(store_id)
    .bind(kind)
    .bind(f.notes.trim())
    .bind(ctx.employee_id)
    .bind(timeutil::now())
    .fetch_one(&mut *tx)
    .await?;
    let mut changes = Vec::new();
    for l in &lines {
        sqlx::query("INSERT INTO production_lines (production_id, variant_id, quantity) VALUES (?,?,?)")
            .bind(id)
            .bind(l.variant_id)
            .bind(l.qty)
            .execute(&mut *tx)
            .await?;
        let unit = stock::unit_cost(&mut tx, l.variant_id).await?;
        let after = stock::apply(
            &mut tx,
            Move {
                business_id: biz,
                store_id,
                variant_id: l.variant_id,
                employee_id: Some(ctx.employee_id),
                reason: kind,
                ref_kind: "production",
                ref_id: Some(id),
                qty: sign * l.qty,
                cost: unit,
            },
        )
        .await?;
        changes.push(change_json(store_id, l.variant_id, sign * l.qty, after));
        let comps: Vec<(i64, f64, i64, bool)> = sqlx::query_as(
            "SELECT c.component_variant_id, c.quantity, v.cost, i.track_stock FROM composite_components c \
             JOIN variants v ON v.id = c.component_variant_id JOIN items i ON i.id = v.item_id \
             WHERE c.variant_id = ? AND v.business_id = ? ORDER BY c.component_variant_id",
        )
        .bind(l.variant_id)
        .bind(biz)
        .fetch_all(&mut *tx)
        .await?;
        for (cid, cq, ccost, track) in comps {
            if !track {
                continue;
            }
            let q = -sign * l.qty * cq;
            let after = stock::apply(
                &mut tx,
                Move {
                    business_id: biz,
                    store_id,
                    variant_id: cid,
                    employee_id: Some(ctx.employee_id),
                    reason: kind,
                    ref_kind: "production",
                    ref_id: Some(id),
                    qty: q,
                    cost: ccost,
                },
            )
            .await?;
            changes.push(change_json(store_id, cid, q, after));
        }
    }
    tx.commit().await?;
    fire_inventory(&st, &ctx, "production", id, format!("PR{number}"), kind, changes);
    Ok(Redirect::to(&format!("/inventory/productions/{id}")))
}

#[derive(sqlx::FromRow)]
struct MoveRow {
    quantity_change: f64,
    stock_after: f64,
    cost: i64,
    #[sqlx(flatten)]
    v: VInfo,
}

async fn prod_detail(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let head: Option<(i64, String, String, i64, String, Option<String>)> = sqlx::query_as(
        "SELECT p.number, p.kind, p.notes, p.created_at, s.name, e.name \
         FROM productions p JOIN stores s ON s.id = p.store_id LEFT JOIN employees e ON e.id = p.created_by \
         WHERE p.id = ? AND p.business_id = ?",
    )
    .bind(id)
    .bind(biz)
    .fetch_optional(&st.db)
    .await?;
    let (number, kind, notes, created_at, store, creator) = head.ok_or(AppError::NotFound)?;
    let lines: Vec<(f64, String, String, String, String, String)> = sqlx::query_as(
        "SELECT l.quantity, i.name, v.opt1, v.opt2, v.opt3, v.sku \
         FROM production_lines l JOIN variants v ON v.id = l.variant_id JOIN items i ON i.id = v.item_id \
         WHERE l.production_id = ? ORDER BY l.id",
    )
    .bind(id)
    .fetch_all(&st.db)
    .await?;
    let moves: Vec<MoveRow> = sqlx::query_as(
        "SELECT m.quantity_change, m.stock_after, m.cost, i.name AS item_name, v.opt1, v.opt2, v.opt3, v.sku \
         FROM stock_movements m JOIN variants v ON v.id = m.variant_id JOIN items i ON i.id = v.item_id \
         WHERE m.business_id = ? AND m.ref_kind = 'production' AND m.ref_id = ? ORDER BY m.id",
    )
    .bind(biz)
    .bind(id)
    .fetch_all(&st.db)
    .await?;
    let body = html! {
        div.toolbar { a.btn href="/inventory/productions" { "← " (ctx.t("Productions")) } }
        div.card {
            (facts(&[
                (ctx.t("Type"), html! { (tlabel(&ctx, &kind, PROD_KINDS)) }),
                (ctx.t("Store"), html! { (store) }),
                (ctx.t("Date"), html! { (ctx.dt(created_at)) }),
                (ctx.t("Created by"), html! { (creator.unwrap_or_default()) }),
            ]))
            @if !notes.is_empty() { p { strong { (ctx.t("Notes")) ": " } (notes) } }
        }
        div.card {
            h2 { (if kind == "production" { ctx.t("Produced") } else { ctx.t("Disassembled") }) }
            div.table-wrap {
                table.data {
                    thead { tr { th { (ctx.t("Item")) } th.num { (ctx.t("Quantity")) } } }
                    tbody {
                        @for (q, name, o1, o2, o3, sku) in &lines {
                            @let v = VInfo { item_name: name.clone(), opt1: o1.clone(), opt2: o2.clone(), opt3: o3.clone(), sku: sku.clone() };
                            tr { td { (v.label()) } td.num { (fmt_qty(*q)) } }
                        }
                    }
                }
            }
        }
        div.card {
            h2 { (ctx.t("Stock changes")) }
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Item")) } th.num { (ctx.t("Quantity change")) } th.num { (ctx.t("Unit cost")) } th.num { (ctx.t("Stock after")) }
                    } }
                    tbody {
                        @for m in &moves {
                            tr {
                                td { (m.v.label()) }
                                td.num { (signed(m.quantity_change)) }
                                td.num { (ctx.money(m.cost)) }
                                td.num { (fmt_qty(m.stock_after)) }
                            }
                        }
                    }
                }
            }
        }
    };
    Ok(ui::page(&ctx, &ctx.tf("Production {}", &[&format!("PR{number}")]), "/inventory/productions", body))
}

// =====================================================================================================
// Inventory history
// =====================================================================================================

const MOVE_REASONS: &[(&str, &str)] = &[
    ("sale", "Sale"),
    ("refund", "Refund"),
    ("receive", "Received"),
    ("transfer_out", "Transfer out"),
    ("transfer_in", "Transfer in"),
    ("loss", "Loss"),
    ("damage", "Damage"),
    ("count", "Inventory count"),
    ("production", "Production"),
    ("disassembly", "Disassembly"),
    ("edit", "Item edit"),
];

/// English label of a stock movement (translate with `ctx.t` on screens; CSV keeps English).
fn move_label(reason: &str, ref_kind: &str) -> &'static str {
    match (reason, ref_kind) {
        ("receive", "purchase_order") => "Purchase order",
        ("count", "adjustment") => "Inventory count (adjustment)",
        _ => MOVE_REASONS.iter().find(|(k, _)| *k == reason).map(|(_, l)| *l).unwrap_or("Other"),
    }
}

fn ref_link(kind: &str, id: Option<i64>) -> Option<String> {
    let id = id?;
    let path = match kind {
        "purchase_order" => "/inventory/purchase-orders",
        "transfer" => "/inventory/transfers",
        "adjustment" => "/inventory/adjustments",
        "count" => "/inventory/counts",
        "production" => "/inventory/productions",
        "receipt" => "/reports/receipts",
        _ => return None,
    };
    Some(format!("{path}/{id}"))
}

#[derive(Deserialize, Default)]
struct HistExtra {
    reason: Option<String>,
}

#[derive(sqlx::FromRow)]
struct HistRow {
    created_at: i64,
    reason: String,
    ref_kind: String,
    ref_id: Option<i64>,
    quantity_change: f64,
    stock_after: f64,
    cost: i64,
    store: String,
    employee: Option<String>,
    #[sqlx(flatten)]
    v: VInfo,
}

async fn history_rows(
    db: &SqlitePool,
    biz: i64,
    q: &RangeQuery,
    range: &Range,
    reason: Option<&str>,
    limit: i64,
    offset: i64,
) -> anyhow::Result<Vec<HistRow>> {
    let search = q.search().to_string();
    Ok(sqlx::query_as::<_, HistRow>(
        "SELECT m.created_at, m.reason, m.ref_kind, m.ref_id, m.quantity_change, m.stock_after, m.cost, \
                s.name AS store, e.name AS employee, i.name AS item_name, v.opt1, v.opt2, v.opt3, v.sku \
         FROM stock_movements m JOIN variants v ON v.id = m.variant_id JOIN items i ON i.id = v.item_id \
         JOIN stores s ON s.id = m.store_id LEFT JOIN employees e ON e.id = m.employee_id \
         WHERE m.business_id = ?1 AND m.created_at >= ?2 AND m.created_at < ?3 \
           AND (?4 IS NULL OR m.store_id = ?4) AND (?5 IS NULL OR m.employee_id = ?5) AND (?6 IS NULL OR m.reason = ?6) \
           AND (?7 = '' OR i.name LIKE ?8 OR v.sku LIKE ?8 OR v.barcode = ?7 OR v.opt1 LIKE ?8 OR v.opt2 LIKE ?8 OR v.opt3 LIKE ?8) \
         ORDER BY m.created_at DESC, m.id DESC LIMIT ?9 OFFSET ?10",
    )
    .bind(biz)
    .bind(range.start)
    .bind(range.end)
    .bind(q.store_id())
    .bind(q.employee_id())
    .bind(reason)
    .bind(&search)
    .bind(format!("%{search}%"))
    .bind(limit)
    .bind(offset)
    .fetch_all(db)
    .await?)
}

fn history_qs(q: &RangeQuery, range: &Range, reason: Option<&str>) -> String {
    let mut s = ui::range_qs(q, range);
    if let Some(r) = reason {
        s.push_str(&format!("&reason={r}"));
    }
    s
}

async fn history(
    ctx: Ctx,
    State(st): State<AppState>,
    Query(q): Query<RangeQuery>,
    Query(x): Query<HistExtra>,
) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let range = Range::from_query(&q, ctx.tz());
    let reason = pick_str(&x.reason, MOVE_REASONS);
    let page = q.page();
    let mut rows = history_rows(&st.db, biz, &q, &range, reason, PAGE + 1, page * PAGE).await?;
    let has_more = rows.len() as i64 > PAGE;
    rows.truncate(PAGE as usize);
    let stores = db::stores(&st.db, biz).await?;
    let emps = db::employees(&st.db, biz).await?;
    // The shared filter bar plus a reason picker and item search, inserted before its Apply button.
    let base_filters = ui::range_filter("/inventory/history", &q, &range, &stores, Some(&emps), false).into_string();
    let extra = html! {
        label { span { (ctx.t("Reason")) }
            select name="reason" {
                option value="" { (ctx.t("All reasons")) }
                @for (k, l) in MOVE_REASONS { option value=(k) selected[reason == Some(*k)] { (ctx.t(l)) } }
            }
        }
        label { span { (ctx.t("Item")) } input type="search" name="search" value=(q.search()) placeholder=(ctx.t("Name or SKU")); }
    }
    .into_string();
    let filters = match base_filters.rfind("<button") {
        Some(i) => format!("{}{}{}", &base_filters[..i], extra, &base_filters[i..]),
        None => base_filters,
    };
    let qstr = history_qs(&q, &range, reason);
    let body = html! {
        div.toolbar {
            span.spacer {}
            a.btn href=(format!("/inventory/history.csv{qstr}")) { (ctx.t("Export CSV")) }
        }
        (PreEscaped(filters))
        @if rows.is_empty() {
            (ui::empty(ctx.t("No stock movements in this period."), None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Date")) } th { (ctx.t("Item")) } th { (ctx.t("Store")) } th { (ctx.t("Employee")) }
                        th { (ctx.t("Reason")) } th.num { (ctx.t("Quantity change")) } th.num { (ctx.t("Stock after")) }
                    } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { (ctx.dt(r.created_at)) }
                                td { (r.v.label()) }
                                td { (r.store) }
                                td { (r.employee.clone().unwrap_or_default()) }
                                td {
                                    @if let Some(href) = ref_link(&r.ref_kind, r.ref_id) {
                                        a href=(href) { (ctx.t(move_label(&r.reason, &r.ref_kind))) }
                                    } @else {
                                        (ctx.t(move_label(&r.reason, &r.ref_kind)))
                                    }
                                }
                                td.num { (signed(r.quantity_change)) }
                                td.num { (fmt_qty(r.stock_after)) }
                            }
                        }
                    }
                }
            }
        }
        (ui::pager(&format!("/inventory/history{qstr}"), page, has_more))
    };
    Ok(ui::page(&ctx, ctx.t("Inventory history"), "/inventory/history", body))
}

async fn history_csv(
    ctx: Ctx,
    State(st): State<AppState>,
    Query(q): Query<RangeQuery>,
    Query(x): Query<HistExtra>,
) -> AppResult<Response> {
    ctx.require("inventory")?;
    let range = Range::from_query(&q, ctx.tz());
    let reason = pick_str(&x.reason, MOVE_REASONS);
    let rows = history_rows(&st.db, ctx.business_id, &q, &range, reason, 100_000, 0).await?;
    let s = |v: &str| v.to_string();
    let mut out = csv::row(&[
        s("Date"),
        s("Item"),
        s("Variant"),
        s("SKU"),
        s("Store"),
        s("Employee"),
        s("Reason"),
        s("Document"),
        s("Change"),
        s("Stock after"),
        s("Unit cost"),
    ]);
    for r in &rows {
        out.push_str(&csv::row(&[
            ctx.dt(r.created_at),
            r.v.item_name.clone(),
            r.v.variant_name(),
            r.v.sku.clone(),
            r.store.clone(),
            r.employee.clone().unwrap_or_default(),
            move_label(&r.reason, &r.ref_kind).to_string(),
            match r.ref_id {
                Some(id) if !r.ref_kind.is_empty() => format!("{} {id}", r.ref_kind),
                _ => String::new(),
            },
            fmt_qty(r.quantity_change),
            fmt_qty(r.stock_after),
            ctx.amount(r.cost),
        ]));
    }
    Ok(csv::download(&format!("inventory-history-{}-{}.csv", range.from_str(), range.to_str()), out))
}

// =====================================================================================================
// Inventory valuation
// =====================================================================================================

#[derive(sqlx::FromRow)]
struct ValRow {
    category: Option<String>,
    price: Option<i64>,
    cost: i64,
    in_stock: f64,
    pos_stock: f64,
    retail: f64,
    is_low: bool,
    #[sqlx(flatten)]
    v: VInfo,
}

struct ValCalc {
    value: i64,
    retail: i64,
    profit: i64,
    margin: Option<f64>,
}

impl ValRow {
    fn calc(&self) -> ValCalc {
        let value = money::round(self.pos_stock * self.cost as f64);
        let retail = money::round(self.retail);
        let profit = retail - value;
        let margin = if retail > 0 { Some(profit as f64 / retail as f64 * 100.0) } else { None };
        ValCalc { value, retail, profit, margin }
    }
}

struct ValFilter {
    store: Option<i64>,
    category: Option<i64>,
    low: bool,
    search: String,
}

impl ValFilter {
    fn from(q: &ListQ) -> Self {
        ValFilter {
            store: opt_id(&q.store),
            category: opt_id(&q.category),
            low: q.low.as_deref().map(|v| !v.is_empty() && v != "0").unwrap_or(false),
            search: q.search().to_string(),
        }
    }
    fn qs(&self) -> String {
        qs(&[
            ("store", opt_s(self.store)),
            ("category", opt_s(self.category)),
            ("low", if self.low { "1".into() } else { String::new() }),
            ("search", self.search.clone()),
        ])
    }
}

async fn valuation_rows(db: &SqlitePool, biz: i64, f: &ValFilter) -> anyhow::Result<Vec<ValRow>> {
    const VS: &str = "FROM variant_stores vs JOIN stores s ON s.id = vs.store_id \
                      WHERE vs.variant_id = v.id AND s.business_id = ?1 AND (?2 IS NULL OR vs.store_id = ?2)";
    let sql = format!(
        "SELECT i.name AS item_name, v.opt1, v.opt2, v.opt3, v.sku, c.name AS category, v.price, \
                CASE WHEN i.is_composite = 1 THEN \
                     CAST(ROUND((SELECT TOTAL(cc.quantity * cv.cost) FROM composite_components cc \
                                 JOIN variants cv ON cv.id = cc.component_variant_id WHERE cc.variant_id = v.id)) AS INTEGER) \
                     ELSE v.cost END AS cost, \
                (SELECT TOTAL(vs.in_stock) {VS}) AS in_stock, \
                (SELECT TOTAL(MAX(vs.in_stock, 0.0)) {VS}) AS pos_stock, \
                (SELECT TOTAL(CASE WHEN vs.in_stock > 0 AND v.price IS NOT NULL \
                                   THEN vs.in_stock * COALESCE(vs.price, v.price) ELSE 0.0 END) {VS}) AS retail, \
                EXISTS (SELECT 1 {VS} AND vs.low_stock IS NOT NULL AND vs.in_stock <= vs.low_stock) AS is_low \
         FROM variants v JOIN items i ON i.id = v.item_id LEFT JOIN categories c ON c.id = i.category_id \
         WHERE i.business_id = ?1 AND i.deleted = 0 AND i.track_stock = 1 AND (?3 IS NULL OR i.category_id = ?3) \
           AND (?4 = '' OR i.name LIKE ?5 OR v.sku LIKE ?5) \
         ORDER BY i.name COLLATE NOCASE, v.sort, v.id"
    );
    let rows = sqlx::query_as::<_, ValRow>(&sql)
        .bind(biz)
        .bind(f.store)
        .bind(f.category)
        .bind(&f.search)
        .bind(format!("%{}%", f.search))
        .fetch_all(db)
        .await?;
    Ok(if f.low { rows.into_iter().filter(|r| r.is_low).collect() } else { rows })
}

async fn valuation(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ListQ>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let biz = ctx.business_id;
    let f = ValFilter::from(&q);
    let rows = valuation_rows(&st.db, biz, &f).await?;
    let calcs: Vec<ValCalc> = rows.iter().map(|r| r.calc()).collect();
    let total_value: i64 = calcs.iter().map(|c| c.value).sum();
    let total_retail: i64 = calcs.iter().map(|c| c.retail).sum();
    let total_profit = total_retail - total_value;
    let margin = if total_retail > 0 { Some(total_profit as f64 / total_retail as f64 * 100.0) } else { None };
    let page = q.page();
    let per = 100usize;
    let start = (page as usize).saturating_mul(per).min(rows.len());
    let end = (start + per).min(rows.len());
    let has_more = end < rows.len();
    let stores = db::stores(&st.db, biz).await?;
    let cats = db::categories(&st.db, biz).await?;
    let qstr = f.qs();
    let body = html! {
        div.toolbar {
            form.filters method="get" action="/inventory/valuation" {
                label { span { (ctx.t("Store")) } select name="store" { (ui::store_options(&stores, f.store, Some(ctx.t("All stores")))) } }
                label { span { (ctx.t("Category")) } select name="category" { (ui::options(&cats, f.category, Some(ctx.t("All categories")))) } }
                label { span { (ctx.t("Search")) } input type="search" name="search" value=(f.search) placeholder=(ctx.t("Name or SKU")); }
                label.check { input type="checkbox" name="low" value="1" checked[f.low]; span { (ctx.t("Low stock only")) } }
                button.btn type="submit" { (ctx.t("Apply")) }
            }
            span.spacer {}
            a.btn href=(format!("/inventory/valuation.csv{qstr}")) { (ctx.t("Export CSV")) }
        }
        div.kpis {
            div.kpi { div.label { (ctx.t("Total inventory value")) } div.value { (ctx.money(total_value)) } }
            div.kpi { div.label { (ctx.t("Total retail value")) } div.value { (ctx.money(total_retail)) } }
            div.kpi { div.label { (ctx.t("Potential profit")) } div.value { (ctx.money(total_profit)) } }
            div.kpi { div.label { (ctx.t("Margin")) } div.value { @if let Some(m) = margin { (fmt_pct(m)) "%" } @else { "—" } } }
        }
        @if rows.is_empty() {
            (ui::empty(if f.low { ctx.t("No items are at or below their low stock level.") } else { ctx.t("No items that track stock match these filters.") }, None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Item")) } th { (ctx.t("Category")) } th.num { (ctx.t("In stock")) } th.num { (ctx.t("Cost")) }
                        th.num { (ctx.t("Inventory value")) } th.num { (ctx.t("Retail value")) } th.num { (ctx.t("Potential profit")) }
                        th.num { (ctx.t("Margin")) }
                    } }
                    tbody {
                        @for (r, c) in rows[start..end].iter().zip(&calcs[start..end]) {
                            tr {
                                td { (r.v.label()) @if r.is_low { " " (badge(ctx.t("Low"), "warn")) } }
                                td { (r.category.clone().unwrap_or_default()) }
                                td.num { (fmt_qty(r.in_stock)) }
                                td.num { (ctx.money(r.cost)) }
                                td.num { (ctx.money(c.value)) }
                                td.num {
                                    @if r.price.is_none() { span.muted title=(ctx.t("Variable price")) { (ctx.t("Variable")) } } @else { (ctx.money(c.retail)) }
                                }
                                td.num { (ctx.money(c.profit)) }
                                td.num { @if let Some(m) = c.margin { (fmt_pct(m)) "%" } @else { "—" } }
                            }
                        }
                    }
                }
            }
        }
        (ui::pager(&format!("/inventory/valuation{qstr}"), page, has_more))
    };
    Ok(ui::page(&ctx, ctx.t("Inventory valuation"), "/inventory/valuation", body))
}

async fn valuation_csv(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ListQ>) -> AppResult<Response> {
    ctx.require("inventory")?;
    let f = ValFilter::from(&q);
    let rows = valuation_rows(&st.db, ctx.business_id, &f).await?;
    let s = |v: &str| v.to_string();
    let mut out = csv::row(&[
        s("Item"),
        s("Variant"),
        s("SKU"),
        s("Category"),
        s("In stock"),
        s("Cost"),
        s("Inventory value"),
        s("Retail value"),
        s("Potential profit"),
        s("Margin %"),
    ]);
    let (mut tv, mut tr) = (0i64, 0i64);
    for r in &rows {
        let c = r.calc();
        tv += c.value;
        tr += c.retail;
        out.push_str(&csv::row(&[
            r.v.item_name.clone(),
            r.v.variant_name(),
            r.v.sku.clone(),
            r.category.clone().unwrap_or_default(),
            fmt_qty(r.in_stock),
            ctx.amount(r.cost),
            ctx.amount(c.value),
            ctx.amount(c.retail),
            ctx.amount(c.profit),
            c.margin.map(fmt_pct).unwrap_or_default(),
        ]));
    }
    let tm = if tr > 0 { fmt_pct((tr - tv) as f64 / tr as f64 * 100.0) } else { String::new() };
    out.push_str(&csv::row(&[
        s("Total"),
        s(""),
        s(""),
        s(""),
        s(""),
        s(""),
        ctx.amount(tv),
        ctx.amount(tr),
        ctx.amount(tr - tv),
        tm,
    ]));
    Ok(csv::download("inventory-valuation.csv", out))
}

/// Malay translations for this module (see src/i18n.rs). Words in `i18n::COMMON` are not repeated here.
pub const MS: crate::i18n::Dict = &[
    // shared helpers
    ("Choose an item…", "Pilih item…"),
    ("+ Add line", "+ Tambah baris"),
    ("There are no composite items that track stock yet.", "Belum ada item komposit yang menjejak stok."),
    ("There are no items that track stock yet.", "Belum ada item yang menjejak stok."),
    ("Create them in Items first.", "Cipta item itu dahulu di bahagian Item."),
    ("Each item can appear only once in a document. Combine the duplicate lines.", "Setiap item hanya boleh muncul sekali dalam satu dokumen. Gabungkan baris yang berulang."),
    ("Enter a valid quantity on every line.", "Masukkan kuantiti yang sah pada setiap baris."),
    ("Quantities must be greater than zero.", "Kuantiti mesti lebih daripada sifar."),
    ("Quantities can't be negative.", "Kuantiti tidak boleh negatif."),
    ("That quantity is too large.", "Kuantiti itu terlalu besar."),
    ("Enter costs as amounts, like 12.50.", "Masukkan kos sebagai amaun, contohnya 12.50."),
    ("Costs can't be negative.", "Kos tidak boleh negatif."),
    ("Add at least one item.", "Tambah sekurang-kurangnya satu item."),
    ("Remove line", "Buang baris"),
    ("Item cost", "Kos item"),
    ("Unit cost", "Kos seunit"),
    ("Amount", "Jumlah"),
    ("SKU", "SKU"),
    ("Line", "Baris"),
    ("Created", "Dicipta"),
    ("Created by", "Dicipta oleh"),
    ("Type", "Jenis"),
    ("All statuses", "Semua status"),
    ("All types", "Semua jenis"),
    ("All categories", "Semua kategori"),
    ("Name or SKU", "Nama atau SKU"),
    ("{} of {}", "{} daripada {}"),
    ("The notes are too long.", "Nota terlalu panjang."),
    ("Choose the store.", "Pilih kedai."),
    ("Choose the source store.", "Pilih kedai sumber."),
    ("Choose the destination store.", "Pilih kedai destinasi."),
    ("Source store", "Kedai sumber"),
    ("Destination store", "Kedai destinasi"),
    ("In stock", "Dalam stok"),
    ("Save draft", "Simpan draf"),
    ("Create", "Cipta"),
    ("Add", "Tambah"),
    ("Send", "Hantar"),
    ("Receive", "Terima"),
    ("Received", "Diterima"),
    ("Import CSV", "Import CSV"),
    ("Items added from CSV: {}.", "Item ditambah daripada CSV: {}."),
    ("Lines skipped: {}.", "Baris dilangkau: {}."),
    ("To add many items at once, save a draft, then use Import CSV on the order's page.", "Untuk menambah banyak item sekali gus, simpan draf dahulu, kemudian guna Import CSV di halaman pesanan."),
    // suppliers
    ("Suppliers", "Pembekal"),
    ("Search suppliers", "Cari pembekal"),
    ("+ Add supplier", "+ Tambah pembekal"),
    ("No suppliers yet. Add the companies you buy stock from.", "Belum ada pembekal. Tambah syarikat tempat anda membeli stok."),
    ("No suppliers match your search.", "Tiada pembekal yang sepadan dengan carian anda."),
    ("Contact person", "Orang untuk dihubungi"),
    ("Website", "Laman web"),
    ("Delete supplier", "Padam pembekal"),
    ("Suppliers used by purchase orders can't be deleted.", "Pembekal yang digunakan dalam pesanan belian tidak boleh dipadam."),
    ("Delete this supplier?", "Padam pembekal ini?"),
    ("New supplier", "Pembekal baharu"),
    ("Edit supplier", "Sunting pembekal"),
    ("Edit supplier: {}", "Sunting pembekal: {}"),
    ("Enter the supplier's name.", "Masukkan nama pembekal."),
    ("Enter a valid email address or leave it empty.", "Masukkan alamat e-mel yang sah atau biarkan kosong."),
    ("One of the fields is too long.", "Salah satu ruangan terlalu panjang."),
    ("{} is used by 1 purchase order and can't be deleted.", "{} digunakan dalam 1 pesanan belian dan tidak boleh dipadam."),
    ("{} is used by {} purchase orders and can't be deleted.", "{} digunakan dalam {} pesanan belian dan tidak boleh dipadam."),
    // purchase orders
    ("Purchase orders", "Pesanan belian"),
    ("Purchase order", "Pesanan belian"),
    ("Purchase order {}", "Pesanan belian {}"),
    ("Purchase order #", "No. pesanan belian"),
    ("Draft", "Draf"),
    ("Pending", "Menunggu"),
    ("Partially received", "Diterima sebahagian"),
    ("Closed", "Ditutup"),
    ("All suppliers", "Semua pembekal"),
    ("Number, supplier, note", "Nombor, pembekal, nota"),
    ("+ Add purchase order", "+ Tambah pesanan belian"),
    ("No purchase orders match these filters.", "Tiada pesanan belian yang sepadan dengan penapis ini."),
    ("No purchase orders yet. Order stock from your suppliers and receive it into a store.", "Belum ada pesanan belian. Pesan stok daripada pembekal anda dan terima ke dalam kedai."),
    ("Expected on", "Dijangka tiba"),
    ("Ordered on", "Tarikh pesanan"),
    ("Ordered by", "Dipesan oleh"),
    ("Ordered", "Dipesan"),
    ("Closed on", "Ditutup pada"),
    ("Closed {}", "Ditutup {}"),
    ("remaining items cancelled", "baki item dibatalkan"),
    ("{} cancelled", "{} dibatalkan"),
    ("Received value", "Nilai diterima"),
    ("Remaining", "Baki"),
    ("Choose a supplier.", "Pilih pembekal."),
    ("Choose a supplier…", "Pilih pembekal…"),
    ("Add a supplier first:", "Tambah pembekal dahulu:"),
    ("Enter the expected date as YYYY-MM-DD.", "Masukkan tarikh jangkaan dalam format YYYY-MM-DD."),
    ("New purchase order", "Pesanan belian baharu"),
    ("Edit purchase order {}", "Sunting pesanan belian {}"),
    ("Unit cost defaults to the item's current cost when left empty.", "Jika dibiarkan kosong, kos seunit mengikut kos semasa item."),
    ("Autofill low stock", "Isi automatik stok rendah"),
    ("Autofill low stock adds this supplier's items that are at or below their low stock level in the destination store.", "Isi automatik stok rendah menambah item pembekal ini yang stoknya pada atau di bawah paras stok rendah di kedai destinasi."),
    ("Low stock items added: {}.", "Item stok rendah ditambah: {}."),
    ("Already on the order: {}.", "Sudah ada dalam pesanan: {}."),
    ("Check the quantities, then save.", "Semak kuantiti, kemudian simpan."),
    ("All low stock items from this supplier are already on the order.", "Semua item stok rendah daripada pembekal ini sudah ada dalam pesanan."),
    ("Nothing from {} needs reordering for {}: no items are at or below their low stock level.", "Tiada item daripada {} yang perlu dipesan semula untuk {}: tiada item pada atau di bawah paras stok rendah."),
    ("Choose a supplier and a destination store first, then use Autofill low stock.", "Pilih pembekal dan kedai destinasi dahulu, kemudian guna Isi automatik stok rendah."),
    ("Only draft and pending purchase orders can be edited.", "Hanya pesanan belian draf atau menunggu boleh disunting."),
    ("This purchase order can no longer be edited.", "Pesanan belian ini tidak boleh disunting lagi."),
    ("Approve", "Luluskan"),
    ("Delete this draft purchase order?", "Padam draf pesanan belian ini?"),
    ("Cancel remaining", "Batalkan baki"),
    ("Close this order and cancel the items not received yet?", "Tutup pesanan ini dan batalkan item yang belum diterima?"),
    ("This purchase order has no items yet. Edit it to add items, or import them from a CSV file.", "Pesanan belian ini belum ada item. Sunting untuk menambah item, atau import daripada fail CSV."),
    ("Only draft purchase orders can be approved.", "Hanya draf pesanan belian boleh diluluskan."),
    ("Only pending or partially received purchase orders can be closed.", "Hanya pesanan belian yang menunggu atau diterima sebahagian boleh ditutup."),
    ("Only draft purchase orders can be deleted.", "Hanya draf pesanan belian boleh dipadam."),
    ("Only pending or partially received purchase orders can be received.", "Hanya pesanan belian yang menunggu atau diterima sebahagian boleh diterima."),
    ("Receive now", "Terima sekarang"),
    ("Receive all remaining", "Terima semua baki"),
    ("Receive {}", "Terima {}"),
    ("Received items are added to the store's stock and update each item's average cost.", "Item yang diterima ditambah ke stok kedai dan mengemas kini kos purata setiap item."),
    ("A line was sent twice.", "Satu baris dihantar dua kali."),
    ("Enter valid quantities.", "Masukkan kuantiti yang sah."),
    ("You can receive at most {} of {}.", "Anda boleh menerima paling banyak {} bagi {}."),
    ("Enter the quantity received for at least one item.", "Masukkan kuantiti diterima bagi sekurang-kurangnya satu item."),
    // print pages
    ("Print or save as PDF", "Cetak atau simpan sebagai PDF"),
    ("To keep a PDF, choose Save as PDF as the printer.", "Untuk menyimpan PDF, pilih Simpan sebagai PDF sebagai pencetak."),
    ("Deliver to", "Hantar ke"),
    ("No items yet.", "Belum ada item."),
    ("Checked", "Disemak"),
    ("Sent by (name, signature, date)", "Dihantar oleh (nama, tandatangan, tarikh)"),
    ("Received by (name, signature, date)", "Diterima oleh (nama, tandatangan, tarikh)"),
    // email
    ("Email to supplier", "E-mel kepada pembekal"),
    ("Email this purchase order to the supplier?", "E-mel pesanan belian ini kepada pembekal?"),
    ("Email this purchase order to {}?", "E-mel pesanan belian ini kepada {}?"),
    ("Purchase order emailed to {}.", "Pesanan belian telah dihantar melalui e-mel kepada {}."),
    ("Email purchase order {}", "E-mel pesanan belian {}"),
    ("Purchase order {} from {}", "Pesanan belian {} daripada {}"),
    ("Hello {},", "Salam sejahtera {},"),
    ("Please find our purchase order {} below.", "Berikut ialah pesanan belian {} daripada kami."),
    ("Please find our purchase order {} below. The order lines are also attached as a CSV file.", "Berikut ialah pesanan belian {} daripada kami. Senarai item pesanan juga dilampirkan sebagai fail CSV."),
    ("…and {} more lines.", "…dan {} baris lagi."),
    ("Thank you.", "Terima kasih."),
    ("{} has no email address yet. Add one to the supplier, or send the order from your own email app.", "{} belum mempunyai alamat e-mel. Tambahkan alamat e-mel pada pembekal, atau hantar pesanan daripada aplikasi e-mel anda sendiri."),
    ("The supplier's email address ({}) doesn't look right. Correct it on the supplier's page, or send the order from your own email app.", "Alamat e-mel pembekal ({}) nampaknya tidak betul. Betulkan di halaman pembekal, atau hantar pesanan daripada aplikasi e-mel anda sendiri."),
    ("Email sending isn't set up on this server yet, so Sini Mart can't send the order itself. Send it from your own email app instead.", "Penghantaran e-mel belum disediakan pada pelayan ini, jadi Sini Mart tidak dapat menghantar pesanan sendiri. Hantar daripada aplikasi e-mel anda sendiri."),
    ("SMTP_TLS must be starttls, tls or none.", "SMTP_TLS mesti starttls, tls atau none."),
    ("SMTP_PORT must be a port number.", "SMTP_PORT mesti nombor port."),
    ("Email sending is set up incorrectly: {}", "Tetapan penghantaran e-mel tidak betul: {}"),
    ("Email sending is set up incorrectly: SMTP_FROM isn't a valid email address.", "Tetapan penghantaran e-mel tidak betul: SMTP_FROM bukan alamat e-mel yang sah."),
    ("The email couldn't be prepared: {}", "E-mel tidak dapat disediakan: {}"),
    ("The email couldn't be sent: {}", "E-mel tidak dapat dihantar: {}"),
    ("Send it from your email app", "Hantar daripada aplikasi e-mel anda"),
    ("This opens a new email to the supplier with the subject and a summary of the order filled in. To attach a PDF, open the print page and save it as a PDF first.", "Ini membuka e-mel baharu kepada pembekal dengan subjek dan ringkasan pesanan sudah diisi. Untuk melampirkan PDF, buka halaman cetak dan simpan sebagai PDF dahulu."),
    ("Open in email app", "Buka dalam aplikasi e-mel"),
    ("Try again", "Cuba lagi"),
    ("Email text", "Teks e-mel"),
    ("To send emails straight from Sini Mart, the server administrator sets SMTP_HOST, SMTP_PORT, SMTP_USERNAME, SMTP_PASSWORD and SMTP_FROM.", "Untuk menghantar e-mel terus dari Sini Mart, pentadbir pelayan perlu menetapkan SMTP_HOST, SMTP_PORT, SMTP_USERNAME, SMTP_PASSWORD dan SMTP_FROM."),
    // CSV import
    ("No SKU or barcode.", "Tiada SKU atau kod bar."),
    ("The quantity must be a number greater than zero.", "Kuantiti mesti nombor yang lebih daripada sifar."),
    ("The cost isn't a valid amount.", "Kos bukan amaun yang sah."),
    ("No item has this SKU or barcode.", "Tiada item dengan SKU atau kod bar ini."),
    ("This item doesn't track stock.", "Item ini tidak menjejak stok."),
    ("More than one item has this SKU or barcode.", "Lebih daripada satu item mempunyai SKU atau kod bar ini."),
    ("Choose a CSV file or paste CSV text.", "Pilih fail CSV atau tampal teks CSV."),
    ("The CSV text is too large (at most 1 MB).", "Teks CSV terlalu besar (maksimum 1 MB)."),
    ("The CSV text has too many lines (at most 5,000).", "Teks CSV mempunyai terlalu banyak baris (maksimum 5,000)."),
    ("The upload couldn't be read. Try again.", "Fail yang dimuat naik tidak dapat dibaca. Cuba lagi."),
    ("Import lines into {}", "Import baris ke dalam {}"),
    ("Add items from a CSV file or from text you paste, one item per line:", "Tambah item daripada fail CSV atau teks yang anda tampal, satu item bagi setiap baris:"),
    ("Columns: SKU (or barcode), quantity and, optionally, unit cost. The header line is optional.", "Lajur: SKU (atau kod bar), kuantiti dan, jika perlu, kos seunit. Baris tajuk adalah pilihan."),
    ("Lines without a cost use the item's current cost.", "Baris tanpa kos menggunakan kos semasa item."),
    ("Transfers don't use a cost column; it is ignored.", "Pindahan tidak menggunakan lajur kos; lajur itu diabaikan."),
    ("Items already on the order get the imported quantity added to their line.", "Bagi item yang sudah ada dalam pesanan, kuantiti yang diimport ditambah pada barisnya."),
    ("You can also copy the columns from a spreadsheet and paste them here.", "Anda juga boleh menyalin lajur daripada hamparan dan menampalnya di sini."),
    ("You'll see a preview before anything is added.", "Anda akan melihat pratonton sebelum apa-apa ditambah."),
    ("CSV file", "Fail CSV"),
    ("Or paste CSV text", "Atau tampal teks CSV"),
    ("CSV text", "Teks CSV"),
    ("Preview", "Pratonton"),
    ("Preview again", "Pratonton semula"),
    ("Items to add", "Item untuk ditambah"),
    ("Lines skipped", "Baris dilangkau"),
    ("Amount added", "Amaun ditambah"),
    ("Lines that can't be added", "Baris yang tidak dapat ditambah"),
    ("These lines are skipped. Correct them in the text below and preview again, or add the other items without them.", "Baris ini akan dilangkau. Betulkan dalam teks di bawah dan pratonton semula, atau tambah item lain tanpanya."),
    ("Text", "Teks"),
    ("Problem", "Masalah"),
    ("None of the lines match an item that tracks stock, so there is nothing to add.", "Tiada baris yang sepadan dengan item yang menjejak stok, jadi tiada apa untuk ditambah."),
    ("Source stock", "Stok sumber"),
    ("On the order now", "Dalam pesanan sekarang"),
    ("After import", "Selepas import"),
    ("Add items ({})", "Tambah item ({})"),
    ("Lines can only be imported into draft or pending purchase orders.", "Baris hanya boleh diimport ke dalam pesanan belian draf atau menunggu."),
    ("Lines can only be imported into draft transfer orders.", "Baris hanya boleh diimport ke dalam draf pesanan pindahan."),
    ("The CSV text changed after the preview. Check this preview, then add the items.", "Teks CSV berubah selepas pratonton. Semak pratonton ini, kemudian tambah item."),
    // transfer orders
    ("Transfer orders", "Pesanan pindahan"),
    ("Transfer order", "Pesanan pindahan"),
    ("Transfer order {}", "Pesanan pindahan {}"),
    ("Transfer order #", "No. pesanan pindahan"),
    ("In transit", "Dalam perjalanan"),
    ("+ Add transfer order", "+ Tambah pesanan pindahan"),
    ("Transfers move stock between stores. Add a second store to use them:", "Pindahan memindahkan stok antara kedai. Tambah kedai kedua untuk menggunakannya:"),
    ("Settings → Stores", "Tetapan → Kedai"),
    ("No transfer orders match these filters.", "Tiada pesanan pindahan yang sepadan dengan penapis ini."),
    ("No transfer orders yet.", "Belum ada pesanan pindahan."),
    ("New transfer order", "Pesanan pindahan baharu"),
    ("Edit transfer order {}", "Sunting pesanan pindahan {}"),
    ("You need at least two stores to transfer stock. Add one in", "Anda memerlukan sekurang-kurangnya dua kedai untuk memindahkan stok. Tambah kedai di"),
    ("Save and send", "Simpan dan hantar"),
    ("The source and destination stores must be different.", "Kedai sumber dan kedai destinasi mesti berbeza."),
    ("Only draft transfer orders can be sent.", "Hanya draf pesanan pindahan boleh dihantar."),
    ("Only transfer orders in transit can be received.", "Hanya pesanan pindahan dalam perjalanan boleh diterima."),
    ("This transfer order has no items.", "Pesanan pindahan ini tiada item."),
    ("Only draft transfer orders can be edited.", "Hanya draf pesanan pindahan boleh disunting."),
    ("Only draft transfer orders can be deleted.", "Hanya draf pesanan pindahan boleh dipadam."),
    ("Delete this draft transfer order?", "Padam draf pesanan pindahan ini?"),
    ("Send this transfer? The items are removed from the source store's stock.", "Hantar pindahan ini? Item akan ditolak daripada stok kedai sumber."),
    ("Receive this transfer? The items are added to the destination store's stock.", "Terima pindahan ini? Item akan ditambah ke stok kedai destinasi."),
    ("This transfer order has no items yet. Edit it to add items, or import them from a CSV file.", "Pesanan pindahan ini belum ada item. Sunting untuk menambah item, atau import daripada fail CSV."),
    ("Source stock now", "Stok sumber sekarang"),
    ("Destination stock now", "Stok destinasi sekarang"),
    // stock adjustments
    ("Stock adjustments", "Pelarasan stok"),
    ("Stock adjustment {}", "Pelarasan stok {}"),
    ("New stock adjustment", "Pelarasan stok baharu"),
    ("+ Add stock adjustment", "+ Tambah pelarasan stok"),
    ("No stock adjustments match these filters.", "Tiada pelarasan stok yang sepadan dengan penapis ini."),
    ("No stock adjustments yet. Record received items, losses, damage or recounts here.", "Belum ada pelarasan stok. Rekod item diterima, kehilangan, kerosakan atau kiraan semula di sini."),
    ("Adjustment #", "No. pelarasan"),
    ("Reason", "Sebab"),
    ("All reasons", "Semua sebab"),
    ("Receive items", "Terima item"),
    ("Loss", "Kehilangan"),
    ("Damage", "Kerosakan"),
    ("Quantity change", "Perubahan kuantiti"),
    ("Receive items: quantity added, at the cost given (defaults to the item's cost; updates the average cost).", "Terima item: kuantiti ditambah pada kos yang diberi (lalai kepada kos item; mengemas kini kos purata)."),
    ("Loss and Damage: quantity removed. Inventory count: the counted stock, which becomes the new stock level.", "Kehilangan dan Kerosakan: kuantiti ditolak. Kiraan inventori: stok yang dikira, yang menjadi paras stok baharu."),
    ("Cost (receive only)", "Kos (terima sahaja)"),
    ("Adjust stock", "Laraskan stok"),
    ("Choose a reason.", "Pilih sebab."),
    ("Adjusted by", "Dilaraskan oleh"),
    ("Value of change", "Nilai perubahan"),
    ("Stock after", "Stok selepas"),
    // inventory counts
    ("Inventory counts", "Kiraan inventori"),
    ("Inventory count", "Kiraan inventori"),
    ("Inventory count {}", "Kiraan inventori {}"),
    ("New inventory count", "Kiraan inventori baharu"),
    ("+ Add inventory count", "+ Tambah kiraan inventori"),
    ("No inventory counts match these filters.", "Tiada kiraan inventori yang sepadan dengan penapis ini."),
    ("No inventory counts yet. Count your stock and correct the levels in one step.", "Belum ada kiraan inventori. Kira stok anda dan betulkan parasnya dalam satu langkah."),
    ("Count #", "No. kiraan"),
    ("Full", "Penuh"),
    ("Partial", "Separa"),
    ("In progress", "Sedang berjalan"),
    ("Completed", "Selesai"),
    ("Counted", "Dikira"),
    ("Full: every item that tracks stock", "Penuh: semua item yang menjejak stok"),
    ("Partial: only the items below", "Separa: hanya item di bawah"),
    ("Items for a partial count", "Item untuk kiraan separa"),
    ("The expected stock is taken from the store's current stock when the count is created.", "Stok jangkaan diambil daripada stok semasa kedai ketika kiraan dicipta."),
    ("Create count", "Cipta kiraan"),
    ("Choose full or partial.", "Pilih penuh atau separa."),
    ("There are no items that track stock to count.", "Tiada item yang menjejak stok untuk dikira."),
    ("Items counted", "Item dikira"),
    ("Difference", "Perbezaan"),
    ("Cost difference", "Perbezaan kos"),
    ("Expected stock", "Stok jangkaan"),
    ("Not counted", "Belum dikira"),
    ("Remove uncounted lines", "Buang baris yang belum dikira"),
    ("Remove every line that has no counted quantity from this count?", "Buang semua baris tanpa kuantiti dikira daripada kiraan ini?"),
    ("Delete this inventory count?", "Padam kiraan inventori ini?"),
    ("{} of {} items counted.", "{} daripada {} item telah dikira."),
    ("Lines left empty are not changed when the count is completed.", "Baris yang dibiarkan kosong tidak diubah apabila kiraan diselesaikan."),
    ("No items on this count yet. Add them below.", "Belum ada item dalam kiraan ini. Tambah di bawah."),
    ("Complete the count? Stock levels are set to the counted quantities.", "Selesaikan kiraan? Paras stok akan ditetapkan kepada kuantiti yang dikira."),
    ("Complete", "Selesaikan"),
    ("Remove this item from the count?", "Buang item ini daripada kiraan?"),
    ("Add items to this count", "Tambah item ke kiraan ini"),
    ("The expected stock is the store's stock at the moment the item is added.", "Stok jangkaan ialah stok kedai pada saat item ditambah."),
    ("Save the quantities you've entered before searching.", "Simpan kuantiti yang telah dimasukkan sebelum membuat carian."),
    ("Item name, SKU or barcode", "Nama item, SKU atau kod bar"),
    ("No other items that track stock match your search.", "Tiada item lain yang menjejak stok sepadan dengan carian anda."),
    ("Counted (optional)", "Dikira (pilihan)"),
    ("Enter valid counted quantities.", "Masukkan kuantiti dikira yang sah."),
    ("Counted quantities can't be negative.", "Kuantiti dikira tidak boleh negatif."),
    ("This count is completed and can't be changed.", "Kiraan ini sudah selesai dan tidak boleh diubah."),
    ("Enter at least one counted quantity before completing the count.", "Masukkan sekurang-kurangnya satu kuantiti dikira sebelum menyelesaikan kiraan."),
    ("Choose an item to add.", "Pilih item untuk ditambah."),
    ("This item is already on the count.", "Item ini sudah ada dalam kiraan."),
    ("Only lines without a counted quantity can be removed. Clear the quantity and save first.", "Hanya baris tanpa kuantiti dikira boleh dibuang. Kosongkan kuantiti dan simpan dahulu."),
    ("Completed counts can't be deleted.", "Kiraan yang sudah selesai tidak boleh dipadam."),
    // productions
    ("Productions", "Pengeluaran"),
    ("Production", "Pengeluaran"),
    ("Production {}", "Pengeluaran {}"),
    ("Production #", "No. pengeluaran"),
    ("Disassembly", "Leraian"),
    ("New production", "Pengeluaran baharu"),
    ("+ Add production", "+ Tambah pengeluaran"),
    ("No productions match these filters.", "Tiada pengeluaran yang sepadan dengan penapis ini."),
    ("No productions yet. Make composite items from their components, or take them apart again.", "Belum ada pengeluaran. Hasilkan item komposit daripada komponennya, atau leraikan semula."),
    ("Composite items", "Item komposit"),
    ("Production adds the composite item's stock and removes its components. Disassembly does the reverse.", "Pengeluaran menambah stok item komposit dan menolak komponennya. Leraian melakukan sebaliknya."),
    ("Choose production or disassembly.", "Pilih pengeluaran atau leraian."),
    ("Produced", "Dihasilkan"),
    ("Disassembled", "Dileraikan"),
    ("Stock changes", "Perubahan stok"),
    // inventory history
    ("Inventory history", "Sejarah inventori"),
    ("No stock movements in this period.", "Tiada pergerakan stok dalam tempoh ini."),
    ("Sale", "Jualan"),
    ("Refund", "Bayaran balik"),
    ("Transfer out", "Pindahan keluar"),
    ("Transfer in", "Pindahan masuk"),
    ("Item edit", "Suntingan item"),
    ("Inventory count (adjustment)", "Kiraan inventori (pelarasan)"),
    ("Other", "Lain-lain"),
    // inventory valuation
    ("Inventory valuation", "Penilaian inventori"),
    ("Low stock only", "Stok rendah sahaja"),
    ("Total inventory value", "Jumlah nilai inventori"),
    ("Total retail value", "Jumlah nilai runcit"),
    ("Potential profit", "Potensi keuntungan"),
    ("Margin", "Margin"),
    ("No items are at or below their low stock level.", "Tiada item pada atau di bawah paras stok rendah."),
    ("No items that track stock match these filters.", "Tiada item yang menjejak stok sepadan dengan penapis ini."),
    ("Inventory value", "Nilai inventori"),
    ("Retail value", "Nilai runcit"),
    ("Low", "Rendah"),
    ("Variable price", "Harga berubah-ubah"),
    ("Variable", "Berubah-ubah"),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(t: &str) -> CsvParsed {
        parse_import_csv(t, 2).unwrap()
    }

    #[test]
    fn csv_fields_handle_quotes_and_delimiters() {
        assert_eq!(csv_fields(r#"A-1, 3 ,"4,50""#, ','), vec!["A-1", "3", "4,50"]);
        assert_eq!(csv_fields(r#""say ""hi""",2"#, ','), vec![r#"say "hi""#, "2"]);
        assert_eq!(csv_fields("A\t2\t1.5", '\t'), vec!["A", "2", "1.5"]);
        assert_eq!(csv_fields("", ','), vec![""]);
        assert_eq!(csv_delimiter("A\t1"), '\t');
        assert_eq!(csv_delimiter("A;1;2.5"), ';');
        assert_eq!(csv_delimiter("A,1"), ',');
    }

    #[test]
    fn csv_without_header() {
        let p = parse("SKU-1,12,4.50\nSKU-2,3\n");
        assert!(!p.header);
        assert_eq!(
            p.rows[0],
            CsvRow { line: 1, text: "SKU-1,12,4.50".into(), code: "SKU-1".into(), qty: 12.0, cost: Some(450) }
        );
        assert_eq!((p.rows[1].code.as_str(), p.rows[1].qty, p.rows[1].cost), ("SKU-2", 3.0, None));
        assert!(p.skipped.is_empty());
    }

    #[test]
    fn csv_problems_keep_their_line_numbers() {
        let p = parse("\u{feff}SKU,Quantity,Cost\n\nA,2,RM 1.20\n,5\nB,zero\nC,-1\nD,1,abc\nE,0\nF,1.5,\n");
        assert!(p.header);
        let ok: Vec<(usize, &str, f64, Option<i64>)> = p.rows.iter().map(|r| (r.line, r.code.as_str(), r.qty, r.cost)).collect();
        assert_eq!(ok, vec![(3, "A", 2.0, Some(120)), (9, "F", 1.5, None)]);
        let bad: Vec<(usize, CsvProblem)> = p.skipped.iter().map(|s| (s.line, s.problem)).collect();
        assert_eq!(
            bad,
            vec![
                (4, CsvProblem::NoSku),
                (5, CsvProblem::BadQty),
                (6, CsvProblem::BadQty),
                (7, CsvProblem::BadCost),
                (8, CsvProblem::BadQty)
            ]
        );
        assert_eq!(p.skipped[1].text, "B,zero");
    }

    #[test]
    fn csv_header_picks_columns_by_name() {
        // A purchase order's email attachment imports back.
        let p = parse("SKU,Item,Variant,Quantity,Received,Unit cost,Amount\nA-1,Kopi,,24,0,18.50,444.00\n");
        assert_eq!((p.rows[0].code.as_str(), p.rows[0].qty, p.rows[0].cost), ("A-1", 24.0, Some(1850)));
        // Other column order, semicolons, no cost column.
        let p = parse("qty;barcode\n6;9556001\n");
        assert_eq!((p.rows[0].code.as_str(), p.rows[0].qty, p.rows[0].cost), ("9556001", 6.0, None));
    }

    #[test]
    fn csv_pasted_from_a_spreadsheet() {
        let p = parse("A-1\t10\nA-2\t2\t3\n");
        assert_eq!(p.rows.len(), 2);
        assert_eq!(p.rows[1].cost, Some(300));
    }

    #[test]
    fn csv_limits() {
        assert_eq!(parse_import_csv(" \n\n", 2), Err(CsvError::Empty));
        assert_eq!(parse_import_csv(&"A,1\n".repeat(IMPORT_MAX_ROWS + 2), 2), Err(CsvError::TooManyRows));
        assert_eq!(parse_import_csv(&"x".repeat(IMPORT_MAX_BYTES + 1), 2), Err(CsvError::TooLarge));
    }

    #[test]
    fn matching_merges_lines_and_reports_problems() {
        let m = VariantMatcher::new(vec![
            (1, "KOPI-1".into(), "9550001".into(), true),
            (2, "TEH-1".into(), String::new(), true),
            (3, "BAG".into(), String::new(), false),
            (4, String::new(), "9559999".into(), true),
            (5, String::new(), "9559999".into(), true),
        ]);
        let p = parse("kopi-1,2,1.00\n9550001,3\nTEH-1,1\nBAG,1\nNOPE,1\n9559999,1\nKOPI-1,1,1.20\n");
        let plan = plan_import(p, &m);
        assert_eq!(
            plan.rows,
            vec![
                PlanRow { lines: vec![1, 2, 7], variant_id: 1, qty: 6.0, cost: Some(120) },
                PlanRow { lines: vec![3], variant_id: 2, qty: 1.0, cost: None },
            ]
        );
        let bad: Vec<(usize, CsvProblem)> = plan.skipped.iter().map(|s| (s.line, s.problem)).collect();
        assert_eq!(bad, vec![(4, CsvProblem::NotTracked), (5, CsvProblem::NotFound), (6, CsvProblem::Ambiguous)]);
    }

    #[test]
    fn reorder_quantities() {
        assert_eq!(reorder_qty(3.0, 5.0, Some(20.0)), 17.0);
        assert_eq!(reorder_qty(3.0, 5.0, None), 3.0);
        assert_eq!(reorder_qty(-2.0, 0.0, None), 3.0);
        assert_eq!(reorder_qty(5.0, 5.0, Some(4.0)), 1.0);
        assert_eq!(reorder_qty(0.25, 1.0, Some(1.5)), 1.25);
    }

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    #[test]
    fn smtp_settings_from_environment() {
        assert!(smtp_config_from(env_of(&[])).unwrap().is_none());
        assert!(smtp_config_from(env_of(&[("SMTP_HOST", "smtp.example.com")])).unwrap().is_none());
        let c = smtp_config_from(env_of(&[("SMTP_HOST", "smtp.example.com"), ("SMTP_FROM", "po@example.com")])).unwrap().unwrap();
        assert_eq!((c.host.as_str(), c.port, c.tls, c.username.is_none()), ("smtp.example.com", 587, SmtpTls::StartTls, true));
        let c = smtp_config_from(env_of(&[("SMTP_HOST", "h"), ("SMTP_FROM", "f@x.my"), ("SMTP_TLS", "tls")])).unwrap().unwrap();
        assert_eq!((c.port, c.tls), (465, SmtpTls::Wrapper));
        let c = smtp_config_from(env_of(&[
            ("SMTP_HOST", "h"),
            ("SMTP_FROM", "f@x.my"),
            ("SMTP_TLS", "none"),
            ("SMTP_PORT", "2525"),
            ("SMTP_USERNAME", "u"),
            ("SMTP_PASSWORD", "p w"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!((c.port, c.tls, c.username.as_deref(), c.password.as_str()), (2525, SmtpTls::Plain, Some("u"), "p w"));
        assert_eq!(smtp_config_from(env_of(&[("SMTP_HOST", "h"), ("SMTP_FROM", "f@x.my"), ("SMTP_PORT", "x")])).err(), Some(SmtpSetupError::BadPort));
        assert_eq!(smtp_config_from(env_of(&[("SMTP_HOST", "h"), ("SMTP_FROM", "f@x.my"), ("SMTP_TLS", "yes")])).err(), Some(SmtpSetupError::BadTls));
    }

    #[test]
    fn mailto_links() {
        assert_eq!(mailto("a@b.com", "PO 1", "x\ny"), "mailto:a@b.com?subject=PO%201&body=x%0D%0Ay");
        assert!(mailto("", "S", "B").starts_with("mailto:?subject=S&body=B"));
        assert_eq!(fnv(""), "cbf29ce484222325");
        assert_ne!(fnv("a"), fnv("b"));
    }

    /// This file's code, without the Malay table and these tests.
    fn code_part() -> &'static str {
        let src = include_str!("inventory.rs");
        &src[..src.find("pub const MS: crate::i18n::Dict").expect("MS table")]
    }

    /// Keys of `i18n::COMMON` (read from its source; empty if the table moved).
    fn common_keys() -> Vec<&'static str> {
        let src = include_str!("../i18n.rs");
        let Some(start) = src.find("const COMMON: Dict = &[") else { return Vec::new() };
        let block = &src[start..];
        let block = &block[..block.find("];").unwrap_or(block.len())];
        block.split("(\"").skip(1).filter_map(|s| s.find('"').map(|e| &s[..e])).collect()
    }

    /// String literals passed to `ctx.t(..)` / `ctx.tf(..)`.
    fn literal_keys(code: &'static str) -> Vec<&'static str> {
        let mut out = Vec::new();
        for pat in ["ctx.t(", "ctx.tf("] {
            let mut rest = code;
            while let Some(i) = rest.find(pat) {
                rest = rest[i + pat.len()..].trim_start();
                if let Some(s) = rest.strip_prefix('"') {
                    let b = s.as_bytes();
                    let mut end = 0;
                    while end < b.len() && !(b[end] == b'"' && (end == 0 || b[end - 1] != b'\\')) {
                        end += 1;
                    }
                    out.push(&s[..end]);
                    rest = &s[end..];
                }
            }
        }
        out
    }

    #[test]
    fn every_text_has_a_malay_translation() {
        let common = common_keys();
        let ms: HashSet<&str> = MS.iter().map(|(en, _)| *en).collect();
        let mut keys = literal_keys(code_part());
        assert!(keys.len() > 200, "the scanner found too few keys");
        for list in [PO_STATUSES, TO_STATUSES, ADJ_REASONS, CNT_KINDS, CNT_STATUSES, PROD_KINDS, MOVE_REASONS] {
            keys.extend(list.iter().map(|(_, l)| *l));
        }
        keys.extend(["Purchase order", "Inventory count (adjustment)", "Other"]);
        let missing: Vec<&str> = keys
            .into_iter()
            .filter(|k| !ms.contains(k) && !common.contains(k) && crate::i18n::tr("ms", k) == *k)
            .collect();
        assert!(missing.is_empty(), "no Malay translation for: {missing:#?}");
    }

    #[test]
    fn malay_table_is_clean() {
        let code = code_part();
        let common = common_keys();
        let mut seen = HashSet::new();
        for (en, ms) in MS {
            assert!(seen.insert(*en), "duplicate key {en:?}");
            assert!(!common.contains(en), "{en:?} is already in i18n::COMMON");
            assert!(!ms.trim().is_empty(), "blank translation for {en:?}");
            assert_eq!(en.matches("{}").count(), ms.matches("{}").count(), "placeholders differ for {en:?}");
            assert!(code.contains(&format!("\"{en}\"")), "unused key {en:?}");
        }
    }
}
