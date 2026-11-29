//! Items: item list, item editor (variants, composite components, taxes, modifiers), per-store prices and
//! stock, categories, modifiers, discounts, CSV export.

use std::collections::HashMap;

use axum::{
    extract::{Path, Query, State},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use axum_extra::extract::Form;
use maud::{html, Markup};
use serde::Deserialize;
use serde_json::json;
use sqlx::SqliteConnection;

use crate::{
    auth::Ctx,
    db::{self, variant_label},
    error::{bad, AppError, AppResult},
    money::{self, fmt_qty},
    state::AppState,
    stock::{self, Move},
    timeutil, ui, webhooks,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/items", get(item_list))
        .route("/items.csv", get(item_csv))
        .route("/items/new", get(item_new).post(item_create))
        .route("/items/{id}", get(item_edit).post(item_update))
        .route("/items/{id}/delete", post(item_delete))
        .route("/items/{id}/stores", get(item_stores).post(item_stores_save))
        .route("/items/categories", get(cat_list))
        .route("/items/categories/new", get(cat_new).post(cat_create))
        .route("/items/categories/{id}", get(cat_edit).post(cat_update))
        .route("/items/categories/{id}/delete", post(cat_delete))
        .route("/items/modifiers", get(mod_list))
        .route("/items/modifiers/new", get(mod_new).post(mod_create))
        .route("/items/modifiers/{id}", get(mod_edit).post(mod_update))
        .route("/items/modifiers/{id}/delete", post(mod_delete))
        .route("/items/discounts", get(disc_list))
        .route("/items/discounts/new", get(disc_new).post(disc_create))
        .route("/items/discounts/{id}", get(disc_edit).post(disc_update))
        .route("/items/discounts/{id}/delete", post(disc_delete))
}

const COLORS: &[&str] = &["#9e9e9e", "#e53935", "#d81b60", "#fb8c00", "#fdd835", "#43a047", "#1e88e5", "#5e35b1"];

fn color_swatch(c: &str) -> Markup {
    html! { span style=(format!("display:inline-block;width:14px;height:14px;border-radius:4px;vertical-align:-2px;margin-right:8px;background:{}", safe_color(c))) {} }
}

/// Only allow #rrggbb colors into inline styles.
fn safe_color(c: &str) -> &str {
    let ok = c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|ch| ch.is_ascii_hexdigit());
    if ok { c } else { "#9e9e9e" }
}

fn color_picker(name: &str, current: &str) -> Markup {
    html! {
        div style="display:flex;gap:8px;flex-wrap:wrap" {
            @for c in COLORS {
                label.check style=(format!("background:{c};padding:6px 10px;border-radius:8px")) {
                    input type="radio" name=(name) value=(c) checked[*c == current];
                }
            }
        }
    }
}

// ======================= item list =======================

