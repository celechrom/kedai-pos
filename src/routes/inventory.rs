//! Inventory: suppliers, purchase orders, transfer orders, stock adjustments, inventory counts,
//! productions, inventory history and inventory valuation.
//!
//! Every stock change goes through `crate::stock` inside a transaction and fires `inventory.updated`.

use std::collections::{HashMap, HashSet};

use axum::{
    extract::{Path, Query, State},
    response::{Html, Redirect, Response},
    routing::{get, post},
    Router,
};
use axum_extra::extract::Form;
use maud::{html, Markup, PreEscaped};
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
        // transfer orders
        .route("/inventory/transfers", get(to_list).post(to_create))
        .route("/inventory/transfers/new", get(to_new))
        .route("/inventory/transfers/{id}", get(to_detail))
        .route("/inventory/transfers/{id}/edit", get(to_edit).post(to_update))
        .route("/inventory/transfers/{id}/send", post(to_send))
        .route("/inventory/transfers/{id}/receive", post(to_receive))
        .route("/inventory/transfers/{id}/delete", post(to_delete))
        // stock adjustments
        .route("/inventory/adjustments", get(adj_list).post(adj_create))
        .route("/inventory/adjustments/new", get(adj_new))
        .route("/inventory/adjustments/{id}", get(adj_detail))
        // inventory counts
        .route("/inventory/counts", get(cnt_list).post(cnt_create))
        .route("/inventory/counts/new", get(cnt_new))
        .route("/inventory/counts/{id}", get(cnt_detail).post(cnt_save))
        .route("/inventory/counts/{id}/delete", post(cnt_delete))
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

fn label_of(v: &str, list: &[(&'static str, &'static str)]) -> String {
    list.iter().find(|(k, _)| *k == v).map(|(_, l)| l.to_string()).unwrap_or_else(|| v.to_string())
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

/// Small key/value block for document headers.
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
            option value="" { "Choose an item…" }
            @for p in picks {
                option value=(p.variant_id) selected[selected == Some(p.variant_id)]
                    data-cost=(ctx.amount(p.cost))
                    data-stock=[stock.map(|m| m.get(&p.variant_id).cloned().unwrap_or_default())] { (p.label()) }
            }
        }
    }
}

/// Line editor markup (see CONVENTIONS.md): rows, an empty template row and the add button.
fn line_editor(headers: &[&str], rows: Vec<Markup>, template: Markup) -> Markup {
    html! {
        div data-line-editor {
            div.table-wrap {
                table.data data-lines {
                    thead { tr { @for h in headers { th { (h) } } th {} } }
                    tbody { @for r in rows { (r) } }
                }
            }
            template data-line-template { (template) }
            p { button.btn type="button" data-add-line { "+ Add line" } }
        }
    }
}

fn no_items_notice(picks: &[VariantPick], what: &str) -> Markup {
    html! {
        @if picks.is_empty() {
            p.notice { "There are no " (what) " yet. Create them in " a href="/items" { "Items" } " first." }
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
/// item ids must be in `allowed` (else 404).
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
            return Err(bad("Each item can appear only once in a document. Combine the duplicate lines."));
        }
        let qty = if rule == QtyRule::None {
            0.0
        } else {
            let q = qtys.get(i).map(String::as_str).unwrap_or("");
            let q = parse_qty(q).ok_or_else(|| bad("Enter a valid quantity on every line."))?;
            if rule == QtyRule::Positive && q <= 0.0 {
                return Err(bad("Quantities must be greater than zero."));
            }
            if q < 0.0 {
                return Err(bad("Quantities can't be negative."));
            }
            if q > MAX_QTY {
                return Err(bad("That quantity is too large."));
            }
            q
        };
        let cost = match costs.get(i).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            None => None,
            Some(s) => {
                let c = ctx.parse_money(s).ok_or_else(|| bad("Enter costs as amounts, like 12.50."))?;
                if c < 0 {
                    return Err(bad("Costs can't be negative."));
                }
                Some(c)
            }
        };
        out.push(LineIn { variant_id: vid, qty, cost });
    }
    if out.is_empty() {
        return Err(bad("Add at least one item."));
    }
    Ok(out)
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

async fn require_store(db: &SqlitePool, biz: i64, raw: &str, what: &str) -> AppResult<i64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(bad(format!("Choose the {what}.")));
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
                input type="search" name="search" value=(search) placeholder="Search suppliers";
                " "
                button.btn type="submit" { "Search" }
            }
            span.spacer {}
            a.btn.primary href="/inventory/suppliers/new" { "+ Add supplier" }
        }
        @if rows.is_empty() {
            @if search.is_empty() {
                (ui::empty("No suppliers yet. Add the companies you buy stock from.", Some(("+ Add supplier", "/inventory/suppliers/new"))))
            } @else {
                (ui::empty("No suppliers match your search.", None))
            }
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr { th { "Name" } th { "Contact" } th { "Phone" } th { "Email" } th.num { "Purchase orders" } } }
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
    Ok(ui::page(&ctx, "Suppliers", "/inventory/suppliers", body))
}

fn supplier_form(s: Option<&Supplier>) -> Markup {
    let v = |f: fn(&Supplier) -> &str| s.map(f).unwrap_or("").to_string();
    let action = s.map(|s| format!("/inventory/suppliers/{}", s.id)).unwrap_or_else(|| "/inventory/suppliers".into());
    html! {
        div.card {
            form.stack method="post" action=(action) {
                label.field { span { "Name" } input name="name" value=(v(|s| &s.name)) required maxlength="200" autofocus; }
                div.grid2 {
                    label.field { span { "Contact person" } input name="contact" value=(v(|s| &s.contact)) maxlength="200"; }
                    label.field { span { "Email" } input type="email" name="email" value=(v(|s| &s.email)) maxlength="200"; }
                }
                div.grid2 {
                    label.field { span { "Phone" } input name="phone" value=(v(|s| &s.phone)) maxlength="100"; }
                    label.field { span { "Website" } input name="website" value=(v(|s| &s.website)) maxlength="300"; }
                }
                label.field { span { "Address" } textarea name="address" rows="2" maxlength="1000" { (v(|s| &s.address)) } }
                label.field { span { "Note" } textarea name="note" rows="3" maxlength="2000" { (v(|s| &s.note)) } }
                div.form-actions {
                    button.btn.primary type="submit" { "Save" }
                    a.btn href="/inventory/suppliers" { "Cancel" }
                }
            }
        }
        @if let Some(s) = s {
            div.card {
                h2 { "Delete supplier" }
                p.muted { "Suppliers used by purchase orders can't be deleted." }
                (ui::post_button(&format!("/inventory/suppliers/{}/delete", s.id), "Delete supplier", "danger", Some("Delete this supplier?")))
            }
        }
    }
}

