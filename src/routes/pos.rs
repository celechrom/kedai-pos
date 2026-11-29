//! Browser POS: device picker, the selling screen (static/pos.js) and its JSON endpoints:
//! menu data, quotes, sales, refunds, receipts, open tickets, shifts, time clock and quick customer lookup.
//!
//! The signed-in session opens the POS; each action can carry an employee `pin` so several cashiers can
//! share one device. Without a PIN the signed-in employee is used.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use maud::{html, DOCTYPE};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    auth::Ctx,
    db::variant_label,
    i18n::{self, t, tf},
    money,
    sales::{self, Mode},
    state::AppState,
    timeutil, ui, webhooks,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/pos", get(pos_page))
        .route("/pos/data", get(pos_data))
        .route("/pos/pin", post(pin_check))
        .route("/pos/quote", post(pos_quote))
        .route("/pos/sale", post(pos_sale))
        .route("/pos/receipts", get(pos_receipts))
        .route("/pos/receipts/{id}", get(pos_receipt))
        .route("/pos/receipts/{id}/print", get(pos_print))
        .route("/pos/refund", post(pos_refund))
        .route("/pos/tickets", get(ticket_list).post(ticket_save))
        .route("/pos/tickets/{id}", get(ticket_get))
        .route("/pos/tickets/{id}/delete", post(ticket_delete))
        .route("/pos/shift", get(shift_status))
        .route("/pos/shift/open", post(shift_open))
        .route("/pos/shift/move", post(shift_move))
        .route("/pos/shift/close", post(shift_close))
        .route("/pos/clock", post(clock))
        .route("/pos/customers", get(cust_search).post(cust_create))
        .route("/pos/sync", post(pos_sync))
        .route("/pos/qr/{id}", get(payment_qr))
        .route("/pos-sw.js", get(service_worker))
}