#[derive(Deserialize, Default)]
struct ItemListQ {
    search: Option<String>,
    category: Option<String>,
    store: Option<String>,
    stock: Option<String>,
    page: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct ItemRow {
    id: i64,
    name: String,
    color: String,
    category: Option<String>,
    track_stock: bool,
    is_composite: bool,
    variants: i64,
    min_price: Option<i64>,
    max_price: Option<i64>,
    variable: i64,
    avg_cost: Option<f64>,
    in_stock: Option<f64>,
    low: i64,
}

const PAGE: i64 = 50;

async fn item_list(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ItemListQ>) -> AppResult<Html<String>> {
    ctx.require("items")?;
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let cats = db::categories(&st.db, ctx.business_id).await?;
    let search = q.search.clone().unwrap_or_default();
    let cat: Option<i64> = q.category.as_deref().and_then(|s| s.parse().ok());
    let store: Option<i64> = q.store.as_deref().and_then(|s| s.parse().ok());
    let stock_f = q.stock.clone().unwrap_or_default();
    let page = q.page.unwrap_or(0).max(0);
    let mut sql = String::from(
        "SELECT i.id, i.name, i.color, c.name AS category, i.track_stock, i.is_composite, \
           (SELECT COUNT(*) FROM variants v WHERE v.item_id = i.id) AS variants, \
           (SELECT MIN(COALESCE(vs.price, v.price)) FROM variants v LEFT JOIN variant_stores vs ON vs.variant_id = v.id AND vs.store_id = ?1 WHERE v.item_id = i.id) AS min_price, \
           (SELECT MAX(COALESCE(vs.price, v.price)) FROM variants v LEFT JOIN variant_stores vs ON vs.variant_id = v.id AND vs.store_id = ?1 WHERE v.item_id = i.id) AS max_price, \
           (SELECT COUNT(*) FROM variants v WHERE v.item_id = i.id AND v.price IS NULL) AS variable, \
           (SELECT AVG(v.cost) FROM variants v WHERE v.item_id = i.id) AS avg_cost, \
           (SELECT SUM(vs.in_stock) FROM variants v JOIN variant_stores vs ON vs.variant_id = v.id WHERE v.item_id = i.id AND (?1 IS NULL OR vs.store_id = ?1)) AS in_stock, \
           (SELECT COUNT(*) FROM variants v JOIN variant_stores vs ON vs.variant_id = v.id WHERE v.item_id = i.id AND (?1 IS NULL OR vs.store_id = ?1) \
              AND vs.low_stock IS NOT NULL AND vs.in_stock <= vs.low_stock) AS low \
         FROM items i LEFT JOIN categories c ON c.id = i.category_id \
         WHERE i.business_id = ?2 AND i.deleted = 0",
    );
    if !search.trim().is_empty() {
        sql.push_str(" AND (i.name LIKE ?3 OR EXISTS (SELECT 1 FROM variants v WHERE v.item_id = i.id AND (v.sku LIKE ?3 OR v.barcode LIKE ?3)))");
    }
    if cat.is_some() {
        sql.push_str(" AND i.category_id = ?4");
    }
    match stock_f.as_str() {
        "low" => sql.push_str(" AND i.track_stock = 1 AND EXISTS (SELECT 1 FROM variants v JOIN variant_stores vs ON vs.variant_id = v.id WHERE v.item_id = i.id AND (?1 IS NULL OR vs.store_id = ?1) AND vs.low_stock IS NOT NULL AND vs.in_stock <= vs.low_stock)"),
        "out" => sql.push_str(" AND i.track_stock = 1 AND EXISTS (SELECT 1 FROM variants v JOIN variant_stores vs ON vs.variant_id = v.id WHERE v.item_id = i.id AND (?1 IS NULL OR vs.store_id = ?1) AND vs.in_stock <= 0)"),
        _ => {}
    }
    sql.push_str(" ORDER BY i.name LIMIT ?5 OFFSET ?6");
    let rows = sqlx::query_as::<_, ItemRow>(&sql)
        .bind(store)
        .bind(ctx.business_id)
        .bind(format!("%{}%", search.trim()))
        .bind(cat)
        .bind(PAGE + 1)
        .bind(page * PAGE)
        .fetch_all(&st.db)
        .await?;
    let has_more = rows.len() as i64 > PAGE;
    let rows = &rows[..rows.len().min(PAGE as usize)];
    let base = format!(
        "/items?search={}&category={}&store={}&stock={}",
        ui::urlenc(&search),
        cat.map(|c| c.to_string()).unwrap_or_default(),
        store.map(|c| c.to_string()).unwrap_or_default(),
        ui::urlenc(&stock_f)
    );
    let price_text = |r: &ItemRow| -> String {
        match (r.min_price, r.max_price) {
            (None, _) => "Variable".into(),
            (Some(a), Some(b)) if a != b => format!("{} – {}", ctx.money(a), ctx.money(b)),
            (Some(a), _) => {
                if r.variable > 0 { format!("{} +", ctx.money(a)) } else { ctx.money(a) }
            }
        }
    };
    Ok(ui::page(&ctx, "Item list", "/items", html! {
        div.toolbar {
            form.filters method="get" action="/items" style="margin:0" {
                input type="search" name="search" placeholder="Search name, SKU, barcode" value=(search);
                select name="category" { (ui::options(&cats, cat, Some("All categories"))) }
                select name="store" { (ui::store_options(&stores, store, Some("All stores"))) }
                select name="stock" {
                    option value="" selected[stock_f.is_empty()] { "All stock" }
                    option value="low" selected[stock_f == "low"] { "Low stock" }
                    option value="out" selected[stock_f == "out"] { "Out of stock" }
                }
                button.btn type="submit" { "Filter" }
            }
            span.spacer {}
            a.btn href=(format!("/items.csv?store={}", store.map(|s| s.to_string()).unwrap_or_default())) { "Export CSV" }
            a.btn.primary href="/items/new" { "+ Add item" }
        }
        @if rows.is_empty() {
            @if search.is_empty() && cat.is_none() && stock_f.is_empty() && page == 0 {
                (ui::empty("No items yet. Add what you sell, with prices, variants and stock.", Some(("Add item", "/items/new"))))
            } @else { (ui::empty("No items match these filters.", None)) }
        } @else {
            div.table-wrap { table.data {
                thead { tr { th { "Item" } th { "Category" } th.num { "Price" } th.num { "Cost" } th.num { "Margin" } th.num { "In stock" } } }
                tbody { @for r in rows { tr {
                    td {
                        (color_swatch(&r.color))
                        a href=(format!("/items/{}", r.id)) { (r.name) }
                        @if r.variants > 1 { " " span.badge { (r.variants) " variants" } }
                        @if r.is_composite { " " span.badge.accent { "Composite" } }
                    }
                    td { (r.category.as_deref().unwrap_or("—")) }
                    td.num { (price_text(r)) }
                    td.num { (ctx.money(r.avg_cost.unwrap_or(0.0).round() as i64)) }
                    td.num {
                        @if let (Some(p), Some(c)) = (r.min_price, r.avg_cost) {
                            @if p > 0 { (money::fmt_pct((p as f64 - c) / p as f64 * 100.0)) "%" } @else { "—" }
                        } @else { "—" }
                    }
                    td.num {
                        @if r.track_stock {
                            (fmt_qty(r.in_stock.unwrap_or(0.0)))
                            @if r.low > 0 && ctx.biz.feat_low_stock_alerts { " " span.badge.warn { "Low" } }
                        } @else { span.muted { "—" } }
                    }
                } } }
            } }
            (ui::pager(&base, page, has_more))
        }
    }))
}

// ======================= item editor =======================

#[derive(sqlx::FromRow, Clone)]
struct Item {
    id: i64,
    category_id: Option<i64>,
    supplier_id: Option<i64>,
    name: String,
    description: String,
    sold_by: String,
    track_stock: bool,
    is_composite: bool,
    color: String,
    option1: String,
    option2: String,
    option3: String,
}

#[derive(sqlx::FromRow, Clone)]
struct Variant {
    id: i64,
    opt1: String,
    opt2: String,
    opt3: String,
    sku: String,
    barcode: String,
    price: Option<i64>,
    cost: i64,
}

async fn load_item(st: &AppState, ctx: &Ctx, id: i64) -> AppResult<Item> {
    sqlx::query_as::<_, Item>(
        "SELECT id, category_id, supplier_id, name, description, sold_by, track_stock, is_composite, color, option1, option2, option3 \
         FROM items WHERE id = ? AND business_id = ? AND deleted = 0",
    )
    .bind(id)
    .bind(ctx.business_id)
    .fetch_optional(&st.db)
    .await?
    .ok_or(AppError::NotFound)
}

async fn load_variants(st: &AppState, item_id: i64) -> anyhow::Result<Vec<Variant>> {
    Ok(sqlx::query_as::<_, Variant>(
        "SELECT id, opt1, opt2, opt3, sku, barcode, price, cost FROM variants WHERE item_id = ? ORDER BY sort, id",
    )
    .bind(item_id)
    .fetch_all(&st.db)
    .await?)
}

fn variant_row(ctx: &Ctx, v: Option<&Variant>) -> Markup {
    html! {
        tr {
            td { input type="hidden" name="variant_id" value=(v.map(|v| v.id.to_string()).unwrap_or_default());
                 input name="opt1" value=(v.map(|v| v.opt1.as_str()).unwrap_or("")) placeholder="e.g. Red"; }
            td { input name="opt2" value=(v.map(|v| v.opt2.as_str()).unwrap_or("")); }
            td { input name="opt3" value=(v.map(|v| v.opt3.as_str()).unwrap_or("")); }
            td { input name="v_price" inputmode="decimal" value=(v.and_then(|v| v.price).map(|p| ctx.amount(p)).unwrap_or_default()) placeholder="Variable"; }
            td { input name="v_cost" inputmode="decimal" value=(v.map(|v| ctx.amount(v.cost)).unwrap_or_default()); }
            td { input name="v_sku" value=(v.map(|v| v.sku.as_str()).unwrap_or("")) placeholder="Auto"; }
            td { input name="v_barcode" value=(v.map(|v| v.barcode.as_str()).unwrap_or("")); }
            td { button.btn.small.danger type="button" data-remove-line { "✕" } }
        }
    }
}

fn component_row(picks: &[db::VariantPick], sel: Option<(i64, f64)>) -> Markup {
    html! {
        tr {
            td { select name="comp_variant" {
                option value="" { "Pick an item…" }
                @for p in picks { option value=(p.variant_id) selected[sel.map(|s| s.0 == p.variant_id).unwrap_or(false)] { (p.label()) } }
            } }
            td { input name="comp_qty" inputmode="decimal" value=(sel.map(|s| fmt_qty(s.1)).unwrap_or_default()); }
            td { button.btn.small.danger type="button" data-remove-line { "✕" } }
        }
    }
}

async fn item_form(st: &AppState, ctx: &Ctx, item: Option<&Item>) -> AppResult<Html<String>> {
    let cats = db::categories(&st.db, ctx.business_id).await?;
    let sups = db::suppliers(&st.db, ctx.business_id).await?;
    let iid = item.map(|i| i.id).unwrap_or(0);
    let taxes: Vec<(i64, String, f64, bool)> = sqlx::query_as(
        "SELECT t.id, t.name, t.rate, EXISTS(SELECT 1 FROM item_taxes it WHERE it.tax_id = t.id AND it.item_id = ?) \
         FROM taxes t WHERE t.business_id = ? ORDER BY t.name",
    )
    .bind(iid)
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let mods: Vec<(i64, String, bool)> = sqlx::query_as(
        "SELECT m.id, m.name, EXISTS(SELECT 1 FROM item_modifiers im WHERE im.modifier_id = m.id AND im.item_id = ?) \
         FROM modifiers m WHERE m.business_id = ? ORDER BY m.sort, m.name",
    )
    .bind(iid)
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let variants = if let Some(i) = item { load_variants(st, i.id).await? } else { vec![] };
    let has_variants = item.map(|i| !i.option1.is_empty()).unwrap_or(false);
    let first = variants.first();
    let picks: Vec<db::VariantPick> = db::variant_picks(&st.db, ctx.business_id, false)
        .await?
        .into_iter()
        .filter(|p| p.item_id != iid)
        .collect();
    let comps: Vec<(i64, f64)> = match first {
        Some(v) => sqlx::query_as("SELECT component_variant_id, quantity FROM composite_components WHERE variant_id = ?")
            .bind(v.id)
            .fetch_all(&st.db)
            .await?,
        None => vec![],
    };
    let title = if item.is_some() { "Edit item" } else { "New item" };
    let action = item.map(|i| format!("/items/{}", i.id)).unwrap_or("/items/new".into());
    let color = item.map(|i| i.color.clone()).unwrap_or_else(|| COLORS[0].into());
    Ok(ui::page(ctx, title, "/items", html! {
        form.stack method="post" action=(action) style="max-width:980px" {
            div.card {
                div.grid2 {
                    label.field { span { "Name" } input name="name" value=(item.map(|i| i.name.as_str()).unwrap_or("")) required autofocus; }
                    label.field { span { "Category" } select name="category_id" { (ui::options(&cats, item.and_then(|i| i.category_id), Some("No category"))) } }
                }
                label.field { span { "Description" } textarea name="description" { (item.map(|i| i.description.as_str()).unwrap_or("")) } }
                div.grid3 {
                    label.field { span { "Sold by" } select name="sold_by" {
                        option value="each" selected[item.map(|i| i.sold_by == "each").unwrap_or(true)] { "Each" }
                        option value="weight" selected[item.map(|i| i.sold_by == "weight").unwrap_or(false)] { "Weight / volume" }
                    } }
                    label.field { span { "Default supplier" } select name="supplier_id" { (ui::options(&sups, item.and_then(|i| i.supplier_id), Some("None"))) } }
                    div.field { span.muted { "POS tile colour" } (color_picker("color", &color)) }
                }
            }
            div.card {
                h2 { "Price and inventory" }
                label.check { input type="checkbox" name="has_variants" id="has_variants" checked[has_variants]; "This item has variants (like size or colour)" }
                div #simple-fields {
                    div.grid2 {
                        label.field { span { "Price (leave empty to enter at the POS)" } input name="price" inputmode="decimal" value=(if has_variants { String::new() } else { first.and_then(|v| v.price).map(|p| ctx.amount(p)).unwrap_or_default() }); }
                        label.field { span { "Cost" } input name="cost" inputmode="decimal" value=(if has_variants { String::new() } else { first.map(|v| ctx.amount(v.cost)).unwrap_or_default() }); }
                        label.field { span { "SKU (empty = next number)" } input name="sku" value=(if has_variants { "" } else { first.map(|v| v.sku.as_str()).unwrap_or("") }); }
                        label.field { span { "Barcode" } input name="barcode" value=(if has_variants { "" } else { first.map(|v| v.barcode.as_str()).unwrap_or("") }); }
                    }
                }
                div #variant-fields data-line-editor {
                    div.grid3 {
                        label.field { span { "Option 1 name" } input name="option1" value=(item.map(|i| i.option1.as_str()).unwrap_or("")) placeholder="e.g. Colour"; }
                        label.field { span { "Option 2 name" } input name="option2" value=(item.map(|i| i.option2.as_str()).unwrap_or("")) placeholder="e.g. Size"; }
                        label.field { span { "Option 3 name" } input name="option3" value=(item.map(|i| i.option3.as_str()).unwrap_or("")); }
                    }
                    div.table-wrap style="margin-top:10px" { table.data data-lines {
                        thead { tr { th { "Option 1" } th { "Option 2" } th { "Option 3" } th { "Price" } th { "Cost" } th { "SKU" } th { "Barcode" } th {} } }
                        tbody {
                            @if has_variants { @for v in &variants { (variant_row(ctx, Some(v))) } }
                            @else { (variant_row(ctx, None)) }
                        }
                    } }
                    template data-line-template { (variant_row(ctx, None)) }
                    p { button.btn type="button" data-add-line { "+ Add variant" } }
                }
                label.check { input type="checkbox" name="track_stock" checked[item.map(|i| i.track_stock).unwrap_or(false)]; "Track stock" }
                @if item.is_some() { p.muted { "Set per-store prices and stock levels on " a href=(format!("/items/{iid}/stores")) { "Stores and stock" } "." } }
            }
            div.card {
                h2 { "Composite item" }
                label.check { input type="checkbox" name="is_composite" id="is_composite" checked[item.map(|i| i.is_composite).unwrap_or(false)]; "Made from other items (no variants)" }
                p.muted { "When sold, components leave stock. If the composite item also tracks its own stock, make it ahead with Productions in Inventory instead." }
                div #composite-fields data-line-editor {
                    div.table-wrap { table.data data-lines {
                        thead { tr { th { "Component" } th { "Quantity" } th {} } }
                        tbody { @for c in &comps { (component_row(&picks, Some(*c))) } }
                    } }
                    template data-line-template { (component_row(&picks, None)) }
                    p { button.btn type="button" data-add-line { "+ Add component" } }
                }
            }
            div.grid2 {
                div.card {
                    h2 { "Taxes" }
                    @if taxes.is_empty() { p.muted { "No taxes. " a href="/settings/taxes/new" { "Add a tax" } } }
                    @for (id, name, rate, on) in &taxes { label.check { input type="checkbox" name="tax_ids" value=(id) checked[*on]; (name) " (" (money::fmt_pct(*rate)) "%)" } }
                }
                div.card {
                    h2 { "Modifiers" }
                    @if mods.is_empty() { p.muted { "No modifiers. " a href="/items/modifiers/new" { "Add a modifier" } } }
                    @for (id, name, on) in &mods { label.check { input type="checkbox" name="modifier_ids" value=(id) checked[*on]; (name) } }
                }
            }
            div.form-actions { button.btn.primary type="submit" { "Save item" } a.btn href="/items" { "Cancel" } }
        }
        @if let Some(i) = item { p { (ui::post_button(&format!("/items/{}/delete", i.id), "Delete item", "danger", Some("Delete this item? Its sales history stays in reports."))) } }
        script { (ui::raw("(function(){function s(id,on){var e=document.getElementById(id);if(e)e.style.display=on?'':'none'}\
            var hv=document.getElementById('has_variants'),ic=document.getElementById('is_composite');\
            function u(){s('simple-fields',!hv.checked);s('variant-fields',hv.checked);s('composite-fields',ic.checked)}\
            hv.addEventListener('change',u);ic.addEventListener('change',u);u()})()")) }
    }))
}