async fn supplier_new(ctx: Ctx) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    Ok(ui::page(&ctx, "New supplier", "/inventory/suppliers", supplier_form(None)))
}

async fn supplier_edit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let s = load_supplier(&st.db, ctx.business_id, id).await?;
    Ok(ui::page(&ctx, &format!("Edit supplier: {}", s.name), "/inventory/suppliers", supplier_form(Some(&s))))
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
    fn validate(&self) -> AppResult<()> {
        if self.name.trim().is_empty() {
            return Err(bad("Enter the supplier's name."));
        }
        let email = self.email.trim();
        if !email.is_empty() && !email.contains('@') {
            return Err(bad("Enter a valid email address or leave it empty."));
        }
        let long = [&self.name, &self.contact, &self.email, &self.phone, &self.website].iter().any(|s| s.len() > 300)
            || self.address.len() > 1000
            || self.note.len() > 2000;
        if long {
            return Err(bad("One of the fields is too long."));
        }
        Ok(())
    }
}

async fn supplier_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<SupplierForm>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    f.validate()?;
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
    f.validate()?;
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
    if used > 0 {
        return Err(bad(format!(
            "{} is used by {used} purchase order{} and can't be deleted.",
            s.name,
            if used == 1 { "" } else { "s" }
        )));
    }
    sqlx::query("DELETE FROM suppliers WHERE id = ? AND business_id = ?").bind(id).bind(ctx.business_id).execute(&st.db).await?;
    Ok(Redirect::to("/inventory/suppliers"))
}

// =====================================================================================================
// Purchase orders
// =====================================================================================================

const PO_STATUSES: &[(&str, &str)] =
    &[("draft", "Draft"), ("pending", "Pending"), ("partial", "Partially received"), ("closed", "Closed")];

fn po_badge(s: &str) -> Markup {
    let class = match s {
        "pending" => "accent",
        "partial" => "warn",
        "closed" => "ok",
        _ => "",
    };
    badge(&label_of(s, PO_STATUSES), class)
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
}

async fn load_po(db: &SqlitePool, biz: i64, id: i64) -> AppResult<Po> {
    sqlx::query_as::<_, Po>(
        "SELECT p.id, p.number, p.supplier_id, p.store_id, p.status, p.expected_on, p.notes, p.created_at, p.closed_at, \
                s.name AS supplier, st.name AS store, e.name AS creator \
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
                label { span { "Status" }
                    select name="status" {
                        option value="" { "All statuses" }
                        @for (k, l) in PO_STATUSES { option value=(k) selected[status == Some(*k)] { (l) } }
                    }
                }
                label { span { "Supplier" } select name="supplier" { (ui::options(&suppliers, supplier, Some("All suppliers"))) } }
                label { span { "Store" } select name="store" { (ui::store_options(&stores, store, Some("All stores"))) } }
                label { span { "Search" } input type="search" name="search" value=(search) placeholder="Number, supplier, note"; }
                button.btn type="submit" { "Apply" }
            }
            span.spacer {}
            a.btn.primary href="/inventory/purchase-orders/new" { "+ Add purchase order" }
        }
        @if rows.is_empty() {
            @if filtered {
                (ui::empty("No purchase orders match these filters.", None))
            } @else {
                (ui::empty("No purchase orders yet. Order stock from your suppliers and receive it into a store.", Some(("+ Add purchase order", "/inventory/purchase-orders/new"))))
            }
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { "Purchase order #" } th { "Date" } th { "Supplier" } th { "Store" } th { "Status" }
                        th.num { "Received" } th { "Expected on" } th.num { "Total" }
                    } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { a href=(format!("/inventory/purchase-orders/{}", r.id)) { "PO" (r.number) } }
                                td { (ctx.date(r.created_at)) }
                                td { (r.supplier) }
                                td { (r.store) }
                                td { (po_badge(&r.status)) }
                                td.num { (fmt_qty(r.received)) " of " (fmt_qty(r.ordered)) }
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
    Ok(ui::page(&ctx, "Purchase orders", "/inventory/purchase-orders", body))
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

