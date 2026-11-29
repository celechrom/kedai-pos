//! Browser POS: device picker, the selling screen (static/pos.js) and its JSON endpoints:
//! menu data, quotes, sales, refunds, receipts, shifts, time clock and quick customer lookup.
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
        .route("/pos/shift", get(shift_status))
        .route("/pos/shift/open", post(shift_open))
        .route("/pos/shift/move", post(shift_move))
        .route("/pos/shift/close", post(shift_close))
        .route("/pos/clock", post(clock))
        .route("/pos/customers", get(cust_search).post(cust_create))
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
                PosError(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong. Try again.".into())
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

fn forbidden(msg: &str) -> PosError {
    PosError(StatusCode::FORBIDDEN, msg.into())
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
    .ok_or_else(|| PosError(StatusCode::NOT_FOUND, "Unknown POS device.".into()))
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
            .ok_or_else(|| forbidden("Wrong PIN."))?,
        None => sqlx::query_as::<_, Actor>(&format!("{base} AND e.id = ?"))
            .bind(ctx.business_id)
            .bind(ctx.employee_id)
            .fetch_optional(&st.db)
            .await?
            .ok_or_else(|| forbidden("Your account is inactive."))?,
    };
    if !(a.is_owner || a.pos_access) {
        return Err(forbidden(&format!("{} doesn't have POS access.", a.name)));
    }
    if !a.is_owner && !a.all_stores {
        let ok: Option<i64> = sqlx::query_scalar("SELECT store_id FROM employee_stores WHERE employee_id = ? AND store_id = ?")
            .bind(a.id)
            .bind(store_id)
            .fetch_optional(&st.db)
            .await?;
        if ok.is_none() {
            return Err(forbidden(&format!("{} can't work in this store.", a.name)));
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
            "Choose a POS device",
            html! {
                h1 { "Choose a POS device" }
                @if devices.is_empty() { p { "There are no POS devices. " a href="/settings/devices/new" { "Add one" } } }
                div.stack style="display:grid;gap:8px" {
                    @for (id, name, store) in &devices { a.btn href=(format!("/pos?device={id}")) { (name) " · " (store) } }
                }
                p { a href="/" { "← Back office" } }
            },
        )
        .into_response();
    };
    Html(
        html! {
            (DOCTYPE)
            html lang="en" {
                head {
                    meta charset="utf-8";
                    meta name="viewport" content="width=device-width, initial-scale=1";
                    title { "POS · Kedai" }
                    link rel="stylesheet" href="/static/app.css";
                }
                body.pos {
                    header.topbar {
                        a.brand href="/" title="Back office" { span.logo { "K" } }
                        strong #pos-title { "POS" }
                        span.biz #pos-who {}
                        span.spacer {}
                        span #pos-shift {}
                        button.btn.small type="button" #btn-clock { "Clock in/out" }
                        button.btn.small type="button" #btn-receipts { "Receipts" }
                        button.btn.small type="button" #btn-shift { "Shift" }
                        button.btn.small type="button" #btn-pin { "Switch cashier" }
                    }
                    div.pos-shell {
                        section.pos-main {
                            div.toolbar style="margin:0" {
                                input #pos-search type="search" placeholder="Search or scan barcode" style="flex:1;min-width:160px";
                            }
                            div.pos-cats #pos-cats {}
                            div.pos-grid #pos-grid {}
                        }
                        aside.pos-ticket {
                            header {
                                div style="display:flex;gap:8px" {
                                    button.btn style="flex:1" type="button" #btn-customer { "+ Customer" }
                                    select #pos-dining style="flex:1" {}
                                }
                            }
                            div.pos-lines #pos-lines {}
                            div.pos-totals #pos-totals {}
                            div.pos-pay {
                                div style="display:flex;gap:8px" {
                                    button.btn style="flex:1" type="button" #btn-discount { "Discounts" }
                                    button.btn style="flex:1" type="button" #btn-clear { "Clear" }
                                }
                                button.btn.primary type="button" #btn-charge { "Charge" }
                            }
                        }
                    }
                    dialog #dlg {}
                    script { (maud::PreEscaped(format!("window.KEDAI_POS={};", json!({ "device": dev })))) }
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

async fn pos_data(ctx: Ctx, State(st): State<AppState>, Query(q): Query<DeviceQ>) -> PosResult<Json<Value>> {
    ctx.require_pos().map_err(|_| forbidden("No POS access."))?;
    let dev = device(&st, &ctx, q.device.unwrap_or(0)).await?;
    let b = &ctx.biz;
    let cats: Vec<(i64, String, String)> = sqlx::query_as("SELECT id, name, color FROM categories WHERE business_id = ? ORDER BY name")
        .bind(ctx.business_id)
        .fetch_all(&st.db)
        .await?;
    let items: Vec<(i64, String, String, Option<i64>, String, bool)> = sqlx::query_as(
        "SELECT id, name, color, category_id, sold_by, track_stock FROM items WHERE business_id = ? AND deleted = 0 ORDER BY name",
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
    let pays: Vec<(i64, String, String)> = sqlx::query_as("SELECT id, name, method FROM payment_types WHERE business_id = ? ORDER BY sort, id")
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

    let items_json: Vec<Value> = items
        .iter()
        .filter_map(|(id, name, color, cat, sold_by, track)| {
            let vs: Vec<Value> = variants
                .iter()
                .filter(|v| v.item_id == *id)
                .map(|v| {
                    json!({ "id": v.id, "label": variant_label(&v.opt1, &v.opt2, &v.opt3), "sku": v.sku, "barcode": v.barcode,
                            "price": v.price, "in_stock": v.in_stock })
                })
                .collect();
            if vs.is_empty() {
                return None;
            }
            let mids: Vec<i64> = item_mods.iter().filter(|m| m.0 == *id).map(|m| m.1).collect();
            Some(json!({ "id": id, "name": name, "color": color, "category_id": cat, "sold_by": sold_by, "track_stock": track,
                         "modifier_ids": mids, "variants": vs }))
        })
        .collect();
    Ok(Json(json!({
        "business": { "name": b.name, "currency_symbol": b.currency_symbol, "decimals": b.currency_decimals,
                      "loyalty_percent": b.loyalty_percent, "feat_shifts": b.feat_shifts, "feat_timeclock": b.feat_timeclock,
                      "feat_dining_options": b.feat_dining_options, "feat_negative_stock_alerts": b.feat_negative_stock_alerts },
        "store": { "id": dev.store_id, "name": dev.store },
        "device": { "id": dev.id, "name": dev.name },
        "employee": { "id": ctx.employee_id, "name": ctx.name },
        "categories": cats.iter().map(|(id, n, c)| json!({ "id": id, "name": n, "color": c })).collect::<Vec<_>>(),
        "items": items_json,
        "modifiers": mods.iter().map(|(id, n)| json!({ "id": id, "name": n,
            "options": opts.iter().filter(|o| o.1 == *id).map(|o| json!({ "id": o.0, "name": o.2, "price": o.3 })).collect::<Vec<_>>() })).collect::<Vec<_>>(),
        "discounts": discounts.iter().map(|(id, n, k, v, r)| json!({ "id": id, "name": n, "kind": k, "value": v, "restricted": r })).collect::<Vec<_>>(),
        "payment_types": pays.iter().map(|(id, n, m)| json!({ "id": id, "name": n, "method": m })).collect::<Vec<_>>(),
        "dining_options": dining.iter().map(|(id, n)| json!({ "id": id, "name": n })).collect::<Vec<_>>(),
    })))
}

#[derive(Deserialize)]
struct PinIn {
    device_id: i64,
    pin: String,
}

async fn pin_check(ctx: Ctx, State(st): State<AppState>, Json(b): Json<PinIn>) -> PosResult<Json<Value>> {
    ctx.require_pos().map_err(|_| forbidden("No POS access."))?;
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
    sale: sales::SaleInput,
}

async fn prepare(st: &AppState, ctx: &Ctx, b: &mut SaleIn) -> PosResult<Actor> {
    ctx.require_pos().map_err(|_| forbidden("No POS access."))?;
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
            return Err(forbidden(&format!("{} can't apply restricted discounts.", a.name)));
        }
    }
    Ok(a)
}

async fn pos_quote(ctx: Ctx, State(st): State<AppState>, Json(mut b): Json<SaleIn>) -> PosResult<Json<sales::SaleResult>> {
    let a = prepare(&st, &ctx, &mut b).await?;
    if b.sale.lines.is_empty() {
        return Ok(Json(sales::SaleResult::default()));
    }
    let mut conn = st.db.acquire().await?;
    let r = sales::record_sale(&mut conn, ctx.business_id, a.id, &b.sale, Mode::Quote).await?;
    Ok(Json(r))
}

async fn pos_sale(ctx: Ctx, State(st): State<AppState>, Json(mut b): Json<SaleIn>) -> PosResult<Json<sales::SaleResult>> {
    let a = prepare(&st, &ctx, &mut b).await?;
    let mut tx = st.db.begin().await?;
    let r = sales::record_sale(&mut tx, ctx.business_id, a.id, &b.sale, Mode::Commit).await?;
    tx.commit().await?;
    webhooks::fire(&st, ctx.business_id, "receipts.created", json!({ "receipt_id": r.receipt_id, "number": r.number, "kind": "sale", "total": r.total }));
    if let Some(c) = b.sale.customer_id {
        webhooks::fire(&st, ctx.business_id, "customers.updated", json!({ "customer_id": c }));
    }
    Ok(Json(r))
}

// ---------------- receipts + refunds ----------------

#[derive(Deserialize)]
struct ReceiptsQ {
    device: i64,
    #[serde(default)]
    q: String,
}

async fn pos_receipts(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ReceiptsQ>) -> PosResult<Json<Value>> {
    ctx.require_pos().map_err(|_| forbidden("No POS access."))?;
    let dev = device(&st, &ctx, q.device).await?;
    let rows: Vec<(i64, String, String, i64, i64, Option<String>, bool)> = sqlx::query_as(
        "SELECT r.id, r.number, r.kind, r.created_at, r.total, c.name, r.cancelled FROM receipts r \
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

async fn receipt_json(st: &AppState, ctx: &Ctx, id: i64) -> PosResult<Value> {
    let r: Option<(i64, String, String, i64, i64, i64, i64, i64, i64, i64, i64, Option<String>, String, bool, Option<i64>)> = sqlx::query_as(
        "SELECT r.id, r.number, r.kind, r.created_at, r.gross, r.discount, r.tax_added, r.tax_included, r.total, r.points_earned, \
                r.points_redeemed, c.name, e.name, r.cancelled, r.refund_of \
         FROM receipts r JOIN employees e ON e.id = r.employee_id LEFT JOIN customers c ON c.id = r.customer_id \
         WHERE r.id = ? AND r.business_id = ?",
    )
    .bind(id)
    .bind(ctx.business_id)
    .fetch_optional(&st.db)
    .await?;
    let Some((rid, number, kind, at, gross, discount, tax_added, tax_included, total, earned, redeemed, cust, emp, cancelled, refund_of)) = r else {
        return Err(PosError(StatusCode::NOT_FOUND, "Receipt not found.".into()));
    };
    let lines: Vec<(i64, String, String, f64, f64, i64, i64)> = sqlx::query_as(
        "SELECT id, name, variant_name, quantity, refunded_qty, unit_price, net FROM receipt_lines WHERE receipt_id = ? ORDER BY id",
    )
    .bind(rid)
    .fetch_all(&st.db)
    .await?;
    let mods: Vec<(i64, String)> = sqlx::query_as("SELECT line_id, name FROM receipt_line_modifiers WHERE receipt_id = ?").bind(rid).fetch_all(&st.db).await?;
    let pays: Vec<(String, i64)> = sqlx::query_as("SELECT name, amount FROM receipt_payments WHERE receipt_id = ?").bind(rid).fetch_all(&st.db).await?;
    let refunds: Vec<(i64, String)> = sqlx::query_as("SELECT id, number FROM receipts WHERE refund_of = ? AND cancelled = 0").bind(rid).fetch_all(&st.db).await?;
    Ok(json!({
        "id": rid, "number": number, "kind": kind, "at": ctx.dt(at), "gross": gross, "discount": discount, "tax_added": tax_added,
        "tax_included": tax_included, "total": total, "points_earned": earned, "points_redeemed": redeemed, "customer": cust,
        "employee": emp, "cancelled": cancelled, "refund_of": refund_of,
        "lines": lines.iter().map(|(lid, n, v, q, rq, up, net)| json!({ "id": lid, "name": n, "variant": v, "quantity": q,
            "refunded": rq, "unit_price": up, "net": net,
            "modifiers": mods.iter().filter(|m| m.0 == *lid).map(|m| m.1.clone()).collect::<Vec<_>>() })).collect::<Vec<_>>(),
        "payments": pays.iter().map(|(n, a)| json!({ "name": n, "amount": a })).collect::<Vec<_>>(),
        "refunds": refunds.iter().map(|(id, n)| json!({ "id": id, "number": n })).collect::<Vec<_>>(),
    }))
}

async fn pos_receipt(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> PosResult<Json<Value>> {
    ctx.require_pos().map_err(|_| forbidden("No POS access."))?;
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
    ctx.require_pos().map_err(|_| forbidden("No POS access."))?;
    let dev = device(&st, &ctx, b.device_id).await?;
    let a = actor(&st, &ctx, b.pin.as_deref(), dev.store_id).await?;
    if !a.can("pos_refund") {
        return Err(forbidden(&format!("{} can't issue refunds.", a.name)));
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
    Html(
        html! {
            (DOCTYPE)
            html lang="en" { head {
                meta charset="utf-8"; title { "Receipt " (r["number"].as_str().unwrap_or("")) }
                style { "body{font:13px/1.4 ui-monospace,Menlo,monospace;max-width:300px;margin:12px auto;color:#000;background:#fff}\
                         .c{text-align:center}.r{display:flex;justify-content:space-between;gap:8px}hr{border:0;border-top:1px dashed #000}\
                         .b{font-weight:700}.m{color:#444;padding-left:10px}@media print{.np{display:none}}" }
            }
            body {
                @if !b.receipt_header.is_empty() { p.c { (b.receipt_header) } }
                @if let Some((n, a, p)) = &store { p.c { strong { (n) } br; (a) @if !p.is_empty() { br; (p) } } }
                p.c.b { @if r["kind"] == "refund" { "REFUND " } "#" (r["number"].as_str().unwrap_or("")) @if r["cancelled"] == true { " (CANCELLED)" } }
                p { (r["at"].as_str().unwrap_or("")) br; "Cashier: " (r["employee"].as_str().unwrap_or(""))
                    @if b.receipt_show_customer { @if let Some(c) = r["customer"].as_str() { br; "Customer: " (c) } } }
                hr;
                @for l in r["lines"].as_array().into_iter().flatten() {
                    div.r { span { (l["name"].as_str().unwrap_or("")) @if l["variant"].as_str().map(|s| !s.is_empty()).unwrap_or(false) { " (" (l["variant"].as_str().unwrap_or("")) ")" } }
                        span { (ctx.money(l["net"].as_i64().unwrap_or(0))) } }
                    div.m { (money::fmt_qty(l["quantity"].as_f64().unwrap_or(0.0))) " × " (ctx.money(l["unit_price"].as_i64().unwrap_or(0))) }
                    @for md in l["modifiers"].as_array().into_iter().flatten() { div.m { "+ " (md.as_str().unwrap_or("")) } }
                }
                @if b.receipt_show_notes { @for (n, note) in &notes { div.m { (n) ": " (note) } } }
                hr;
                div.r { span { "Subtotal" } span { (m("gross")) } }
                @if r["discount"].as_i64().unwrap_or(0) > 0 { div.r { span { "Discounts" } span { "-" (m("discount")) } } }
                @for (n, rate, kind, amt) in &taxes { div.r { span { (n) " " (money::fmt_pct(*rate)) "%" @if kind == "included" { " (incl.)" } } span { (ctx.money(*amt)) } } }
                div.r.b { span { "TOTAL" } span { (m("total")) } }
                @for p in r["payments"].as_array().into_iter().flatten() { div.r { span { (p["name"].as_str().unwrap_or("")) } span { (ctx.money(p["amount"].as_i64().unwrap_or(0))) } } }
                @if b.receipt_show_customer && r["customer"].is_string() {
                    hr;
                    @if r["points_earned"].as_i64().unwrap_or(0) > 0 { div.r { span { "Points earned" } span { (m("points_earned")) } } }
                    @if r["points_redeemed"].as_i64().unwrap_or(0) > 0 { div.r { span { "Points used" } span { (m("points_redeemed")) } } }
                }
                @if !b.receipt_footer.is_empty() { hr; p.c { (b.receipt_footer) } }
                p.c.np { button onclick="window.print()" { "Print" } " " button onclick="window.close()" { "Close" } }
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
    ctx.require_pos().map_err(|_| forbidden("No POS access."))?;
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
    ctx.require_pos().map_err(|_| forbidden("No POS access."))?;
    let dev = device(st, ctx, b.device_id).await?;
    let a = actor(st, ctx, b.pin.as_deref(), dev.store_id).await?;
    if !a.can("pos_shift") {
        return Err(forbidden(&format!("{} can't manage shifts.", a.name)));
    }
    if b.amount < 0 {
        return Err(err("Amounts can't be negative."));
    }
    Ok((dev, a))
}

async fn shift_open(ctx: Ctx, State(st): State<AppState>, Json(b): Json<ShiftIn>) -> PosResult<Json<Value>> {
    let (dev, a) = shift_actor(&st, &ctx, &b).await?;
    if shift_info(&st, &ctx, &dev).await?["open"] == true {
        return Err(err("A shift is already open on this device."));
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
    let Some(sid) = info["id"].as_i64() else { return Err(err("Open a shift first.")) };
    if b.kind != "pay_in" && b.kind != "pay_out" {
        return Err(err("Choose pay in or pay out."));
    }
    if b.amount <= 0 {
        return Err(err("Enter an amount above zero."));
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
    let Some(sid) = info["id"].as_i64() else { return Err(err("No shift is open.")) };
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
    ctx.require_pos().map_err(|_| forbidden("No POS access."))?;
    if !ctx.biz.feat_timeclock {
        return Err(err("The time clock is turned off in Settings → Features."));
    }
    let dev = device(&st, &ctx, b.device_id).await?;
    if b.pin.trim().is_empty() {
        return Err(err("Enter your PIN."));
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
    ctx.require_pos().map_err(|_| forbidden("No POS access."))?;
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
    ctx.require_pos().map_err(|_| forbidden("No POS access."))?;
    if b.name.trim().is_empty() {
        return Err(err("Enter the customer's name."));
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