#[derive(Deserialize)]
struct ItemForm {
    name: String,
    category_id: Option<String>,
    supplier_id: Option<String>,
    description: String,
    sold_by: String,
    color: Option<String>,
    has_variants: Option<String>,
    price: String,
    cost: String,
    sku: String,
    barcode: String,
    option1: String,
    option2: String,
    option3: String,
    #[serde(default)]
    variant_id: Vec<String>,
    #[serde(default)]
    opt1: Vec<String>,
    #[serde(default)]
    opt2: Vec<String>,
    #[serde(default)]
    opt3: Vec<String>,
    #[serde(default)]
    v_price: Vec<String>,
    #[serde(default)]
    v_cost: Vec<String>,
    #[serde(default)]
    v_sku: Vec<String>,
    #[serde(default)]
    v_barcode: Vec<String>,
    track_stock: Option<String>,
    is_composite: Option<String>,
    #[serde(default)]
    comp_variant: Vec<String>,
    #[serde(default)]
    comp_qty: Vec<String>,
    #[serde(default)]
    tax_ids: Vec<i64>,
    #[serde(default)]
    modifier_ids: Vec<i64>,
}

struct VariantIn {
    id: Option<i64>,
    opts: [String; 3],
    price: Option<i64>,
    cost: i64,
    sku: String,
    barcode: String,
}

fn opt_id(s: &Option<String>) -> Option<i64> {
    s.as_deref().and_then(|v| v.trim().parse().ok())
}

fn parse_price(ctx: &Ctx, s: &str, what: &str) -> AppResult<Option<i64>> {
    if s.trim().is_empty() {
        return Ok(None);
    }
    match ctx.parse_money(s) {
        Some(v) if v >= 0 => Ok(Some(v)),
        _ => Err(bad(format!("{what} must be an amount like 12.50."))),
    }
}

fn collect_variants(ctx: &Ctx, f: &ItemForm) -> AppResult<Vec<VariantIn>> {
    let has_variants = f.has_variants.is_some();
    if !has_variants {
        return Ok(vec![VariantIn {
            id: None,
            opts: [String::new(), String::new(), String::new()],
            price: parse_price(ctx, &f.price, "Price")?,
            cost: parse_price(ctx, &f.cost, "Cost")?.unwrap_or(0),
            sku: f.sku.trim().to_string(),
            barcode: f.barcode.trim().to_string(),
        }]);
    }
    if f.option1.trim().is_empty() {
        return Err(bad("Name the first option (for example Size) or untick \"This item has variants\"."));
    }
    let get = |v: &Vec<String>, i: usize| v.get(i).map(|s| s.trim().to_string()).unwrap_or_default();
    let mut out = Vec::new();
    for i in 0..f.opt1.len() {
        let opts = [get(&f.opt1, i), get(&f.opt2, i), get(&f.opt3, i)];
        if opts.iter().all(|o| o.is_empty()) {
            continue;
        }
        out.push(VariantIn {
            id: f.variant_id.get(i).and_then(|s| s.trim().parse().ok()),
            opts,
            price: parse_price(ctx, &get(&f.v_price, i), "Variant price")?,
            cost: parse_price(ctx, &get(&f.v_cost, i), "Variant cost")?.unwrap_or(0),
            sku: get(&f.v_sku, i),
            barcode: get(&f.v_barcode, i),
        });
    }
    if out.is_empty() {
        return Err(bad("Add at least one variant with an option value."));
    }
    let mut seen = std::collections::HashSet::new();
    for v in &out {
        if !seen.insert(v.opts.clone()) {
            return Err(bad(format!("Two variants have the same options ({}).", variant_label(&v.opts[0], &v.opts[1], &v.opts[2]))));
        }
    }
    Ok(out)
}