async fn validate_po(ctx: &Ctx, st: &AppState, f: &PoForm) -> AppResult<PoValid> {
    let biz = ctx.business_id;
    let sup = f.supplier_id.trim();
    if sup.is_empty() {
        return Err(bad("Choose a supplier."));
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
    let store_id = require_store(&st.db, biz, &f.store_id, "destination store").await?;
    let expected_on = f.expected_on.trim().to_string();
    if !expected_on.is_empty() && chrono::NaiveDate::parse_from_str(&expected_on, "%Y-%m-%d").is_err() {
        return Err(bad("Enter the expected date as YYYY-MM-DD."));
    }
    if f.notes.len() > 2000 {
        return Err(bad("The notes are too long."));
    }
    let (_, map) = picks_map(&st.db, biz).await?;
    let lines = parse_lines(ctx, &f.variant_id, &f.qty, &f.cost, &map, QtyRule::Positive)?
        .into_iter()
        .map(|l| (l.variant_id, l.qty, l.cost.unwrap_or_else(|| map[&l.variant_id].cost)))
        .collect();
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

async fn po_form_page(ctx: &Ctx, st: &AppState, po: Option<&Po>, lines: &[PoLine]) -> AppResult<Html<String>> {
    let biz = ctx.business_id;
    let suppliers = db::suppliers(&st.db, biz).await?;
    let stores = db::stores(&st.db, biz).await?;
    let (picks, _) = picks_map(&st.db, biz).await?;
    let action = po.map(|p| format!("/inventory/purchase-orders/{}/edit", p.id)).unwrap_or_else(|| "/inventory/purchase-orders".into());
    let cancel = po.map(|p| format!("/inventory/purchase-orders/{}", p.id)).unwrap_or_else(|| "/inventory/purchase-orders".into());
    let title = po.map(|p| format!("Edit purchase order PO{}", p.number)).unwrap_or_else(|| "New purchase order".into());
    let is_draft = po.map(|p| p.status == "draft").unwrap_or(true);
    let row = |l: Option<&PoLine>| -> Markup {
        html! {
            tr {
                td { (variant_select(ctx, &picks, l.map(|l| l.variant_id), None)) }
                td { input type="number" name="qty" step="any" min="0" value=[l.map(|l| fmt_qty(l.quantity))] placeholder="0"; }
                td { input type="text" inputmode="decimal" name="cost" value=[l.map(|l| ctx.amount(l.cost))] placeholder="Item cost"; }
                td { button.btn.small.danger type="button" data-remove-line { "✕" } }
            }
        }
    };
    let mut rows: Vec<Markup> = lines.iter().map(|l| row(Some(l))).collect();
    if rows.is_empty() {
        rows.push(row(None));
    }
    let body = html! {
        @if suppliers.is_empty() {
            p.notice { "Add a supplier first: " a href="/inventory/suppliers/new" { "+ Add supplier" } }
        }
        (no_items_notice(&picks, "items that track stock"))
        div.card {
            form.stack method="post" action=(action) {
                div.grid2 {
                    label.field { span { "Supplier" }
                        select name="supplier_id" required { (ui::options(&suppliers, po.map(|p| p.supplier_id), Some("Choose a supplier…"))) }
                    }
                    label.field { span { "Destination store" }
                        select name="store_id" required { (ui::store_options(&stores, po.map(|p| p.store_id), None)) }
                    }
                }
                div.grid2 {
                    label.field { span { "Expected on" } input type="date" name="expected_on" value=(po.map(|p| p.expected_on.as_str()).unwrap_or("")); }
                    label.field { span { "Notes" } textarea name="notes" rows="2" maxlength="2000" { (po.map(|p| p.notes.as_str()).unwrap_or("")) } }
                }
                h2 { "Items" }
                p.muted { "Unit cost defaults to the item's current cost when left empty." }
                (line_editor(&["Item", "Quantity", "Unit cost"], rows, row(None)))
                div.form-actions {
                    @if is_draft {
                        button.btn type="submit" name="action" value="draft" { "Save draft" }
                        button.btn.primary type="submit" name="action" value="create" { "Create" }
                    } @else {
                        button.btn.primary type="submit" name="action" value="save" { "Save" }
                    }
                    a.btn href=(cancel) { "Cancel" }
                }
            }
        }
        (line_script())
    };
    Ok(ui::page(ctx, &title, "/inventory/purchase-orders", body))
}

async fn po_new(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    po_form_page(&ctx, &st, None, &[]).await
}

async fn po_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<PoForm>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let v = validate_po(&ctx, &st, &f).await?;
    let status = if f.action == "create" { "pending" } else { "draft" };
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
    Ok(Redirect::to(&format!("/inventory/purchase-orders/{id}")))
}

async fn po_edit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let po = load_po(&st.db, ctx.business_id, id).await?;
    if po.status != "draft" && po.status != "pending" {
        return Err(bad("Only draft and pending purchase orders can be edited."));
    }
    let mut conn = st.db.acquire().await?;
    let lines = po_lines(&mut conn, id).await?;
    drop(conn);
    po_form_page(&ctx, &st, Some(&po), &lines).await
}

async fn po_update(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<PoForm>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let po = load_po(&st.db, ctx.business_id, id).await?;
    if po.status != "draft" && po.status != "pending" {
        return Err(bad("Only draft and pending purchase orders can be edited."));
    }
    let v = validate_po(&ctx, &st, &f).await?;
    let status = if po.status == "draft" && f.action != "create" { "draft" } else { "pending" };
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
        return Err(bad("This purchase order can no longer be edited."));
    }
    sqlx::query("DELETE FROM purchase_order_lines WHERE po_id = ?").bind(id).execute(&mut *tx).await?;
    insert_po_lines(&mut tx, id, &v.lines).await?;
    tx.commit().await?;
    Ok(Redirect::to(&format!("/inventory/purchase-orders/{id}")))
}

async fn po_detail(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let po = load_po(&st.db, ctx.business_id, id).await?;
    let mut conn = st.db.acquire().await?;
    let lines = po_lines(&mut conn, id).await?;
    drop(conn);
    let total_qty: f64 = lines.iter().map(|l| l.quantity).sum();
    let total_rcv: f64 = lines.iter().map(|l| l.received).sum();
    let total: i64 = lines.iter().map(|l| money::round(l.quantity * l.cost as f64)).sum();
    let received_value: i64 = lines.iter().map(|l| money::round(l.received * l.cost as f64)).sum();
    let editable = po.status == "draft" || po.status == "pending";
    let receivable = po.status == "pending" || po.status == "partial";
    let cancelled = po.status == "closed" && lines.iter().any(|l| l.remaining() > EPS);
    let base = format!("/inventory/purchase-orders/{id}");
    let body = html! {
        div.toolbar {
            a.btn href="/inventory/purchase-orders" { "← Purchase orders" }
            span.spacer {}
            a.btn href=(format!("{base}/csv")) { "Download CSV" }
            @if editable { a.btn href=(format!("{base}/edit")) { "Edit" } }
            @if po.status == "draft" {
                (ui::post_button(&format!("{base}/approve"), "Approve", "", None))
                (ui::post_button(&format!("{base}/delete"), "Delete", "danger", Some("Delete this draft purchase order?")))
            }
            @if receivable {
                (ui::post_button(&format!("{base}/cancel"), "Cancel remaining", "", Some("Close this order and cancel the items not received yet?")))
                a.btn.primary href=(format!("{base}/receive")) { "Receive" }
            }
        }
        div.card {
            (facts(&[
                ("Status", po_badge(&po.status)),
                ("Supplier", html! { (po.supplier) }),
                ("Destination store", html! { (po.store) }),
                ("Ordered on", html! { (ctx.date(po.created_at)) }),
                ("Expected on", html! { @if po.expected_on.is_empty() { span.muted { "—" } } @else { (po.expected_on) } }),
                ("Ordered by", html! { (po.creator.clone().unwrap_or_default()) }),
            ]))
            @if let Some(c) = po.closed_at { p.muted { "Closed " (ctx.dt(c)) @if cancelled { " · remaining items cancelled" } } }
            @if !po.notes.is_empty() { p { strong { "Notes: " } (po.notes) } }
        }
        div.kpis {
            div.kpi { div.label { "Ordered" } div.value { (fmt_qty(total_qty)) } }
            div.kpi { div.label { "Received" } div.value { (fmt_qty(total_rcv)) } }
            div.kpi { div.label { "Received value" } div.value { (ctx.money(received_value)) } }
            div.kpi { div.label { "Total" } div.value { (ctx.money(total)) } }
        }
        div.table-wrap {
            table.data {
                thead { tr { th { "Item" } th.num { "Ordered" } th.num { "Received" } th.num { "Unit cost" } th.num { "Amount" } } }
                tbody {
                    @for l in &lines {
                        tr {
                            td { (l.v.label()) }
                            td.num { (fmt_qty(l.quantity)) }
                            td.num {
                                (fmt_qty(l.received))
                                @if po.status == "closed" && l.remaining() > EPS { " " span.muted { "(" (fmt_qty(l.remaining())) " cancelled)" } }
                            }
                            td.num { (ctx.money(l.cost)) }
                            td.num { (ctx.money(money::round(l.quantity * l.cost as f64))) }
                        }
                    }
                }
                tfoot { tr {
                    td { "Total" } td.num { (fmt_qty(total_qty)) } td.num { (fmt_qty(total_rcv)) } td {} td.num { (ctx.money(total)) }
                } }
            }
        }
    };
    Ok(ui::page(&ctx, &format!("Purchase order PO{}", po.number), "/inventory/purchase-orders", body))
}

