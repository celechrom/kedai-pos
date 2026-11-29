//! Items: item list, item editor (variants, composite components, taxes, modifiers, POS tile colour, shape
//! and image), per-store prices and stock, item stock history, categories, modifiers, discounts, CSV export
//! and import, and barcode labels (Code 128-B drawn as inline SVG).

use std::{
    collections::{HashMap, HashSet},
    fmt::Display,
};

use axum::{
    extract::{multipart::MultipartError, DefaultBodyLimit, Multipart, Path, Query, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use axum_extra::extract::Form;
use maud::{html, Markup, PreEscaped, DOCTYPE};
use serde::Deserialize;
use serde_json::json;
use sqlx::{SqliteConnection, SqlitePool};

use crate::{
    auth::Ctx,
    db::{self, variant_label},
    error::{bad, AppError, AppResult},
    money::{self, fmt_qty},
    state::AppState,
    stock::{self, Move},
    timeutil, ui, webhooks,
};

/// Largest tile image accepted.
const MAX_IMAGE_BYTES: usize = 1024 * 1024;
/// Request body limits for the upload routes. They are above the accepted sizes so that an oversize file
/// gets a clear message instead of a bare 413.
const IMAGE_BODY_LIMIT: usize = 4 * 1024 * 1024;
const IMPORT_BODY_LIMIT: usize = 8 * 1024 * 1024;
const MAX_IMPORT_ROWS: usize = 5000;
const MAX_LABELS: i64 = 2000;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/items", get(item_list))
        .route("/items.csv", get(item_csv))
        .route(
            "/items/import",
            get(import_page).post(import_preview).layer(DefaultBodyLimit::max(IMPORT_BODY_LIMIT)),
        )
        .route("/items/import/confirm", post(import_confirm).layer(DefaultBodyLimit::max(IMPORT_BODY_LIMIT)))
        .route("/items/labels", get(labels_page))
        .route("/items/labels/print", post(labels_print))
        .route("/items/new", get(item_new).post(item_create))
        .route("/items/{id}", get(item_edit).post(item_update))
        .route("/items/{id}/delete", post(item_delete))
        .route("/items/{id}/stores", get(item_stores).post(item_stores_save))
        .route("/items/{id}/history", get(item_history))
        .route(
            "/items/{id}/image",
            get(image_get).post(image_upload).layer(DefaultBodyLimit::max(IMAGE_BODY_LIMIT)),
        )
        .route("/items/{id}/image/delete", post(image_delete))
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

/// POS tile shapes: (stored value, label).
const SHAPES: &[(&str, &str)] = &[("square", "Square"), ("circle", "Circle"), ("hexagon", "Hexagon"), ("octagon", "Octagon")];

fn color_swatch(c: &str) -> Markup {
    html! { span style=(format!("display:inline-block;width:14px;height:14px;border-radius:4px;vertical-align:-2px;margin-right:8px;background:{}", safe_color(c))) {} }
}

/// Only allow #rrggbb colors into inline styles.
fn safe_color(c: &str) -> &str {
    let ok = c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|ch| ch.is_ascii_hexdigit());
    if ok { c } else { "#9e9e9e" }
}

fn safe_shape(s: &str) -> &'static str {
    SHAPES.iter().find(|(k, _)| *k == s).map(|(k, _)| *k).unwrap_or("square")
}

/// CSS that cuts a box into the tile shape.
fn shape_css(shape: &str) -> &'static str {
    match shape {
        "circle" => "border-radius:50%;",
        "hexagon" => "clip-path:polygon(25% 4%,75% 4%,100% 50%,75% 96%,25% 96%,0 50%);",
        "octagon" => "clip-path:polygon(30% 0,70% 0,100% 30%,100% 70%,70% 100%,30% 100%,0 70%,0 30%);",
        _ => "border-radius:20%;",
    }
}

fn image_url(item_id: i64, updated_at: i64) -> String {
    format!("/items/{item_id}/image?v={updated_at}")
}

/// Small tile marker for lists: the image when the tile uses one, otherwise the colour in the tile's shape.
fn tile_thumb(item_id: i64, color: &str, shape: &str, image_at: Option<i64>, use_image: bool) -> Markup {
    html! {
        @if let (true, Some(at)) = (use_image, image_at) {
            img src=(image_url(item_id, at)) alt="" width="28" height="28" loading="lazy"
                style="width:28px;height:28px;object-fit:cover;border-radius:6px;vertical-align:middle;margin-right:8px";
        } @else {
            span style=(format!("display:inline-block;width:18px;height:18px;vertical-align:-4px;margin-right:8px;background:{};{}", safe_color(color), shape_css(shape))) {}
        }
    }
}

const TILE_BASE: &str = "width:120px;height:120px;margin-top:6px;display:flex;align-items:flex-end;padding:12px;box-sizing:border-box;\
    color:#fff;font-weight:700;overflow:hidden;text-shadow:0 1px 2px rgba(0,0,0,.45);";

fn tile_style(color: &str, shape: &str, img: Option<&str>) -> String {
    match img {
        Some(u) => format!("{TILE_BASE}border-radius:12px;background:#fff center/cover no-repeat url('{u}')"),
        None => format!("{TILE_BASE}background:{};{}", safe_color(color), shape_css(shape)),
    }
}

const TILE_JS: &str = r#"(function(){var p=document.getElementById('tile-preview');if(!p)return;var S={__SHAPES__};
var base=p.getAttribute('data-base');
function val(n){var e=document.querySelector('input[name="'+n+'"]:checked');return e?e.value:''}
function u(){var img=p.getAttribute('data-img');
if(val('tile')==='image'&&img){p.style.cssText=base+"border-radius:12px;background:#fff center/cover no-repeat url('"+img+"')"}
else{p.style.cssText=base+'background:'+(val('color')||'#9e9e9e')+';'+(S[val('shape')]||S.square)}}
document.addEventListener('change',function(e){var n=e.target&&e.target.name;if(n==='color'||n==='shape'||n==='tile')u()})})();"#;