async fn next_sku(conn: &mut SqliteConnection, business_id: i64) -> anyhow::Result<String> {
    let max: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(CAST(sku AS INTEGER)) FROM variants WHERE business_id = ? AND sku <> '' AND sku NOT GLOB '*[^0-9]*'",
    )
    .bind(business_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(max.map(|m| m + 1).unwrap_or(10000).max(10000).to_string())
}

async fn variant_has_history(conn: &mut SqliteConnection, vid: i64) -> anyhow::Result<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM receipt_lines WHERE variant_id = ?1) + (SELECT COUNT(*) FROM stock_movements WHERE variant_id = ?1) \
         + (SELECT COUNT(*) FROM purchase_order_lines WHERE variant_id = ?1) + (SELECT COUNT(*) FROM transfer_order_lines WHERE variant_id = ?1) \
         + (SELECT COUNT(*) FROM stock_adjustment_lines WHERE variant_id = ?1) + (SELECT COUNT(*) FROM inventory_count_lines WHERE variant_id = ?1) \
         + (SELECT COUNT(*) FROM production_lines WHERE variant_id = ?1) + (SELECT COUNT(*) FROM composite_components WHERE component_variant_id = ?1)",
    )
    .bind(vid)
    .fetch_one(&mut *conn)
    .await?;
    Ok(n > 0)
}

/// Create or update an item and its variants in one transaction. Returns the item id.
async fn save_item(st: &AppState, ctx: &Ctx, existing: Option<&Item>, f: &ItemForm) -> AppResult<i64> {
    let name = f.name.trim();
    if name.is_empty() {
        return Err(bad("Give the item a name."));
    }
    let variants = collect_variants(ctx, f)?;
    let has_variants = f.has_variants.is_some();
    let composite = f.is_composite.is_some();
    if composite && has_variants {
        return Err(bad("Composite items can't have variants."));
    }
    let category = opt_id(&f.category_id);
    if let Some(c) = category {
        let ok: Option<i64> = sqlx::query_scalar("SELECT id FROM categories WHERE id = ? AND business_id = ?").bind(c).bind(ctx.business_id).fetch_optional(&st.db).await?;
        if ok.is_none() {
            return Err(AppError::NotFound);
        }
    }
    let supplier = opt_id(&f.supplier_id);
    if let Some(s) = supplier {
        let ok: Option<i64> = sqlx::query_scalar("SELECT id FROM suppliers WHERE id = ? AND business_id = ?").bind(s).bind(ctx.business_id).fetch_optional(&st.db).await?;
        if ok.is_none() {
            return Err(AppError::NotFound);
        }
    }
    let (o1, o2, o3) = if has_variants {
        (f.option1.trim(), f.option2.trim(), f.option3.trim())
    } else {
        ("", "", "")
    };
    let color = f.color.as_deref().map(safe_color).unwrap_or(COLORS[0]);
    let sold_by = if f.sold_by == "weight" { "weight" } else { "each" };
    let now = timeutil::now();
    let mut tx = st.db.begin().await?;
    let item_id = match existing {
        Some(it) => {
            sqlx::query(
                "UPDATE items SET category_id = ?, supplier_id = ?, name = ?, description = ?, sold_by = ?, track_stock = ?, \
                 is_composite = ?, color = ?, option1 = ?, option2 = ?, option3 = ?, updated_at = ? WHERE id = ?",
            )
            .bind(category)
            .bind(supplier)
            .bind(name)
            .bind(f.description.trim())
            .bind(sold_by)
            .bind(f.track_stock.is_some())
            .bind(composite)
            .bind(color)
            .bind(o1)
            .bind(o2)
            .bind(o3)
            .bind(now)
            .bind(it.id)
            .execute(&mut *tx)
            .await?;
            it.id
        }
        None => sqlx::query_scalar(
            "INSERT INTO items (business_id, category_id, supplier_id, name, description, sold_by, track_stock, is_composite, color, \
             option1, option2, option3, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?) RETURNING id",
        )
        .bind(ctx.business_id)
        .bind(category)
        .bind(supplier)
        .bind(name)
        .bind(f.description.trim())
        .bind(sold_by)
        .bind(f.track_stock.is_some())
        .bind(composite)
        .bind(color)
        .bind(o1)
        .bind(o2)
        .bind(o3)
        .bind(now)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?,
    };

    // Variants: match by id when given; for a simple item reuse the first existing variant.
    let old: Vec<(i64,)> = sqlx::query_as("SELECT id FROM variants WHERE item_id = ? ORDER BY sort, id").bind(item_id).fetch_all(&mut *tx).await?;
    let old_ids: Vec<i64> = old.into_iter().map(|r| r.0).collect();
    let mut kept: Vec<i64> = Vec::new();
    for (sort, v) in variants.iter().enumerate() {
        let target = match v.id {
            Some(id) if old_ids.contains(&id) => Some(id),
            Some(_) => return Err(AppError::NotFound),
            None if !has_variants => old_ids.first().copied(),
            None => None,
        };
        let sku = if v.sku.is_empty() { next_sku(&mut tx, ctx.business_id).await? } else { v.sku.clone() };
        let res = match target {
            Some(id) => sqlx::query(
                "UPDATE variants SET opt1 = ?, opt2 = ?, opt3 = ?, sku = ?, barcode = ?, price = ?, cost = ?, sort = ? WHERE id = ?",
            )
            .bind(&v.opts[0])
            .bind(&v.opts[1])
            .bind(&v.opts[2])
            .bind(&sku)
            .bind(&v.barcode)
            .bind(v.price)
            .bind(v.cost)
            .bind(sort as i64)
            .bind(id)
            .execute(&mut *tx)
            .await
            .map(|_| id),
            None => sqlx::query_scalar::<_, i64>(
                "INSERT INTO variants (business_id, item_id, opt1, opt2, opt3, sku, barcode, price, cost, sort) \
                 VALUES (?,?,?,?,?,?,?,?,?,?) RETURNING id",
            )
            .bind(ctx.business_id)
            .bind(item_id)
            .bind(&v.opts[0])
            .bind(&v.opts[1])
            .bind(&v.opts[2])
            .bind(&sku)
            .bind(&v.barcode)
            .bind(v.price)
            .bind(v.cost)
            .bind(sort as i64)
            .fetch_one(&mut *tx)
            .await,
        };
        let vid = match res {
            Ok(id) => id,
            Err(sqlx::Error::Database(e)) if e.message().contains("UNIQUE") => {
                return Err(bad(format!("SKU {sku} is already used by another item.")));
            }
            Err(e) => return Err(e.into()),
        };
        kept.push(vid);
        // new variants are available in every store
        sqlx::query("INSERT OR IGNORE INTO variant_stores (variant_id, store_id) SELECT ?, id FROM stores WHERE business_id = ?")
            .bind(vid)
            .bind(ctx.business_id)
            .execute(&mut *tx)
            .await?;
    }
    for id in old_ids.iter().filter(|id| !kept.contains(id)) {
        if variant_has_history(&mut tx, *id).await? {
            return Err(bad("A removed variant has sales or stock history, so it can't be deleted. Keep it in the list."));
        }
        sqlx::query("DELETE FROM variants WHERE id = ?").bind(id).execute(&mut *tx).await?;
    }

    // composite components (single-variant items only)
    let vid0 = kept[0];
    sqlx::query("DELETE FROM composite_components WHERE variant_id = ?").bind(vid0).execute(&mut *tx).await?;
    if composite {
        let mut n = 0;
        for (i, cv) in f.comp_variant.iter().enumerate() {
            let Ok(cid) = cv.trim().parse::<i64>() else { continue };
            let qty = f.comp_qty.get(i).and_then(|q| money::parse_qty(q)).unwrap_or(0.0);
            if qty <= 0.0 {
                return Err(bad("Each component needs a quantity above zero."));
            }
            let ok: Option<i64> = sqlx::query_scalar(
                "SELECT v.id FROM variants v JOIN items i ON i.id = v.item_id WHERE v.id = ? AND i.business_id = ? AND i.deleted = 0 AND i.id <> ?",
            )
            .bind(cid)
            .bind(ctx.business_id)
            .bind(item_id)
            .fetch_optional(&mut *tx)
            .await?;
            if ok.is_none() {
                return Err(AppError::NotFound);
            }
            sqlx::query("INSERT OR REPLACE INTO composite_components (variant_id, component_variant_id, quantity) VALUES (?,?,?)")
                .bind(vid0)
                .bind(cid)
                .bind(qty)
                .execute(&mut *tx)
                .await?;
            n += 1;
        }
        if n == 0 {
            return Err(bad("A composite item needs at least one component."));
        }
    }

    // taxes and modifiers
    sqlx::query("DELETE FROM item_taxes WHERE item_id = ?").bind(item_id).execute(&mut *tx).await?;
    for t in &f.tax_ids {
        sqlx::query("INSERT OR IGNORE INTO item_taxes (item_id, tax_id) SELECT ?, id FROM taxes WHERE id = ? AND business_id = ?")
            .bind(item_id)
            .bind(t)
            .bind(ctx.business_id)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("DELETE FROM item_modifiers WHERE item_id = ?").bind(item_id).execute(&mut *tx).await?;
    for m in &f.modifier_ids {
        sqlx::query("INSERT OR IGNORE INTO item_modifiers (item_id, modifier_id) SELECT ?, id FROM modifiers WHERE id = ? AND business_id = ?")
            .bind(item_id)
            .bind(m)
            .bind(ctx.business_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    webhooks::fire(st, ctx.business_id, "items.updated", json!({ "item_id": item_id, "name": name }));
    Ok(item_id)
}

async fn item_new(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("items")?;
    item_form(&st, &ctx, None).await
}

async fn item_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<ItemForm>) -> AppResult<Redirect> {
    ctx.require("items")?;
    let id = save_item(&st, &ctx, None, &f).await?;
    let stores = db::stores(&st.db, ctx.business_id).await?;
    // with stock tracking, go straight to entering opening stock
    if f.track_stock.is_some() && !stores.is_empty() {
        return Ok(Redirect::to(&format!("/items/{id}/stores")));
    }
    Ok(Redirect::to("/items"))
}

async fn item_edit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("items")?;
    let it = load_item(&st, &ctx, id).await?;
    item_form(&st, &ctx, Some(&it)).await
}

async fn item_update(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<ItemForm>) -> AppResult<Redirect> {
    ctx.require("items")?;
    let it = load_item(&st, &ctx, id).await?;
    save_item(&st, &ctx, Some(&it), &f).await?;
    Ok(Redirect::to("/items"))
}

async fn item_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("items")?;
    load_item(&st, &ctx, id).await?;
    let used_as_component: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM composite_components c JOIN variants v ON v.id = c.component_variant_id \
         JOIN variants pv ON pv.id = c.variant_id JOIN items pi ON pi.id = pv.item_id WHERE v.item_id = ? AND pi.deleted = 0",
    )
    .bind(id)
    .fetch_one(&st.db)
    .await?;
    if used_as_component > 0 {
        return Err(bad("This item is a component of a composite item. Remove it there first."));
    }
    // soft delete keeps receipts, documents and history intact
    sqlx::query("UPDATE items SET deleted = 1, updated_at = ? WHERE id = ?").bind(timeutil::now()).bind(id).execute(&st.db).await?;
    webhooks::fire(&st, ctx.business_id, "items.updated", json!({ "item_id": id, "deleted": true }));
    Ok(Redirect::to("/items"))
}