async fn po_approve(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    load_po(&st.db, ctx.business_id, id).await?;
    let res = sqlx::query("UPDATE purchase_orders SET status = 'pending' WHERE id = ? AND business_id = ? AND status = 'draft'")
        .bind(id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    if res.rows_affected() != 1 {
        return Err(bad("Only draft purchase orders can be approved."));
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
        return Err(bad("Only pending or partially received purchase orders can be closed."));
    }
    Ok(Redirect::to(&format!("/inventory/purchase-orders/{id}")))
}

async fn po_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let po = load_po(&st.db, ctx.business_id, id).await?;
    if po.status != "draft" {
        return Err(bad("Only draft purchase orders can be deleted."));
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
        return Err(bad("Only pending or partially received purchase orders can be received."));
    }
    let mut conn = st.db.acquire().await?;
    let lines = po_lines(&mut conn, id).await?;
    drop(conn);
    let base = format!("/inventory/purchase-orders/{id}");
    let body = html! {
        div.card {
            (facts(&[
                ("Supplier", html! { (po.supplier) }),
                ("Destination store", html! { (po.store) }),
                ("Status", po_badge(&po.status)),
            ]))
        }
        form.stack method="post" action=(format!("{base}/receive")) {
            div.table-wrap {
                table.data {
                    thead { tr { th { "Item" } th.num { "Ordered" } th.num { "Received" } th.num { "Remaining" } th.num { "Unit cost" } th { "Receive now" } } }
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
                                        span.muted { "Received" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            p.muted { "Received items are added to the store's stock and update each item's average cost." }
            div.form-actions {
                button.btn.primary type="submit" name="action" value="receive" { "Receive" }
                button.btn type="submit" name="action" value="all" { "Receive all remaining" }
                a.btn href=(base) { "Cancel" }
            }
        }
    };
    Ok(ui::page(&ctx, &format!("Receive PO{}", po.number), "/inventory/purchase-orders", body))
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
        return Err(bad("Only pending or partially received purchase orders can be received."));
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
                return Err(bad("A line was sent twice."));
            }
            let q = f.qty.get(i).map(|s| s.trim()).unwrap_or("");
            if q.is_empty() {
                continue;
            }
            let q = parse_qty(q).ok_or_else(|| bad("Enter valid quantities."))?;
            if q < 0.0 {
                return Err(bad("Quantities can't be negative."));
            }
            if q == 0.0 {
                continue;
            }
            if q > line.remaining() + EPS {
                return Err(bad(format!(
                    "You can receive at most {} of {}.",
                    fmt_qty(line.remaining()),
                    line.v.name_only()
                )));
            }
            recv.push((lid, q));
        }
    }
    if recv.is_empty() {
        return Err(bad("Enter the quantity received for at least one item."));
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
        let amount = money::round(l.quantity * l.cost as f64);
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
// Transfer orders
// =====================================================================================================

const TO_STATUSES: &[(&str, &str)] = &[("draft", "Draft"), ("in_transit", "In transit"), ("received", "Received")];

fn to_badge(s: &str) -> Markup {
    let class = match s {
        "in_transit" => "accent",
        "received" => "ok",
        _ => "",
    };
    badge(&label_of(s, TO_STATUSES), class)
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
                label { span { "Status" }
                    select name="status" {
                        option value="" { "All statuses" }
                        @for (k, l) in TO_STATUSES { option value=(k) selected[status == Some(*k)] { (l) } }
                    }
                }
                label { span { "Source store" } select name="from" { (ui::store_options(&stores, from, Some("All stores"))) } }
                label { span { "Destination store" } select name="to" { (ui::store_options(&stores, to, Some("All stores"))) } }
                button.btn type="submit" { "Apply" }
            }
            span.spacer {}
            a.btn.primary href="/inventory/transfers/new" { "+ Add transfer order" }
        }
        @if stores.len() < 2 {
            p.notice { "Transfers move stock between stores. Add a second store in " a href="/settings/stores" { "Settings → Stores" } " to use them." }
        }
        @if rows.is_empty() {
            @if filtered {
                (ui::empty("No transfer orders match these filters.", None))
            } @else {
                (ui::empty("No transfer orders yet.", Some(("+ Add transfer order", "/inventory/transfers/new"))))
            }
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr { th { "Transfer order #" } th { "Date" } th { "Source store" } th { "Destination store" } th { "Status" } th.num { "Items" } th.num { "Quantity" } } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { a href=(format!("/inventory/transfers/{}", r.id)) { "TO" (r.number) } }
                                td { (ctx.date(r.created_at)) }
                                td { (r.from_store) }
                                td { (r.to_store) }
                                td { (to_badge(&r.status)) }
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
    Ok(ui::page(&ctx, "Transfer orders", "/inventory/transfers", body))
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
    let title = t.map(|t| format!("Edit transfer order TO{}", t.number)).unwrap_or_else(|| "New transfer order".into());
    let row = |l: Option<&TransferLine>| -> Markup {
        html! {
            tr {
                td { (variant_select(ctx, &picks, l.map(|l| l.variant_id), Some(&smap))) }
                td.num { span data-src-stock { @if let Some(l) = l { (stock_in(&smap, l.variant_id, from)) } } }
                td { input type="number" name="qty" step="any" min="0" value=[l.map(|l| fmt_qty(l.quantity))] placeholder="0"; }
                td { button.btn.small.danger type="button" data-remove-line { "✕" } }
            }
        }
    };
    let mut rows: Vec<Markup> = lines.iter().map(|l| row(Some(l))).collect();
    if rows.is_empty() {
        rows.push(row(None));
    }
    let body = html! {
        @if stores.len() < 2 {
            p.notice { "You need at least two stores to transfer stock. Add one in " a href="/settings/stores" { "Settings → Stores" } "." }
        }
        (no_items_notice(&picks, "items that track stock"))
        div.card {
            form.stack method="post" action=(action) {
                div.grid2 {
                    label.field { span { "Source store" }
                        select name="from_store_id" required data-stock-store { (ui::store_options(&stores, from, None)) }
                    }
                    label.field { span { "Destination store" }
                        select name="to_store_id" required { (ui::store_options(&stores, to, None)) }
                    }
                }
                label.field { span { "Notes" } textarea name="notes" rows="2" maxlength="2000" { (t.map(|t| t.notes.as_str()).unwrap_or("")) } }
                h2 { "Items" }
                (line_editor(&["Item", "Source stock", "Quantity"], rows, row(None)))
                div.form-actions {
                    button.btn type="submit" name="action" value="draft" { "Save draft" }
                    button.btn.primary type="submit" name="action" value="send" { "Save and send" }
                    a.btn href=(cancel) { "Cancel" }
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

async fn validate_transfer(ctx: &Ctx, st: &AppState, f: &TransferForm) -> AppResult<TransferValid> {
    let biz = ctx.business_id;
    let from = require_store(&st.db, biz, &f.from_store_id, "source store").await?;
    let to = require_store(&st.db, biz, &f.to_store_id, "destination store").await?;
    if from == to {
        return Err(bad("The source and destination stores must be different."));
    }
    if f.notes.len() > 2000 {
        return Err(bad("The notes are too long."));
    }
    let (_, map) = picks_map(&st.db, biz).await?;
    let lines = parse_lines(ctx, &f.variant_id, &f.qty, &[], &map, QtyRule::Positive)?
        .into_iter()
        .map(|l| (l.variant_id, l.qty))
        .collect();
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
            "Only draft transfer orders can be sent."
        } else {
            "Only transfer orders in transit can be received."
        }));
    }
    let lines: Vec<(i64, f64)> =
        sqlx::query_as("SELECT variant_id, quantity FROM transfer_order_lines WHERE transfer_id = ? ORDER BY id")
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
    if lines.is_empty() {
        return Err(bad("This transfer order has no items."));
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
    let v = validate_transfer(&ctx, &st, &f).await?;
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
        return Err(bad("Only draft transfer orders can be edited."));
    }
    let mut conn = st.db.acquire().await?;
    let lines = transfer_lines(&mut conn, &t).await?;
    drop(conn);
    to_form_page(&ctx, &st, Some(&t), &lines).await
}

async fn to_update(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<TransferForm>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    load_transfer(&st.db, ctx.business_id, id).await?;
    let v = validate_transfer(&ctx, &st, &f).await?;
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
        return Err(bad("Only draft transfer orders can be edited."));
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
        return Err(bad("Only draft transfer orders can be deleted."));
    }
    sqlx::query("DELETE FROM transfer_orders WHERE id = ? AND business_id = ? AND status = 'draft'")
        .bind(id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/inventory/transfers"))
}

async fn to_detail(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let t = load_transfer(&st.db, ctx.business_id, id).await?;
    let mut conn = st.db.acquire().await?;
    let lines = transfer_lines(&mut conn, &t).await?;
    drop(conn);
    let total: f64 = lines.iter().map(|l| l.quantity).sum();
    let base = format!("/inventory/transfers/{id}");
    let body = html! {
        div.toolbar {
            a.btn href="/inventory/transfers" { "← Transfer orders" }
            span.spacer {}
            @if t.status == "draft" {
                a.btn href=(format!("{base}/edit")) { "Edit" }
                (ui::post_button(&format!("{base}/delete"), "Delete", "danger", Some("Delete this draft transfer order?")))
                (ui::post_button(&format!("{base}/send"), "Send", "primary", Some("Send this transfer? The items are removed from the source store's stock.")))
            }
            @if t.status == "in_transit" {
                (ui::post_button(&format!("{base}/receive"), "Receive", "primary", Some("Receive this transfer? The items are added to the destination store's stock.")))
            }
        }
        div.card {
            (facts(&[
                ("Status", to_badge(&t.status)),
                ("Source store", html! { (t.from_store) }),
                ("Destination store", html! { (t.to_store) }),
                ("Created", html! { (ctx.dt(t.created_at)) }),
                ("Created by", html! { (t.creator.clone().unwrap_or_default()) }),
                ("Received", html! { @if let Some(r) = t.received_at { (ctx.dt(r)) } @else { span.muted { "—" } } }),
            ]))
            @if !t.notes.is_empty() { p { strong { "Notes: " } (t.notes) } }
        }
        div.table-wrap {
            table.data {
                thead { tr { th { "Item" } th.num { "Quantity" } th.num { "Source stock now" } th.num { "Destination stock now" } } }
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
                tfoot { tr { td { "Total" } td.num { (fmt_qty(total)) } td {} td {} } }
            }
        }
    };
    Ok(ui::page(&ctx, &format!("Transfer order TO{}", t.number), "/inventory/transfers", body))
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
                label { span { "Store" } select name="store" { (ui::store_options(&stores, store, Some("All stores"))) } }
                label { span { "Reason" }
                    select name="reason" {
                        option value="" { "All reasons" }
                        @for (k, l) in ADJ_REASONS { option value=(k) selected[reason == Some(*k)] { (l) } }
                    }
                }
                button.btn type="submit" { "Apply" }
            }
            span.spacer {}
            a.btn.primary href="/inventory/adjustments/new" { "+ Add stock adjustment" }
        }
        @if rows.is_empty() {
            @if store.is_some() || reason.is_some() {
                (ui::empty("No stock adjustments match these filters.", None))
            } @else {
                (ui::empty("No stock adjustments yet. Record received items, losses, damage or recounts here.", Some(("+ Add stock adjustment", "/inventory/adjustments/new"))))
            }
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr { th { "Adjustment #" } th { "Date" } th { "Store" } th { "Reason" } th.num { "Items" } th.num { "Quantity change" } th { "Notes" } } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { a href=(format!("/inventory/adjustments/{}", r.id)) { "SA" (r.number) } }
                                td { (ctx.dt(r.created_at)) }
                                td { (r.store) }
                                td { (label_of(&r.reason, ADJ_REASONS)) }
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
    Ok(ui::page(&ctx, "Stock adjustments", "/inventory/adjustments", body))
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
                td { input type="text" inputmode="decimal" name="cost" placeholder="Item cost"; }
                td { button.btn.small.danger type="button" data-remove-line { "✕" } }
            }
        }
    };
    let body = html! {
        (no_items_notice(&picks, "items that track stock"))
        div.card {
            form.stack method="post" action="/inventory/adjustments" {
                div.grid2 {
                    label.field { span { "Store" }
                        select name="store_id" required data-stock-store { (ui::store_options(&stores, stores.first().map(|s| s.0), None)) }
                    }
                    label.field { span { "Reason" }
                        select name="reason" required {
                            @for (k, l) in ADJ_REASONS { option value=(k) { (l) } }
                        }
                    }
                }
                label.field { span { "Notes" } textarea name="notes" rows="2" maxlength="2000" {} }
                h2 { "Items" }
                p.muted {
                    "Receive items: quantity added, at the cost given (defaults to the item's cost; updates the average cost). "
                    "Loss and Damage: quantity removed. Inventory count: the counted stock, which becomes the new stock level."
                }
                (line_editor(&["Item", "In stock", "Quantity", "Cost (receive only)"], vec![row()], row()))
                div.form-actions {
                    button.btn.primary type="submit" { "Adjust stock" }
                    a.btn href="/inventory/adjustments" { "Cancel" }
                }
            }
        }
        (line_script())
    };
    Ok(ui::page(&ctx, "New stock adjustment", "/inventory/adjustments", body))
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
    let store_id = require_store(&st.db, biz, &f.store_id, "store").await?;
    let reason = pick_str(&Some(f.reason.clone()), ADJ_REASONS).ok_or_else(|| bad("Choose a reason."))?;
    if f.notes.len() > 2000 {
        return Err(bad("The notes are too long."));
    }
    let (_, map) = picks_map(&st.db, biz).await?;
    let rule = if reason == "count" { QtyRule::NonNegative } else { QtyRule::Positive };
    let lines = parse_lines(&ctx, &f.variant_id, &f.qty, &f.cost, &map, rule)?;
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
            a.btn href="/inventory/adjustments" { "← Stock adjustments" }
        }
        div.card {
            (facts(&[
                ("Reason", html! { (label_of(&reason, ADJ_REASONS)) }),
                ("Store", html! { (store) }),
                ("Date", html! { (ctx.dt(created_at)) }),
                ("Adjusted by", html! { (creator.unwrap_or_default()) }),
            ]))
            @if !notes.is_empty() { p { strong { "Notes: " } (notes) } }
        }
        div.table-wrap {
            table.data {
                thead { tr { th { "Item" } th.num { "Change" } th.num { "Cost" } th.num { "Value of change" } th.num { "Stock after" } } }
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
                tfoot { tr { td { "Total" } td.num { (signed(total_qty)) } td {} td.num { (ctx.money(total_value)) } td {} } }
            }
        }
    };
    Ok(ui::page(&ctx, &format!("Stock adjustment SA{number}"), "/inventory/adjustments", body))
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
                label { span { "Store" } select name="store" { (ui::store_options(&stores, store, Some("All stores"))) } }
                label { span { "Status" }
                    select name="status" {
                        option value="" { "All statuses" }
                        @for (k, l) in CNT_STATUSES { option value=(k) selected[status == Some(*k)] { (l) } }
                    }
                }
                button.btn type="submit" { "Apply" }
            }
            span.spacer {}
            a.btn.primary href="/inventory/counts/new" { "+ Add inventory count" }
        }
        @if rows.is_empty() {
            @if store.is_some() || status.is_some() {
                (ui::empty("No inventory counts match these filters.", None))
            } @else {
                (ui::empty("No inventory counts yet. Count your stock and correct the levels in one step.", Some(("+ Add inventory count", "/inventory/counts/new"))))
            }
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr { th { "Count #" } th { "Created" } th { "Store" } th { "Type" } th { "Status" } th.num { "Counted" } th { "Completed" } } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { a href=(format!("/inventory/counts/{}", r.id)) { "IC" (r.number) } }
                                td { (ctx.date(r.created_at)) }
                                td { (r.store) }
                                td { (label_of(&r.kind, CNT_KINDS)) }
                                td { @if r.status == "completed" { (badge("Completed", "ok")) } @else { (badge("In progress", "accent")) } }
                                td.num { (r.counted) " of " (r.lines) }
                                td { @if let Some(c) = r.completed_at { (ctx.date(c)) } }
                            }
                        }
                    }
                }
            }
        }
        (ui::pager(&base, page, has_more))
    };
    Ok(ui::page(&ctx, "Inventory counts", "/inventory/counts", body))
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
                td { button.btn.small.danger type="button" data-remove-line { "✕" } }
            }
        }
    };
    let body = html! {
        (no_items_notice(&picks, "items that track stock"))
        div.card {
            form.stack method="post" action="/inventory/counts" {
                div.grid2 {
                    label.field { span { "Store" }
                        select name="store_id" required data-stock-store { (ui::store_options(&stores, stores.first().map(|s| s.0), None)) }
                    }
                    label.field { span { "Type" }
                        select name="kind" {
                            option value="full" { "Full: every item that tracks stock" }
                            option value="partial" { "Partial: only the items below" }
                        }
                    }
                }
                label.field { span { "Notes" } textarea name="notes" rows="2" maxlength="2000" {} }
                h2 { "Items for a partial count" }
                p.muted { "The expected stock is taken from the store's current stock when the count is created." }
                (line_editor(&["Item", "In stock"], vec![row()], row()))
                div.form-actions {
                    button.btn.primary type="submit" { "Create count" }
                    a.btn href="/inventory/counts" { "Cancel" }
                }
            }
        }
        (line_script())
    };
    Ok(ui::page(&ctx, "New inventory count", "/inventory/counts", body))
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
    let store_id = require_store(&st.db, biz, &f.store_id, "store").await?;
    let kind = pick_str(&Some(f.kind.clone()), CNT_KINDS).ok_or_else(|| bad("Choose full or partial."))?;
    if f.notes.len() > 2000 {
        return Err(bad("The notes are too long."));
    }
    let (picks, map) = picks_map(&st.db, biz).await?;
    let variants: Vec<i64> = if kind == "full" {
        picks.iter().map(|p| p.variant_id).collect()
    } else {
        parse_lines(&ctx, &f.variant_id, &[], &[], &map, QtyRule::None)?.into_iter().map(|l| l.variant_id).collect()
    };
    if variants.is_empty() {
        return Err(bad("There are no items that track stock to count."));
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

async fn cnt_detail(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("inventory")?;
    let c = load_count(&st.db, ctx.business_id, id).await?;
    let lines = count_lines(&st.db, ctx.business_id, id).await?;
    let base = format!("/inventory/counts/{id}");
    let counted_n = lines.iter().filter(|l| l.counted.is_some()).count();
    let header = html! {
        div.card {
            (facts(&[
                ("Status", if c.status == "completed" { badge("Completed", "ok") } else { badge("In progress", "accent") }),
                ("Store", html! { (c.store) }),
                ("Type", html! { (label_of(&c.kind, CNT_KINDS)) }),
                ("Created", html! { (ctx.dt(c.created_at)) }),
                ("Created by", html! { (c.creator.clone().unwrap_or_default()) }),
                ("Completed", html! { @if let Some(t) = c.completed_at { (ctx.dt(t)) } @else { span.muted { "—" } } }),
            ]))
            @if !c.notes.is_empty() { p { strong { "Notes: " } (c.notes) } }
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
            div.toolbar { a.btn href="/inventory/counts" { "← Inventory counts" } }
            (header)
            div.kpis {
                div.kpi { div.label { "Items counted" } div.value { (counted_n) " of " (lines.len()) } }
                div.kpi { div.label { "Difference" } div.value { (signed(diff_total)) } }
                div.kpi { div.label { "Cost difference" } div.value { (ctx.money(cost_total)) } }
            }
            div.table-wrap {
                table.data {
                    thead { tr { th { "Item" } th.num { "Expected stock" } th.num { "Counted" } th.num { "Difference" } th.num { "Cost difference" } } }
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
                                    td.num.muted { "Not counted" } td {} td {}
                                }
                            }
                        }
                    }
                    tfoot { tr { td { "Total" } td {} td {} td.num { (signed(diff_total)) } td.num { (ctx.money(cost_total)) } } }
                }
            }
        }
    } else {
        html! {
            div.toolbar {
                a.btn href="/inventory/counts" { "← Inventory counts" }
                span.spacer {}
                (ui::post_button(&format!("{base}/delete"), "Delete", "danger", Some("Delete this inventory count?")))
            }
            (header)
            p.muted { (counted_n) " of " (lines.len()) " items counted. Lines left empty are not changed when the count is completed." }
            form.stack method="post" action=(base) {
                div.table-wrap {
                    table.data {
                        thead { tr { th { "Item" } th.num { "Expected stock" } th { "Counted" } } }
                        tbody {
                            @for l in &lines {
                                tr {
                                    td { (l.v.label()) input type="hidden" name="line_id" value=(l.id); }
                                    td.num { (fmt_qty(l.expected)) }
                                    td { input type="number" name="counted" step="any" min="0" value=[l.counted.map(fmt_qty)]; }
                                }
                            }
                        }
                    }
                }
                div.form-actions {
                    button.btn type="submit" name="action" value="save" { "Save" }
                    button.btn.primary type="submit" name="action" value="complete" data-confirm="Complete the count? Stock levels are set to the counted quantities." { "Complete" }
                    a.btn href="/inventory/counts" { "Back" }
                }
            }
        }
    };
    Ok(ui::page(&ctx, &format!("Inventory count IC{}", c.number), "/inventory/counts", body))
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
        return Err(bad("This count is completed and can't be changed."));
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
        let v = f.counted.get(i).map(|s| s.trim()).unwrap_or("");
        let counted = if v.is_empty() {
            None
        } else {
            let q = parse_qty(v).ok_or_else(|| bad("Enter valid counted quantities."))?;
            if q < 0.0 {
                return Err(bad("Counted quantities can't be negative."));
            }
            if q > MAX_QTY {
                return Err(bad("That quantity is too large."));
            }
            Some(q)
        };
        updates.push((lid, counted));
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
            return Err(bad("This count is completed and can't be changed."));
        }
        let lines: Vec<(i64, f64)> = sqlx::query_as(
            "SELECT variant_id, counted FROM inventory_count_lines WHERE count_id = ? AND counted IS NOT NULL ORDER BY id",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        if lines.is_empty() {
            return Err(bad("Enter at least one counted quantity before completing the count."));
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

async fn cnt_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("inventory")?;
    let c = load_count(&st.db, ctx.business_id, id).await?;
    if c.status != "in_progress" {
        return Err(bad("Completed counts can't be deleted."));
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
                label { span { "Store" } select name="store" { (ui::store_options(&stores, store, Some("All stores"))) } }
                label { span { "Type" }
                    select name="kind" {
                        option value="" { "All types" }
                        @for (k, l) in PROD_KINDS { option value=(k) selected[kind == Some(*k)] { (l) } }
                    }
                }
                button.btn type="submit" { "Apply" }
            }
            span.spacer {}
            a.btn.primary href="/inventory/productions/new" { "+ Add production" }
        }
        @if rows.is_empty() {
            @if store.is_some() || kind.is_some() {
                (ui::empty("No productions match these filters.", None))
            } @else {
                (ui::empty("No productions yet. Make composite items from their components, or take them apart again.", Some(("+ Add production", "/inventory/productions/new"))))
            }
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr { th { "Production #" } th { "Date" } th { "Store" } th { "Type" } th.num { "Items" } th.num { "Quantity" } th { "Notes" } } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { a href=(format!("/inventory/productions/{}", r.id)) { "PR" (r.number) } }
                                td { (ctx.dt(r.created_at)) }
                                td { (r.store) }
                                td { (label_of(&r.kind, PROD_KINDS)) }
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
    Ok(ui::page(&ctx, "Productions", "/inventory/productions", body))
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
                td { button.btn.small.danger type="button" data-remove-line { "✕" } }
            }
        }
    };
    let body = html! {
        (no_items_notice(&picks, "composite items that track stock"))
        div.card {
            form.stack method="post" action="/inventory/productions" {
                div.grid2 {
                    label.field { span { "Store" }
                        select name="store_id" required data-stock-store { (ui::store_options(&stores, stores.first().map(|s| s.0), None)) }
                    }
                    label.field { span { "Type" }
                        select name="kind" {
                            @for (k, l) in PROD_KINDS { option value=(k) { (l) } }
                        }
                    }
                }
                label.field { span { "Notes" } textarea name="notes" rows="2" maxlength="2000" {} }
                h2 { "Composite items" }
                p.muted { "Production adds the composite item's stock and removes its components. Disassembly does the reverse." }
                (line_editor(&["Item", "In stock", "Quantity"], vec![row()], row()))
                div.form-actions {
                    button.btn.primary type="submit" { "Save" }
                    a.btn href="/inventory/productions" { "Cancel" }
                }
            }
        }
        (line_script())
    };
    Ok(ui::page(&ctx, "New production", "/inventory/productions", body))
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
    let store_id = require_store(&st.db, biz, &f.store_id, "store").await?;
    let kind = pick_str(&Some(f.kind.clone()), PROD_KINDS).ok_or_else(|| bad("Choose production or disassembly."))?;
    if f.notes.len() > 2000 {
        return Err(bad("The notes are too long."));
    }
    let picks = composite_picks(&st.db, biz).await?;
    let map: HashMap<i64, VariantPick> = picks.into_iter().map(|p| (p.variant_id, p)).collect();
    let lines = parse_lines(&ctx, &f.variant_id, &f.qty, &[], &map, QtyRule::Positive)?;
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
        div.toolbar { a.btn href="/inventory/productions" { "← Productions" } }
        div.card {
            (facts(&[
                ("Type", html! { (label_of(&kind, PROD_KINDS)) }),
                ("Store", html! { (store) }),
                ("Date", html! { (ctx.dt(created_at)) }),
                ("Created by", html! { (creator.unwrap_or_default()) }),
            ]))
            @if !notes.is_empty() { p { strong { "Notes: " } (notes) } }
        }
        div.card {
            h2 { (if kind == "production" { "Produced" } else { "Disassembled" }) }
            div.table-wrap {
                table.data {
                    thead { tr { th { "Item" } th.num { "Quantity" } } }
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
            h2 { "Stock changes" }
            div.table-wrap {
                table.data {
                    thead { tr { th { "Item" } th.num { "Change" } th.num { "Unit cost" } th.num { "Stock after" } } }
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
    Ok(ui::page(&ctx, &format!("Production PR{number}"), "/inventory/productions", body))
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

fn move_label(reason: &str, ref_kind: &str) -> String {
    match (reason, ref_kind) {
        ("receive", "purchase_order") => "Purchase order".into(),
        ("count", "adjustment") => "Inventory count (adjustment)".into(),
        _ => label_of(reason, MOVE_REASONS),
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
        label { span { "Reason" }
            select name="reason" {
                option value="" { "All reasons" }
                @for (k, l) in MOVE_REASONS { option value=(k) selected[reason == Some(*k)] { (l) } }
            }
        }
        label { span { "Item" } input type="search" name="search" value=(q.search()) placeholder="Name or SKU"; }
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
            a.btn href=(format!("/inventory/history.csv{qstr}")) { "Export CSV" }
        }
        (PreEscaped(filters))
        @if rows.is_empty() {
            (ui::empty("No stock movements in this period.", None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr { th { "Date" } th { "Item" } th { "Store" } th { "Employee" } th { "Reason" } th.num { "Change" } th.num { "Stock after" } } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { (ctx.dt(r.created_at)) }
                                td { (r.v.label()) }
                                td { (r.store) }
                                td { (r.employee.clone().unwrap_or_default()) }
                                td {
                                    @if let Some(href) = ref_link(&r.ref_kind, r.ref_id) {
                                        a href=(href) { (move_label(&r.reason, &r.ref_kind)) }
                                    } @else {
                                        (move_label(&r.reason, &r.ref_kind))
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
    Ok(ui::page(&ctx, "Inventory history", "/inventory/history", body))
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
            move_label(&r.reason, &r.ref_kind),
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
                label { span { "Store" } select name="store" { (ui::store_options(&stores, f.store, Some("All stores"))) } }
                label { span { "Category" } select name="category" { (ui::options(&cats, f.category, Some("All categories"))) } }
                label { span { "Search" } input type="search" name="search" value=(f.search) placeholder="Name or SKU"; }
                label.check { input type="checkbox" name="low" value="1" checked[f.low]; span { "Low stock only" } }
                button.btn type="submit" { "Apply" }
            }
            span.spacer {}
            a.btn href=(format!("/inventory/valuation.csv{qstr}")) { "Export CSV" }
        }
        div.kpis {
            div.kpi { div.label { "Total inventory value" } div.value { (ctx.money(total_value)) } }
            div.kpi { div.label { "Total retail value" } div.value { (ctx.money(total_retail)) } }
            div.kpi { div.label { "Potential profit" } div.value { (ctx.money(total_profit)) } }
            div.kpi { div.label { "Margin" } div.value { @if let Some(m) = margin { (fmt_pct(m)) "%" } @else { "—" } } }
        }
        @if rows.is_empty() {
            (ui::empty(if f.low { "No items are at or below their low stock level." } else { "No items that track stock match these filters." }, None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { "Item" } th { "Category" } th.num { "In stock" } th.num { "Cost" } th.num { "Inventory value" }
                        th.num { "Retail value" } th.num { "Potential profit" } th.num { "Margin" }
                    } }
                    tbody {
                        @for (r, c) in rows[start..end].iter().zip(&calcs[start..end]) {
                            tr {
                                td { (r.v.label()) @if r.is_low { " " (badge("Low", "warn")) } }
                                td { (r.category.clone().unwrap_or_default()) }
                                td.num { (fmt_qty(r.in_stock)) }
                                td.num { (ctx.money(r.cost)) }
                                td.num { (ctx.money(c.value)) }
                                td.num { @if r.price.is_none() { span.muted title="Variable price" { "Variable" } } @else { (ctx.money(c.retail)) } }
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
    Ok(ui::page(&ctx, "Inventory valuation", "/inventory/valuation", body))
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