fn tile_js() -> String {
    let shapes: Vec<String> = SHAPES.iter().map(|(k, _)| format!("{k}:'{}'", shape_css(k))).collect();
    TILE_JS.replace("__SHAPES__", &shapes.join(","))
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

fn shape_picker(ctx: &Ctx, current: &str) -> Markup {
    html! {
        div style="display:flex;gap:14px;flex-wrap:wrap" {
            @for (key, label) in SHAPES {
                label.check {
                    input type="radio" name="shape" value=(key) checked[*key == current];
                    span style=(format!("display:inline-block;width:18px;height:18px;background:#9e9e9e;{}", shape_css(key))) {}
                    (ctx.t(label))
                }
            }
        }
    }
}

/// Reads a multipart error as a user-facing message.
fn upload_error(ctx: &Ctx, e: MultipartError, too_large: &'static str) -> AppError {
    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
        bad(ctx.t(too_large))
    } else {
        bad(ctx.t("The upload couldn't be read. Try again."))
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
    shape: String,
    use_image: bool,
    image_at: Option<i64>,
    skus: Option<String>,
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
        "SELECT i.id, i.name, i.color, i.shape, i.use_image, (SELECT im.updated_at FROM item_images im WHERE im.item_id = i.id) AS image_at, \
           (SELECT GROUP_CONCAT(s.sku, ', ') FROM (SELECT sku FROM variants WHERE item_id = i.id AND sku <> '' ORDER BY sort, id LIMIT 3) s) AS skus, \
           c.name AS category, i.track_stock, i.is_composite, \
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
            (None, _) => ctx.t("Variable").into(),
            (Some(a), Some(b)) if a != b => format!("{} – {}", ctx.money(a), ctx.money(b)),
            (Some(a), _) => {
                if r.variable > 0 { format!("{} +", ctx.money(a)) } else { ctx.money(a) }
            }
        }
    };
    Ok(ui::page(&ctx, ctx.t("Item list"), "/items", html! {
        div.toolbar {
            form.filters method="get" action="/items" style="margin:0" {
                input type="search" name="search" placeholder=(ctx.t("Search name, SKU, barcode")) value=(search);
                select name="category" { (ui::options(&cats, cat, Some(ctx.t("All categories")))) }
                select name="store" { (ui::store_options(&stores, store, Some(ctx.t("All stores")))) }
                select name="stock" {
                    option value="" selected[stock_f.is_empty()] { (ctx.t("All stock")) }
                    option value="low" selected[stock_f == "low"] { (ctx.t("Low stock")) }
                    option value="out" selected[stock_f == "out"] { (ctx.t("Out of stock")) }
                }
                button.btn type="submit" { (ctx.t("Filter")) }
            }
            span.spacer {}
            a.btn href="/items/import" { (ctx.t("Import")) }
            a.btn href=(format!("/items.csv?store={}", store.map(|s| s.to_string()).unwrap_or_default())) { (ctx.t("Export CSV")) }
            a.btn href="/items/labels" { (ctx.t("Print labels")) }
            a.btn.primary href="/items/new" { (ctx.t("+ Add item")) }
        }
        @if rows.is_empty() {
            @if search.is_empty() && cat.is_none() && stock_f.is_empty() && page == 0 {
                (ui::empty(ctx.t("No items yet. Add what you sell, with prices, variants and stock, or import a CSV file."), Some((ctx.t("Add item"), "/items/new"))))
            } @else { (ui::empty(ctx.t("No items match these filters."), None)) }
        } @else {
            div.table-wrap { table.data {
                thead { tr {
                    th { (ctx.t("Item")) } th { (ctx.t("Category")) } th.num { (ctx.t("Price")) } th.num { (ctx.t("Cost")) }
                    th.num { (ctx.t("Margin")) } th.num { (ctx.t("In stock")) }
                } }
                tbody { @for r in rows { tr {
                    td { div style="display:flex;align-items:center" {
                        (tile_thumb(r.id, &r.color, &r.shape, r.image_at, r.use_image))
                        div {
                            a href=(format!("/items/{}", r.id)) { (r.name) }
                            @if r.variants > 1 { " " span.badge { (ctx.tf("{} variants", &[&r.variants])) } }
                            @if r.is_composite { " " span.badge.accent { (ctx.t("Bundle")) } }
                            @if let Some(s) = &r.skus { div.muted style="font-size:12px" { (ctx.t("SKU")) " " (s) @if r.variants > 3 { ", …" } } }
                        }
                    } }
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
                            @if r.low > 0 && ctx.biz.feat_low_stock_alerts { " " span.badge.warn { (ctx.t("Low")) } }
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
    shape: String,
    use_image: bool,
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
        "SELECT id, category_id, supplier_id, name, description, sold_by, track_stock, is_composite, color, shape, use_image, \
                option1, option2, option3 \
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
                 input name="opt1" value=(v.map(|v| v.opt1.as_str()).unwrap_or("")) placeholder=(ctx.t("e.g. Red")); }
            td { input name="opt2" value=(v.map(|v| v.opt2.as_str()).unwrap_or("")); }
            td { input name="opt3" value=(v.map(|v| v.opt3.as_str()).unwrap_or("")); }
            td { input name="v_sku" value=(v.map(|v| v.sku.as_str()).unwrap_or("")) placeholder=(ctx.t("Auto")); }
            td { input name="v_barcode" value=(v.map(|v| v.barcode.as_str()).unwrap_or("")); }
            td { input name="v_price" inputmode="decimal" value=(v.and_then(|v| v.price).map(|p| ctx.amount(p)).unwrap_or_default()) placeholder=(ctx.t("Variable")); }
            td { input name="v_cost" inputmode="decimal" value=(v.map(|v| ctx.amount(v.cost)).unwrap_or_default()); }
            td { button.btn.small.danger type="button" data-remove-line { "✕" } }
        }
    }
}

fn component_row(ctx: &Ctx, picks: &[db::VariantPick], sel: Option<(i64, f64)>) -> Markup {
    html! {
        tr {
            td { select name="comp_variant" {
                option value="" { (ctx.t("Pick an item…")) }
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
    let image_at: Option<i64> = match item {
        Some(i) => sqlx::query_scalar("SELECT updated_at FROM item_images WHERE item_id = ?").bind(i.id).fetch_optional(&st.db).await?,
        None => None,
    };
    let img: Option<String> = match (item, image_at) {
        (Some(i), Some(at)) => Some(image_url(i.id, at)),
        _ => None,
    };
    let shape = item.map(|i| safe_shape(&i.shape)).unwrap_or("square");
    let use_image = item.map(|i| i.use_image).unwrap_or(false) && img.is_some();
    let title = if item.is_some() { ctx.t("Edit item") } else { ctx.t("New item") };
    let action = item.map(|i| format!("/items/{}", i.id)).unwrap_or("/items/new".into());
    let color = item.map(|i| safe_color(&i.color).to_string()).unwrap_or_else(|| COLORS[0].into());
    Ok(ui::page(ctx, title, "/items", html! {
        @if let Some(i) = item {
            div.toolbar {
                a.btn href=(format!("/items/{}/stores", i.id)) { (ctx.t("Stores and stock")) }
                a.btn href=(format!("/items/{}/history", i.id)) { (ctx.t("Item history")) }
                a.btn href=(format!("/items/labels?item={}", i.id)) { (ctx.t("Print labels")) }
            }
        }
        form.stack method="post" action=(action) style="max-width:980px" {
            div.card {
                div.grid2 {
                    label.field { span { (ctx.t("Name")) } input name="name" value=(item.map(|i| i.name.as_str()).unwrap_or("")) required autofocus; }
                    label.field { span { (ctx.t("Category")) } select name="category_id" { (ui::options(&cats, item.and_then(|i| i.category_id), Some(ctx.t("No category")))) } }
                }
                label.field { span { (ctx.t("Description")) } textarea name="description" { (item.map(|i| i.description.as_str()).unwrap_or("")) } }
                div.grid2 {
                    label.field { span { (ctx.t("Sold by")) } select name="sold_by" {
                        option value="each" selected[item.map(|i| i.sold_by == "each").unwrap_or(true)] { (ctx.t("Each")) }
                        option value="weight" selected[item.map(|i| i.sold_by == "weight").unwrap_or(false)] { (ctx.t("Weight / volume")) }
                    } }
                    label.field { span { (ctx.t("Default supplier")) } select name="supplier_id" { (ui::options(&sups, item.and_then(|i| i.supplier_id), Some(ctx.t("None")))) } }
                }
            }
            div.card {
                h2 { (ctx.t("POS tile")) }
                div style="display:flex;gap:24px;flex-wrap:wrap;align-items:flex-start" {
                    div style="flex:1;min-width:260px" {
                        div.field { span.muted { (ctx.t("Colour")) } (color_picker("color", &color)) }
                        div.field { span.muted { (ctx.t("Shape")) } (shape_picker(ctx, shape)) }
                        div.field {
                            span.muted { (ctx.t("Show on the tile")) }
                            label.check { input type="radio" name="tile" value="shape" checked[!use_image]; (ctx.t("Colour and shape")) }
                            label.check { input type="radio" name="tile" value="image" checked[use_image] disabled[img.is_none()]; (ctx.t("Image")) }
                            @if item.is_none() { p.muted { (ctx.t("Save the item first, then upload an image.")) } }
                            @else if img.is_none() { p.muted { (ctx.t("Upload an image below to use it on the tile.")) } }
                        }
                    }
                    div {
                        span.muted { (ctx.t("Preview")) }
                        div #tile-preview data-base=(TILE_BASE) data-img=[img.as_deref()]
                            style=(tile_style(&color, shape, if use_image { img.as_deref() } else { None })) {
                            (item.map(|i| i.name.as_str()).unwrap_or(""))
                        }
                    }
                }
            }
            div.card {
                h2 { (ctx.t("Price and inventory")) }
                label.check { input type="checkbox" name="has_variants" id="has_variants" checked[has_variants]; (ctx.t("This item has variants (like size or colour)")) }
                div #simple-fields {
                    div.grid2 {
                        label.field { span { (ctx.t("SKU (empty = next number)")) } input name="sku" value=(if has_variants { "" } else { first.map(|v| v.sku.as_str()).unwrap_or("") }); }
                        label.field { span { (ctx.t("Barcode (scan or type)")) } input name="barcode" value=(if has_variants { "" } else { first.map(|v| v.barcode.as_str()).unwrap_or("") }); }
                        label.field { span { (ctx.t("Price (leave empty to enter at the POS)")) } input name="price" inputmode="decimal" value=(if has_variants { String::new() } else { first.and_then(|v| v.price).map(|p| ctx.amount(p)).unwrap_or_default() }); }
                        label.field { span { (ctx.t("Cost")) } input name="cost" inputmode="decimal" value=(if has_variants { String::new() } else { first.map(|v| ctx.amount(v.cost)).unwrap_or_default() }); }
                    }
                }
                div #variant-fields data-line-editor {
                    div.grid3 {
                        label.field { span { (ctx.t("Option 1 name")) } input name="option1" value=(item.map(|i| i.option1.as_str()).unwrap_or("")) placeholder=(ctx.t("e.g. Colour")); }
                        label.field { span { (ctx.t("Option 2 name")) } input name="option2" value=(item.map(|i| i.option2.as_str()).unwrap_or("")) placeholder=(ctx.t("e.g. Size")); }
                        label.field { span { (ctx.t("Option 3 name")) } input name="option3" value=(item.map(|i| i.option3.as_str()).unwrap_or("")); }
                    }
                    div.table-wrap style="margin-top:10px" { table.data data-lines {
                        thead { tr {
                            th { (ctx.t("Option 1")) } th { (ctx.t("Option 2")) } th { (ctx.t("Option 3")) } th { (ctx.t("SKU")) }
                            th { (ctx.t("Barcode")) } th { (ctx.t("Price")) } th { (ctx.t("Cost")) } th {}
                        } }
                        tbody {
                            @if has_variants { @for v in &variants { (variant_row(ctx, Some(v))) } }
                            @else { (variant_row(ctx, None)) }
                        }
                    } }
                    template data-line-template { (variant_row(ctx, None)) }
                    p { button.btn type="button" data-add-line { (ctx.t("+ Add variant")) } }
                }
                label.check { input type="checkbox" name="track_stock" id="track_stock" checked[item.map(|i| i.track_stock).unwrap_or(true)]; (ctx.t("Track stock")) }
                @if item.is_some() { p.muted { (ctx.t("Set per-store prices and stock levels on the Stores and stock page.")) " " a href=(format!("/items/{iid}/stores")) { (ctx.t("Stores and stock")) } } }
            }
            div.card {
                h2 { (ctx.t("Bundle")) }
                label.check { input type="checkbox" name="is_composite" id="is_composite" checked[item.map(|i| i.is_composite).unwrap_or(false)]; (ctx.t("Bundle / made from other items")) }
                p.muted { (ctx.t("When a bundle is sold, its components leave stock, so ticking Bundle unticks Track stock. Bundles can't have variants. To keep stock of ready-made bundles, tick Track stock and make them with Productions in Inventory.")) }
                div #composite-fields data-line-editor {
                    div.table-wrap { table.data data-lines {
                        thead { tr { th { (ctx.t("Component")) } th { (ctx.t("Quantity")) } th {} } }
                        tbody { @for c in &comps { (component_row(ctx, &picks, Some(*c))) } }
                    } }
                    template data-line-template { (component_row(ctx, &picks, None)) }
                    p { button.btn type="button" data-add-line { (ctx.t("+ Add component")) } }
                }
            }
            div.grid2 {
                div.card {
                    h2 { (ctx.t("Taxes")) }
                    @if taxes.is_empty() { p.muted { (ctx.t("No taxes.")) " " a href="/settings/taxes/new" { (ctx.t("Add a tax")) } } }
                    @for (id, name, rate, on) in &taxes { label.check { input type="checkbox" name="tax_ids" value=(id) checked[*on]; (name) " (" (money::fmt_pct(*rate)) "%)" } }
                }
                div.card {
                    h2 { (ctx.t("Modifiers")) }
                    @if mods.is_empty() { p.muted { (ctx.t("No modifiers.")) " " a href="/items/modifiers/new" { (ctx.t("Add a modifier")) } } }
                    @for (id, name, on) in &mods { label.check { input type="checkbox" name="modifier_ids" value=(id) checked[*on]; (name) } }
                }
            }
            div.form-actions { button.btn.primary type="submit" { (ctx.t("Save item")) } a.btn href="/items" { (ctx.t("Cancel")) } }
        }
        @if let Some(i) = item {
            div.card style="max-width:980px" {
                h2 { (ctx.t("Tile image")) }
                @if let Some(u) = &img {
                    p { img src=(u) alt=(i.name) style="max-width:160px;max-height:160px;border-radius:12px;display:block"; }
                    p { (ui::post_button(&format!("/items/{}/image/delete", i.id), ctx.t("Remove image"), "danger", Some(ctx.t("Remove this image from the item?")))) }
                }
                form.stack method="post" action=(format!("/items/{}/image", i.id)) enctype="multipart/form-data" {
                    label.field { span { (ctx.t("Image file")) } input type="file" name="image" accept="image/jpeg,image/png,image/webp" required; }
                    p.muted { (ctx.t("JPEG, PNG or WebP, up to 1 MB. Uploading an image shows it on the POS tile. Save other changes to the item first.")) }
                    div.form-actions { button.btn.primary type="submit" { (ctx.t("Upload image")) } }
                }
            }
            p { (ui::post_button(&format!("/items/{}/delete", i.id), ctx.t("Delete item"), "danger", Some(ctx.t("Delete this item? Its sales history stays in reports.")))) }
        }
        script { (ui::raw("(function(){function s(id,on){var e=document.getElementById(id);if(e)e.style.display=on?'':'none'}\
            var hv=document.getElementById('has_variants'),ic=document.getElementById('is_composite');\
            function u(){s('simple-fields',!hv.checked);s('variant-fields',hv.checked);s('composite-fields',ic.checked)}\
            var ts=document.getElementById('track_stock');ic.addEventListener('change',function(){if(ic.checked&&ts)ts.checked=false});\
            hv.addEventListener('change',u);ic.addEventListener('change',u);u()})()")) }
        script { (PreEscaped(tile_js())) }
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
    #[serde(default)]
    shape: String,
    /// shape | image
    #[serde(default)]
    tile: String,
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

/// `what` is the (translated) field name used in the error message.
fn parse_price(ctx: &Ctx, s: &str, what: &str) -> AppResult<Option<i64>> {
    if s.trim().is_empty() {
        return Ok(None);
    }
    match ctx.parse_money(s) {
        Some(v) if v >= 0 => Ok(Some(v)),
        _ => Err(bad(ctx.tf("{} must be an amount like 12.50.", &[&what]))),
    }
}

fn collect_variants(ctx: &Ctx, f: &ItemForm) -> AppResult<Vec<VariantIn>> {
    let has_variants = f.has_variants.is_some();
    if !has_variants {
        return Ok(vec![VariantIn {
            id: None,
            opts: [String::new(), String::new(), String::new()],
            price: parse_price(ctx, &f.price, ctx.t("Price"))?,
            cost: parse_price(ctx, &f.cost, ctx.t("Cost"))?.unwrap_or(0),
            sku: f.sku.trim().to_string(),
            barcode: f.barcode.trim().to_string(),
        }]);
    }
    if f.option1.trim().is_empty() {
        return Err(bad(ctx.t("Name the first option (for example Size) or untick \"This item has variants\".")));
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
            price: parse_price(ctx, &get(&f.v_price, i), ctx.t("Variant price"))?,
            cost: parse_price(ctx, &get(&f.v_cost, i), ctx.t("Variant cost"))?.unwrap_or(0),
            sku: get(&f.v_sku, i),
            barcode: get(&f.v_barcode, i),
        });
    }
    if out.is_empty() {
        return Err(bad(ctx.t("Add at least one variant with an option value.")));
    }
    let mut seen = HashSet::new();
    for v in &out {
        if !seen.insert(v.opts.clone()) {
            return Err(bad(ctx.tf("Two variants have the same options ({}).", &[&variant_label(&v.opts[0], &v.opts[1], &v.opts[2])])));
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
        return Err(bad(ctx.t("Give the item a name.")));
    }
    let variants = collect_variants(ctx, f)?;
    let has_variants = f.has_variants.is_some();
    let composite = f.is_composite.is_some();
    if composite && has_variants {
        return Err(bad(ctx.t("Bundles can't have variants.")));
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
    let shape = safe_shape(&f.shape);
    let has_image = match existing {
        Some(it) => sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM item_images WHERE item_id = ?").bind(it.id).fetch_one(&st.db).await? > 0,
        None => false,
    };
    let use_image = f.tile == "image" && has_image;
    let sold_by = if f.sold_by == "weight" { "weight" } else { "each" };
    let now = timeutil::now();
    let mut tx = st.db.begin().await?;
    let item_id = match existing {
        Some(it) => {
            sqlx::query(
                "UPDATE items SET category_id = ?, supplier_id = ?, name = ?, description = ?, sold_by = ?, track_stock = ?, \
                 is_composite = ?, color = ?, shape = ?, use_image = ?, option1 = ?, option2 = ?, option3 = ?, updated_at = ? WHERE id = ?",
            )
            .bind(category)
            .bind(supplier)
            .bind(name)
            .bind(f.description.trim())
            .bind(sold_by)
            .bind(f.track_stock.is_some())
            .bind(composite)
            .bind(color)
            .bind(shape)
            .bind(use_image)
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
             shape, option1, option2, option3, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) RETURNING id",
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
        .bind(shape)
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
                return Err(bad(ctx.tf("SKU {} is already used by another item.", &[&sku])));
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
            return Err(bad(ctx.t("A removed variant has sales or stock history, so it can't be deleted. Keep it in the list.")));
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
                return Err(bad(ctx.t("Each component needs a quantity above zero.")));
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
            return Err(bad(ctx.t("A bundle needs at least one component.")));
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
        return Err(bad(ctx.t("This item is part of a bundle. Remove it from the bundle first.")));
    }
    // soft delete keeps receipts, documents and history intact
    sqlx::query("UPDATE items SET deleted = 1, updated_at = ? WHERE id = ?").bind(timeutil::now()).bind(id).execute(&st.db).await?;
    webhooks::fire(&st, ctx.business_id, "items.updated", json!({ "item_id": id, "deleted": true }));
    Ok(Redirect::to("/items"))
}

// ======================= tile image =======================

/// Content type from the file's first bytes (JPEG, PNG or WebP); None for anything else.
fn image_type(d: &[u8]) -> Option<&'static str> {
    if d.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if d.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if d.len() >= 12 && &d[0..4] == b"RIFF" && &d[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

async fn image_upload(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, mut mp: Multipart) -> AppResult<Redirect> {
    ctx.require("items")?;
    load_item(&st, &ctx, id).await?;
    const TOO_BIG: &str = "The image is larger than 1 MB. Make it smaller and try again.";
    let mut data: Option<Vec<u8>> = None;
    while let Some(mut field) = mp.next_field().await.map_err(|e| upload_error(&ctx, e, TOO_BIG))? {
        if field.name() != Some("image") {
            continue;
        }
        let mut buf: Vec<u8> = Vec::new();
        let mut too_big = false;
        // keep reading (and dropping) an oversize file so the browser gets the reply
        while let Some(chunk) = field.chunk().await.map_err(|e| upload_error(&ctx, e, TOO_BIG))? {
            if too_big || buf.len() + chunk.len() > MAX_IMAGE_BYTES {
                too_big = true;
                buf = Vec::new();
                continue;
            }
            buf.extend_from_slice(&chunk);
        }
        if too_big {
            return Err(bad(ctx.t(TOO_BIG)));
        }
        data = Some(buf);
    }
    let data = data.filter(|d| !d.is_empty()).ok_or_else(|| bad(ctx.t("Choose an image file to upload.")))?;
    let content_type = image_type(&data).ok_or_else(|| bad(ctx.t("Only JPEG, PNG and WebP images can be uploaded.")))?;
    let now = timeutil::now();
    let mut tx = st.db.begin().await?;
    sqlx::query(
        "INSERT INTO item_images (item_id, content_type, data, updated_at) VALUES (?,?,?,?) \
         ON CONFLICT(item_id) DO UPDATE SET content_type = excluded.content_type, data = excluded.data, updated_at = excluded.updated_at",
    )
    .bind(id)
    .bind(content_type)
    .bind(&data)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE items SET use_image = 1, updated_at = ? WHERE id = ? AND business_id = ?")
        .bind(now)
        .bind(id)
        .bind(ctx.business_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    webhooks::fire(&st, ctx.business_id, "items.updated", json!({ "item_id": id, "image": true }));
    Ok(Redirect::to(&format!("/items/{id}")))
}

async fn image_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("items")?;
    load_item(&st, &ctx, id).await?;
    let mut tx = st.db.begin().await?;
    sqlx::query("DELETE FROM item_images WHERE item_id = ?").bind(id).execute(&mut *tx).await?;
    sqlx::query("UPDATE items SET use_image = 0, updated_at = ? WHERE id = ? AND business_id = ?")
        .bind(timeutil::now())
        .bind(id)
        .bind(ctx.business_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    webhooks::fire(&st, ctx.business_id, "items.updated", json!({ "item_id": id, "image": false }));
    Ok(Redirect::to(&format!("/items/{id}")))
}

async fn image_get(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Response> {
    // No section permission: every signed-in user of the business sees item tiles (the POS shows them).
    // The Ctx extractor has already required a session; the query below scopes the image to its business.
    let row: Option<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT im.content_type, im.data FROM item_images im JOIN items i ON i.id = im.item_id WHERE im.item_id = ? AND i.business_id = ?",
    )
    .bind(id)
    .bind(ctx.business_id)
    .fetch_optional(&st.db)
    .await?;
    let Some((content_type, data)) = row else { return Err(AppError::NotFound) };
    Ok((
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "private, max-age=300".to_string()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
        ],
        data,
    )
        .into_response())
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
    Ok(ui::page(&ctx, &ctx.tf("{}: stores and stock", &[&it.name]), "/items", html! {
        p { a href=(format!("/items/{id}")) { (ctx.t("← Back to item")) } " · " a href=(format!("/items/{id}/history")) { (ctx.t("Item history")) } }
        @if !it.track_stock { p.notice { (ctx.t("This item doesn't track stock. Turn on \"Track stock\" on the item to manage stock levels.")) } }
        @if it.track_stock { p.muted { (ctx.t("Changing \"In stock\" here records a stock edit in Inventory history. For deliveries, use purchase orders or stock adjustments.")) } }
        form.stack method="post" style="max-width:none" {
            div.table-wrap { table.data {
                thead { tr {
                    th { (ctx.t("Variant")) } th { (ctx.t("Store")) } th { (ctx.t("Available")) } th { (ctx.t("Store price")) }
                    @if stock_editable { th { (ctx.t("In stock")) } th { (ctx.t("Low stock at")) } th { (ctx.t("Optimal stock")) } }
                } }
                tbody { @for c in &cells {
                    @let k = format!("{}-{}", c.variant_id, c.store_id);
                    tr {
                        td { @let vl = variant_label(&c.opt1, &c.opt2, &c.opt3); @if vl.is_empty() { (it.name) } @else { (vl) } }
                        td { (c.store) }
                        td { input type="checkbox" name=(format!("avail-{k}")) checked[c.available]; input type="hidden" name="cell" value=(k); }
                        td { input name=(format!("price-{k}")) inputmode="decimal" value=(c.price.map(|p| ctx.amount(p)).unwrap_or_default())
                                placeholder=(c.base_price.map(|p| ctx.amount(p)).unwrap_or_else(|| ctx.t("Variable").into())); }
                        @if stock_editable {
                            td { input name=(format!("stock-{k}")) inputmode="decimal" value=(fmt_qty(c.in_stock)); }
                            td { input name=(format!("low-{k}")) inputmode="decimal" value=(c.low_stock.map(fmt_qty).unwrap_or_default()); }
                            td { input name=(format!("opt-{k}")) inputmode="decimal" value=(c.optimal_stock.map(fmt_qty).unwrap_or_default()); }
                        }
                    }
                } }
            } }
            p.muted { (ctx.t("Leave the store price empty to use the item's price.")) }
            div.form-actions { button.btn.primary type="submit" { (ctx.t("Save")) } a.btn href="/items" { (ctx.t("Done")) } }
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
            Some(s) => parse_price(&ctx, s, ctx.t("Store price"))?,
            None => None,
        };
        let qty_of = |key: String| -> AppResult<Option<f64>> {
            match map.get(key.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                None => Ok(None),
                Some(s) => money::parse_qty(s).map(Some).ok_or_else(|| bad(ctx.tf("\"{}\" isn't a number.", &[&s]))),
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

// ======================= item history =======================

#[derive(Deserialize, Default)]
struct HistQ {
    store: Option<String>,
    page: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct MoveRow {
    created_at: i64,
    store: String,
    opt1: String,
    opt2: String,
    opt3: String,
    reason: String,
    quantity_change: f64,
    stock_after: f64,
    employee: Option<String>,
}

fn reason_label(ctx: &Ctx, reason: &str) -> &'static str {
    match reason {
        "sale" => ctx.t("Sale"),
        "refund" => ctx.t("Refund"),
        "receive" => ctx.t("Received"),
        "transfer_out" => ctx.t("Transfer out"),
        "transfer_in" => ctx.t("Transfer in"),
        "loss" => ctx.t("Loss"),
        "damage" => ctx.t("Damage"),
        "count" => ctx.t("Inventory count"),
        "production" => ctx.t("Production"),
        "disassembly" => ctx.t("Disassembly"),
        "edit" => ctx.t("Item edit"),
        _ => ctx.t("Other"),
    }
}

fn signed_qty(q: f64) -> String {
    if q > 0.0 { format!("+{}", fmt_qty(q)) } else { fmt_qty(q) }
}

async fn item_history(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Query(q): Query<HistQ>) -> AppResult<Html<String>> {
    ctx.require("items")?;
    let it = load_item(&st, &ctx, id).await?;
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let store = opt_id(&q.store).filter(|s| stores.iter().any(|(sid, _)| sid == s));
    let page = q.page.unwrap_or(0).max(0);
    let rows = sqlx::query_as::<_, MoveRow>(
        "SELECT m.created_at, s.name AS store, v.opt1, v.opt2, v.opt3, m.reason, m.quantity_change, m.stock_after, e.name AS employee \
         FROM stock_movements m JOIN variants v ON v.id = m.variant_id JOIN stores s ON s.id = m.store_id \
         LEFT JOIN employees e ON e.id = m.employee_id \
         WHERE m.business_id = ?1 AND v.item_id = ?2 AND (?3 IS NULL OR m.store_id = ?3) \
         ORDER BY m.created_at DESC, m.id DESC LIMIT ?4 OFFSET ?5",
    )
    .bind(ctx.business_id)
    .bind(id)
    .bind(store)
    .bind(PAGE + 1)
    .bind(page * PAGE)
    .fetch_all(&st.db)
    .await?;
    let has_more = rows.len() as i64 > PAGE;
    let rows = &rows[..rows.len().min(PAGE as usize)];
    let base = format!("/items/{id}/history?store={}", store.map(|s| s.to_string()).unwrap_or_default());
    let show_variant = !it.option1.is_empty() || rows.iter().any(|r| !r.opt1.is_empty());
    Ok(ui::page(&ctx, &ctx.tf("{}: item history", &[&it.name]), "/items", html! {
        div.toolbar {
            form.filters method="get" action=(format!("/items/{id}/history")) style="margin:0" {
                select name="store" { (ui::store_options(&stores, store, Some(ctx.t("All stores")))) }
                button.btn type="submit" { (ctx.t("Filter")) }
            }
            span.spacer {}
            a.btn href=(format!("/items/{id}/stores")) { (ctx.t("Stores and stock")) }
            a.btn href=(format!("/items/{id}")) { (ctx.t("Back to item")) }
        }
        @if !it.track_stock { p.notice { (ctx.t("This item doesn't track stock now. Earlier stock changes are still listed.")) } }
        @if rows.is_empty() {
            (ui::empty(ctx.t("No stock changes for this item yet."), None))
        } @else {
            div.table-wrap { table.data {
                thead { tr {
                    th { (ctx.t("Date")) } th { (ctx.t("Store")) } @if show_variant { th { (ctx.t("Variant")) } }
                    th { (ctx.t("Reason")) } th.num { (ctx.t("Stock change")) } th.num { (ctx.t("Stock after")) } th { (ctx.t("Employee")) }
                } }
                tbody { @for r in rows { tr {
                    td { (ctx.dt(r.created_at)) }
                    td { (r.store) }
                    @if show_variant { td { (variant_label(&r.opt1, &r.opt2, &r.opt3)) } }
                    td { (reason_label(&ctx, &r.reason)) }
                    td.num { (signed_qty(r.quantity_change)) }
                    td.num { (fmt_qty(r.stock_after)) }
                    td { (r.employee.as_deref().unwrap_or("—")) }
                } } }
            } }
            (ui::pager(&base, page, has_more))
        }
    }))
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

const CSV_HEADER: [&str; 16] = [
    "Item ID", "Name", "Category", "Sold by", "Option 1", "Value 1", "Option 2", "Value 2", "Option 3", "Value 3", "SKU", "Barcode",
    "Price", "Cost", "Track stock", "In stock",
];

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
    let mut out = ui::csv::row(&CSV_HEADER.map(String::from));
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

// ======================= CSV import =======================
//
// Flow: the form (file or pasted text, plus the store for "In stock") posts to /items/import, which parses
// and validates the CSV against the database and shows a preview. Its Confirm button posts the same text to
// /items/import/confirm, which validates again and applies every valid row in one transaction.

/// Translator handed to the pure import functions: `ctx.tf` in handlers, plain English in tests.
type Tr<'a> = &'a dyn Fn(&'static str, &[&dyn Display]) -> String;

/// One CSV record: the 1-based line it starts on and its fields.
#[derive(Debug, PartialEq)]
struct Record {
    line: usize,
    fields: Vec<String>,
}

/// Splits CSV text into records (RFC 4180 quoting: `"a, b"`, `"say ""hi"""`, quoted line breaks; CRLF or
/// LF line ends; a leading BOM is ignored). Err(line) when a quoted value is never closed.
fn csv_records(text: &str) -> Result<Vec<Record>, usize> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut out = Vec::new();
    let mut fields: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut line = 1usize;
    let mut rec_line = 1usize;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            match c {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => in_quotes = false,
                '\r' | '\n' => {
                    if c == '\r' && chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    line += 1;
                    field.push('\n');
                }
                _ => field.push(c),
            }
        } else {
            match c {
                '"' if field.trim().is_empty() => {
                    field.clear();
                    in_quotes = true;
                }
                ',' => fields.push(std::mem::take(&mut field)),
                '\r' | '\n' => {
                    if c == '\r' && chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    fields.push(std::mem::take(&mut field));
                    out.push(Record { line: rec_line, fields: std::mem::take(&mut fields) });
                    line += 1;
                    rec_line = line;
                }
                _ => field.push(c),
            }
        }
    }
    if in_quotes {
        return Err(rec_line);
    }
    if !field.is_empty() || !fields.is_empty() {
        fields.push(field);
        out.push(Record { line: rec_line, fields });
    }
    Ok(out)
}

/// Which optional columns the file has. On update, columns that are left out keep their current values.
#[derive(Debug, Default, Clone, Copy)]
struct Cols {
    category: bool,
    sold_by: bool,
    barcode: bool,
    price: bool,
    cost: bool,
    in_stock: bool,
}

#[derive(Debug, Clone, Default)]
struct ImportRow {
    line: usize,
    name: String,
    category: String,
    sold_by: &'static str,
    /// None = not given: existing items keep theirs, new items track stock
    track: Option<bool>,
    opt_names: [String; 3],
    values: [String; 3],
    sku: String,
    barcode: String,
    /// None = variable price
    price: Option<i64>,
    cost: i64,
    in_stock: Option<f64>,
}

fn lower3(a: &[String; 3]) -> [String; 3] {
    a.clone().map(|s| s.to_lowercase())
}

impl ImportRow {
    fn has_options(&self) -> bool {
        !self.opt_names[0].is_empty()
    }
    fn variant(&self) -> String {
        variant_label(&self.values[0], &self.values[1], &self.values[2])
    }
    /// Rows with the same name and option names (ignoring case) belong to one item.
    fn key(&self) -> (String, [String; 3]) {
        (self.name.to_lowercase(), lower3(&self.opt_names))
    }
    fn combo(&self) -> [String; 3] {
        lower3(&self.values)
    }
}

#[derive(Debug, Default)]
struct ParsedImport {
    cols: Cols,
    rows: Vec<ImportRow>,
    /// (line, problem) for rows that can't be imported
    errors: Vec<(usize, String)>,
}

/// Column positions found in the header.
struct Idx {
    ncols: usize,
    name: usize,
    opt: [Option<usize>; 3],
    val: [Option<usize>; 3],
    category: Option<usize>,
    sold_by: Option<usize>,
    sku: Option<usize>,
    barcode: Option<usize>,
    price: Option<usize>,
    cost: Option<usize>,
    track: Option<usize>,
    in_stock: Option<usize>,
}

/// "Sold by" -> "soldby": header names match ignoring case, spaces and punctuation.
fn norm_header(h: &str) -> String {
    h.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}

/// Parses the item CSV (the export's columns, matched by name in any order; only Name is required).
/// Row problems go to `errors` with their line; Err when the text as a whole can't be used.
fn parse_item_csv(text: &str, decimals: u32, symbol: &str, tr: Tr) -> Result<ParsedImport, String> {
    let records = csv_records(text).map_err(|l| tr("Line {} opens a quoted value that is never closed.", &[&l]))?;
    let mut records = records.into_iter().filter(|r| r.fields.iter().any(|f| !f.trim().is_empty()));
    let header = records.next().ok_or_else(|| tr("The CSV is empty. Add the header line and at least one item.", &[]))?;
    let names: Vec<String> = header.fields.iter().map(|h| norm_header(h)).collect();
    let col = |n: &str| names.iter().position(|c| c == n);
    let Some(name) = col("name") else {
        return Err(tr("Line {}: the first line must be the header naming the columns, with at least a Name column.", &[&header.line]));
    };
    let ix = Idx {
        ncols: names.len(),
        name,
        opt: [col("option1"), col("option2"), col("option3")],
        val: [col("value1"), col("value2"), col("value3")],
        category: col("category"),
        sold_by: col("soldby"),
        sku: col("sku"),
        barcode: col("barcode"),
        price: col("price"),
        cost: col("cost"),
        track: col("trackstock"),
        in_stock: col("instock"),
    };
    let mut out = ParsedImport {
        cols: Cols {
            category: ix.category.is_some(),
            sold_by: ix.sold_by.is_some(),
            barcode: ix.barcode.is_some(),
            price: ix.price.is_some(),
            cost: ix.cost.is_some(),
            in_stock: ix.in_stock.is_some(),
        },
        ..Default::default()
    };
    let mut skus: HashMap<String, usize> = HashMap::new();
    for (n, r) in records.enumerate() {
        if n >= MAX_IMPORT_ROWS {
            return Err(tr("Import at most {} rows at a time.", &[&MAX_IMPORT_ROWS]));
        }
        let row = match parse_row(&r, &ix, decimals, symbol, tr) {
            Ok(row) => row,
            Err(e) => {
                out.errors.push((r.line, e));
                continue;
            }
        };
        if !row.sku.is_empty() {
            if let Some(prev) = skus.get(&row.sku) {
                out.errors.push((row.line, tr("SKU {} is already on line {}.", &[&row.sku, prev])));
                continue;
            }
            skus.insert(row.sku.clone(), row.line);
        }
        out.rows.push(row);
    }
    Ok(out)
}

fn parse_row(r: &Record, ix: &Idx, decimals: u32, symbol: &str, tr: Tr) -> Result<ImportRow, String> {
    if r.fields.len() > ix.ncols {
        return Err(tr(
            "It has {} values but the header has {} columns. Put quotes around values that contain commas.",
            &[&r.fields.len(), &ix.ncols],
        ));
    }
    let get = |i: Option<usize>| i.and_then(|i| r.fields.get(i)).map(|s| s.trim().to_string()).unwrap_or_default();
    let name = get(Some(ix.name));
    if name.is_empty() {
        return Err(tr("The name is missing.", &[]));
    }
    if name.chars().count() > 200 {
        return Err(tr("The name is longer than 200 characters.", &[]));
    }
    let mut opt_names: [String; 3] = Default::default();
    let mut values: [String; 3] = Default::default();
    for k in 0..3 {
        opt_names[k] = get(ix.opt[k]);
        values[k] = get(ix.val[k]);
        let n = k + 1;
        if opt_names[k].is_empty() && !values[k].is_empty() {
            return Err(tr("Value {} is filled in but Option {} has no name.", &[&n, &n]));
        }
        if !opt_names[k].is_empty() && values[k].is_empty() {
            return Err(tr("Option {} ({}) has no value.", &[&n, &opt_names[k]]));
        }
        if k > 0 && !opt_names[k].is_empty() && opt_names[k - 1].is_empty() {
            return Err(tr("Option {} is filled in but Option {} is empty.", &[&n, &k]));
        }
    }
    for a in 0..3 {
        for b in (a + 1)..3 {
            if !opt_names[a].is_empty() && opt_names[a].to_lowercase() == opt_names[b].to_lowercase() {
                return Err(tr("Two options have the same name ({}).", &[&opt_names[a]]));
            }
        }
    }
    let sold_raw = get(ix.sold_by);
    let sold_by = match sold_raw.to_lowercase().as_str() {
        "" | "each" => "each",
        "weight" | "weight / volume" | "volume" => "weight",
        _ => return Err(tr("Sold by must be \"each\" or \"weight\", not \"{}\".", &[&sold_raw])),
    };
    let amount = |s: &str| -> Option<i64> {
        let s = if symbol.is_empty() { s } else { s.strip_prefix(symbol).unwrap_or(s) };
        money::parse_money(s.trim(), decimals).filter(|v| *v >= 0)
    };
    let price_raw = get(ix.price);
    let price = if price_raw.is_empty() || price_raw.eq_ignore_ascii_case("variable") {
        None
    } else {
        Some(amount(&price_raw).ok_or_else(|| tr("Price \"{}\" isn't an amount. Use a number like 12.50, or \"variable\".", &[&price_raw]))?)
    };
    let cost_raw = get(ix.cost);
    let cost = if cost_raw.is_empty() {
        0
    } else {
        amount(&cost_raw).ok_or_else(|| tr("Cost \"{}\" isn't an amount.", &[&cost_raw]))?
    };
    let track_raw = get(ix.track);
    let track = match track_raw.to_lowercase().as_str() {
        "" => None,
        "y" | "yes" | "true" | "1" | "ya" => Some(true),
        "n" | "no" | "false" | "0" | "tidak" => Some(false),
        _ => return Err(tr("Track stock must be Y or N, not \"{}\".", &[&track_raw])),
    };
    let stock_raw = get(ix.in_stock);
    let in_stock = if stock_raw.is_empty() {
        None
    } else {
        Some(money::parse_qty(&stock_raw).ok_or_else(|| tr("In stock \"{}\" isn't a number.", &[&stock_raw]))?)
    };
    Ok(ImportRow {
        line: r.line,
        name,
        category: get(ix.category),
        sold_by,
        track,
        opt_names,
        values,
        sku: get(ix.sku),
        barcode: get(ix.barcode),
        price,
        cost,
        in_stock,
    })
}

/// What the database already has, for matching import rows.
#[derive(Debug, Default)]
struct Existing {
    /// SKU -> (variant id, item id, item deleted)
    skus: HashMap<String, (i64, i64, bool)>,
    /// Live items that have options.
    items: HashMap<i64, ExItem>,
    /// Lowercased category names.
    categories: HashSet<String>,
}

#[derive(Debug, Default)]
struct ExItem {
    name: String,
    opt_names: [String; 3],
    /// Lowercased option values of each variant.
    combos: HashSet<[String; 3]>,
}

async fn load_existing(db: &SqlitePool, business_id: i64) -> anyhow::Result<Existing> {
    let mut ex = Existing::default();
    let skus: Vec<(String, i64, i64, bool)> = sqlx::query_as(
        "SELECT v.sku, v.id, v.item_id, i.deleted FROM variants v JOIN items i ON i.id = v.item_id \
         WHERE i.business_id = ? AND v.sku <> ''",
    )
    .bind(business_id)
    .fetch_all(db)
    .await?;
    for (sku, vid, iid, deleted) in skus {
        ex.skus.insert(sku, (vid, iid, deleted));
    }
    let items: Vec<(i64, String, String, String, String)> = sqlx::query_as(
        "SELECT id, name, option1, option2, option3 FROM items WHERE business_id = ? AND deleted = 0 AND option1 <> ''",
    )
    .bind(business_id)
    .fetch_all(db)
    .await?;
    for (id, name, o1, o2, o3) in items {
        ex.items.insert(id, ExItem { name, opt_names: [o1, o2, o3], combos: HashSet::new() });
    }
    let combos: Vec<(i64, String, String, String)> = sqlx::query_as(
        "SELECT v.item_id, v.opt1, v.opt2, v.opt3 FROM variants v JOIN items i ON i.id = v.item_id \
         WHERE i.business_id = ? AND i.deleted = 0 AND i.option1 <> ''",
    )
    .bind(business_id)
    .fetch_all(db)
    .await?;
    for (iid, a, b, c) in combos {
        if let Some(it) = ex.items.get_mut(&iid) {
            it.combos.insert(lower3(&[a, b, c]));
        }
    }
    let cats: Vec<String> = sqlx::query_scalar("SELECT name FROM categories WHERE business_id = ?").bind(business_id).fetch_all(db).await?;
    ex.categories = cats.into_iter().map(|c| c.to_lowercase()).collect();
    Ok(ex)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Act {
    /// The row's SKU matches this variant.
    Update { variant_id: i64, item_id: i64 },
    /// A new variant for an existing item with the same name and option names.
    AddVariant { item_id: i64 },
    /// A row of a new item (index into `Plan::groups`).
    NewItem { group: usize },
}

#[derive(Debug, Default)]
struct Plan {
    /// (row index, action), in file order. Rows with errors have no action.
    acts: Vec<(usize, Act)>,
    /// Row indexes of each new item; the first row sets the item's fields.
    groups: Vec<Vec<usize>>,
    /// (existing item, row index of the first row that updates it): that row sets the item's fields.
    item_rows: Vec<(i64, usize)>,
    /// Categories to create, as first written in the file.
    new_categories: Vec<String>,
    /// Parse and matching problems, by line.
    errors: Vec<(usize, String)>,
}

/// Decides what happens to each parsed row: update the variant with the same SKU, add a variant to an
/// existing item with the same name and option names, or create items (rows with the same name and
/// option names become one item with variants).
fn plan_import(imp: &ParsedImport, ex: &Existing, tr: Tr) -> Plan {
    let mut plan = Plan { errors: imp.errors.clone(), ..Default::default() };
    let mut by_key: HashMap<(String, [String; 3]), i64> = HashMap::new();
    let mut ids: Vec<i64> = ex.items.keys().copied().collect();
    ids.sort();
    for id in ids {
        let it = &ex.items[&id];
        by_key.entry((it.name.to_lowercase(), lower3(&it.opt_names))).or_insert(id);
    }
    let mut acts: Vec<(usize, Act)> = Vec::new();
    let mut seen_items: HashSet<i64> = HashSet::new();
    // pass 1: rows whose SKU is already used
    let mut pending: Vec<usize> = Vec::new();
    for (i, row) in imp.rows.iter().enumerate() {
        let found = if row.sku.is_empty() { None } else { ex.skus.get(&row.sku) };
        match found {
            Some(&(_, _, true)) => plan.errors.push((
                row.line,
                tr("SKU {} belongs to a deleted item. Change the SKU to import this row as a new item.", &[&row.sku]),
            )),
            Some(&(variant_id, item_id, false)) => {
                acts.push((i, Act::Update { variant_id, item_id }));
                if seen_items.insert(item_id) {
                    plan.item_rows.push((item_id, i));
                }
                // later rows with this (possibly new) name and the item's options join this item
                if let Some(it) = ex.items.get(&item_id) {
                    if row.has_options() && lower3(&row.opt_names) == lower3(&it.opt_names) {
                        by_key.insert(row.key(), item_id);
                    }
                }
            }
            None => pending.push(i),
        }
    }
    // pass 2: new variants
    let mut item_combos: HashMap<i64, HashSet<[String; 3]>> = HashMap::new();
    let mut group_of: HashMap<(String, [String; 3]), usize> = HashMap::new();
    let mut group_combos: Vec<HashMap<[String; 3], usize>> = Vec::new();
    for i in pending {
        let row = &imp.rows[i];
        let key = row.key();
        if row.has_options() {
            if let Some(&item_id) = by_key.get(&key) {
                let set = item_combos
                    .entry(item_id)
                    .or_insert_with(|| ex.items.get(&item_id).map(|it| it.combos.clone()).unwrap_or_default());
                if set.insert(row.combo()) {
                    acts.push((i, Act::AddVariant { item_id }));
                } else {
                    plan.errors.push((row.line, tr("{} already has the variant {}.", &[&row.name, &row.variant()])));
                }
                continue;
            }
        }
        match group_of.get(&key) {
            Some(&g) => {
                if !row.has_options() {
                    let first = imp.rows[plan.groups[g][0]].line;
                    plan.errors.push((
                        row.line,
                        tr("{} without options is already on line {}. Give the rows option values or different names.", &[&row.name, &first]),
                    ));
                } else if let Some(prev) = group_combos[g].get(&row.combo()) {
                    plan.errors.push((row.line, tr("The variant {} of {} is already on line {}.", &[&row.variant(), &row.name, prev])));
                } else {
                    group_combos[g].insert(row.combo(), row.line);
                    plan.groups[g].push(i);
                    acts.push((i, Act::NewItem { group: g }));
                }
            }
            None => {
                let g = plan.groups.len();
                plan.groups.push(vec![i]);
                group_combos.push(HashMap::from([(row.combo(), row.line)]));
                group_of.insert(key, g);
                acts.push((i, Act::NewItem { group: g }));
            }
        }
    }
    acts.sort_by_key(|a| a.0);
    plan.acts = acts;
    if imp.cols.category {
        let mut defining: Vec<usize> = plan.item_rows.iter().map(|x| x.1).collect();
        defining.extend(plan.groups.iter().map(|g| g[0]));
        defining.sort();
        let mut seen: HashSet<String> = HashSet::new();
        for i in defining {
            let c = &imp.rows[i].category;
            let lc = c.to_lowercase();
            if !c.is_empty() && !ex.categories.contains(&lc) && seen.insert(lc) {
                plan.new_categories.push(c.clone());
            }
        }
    }
    plan.errors.sort_by_key(|e| e.0);
    plan
}

#[derive(Debug, Default)]
struct ImportSummary {
    items_created: usize,
    variants_created: usize,
    variants_updated: usize,
    stock_set: usize,
    item_ids: Vec<i64>,
}

async fn import_variant(
    conn: &mut SqliteConnection,
    business_id: i64,
    item_id: i64,
    r: &ImportRow,
    sort: i64,
    sku_floor: i64,
    stores: &[i64],
) -> anyhow::Result<i64> {
    let sku = if r.sku.is_empty() {
        // above every numeric SKU in the database and in the file, so an automatic SKU never takes one a later row uses
        let db_next: i64 = next_sku(conn, business_id).await?.parse().unwrap_or(10000);
        db_next.max(sku_floor).to_string()
    } else {
        r.sku.clone()
    };
    let vid: i64 = sqlx::query_scalar(
        "INSERT INTO variants (business_id, item_id, opt1, opt2, opt3, sku, barcode, price, cost, sort) \
         VALUES (?,?,?,?,?,?,?,?,?,?) RETURNING id",
    )
    .bind(business_id)
    .bind(item_id)
    .bind(&r.values[0])
    .bind(&r.values[1])
    .bind(&r.values[2])
    .bind(&sku)
    .bind(&r.barcode)
    .bind(r.price)
    .bind(r.cost)
    .bind(sort)
    .fetch_one(&mut *conn)
    .await?;
    for s in stores {
        sqlx::query("INSERT OR IGNORE INTO variant_stores (variant_id, store_id) VALUES (?, ?)").bind(vid).bind(s).execute(&mut *conn).await?;
    }
    Ok(vid)
}

/// Applies a plan inside the caller's transaction.
async fn apply_import(conn: &mut SqliteConnection, ctx: &Ctx, imp: &ParsedImport, plan: &Plan, store_id: i64) -> anyhow::Result<ImportSummary> {
    let biz = ctx.business_id;
    let now = timeutil::now();
    let c = imp.cols;
    let mut sum = ImportSummary::default();
    let mut touched: HashSet<i64> = HashSet::new();

    // categories by lowercased name (the oldest wins on duplicates), creating the missing ones
    let existing_cats: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, name FROM categories WHERE business_id = ? ORDER BY id DESC").bind(biz).fetch_all(&mut *conn).await?;
    let mut cats: HashMap<String, i64> = existing_cats.into_iter().map(|(id, n)| (n.to_lowercase(), id)).collect();
    for name in &plan.new_categories {
        let id: i64 = sqlx::query_scalar("INSERT INTO categories (business_id, name, color) VALUES (?,?,?) RETURNING id")
            .bind(biz)
            .bind(name)
            .bind(COLORS[0])
            .fetch_one(&mut *conn)
            .await?;
        cats.insert(name.to_lowercase(), id);
    }
    let cat_of = |r: &ImportRow| -> Option<i64> {
        if r.category.is_empty() { None } else { cats.get(&r.category.to_lowercase()).copied() }
    };
    let stores: Vec<i64> = sqlx::query_scalar("SELECT id FROM stores WHERE business_id = ?").bind(biz).fetch_all(&mut *conn).await?;
    let sku_floor = imp.rows.iter().filter_map(|r| r.sku.parse::<i64>().ok()).max().map(|m| m + 1).unwrap_or(0);

    // existing items: the first matching row sets name, category, sold by and stock tracking
    for &(item_id, i) in &plan.item_rows {
        let r = &imp.rows[i];
        sqlx::query(
            "UPDATE items SET name = ?, category_id = CASE WHEN ? THEN ? ELSE category_id END, \
             sold_by = CASE WHEN ? THEN ? ELSE sold_by END, track_stock = CASE WHEN ? THEN ? ELSE track_stock END, updated_at = ? \
             WHERE id = ? AND business_id = ?",
        )
        .bind(&r.name)
        .bind(c.category)
        .bind(cat_of(r))
        .bind(c.sold_by)
        .bind(r.sold_by)
        .bind(r.track.is_some())
        .bind(r.track.unwrap_or(false))
        .bind(now)
        .bind(item_id)
        .bind(biz)
        .execute(&mut *conn)
        .await?;
    }

    let mut created: HashMap<usize, i64> = HashMap::new();
    let mut next_sort: HashMap<i64, i64> = HashMap::new();
    let mut stock_rows: Vec<(i64, i64, f64)> = Vec::new();
    for &(i, act) in &plan.acts {
        let r = &imp.rows[i];
        let (variant_id, item_id) = match act {
            Act::Update { variant_id, item_id } => {
                sqlx::query(
                    "UPDATE variants SET barcode = CASE WHEN ? THEN ? ELSE barcode END, price = CASE WHEN ? THEN ? ELSE price END, \
                     cost = CASE WHEN ? THEN ? ELSE cost END WHERE id = ? AND business_id = ?",
                )
                .bind(c.barcode)
                .bind(&r.barcode)
                .bind(c.price)
                .bind(r.price)
                .bind(c.cost)
                .bind(r.cost)
                .bind(variant_id)
                .bind(biz)
                .execute(&mut *conn)
                .await?;
                sum.variants_updated += 1;
                (variant_id, item_id)
            }
            Act::AddVariant { item_id } => {
                let sort = match next_sort.get(&item_id) {
                    Some(s) => *s,
                    None => sqlx::query_scalar("SELECT COALESCE(MAX(sort), -1) + 1 FROM variants WHERE item_id = ?")
                        .bind(item_id)
                        .fetch_one(&mut *conn)
                        .await?,
                };
                next_sort.insert(item_id, sort + 1);
                let vid = import_variant(conn, biz, item_id, r, sort, sku_floor, &stores).await?;
                sqlx::query("UPDATE items SET updated_at = ? WHERE id = ?").bind(now).bind(item_id).execute(&mut *conn).await?;
                sum.variants_created += 1;
                (vid, item_id)
            }
            Act::NewItem { group } => {
                let item_id = match created.get(&group) {
                    Some(id) => *id,
                    None => {
                        let first = &imp.rows[plan.groups[group][0]];
                        let id: i64 = sqlx::query_scalar(
                            "INSERT INTO items (business_id, category_id, name, sold_by, track_stock, color, shape, option1, option2, option3, \
                             created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?) RETURNING id",
                        )
                        .bind(biz)
                        .bind(cat_of(first))
                        .bind(&first.name)
                        .bind(first.sold_by)
                        .bind(first.track.unwrap_or(true))
                        .bind(COLORS[0])
                        .bind("square")
                        .bind(&first.opt_names[0])
                        .bind(&first.opt_names[1])
                        .bind(&first.opt_names[2])
                        .bind(now)
                        .bind(now)
                        .fetch_one(&mut *conn)
                        .await?;
                        created.insert(group, id);
                        sum.items_created += 1;
                        id
                    }
                };
                let sort = next_sort.get(&item_id).copied().unwrap_or(0);
                next_sort.insert(item_id, sort + 1);
                let vid = import_variant(conn, biz, item_id, r, sort, sku_floor, &stores).await?;
                sum.variants_created += 1;
                (vid, item_id)
            }
        };
        if c.in_stock {
            if let Some(q) = r.in_stock {
                stock_rows.push((variant_id, item_id, q));
            }
        }
        if touched.insert(item_id) {
            sum.item_ids.push(item_id);
        }
    }
    for &(item_id, _) in &plan.item_rows {
        if touched.insert(item_id) {
            sum.item_ids.push(item_id);
        }
    }

    // "In stock" sets the level in the chosen store, for items that track stock
    for (vid, item_id, level) in stock_rows {
        let (track, cost): (bool, i64) =
            sqlx::query_as("SELECT i.track_stock, v.cost FROM variants v JOIN items i ON i.id = v.item_id WHERE v.id = ?")
                .bind(vid)
                .fetch_one(&mut *conn)
                .await?;
        if !track {
            continue;
        }
        let before = stock::level(conn, vid, store_id).await?;
        if (before - level).abs() < 1e-9 {
            continue;
        }
        stock::set_level(
            conn,
            Move {
                business_id: biz,
                store_id,
                variant_id: vid,
                employee_id: Some(ctx.employee_id),
                reason: "edit",
                ref_kind: "item",
                ref_id: Some(item_id),
                qty: 0.0,
                cost,
            },
            level,
        )
        .await?;
        sum.stock_set += 1;
    }
    Ok(sum)
}

/// The import form's fields: the CSV (file wins over pasted text) and the store for "In stock".
async fn read_import_form(ctx: &Ctx, mp: &mut Multipart) -> AppResult<(String, Option<i64>)> {
    const TOO_BIG: &str = "The file is too large. Import at most 5,000 rows at a time.";
    let mut text = String::new();
    let mut file_text: Option<String> = None;
    let mut store: Option<i64> = None;
    while let Some(field) = mp.next_field().await.map_err(|e| upload_error(ctx, e, TOO_BIG))? {
        match field.name().unwrap_or("") {
            "file" => {
                let data = field.bytes().await.map_err(|e| upload_error(ctx, e, TOO_BIG))?;
                if data.is_empty() {
                    continue;
                }
                if data.contains(&0) {
                    return Err(bad(ctx.t("That file isn't a CSV file. Save the sheet as CSV and try again.")));
                }
                // UTF-8, or else Latin-1 (older spreadsheet exports)
                let s = match String::from_utf8(data.to_vec()) {
                    Ok(s) => s,
                    Err(_) => data.iter().map(|&b| b as char).collect(),
                };
                file_text = Some(s);
            }
            "csv" => text = field.text().await.map_err(|e| upload_error(ctx, e, TOO_BIG))?,
            "store" => store = field.text().await.map_err(|e| upload_error(ctx, e, TOO_BIG))?.trim().parse().ok(),
            _ => {}
        }
    }
    Ok((file_text.unwrap_or(text), store))
}

#[derive(Deserialize, Default)]
struct ImportDoneQ {
    done: Option<String>,
    items: Option<usize>,
    variants: Option<usize>,
    updated: Option<usize>,
    stock: Option<usize>,
    skipped: Option<usize>,
}

fn import_form_page(ctx: &Ctx, stores: &[(i64, String)], store: Option<i64>, err: Option<&str>, done: Option<&ImportDoneQ>, text: &str) -> Html<String> {
    let header = CSV_HEADER.join(",");
    ui::page(ctx, ctx.t("Import items"), "/items", html! {
        @if let Some(d) = done {
            p.notice {
                (ctx.tf("Import finished: {} new items, {} new variants, {} variants updated, {} stock levels set.",
                    &[&d.items.unwrap_or(0), &d.variants.unwrap_or(0), &d.updated.unwrap_or(0), &d.stock.unwrap_or(0)]))
                @if d.skipped.unwrap_or(0) > 0 { " " (ctx.tf("{} rows with errors were skipped.", &[&d.skipped.unwrap_or(0)])) }
                " " a href="/items" { (ctx.t("Go to the item list")) }
            }
        }
        @if let Some(e) = err { p.alert { (e) } }
        div.card {
            p { (ctx.t("Upload a CSV file or paste CSV text. Use the same columns as the item export:")) }
            pre style="white-space:pre-wrap" { code { (header) } }
            ul.muted {
                li { (ctx.t("Only Name is required. Columns you leave out keep their current values.")) }
                li { (ctx.t("A row whose SKU matches an existing variant updates it: item name, category, sold by, track stock, barcode, price, cost and stock. Option names and values aren't changed.")) }
                li { (ctx.t("Other rows create items. Rows with the same Name and option names become one item with variants. A row with the same name and options as an existing item adds a variant to it.")) }
                li { (ctx.t("Price \"variable\" or empty means the price is entered at the POS. Track stock is Y or N; new items track stock when it's empty. Missing categories are created. Item ID is ignored.")) }
                li { (ctx.t("In stock sets the stock level in the store you pick below, for items that track stock.")) }
            }
            p { a href="/items.csv" { (ctx.t("Download your current items as CSV")) } }
        }
        form.stack method="post" action="/items/import" enctype="multipart/form-data" {
            label.field { span { (ctx.t("CSV file")) } input type="file" name="file" accept=".csv,text/csv,text/plain"; }
            label.field { span { (ctx.t("Or paste CSV text")) } textarea name="csv" rows="10" spellcheck="false" { (text) } }
            label.field { span { (ctx.t("Store for In stock")) } select name="store" required { (ui::store_options(stores, store, None)) } }
            div.form-actions {
                button.btn.primary type="submit" { (ctx.t("Preview import")) }
                a.btn href="/items" { (ctx.t("Cancel")) }
            }
        }
    })
}

async fn import_page(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ImportDoneQ>) -> AppResult<Html<String>> {
    ctx.require("items")?;
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let done = q.done.is_some().then_some(&q);
    let sample = format!("{}\n", CSV_HEADER.join(","));
    Ok(import_form_page(&ctx, &stores, stores.first().map(|s| s.0), None, done, if done.is_some() { "" } else { &sample }))
}

/// The store picked on the form, checked against the business.
fn import_store(ctx: &Ctx, stores: &[(i64, String)], store: Option<i64>) -> AppResult<i64> {
    match store {
        Some(s) if stores.iter().any(|(id, _)| *id == s) => Ok(s),
        Some(_) => Err(AppError::NotFound),
        None => Err(bad(ctx.t("Pick the store for In stock."))),
    }
}

fn act_badge(ctx: &Ctx, act: &Act) -> Markup {
    match act {
        Act::Update { .. } => html! { span.badge { (ctx.t("Update")) } },
        Act::AddVariant { .. } => html! { span.badge.accent { (ctx.t("New variant")) } },
        Act::NewItem { .. } => html! { span.badge.ok { (ctx.t("New item")) } },
    }
}

async fn import_preview(ctx: Ctx, State(st): State<AppState>, mut mp: Multipart) -> AppResult<Html<String>> {
    ctx.require("items")?;
    let (text, store) = read_import_form(&ctx, &mut mp).await?;
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let store_id = import_store(&ctx, &stores, store)?;
    let store_name = stores.iter().find(|s| s.0 == store_id).map(|s| s.1.as_str()).unwrap_or("");
    if text.trim().is_empty() {
        return Ok(import_form_page(&ctx, &stores, Some(store_id), Some(ctx.t("Choose a CSV file or paste CSV text.")), None, &text));
    }
    let tr = |s: &'static str, a: &[&dyn Display]| ctx.tf(s, a);
    let imp = match parse_item_csv(&text, ctx.decimals(), &ctx.biz.currency_symbol, &tr) {
        Ok(p) => p,
        Err(e) => return Ok(import_form_page(&ctx, &stores, Some(store_id), Some(&e), None, &text)),
    };
    let ex = load_existing(&st.db, ctx.business_id).await?;
    let plan = plan_import(&imp, &ex, &tr);
    let new_variants = plan.acts.iter().filter(|a| !matches!(a.1, Act::Update { .. })).count();
    let updates = plan.acts.len() - new_variants;
    let money_cell = |col: bool, v: Option<i64>| -> String {
        match (col, v) {
            (false, _) => "—".into(),
            (true, Some(p)) => ctx.money(p),
            (true, None) => ctx.t("Variable").into(),
        }
    };
    Ok(ui::page(&ctx, ctx.t("Import items: preview"), "/items", html! {
        div.kpis {
            div.kpi { div.label { (ctx.t("New items")) } div.value { (plan.groups.len()) } }
            div.kpi { div.label { (ctx.t("New variants")) } div.value { (new_variants) } }
            div.kpi { div.label { (ctx.t("Variants to update")) } div.value { (updates) } }
            div.kpi { div.label { (ctx.t("Rows with errors")) } div.value { (plan.errors.len()) } }
        }
        @if !plan.new_categories.is_empty() { p.notice { (ctx.tf("New categories to create: {}", &[&plan.new_categories.join(", ")])) } }
        @if imp.cols.in_stock { p.muted { (ctx.tf("In stock values are set in {} for items that track stock.", &[&store_name])) } }
        @if !plan.errors.is_empty() {
            div.card {
                h2 { (ctx.t("Errors")) }
                p.muted { (ctx.t("These rows are skipped. Fix them in the file and import it again.")) }
                div.table-wrap { table.data {
                    thead { tr { th.num { (ctx.t("Line")) } th { (ctx.t("Problem")) } } }
                    tbody { @for (line, msg) in &plan.errors { tr { td.num { (line) } td { (msg) } } } }
                } }
            }
        }
        @if plan.acts.is_empty() {
            (ui::empty(ctx.t("Nothing to import."), Some((ctx.t("Back"), "/items/import"))))
        } @else {
            div.card {
                h2 { (ctx.t("Rows to import")) }
                div.table-wrap { table.data {
                    thead { tr {
                        th.num { (ctx.t("Line")) } th { (ctx.t("Action")) } th { (ctx.t("Item")) } th { (ctx.t("Variant")) }
                        th { (ctx.t("SKU")) } th { (ctx.t("Barcode")) } th.num { (ctx.t("Price")) } th.num { (ctx.t("Cost")) } th.num { (ctx.t("In stock")) }
                    } }
                    tbody { @for (i, act) in &plan.acts {
                        @let r = &imp.rows[*i];
                        tr {
                            td.num { (r.line) }
                            td { (act_badge(&ctx, act)) }
                            td { (r.name) @if imp.cols.category && !r.category.is_empty() { " " span.muted { "· " (r.category) } } }
                            td { (r.variant()) }
                            td { @if r.sku.is_empty() { span.muted { (ctx.t("Auto")) } } @else { (r.sku) } }
                            td { (r.barcode) }
                            td.num { (money_cell(imp.cols.price, r.price)) }
                            td.num { (money_cell(imp.cols.cost, Some(r.cost))) }
                            td.num { @match (imp.cols.in_stock, r.in_stock) { (true, Some(q)) => { (fmt_qty(q)) } _ => { "—" } } }
                        }
                    } }
                } }
            }
            form method="post" action="/items/import/confirm" enctype="multipart/form-data" {
                textarea name="csv" hidden { (text) }
                input type="hidden" name="store" value=(store_id);
                div.form-actions {
                    button.btn.primary type="submit" { (ctx.tf("Confirm import of {} rows", &[&plan.acts.len()])) }
                    a.btn href="/items/import" { (ctx.t("Cancel")) }
                }
            }
        }
    }))
}

async fn import_confirm(ctx: Ctx, State(st): State<AppState>, mut mp: Multipart) -> AppResult<Redirect> {
    ctx.require("items")?;
    let (text, store) = read_import_form(&ctx, &mut mp).await?;
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let store_id = import_store(&ctx, &stores, store)?;
    let tr = |s: &'static str, a: &[&dyn Display]| ctx.tf(s, a);
    let imp = parse_item_csv(&text, ctx.decimals(), &ctx.biz.currency_symbol, &tr).map_err(bad)?;
    let ex = load_existing(&st.db, ctx.business_id).await?;
    let plan = plan_import(&imp, &ex, &tr);
    if plan.acts.is_empty() {
        return Err(bad(ctx.t("Nothing to import.")));
    }
    let mut tx = st.db.begin().await?;
    let sum = match apply_import(&mut tx, &ctx, &imp, &plan, store_id).await {
        Ok(s) => s,
        Err(e) if e.to_string().contains("UNIQUE") => {
            return Err(bad(ctx.t("Some SKUs changed while importing. Preview the file again.")));
        }
        Err(e) => return Err(e.into()),
    };
    tx.commit().await?;
    webhooks::fire(&st, ctx.business_id, "items.updated", json!({ "item_ids": sum.item_ids, "source": "import" }));
    if sum.stock_set > 0 {
        webhooks::fire(&st, ctx.business_id, "inventory.updated", json!({ "item_ids": sum.item_ids, "store_id": store_id, "source": "import" }));
    }
    Ok(Redirect::to(&format!(
        "/items/import?done=1&items={}&variants={}&updated={}&stock={}&skipped={}",
        sum.items_created,
        sum.variants_created,
        sum.variants_updated,
        sum.stock_set,
        plan.errors.len()
    )))
}

// ======================= barcode labels =======================

/// Code 128 bar and space widths for symbol values 0–105 (bar, space, bar, space, bar, space: 11 modules);
/// value 106 is the stop pattern (7 elements, 13 modules).
const CODE128: [&str; 107] = [
    "212222", "222122", "222221", "121223", "121322", "131222", "122213", "122312", "132212", "221213", // 0-9
    "221312", "231212", "112232", "122132", "122231", "113222", "123122", "123221", "223211", "221132", // 10-19
    "221231", "213212", "223112", "312131", "311222", "321122", "321221", "312212", "322112", "322211", // 20-29
    "212123", "212321", "232121", "111323", "131123", "131321", "112313", "132113", "132311", "211313", // 30-39
    "231113", "231311", "112133", "112331", "132131", "113123", "113321", "133121", "313121", "211331", // 40-49
    "231131", "213113", "213311", "213131", "311123", "311321", "331121", "312113", "312311", "332111", // 50-59
    "314111", "221411", "431111", "111224", "111422", "121124", "121421", "141122", "141221", "112214", // 60-69
    "112412", "122114", "122411", "142112", "142211", "241211", "221114", "413111", "241112", "134111", // 70-79
    "111242", "121142", "121241", "114212", "124112", "124211", "411212", "421112", "421211", "212141", // 80-89
    "214121", "412121", "111143", "111341", "131141", "114113", "114311", "411113", "411311", "113141", // 90-99
    "114131", "311141", "411131", "211412", "211214", "211232", "2331112", // 100-106
];
const CODE128_START_B: u8 = 104;
const CODE128_STOP: u8 = 106;

/// Symbol values for `text` in Code 128 code set B: start B, one value per character, the mod-103
/// checksum and the stop. None when the text is empty or has a character outside printable ASCII.
fn code128b(text: &str) -> Option<Vec<u8>> {
    if text.is_empty() || !text.bytes().all(|b| (32..=126).contains(&b)) {
        return None;
    }
    let mut vals = vec![CODE128_START_B];
    let mut sum = CODE128_START_B as u32;
    for (i, b) in text.bytes().enumerate() {
        let v = b - 32;
        sum += v as u32 * (i as u32 + 1);
        vals.push(v);
    }
    vals.push((sum % 103) as u8);
    vals.push(CODE128_STOP);
    Some(vals)
}

/// The modules (true = bar) of a symbol sequence, without quiet zones.
fn code128_modules(vals: &[u8]) -> Vec<bool> {
    let mut out = Vec::new();
    for &v in vals {
        for (k, w) in CODE128[v as usize].bytes().enumerate() {
            out.extend(std::iter::repeat(k % 2 == 0).take((w - b'0') as usize));
        }
    }
    out
}

/// Quiet zone on each side, in modules.
const QUIET: usize = 10;

/// A Code 128-B barcode as inline SVG, stretched to fill its box. None when `text` can't be encoded.
fn barcode_svg(text: &str) -> Option<Markup> {
    let mods = code128_modules(&code128b(text)?);
    let width = mods.len() + 2 * QUIET;
    let mut d = String::new();
    let mut x = 0;
    while x < mods.len() {
        if mods[x] {
            let start = x;
            while x < mods.len() && mods[x] {
                x += 1;
            }
            d.push_str(&format!("M{} 0h{}v40h-{}z", start + QUIET, x - start, x - start));
        } else {
            x += 1;
        }
    }
    Some(html! {
        svg xmlns="http://www.w3.org/2000/svg" viewBox=(format!("0 0 {width} 40")) preserveAspectRatio="none"
            shape-rendering="crispEdges" role="img" aria-label=(text) {
            path d=(d) fill="#000" {}
        }
    })
}

struct Layout {
    key: &'static str,
    label: &'static str,
    /// label size in mm
    w: f64,
    h: f64,
    /// (columns, rows) on an A4 sheet; None for single labels on a roll
    sheet: Option<(u32, u32)>,
    /// base font size in pt
    font: f64,
    /// price size, relative to the base font
    price: f64,
}

const LAYOUTS: &[Layout] = &[
    Layout { key: "38x25", label: "Shelf labels 38 × 25 mm (label printer)", w: 38.0, h: 25.0, sheet: None, font: 6.5, price: 2.1 },
    Layout { key: "50x30", label: "Shelf labels 50 × 30 mm (label printer)", w: 50.0, h: 30.0, sheet: None, font: 7.5, price: 2.3 },
    Layout { key: "a4-3x8", label: "A4 sheet, 3 × 8 labels (70 × 37 mm)", w: 70.0, h: 37.0, sheet: Some((3, 8)), font: 9.0, price: 2.4 },
];

/// Optional fields on a label: (key, label, ticked by default). The barcode always prints.
const LABEL_FIELDS: &[(&str, &str, bool)] = &[
    ("name", "Item name", true),
    ("variant", "Variant", true),
    ("price", "Price", true),
    ("sku", "SKU", false),
    ("store", "Store name", false),
];

#[derive(Deserialize, Default)]
struct LabelsQ {
    search: Option<String>,
    category: Option<String>,
    item: Option<String>,
}

#[derive(sqlx::FromRow, Clone)]
struct LabelVariant {
    variant_id: i64,
    item_id: i64,
    name: String,
    opt1: String,
    opt2: String,
    opt3: String,
    sku: String,
    barcode: String,
    price: Option<i64>,
}

const LABEL_LIST_MAX: usize = 300;

async fn labels_page(ctx: Ctx, State(st): State<AppState>, Query(q): Query<LabelsQ>) -> AppResult<Html<String>> {
    ctx.require("items")?;
    let cats = db::categories(&st.db, ctx.business_id).await?;
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let search = q.search.clone().unwrap_or_default().trim().to_string();
    let cat = opt_id(&q.category).filter(|c| cats.iter().any(|(id, _)| id == c));
    let item = match opt_id(&q.item) {
        Some(id) => Some(load_item(&st, &ctx, id).await?),
        None => None,
    };
    let rows = sqlx::query_as::<_, LabelVariant>(
        "SELECT v.id AS variant_id, i.id AS item_id, i.name, v.opt1, v.opt2, v.opt3, v.sku, v.barcode, v.price \
         FROM variants v JOIN items i ON i.id = v.item_id \
         WHERE i.business_id = ?1 AND i.deleted = 0 AND (?2 IS NULL OR i.category_id = ?2) AND (?3 IS NULL OR i.id = ?3) \
           AND (?4 = '' OR i.name LIKE ?5 OR v.sku LIKE ?5 OR v.barcode LIKE ?5) \
         ORDER BY i.name, v.sort, v.id LIMIT ?6",
    )
    .bind(ctx.business_id)
    .bind(cat)
    .bind(item.as_ref().map(|i| i.id))
    .bind(&search)
    .bind(format!("%{search}%"))
    .bind(LABEL_LIST_MAX as i64 + 1)
    .fetch_all(&st.db)
    .await?;
    let more = rows.len() > LABEL_LIST_MAX;
    let rows = &rows[..rows.len().min(LABEL_LIST_MAX)];
    Ok(ui::page(&ctx, ctx.t("Print labels"), "/items", html! {
        div.toolbar {
            form.filters method="get" action="/items/labels" style="margin:0" {
                input type="search" name="search" placeholder=(ctx.t("Search name, SKU, barcode")) value=(search);
                select name="category" { (ui::options(&cats, cat, Some(ctx.t("All categories")))) }
                button.btn type="submit" { (ctx.t("Filter")) }
            }
            span.spacer {}
            @if let Some(it) = &item { a.btn href="/items/labels" { (ctx.t("Show all items")) } a.btn href=(format!("/items/{}", it.id)) { (ctx.t("Back to item")) } }
        }
        form.stack method="post" action="/items/labels/print" target="_blank" style="max-width:none" {
            div.grid2 {
                div.card {
                    h2 { (ctx.t("What to print")) }
                    label.check { input type="radio" name="source" value="picked" checked; (ctx.t("The number of labels entered in the list below")) }
                    label.check { input type="radio" name="source" value="category" disabled[cats.is_empty()]; (ctx.t("Every item in a category")) }
                    div.grid2 {
                        label.field { span { (ctx.t("Category")) } select name="category" disabled[cats.is_empty()] { (ui::options(&cats, cat, None)) } }
                        label.field { span { (ctx.t("Labels per variant")) } input type="number" name="copies" value="1" min="1" max="100"; }
                    }
                }
                div.card {
                    h2 { (ctx.t("Layout")) }
                    div.grid2 {
                        label.field { span { (ctx.t("Label size")) } select name="layout" { @for l in LAYOUTS { option value=(l.key) { (ctx.t(l.label)) } } } }
                        label.field { span { (ctx.t("Store for prices")) } select name="store" { (ui::store_options(&stores, stores.first().map(|s| s.0), None)) } }
                    }
                    div.field {
                        span.muted { (ctx.t("Print on each label")) }
                        div style="display:flex;gap:14px;flex-wrap:wrap" {
                            @for (key, label, on) in LABEL_FIELDS { label.check { input type="checkbox" name="fields" value=(key) checked[*on]; (ctx.t(label)) } }
                        }
                    }
                    p.muted { (ctx.t("The barcode is the variant's barcode, or its SKU when the barcode is empty, printed as Code 128.")) }
                }
            }
            @if rows.is_empty() {
                (ui::empty(ctx.t("No items match these filters."), None))
            } @else {
                div.table-wrap { table.data {
                    thead { tr {
                        th { (ctx.t("Item")) } th { (ctx.t("Variant")) } th { (ctx.t("SKU")) } th { (ctx.t("Barcode")) }
                        th.num { (ctx.t("Price")) } th.num style="width:110px" { (ctx.t("Labels")) }
                    } }
                    tbody { @for r in rows { tr {
                        td { (r.name) }
                        td { (variant_label(&r.opt1, &r.opt2, &r.opt3)) }
                        td { (r.sku) }
                        td { @if r.barcode.is_empty() { span.muted { (ctx.t("Uses SKU")) } } @else { (r.barcode) } }
                        td.num { (r.price.map(|p| ctx.money(p)).unwrap_or_else(|| ctx.t("Variable").into())) }
                        td.num {
                            input type="hidden" name="variant_id" value=(r.variant_id);
                            input type="number" name="qty" min="0" max="500" style="width:90px"
                                value=(if item.as_ref().map(|i| i.id) == Some(r.item_id) { "1" } else { "" });
                        }
                    } } }
                } }
                @if more { p.muted { (ctx.tf("Showing the first {} variants. Search to narrow the list.", &[&LABEL_LIST_MAX])) } }
            }
            div.form-actions {
                button.btn.primary type="submit" { (ctx.t("Print labels")) }
                a.btn href="/items" { (ctx.t("Cancel")) }
            }
        }
    }))
}

#[derive(Deserialize)]
struct LabelsForm {
    #[serde(default)]
    layout: String,
    store: Option<String>,
    #[serde(default)]
    fields: Vec<String>,
    #[serde(default)]
    source: String,
    category: Option<String>,
    copies: Option<String>,
    #[serde(default)]
    variant_id: Vec<String>,
    #[serde(default)]
    qty: Vec<String>,
}

async fn labels_print(ctx: Ctx, State(st): State<AppState>, Form(f): Form<LabelsForm>) -> AppResult<Html<String>> {
    ctx.require("items")?;
    let layout = LAYOUTS.iter().find(|l| l.key == f.layout).unwrap_or(&LAYOUTS[0]);
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let store = match opt_id(&f.store) {
        Some(s) => Some(stores.iter().find(|(id, _)| *id == s).ok_or(AppError::NotFound)?),
        None => None,
    };
    let fields: HashSet<&str> = LABEL_FIELDS.iter().map(|x| x.0).filter(|k| f.fields.iter().any(|x| x == k)).collect();
    let base = "SELECT v.id AS variant_id, i.id AS item_id, i.name, v.opt1, v.opt2, v.opt3, v.sku, v.barcode, \
                COALESCE(vs.price, v.price) AS price \
         FROM variants v JOIN items i ON i.id = v.item_id LEFT JOIN variant_stores vs ON vs.variant_id = v.id AND vs.store_id = ?2 \
         WHERE i.business_id = ?1 AND i.deleted = 0";
    let mut list: Vec<(LabelVariant, i64)> = Vec::new();
    if f.source == "category" {
        let cat = opt_id(&f.category).ok_or_else(|| bad(ctx.t("Pick a category.")))?;
        let ok: Option<i64> = sqlx::query_scalar("SELECT id FROM categories WHERE id = ? AND business_id = ?")
            .bind(cat)
            .bind(ctx.business_id)
            .fetch_optional(&st.db)
            .await?;
        if ok.is_none() {
            return Err(AppError::NotFound);
        }
        let copies_raw = f.copies.as_deref().map(str::trim).unwrap_or("");
        let copies = if copies_raw.is_empty() {
            1
        } else {
            copies_raw
                .parse::<i64>()
                .ok()
                .filter(|n| (1..=100).contains(n))
                .ok_or_else(|| bad(ctx.t("Labels per variant must be a whole number from 1 to 100.")))?
        };
        let rows = sqlx::query_as::<_, LabelVariant>(&format!("{base} AND i.category_id = ?3 ORDER BY i.name, v.sort, v.id"))
            .bind(ctx.business_id)
            .bind(store.map(|s| s.0))
            .bind(cat)
            .fetch_all(&st.db)
            .await?;
        list = rows.into_iter().map(|r| (r, copies)).collect();
    } else {
        let mut wanted: Vec<(i64, i64)> = Vec::new();
        for (i, v) in f.variant_id.iter().enumerate() {
            let Ok(vid) = v.trim().parse::<i64>() else { continue };
            let q = f.qty.get(i).map(|s| s.trim()).unwrap_or("");
            if q.is_empty() {
                continue;
            }
            let n = q
                .parse::<i64>()
                .ok()
                .filter(|n| (0..=500).contains(n))
                .ok_or_else(|| bad(ctx.tf("\"{}\" isn't a number of labels from 0 to 500.", &[&q])))?;
            if n > 0 {
                wanted.push((vid, n));
            }
        }
        let ids: Vec<i64> = wanted.iter().map(|w| w.0).collect();
        let rows = sqlx::query_as::<_, LabelVariant>(&format!("{base} AND v.id IN (SELECT value FROM json_each(?3))"))
            .bind(ctx.business_id)
            .bind(store.map(|s| s.0))
            .bind(serde_json::to_string(&ids)?)
            .fetch_all(&st.db)
            .await?;
        let by_id: HashMap<i64, LabelVariant> = rows.into_iter().map(|r| (r.variant_id, r)).collect();
        for (vid, n) in wanted {
            let r = by_id.get(&vid).ok_or(AppError::NotFound)?;
            list.push((r.clone(), n));
        }
    }
    let total: i64 = list.iter().map(|x| x.1).sum();
    if total == 0 {
        return Err(bad(ctx.t("Enter how many labels to print for at least one variant, or pick a category with items.")));
    }
    if total > MAX_LABELS {
        return Err(bad(ctx.tf("Print at most {} labels at a time.", &[&MAX_LABELS])));
    }
    Ok(labels_document(&ctx, layout, &list, &fields, store.map(|s| s.1.as_str())))
}

fn label_markup(ctx: &Ctx, v: &LabelVariant, fields: &HashSet<&str>, store: Option<&str>) -> Markup {
    let code = if v.barcode.trim().is_empty() { v.sku.trim() } else { v.barcode.trim() };
    let variant = variant_label(&v.opt1, &v.opt2, &v.opt3);
    let sku = fields.contains("sku") && !v.sku.is_empty();
    let price = if fields.contains("price") { v.price } else { None };
    let store = if fields.contains("store") { store } else { None };
    html! {
        div.label {
            @if fields.contains("name") { div.nm { (v.name) } }
            @if fields.contains("variant") && !variant.is_empty() { div.vr { (variant) } }
            @if let Some(p) = price { div.pr { (ctx.money(p)) } }
            div.bc {
                @match barcode_svg(code) {
                    Some(svg) => { div.bars { (svg) } div.code { (code) } }
                    None => { div.code { @if code.is_empty() { (ctx.t("No barcode")) } @else { (code) " · " (ctx.t("can't be printed as Code 128")) } } }
                }
            }
            @if sku || store.is_some() {
                div.ft {
                    span { @if sku { (v.sku) } }
                    @if let Some(s) = store { span.st { (s) } }
                }
            }
        }
    }
}

fn label_css(l: &Layout) -> String {
    let page = match l.sheet {
        Some(_) => "A4".to_string(),
        None => format!("{}mm {}mm", l.w, l.h),
    };
    let cols = l.sheet.map(|s| s.0).unwrap_or(1);
    let pad = if l.sheet.is_some() { 3.0 } else { 1.5 };
    format!(
        "@page{{size:{page};margin:0}}\
*{{box-sizing:border-box}}\
body{{margin:0;font-family:system-ui,-apple-system,'Segoe UI',Roboto,sans-serif;color:#000;background:#e9ebef}}\
.bar{{display:flex;gap:10px;align-items:center;flex-wrap:wrap;padding:12px 16px;background:#fff;border-bottom:1px solid #ccc;position:sticky;top:0;z-index:1}}\
.bar button,.bar a{{font:inherit;padding:8px 14px;border-radius:8px;border:1px solid #bbb;background:#fff;color:#000;text-decoration:none;cursor:pointer}}\
.bar button{{background:#ff7518;border-color:#ff7518;color:#1d1300;font-weight:600}}\
.pages{{padding:16px;display:flex;flex-direction:column;align-items:center;gap:12px}}\
.label{{width:{w}mm;height:{h}mm;padding:{pad}mm;overflow:hidden;background:#fff;display:flex;flex-direction:column;font-size:{font}pt;line-height:1.15}}\
.nm{{font-weight:700;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}}\
.vr,.st{{white-space:nowrap;overflow:hidden;text-overflow:ellipsis}}\
.bc{{flex:1;min-height:0;display:flex;flex-direction:column;justify-content:center;margin:.4mm 0}}\
.bars{{flex:1;min-height:3mm}}\
.bars svg{{display:block;width:100%;height:100%}}\
.code{{text-align:center;font-family:ui-monospace,Menlo,Consolas,monospace;font-size:.85em;white-space:nowrap;overflow:hidden}}\
.ft{{display:flex;justify-content:space-between;align-items:baseline;gap:1mm;white-space:nowrap;font-size:.9em}}\
.ft .st{{min-width:0}}\
.pr{{font-weight:800;font-size:{price}em;line-height:1;margin-top:.3mm;white-space:nowrap;letter-spacing:-.01em}}\
.sheet{{width:210mm;height:297mm;padding:.5mm 0;display:grid;grid-template-columns:repeat({cols},{w}mm);grid-auto-rows:{h}mm;align-content:start;background:#fff}}\
@media screen{{.roll .label{{outline:1px dashed #999}}.sheet{{box-shadow:0 1px 4px rgba(0,0,0,.25)}}.sheet .label{{outline:1px dashed #ddd}}}}\
@media print{{body{{background:#fff}}.bar{{display:none}}.pages{{padding:0;display:block}}\
.roll .label:not(:last-child),.sheet:not(:last-child){{break-after:page}}.sheet{{box-shadow:none}}}}",
        w = l.w,
        h = l.h,
        font = l.font,
        price = l.price,
    )
}

/// The printable page: a standalone document sized for the label stock.
fn labels_document(ctx: &Ctx, layout: &Layout, list: &[(LabelVariant, i64)], fields: &HashSet<&str>, store: Option<&str>) -> Html<String> {
    let mut labels: Vec<Markup> = Vec::new();
    for (v, n) in list {
        let one = label_markup(ctx, v, fields, store);
        for _ in 0..*n {
            labels.push(one.clone());
        }
    }
    let body = match layout.sheet {
        None => html! { div.pages.roll { @for l in &labels { (l) } } },
        Some((cols, rows)) => {
            let per = (cols * rows) as usize;
            html! { div.pages { @for page in labels.chunks(per) { div.sheet { @for l in page { (l) } } } } }
        }
    };
    Html(
        html! {
            (DOCTYPE)
            html lang=(ctx.lang()) {
                head {
                    meta charset="utf-8";
                    meta name="viewport" content="width=device-width, initial-scale=1";
                    title { (ctx.t("Barcode labels")) " · Sini Mart" }
                    style { (PreEscaped(label_css(layout))) }
                }
                body {
                    div.bar {
                        button type="button" onclick="window.print()" { (ctx.t("Print")) }
                        a href="/items/labels" { (ctx.t("Back to labels")) }
                        span { (ctx.tf("{} labels", &[&labels.len()])) " · " (ctx.t(layout.label)) }
                    }
                    (body)
                }
            }
        }
        .into_string(),
    )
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
    Ok(ui::page(&ctx, ctx.t("Categories"), "/items/categories", html! {
        div.toolbar { span.spacer {} a.btn.primary href="/items/categories/new" { (ctx.t("+ Add category")) } }
        @if rows.is_empty() { (ui::empty(ctx.t("No categories yet. Group items to find them faster at the POS."), Some((ctx.t("Add category"), "/items/categories/new")))) }
        @else { div.table-wrap { table.data {
            thead { tr { th { (ctx.t("Name")) } th.num { (ctx.t("Items")) } } }
            tbody { @for c in &rows { tr {
                td { (color_swatch(&c.color)) a href=(format!("/items/categories/{}", c.id)) { (c.name) } }
                td.num { a href=(format!("/items?category={}", c.id)) { (c.items) } }
            } } }
        } } }
    }))
}

fn cat_form(ctx: &Ctx, c: Option<&Category>) -> Html<String> {
    let title = if c.is_some() { ctx.t("Edit category") } else { ctx.t("New category") };
    let action = c.map(|c| format!("/items/categories/{}", c.id)).unwrap_or("/items/categories/new".into());
    ui::page(ctx, title, "/items/categories", html! {
        form.stack method="post" action=(action) {
            label.field { span { (ctx.t("Name")) } input name="name" value=(c.map(|c| c.name.as_str()).unwrap_or("")) required autofocus; }
            div.field { span.muted { (ctx.t("Colour")) } (color_picker("color", c.map(|c| c.color.as_str()).unwrap_or(COLORS[0]))) }
            div.form-actions { button.btn.primary type="submit" { (ctx.t("Save")) } a.btn href="/items/categories" { (ctx.t("Cancel")) } }
        }
        @if let Some(c) = c { p { (ui::post_button(&format!("/items/categories/{}/delete", c.id), ctx.t("Delete category"), "danger", Some(ctx.t("Delete this category? Its items become uncategorised.")))) } }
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
        return Err(bad(ctx.t("Give the category a name.")));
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
        return Err(bad(ctx.t("Give the category a name.")));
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
    Ok(ui::page(&ctx, ctx.t("Modifiers"), "/items/modifiers", html! {
        div.toolbar { span.spacer {} a.btn.primary href="/items/modifiers/new" { (ctx.t("+ Add modifier")) } }
        @if rows.is_empty() { (ui::empty(ctx.t("No modifiers yet. Modifiers are add-ons like gift wrapping or an extended warranty."), Some((ctx.t("Add modifier"), "/items/modifiers/new")))) }
        @else { div.table-wrap { table.data {
            thead { tr { th { (ctx.t("Name")) } th { (ctx.t("Options")) } th.num { (ctx.t("Items")) } } }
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
        td { input name="opt_name" value=(o.map(|o| o.1.as_str()).unwrap_or("")) placeholder=(ctx.t("e.g. Large")); }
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
    let title = if m.is_some() { ctx.t("Edit modifier") } else { ctx.t("New modifier") };
    let action = m.map(|m| format!("/items/modifiers/{}", m.id)).unwrap_or("/items/modifiers/new".into());
    Ok(ui::page(ctx, title, "/items/modifiers", html! {
        form.stack method="post" action=(action) {
            div.grid2 {
                label.field { span { (ctx.t("Name")) } input name="name" value=(m.map(|m| m.name.as_str()).unwrap_or("")) required autofocus; }
                label.field { span { (ctx.t("Order")) } input type="number" name="sort" value=(m.map(|m| m.sort).unwrap_or(0)); }
            }
            div.card data-line-editor {
                h2 { (ctx.t("Options")) }
                div.table-wrap { table.data data-lines {
                    thead { tr { th { (ctx.t("Option")) } th { (ctx.t("Price")) } th {} } }
                    tbody {
                        @for o in &opts { (option_row(ctx, Some(o))) }
                        @if opts.is_empty() { (option_row(ctx, None)) }
                    }
                } }
                template data-line-template { (option_row(ctx, None)) }
                p { button.btn type="button" data-add-line { (ctx.t("+ Add option")) } }
            }
            div.card {
                h2 { (ctx.t("Available for items")) }
                @if items.is_empty() { p.muted { (ctx.t("No items yet.")) } }
                div.grid3 { @for (id, name, on) in &items { label.check { input type="checkbox" name="item_ids" value=(id) checked[*on]; (name) } } }
            }
            div.form-actions { button.btn.primary type="submit" { (ctx.t("Save")) } a.btn href="/items/modifiers" { (ctx.t("Cancel")) } }
        }
        @if let Some(m) = m { p { (ui::post_button(&format!("/items/modifiers/{}/delete", m.id), ctx.t("Delete modifier"), "danger", Some(ctx.t("Delete this modifier?")))) } }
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
        return Err(bad(ctx.t("Give the modifier a name.")));
    }
    let mut opts = Vec::new();
    for (i, n) in f.opt_name.iter().enumerate() {
        if n.trim().is_empty() {
            continue;
        }
        let price = parse_price(ctx, f.opt_price.get(i).map(|s| s.as_str()).unwrap_or(""), ctx.t("Option price"))?.unwrap_or(0);
        opts.push((n.trim().to_string(), price));
    }
    if opts.is_empty() {
        return Err(bad(ctx.t("Add at least one option.")));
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
    Ok(ui::page(&ctx, ctx.t("Discounts"), "/items/discounts", html! {
        div.toolbar { span.spacer {} a.btn.primary href="/items/discounts/new" { (ctx.t("+ Add discount")) } }
        @if rows.is_empty() { (ui::empty(ctx.t("No discounts yet."), Some((ctx.t("Add discount"), "/items/discounts/new")))) }
        @else { div.table-wrap { table.data {
            thead { tr { th { (ctx.t("Name")) } th.num { (ctx.t("Value")) } th { (ctx.t("Access")) } } }
            tbody { @for d in &rows { tr {
                td { a href=(format!("/items/discounts/{}", d.id)) { (d.name) } }
                td.num { (disc_value(&ctx, d)) }
                td { @if d.restricted { span.badge.warn { (ctx.t("Restricted")) } } @else { span.badge { (ctx.t("All cashiers")) } } }
            } } }
        } } }
    }))
}

fn disc_form(ctx: &Ctx, d: Option<&Discount>) -> Html<String> {
    let title = if d.is_some() { ctx.t("Edit discount") } else { ctx.t("New discount") };
    let action = d.map(|d| format!("/items/discounts/{}", d.id)).unwrap_or("/items/discounts/new".into());
    let value = d.map(|d| if d.kind == "percent" { money::fmt_pct(d.value) } else { ctx.amount(d.value.round() as i64) }).unwrap_or_default();
    ui::page(ctx, title, "/items/discounts", html! {
        form.stack method="post" action=(action) {
            div.grid3 {
                label.field { span { (ctx.t("Name")) } input name="name" value=(d.map(|d| d.name.as_str()).unwrap_or("")) required autofocus; }
                label.field { span { (ctx.t("Type")) } select name="kind" {
                    option value="percent" selected[d.map(|d| d.kind == "percent").unwrap_or(true)] { (ctx.t("Percentage")) }
                    option value="amount" selected[d.map(|d| d.kind == "amount").unwrap_or(false)] { (ctx.t("Amount")) }
                } }
                label.field { span { (ctx.t("Value")) } input name="value" inputmode="decimal" value=(value) required; }
            }
            label.check { input type="checkbox" name="restricted" checked[d.map(|d| d.restricted).unwrap_or(false)];
                (ctx.t("Restricted: only employees allowed to apply discounts can use it")) }
            p.muted { (ctx.t("Discounts apply to the whole ticket, spread over its items by price.")) }
            div.form-actions { button.btn.primary type="submit" { (ctx.t("Save")) } a.btn href="/items/discounts" { (ctx.t("Cancel")) } }
        }
        @if let Some(d) = d { p { (ui::post_button(&format!("/items/discounts/{}/delete", d.id), ctx.t("Delete discount"), "danger", Some(ctx.t("Delete this discount?")))) } }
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
        return Err(bad(ctx.t("Give the discount a name.")));
    }
    if f.kind == "amount" {
        let v = ctx.parse_money(&f.value).filter(|v| *v > 0).ok_or_else(|| bad(ctx.t("Enter an amount above zero.")))?;
        Ok((f.name.trim().into(), "amount", v as f64))
    } else {
        let v = money::parse_qty(&f.value).filter(|v| *v > 0.0 && *v <= 100.0).ok_or_else(|| bad(ctx.t("Enter a percentage between 0 and 100.")))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn en(s: &'static str, a: &[&dyn Display]) -> String {
        crate::i18n::trf("en", s, a)
    }

    fn bits(m: &[bool]) -> String {
        m.iter().map(|b| if *b { '1' } else { '0' }).collect()
    }

    #[test]
    fn code128_table_is_consistent() {
        let mut seen = HashSet::new();
        for (v, p) in CODE128.iter().enumerate() {
            let w: Vec<u32> = p.bytes().map(|b| (b - b'0') as u32).collect();
            assert!(w.iter().all(|x| (1..=4).contains(x)), "value {v}: widths 1-4");
            let bars: u32 = w.iter().step_by(2).sum();
            if v == 106 {
                assert_eq!(w.iter().sum::<u32>(), 13, "stop is 13 modules");
            } else {
                assert_eq!(w.len(), 6, "value {v}: 6 elements");
                assert_eq!(w.iter().sum::<u32>(), 11, "value {v}: 11 modules");
                assert_eq!(bars % 2, 0, "value {v}: bar modules are even");
            }
            assert!(seen.insert(*p), "value {v}: duplicate pattern");
        }
    }

    #[test]
    fn code128b_values_and_checksum() {
        // Worked example: 104 + 48·1 + 42·2 + 42·3 + 17·4 + 18·5 + 19·6 + 35·7 = 879; 879 mod 103 = 55
        assert_eq!(code128b("PJJ123C").unwrap(), vec![104, 48, 42, 42, 17, 18, 19, 35, 55, 106]);
        assert_eq!(code128b("A").unwrap(), vec![104, 33, (104 + 33) % 103, 106]);
        assert!(code128b("").is_none());
        assert!(code128b("café").is_none());
        assert!(code128b("tab\there").is_none());
    }

    #[test]
    fn code128_modules_have_known_start_and_stop() {
        let m = code128_modules(&code128b("Sini Mart 123").unwrap());
        let s = bits(&m);
        assert!(s.starts_with("11010010000"), "start B");
        assert!(s.ends_with("1100011101011"), "stop");
        assert_eq!(m.len(), 11 * (13 + 3) + 2);
        assert_eq!(bits(&code128_modules(&[0])), "11011001100");
        assert_eq!(bits(&code128_modules(&[33])), "10100011000"); // "A"
    }

    #[test]
    fn barcode_svg_draws_every_bar() {
        let svg = barcode_svg("10001").unwrap().into_string();
        assert!(svg.starts_with("<svg"));
        assert!(svg.contains("viewBox=\"0 0 "));
        let bars = code128_modules(&code128b("10001").unwrap()).windows(2).filter(|w| !w[0] && w[1]).count() + 1;
        assert_eq!(svg.matches('M').count(), bars);
        assert!(barcode_svg("").is_none());
    }

    #[test]
    fn image_magic_bytes() {
        assert_eq!(image_type(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]), Some("image/jpeg"));
        assert_eq!(image_type(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"), Some("image/png"));
        assert_eq!(image_type(b"RIFF\x24\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(image_type(b"GIF89a......"), None);
        assert_eq!(image_type(b"hello, world"), None);
    }

    #[test]
    fn csv_records_handle_quotes() {
        let r = csv_records("\u{feff}a,\"b, c\",\"say \"\"hi\"\"\"\r\n\"multi\nline\",x\n").unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].fields, vec!["a", "b, c", "say \"hi\""]);
        assert_eq!(r[1], Record { line: 2, fields: vec!["multi\nline".into(), "x".into()] });
        assert_eq!(csv_records("a,\"b\n"), Err(1));
    }

    const SAMPLE: &str = "Item ID,Name,Category,Sold by,Option 1,Value 1,Option 2,Value 2,SKU,Barcode,Price,Cost,Track stock,In stock\n\
        ,Kopi O,Drinks,each,,,,,K-1,955000001,RM3.50,1.00,Y,24\n\
        ,Tee,Clothes,,Size,S,Colour,Red,T-S,,25,10,N,\n\
        ,tee,Clothes,,size,M,colour,Red,,,25,10,N,\n\
        ,Broken,,,,,,,,,abc,,,\n\
        ,Tee,Clothes,,Size,m,Colour,red,,,25,10,N,\n\
        ,Kopi O,Drinks,,,,,,,,3.50,,Y,\n\
        ,Gula,,weight,,,,,K-1,,variable,,Y,5\n";

    #[test]
    fn parse_reads_columns_and_reports_bad_rows() {
        let p = parse_item_csv(SAMPLE, 2, "RM", &en).unwrap();
        assert!(p.cols.price && p.cols.in_stock && p.cols.category && p.cols.barcode && p.cols.sold_by);
        assert_eq!(p.rows.len(), 5);
        let kopi = &p.rows[0];
        assert_eq!((kopi.line, kopi.name.as_str(), kopi.price, kopi.cost, kopi.track, kopi.in_stock), (2, "Kopi O", Some(350), 100, Some(true), Some(24.0)));
        assert_eq!(kopi.barcode, "955000001");
        assert_eq!(p.rows[1].opt_names, ["Size".to_string(), "Colour".into(), String::new()]);
        assert_eq!(p.rows[1].variant(), "S / Red");
        // line 5: bad price; line 8: SKU K-1 repeats line 2
        assert_eq!(p.errors.len(), 2);
        assert_eq!(p.errors[0].0, 5);
        assert!(p.errors[0].1.contains("abc"));
        assert_eq!(p.errors[1], (8, "SKU K-1 is already on line 2.".to_string()));
    }

    #[test]
    fn parse_rejects_bad_option_layout_and_values() {
        let t = "Name,Option 1,Value 1,Option 2,Value 2,Sold by,Track stock,In stock\n\
                 A,,x,,,,,\n\
                 B,Size,,,,,,\n\
                 C,,,Size,L,,,\n\
                 D,Size,L,size,M,,,\n\
                 E,,,,,kilo,,\n\
                 F,,,,,,maybe,\n\
                 G,,,,,,Y,lots\n\
                 H,,,,,,,,extra\n\
                 ,,,,,,,\n\
                 I,,,,,,,\n";
        let p = parse_item_csv(t, 2, "", &en).unwrap();
        let lines: Vec<usize> = p.errors.iter().map(|e| e.0).collect();
        assert_eq!(lines, vec![2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(p.rows.len(), 1);
        assert_eq!(p.rows[0].line, 11);
        assert!(parse_item_csv("", 2, "", &en).is_err());
        assert!(parse_item_csv("SKU,Price\nX,1\n", 2, "", &en).unwrap_err().contains("Name column"));
    }

    #[test]
    fn plan_groups_rows_into_new_items() {
        let p = parse_item_csv(SAMPLE, 2, "RM", &en).unwrap();
        let plan = plan_import(&p, &Existing::default(), &en);
        // Kopi O (line 2), Tee with S and M (lines 3, 4); line 6 repeats Tee M; line 7 repeats Kopi O without options
        assert_eq!(plan.groups.len(), 2);
        assert_eq!(plan.groups[0], vec![0]);
        assert_eq!(plan.groups[1], vec![1, 2]);
        let err_lines: Vec<usize> = plan.errors.iter().map(|e| e.0).collect();
        assert_eq!(err_lines, vec![5, 6, 7, 8]);
        assert!(plan.errors[1].1.contains("already on line 4"));
        assert!(plan.errors[2].1.contains("without options is already on line 2"));
        assert_eq!(plan.acts.len(), 3);
        assert_eq!(plan.new_categories, vec!["Drinks".to_string(), "Clothes".to_string()]);
    }

    #[test]
    fn plan_matches_existing_sku_and_item() {
        let p = parse_item_csv(SAMPLE, 2, "RM", &en).unwrap();
        let mut ex = Existing::default();
        ex.skus.insert("K-1".into(), (11, 1, false));
        ex.items.insert(
            2,
            ExItem {
                name: "TEE".into(),
                opt_names: ["size".into(), "colour".into(), String::new()],
                combos: HashSet::from([["s".to_string(), "red".into(), String::new()]]),
            },
        );
        ex.categories.insert("drinks".into());
        let plan = plan_import(&p, &ex, &en);
        assert_eq!(plan.acts[0], (0, Act::Update { variant_id: 11, item_id: 1 }));
        assert_eq!(plan.item_rows, vec![(1, 0)]);
        // Tee S already exists on item 2; Tee M is added to it; the second Tee M is a duplicate
        assert_eq!(plan.acts[1], (2, Act::AddVariant { item_id: 2 }));
        assert!(plan.errors.iter().any(|e| e.0 == 3 && e.1.contains("already has the variant S / Red")));
        assert!(plan.errors.iter().any(|e| e.0 == 6));
        // Kopi O without SKU on line 7 is not the existing variant: it becomes a new item
        assert_eq!(plan.groups.len(), 1);
        assert_eq!(plan.new_categories, Vec::<String>::new());
        let mut gone = Existing::default();
        gone.skus.insert("K-1".into(), (11, 1, true));
        let plan = plan_import(&p, &gone, &en);
        assert!(plan.errors.iter().any(|e| e.0 == 2 && e.1.contains("deleted item")));
    }
}

/// Malay translations for this module (see src/i18n.rs).
pub const MS: crate::i18n::Dict = &[
    // item list
    ("Item list", "Senarai item"),
    ("Search name, SKU, barcode", "Cari nama, SKU, kod bar"),
    ("All categories", "Semua kategori"),
    ("All stock", "Semua stok"),
    ("Low stock", "Stok rendah"),
    ("Out of stock", "Kehabisan stok"),
    ("Import", "Import"),
    ("Print labels", "Cetak label"),
    ("+ Add item", "+ Tambah item"),
    ("No items yet. Add what you sell, with prices, variants and stock, or import a CSV file.", "Belum ada item. Tambah barang yang anda jual berserta harga, varian dan stok, atau import fail CSV."),
    ("Add item", "Tambah item"),
    ("No items match these filters.", "Tiada item yang sepadan dengan tapisan ini."),
    ("Margin", "Margin"),
    ("In stock", "Dalam stok"),
    ("{} variants", "{} varian"),
    ("Bundle", "Pakej"),
    ("SKU", "SKU"),
    ("Low", "Rendah"),
    ("Variable", "Berubah-ubah"),
    // item editor
    ("e.g. Red", "cth. Merah"),
    ("Auto", "Auto"),
    ("Pick an item…", "Pilih item…"),
    ("Edit item", "Sunting item"),
    ("New item", "Item baharu"),
    ("Stores and stock", "Kedai dan stok"),
    ("Item history", "Sejarah item"),
    ("No category", "Tiada kategori"),
    ("Description", "Keterangan"),
    ("Sold by", "Dijual mengikut"),
    ("Each", "Unit"),
    ("Weight / volume", "Berat / isi padu"),
    ("Default supplier", "Pembekal lalai"),
    ("None", "Tiada"),
    ("POS tile", "Petak POS"),
    ("Colour", "Warna"),
    ("Shape", "Bentuk"),
    ("Square", "Segi empat sama"),
    ("Circle", "Bulatan"),
    ("Hexagon", "Heksagon"),
    ("Octagon", "Oktagon"),
    ("Show on the tile", "Papar pada petak"),
    ("Colour and shape", "Warna dan bentuk"),
    ("Image", "Gambar"),
    ("Save the item first, then upload an image.", "Simpan item dahulu, kemudian muat naik gambar."),
    ("Upload an image below to use it on the tile.", "Muat naik gambar di bawah untuk digunakan pada petak."),
    ("Preview", "Pratonton"),
    ("Price and inventory", "Harga dan inventori"),
    ("This item has variants (like size or colour)", "Item ini ada varian (seperti saiz atau warna)"),
    ("SKU (empty = next number)", "SKU (kosong = nombor seterusnya)"),
    ("Barcode (scan or type)", "Kod bar (imbas atau taip)"),
    ("Price (leave empty to enter at the POS)", "Harga (biarkan kosong untuk dimasukkan di POS)"),
    ("Option 1 name", "Nama pilihan 1"),
    ("Option 2 name", "Nama pilihan 2"),
    ("Option 3 name", "Nama pilihan 3"),
    ("e.g. Colour", "cth. Warna"),
    ("e.g. Size", "cth. Saiz"),
    ("Option 1", "Pilihan 1"),
    ("Option 2", "Pilihan 2"),
    ("Option 3", "Pilihan 3"),
    ("Barcode", "Kod bar"),
    ("+ Add variant", "+ Tambah varian"),
    ("Track stock", "Jejak stok"),
    ("Set per-store prices and stock levels on the Stores and stock page.", "Tetapkan harga dan paras stok bagi setiap kedai di halaman Kedai dan stok."),
    ("Bundle / made from other items", "Pakej / dibuat daripada item lain"),
    ("When a bundle is sold, its components leave stock, so ticking Bundle unticks Track stock. Bundles can't have variants. To keep stock of ready-made bundles, tick Track stock and make them with Productions in Inventory.", "Apabila pakej dijual, komponennya ditolak daripada stok, jadi menanda Pakej akan membuang tanda Jejak stok. Pakej tidak boleh ada varian. Untuk menyimpan stok pakej siap, tandakan Jejak stok dan hasilkannya melalui Pengeluaran dalam Inventori."),
    ("Component", "Komponen"),
    ("+ Add component", "+ Tambah komponen"),
    ("Taxes", "Cukai"),
    ("No taxes.", "Tiada cukai."),
    ("Add a tax", "Tambah cukai"),
    ("Modifiers", "Pengubah suai"),
    ("No modifiers.", "Tiada pengubah suai."),
    ("Add a modifier", "Tambah pengubah suai"),
    ("Save item", "Simpan item"),
    ("Tile image", "Gambar petak"),
    ("Remove image", "Buang gambar"),
    ("Remove this image from the item?", "Buang gambar ini daripada item?"),
    ("Image file", "Fail gambar"),
    ("JPEG, PNG or WebP, up to 1 MB. Uploading an image shows it on the POS tile. Save other changes to the item first.", "JPEG, PNG atau WebP, sehingga 1 MB. Gambar yang dimuat naik dipaparkan pada petak POS. Simpan perubahan lain pada item dahulu."),
    ("Upload image", "Muat naik gambar"),
    ("Delete item", "Padam item"),
    ("Delete this item? Its sales history stays in reports.", "Padam item ini? Sejarah jualannya kekal dalam laporan."),
    ("{} must be an amount like 12.50.", "{} mesti jumlah seperti 12.50."),
    ("Name the first option (for example Size) or untick \"This item has variants\".", "Namakan pilihan pertama (contohnya Saiz) atau buang tanda \"Item ini ada varian\"."),
    ("Variant price", "Harga varian"),
    ("Variant cost", "Kos varian"),
    ("Add at least one variant with an option value.", "Tambah sekurang-kurangnya satu varian dengan nilai pilihan."),
    ("Two variants have the same options ({}).", "Dua varian mempunyai pilihan yang sama ({})."),
    ("Give the item a name.", "Berikan nama kepada item."),
    ("Bundles can't have variants.", "Pakej tidak boleh ada varian."),
    ("SKU {} is already used by another item.", "SKU {} sudah digunakan oleh item lain."),
    ("A removed variant has sales or stock history, so it can't be deleted. Keep it in the list.", "Varian yang dibuang mempunyai sejarah jualan atau stok, jadi ia tidak boleh dipadam. Kekalkannya dalam senarai."),
    ("Each component needs a quantity above zero.", "Setiap komponen memerlukan kuantiti lebih daripada sifar."),
    ("A bundle needs at least one component.", "Pakej memerlukan sekurang-kurangnya satu komponen."),
    ("This item is part of a bundle. Remove it from the bundle first.", "Item ini sebahagian daripada pakej. Buangnya daripada pakej itu dahulu."),
    // tile image upload
    ("The upload couldn't be read. Try again.", "Fail yang dimuat naik tidak dapat dibaca. Cuba lagi."),
    ("The image is larger than 1 MB. Make it smaller and try again.", "Gambar melebihi 1 MB. Kecilkan saiznya dan cuba lagi."),
    ("Choose an image file to upload.", "Pilih fail gambar untuk dimuat naik."),
    ("Only JPEG, PNG and WebP images can be uploaded.", "Hanya gambar JPEG, PNG dan WebP boleh dimuat naik."),
    // stores and stock
    ("{}: stores and stock", "{}: kedai dan stok"),
    ("← Back to item", "← Kembali ke item"),
    ("This item doesn't track stock. Turn on \"Track stock\" on the item to manage stock levels.", "Item ini tidak menjejak stok. Hidupkan \"Jejak stok\" pada item untuk mengurus paras stok."),
    ("Changing \"In stock\" here records a stock edit in Inventory history. For deliveries, use purchase orders or stock adjustments.", "Menukar \"Dalam stok\" di sini merekodkan suntingan stok dalam Sejarah inventori. Untuk barang yang diterima, gunakan pesanan belian atau pelarasan stok."),
    ("Variant", "Varian"),
    ("Available", "Tersedia"),
    ("Store price", "Harga kedai"),
    ("Low stock at", "Stok rendah pada"),
    ("Optimal stock", "Stok optimum"),
    ("Leave the store price empty to use the item's price.", "Biarkan harga kedai kosong untuk menggunakan harga item."),
    ("\"{}\" isn't a number.", "\"{}\" bukan nombor."),
    // item history
    ("{}: item history", "{}: sejarah item"),
    ("Back to item", "Kembali ke item"),
    ("This item doesn't track stock now. Earlier stock changes are still listed.", "Item ini tidak menjejak stok sekarang. Perubahan stok sebelum ini masih disenaraikan."),
    ("No stock changes for this item yet.", "Belum ada perubahan stok untuk item ini."),
    ("Reason", "Sebab"),
    ("Stock change", "Perubahan stok"),
    ("Stock after", "Stok selepas"),
    ("Sale", "Jualan"),
    ("Refund", "Bayaran balik"),
    ("Received", "Diterima"),
    ("Transfer out", "Pindahan keluar"),
    ("Transfer in", "Pindahan masuk"),
    ("Loss", "Kehilangan"),
    ("Damage", "Kerosakan"),
    ("Inventory count", "Kiraan inventori"),
    ("Production", "Pengeluaran"),
    ("Disassembly", "Leraian"),
    ("Item edit", "Suntingan item"),
    ("Other", "Lain-lain"),
    // CSV import
    ("Import items", "Import item"),
    ("Import items: preview", "Import item: pratonton"),
    ("Line {} opens a quoted value that is never closed.", "Baris {} membuka nilai bertanda petik yang tidak pernah ditutup."),
    ("The CSV is empty. Add the header line and at least one item.", "CSV ini kosong. Tambah baris tajuk dan sekurang-kurangnya satu item."),
    ("Line {}: the first line must be the header naming the columns, with at least a Name column.", "Baris {}: baris pertama mesti baris tajuk yang menamakan lajur, sekurang-kurangnya lajur Name."),
    ("Import at most {} rows at a time.", "Import paling banyak {} baris pada satu masa."),
    ("The file is too large. Import at most 5,000 rows at a time.", "Fail terlalu besar. Import paling banyak 5,000 baris pada satu masa."),
    ("SKU {} is already on line {}.", "SKU {} sudah ada pada baris {}."),
    ("It has {} values but the header has {} columns. Put quotes around values that contain commas.", "Baris ini ada {} nilai tetapi tajuk ada {} lajur. Letakkan tanda petik pada nilai yang mengandungi koma."),
    ("The name is missing.", "Nama tiada."),
    ("The name is longer than 200 characters.", "Nama melebihi 200 aksara."),
    ("Value {} is filled in but Option {} has no name.", "Value {} diisi tetapi Option {} tiada nama."),
    ("Option {} ({}) has no value.", "Option {} ({}) tiada nilai."),
    ("Option {} is filled in but Option {} is empty.", "Option {} diisi tetapi Option {} kosong."),
    ("Two options have the same name ({}).", "Dua pilihan mempunyai nama yang sama ({})."),
    ("Sold by must be \"each\" or \"weight\", not \"{}\".", "Sold by mesti \"each\" atau \"weight\", bukan \"{}\"."),
    ("Price \"{}\" isn't an amount. Use a number like 12.50, or \"variable\".", "Harga \"{}\" bukan jumlah. Gunakan nombor seperti 12.50, atau \"variable\"."),
    ("Cost \"{}\" isn't an amount.", "Kos \"{}\" bukan jumlah."),
    ("Track stock must be Y or N, not \"{}\".", "Track stock mesti Y atau N, bukan \"{}\"."),
    ("In stock \"{}\" isn't a number.", "In stock \"{}\" bukan nombor."),
    ("SKU {} belongs to a deleted item. Change the SKU to import this row as a new item.", "SKU {} milik item yang telah dipadam. Tukar SKU untuk mengimport baris ini sebagai item baharu."),
    ("{} already has the variant {}.", "{} sudah mempunyai varian {}."),
    ("{} without options is already on line {}. Give the rows option values or different names.", "{} tanpa pilihan sudah ada pada baris {}. Berikan nilai pilihan atau nama yang berbeza kepada baris-baris itu."),
    ("The variant {} of {} is already on line {}.", "Varian {} bagi {} sudah ada pada baris {}."),
    ("That file isn't a CSV file. Save the sheet as CSV and try again.", "Fail itu bukan fail CSV. Simpan hamparan sebagai CSV dan cuba lagi."),
    ("Import finished: {} new items, {} new variants, {} variants updated, {} stock levels set.", "Import selesai: {} item baharu, {} varian baharu, {} varian dikemas kini, {} paras stok ditetapkan."),
    ("{} rows with errors were skipped.", "{} baris yang ada ralat telah dilangkau."),
    ("Go to the item list", "Pergi ke senarai item"),
    ("Upload a CSV file or paste CSV text. Use the same columns as the item export:", "Muat naik fail CSV atau tampal teks CSV. Gunakan lajur yang sama seperti eksport item:"),
    ("Only Name is required. Columns you leave out keep their current values.", "Hanya Name yang wajib. Lajur yang tidak disertakan mengekalkan nilai sedia ada."),
    ("A row whose SKU matches an existing variant updates it: item name, category, sold by, track stock, barcode, price, cost and stock. Option names and values aren't changed.", "Baris yang SKUnya sepadan dengan varian sedia ada akan mengemas kini varian itu: nama item, kategori, cara jualan, jejak stok, kod bar, harga, kos dan stok. Nama dan nilai pilihan tidak diubah."),
    ("Other rows create items. Rows with the same Name and option names become one item with variants. A row with the same name and options as an existing item adds a variant to it.", "Baris lain mencipta item baharu. Baris dengan Name dan nama pilihan yang sama menjadi satu item dengan beberapa varian. Baris dengan nama dan pilihan yang sama seperti item sedia ada menambah varian pada item itu."),
    ("Price \"variable\" or empty means the price is entered at the POS. Track stock is Y or N; new items track stock when it's empty. Missing categories are created. Item ID is ignored.", "Price \"variable\" atau kosong bermaksud harga dimasukkan di POS. Track stock ialah Y atau N; item baharu menjejak stok jika ia kosong. Kategori yang belum ada akan dicipta. Item ID diabaikan."),
    ("In stock sets the stock level in the store you pick below, for items that track stock.", "In stock menetapkan paras stok di kedai yang anda pilih di bawah, bagi item yang menjejak stok."),
    ("Download your current items as CSV", "Muat turun item sedia ada sebagai CSV"),
    ("CSV file", "Fail CSV"),
    ("Or paste CSV text", "Atau tampal teks CSV"),
    ("Store for In stock", "Kedai untuk In stock"),
    ("Preview import", "Pratonton import"),
    ("Pick the store for In stock.", "Pilih kedai untuk In stock."),
    ("Choose a CSV file or paste CSV text.", "Pilih fail CSV atau tampal teks CSV."),
    ("Update", "Kemas kini"),
    ("New variant", "Varian baharu"),
    ("New items", "Item baharu"),
    ("New variants", "Varian baharu"),
    ("Variants to update", "Varian untuk dikemas kini"),
    ("Rows with errors", "Baris dengan ralat"),
    ("New categories to create: {}", "Kategori baharu yang akan dicipta: {}"),
    ("In stock values are set in {} for items that track stock.", "Nilai In stock ditetapkan di {} bagi item yang menjejak stok."),
    ("Errors", "Ralat"),
    ("These rows are skipped. Fix them in the file and import it again.", "Baris ini akan dilangkau. Betulkan dalam fail dan import semula."),
    ("Line", "Baris"),
    ("Problem", "Masalah"),
    ("Nothing to import.", "Tiada apa-apa untuk diimport."),
    ("Rows to import", "Baris untuk diimport"),
    ("Action", "Tindakan"),
    ("Confirm import of {} rows", "Sahkan import {} baris"),
    ("Some SKUs changed while importing. Preview the file again.", "Sesetengah SKU berubah semasa import. Pratonton fail sekali lagi."),
    // barcode labels
    ("Show all items", "Tunjuk semua item"),
    ("What to print", "Apa yang hendak dicetak"),
    ("The number of labels entered in the list below", "Bilangan label yang dimasukkan dalam senarai di bawah"),
    ("Every item in a category", "Semua item dalam satu kategori"),
    ("Labels per variant", "Label bagi setiap varian"),
    ("Layout", "Susun atur"),
    ("Label size", "Saiz label"),
    ("Shelf labels 38 × 25 mm (label printer)", "Label rak 38 × 25 mm (pencetak label)"),
    ("Shelf labels 50 × 30 mm (label printer)", "Label rak 50 × 30 mm (pencetak label)"),
    ("A4 sheet, 3 × 8 labels (70 × 37 mm)", "Kertas A4, 3 × 8 label (70 × 37 mm)"),
    ("Store for prices", "Kedai untuk harga"),
    ("Print on each label", "Cetak pada setiap label"),
    ("Item name", "Nama item"),
    ("Store name", "Nama kedai"),
    ("The barcode is the variant's barcode, or its SKU when the barcode is empty, printed as Code 128.", "Kod bar varian, atau SKUnya jika kod bar kosong, dicetak sebagai Code 128."),
    ("Labels", "Label"),
    ("Uses SKU", "Guna SKU"),
    ("Showing the first {} variants. Search to narrow the list.", "Menunjukkan {} varian pertama. Gunakan carian untuk mengecilkan senarai."),
    ("Pick a category.", "Pilih kategori."),
    ("Labels per variant must be a whole number from 1 to 100.", "Label bagi setiap varian mesti nombor bulat dari 1 hingga 100."),
    ("\"{}\" isn't a number of labels from 0 to 500.", "\"{}\" bukan bilangan label dari 0 hingga 500."),
    ("Enter how many labels to print for at least one variant, or pick a category with items.", "Masukkan bilangan label untuk sekurang-kurangnya satu varian, atau pilih kategori yang ada item."),
    ("Print at most {} labels at a time.", "Cetak paling banyak {} label pada satu masa."),
    ("No barcode", "Tiada kod bar"),
    ("can't be printed as Code 128", "tidak boleh dicetak sebagai Code 128"),
    ("Barcode labels", "Label kod bar"),
    ("Back to labels", "Kembali ke label"),
    ("{} labels", "{} label"),
    // categories
    ("Categories", "Kategori"),
    ("+ Add category", "+ Tambah kategori"),
    ("No categories yet. Group items to find them faster at the POS.", "Belum ada kategori. Kumpulkan item supaya lebih cepat dicari di POS."),
    ("Add category", "Tambah kategori"),
    ("Edit category", "Sunting kategori"),
    ("New category", "Kategori baharu"),
    ("Delete category", "Padam kategori"),
    ("Delete this category? Its items become uncategorised.", "Padam kategori ini? Itemnya tidak lagi berkategori."),
    ("Give the category a name.", "Berikan nama kepada kategori."),
    // modifiers
    ("+ Add modifier", "+ Tambah pengubah suai"),
    ("No modifiers yet. Modifiers are add-ons like gift wrapping or an extended warranty.", "Belum ada pengubah suai. Pengubah suai ialah tambahan seperti balutan hadiah atau waranti lanjutan."),
    ("Add modifier", "Tambah pengubah suai"),
    ("Options", "Pilihan"),
    ("Option", "Pilihan"),
    ("e.g. Large", "cth. Besar"),
    ("Edit modifier", "Sunting pengubah suai"),
    ("New modifier", "Pengubah suai baharu"),
    ("Order", "Susunan"),
    ("+ Add option", "+ Tambah pilihan"),
    ("Available for items", "Tersedia untuk item"),
    ("No items yet.", "Belum ada item."),
    ("Delete modifier", "Padam pengubah suai"),
    ("Delete this modifier?", "Padam pengubah suai ini?"),
    ("Give the modifier a name.", "Berikan nama kepada pengubah suai."),
    ("Option price", "Harga pilihan"),
    ("Add at least one option.", "Tambah sekurang-kurangnya satu pilihan."),
    // discounts
    ("Discounts", "Diskaun"),
    ("+ Add discount", "+ Tambah diskaun"),
    ("No discounts yet.", "Belum ada diskaun."),
    ("Add discount", "Tambah diskaun"),
    ("Value", "Nilai"),
    ("Access", "Akses"),
    ("Restricted", "Terhad"),
    ("All cashiers", "Semua juruwang"),
    ("Edit discount", "Sunting diskaun"),
    ("New discount", "Diskaun baharu"),
    ("Type", "Jenis"),
    ("Percentage", "Peratusan"),
    ("Amount", "Jumlah"),
    ("Restricted: only employees allowed to apply discounts can use it", "Terhad: hanya pekerja yang dibenarkan memberi diskaun boleh menggunakannya"),
    ("Discounts apply to the whole ticket, spread over its items by price.", "Diskaun dikenakan pada seluruh tiket dan diagihkan kepada item mengikut harga."),
    ("Delete discount", "Padam diskaun"),
    ("Delete this discount?", "Padam diskaun ini?"),
    ("Give the discount a name.", "Berikan nama kepada diskaun."),
    ("Enter an amount above zero.", "Masukkan jumlah lebih daripada sifar."),
    ("Enter a percentage between 0 and 100.", "Masukkan peratusan antara 0 dan 100."),
];