// ======================= per-store prices and stock =======================

#[derive(sqlx::FromRow)]
struct StoreCell {
    variant_id: i64,
    store_id: i64,
    store: String,
    opt1: String,
    opt2: String,
    opt3: String,
    base_price: Option<i64>,
    available: bool,
    price: Option<i64>,
    in_stock: f64,
    low_stock: Option<f64>,
    optimal_stock: Option<f64>,
}

async fn item_stores(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("items")?;
    let it = load_item(&st, &ctx, id).await?;
    // make sure every variant has a row for every store
    sqlx::query(
        "INSERT OR IGNORE INTO variant_stores (variant_id, store_id) SELECT v.id, s.id FROM variants v, stores s \
         WHERE v.item_id = ? AND s.business_id = ?",
    )
    .bind(id)
    .bind(ctx.business_id)
    .execute(&st.db)
    .await?;
    let cells = sqlx::query_as::<_, StoreCell>(
        "SELECT vs.variant_id, vs.store_id, s.name AS store, v.opt1, v.opt2, v.opt3, v.price AS base_price, vs.available, vs.price, \
                vs.in_stock, vs.low_stock, vs.optimal_stock \
         FROM variant_stores vs JOIN variants v ON v.id = vs.variant_id JOIN stores s ON s.id = vs.store_id \
         WHERE v.item_id = ? AND s.business_id = ? ORDER BY v.sort, v.id, s.name",
    )
    .bind(id)
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let stock_editable = it.track_stock;
    Ok(ui::page(&ctx, &format!("{}: stores and stock", it.name), "/items", html! {
        p { a href=(format!("/items/{id}")) { "← Back to item" } }
        @if !it.track_stock { p.notice { "This item doesn't track stock. Turn on \"Track stock\" on the item to manage stock levels." } }
        @if it.track_stock { p.muted { "Changing \"In stock\" here records a stock edit in Inventory history. For deliveries, use purchase orders or stock adjustments." } }
        form.stack method="post" style="max-width:none" {
            div.table-wrap { table.data {
                thead { tr {
                    th { "Variant" } th { "Store" } th { "Available" } th { "Store price" }
                    @if stock_editable { th { "In stock" } th { "Low stock at" } th { "Optimal stock" } }
                } }
                tbody { @for c in &cells {
                    @let k = format!("{}-{}", c.variant_id, c.store_id);
                    tr {
                        td { @let vl = variant_label(&c.opt1, &c.opt2, &c.opt3); @if vl.is_empty() { (it.name) } @else { (vl) } }
                        td { (c.store) }
                        td { input type="checkbox" name=(format!("avail-{k}")) checked[c.available]; input type="hidden" name="cell" value=(k); }
                        td { input name=(format!("price-{k}")) inputmode="decimal" value=(c.price.map(|p| ctx.amount(p)).unwrap_or_default())
                                placeholder=(c.base_price.map(|p| ctx.amount(p)).unwrap_or("Variable".into())); }
                        @if stock_editable {
                            td { input name=(format!("stock-{k}")) inputmode="decimal" value=(fmt_qty(c.in_stock)); }
                            td { input name=(format!("low-{k}")) inputmode="decimal" value=(c.low_stock.map(fmt_qty).unwrap_or_default()); }
                            td { input name=(format!("opt-{k}")) inputmode="decimal" value=(c.optimal_stock.map(fmt_qty).unwrap_or_default()); }
                        }
                    }
                } }
            } }
            p.muted { "Leave the store price empty to use the item's price." }
            div.form-actions { button.btn.primary type="submit" { "Save" } a.btn href="/items" { "Done" } }
        }
    }))
}