/// The till's offline helper. Served from the site root so it may control /pos.
async fn service_worker() -> Response {
    (
        [
            (axum::http::header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (axum::http::header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("../../static/pos-sw.js"),
    )
        .into_response()
}

/// A payment type's QR image (e.g. the shop's DuitNow QR), for the till.
async fn payment_qr(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    if ctx.require_pos().is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let img: Option<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT q.content_type, q.data FROM payment_qr q JOIN payment_types p ON p.id = q.payment_type_id WHERE q.payment_type_id = ? AND p.business_id = ?",
    )
    .bind(id)
    .bind(ctx.business_id)
    .fetch_optional(&st.db)
    .await
    .ok()
    .flatten();
    match img {
        Some((ct, data)) => ([(axum::http::header::CONTENT_TYPE, ct), (axum::http::header::CACHE_CONTROL, "private, max-age=3600".into())], data).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(Deserialize)]
struct SyncItem {
    #[serde(default)]
    pin: Option<String>,
    #[serde(default)]
    ticket_id: Option<i64>,
    sale: sales::SaleInput,
}

#[derive(Deserialize)]
struct SyncIn {
    device_id: i64,
    sales: Vec<SyncItem>,
}

/// Uploads sales the till took while offline. Each sale is recorded on its own (one failure doesn't block
/// the rest) and is idempotent on its client id, so the till can safely retry.
async fn pos_sync(ctx: Ctx, State(st): State<AppState>, Json(b): Json<SyncIn>) -> PosResult<Json<Value>> {
    ctx.require_pos().map_err(|_| no_pos())?;
    let dev = device(&st, &ctx, b.device_id).await?;
    let mut out = Vec::new();
    for mut item in b.sales.into_iter().take(50) {
        item.sale.store_id = dev.store_id;
        item.sale.device_id = Some(dev.id);
        let uuid = item.sale.client_uuid.clone().unwrap_or_default();
        // the cashier's PIN may have changed since; fall back to the signed-in employee
        let who = match actor(&st, &ctx, item.pin.as_deref(), dev.store_id).await {
            Ok(a) => a.id,
            Err(_) => ctx.employee_id,
        };
        let res = async {
            let mut tx = st.db.begin().await?;
            let r = sales::record_sale(&mut tx, ctx.business_id, who, &item.sale, Mode::Sync).await?;
            if let Some(tid) = item.ticket_id {
                sqlx::query("DELETE FROM open_tickets WHERE id = ? AND business_id = ? AND store_id = ?")
                    .bind(tid)
                    .bind(ctx.business_id)
                    .bind(dev.store_id)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            anyhow::Ok(r)
        }
        .await;
        match res {
            Ok(r) => {
                webhooks::fire(&st, ctx.business_id, "receipts.created", json!({ "receipt_id": r.receipt_id, "number": r.number, "kind": "sale", "total": r.total, "offline": true }));
                out.push(json!({ "client_uuid": uuid, "ok": true, "receipt_id": r.receipt_id, "number": r.number }));
            }
            Err(e) => {
                let msg = sales::rejection(&e).unwrap_or_else(|| {
                    tracing::error!("offline sync failed: {e:#}");
                    t("Something went wrong. Try again.").to_string()
                });
                out.push(json!({ "client_uuid": uuid, "ok": false, "error": msg }));
            }
        }
    }
    Ok(Json(json!({ "results": out })))
}

// ---------------- JSON errors ----------------

struct PosError(StatusCode, String);

impl IntoResponse for PosError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for PosError {
    fn from(e: anyhow::Error) -> Self {
        match sales::rejection(&e) {
            Some(m) => PosError(StatusCode::BAD_REQUEST, m),
            None => {
                tracing::error!("pos error: {e:#}");
                PosError(StatusCode::INTERNAL_SERVER_ERROR, t("Something went wrong. Try again.").into())
            }
        }
    }
}

impl From<sqlx::Error> for PosError {
    fn from(e: sqlx::Error) -> Self {
        PosError::from(anyhow::Error::from(e))
    }
}

fn err(msg: impl Into<String>) -> PosError {
    PosError(StatusCode::BAD_REQUEST, msg.into())
}

fn forbidden(msg: impl Into<String>) -> PosError {
    PosError(StatusCode::FORBIDDEN, msg.into())
}

fn no_pos() -> PosError {
    forbidden(t("No POS access."))
}

type PosResult<T> = Result<T, PosError>;

// ---------------- device + actor ----------------

#[derive(sqlx::FromRow, Clone)]
struct Device {
    id: i64,
    name: String,
    store_id: i64,
    store: String,
}

async fn device(st: &AppState, ctx: &Ctx, id: i64) -> PosResult<Device> {
    sqlx::query_as::<_, Device>(
        "SELECT d.id, d.name, d.store_id, s.name AS store FROM pos_devices d JOIN stores s ON s.id = d.store_id \
         WHERE d.id = ? AND d.business_id = ?",
    )
    .bind(id)
    .bind(ctx.business_id)
    .fetch_optional(&st.db)
    .await?
    .ok_or_else(|| PosError(StatusCode::NOT_FOUND, t("Unknown POS device.").into()))
}

/// The employee acting at the POS (by PIN, or the signed-in employee).
#[derive(sqlx::FromRow)]
struct Actor {
    id: i64,
    name: String,
    is_owner: bool,
    pos_access: bool,
    permissions: String,
    all_stores: bool,
}

impl Actor {
    fn can(&self, perm: &str) -> bool {
        self.is_owner || (self.pos_access && self.permissions.split(',').any(|p| p.trim() == perm))
    }
}

async fn actor(st: &AppState, ctx: &Ctx, pin: Option<&str>, store_id: i64) -> PosResult<Actor> {
    let base = "SELECT e.id, e.name, e.is_owner, r.pos_access, r.permissions, e.all_stores FROM employees e \
                JOIN roles r ON r.id = e.role_id WHERE e.business_id = ? AND e.active = 1";
    let a = match pin.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => sqlx::query_as::<_, Actor>(&format!("{base} AND e.pin = ? ORDER BY e.id LIMIT 1"))
            .bind(ctx.business_id)
            .bind(p)
            .fetch_optional(&st.db)
            .await?
            .ok_or_else(|| forbidden(t("Wrong PIN.")))?,
        None => sqlx::query_as::<_, Actor>(&format!("{base} AND e.id = ?"))
            .bind(ctx.business_id)
            .bind(ctx.employee_id)
            .fetch_optional(&st.db)
            .await?
            .ok_or_else(|| forbidden(t("Your account is inactive.")))?,
    };
    if !(a.is_owner || a.pos_access) {
        return Err(forbidden(tf("{} doesn't have POS access.", &[&a.name])));
    }
    if !a.is_owner && !a.all_stores {
        let ok: Option<i64> = sqlx::query_scalar("SELECT store_id FROM employee_stores WHERE employee_id = ? AND store_id = ?")
            .bind(a.id)
            .bind(store_id)
            .fetch_optional(&st.db)
            .await?;
        if ok.is_none() {
            return Err(forbidden(tf("{} can't work in this store.", &[&a.name])));
        }
    }
    Ok(a)
}

// ---------------- page ----------------

#[derive(Deserialize)]
struct DeviceQ {
    device: Option<i64>,
}

async fn pos_page(ctx: Ctx, State(st): State<AppState>, Query(q): Query<DeviceQ>) -> Response {
    if ctx.require_pos().is_err() {
        return crate::error::AppError::Forbidden.into_response();
    }
    let devices: Vec<(i64, String, String)> = match sqlx::query_as(
        "SELECT d.id, d.name, s.name FROM pos_devices d JOIN stores s ON s.id = d.store_id WHERE d.business_id = ? ORDER BY s.name, d.name",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await
    {
        Ok(d) => d,
        Err(e) => return crate::error::AppError::from(e).into_response(),
    };
    let chosen = q.device.filter(|d| devices.iter().any(|x| x.0 == *d)).or(if devices.len() == 1 { Some(devices[0].0) } else { None });
    let Some(dev) = chosen else {
        return ui::auth_page(
            ctx.t("Choose a POS device"),
            html! {
                h1 { (ctx.t("Choose a POS device")) }
                @if devices.is_empty() { p { (ctx.t("There are no POS devices.")) " " a href="/settings/devices/new" { (ctx.t("Add one")) } } }
                div style="display:grid;gap:8px" {
                    @for (id, name, store) in &devices { a.btn href=(format!("/pos?device={id}")) { (name) " · " (store) } }
                }
                p { a href="/" { "← " (ctx.t("Back office")) } }
            },
        )
        .into_response();
    };
    let bt = |id: &str, label: &'static str| html! { button.btn.small type="button" id=(id) { (ctx.t(label)) } };
    Html(
        html! {
            (DOCTYPE)
            html lang=(ctx.lang()) {
                head {
                    meta charset="utf-8";
                    meta name="viewport" content="width=device-width, initial-scale=1";
                    meta name="theme-color" content="#ff7518";
                    title { "POS · " (ui::BRAND) }
                    link rel="icon" type="image/png" href="/static/brand/icon-192.png";
                    link rel="stylesheet" href="/static/app.css";
                    link rel="manifest" href="/static/pos.webmanifest";
                }
                body.pos {
                    header.topbar {
                        a.brand href="/" title=(ctx.t("Back office")) { img src="/static/brand/mascot.png" alt=(ui::BRAND) width="30" height="36"; }
                        h1.app-title #pos-title { "POS" }
                        span.biz #pos-who {}
                        span.spacer {}
                        span #pos-net {}
                        span #pos-shift {}
                        (bt("btn-tickets", "Held sales"))
                        (bt("btn-clock", "Clock in/out"))
                        (bt("btn-receipts", "Receipts"))
                        (bt("btn-shift", "Shift"))
                        (bt("btn-pin", "Switch cashier"))
                    }
                    div.pos-shell {
                        section.pos-main {
                            div.toolbar style="margin:0" {
                                input #pos-search type="search" placeholder=(ctx.t("Search or scan barcode")) style="flex:1;min-width:160px";
                            }
                            div.pos-cats #pos-cats {}
                            div.pos-grid #pos-grid {}
                        }
                        aside.pos-ticket {
                            header {
                                div.ticket-name #ticket-name {}
                                div style="display:flex;gap:8px" {
                                    button.btn style="flex:1" type="button" #btn-customer { (ctx.t("+ Customer")) }
                                    select #pos-dining style="flex:1" aria-label=(ctx.t("Dining option")) {}
                                }
                            }
                            div.pos-lines #pos-lines {}
                            div.pos-totals #pos-totals {}
                            div.pos-pay {
                                div style="display:flex;gap:8px" {
                                    button.btn style="flex:1" type="button" #btn-discount { (ctx.t("Discounts")) }
                                    button.btn style="flex:1" type="button" #btn-save { (ctx.t("Hold")) }
                                    button.btn style="flex:1" type="button" #btn-clear { (ctx.t("Clear")) }
                                }
                                button.btn.primary type="button" #btn-charge { (ctx.t("Charge")) }
                            }
                        }
                    }
                    dialog #dlg {}
                    script { (maud::PreEscaped(format!("window.SM_POS={};", json!({ "device": dev })))) }
                    script src="/static/escpos.js" {}
                    script src="/static/pos.js" {}
                }
            }
        }
        .into_string(),
    )
    .into_response()
}

// ---------------- data ----------------

#[derive(sqlx::FromRow)]
struct PosItem {
    id: i64,
    name: String,
    color: String,
    category_id: Option<i64>,
    sold_by: String,
    track_stock: bool,
    shape: String,
    use_image: bool,
    image_at: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct PosVariant {
    id: i64,
    item_id: i64,
    opt1: String,
    opt2: String,
    opt3: String,
    sku: String,
    barcode: String,
    price: Option<i64>,
    in_stock: f64,
}

fn presets(s: &str) -> Vec<f64> {
    s.split(',').filter_map(|p| p.trim().parse::<f64>().ok()).filter(|p| *p > 0.0 && *p <= 100.0).take(3).collect()
}

async fn pos_data(ctx: Ctx, State(st): State<AppState>, Query(q): Query<DeviceQ>) -> PosResult<Json<Value>> {
    ctx.require_pos().map_err(|_| no_pos())?;
    let dev = device(&st, &ctx, q.device.unwrap_or(0)).await?;
    let b = &ctx.biz;
    let cats: Vec<(i64, String, String)> = sqlx::query_as("SELECT id, name, color FROM categories WHERE business_id = ? ORDER BY name")
        .bind(ctx.business_id)
        .fetch_all(&st.db)
        .await?;
    let items = sqlx::query_as::<_, PosItem>(
        "SELECT i.id, i.name, i.color, i.category_id, i.sold_by, i.track_stock, i.shape, i.use_image, \
                (SELECT updated_at FROM item_images im WHERE im.item_id = i.id) AS image_at \
         FROM items i WHERE i.business_id = ? AND i.deleted = 0 ORDER BY i.name",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let variants = sqlx::query_as::<_, PosVariant>(
        "SELECT v.id, v.item_id, v.opt1, v.opt2, v.opt3, v.sku, v.barcode, COALESCE(vs.price, v.price) AS price, COALESCE(vs.in_stock, 0) AS in_stock \
         FROM variants v JOIN items i ON i.id = v.item_id LEFT JOIN variant_stores vs ON vs.variant_id = v.id AND vs.store_id = ? \
         WHERE i.business_id = ? AND i.deleted = 0 AND COALESCE(vs.available, 1) = 1 ORDER BY v.sort, v.id",
    )
    .bind(dev.store_id)
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let item_mods: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT im.item_id, im.modifier_id FROM item_modifiers im JOIN items i ON i.id = im.item_id WHERE i.business_id = ?",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let mods: Vec<(i64, String)> = sqlx::query_as("SELECT id, name FROM modifiers WHERE business_id = ? ORDER BY sort, name")
        .bind(ctx.business_id)
        .fetch_all(&st.db)
        .await?;
    let opts: Vec<(i64, i64, String, i64)> = sqlx::query_as(
        "SELECT o.id, o.modifier_id, o.name, o.price FROM modifier_options o JOIN modifiers m ON m.id = o.modifier_id \
         WHERE m.business_id = ? ORDER BY o.sort, o.id",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let discounts: Vec<(i64, String, String, f64, bool)> =
        sqlx::query_as("SELECT id, name, kind, value, restricted FROM discounts WHERE business_id = ? ORDER BY name")
            .bind(ctx.business_id)
            .fetch_all(&st.db)
            .await?;
    let pays: Vec<(i64, String, String, i64, bool, String, Option<i64>)> = sqlx::query_as(
        "SELECT p.id, p.name, p.method, p.rounding, p.tips_enabled, p.tips_presets, q.updated_at FROM payment_types p \
         LEFT JOIN payment_qr q ON q.payment_type_id = p.id WHERE p.business_id = ? ORDER BY p.sort, p.id",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let dining: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, name FROM dining_options WHERE business_id = ? AND store_id = ? AND available = 1 ORDER BY sort, id",
    )
    .bind(ctx.business_id)
    .bind(dev.store_id)
    .fetch_all(&st.db)
    .await?;
    let predefined: Vec<(String,)> = sqlx::query_as(
        "SELECT name FROM predefined_tickets WHERE business_id = ? AND store_id = ? ORDER BY sort, id",
    )
    .bind(ctx.business_id)
    .bind(dev.store_id)
    .fetch_all(&st.db)
    .await?;

    // for totals, customer lookup and printing while offline
    let tax_rows: Vec<(i64, i64, String, f64, String)> = sqlx::query_as(
        "SELECT it.item_id, t.id, t.name, t.rate, t.kind FROM item_taxes it JOIN taxes t ON t.id = it.tax_id WHERE t.business_id = ?",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let mut taxes_by_item = serde_json::Map::new();
    for (item_id, tid, name, rate, kind) in tax_rows {
        if let Value::Array(a) = taxes_by_item.entry(item_id.to_string()).or_insert_with(|| Value::Array(vec![])) {
            a.push(json!({ "id": tid, "name": name, "rate": rate, "included": kind == "included" }));
        }
    }
    let exempt: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT x.tax_id, x.dining_option_id FROM tax_dining_exempt x JOIN taxes t ON t.id = x.tax_id WHERE t.business_id = ?",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let recent_customers: Vec<(i64, String, String, String, i64, i64)> = sqlx::query_as(
        "SELECT id, name, phone, email, points, visits FROM customers WHERE business_id = ? ORDER BY last_visit DESC NULLS LAST, id DESC LIMIT 300",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let shop: (String, String, String) = sqlx::query_as("SELECT name, address, phone FROM stores WHERE id = ?")
        .bind(dev.store_id)
        .fetch_one(&st.db)
        .await?;
    let items_json: Vec<Value> = items
        .iter()
        .filter_map(|it| {
            let vs: Vec<Value> = variants
                .iter()
                .filter(|v| v.item_id == it.id)
                .map(|v| {
                    json!({ "id": v.id, "label": variant_label(&v.opt1, &v.opt2, &v.opt3), "sku": v.sku, "barcode": v.barcode,
                            "price": v.price, "in_stock": v.in_stock })
                })
                .collect();
            if vs.is_empty() {
                return None;
            }
            let mids: Vec<i64> = item_mods.iter().filter(|m| m.0 == it.id).map(|m| m.1).collect();
            let image = match (it.use_image, it.image_at) {
                (true, Some(at)) => Some(format!("/items/{}/image?v={at}", it.id)),
                _ => None,
            };
            Some(json!({ "id": it.id, "name": it.name, "color": it.color, "shape": it.shape, "image": image,
                         "category_id": it.category_id, "sold_by": it.sold_by, "track_stock": it.track_stock,
                         "modifier_ids": mids, "variants": vs }))
        })
        .collect();
    Ok(Json(json!({
        "business": { "name": b.name, "currency_symbol": b.currency_symbol, "decimals": b.currency_decimals,
                      "loyalty_percent": b.loyalty_percent, "feat_shifts": b.feat_shifts, "feat_timeclock": b.feat_timeclock,
                      "feat_dining_options": b.feat_dining_options, "feat_negative_stock_alerts": b.feat_negative_stock_alerts,
                      "feat_open_tickets": b.feat_open_tickets, "feat_weight_barcodes": b.feat_weight_barcodes, "language": b.language },
        "store": { "id": dev.store_id, "name": dev.store },
        "device": { "id": dev.id, "name": dev.name },
        "employee": { "id": ctx.employee_id, "name": ctx.name },
        "categories": cats.iter().map(|(id, n, c)| json!({ "id": id, "name": n, "color": c })).collect::<Vec<_>>(),
        "items": items_json,
        "modifiers": mods.iter().map(|(id, n)| json!({ "id": id, "name": n,
            "options": opts.iter().filter(|o| o.1 == *id).map(|o| json!({ "id": o.0, "name": o.2, "price": o.3 })).collect::<Vec<_>>() })).collect::<Vec<_>>(),
        "discounts": discounts.iter().map(|(id, n, k, v, r)| json!({ "id": id, "name": n, "kind": k, "value": v, "restricted": r })).collect::<Vec<_>>(),
        "payment_types": pays.iter().map(|(id, n, m, r, te, tp, qr)| json!({ "id": id, "name": n, "method": m,
            "rounding": if m == "cash" { *r } else { 0 }, "tips": if *te { presets(tp) } else { vec![] }, "tips_enabled": te,
            "qr": qr.map(|at| format!("/pos/qr/{id}?v={at}")) })).collect::<Vec<_>>(),
        "taxes": taxes_by_item,
        "tax_exempt": exempt,
        "customers": recent_customers.iter().map(|(id, n, ph, em, pts, v)| json!({ "id": id, "name": n, "phone": ph, "email": em, "points": pts, "visits": v })).collect::<Vec<_>>(),
        "shop": { "name": shop.0, "address": shop.1, "phone": shop.2, "header": b.receipt_header, "footer": b.receipt_footer,
                  "show_customer": b.receipt_show_customer, "currency_symbol": b.currency_symbol, "decimals": b.currency_decimals },
        "dining_options": dining.iter().map(|(id, n)| json!({ "id": id, "name": n })).collect::<Vec<_>>(),
        "predefined_tickets": predefined.iter().map(|(n,)| n.clone()).collect::<Vec<_>>(),
        "t": i18n::client_table(&b.language, MS_CLIENT),
    })))
}

#[derive(Deserialize)]
struct PinIn {
    device_id: i64,
    pin: String,
}

async fn pin_check(ctx: Ctx, State(st): State<AppState>, Json(b): Json<PinIn>) -> PosResult<Json<Value>> {
    ctx.require_pos().map_err(|_| no_pos())?;
    let dev = device(&st, &ctx, b.device_id).await?;
    let a = actor(&st, &ctx, Some(&b.pin), dev.store_id).await?;
    Ok(Json(json!({ "id": a.id, "name": a.name, "can_refund": a.can("pos_refund"), "can_discount": a.can("pos_discount"),
                    "can_shift": a.can("pos_shift") })))
}

// ---------------- sale ----------------

#[derive(Deserialize)]
struct SaleIn {
    device_id: i64,
    #[serde(default)]
    pin: Option<String>,
    /// open ticket this sale settles (deleted after the sale)
    #[serde(default)]
    ticket_id: Option<i64>,
    sale: sales::SaleInput,
}

async fn prepare(st: &AppState, ctx: &Ctx, b: &mut SaleIn) -> PosResult<(Actor, Device)> {
    ctx.require_pos().map_err(|_| no_pos())?;
    let dev = device(st, ctx, b.device_id).await?;
    b.sale.store_id = dev.store_id;
    b.sale.device_id = Some(dev.id);
    let a = actor(st, ctx, b.pin.as_deref(), dev.store_id).await?;
    if !b.sale.discount_ids.is_empty() {
        let mut restricted = false;
        for d in &b.sale.discount_ids {
            let r: Option<bool> = sqlx::query_scalar("SELECT restricted FROM discounts WHERE id = ? AND business_id = ?")
                .bind(d)
                .bind(ctx.business_id)
                .fetch_optional(&st.db)
                .await?;
            restricted |= r.unwrap_or(false);
        }
        if restricted && !a.can("pos_discount") {
            return Err(forbidden(tf("{} can't apply restricted discounts.", &[&a.name])));
        }
    }
    Ok((a, dev))
}

async fn pos_quote(ctx: Ctx, State(st): State<AppState>, Json(mut b): Json<SaleIn>) -> PosResult<Json<sales::SaleResult>> {
    let (a, _) = prepare(&st, &ctx, &mut b).await?;
    if b.sale.lines.is_empty() {
        return Ok(Json(sales::SaleResult::default()));
    }
    let mut conn = st.db.acquire().await?;
    let r = sales::record_sale(&mut conn, ctx.business_id, a.id, &b.sale, Mode::Quote).await?;
    Ok(Json(r))
}

async fn pos_sale(ctx: Ctx, State(st): State<AppState>, Json(mut b): Json<SaleIn>) -> PosResult<Json<sales::SaleResult>> {
    let (a, dev) = prepare(&st, &ctx, &mut b).await?;
    let mut tx = st.db.begin().await?;
    let r = sales::record_sale(&mut tx, ctx.business_id, a.id, &b.sale, Mode::Commit).await?;
    if let Some(tid) = b.ticket_id {
        sqlx::query("DELETE FROM open_tickets WHERE id = ? AND business_id = ? AND store_id = ?")
            .bind(tid)
            .bind(ctx.business_id)
            .bind(dev.store_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    webhooks::fire(&st, ctx.business_id, "receipts.created", json!({ "receipt_id": r.receipt_id, "number": r.number, "kind": "sale", "total": r.total }));
    if let Some(c) = b.sale.customer_id {
        webhooks::fire(&st, ctx.business_id, "customers.updated", json!({ "customer_id": c }));
    }
    Ok(Json(r))
}

// ---------------- open tickets ----------------

async fn tickets_on(ctx: &Ctx) -> PosResult<()> {
    ctx.require_pos().map_err(|_| no_pos())?;
    if !ctx.biz.feat_open_tickets {
        return Err(err(t("Holding sales is turned off in Settings → Features.")));
    }
    Ok(())
}

async fn ticket_list(ctx: Ctx, State(st): State<AppState>, Query(q): Query<DeviceQ>) -> PosResult<Json<Value>> {
    tickets_on(&ctx).await?;
    let dev = device(&st, &ctx, q.device.unwrap_or(0)).await?;
    let rows: Vec<(i64, String, String, i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT o.id, o.name, o.comment, o.total, o.updated_at, e.name FROM open_tickets o LEFT JOIN employees e ON e.id = o.employee_id \
         WHERE o.business_id = ? AND o.store_id = ? ORDER BY o.updated_at DESC",
    )
    .bind(ctx.business_id)
    .bind(dev.store_id)
    .fetch_all(&st.db)
    .await?;
    Ok(Json(json!(rows
        .iter()
        .map(|(id, n, c, total, at, e)| json!({ "id": id, "name": n, "comment": c, "total": total, "at": ctx.dt(*at), "employee": e }))
        .collect::<Vec<_>>())))
}

#[derive(Deserialize)]
struct TicketIn {
    device_id: i64,
    #[serde(default)]
    pin: Option<String>,
    #[serde(default)]
    id: Option<i64>,
    name: String,
    #[serde(default)]
    comment: String,
    payload: Value,
    #[serde(default)]
    total: i64,
}

async fn ticket_save(ctx: Ctx, State(st): State<AppState>, Json(b): Json<TicketIn>) -> PosResult<Json<Value>> {
    tickets_on(&ctx).await?;
    let dev = device(&st, &ctx, b.device_id).await?;
    let a = actor(&st, &ctx, b.pin.as_deref(), dev.store_id).await?;
    let name = b.name.trim();
    if name.is_empty() {
        return Err(err(t("Give the held sale a name.")));
    }
    if !b.payload.is_object() {
        return Err(err(t("The ticket is empty.")));
    }
    let payload = b.payload.to_string();
    if payload.len() > 200_000 {
        return Err(err(t("This sale is too large to hold.")));
    }
    let now = timeutil::now();
    let id = match b.id {
        Some(id) => {
            let r = sqlx::query(
                "UPDATE open_tickets SET name = ?, comment = ?, payload = ?, total = ?, employee_id = ?, device_id = ?, updated_at = ? \
                 WHERE id = ? AND business_id = ? AND store_id = ?",
            )
            .bind(name)
            .bind(b.comment.trim())
            .bind(&payload)
            .bind(b.total)
            .bind(a.id)
            .bind(dev.id)
            .bind(now)
            .bind(id)
            .bind(ctx.business_id)
            .bind(dev.store_id)
            .execute(&st.db)
            .await?;
            if r.rows_affected() == 0 {
                return Err(PosError(StatusCode::NOT_FOUND, t("That held sale was already closed.").into()));
            }
            id
        }
        None => sqlx::query_scalar(
            "INSERT INTO open_tickets (business_id, store_id, device_id, employee_id, name, comment, payload, total, created_at, updated_at) \
             VALUES (?,?,?,?,?,?,?,?,?,?) RETURNING id",
        )
        .bind(ctx.business_id)
        .bind(dev.store_id)
        .bind(dev.id)
        .bind(a.id)
        .bind(name)
        .bind(b.comment.trim())
        .bind(&payload)
        .bind(b.total)
        .bind(now)
        .bind(now)
        .fetch_one(&st.db)
        .await?,
    };
    Ok(Json(json!({ "id": id })))
}

async fn ticket_get(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> PosResult<Json<Value>> {
    tickets_on(&ctx).await?;
    let r: Option<(i64, String, String, String)> =
        sqlx::query_as("SELECT id, name, comment, payload FROM open_tickets WHERE id = ? AND business_id = ?")
            .bind(id)
            .bind(ctx.business_id)
            .fetch_optional(&st.db)
            .await?;
    let Some((id, name, comment, payload)) = r else {
        return Err(PosError(StatusCode::NOT_FOUND, t("That held sale was already closed.").into()));
    };
    let payload: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
    Ok(Json(json!({ "id": id, "name": name, "comment": comment, "payload": payload })))
}

async fn ticket_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> PosResult<Json<Value>> {
    tickets_on(&ctx).await?;
    sqlx::query("DELETE FROM open_tickets WHERE id = ? AND business_id = ?").bind(id).bind(ctx.business_id).execute(&st.db).await?;
    Ok(Json(json!({ "deleted": id })))
}

// ---------------- receipts + refunds ----------------

#[derive(Deserialize)]
struct ReceiptsQ {
    device: i64,
    #[serde(default)]
    q: String,
}

async fn pos_receipts(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ReceiptsQ>) -> PosResult<Json<Value>> {
    ctx.require_pos().map_err(|_| no_pos())?;
    let dev = device(&st, &ctx, q.device).await?;
    let rows: Vec<(i64, String, String, i64, i64, Option<String>, bool)> = sqlx::query_as(
        "SELECT r.id, r.number, r.kind, r.created_at, r.total + r.tip + r.rounding, c.name, r.cancelled FROM receipts r \
         LEFT JOIN customers c ON c.id = r.customer_id \
         WHERE r.business_id = ? AND r.store_id = ? AND (? = '' OR r.number LIKE ?) ORDER BY r.created_at DESC, r.id DESC LIMIT 50",
    )
    .bind(ctx.business_id)
    .bind(dev.store_id)
    .bind(q.q.trim())
    .bind(format!("%{}%", q.q.trim()))
    .fetch_all(&st.db)
    .await?;
    Ok(Json(json!(rows
        .iter()
        .map(|(id, num, kind, at, total, cust, cancelled)| json!({ "id": id, "number": num, "kind": kind, "at": ctx.dt(*at),
            "total": total, "customer": cust, "cancelled": cancelled }))
        .collect::<Vec<_>>())))
}

#[derive(sqlx::FromRow)]
struct ReceiptRow {
    id: i64,
    number: String,
    kind: String,
    created_at: i64,
    gross: i64,
    discount: i64,
    tax_added: i64,
    tax_included: i64,
    total: i64,
    tip: i64,
    rounding: i64,
    points_earned: i64,
    points_redeemed: i64,
    customer: Option<String>,
    employee: String,
    cancelled: bool,
    refund_of: Option<i64>,
}

async fn receipt_json(st: &AppState, ctx: &Ctx, id: i64) -> PosResult<Value> {
    let r = sqlx::query_as::<_, ReceiptRow>(
        "SELECT r.id, r.number, r.kind, r.created_at, r.gross, r.discount, r.tax_added, r.tax_included, r.total, r.tip, r.rounding, \
                r.points_earned, r.points_redeemed, c.name AS customer, e.name AS employee, r.cancelled, r.refund_of \
         FROM receipts r JOIN employees e ON e.id = r.employee_id LEFT JOIN customers c ON c.id = r.customer_id \
         WHERE r.id = ? AND r.business_id = ?",
    )
    .bind(id)
    .bind(ctx.business_id)
    .fetch_optional(&st.db)
    .await?;
    let Some(r) = r else {
        return Err(PosError(StatusCode::NOT_FOUND, t("Receipt not found.").into()));
    };
    let lines: Vec<(i64, String, String, f64, f64, i64, i64)> = sqlx::query_as(
        "SELECT id, name, variant_name, quantity, refunded_qty, unit_price, net FROM receipt_lines WHERE receipt_id = ? ORDER BY id",
    )
    .bind(r.id)
    .fetch_all(&st.db)
    .await?;
    let mods: Vec<(i64, String)> = sqlx::query_as("SELECT line_id, name FROM receipt_line_modifiers WHERE receipt_id = ?").bind(r.id).fetch_all(&st.db).await?;
    let pays: Vec<(String, i64, String)> = sqlx::query_as("SELECT name, amount, reference FROM receipt_payments WHERE receipt_id = ?").bind(r.id).fetch_all(&st.db).await?;
    let refunds: Vec<(i64, String)> = sqlx::query_as("SELECT id, number FROM receipts WHERE refund_of = ? AND cancelled = 0").bind(r.id).fetch_all(&st.db).await?;
    // the buyer can ask for their own e-invoice from a QR on the receipt (None until e-invoicing is set up)
    let einvoice_url = if r.kind == "sale" && !r.cancelled {
        crate::einvoice::receipt_request_url(&st.db, ctx.business_id, r.id).await.unwrap_or_else(|e| {
            tracing::warn!("e-invoice link for receipt {}: {e:#}", r.id);
            None
        })
    } else {
        None
    };
    Ok(json!({
        "einvoice_url": einvoice_url,
        "id": r.id, "number": r.number, "kind": r.kind, "at": ctx.dt(r.created_at), "gross": r.gross, "discount": r.discount,
        "tax_added": r.tax_added, "tax_included": r.tax_included, "total": r.total, "tip": r.tip, "rounding": r.rounding,
        "collected": r.total + r.tip + r.rounding, "points_earned": r.points_earned, "points_redeemed": r.points_redeemed,
        "customer": r.customer, "employee": r.employee, "cancelled": r.cancelled, "refund_of": r.refund_of,
        "lines": lines.iter().map(|(lid, n, v, q, rq, up, net)| json!({ "id": lid, "name": n, "variant": v, "quantity": q,
            "refunded": rq, "unit_price": up, "net": net,
            "modifiers": mods.iter().filter(|m| m.0 == *lid).map(|m| m.1.clone()).collect::<Vec<_>>() })).collect::<Vec<_>>(),
        "payments": pays.iter().map(|(n, a, rf)| json!({ "name": n, "amount": a, "reference": rf })).collect::<Vec<_>>(),
        "refunds": refunds.iter().map(|(id, n)| json!({ "id": id, "number": n })).collect::<Vec<_>>(),
    }))
}

async fn pos_receipt(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> PosResult<Json<Value>> {
    ctx.require_pos().map_err(|_| no_pos())?;
    Ok(Json(receipt_json(&st, &ctx, id).await?))
}

#[derive(Deserialize)]
struct RefundIn {
    device_id: i64,
    #[serde(default)]
    pin: Option<String>,
    receipt_id: i64,
    lines: Vec<sales::RefundLineInput>,
}

async fn pos_refund(ctx: Ctx, State(st): State<AppState>, Json(b): Json<RefundIn>) -> PosResult<Json<sales::SaleResult>> {
    ctx.require_pos().map_err(|_| no_pos())?;
    let dev = device(&st, &ctx, b.device_id).await?;
    let a = actor(&st, &ctx, b.pin.as_deref(), dev.store_id).await?;
    if !a.can("pos_refund") {
        return Err(forbidden(tf("{} can't issue refunds.", &[&a.name])));
    }
    let mut tx = st.db.begin().await?;
    let r = sales::record_refund(
        &mut tx,
        ctx.business_id,
        a.id,
        &sales::RefundInput { receipt_id: b.receipt_id, lines: b.lines, device_id: Some(dev.id) },
    )
    .await?;
    tx.commit().await?;
    webhooks::fire(&st, ctx.business_id, "receipts.created", json!({ "receipt_id": r.receipt_id, "number": r.number, "kind": "refund", "total": r.total }));
    Ok(Json(r))
}

async fn pos_print(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    if ctx.require_pos().is_err() {
        return crate::error::AppError::Forbidden.into_response();
    }
    let r = match receipt_json(&st, &ctx, id).await {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let store: Option<(String, String, String)> =
        sqlx::query_as("SELECT s.name, s.address, s.phone FROM receipts r JOIN stores s ON s.id = r.store_id WHERE r.id = ?")
            .bind(id)
            .fetch_optional(&st.db)
            .await
            .ok()
            .flatten();
    let notes: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, note FROM receipt_lines WHERE receipt_id = ? AND note <> '' UNION ALL SELECT 'Ticket', note FROM receipts WHERE id = ? AND note <> ''",
    )
    .bind(id)
    .bind(id)
    .fetch_all(&st.db)
    .await
    .unwrap_or_default();
    let taxes: Vec<(String, f64, String, i64)> = sqlx::query_as("SELECT name, rate, kind, amount FROM receipt_taxes WHERE receipt_id = ?")
        .bind(id)
        .fetch_all(&st.db)
        .await
        .unwrap_or_default();
    let b = &ctx.biz;
    let m = |k: &str| ctx.money(r[k].as_i64().unwrap_or(0));
    let amt = |k: &str| r[k].as_i64().unwrap_or(0);
    Html(
        html! {
            (DOCTYPE)
            html lang=(ctx.lang()) { head {
                meta charset="utf-8"; title { (ctx.t("Receipt")) " " (r["number"].as_str().unwrap_or("")) }
                style { "body{font:13px/1.4 ui-monospace,Menlo,monospace;max-width:300px;margin:12px auto;color:#000;background:#fff}\
                         .c{text-align:center}.r{display:flex;justify-content:space-between;gap:8px}hr{border:0;border-top:1px dashed #000}\
                         .b{font-weight:700}.m{color:#444;padding-left:10px}@media print{.np{display:none}}" }
            }
            body {
                @if !b.receipt_header.is_empty() { p.c { (b.receipt_header) } }
                @if let Some((n, a, p)) = &store { p.c { strong { (n) } br; (a) @if !p.is_empty() { br; (p) } } }
                p.c.b {
                    @if r["kind"] == "refund" { (ctx.t("REFUND")) " " }
                    "#" (r["number"].as_str().unwrap_or(""))
                    @if r["cancelled"] == true { " (" (ctx.t("CANCELLED")) ")" }
                }
                p { (r["at"].as_str().unwrap_or("")) br; (ctx.t("Cashier")) ": " (r["employee"].as_str().unwrap_or(""))
                    @if b.receipt_show_customer { @if let Some(c) = r["customer"].as_str() { br; (ctx.t("Customer")) ": " (c) } } }
                hr;
                @for l in r["lines"].as_array().into_iter().flatten() {
                    div.r { span { (l["name"].as_str().unwrap_or("")) @if l["variant"].as_str().map(|s| !s.is_empty()).unwrap_or(false) { " (" (l["variant"].as_str().unwrap_or("")) ")" } }
                        span { (ctx.money(l["net"].as_i64().unwrap_or(0))) } }
                    div.m { (money::fmt_qty(l["quantity"].as_f64().unwrap_or(0.0))) " × " (ctx.money(l["unit_price"].as_i64().unwrap_or(0))) }
                    @for md in l["modifiers"].as_array().into_iter().flatten() { div.m { "+ " (md.as_str().unwrap_or("")) } }
                }
                @if b.receipt_show_notes { @for (n, note) in &notes { div.m { (n) ": " (note) } } }
                hr;
                div.r { span { (ctx.t("Subtotal")) } span { (m("gross")) } }
                @if amt("discount") > 0 { div.r { span { (ctx.t("Discounts")) } span { "-" (m("discount")) } } }
                @for (n, rate, kind, a) in &taxes { div.r { span { (n) " " (money::fmt_pct(*rate)) "%" @if kind == "included" { " (" (ctx.t("incl.")) ")" } } span { (ctx.money(*a)) } } }
                div.r.b { span { (ctx.t("TOTAL")) } span { (m("total")) } }
                @if amt("tip") != 0 { div.r { span { (ctx.t("Tip")) } span { (m("tip")) } } }
                @if amt("rounding") != 0 { div.r { span { (ctx.t("Rounding")) } span { (m("rounding")) } } }
                @if amt("tip") != 0 || amt("rounding") != 0 { div.r.b { span { (ctx.t("Paid")) } span { (m("collected")) } } }
                @for p in r["payments"].as_array().into_iter().flatten() {
                    div.r { span { (p["name"].as_str().unwrap_or(""))
                        @if let Some(rf) = p["reference"].as_str().filter(|x| !x.is_empty()) { " (" (rf) ")" } }
                        span { (ctx.money(p["amount"].as_i64().unwrap_or(0))) } }
                }
                @if b.receipt_show_customer && r["customer"].is_string() {
                    hr;
                    @if amt("points_earned") > 0 { div.r { span { (ctx.t("Points earned")) } span { (m("points_earned")) } } }
                    @if amt("points_redeemed") > 0 { div.r { span { (ctx.t("Points used")) } span { (m("points_redeemed")) } } }
                }
                @if let Some(url) = r["einvoice_url"].as_str() {
                    hr;
                    p.c { (ctx.t("Need an e-invoice? Scan this code this month.")) }
                    div.c style="width:150px;margin:0 auto" { (maud::PreEscaped(crate::einvoice::qr_svg(url))) }
                }
                @if !b.receipt_footer.is_empty() { hr; p.c { (b.receipt_footer) } }
                p.c.np { button onclick="window.print()" { (ctx.t("Print")) } " " button onclick="window.close()" { (ctx.t("Close")) } }
                script { "window.addEventListener('load',function(){setTimeout(function(){window.print()},200)})" }
            } }
        }
        .into_string(),
    )
    .into_response()
}

// ---------------- shifts ----------------

#[derive(Deserialize)]
struct ShiftQ {
    device: i64,
}

async fn shift_info(st: &AppState, ctx: &Ctx, dev: &Device) -> PosResult<Value> {
    let s: Option<(i64, i64, i64, String)> = sqlx::query_as(
        "SELECT s.id, s.opened_at, s.starting_cash, e.name FROM shifts s JOIN employees e ON e.id = s.opened_by \
         WHERE s.business_id = ? AND s.store_id = ? AND (s.device_id = ? OR s.device_id IS NULL) AND s.closed_at IS NULL \
         ORDER BY s.opened_at DESC LIMIT 1",
    )
    .bind(ctx.business_id)
    .bind(dev.store_id)
    .bind(dev.id)
    .fetch_optional(&st.db)
    .await?;
    let Some((id, opened_at, start, by)) = s else { return Ok(json!({ "open": false, "required": ctx.biz.feat_shifts })) };
    let (cash_in, cash_out): (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT SUM(CASE WHEN r.kind = 'sale' THEN p.amount END), SUM(CASE WHEN r.kind = 'refund' THEN p.amount END) \
         FROM receipt_payments p JOIN receipts r ON r.id = p.receipt_id WHERE r.shift_id = ? AND r.cancelled = 0 AND p.method = 'cash'",
    )
    .bind(id)
    .fetch_one(&st.db)
    .await?;
    let (pay_in, pay_out): (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT SUM(CASE WHEN kind = 'pay_in' THEN amount END), SUM(CASE WHEN kind = 'pay_out' THEN amount END) FROM shift_cash_moves WHERE shift_id = ?",
    )
    .bind(id)
    .fetch_one(&st.db)
    .await?;
    let (ci, co, pi, po) = (cash_in.unwrap_or(0), cash_out.unwrap_or(0), pay_in.unwrap_or(0), pay_out.unwrap_or(0));
    Ok(json!({ "open": true, "required": ctx.biz.feat_shifts, "id": id, "opened_at": ctx.dt(opened_at), "opened_by": by,
               "starting_cash": start, "cash_payments": ci, "cash_refunds": co, "paid_in": pi, "paid_out": po,
               "expected_cash": start + ci - co + pi - po }))
}

async fn shift_status(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ShiftQ>) -> PosResult<Json<Value>> {
    ctx.require_pos().map_err(|_| no_pos())?;
    let dev = device(&st, &ctx, q.device).await?;
    Ok(Json(shift_info(&st, &ctx, &dev).await?))
}

#[derive(Deserialize)]
struct ShiftIn {
    device_id: i64,
    #[serde(default)]
    pin: Option<String>,
    #[serde(default)]
    amount: i64,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    comment: String,
}

async fn shift_actor(st: &AppState, ctx: &Ctx, b: &ShiftIn) -> PosResult<(Device, Actor)> {
    ctx.require_pos().map_err(|_| no_pos())?;
    let dev = device(st, ctx, b.device_id).await?;
    let a = actor(st, ctx, b.pin.as_deref(), dev.store_id).await?;
    if !a.can("pos_shift") {
        return Err(forbidden(tf("{} can't manage shifts.", &[&a.name])));
    }
    if b.amount < 0 {
        return Err(err(t("Amounts can't be negative.")));
    }
    Ok((dev, a))
}

async fn shift_open(ctx: Ctx, State(st): State<AppState>, Json(b): Json<ShiftIn>) -> PosResult<Json<Value>> {
    let (dev, a) = shift_actor(&st, &ctx, &b).await?;
    if shift_info(&st, &ctx, &dev).await?["open"] == true {
        return Err(err(t("A shift is already open on this device.")));
    }
    sqlx::query("INSERT INTO shifts (business_id, store_id, device_id, opened_by, opened_at, starting_cash) VALUES (?,?,?,?,?,?)")
        .bind(ctx.business_id)
        .bind(dev.store_id)
        .bind(dev.id)
        .bind(a.id)
        .bind(timeutil::now())
        .bind(b.amount)
        .execute(&st.db)
        .await?;
    Ok(Json(shift_info(&st, &ctx, &dev).await?))
}

async fn shift_move(ctx: Ctx, State(st): State<AppState>, Json(b): Json<ShiftIn>) -> PosResult<Json<Value>> {
    let (dev, a) = shift_actor(&st, &ctx, &b).await?;
    let info = shift_info(&st, &ctx, &dev).await?;
    let Some(sid) = info["id"].as_i64() else { return Err(err(t("Open a shift first."))) };
    if b.kind != "pay_in" && b.kind != "pay_out" {
        return Err(err(t("Choose pay in or pay out.")));
    }
    if b.amount <= 0 {
        return Err(err(t("Enter an amount above zero.")));
    }
    sqlx::query("INSERT INTO shift_cash_moves (shift_id, kind, amount, comment, employee_id, created_at) VALUES (?,?,?,?,?,?)")
        .bind(sid)
        .bind(&b.kind)
        .bind(b.amount)
        .bind(b.comment.trim())
        .bind(a.id)
        .bind(timeutil::now())
        .execute(&st.db)
        .await?;
    Ok(Json(shift_info(&st, &ctx, &dev).await?))
}

async fn shift_close(ctx: Ctx, State(st): State<AppState>, Json(b): Json<ShiftIn>) -> PosResult<Json<Value>> {
    let (dev, a) = shift_actor(&st, &ctx, &b).await?;
    let info = shift_info(&st, &ctx, &dev).await?;
    let Some(sid) = info["id"].as_i64() else { return Err(err(t("No shift is open."))) };
    sqlx::query("UPDATE shifts SET closed_at = ?, closed_by = ?, actual_cash = ? WHERE id = ?")
        .bind(timeutil::now())
        .bind(a.id)
        .bind(b.amount)
        .bind(sid)
        .execute(&st.db)
        .await?;
    let expected = info["expected_cash"].as_i64().unwrap_or(0);
    Ok(Json(json!({ "open": false, "closed_id": sid, "expected_cash": expected, "actual_cash": b.amount, "difference": b.amount - expected })))
}

// ---------------- time clock ----------------

async fn clock(ctx: Ctx, State(st): State<AppState>, Json(b): Json<PinIn>) -> PosResult<Json<Value>> {
    ctx.require_pos().map_err(|_| no_pos())?;
    if !ctx.biz.feat_timeclock {
        return Err(err(t("The time clock is turned off in Settings → Features.")));
    }
    let dev = device(&st, &ctx, b.device_id).await?;
    if b.pin.trim().is_empty() {
        return Err(err(t("Enter your PIN.")));
    }
    let a = actor(&st, &ctx, Some(&b.pin), dev.store_id).await?;
    let now = timeutil::now();
    let open: Option<(i64, i64)> = sqlx::query_as("SELECT id, clock_in FROM timecards WHERE employee_id = ? AND clock_out IS NULL ORDER BY clock_in DESC LIMIT 1")
        .bind(a.id)
        .fetch_optional(&st.db)
        .await?;
    match open {
        Some((id, since)) => {
            sqlx::query("UPDATE timecards SET clock_out = ? WHERE id = ?").bind(now).bind(id).execute(&st.db).await?;
            Ok(Json(json!({ "state": "out", "name": a.name, "at": ctx.dt(now), "worked": timeutil::fmt_duration(now - since) })))
        }
        None => {
            sqlx::query("INSERT INTO timecards (business_id, employee_id, store_id, clock_in) VALUES (?,?,?,?)")
                .bind(ctx.business_id)
                .bind(a.id)
                .bind(dev.store_id)
                .bind(now)
                .execute(&st.db)
                .await?;
            Ok(Json(json!({ "state": "in", "name": a.name, "at": ctx.dt(now) })))
        }
    }
}

// ---------------- customers ----------------

#[derive(Deserialize)]
struct CustQ {
    #[serde(default)]
    q: String,
}

async fn cust_search(ctx: Ctx, State(st): State<AppState>, Query(q): Query<CustQ>) -> PosResult<Json<Value>> {
    ctx.require_pos().map_err(|_| no_pos())?;
    let like = format!("%{}%", q.q.trim());
    let rows: Vec<(i64, String, String, String, i64, i64)> = sqlx::query_as(
        "SELECT id, name, phone, email, points, visits FROM customers WHERE business_id = ? \
         AND (name LIKE ? OR phone LIKE ? OR email LIKE ? OR code LIKE ?) ORDER BY last_visit DESC NULLS LAST, name LIMIT 20",
    )
    .bind(ctx.business_id)
    .bind(&like)
    .bind(&like)
    .bind(&like)
    .bind(&like)
    .fetch_all(&st.db)
    .await?;
    Ok(Json(json!(rows
        .iter()
        .map(|(id, n, p, e, pts, v)| json!({ "id": id, "name": n, "phone": p, "email": e, "points": pts, "visits": v }))
        .collect::<Vec<_>>())))
}

#[derive(Deserialize)]
struct CustIn {
    name: String,
    #[serde(default)]
    phone: String,
    #[serde(default)]
    email: String,
}

async fn cust_create(ctx: Ctx, State(st): State<AppState>, Json(b): Json<CustIn>) -> PosResult<Json<Value>> {
    ctx.require_pos().map_err(|_| no_pos())?;
    if b.name.trim().is_empty() {
        return Err(err(t("Enter the customer's name.")));
    }
    let id: i64 = sqlx::query_scalar("INSERT INTO customers (business_id, name, phone, email, created_at) VALUES (?,?,?,?,?) RETURNING id")
        .bind(ctx.business_id)
        .bind(b.name.trim())
        .bind(b.phone.trim())
        .bind(b.email.trim())
        .bind(timeutil::now())
        .fetch_one(&st.db)
        .await?;
    webhooks::fire(&st, ctx.business_id, "customers.updated", json!({ "customer_id": id }));
    Ok(Json(json!({ "id": id, "name": b.name.trim(), "phone": b.phone.trim(), "email": b.email.trim(), "points": 0, "visits": 0 })))
}

/// Malay translations for this module (see src/i18n.rs).
pub const MS: crate::i18n::Dict = &[
    ("Something went wrong. Try again.", "Ada masalah. Cuba lagi."),
    ("No POS access.", "Tiada akses POS."),
    ("Unknown POS device.", "Peranti POS tidak dikenali."),
    ("Wrong PIN.", "PIN salah."),
    ("Your account is inactive.", "Akaun anda tidak aktif."),
    ("{} doesn't have POS access.", "{} tiada akses POS."),
    ("{} can't work in this store.", "{} tidak boleh bekerja di kedai ini."),
    ("Choose a POS device", "Pilih peranti POS"),
    ("There are no POS devices.", "Tiada peranti POS."),
    ("Add one", "Tambah satu"),
    ("Back office", "Pejabat belakang"),
    ("Clock in/out", "Masuk/keluar kerja"),
    ("Switch cashier", "Tukar juruwang"),
    ("Search or scan barcode", "Cari atau imbas kod bar"),
    ("+ Customer", "+ Pelanggan"),
    ("Dining option", "Pilihan makan"),
    ("Clear", "Kosongkan"),
    ("Charge", "Caj"),
    ("Shift", "Syif"),
    ("{} can't apply restricted discounts.", "{} tidak boleh guna diskaun terhad."),
    ("Holding sales is turned off in Settings → Features.", "Tahan jualan dimatikan di Tetapan → Ciri-ciri."),
    ("Give the held sale a name.", "Beri nama jualan yang ditahan."),
    ("This sale is too large to hold.", "Jualan ini terlalu besar untuk ditahan."),
    ("That held sale was already closed.", "Jualan yang ditahan itu sudah ditutup."),
    ("Held sales", "Jualan ditahan"),
    ("Hold", "Tahan"),
    ("{} can't issue refunds.", "{} tidak boleh buat bayaran balik."),
    ("REFUND", "BAYARAN BALIK"),
    ("CANCELLED", "DIBATALKAN"),
    ("Cashier", "Juruwang"),
    ("Subtotal", "Subjumlah"),
    ("incl.", "termasuk"),
    ("TOTAL", "JUMLAH"),
    ("Tip", "Tip"),
    ("Rounding", "Pembundaran"),
    ("Paid", "Dibayar"),
    ("Points earned", "Mata diperoleh"),
    ("Points used", "Mata digunakan"),
    ("{} can't manage shifts.", "{} tidak boleh urus syif."),
    ("Amounts can't be negative.", "Jumlah tidak boleh negatif."),
    ("A shift is already open on this device.", "Syif sudah dibuka pada peranti ini."),
    ("Open a shift first.", "Buka syif dahulu."),
    ("Choose pay in or pay out.", "Pilih masuk tunai atau keluar tunai."),
    ("Enter an amount above zero.", "Masukkan jumlah lebih daripada sifar."),
    ("No shift is open.", "Tiada syif dibuka."),
    ("The time clock is turned off in Settings → Features.", "Jam waktu dimatikan di Tetapan → Ciri-ciri."),
    ("Enter your PIN.", "Masukkan PIN anda."),
    ("Enter the customer's name.", "Masukkan nama pelanggan."),
    ("Need an e-invoice? Scan this code this month.", "Perlukan e-invois? Imbas kod ini dalam bulan ini."),
];

/// Malay translations of the POS script's text (static/pos.js), sent to the browser with the menu data.
pub const MS_CLIENT: crate::i18n::Dict = &[
    ("+ Customer", "+ Pelanggan"),
    ("Actual cash in the drawer", "Tunai sebenar dalam laci"),
    ("Add", "Tambah"),
    ("All items", "Semua item"),
    ("All sales are sent.", "Semua jualan sudah dihantar."),
    ("Amount", "Jumlah"),
    ("An item on this sale is no longer on this till.", "Satu item dalam jualan ini sudah tiada di kaunter ini."),
    ("Apply", "Guna"),
    ("Approval code or reference (optional)", "Kod kelulusan atau rujukan (pilihan)"),
    ("Ask the customer to scan and pay {}.", "Minta pelanggan imbas dan bayar {}."),
    ("CANCELLED", "DIBATALKAN"),
    ("Cash in the drawer", "Tunai dalam laci"),
    ("Cash payments", "Bayaran tunai"),
    ("Cash refunds", "Bayaran balik tunai"),
    ("Cashier", "Juruwang"),
    ("Cashier: {}", "Juruwang: {}"),
    ("Change", "Baki"),
    ("Change: {}", "Baki: {}"),
    ("Charge", "Caj"),
    ("Charge {}", "Caj {}"),
    ("Choose how many of each item to refund. Money goes back to the original payment types.", "Pilih berapa banyak setiap item untuk dibayar balik. Wang dipulangkan kepada jenis bayaran asal."),
    ("Clear", "Kosongkan"),
    ("Clear this sale?", "Kosongkan jualan ini?"),
    ("Clock in/out", "Masuk/keluar kerja"),
    ("Clocked in", "Masuk kerja"),
    ("Clocked out", "Keluar kerja"),
    ("Close", "Tutup"),
    ("Close shift", "Tutup syif"),
    ("Comment", "Komen"),
    ("Comment (optional)", "Komen (pilihan)"),
    ("Complete sale", "Selesaikan jualan"),
    ("Current sale", "Jualan semasa"),
    ("Custom tip", "Tip lain"),
    ("Customer", "Pelanggan"),
    ("Delete held sale “{}”?", "Padam jualan ditahan “{}”?"),
    ("Discard it", "Buang"),
    ("Discounts", "Diskaun"),
    ("Discounts ({})", "Diskaun ({})"),
    ("Don't use", "Jangan guna"),
    ("Email", "E-mel"),
    ("Enter a price for {}.", "Masukkan harga untuk {}."),
    ("Expected cash", "Tunai dijangka"),
    ("Expected {}, counted {}, difference {}.", "Dijangka {}, dikira {}, perbezaan {}."),
    ("From {}", "Dari {}"),
    ("Held sales", "Jualan ditahan"),
    ("Held “{}”.", "Ditahan “{}”."),
    ("Hold", "Tahan"),
    ("Hold sale", "Tahan jualan"),
    ("Hold the current sale first?", "Tahan jualan semasa dahulu?"),
    ("Included tax", "Cukai termasuk"),
    ("Left to pay: {}", "Baki perlu dibayar: {}"),
    ("Less", "Kurang"),
    ("More", "Tambah satu"),
    ("Name", "Nama"),
    ("Name, phone, email or code", "Nama, telefon, e-mel atau kod"),
    ("Needs attention", "Perlu perhatian"),
    ("New customer", "Pelanggan baharu"),
    ("New sale", "Jualan baharu"),
    ("No customers found.", "Tiada pelanggan dijumpai."),
    ("No discounts yet. Add them in the back office under Items → Discounts.", "Belum ada diskaun. Tambahkannya di pejabat belakang di Item → Diskaun."),
    ("No held sales.", "Tiada jualan ditahan."),
    ("No internet connection.", "Tiada sambungan internet."),
    ("No item with barcode or SKU {}.", "Tiada item dengan kod bar atau SKU {}."),
    ("No items match.", "Tiada item sepadan."),
    ("No items yet. Add items in the back office.", "Belum ada item. Tambah item di pejabat belakang."),
    ("No receipts.", "Tiada resit."),
    ("No tip", "Tiada tip"),
    ("Note", "Nota"),
    ("OK", "OK"),
    ("Offline", "Luar talian"),
    ("Offline sales", "Jualan luar talian"),
    ("Older receipts need an internet connection.", "Resit lama memerlukan sambungan internet."),
    ("Only {} of {} in stock.", "Hanya {} {} dalam stok."),
    ("Open shift", "Buka syif"),
    ("Opened {} by {}", "Dibuka {} oleh {}"),
    ("Paid", "Dibayar"),
    ("Paid in", "Tunai masuk"),
    ("Paid out", "Tunai keluar"),
    ("Pay in", "Masuk tunai"),
    ("Pay in / pay out", "Masuk / keluar tunai"),
    ("Pay out", "Keluar tunai"),
    ("Payment is short by {}.", "Bayaran kurang sebanyak {}."),
    ("Payment received", "Bayaran diterima"),
    ("Phone", "Telefon"),
    ("Points to earn", "Mata akan diperoleh"),
    ("Points to use (as money)", "Mata untuk digunakan (sebagai wang)"),
    ("Price", "Harga"),
    ("Print", "Cetak"),
    ("Print receipt", "Cetak resit"),
    ("Printer", "Pencetak"),
    ("Problem", "Masalah"),
    ("Quantity", "Kuantiti"),
    ("Receipt", "Resit"),
    ("Receipt #{}", "Resit #{}"),
    ("Receipt number", "Nombor resit"),
    ("Receipts", "Resit"),
    ("Refund", "Bayaran balik"),
    ("Refund done", "Bayaran balik selesai"),
    ("Refunded {} on receipt #{}.", "Dibayar balik {} pada resit #{}."),
    ("Remove", "Buang"),
    ("Remove from sale", "Buang dari jualan"),
    ("Request failed ({})", "Permintaan gagal ({})"),
    ("Retry", "Cuba lagi"),
    ("Rounding", "Pembundaran"),
    ("Sale complete", "Jualan selesai"),
    ("Sale {}", "Jualan {}"),
    ("Save", "Simpan"),
    ("Saved on this device without internet. It will be sent automatically when the connection is back.", "Disimpan pada peranti ini tanpa internet. Ia akan dihantar secara automatik apabila sambungan pulih."),
    ("Scan a barcode or tap items to add them.", "Imbas kod bar atau ketik item untuk menambahnya."),
    ("Send now", "Hantar sekarang"),
    ("Shift", "Syif"),
    ("Shift closed", "Syif ditutup"),
    ("Shift open", "Syif dibuka"),
    ("Shift opened.", "Syif telah dibuka."),
    ("Sign in again to send offline sales.", "Log masuk semula untuk menghantar jualan luar talian."),
    ("Signed out", "Telah log keluar"),
    ("Starting cash", "Tunai permulaan"),
    ("Subtotal", "Subjumlah"),
    ("Switch cashier", "Tukar juruwang"),
    ("Tax", "Cukai"),
    ("The sale is empty.", "Jualan kosong."),
    ("These sales were taken without internet. They are kept on this device until the server records them.", "Jualan ini dibuat tanpa internet. Ia disimpan pada peranti ini sehingga pelayan merekodkannya."),
    ("This device is out of storage for offline sales.", "Peranti ini kehabisan ruang untuk jualan luar talian."),
    ("Tip", "Tip"),
    ("To pay", "Perlu dibayar"),
    ("Total", "Jumlah"),
    ("Use", "Guna"),
    ("Use points", "Guna mata"),
    ("Variable", "Berubah-ubah"),
    ("Waiting to send", "Menunggu untuk dihantar"),
    ("Weight / quantity", "Berat / kuantiti"),
    ("cancelled", "dibatalkan"),
    ("e.g. no ice", "cth. tanpa ais"),
    ("earned {} in points", "memperoleh {} mata"),
    ("offline", "luar talian"),
    ("refunded {}", "dibayar balik {}"),
    ("restricted", "terhad"),
    ("up to {}", "sehingga {}"),
    ("{} clocked in at {}.", "{} masuk kerja pada {}."),
    ("{} clocked out at {} (worked {}).", "{} keluar kerja pada {} (bekerja {})."),
    ("{} has {} in points.", "{} mempunyai {} mata."),
    ("{} items in this sale are no longer sold here.", "{} item dalam jualan ini tidak lagi dijual di sini."),
    ("{} need attention", "{} perlu perhatian"),
    ("{} offline sales sent.", "{} jualan luar talian dihantar."),
    ("{} to send", "{} untuk dihantar"),
];