async fn item_stores_save(
    ctx: Ctx,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> AppResult<Redirect> {
    ctx.require("items")?;
    let it = load_item(&st, &ctx, id).await?;
    let map: HashMap<&str, &str> = pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let cells: Vec<&str> = pairs.iter().filter(|(k, _)| k == "cell").map(|(_, v)| v.as_str()).collect();
    let valid: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT vs.variant_id, vs.store_id FROM variant_stores vs JOIN variants v ON v.id = vs.variant_id WHERE v.item_id = ?",
    )
    .bind(id)
    .fetch_all(&st.db)
    .await?;
    let mut tx = st.db.begin().await?;
    let mut stock_changed = false;
    for k in cells {
        let mut parts = k.splitn(2, '-');
        let (Some(Ok(vid)), Some(Ok(sid))) = (parts.next().map(str::parse::<i64>), parts.next().map(str::parse::<i64>)) else { continue };
        if !valid.contains(&(vid, sid)) {
            return Err(AppError::NotFound);
        }
        let avail = map.contains_key(format!("avail-{k}").as_str());
        let price = match map.get(format!("price-{k}").as_str()) {
            Some(s) => parse_price(&ctx, s, "Store price")?,
            None => None,
        };
        let qty_of = |key: String| -> AppResult<Option<f64>> {
            match map.get(key.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                None => Ok(None),
                Some(s) => money::parse_qty(s).map(Some).ok_or_else(|| bad(format!("\"{s}\" isn't a number."))),
            }
        };
        let low = qty_of(format!("low-{k}"))?;
        let optimal = qty_of(format!("opt-{k}"))?;
        sqlx::query("UPDATE variant_stores SET available = ?, price = ?, low_stock = ?, optimal_stock = ? WHERE variant_id = ? AND store_id = ?")
            .bind(avail)
            .bind(price)
            .bind(if it.track_stock { low } else { None })
            .bind(if it.track_stock { optimal } else { None })
            .bind(vid)
            .bind(sid)
            .execute(&mut *tx)
            .await?;
        if it.track_stock {
            if let Some(level) = qty_of(format!("stock-{k}"))? {
                let cost: i64 = sqlx::query_scalar("SELECT cost FROM variants WHERE id = ?").bind(vid).fetch_one(&mut *tx).await?;
                let before = stock::level(&mut tx, vid, sid).await?;
                if (before - level).abs() > 1e-9 {
                    stock::set_level(
                        &mut tx,
                        Move {
                            business_id: ctx.business_id,
                            store_id: sid,
                            variant_id: vid,
                            employee_id: Some(ctx.employee_id),
                            reason: "edit",
                            ref_kind: "item",
                            ref_id: Some(id),
                            qty: 0.0,
                            cost,
                        },
                        level,
                    )
                    .await?;
                    stock_changed = true;
                }
            }
        }
    }
    tx.commit().await?;
    if stock_changed {
        webhooks::fire(&st, ctx.business_id, "inventory.updated", json!({ "item_id": id }));
    }
    webhooks::fire(&st, ctx.business_id, "items.updated", json!({ "item_id": id }));
    Ok(Redirect::to(&format!("/items/{id}/stores")))
}

// ======================= CSV export =======================

#[derive(Deserialize)]
struct CsvQ {
    store: Option<String>,
}

#[derive(sqlx::FromRow)]
struct CsvRow {
    item_id: i64,
    name: String,
    category: Option<String>,
    sold_by: String,
    track_stock: bool,
    option1: String,
    option2: String,
    option3: String,
    opt1: String,
    opt2: String,
    opt3: String,
    sku: String,
    barcode: String,
    price: Option<i64>,
    cost: i64,
    in_stock: Option<f64>,
}

async fn item_csv(ctx: Ctx, State(st): State<AppState>, Query(q): Query<CsvQ>) -> AppResult<Response> {
    ctx.require("items")?;
    let store: Option<i64> = q.store.as_deref().and_then(|s| s.parse().ok());
    let rows = sqlx::query_as::<_, CsvRow>(
        "SELECT i.id AS item_id, i.name, c.name AS category, i.sold_by, i.track_stock, i.option1, i.option2, i.option3, \
                v.opt1, v.opt2, v.opt3, v.sku, v.barcode, v.price, v.cost, \
                (SELECT SUM(vs.in_stock) FROM variant_stores vs WHERE vs.variant_id = v.id AND (?1 IS NULL OR vs.store_id = ?1)) AS in_stock \
         FROM items i JOIN variants v ON v.item_id = i.id LEFT JOIN categories c ON c.id = i.category_id \
         WHERE i.business_id = ?2 AND i.deleted = 0 ORDER BY i.name, v.sort, v.id",
    )
    .bind(store)
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let mut out = ui::csv::row(
        &["Item ID", "Name", "Category", "Sold by", "Option 1", "Value 1", "Option 2", "Value 2", "Option 3", "Value 3", "SKU", "Barcode", "Price", "Cost", "Track stock", "In stock"]
            .map(String::from),
    );
    for r in rows {
        out.push_str(&ui::csv::row(&[
            r.item_id.to_string(),
            r.name,
            r.category.unwrap_or_default(),
            r.sold_by,
            r.option1,
            r.opt1,
            r.option2,
            r.opt2,
            r.option3,
            r.opt3,
            r.sku,
            r.barcode,
            r.price.map(|p| ctx.amount(p)).unwrap_or("variable".into()),
            ctx.amount(r.cost),
            if r.track_stock { "Y".into() } else { "N".into() },
            if r.track_stock { fmt_qty(r.in_stock.unwrap_or(0.0)) } else { String::new() },
        ]));
    }
    Ok(ui::csv::download("items.csv", out))
}

// ======================= categories =======================

#[derive(sqlx::FromRow)]
struct Category {
    id: i64,
    name: String,
    color: String,
    items: i64,
}

async fn cat_list(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("items")?;
    let rows = sqlx::query_as::<_, Category>(
        "SELECT c.id, c.name, c.color, (SELECT COUNT(*) FROM items i WHERE i.category_id = c.id AND i.deleted = 0) AS items \
         FROM categories c WHERE c.business_id = ? ORDER BY c.name",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    Ok(ui::page(&ctx, "Categories", "/items/categories", html! {
        div.toolbar { span.spacer {} a.btn.primary href="/items/categories/new" { "+ Add category" } }
        @if rows.is_empty() { (ui::empty("No categories yet. Group items to find them faster at the POS.", Some(("Add category", "/items/categories/new")))) }
        @else { div.table-wrap { table.data {
            thead { tr { th { "Name" } th.num { "Items" } } }
            tbody { @for c in &rows { tr {
                td { (color_swatch(&c.color)) a href=(format!("/items/categories/{}", c.id)) { (c.name) } }
                td.num { a href=(format!("/items?category={}", c.id)) { (c.items) } }
            } } }
        } } }
    }))
}

fn cat_form(ctx: &Ctx, c: Option<&Category>) -> Html<String> {
    let title = if c.is_some() { "Edit category" } else { "New category" };
    let action = c.map(|c| format!("/items/categories/{}", c.id)).unwrap_or("/items/categories/new".into());
    ui::page(ctx, title, "/items/categories", html! {
        form.stack method="post" action=(action) {
            label.field { span { "Name" } input name="name" value=(c.map(|c| c.name.as_str()).unwrap_or("")) required autofocus; }
            div.field { span.muted { "Colour" } (color_picker("color", c.map(|c| c.color.as_str()).unwrap_or(COLORS[0]))) }
            div.form-actions { button.btn.primary type="submit" { "Save" } a.btn href="/items/categories" { "Cancel" } }
        }
        @if let Some(c) = c { p { (ui::post_button(&format!("/items/categories/{}/delete", c.id), "Delete category", "danger", Some("Delete this category? Its items become uncategorised."))) } }
    })
}

#[derive(Deserialize)]
struct CatForm {
    name: String,
    color: Option<String>,
}

async fn load_cat(st: &AppState, ctx: &Ctx, id: i64) -> AppResult<Category> {
    sqlx::query_as::<_, Category>("SELECT id, name, color, 0 AS items FROM categories WHERE id = ? AND business_id = ?")
        .bind(id)
        .bind(ctx.business_id)
        .fetch_optional(&st.db)
        .await?
        .ok_or(AppError::NotFound)
}

async fn cat_new(ctx: Ctx) -> AppResult<Html<String>> {
    ctx.require("items")?;
    Ok(cat_form(&ctx, None))
}
async fn cat_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<CatForm>) -> AppResult<Redirect> {
    ctx.require("items")?;
    if f.name.trim().is_empty() {
        return Err(bad("Give the category a name."));
    }
    sqlx::query("INSERT INTO categories (business_id, name, color) VALUES (?,?,?)")
        .bind(ctx.business_id)
        .bind(f.name.trim())
        .bind(f.color.as_deref().map(safe_color).unwrap_or(COLORS[0]))
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/items/categories"))
}
async fn cat_edit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("items")?;
    let c = load_cat(&st, &ctx, id).await?;
    Ok(cat_form(&ctx, Some(&c)))
}
async fn cat_update(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<CatForm>) -> AppResult<Redirect> {
    ctx.require("items")?;
    load_cat(&st, &ctx, id).await?;
    if f.name.trim().is_empty() {
        return Err(bad("Give the category a name."));
    }
    sqlx::query("UPDATE categories SET name = ?, color = ? WHERE id = ?")
        .bind(f.name.trim())
        .bind(f.color.as_deref().map(safe_color).unwrap_or(COLORS[0]))
        .bind(id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/items/categories"))
}
async fn cat_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("items")?;
    load_cat(&st, &ctx, id).await?;
    sqlx::query("DELETE FROM categories WHERE id = ?").bind(id).execute(&st.db).await?;
    Ok(Redirect::to("/items/categories"))
}

// ======================= modifiers =======================

#[derive(sqlx::FromRow)]
struct Modifier {
    id: i64,
    name: String,
    sort: i64,
}

async fn mod_list(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("items")?;
    let rows: Vec<(i64, String, Option<String>, i64)> = sqlx::query_as(
        "SELECT m.id, m.name, (SELECT GROUP_CONCAT(o.name, ', ') FROM (SELECT name FROM modifier_options WHERE modifier_id = m.id ORDER BY sort, id) o), \
                (SELECT COUNT(*) FROM item_modifiers im JOIN items i ON i.id = im.item_id WHERE im.modifier_id = m.id AND i.deleted = 0) \
         FROM modifiers m WHERE m.business_id = ? ORDER BY m.sort, m.name",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    Ok(ui::page(&ctx, "Modifiers", "/items/modifiers", html! {
        div.toolbar { span.spacer {} a.btn.primary href="/items/modifiers/new" { "+ Add modifier" } }
        @if rows.is_empty() { (ui::empty("No modifiers yet. Modifiers are add-ons like \"Extra cheese\" or milk choices.", Some(("Add modifier", "/items/modifiers/new")))) }
        @else { div.table-wrap { table.data {
            thead { tr { th { "Name" } th { "Options" } th.num { "Items" } } }
            tbody { @for (id, name, opts, items) in &rows { tr {
                td { a href=(format!("/items/modifiers/{id}")) { (name) } }
                td.muted { (opts.as_deref().unwrap_or("")) }
                td.num { (items) }
            } } }
        } } }
    }))
}

fn option_row(ctx: &Ctx, o: Option<&(i64, String, i64)>) -> Markup {
    html! { tr {
        td { input name="opt_name" value=(o.map(|o| o.1.as_str()).unwrap_or("")) placeholder="e.g. Large"; }
        td { input name="opt_price" inputmode="decimal" value=(o.map(|o| ctx.amount(o.2)).unwrap_or_default()) placeholder="0.00"; }
        td { button.btn.small.danger type="button" data-remove-line { "✕" } }
    } }
}

async fn mod_form(st: &AppState, ctx: &Ctx, m: Option<&Modifier>) -> AppResult<Html<String>> {
    let mid = m.map(|m| m.id).unwrap_or(0);
    let opts: Vec<(i64, String, i64)> = sqlx::query_as("SELECT id, name, price FROM modifier_options WHERE modifier_id = ? ORDER BY sort, id")
        .bind(mid)
        .fetch_all(&st.db)
        .await?;
    let items: Vec<(i64, String, bool)> = sqlx::query_as(
        "SELECT i.id, i.name, EXISTS(SELECT 1 FROM item_modifiers im WHERE im.item_id = i.id AND im.modifier_id = ?) \
         FROM items i WHERE i.business_id = ? AND i.deleted = 0 ORDER BY i.name",
    )
    .bind(mid)
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let title = if m.is_some() { "Edit modifier" } else { "New modifier" };
    let action = m.map(|m| format!("/items/modifiers/{}", m.id)).unwrap_or("/items/modifiers/new".into());
    Ok(ui::page(ctx, title, "/items/modifiers", html! {
        form.stack method="post" action=(action) {
            div.grid2 {
                label.field { span { "Name" } input name="name" value=(m.map(|m| m.name.as_str()).unwrap_or("")) required autofocus; }
                label.field { span { "Order" } input type="number" name="sort" value=(m.map(|m| m.sort).unwrap_or(0)); }
            }
            div.card data-line-editor {
                h2 { "Options" }
                div.table-wrap { table.data data-lines {
                    thead { tr { th { "Option" } th { "Price" } th {} } }
                    tbody {
                        @for o in &opts { (option_row(ctx, Some(o))) }
                        @if opts.is_empty() { (option_row(ctx, None)) }
                    }
                } }
                template data-line-template { (option_row(ctx, None)) }
                p { button.btn type="button" data-add-line { "+ Add option" } }
            }
            div.card {
                h2 { "Available for items" }
                @if items.is_empty() { p.muted { "No items yet." } }
                div.grid3 { @for (id, name, on) in &items { label.check { input type="checkbox" name="item_ids" value=(id) checked[*on]; (name) } } }
            }
            div.form-actions { button.btn.primary type="submit" { "Save" } a.btn href="/items/modifiers" { "Cancel" } }
        }
        @if let Some(m) = m { p { (ui::post_button(&format!("/items/modifiers/{}/delete", m.id), "Delete modifier", "danger", Some("Delete this modifier?"))) } }
    }))
}

#[derive(Deserialize)]
struct ModForm {
    name: String,
    sort: Option<String>,
    #[serde(default)]
    opt_name: Vec<String>,
    #[serde(default)]
    opt_price: Vec<String>,
    #[serde(default)]
    item_ids: Vec<i64>,
}

async fn mod_save(st: &AppState, ctx: &Ctx, id: Option<i64>, f: &ModForm) -> AppResult<()> {
    if f.name.trim().is_empty() {
        return Err(bad("Give the modifier a name."));
    }
    let mut opts = Vec::new();
    for (i, n) in f.opt_name.iter().enumerate() {
        if n.trim().is_empty() {
            continue;
        }
        let price = parse_price(ctx, f.opt_price.get(i).map(|s| s.as_str()).unwrap_or(""), "Option price")?.unwrap_or(0);
        opts.push((n.trim().to_string(), price));
    }
    if opts.is_empty() {
        return Err(bad("Add at least one option."));
    }
    let sort = f.sort.as_deref().and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0);
    let mut tx = st.db.begin().await?;
    let id = match id {
        Some(id) => {
            sqlx::query("UPDATE modifiers SET name = ?, sort = ? WHERE id = ?").bind(f.name.trim()).bind(sort).bind(id).execute(&mut *tx).await?;
            id
        }
        None => sqlx::query_scalar("INSERT INTO modifiers (business_id, name, sort) VALUES (?,?,?) RETURNING id")
            .bind(ctx.business_id)
            .bind(f.name.trim())
            .bind(sort)
            .fetch_one(&mut *tx)
            .await?,
    };
    // options are matched by position so their ids (used in sales history) stay stable when only prices change
    let existing: Vec<(i64,)> = sqlx::query_as("SELECT id FROM modifier_options WHERE modifier_id = ? ORDER BY sort, id").bind(id).fetch_all(&mut *tx).await?;
    for (i, (name, price)) in opts.iter().enumerate() {
        match existing.get(i) {
            Some((oid,)) => {
                sqlx::query("UPDATE modifier_options SET name = ?, price = ?, sort = ? WHERE id = ?").bind(name).bind(price).bind(i as i64).bind(oid).execute(&mut *tx).await?;
            }
            None => {
                sqlx::query("INSERT INTO modifier_options (modifier_id, name, price, sort) VALUES (?,?,?,?)").bind(id).bind(name).bind(price).bind(i as i64).execute(&mut *tx).await?;
            }
        }
    }
    for (oid,) in existing.iter().skip(opts.len()) {
        sqlx::query("DELETE FROM modifier_options WHERE id = ?").bind(oid).execute(&mut *tx).await?;
    }
    sqlx::query("DELETE FROM item_modifiers WHERE modifier_id = ?").bind(id).execute(&mut *tx).await?;
    for item in &f.item_ids {
        sqlx::query("INSERT OR IGNORE INTO item_modifiers (item_id, modifier_id) SELECT id, ? FROM items WHERE id = ? AND business_id = ?")
            .bind(id)
            .bind(item)
            .bind(ctx.business_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn load_mod(st: &AppState, ctx: &Ctx, id: i64) -> AppResult<Modifier> {
    sqlx::query_as::<_, Modifier>("SELECT id, name, sort FROM modifiers WHERE id = ? AND business_id = ?")
        .bind(id)
        .bind(ctx.business_id)
        .fetch_optional(&st.db)
        .await?
        .ok_or(AppError::NotFound)
}

async fn mod_new(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("items")?;
    mod_form(&st, &ctx, None).await
}
async fn mod_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<ModForm>) -> AppResult<Redirect> {
    ctx.require("items")?;
    mod_save(&st, &ctx, None, &f).await?;
    Ok(Redirect::to("/items/modifiers"))
}
async fn mod_edit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("items")?;
    let m = load_mod(&st, &ctx, id).await?;
    mod_form(&st, &ctx, Some(&m)).await
}
async fn mod_update(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<ModForm>) -> AppResult<Redirect> {
    ctx.require("items")?;
    load_mod(&st, &ctx, id).await?;
    mod_save(&st, &ctx, Some(id), &f).await?;
    Ok(Redirect::to("/items/modifiers"))
}
async fn mod_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("items")?;
    load_mod(&st, &ctx, id).await?;
    sqlx::query("DELETE FROM modifiers WHERE id = ?").bind(id).execute(&st.db).await?;
    Ok(Redirect::to("/items/modifiers"))
}

// ======================= discounts =======================

#[derive(sqlx::FromRow)]
struct Discount {
    id: i64,
    name: String,
    kind: String,
    value: f64,
    restricted: bool,
}

fn disc_value(ctx: &Ctx, d: &Discount) -> String {
    if d.kind == "percent" {
        format!("{}%", money::fmt_pct(d.value))
    } else {
        ctx.money(d.value.round() as i64)
    }
}

async fn disc_list(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("items")?;
    let rows = sqlx::query_as::<_, Discount>("SELECT id, name, kind, value, restricted FROM discounts WHERE business_id = ? ORDER BY name")
        .bind(ctx.business_id)
        .fetch_all(&st.db)
        .await?;
    Ok(ui::page(&ctx, "Discounts", "/items/discounts", html! {
        div.toolbar { span.spacer {} a.btn.primary href="/items/discounts/new" { "+ Add discount" } }
        @if rows.is_empty() { (ui::empty("No discounts yet.", Some(("Add discount", "/items/discounts/new")))) }
        @else { div.table-wrap { table.data {
            thead { tr { th { "Name" } th.num { "Value" } th { "Access" } } }
            tbody { @for d in &rows { tr {
                td { a href=(format!("/items/discounts/{}", d.id)) { (d.name) } }
                td.num { (disc_value(&ctx, d)) }
                td { @if d.restricted { span.badge.warn { "Restricted" } } @else { span.badge { "All cashiers" } } }
            } } }
        } } }
    }))
}

fn disc_form(ctx: &Ctx, d: Option<&Discount>) -> Html<String> {
    let title = if d.is_some() { "Edit discount" } else { "New discount" };
    let action = d.map(|d| format!("/items/discounts/{}", d.id)).unwrap_or("/items/discounts/new".into());
    let value = d.map(|d| if d.kind == "percent" { money::fmt_pct(d.value) } else { ctx.amount(d.value.round() as i64) }).unwrap_or_default();
    ui::page(ctx, title, "/items/discounts", html! {
        form.stack method="post" action=(action) {
            div.grid3 {
                label.field { span { "Name" } input name="name" value=(d.map(|d| d.name.as_str()).unwrap_or("")) required autofocus; }
                label.field { span { "Type" } select name="kind" {
                    option value="percent" selected[d.map(|d| d.kind == "percent").unwrap_or(true)] { "Percentage" }
                    option value="amount" selected[d.map(|d| d.kind == "amount").unwrap_or(false)] { "Amount" }
                } }
                label.field { span { "Value" } input name="value" inputmode="decimal" value=(value) required; }
            }
            label.check { input type="checkbox" name="restricted" checked[d.map(|d| d.restricted).unwrap_or(false)];
                "Restricted: only employees allowed to apply discounts can use it" }
            p.muted { "Discounts apply to the whole ticket, spread over its items by price." }
            div.form-actions { button.btn.primary type="submit" { "Save" } a.btn href="/items/discounts" { "Cancel" } }
        }
        @if let Some(d) = d { p { (ui::post_button(&format!("/items/discounts/{}/delete", d.id), "Delete discount", "danger", Some("Delete this discount?"))) } }
    })
}

#[derive(Deserialize)]
struct DiscForm {
    name: String,
    kind: String,
    value: String,
    restricted: Option<String>,
}

fn disc_clean(ctx: &Ctx, f: &DiscForm) -> AppResult<(String, &'static str, f64)> {
    if f.name.trim().is_empty() {
        return Err(bad("Give the discount a name."));
    }
    if f.kind == "amount" {
        let v = ctx.parse_money(&f.value).filter(|v| *v > 0).ok_or_else(|| bad("Enter an amount above zero."))?;
        Ok((f.name.trim().into(), "amount", v as f64))
    } else {
        let v = money::parse_qty(&f.value).filter(|v| *v > 0.0 && *v <= 100.0).ok_or_else(|| bad("Enter a percentage between 0 and 100."))?;
        Ok((f.name.trim().into(), "percent", v))
    }
}

async fn load_disc(st: &AppState, ctx: &Ctx, id: i64) -> AppResult<Discount> {
    sqlx::query_as::<_, Discount>("SELECT id, name, kind, value, restricted FROM discounts WHERE id = ? AND business_id = ?")
        .bind(id)
        .bind(ctx.business_id)
        .fetch_optional(&st.db)
        .await?
        .ok_or(AppError::NotFound)
}

async fn disc_new(ctx: Ctx) -> AppResult<Html<String>> {
    ctx.require("items")?;
    Ok(disc_form(&ctx, None))
}
async fn disc_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<DiscForm>) -> AppResult<Redirect> {
    ctx.require("items")?;
    let (name, kind, value) = disc_clean(&ctx, &f)?;
    sqlx::query("INSERT INTO discounts (business_id, name, kind, value, restricted) VALUES (?,?,?,?,?)")
        .bind(ctx.business_id)
        .bind(name)
        .bind(kind)
        .bind(value)
        .bind(f.restricted.is_some())
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/items/discounts"))
}
async fn disc_edit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("items")?;
    let d = load_disc(&st, &ctx, id).await?;
    Ok(disc_form(&ctx, Some(&d)))
}
async fn disc_update(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<DiscForm>) -> AppResult<Redirect> {
    ctx.require("items")?;
    load_disc(&st, &ctx, id).await?;
    let (name, kind, value) = disc_clean(&ctx, &f)?;
    sqlx::query("UPDATE discounts SET name = ?, kind = ?, value = ?, restricted = ? WHERE id = ?")
        .bind(name)
        .bind(kind)
        .bind(value)
        .bind(f.restricted.is_some())
        .bind(id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/items/discounts"))
}
async fn disc_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("items")?;
    load_disc(&st, &ctx, id).await?;
    sqlx::query("DELETE FROM discounts WHERE id = ?").bind(id).execute(&st.db).await?;
    Ok(Redirect::to("/items/discounts"))
}

#[allow(dead_code)]
fn _unused(_: Response) -> impl IntoResponse {}
