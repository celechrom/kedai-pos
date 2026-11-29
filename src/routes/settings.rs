//! Settings: features, payment types, loyalty, taxes, receipt, dining options, stores, POS devices, account.

use axum::{
    extract::{Path, State},
    response::{Html, Redirect},
    routing::{get, post},
    Router,
};
use axum_extra::extract::Form;
use maud::html;
use serde::Deserialize;

use crate::{
    auth::{self, Ctx},
    db,
    error::{bad, AppError, AppResult},
    money,
    state::AppState,
    timeutil, ui,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/settings", get(|| async { Redirect::to("/settings/features") }))
        .route("/settings/features", get(features).post(features_save))
        .route("/settings/payment-types", get(pay_list))
        .route("/settings/payment-types/new", get(pay_new).post(pay_create))
        .route("/settings/payment-types/{id}", get(pay_edit).post(pay_update))
        .route("/settings/payment-types/{id}/delete", post(pay_delete))
        .route("/settings/loyalty", get(loyalty).post(loyalty_save))
        .route("/settings/taxes", get(tax_list))
        .route("/settings/taxes/new", get(tax_new).post(tax_create))
        .route("/settings/taxes/{id}", get(tax_edit).post(tax_update))
        .route("/settings/taxes/{id}/delete", post(tax_delete))
        .route("/settings/receipt", get(receipt).post(receipt_save))
        .route("/settings/dining", get(dining_list))
        .route("/settings/dining/new", get(dining_new).post(dining_create))
        .route("/settings/dining/{id}", get(dining_edit).post(dining_update))
        .route("/settings/dining/{id}/delete", post(dining_delete))
        .route("/settings/stores", get(store_list))
        .route("/settings/stores/new", get(store_new).post(store_create))
        .route("/settings/stores/{id}", get(store_edit).post(store_update))
        .route("/settings/stores/{id}/delete", post(store_delete))
        .route("/settings/devices", get(device_list))
        .route("/settings/devices/new", get(device_new).post(device_create))
        .route("/settings/devices/{id}", get(device_edit).post(device_update))
        .route("/settings/devices/{id}/delete", post(device_delete))
        .route("/settings/account", get(account).post(account_save))
        .route("/settings/account/password", post(password_save))
}

fn on(v: &Option<String>) -> bool {
    v.is_some()
}

// ---------------- features ----------------

async fn features(ctx: Ctx) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let b = &ctx.biz;
    let toggle = |name: &str, label: &str, help: &str, checked: bool| {
        html! {
            label.check.card {
                input type="checkbox" name=(name) checked[checked];
                span { strong { (label) } br; span.muted { (help) } }
            }
        }
    };
    Ok(ui::page(&ctx, "Features", "/settings/features", html! {
        form.stack method="post" {
            (toggle("feat_shifts", "Shifts", "Track cash in the drawer per shift. Sales need an open shift.", b.feat_shifts))
            (toggle("feat_timeclock", "Time clock", "Employees clock in and out at the POS with their PIN.", b.feat_timeclock))
            (toggle("feat_dining_options", "Dining options", "Mark orders as dine in, takeout or delivery.", b.feat_dining_options))
            (toggle("feat_low_stock_alerts", "Low stock notifications", "Highlight items at or below their low-stock level.", b.feat_low_stock_alerts))
            (toggle("feat_negative_stock_alerts", "Negative stock alerts", "Warn at the POS when a sale would take stock below zero.", b.feat_negative_stock_alerts))
            div.form-actions { button.btn.primary type="submit" { "Save" } }
        }
    }))
}

#[derive(Deserialize)]
struct FeaturesForm {
    feat_shifts: Option<String>,
    feat_timeclock: Option<String>,
    feat_dining_options: Option<String>,
    feat_low_stock_alerts: Option<String>,
    feat_negative_stock_alerts: Option<String>,
}

async fn features_save(ctx: Ctx, State(st): State<AppState>, Form(f): Form<FeaturesForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    sqlx::query(
        "UPDATE businesses SET feat_shifts = ?, feat_timeclock = ?, feat_dining_options = ?, feat_low_stock_alerts = ?, \
         feat_negative_stock_alerts = ? WHERE id = ?",
    )
    .bind(on(&f.feat_shifts))
    .bind(on(&f.feat_timeclock))
    .bind(on(&f.feat_dining_options))
    .bind(on(&f.feat_low_stock_alerts))
    .bind(on(&f.feat_negative_stock_alerts))
    .bind(ctx.business_id)
    .execute(&st.db)
    .await?;
    Ok(Redirect::to("/settings/features"))
}

// ---------------- payment types ----------------

const METHODS: &[(&str, &str)] = &[("cash", "Cash"), ("card", "Card"), ("check", "Check"), ("other", "Other")];

#[derive(sqlx::FromRow)]
struct PayType {
    id: i64,
    name: String,
    method: String,
    sort: i64,
}

async fn pay_list(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let rows = sqlx::query_as::<_, PayType>("SELECT id, name, method, sort FROM payment_types WHERE business_id = ? ORDER BY sort, id")
        .bind(ctx.business_id)
        .fetch_all(&st.db)
        .await?;
    Ok(ui::page(&ctx, "Payment types", "/settings/payment-types", html! {
        div.toolbar { span.spacer {} a.btn.primary href="/settings/payment-types/new" { "+ Add payment type" } }
        @if rows.is_empty() { (ui::empty("No payment types yet.", Some(("Add payment type", "/settings/payment-types/new")))) }
        @else {
            div.table-wrap { table.data {
                thead { tr { th { "Name" } th { "Method" } th.num { "Order" } } }
                tbody { @for r in &rows { tr {
                    td { a href=(format!("/settings/payment-types/{}", r.id)) { (r.name) } }
                    td { (METHODS.iter().find(|m| m.0 == r.method).map(|m| m.1).unwrap_or("Other")) }
                    td.num { (r.sort) }
                } } }
            } }
        }
    }))
}

fn pay_form(ctx: &Ctx, p: Option<&PayType>) -> Html<String> {
    let title = if p.is_some() { "Edit payment type" } else { "New payment type" };
    let action = p.map(|p| format!("/settings/payment-types/{}", p.id)).unwrap_or("/settings/payment-types/new".into());
    ui::page(ctx, title, "/settings/payment-types", html! {
        form.stack method="post" action=(action) {
            div.grid3 {
                label.field { span { "Name" } input name="name" value=(p.map(|p| p.name.as_str()).unwrap_or("")) required autofocus; }
                label.field { span { "Method" } select name="method" {
                    @for (k, l) in METHODS { option value=(k) selected[p.map(|p| p.method == *k).unwrap_or(false)] { (l) } }
                } }
                label.field { span { "Order" } input type="number" name="sort" value=(p.map(|p| p.sort).unwrap_or(0)); }
            }
            p.muted { "Cash payments can be more than the amount due; the POS gives change. Other methods must match it." }
            div.form-actions { button.btn.primary type="submit" { "Save" } a.btn href="/settings/payment-types" { "Cancel" } }
        }
        @if let Some(p) = p { p { (ui::post_button(&format!("/settings/payment-types/{}/delete", p.id), "Delete payment type", "danger", Some("Delete this payment type?"))) } }
    })
}

#[derive(Deserialize)]
struct PayForm {
    name: String,
    method: String,
    sort: Option<String>,
}

fn pay_clean(f: &PayForm) -> AppResult<(String, String, i64)> {
    let name = f.name.trim().to_string();
    if name.is_empty() {
        return Err(bad("Give the payment type a name."));
    }
    let method = if METHODS.iter().any(|m| m.0 == f.method) { f.method.clone() } else { "other".into() };
    Ok((name, method, f.sort.as_deref().and_then(|s| s.trim().parse().ok()).unwrap_or(0)))
}

async fn pay_new(ctx: Ctx) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    Ok(pay_form(&ctx, None))
}

async fn pay_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<PayForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    let (name, method, sort) = pay_clean(&f)?;
    sqlx::query("INSERT INTO payment_types (business_id, name, method, sort) VALUES (?,?,?,?)")
        .bind(ctx.business_id)
        .bind(name)
        .bind(method)
        .bind(sort)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/settings/payment-types"))
}

async fn load_pay(st: &AppState, ctx: &Ctx, id: i64) -> AppResult<PayType> {
    sqlx::query_as::<_, PayType>("SELECT id, name, method, sort FROM payment_types WHERE id = ? AND business_id = ?")
        .bind(id)
        .bind(ctx.business_id)
        .fetch_optional(&st.db)
        .await?
        .ok_or(AppError::NotFound)
}

async fn pay_edit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let p = load_pay(&st, &ctx, id).await?;
    Ok(pay_form(&ctx, Some(&p)))
}

async fn pay_update(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<PayForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    load_pay(&st, &ctx, id).await?;
    let (name, method, sort) = pay_clean(&f)?;
    sqlx::query("UPDATE payment_types SET name = ?, method = ?, sort = ? WHERE id = ?")
        .bind(name)
        .bind(method)
        .bind(sort)
        .bind(id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/settings/payment-types"))
}

async fn pay_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    load_pay(&st, &ctx, id).await?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM payment_types WHERE business_id = ?")
        .bind(ctx.business_id)
        .fetch_one(&st.db)
        .await?;
    if count <= 1 {
        return Err(bad("Keep at least one payment type."));
    }
    // receipts keep the payment name and method, so history is unaffected
    sqlx::query("DELETE FROM payment_types WHERE id = ?").bind(id).execute(&st.db).await?;
    Ok(Redirect::to("/settings/payment-types"))
}

// ---------------- loyalty ----------------

async fn loyalty(ctx: Ctx) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let pct = ctx.biz.loyalty_percent;
    Ok(ui::page(&ctx, "Loyalty", "/settings/loyalty", html! {
        form.stack method="post" {
            div.card {
                p { "Customers earn points worth a percentage of what they pay. One point is worth one "
                    (if ctx.decimals() > 0 { "cent/sen" } else { "unit" }) " of " (ctx.biz.currency_symbol)
                    ", and points can be spent at the POS like money." }
                label.field { span { "Points earned (% of the amount paid)" }
                    input type="number" name="percent" step="0.01" min="0" max="100" value=(money::fmt_pct(pct)); }
                p.muted { "Set to 0 to turn loyalty off. Example: at 5%, a " (ctx.money(10000)) " sale earns " (ctx.money(500)) " in points." }
            }
            div.form-actions { button.btn.primary type="submit" { "Save" } }
        }
    }))
}

#[derive(Deserialize)]
struct LoyaltyForm {
    percent: String,
}

async fn loyalty_save(ctx: Ctx, State(st): State<AppState>, Form(f): Form<LoyaltyForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    let pct = money::parse_qty(&f.percent).unwrap_or(0.0);
    if !(0.0..=100.0).contains(&pct) {
        return Err(bad("The loyalty percentage must be between 0 and 100."));
    }
    sqlx::query("UPDATE businesses SET loyalty_percent = ? WHERE id = ?").bind(pct).bind(ctx.business_id).execute(&st.db).await?;
    Ok(Redirect::to("/settings/loyalty"))
}

// ---------------- taxes ----------------

#[derive(sqlx::FromRow)]
struct Tax {
    id: i64,
    name: String,
    rate: f64,
    kind: String,
    items: i64,
}

async fn tax_list(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let rows = sqlx::query_as::<_, Tax>(
        "SELECT t.id, t.name, t.rate, t.kind, (SELECT COUNT(*) FROM item_taxes it WHERE it.tax_id = t.id) AS items \
         FROM taxes t WHERE t.business_id = ? ORDER BY t.name",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    Ok(ui::page(&ctx, "Taxes", "/settings/taxes", html! {
        div.toolbar { span.spacer {} a.btn.primary href="/settings/taxes/new" { "+ Add tax" } }
        @if rows.is_empty() { (ui::empty("No taxes yet. Add one, then pick it on your items.", Some(("Add tax", "/settings/taxes/new")))) }
        @else {
            div.table-wrap { table.data {
                thead { tr { th { "Name" } th.num { "Rate" } th { "Type" } th.num { "Items" } } }
                tbody { @for t in &rows { tr {
                    td { a href=(format!("/settings/taxes/{}", t.id)) { (t.name) } }
                    td.num { (money::fmt_pct(t.rate)) "%" }
                    td { @if t.kind == "included" { "Included in the price" } @else { "Added to the price" } }
                    td.num { (t.items) }
                } } }
            } }
        }
    }))
}

async fn tax_form(st: &AppState, ctx: &Ctx, t: Option<&Tax>) -> AppResult<Html<String>> {
    let title = if t.is_some() { "Edit tax" } else { "New tax" };
    let action = t.map(|t| format!("/settings/taxes/{}", t.id)).unwrap_or("/settings/taxes/new".into());
    let items: Vec<(i64, String, bool)> = sqlx::query_as(
        "SELECT i.id, i.name, EXISTS(SELECT 1 FROM item_taxes it WHERE it.item_id = i.id AND it.tax_id = ?) \
         FROM items i WHERE i.business_id = ? AND i.deleted = 0 ORDER BY i.name",
    )
    .bind(t.map(|t| t.id).unwrap_or(0))
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    Ok(ui::page(ctx, title, "/settings/taxes", html! {
        form.stack method="post" action=(action) {
            div.grid3 {
                label.field { span { "Name" } input name="name" value=(t.map(|t| t.name.as_str()).unwrap_or("")) required autofocus; }
                label.field { span { "Rate (%)" } input type="number" step="0.001" min="0" name="rate" value=(t.map(|t| money::fmt_pct(t.rate)).unwrap_or_default()) required; }
                label.field { span { "Type" } select name="kind" {
                    option value="added" selected[t.map(|t| t.kind == "added").unwrap_or(true)] { "Added to the price" }
                    option value="included" selected[t.map(|t| t.kind == "included").unwrap_or(false)] { "Included in the price" }
                } }
            }
            div.card {
                h2 { "Apply to items" }
                @if items.is_empty() { p.muted { "No items yet." } }
                @else {
                    label.check { input type="checkbox" data-check-all="item_ids"; strong { "All items" } }
                    div.grid3 { @for (id, name, checked) in &items {
                        label.check { input type="checkbox" name="item_ids" value=(id) checked[*checked]; (name) }
                    } }
                }
            }
            div.form-actions { button.btn.primary type="submit" { "Save" } a.btn href="/settings/taxes" { "Cancel" } }
        }
        @if let Some(t) = t { p { (ui::post_button(&format!("/settings/taxes/{}/delete", t.id), "Delete tax", "danger", Some("Delete this tax? Items stop charging it."))) } }
        script { (ui::raw("document.querySelectorAll('[data-check-all]').forEach(function(a){a.addEventListener('change',function(){document.querySelectorAll('input[name='+a.dataset.checkAll+']').forEach(function(c){c.checked=a.checked})})})")) }
    }))
}

#[derive(Deserialize)]
struct TaxForm {
    name: String,
    rate: String,
    kind: String,
    #[serde(default)]
    item_ids: Vec<i64>,
}

async fn tax_save(st: &AppState, ctx: &Ctx, id: Option<i64>, f: &TaxForm) -> AppResult<()> {
    let name = f.name.trim();
    if name.is_empty() {
        return Err(bad("Give the tax a name."));
    }
    let Some(rate) = money::parse_qty(&f.rate).filter(|r| (0.0..=100.0).contains(r)) else {
        return Err(bad("The rate must be a percentage between 0 and 100."));
    };
    let kind = if f.kind == "included" { "included" } else { "added" };
    let mut tx = st.db.begin().await?;
    let id = match id {
        Some(id) => {
            sqlx::query("UPDATE taxes SET name = ?, rate = ?, kind = ? WHERE id = ?").bind(name).bind(rate).bind(kind).bind(id).execute(&mut *tx).await?;
            id
        }
        None => {
            sqlx::query_scalar("INSERT INTO taxes (business_id, name, rate, kind) VALUES (?,?,?,?) RETURNING id")
                .bind(ctx.business_id)
                .bind(name)
                .bind(rate)
                .bind(kind)
                .fetch_one(&mut *tx)
                .await?
        }
    };
    sqlx::query("DELETE FROM item_taxes WHERE tax_id = ?").bind(id).execute(&mut *tx).await?;
    for item in &f.item_ids {
        sqlx::query("INSERT OR IGNORE INTO item_taxes (item_id, tax_id) SELECT id, ? FROM items WHERE id = ? AND business_id = ?")
            .bind(id)
            .bind(item)
            .bind(ctx.business_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn load_tax(st: &AppState, ctx: &Ctx, id: i64) -> AppResult<Tax> {
    sqlx::query_as::<_, Tax>("SELECT id, name, rate, kind, 0 AS items FROM taxes WHERE id = ? AND business_id = ?")
        .bind(id)
        .bind(ctx.business_id)
        .fetch_optional(&st.db)
        .await?
        .ok_or(AppError::NotFound)
}

async fn tax_new(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    tax_form(&st, &ctx, None).await
}
async fn tax_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<TaxForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    tax_save(&st, &ctx, None, &f).await?;
    Ok(Redirect::to("/settings/taxes"))
}
async fn tax_edit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let t = load_tax(&st, &ctx, id).await?;
    tax_form(&st, &ctx, Some(&t)).await
}
async fn tax_update(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<TaxForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    load_tax(&st, &ctx, id).await?;
    tax_save(&st, &ctx, Some(id), &f).await?;
    Ok(Redirect::to("/settings/taxes"))
}
async fn tax_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    load_tax(&st, &ctx, id).await?;
    sqlx::query("DELETE FROM taxes WHERE id = ?").bind(id).execute(&st.db).await?;
    Ok(Redirect::to("/settings/taxes"))
}

// ---------------- receipt ----------------

async fn receipt(ctx: Ctx) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let b = &ctx.biz;
    Ok(ui::page(&ctx, "Receipt", "/settings/receipt", html! {
        form.stack method="post" {
            label.field { span { "Header (printed at the top)" } textarea name="header" { (b.receipt_header) } }
            label.field { span { "Footer (printed at the bottom)" } textarea name="footer" { (b.receipt_footer) } }
            label.check { input type="checkbox" name="show_customer" checked[b.receipt_show_customer]; "Show customer name and points" }
            label.check { input type="checkbox" name="show_notes" checked[b.receipt_show_notes]; "Show item and ticket notes" }
            div.form-actions { button.btn.primary type="submit" { "Save" } }
        }
    }))
}

#[derive(Deserialize)]
struct ReceiptForm {
    header: String,
    footer: String,
    show_customer: Option<String>,
    show_notes: Option<String>,
}

async fn receipt_save(ctx: Ctx, State(st): State<AppState>, Form(f): Form<ReceiptForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    sqlx::query("UPDATE businesses SET receipt_header = ?, receipt_footer = ?, receipt_show_customer = ?, receipt_show_notes = ? WHERE id = ?")
        .bind(f.header.trim())
        .bind(f.footer.trim())
        .bind(on(&f.show_customer))
        .bind(on(&f.show_notes))
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/settings/receipt"))
}

// ---------------- dining options ----------------

#[derive(sqlx::FromRow)]
struct Dining {
    id: i64,
    store_id: i64,
    store: String,
    name: String,
    sort: i64,
    available: bool,
}

async fn dining_list(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let rows = sqlx::query_as::<_, Dining>(
        "SELECT d.id, d.store_id, s.name AS store, d.name, d.sort, d.available FROM dining_options d \
         JOIN stores s ON s.id = d.store_id WHERE d.business_id = ? ORDER BY s.name, d.sort, d.id",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    Ok(ui::page(&ctx, "Dining options", "/settings/dining", html! {
        @if !ctx.biz.feat_dining_options { p.notice { "Dining options are turned off in " a href="/settings/features" { "Features" } "." } }
        div.toolbar { span.spacer {} a.btn.primary href="/settings/dining/new" { "+ Add dining option" } }
        @if rows.is_empty() { (ui::empty("No dining options.", Some(("Add dining option", "/settings/dining/new")))) }
        @else {
            div.table-wrap { table.data {
                thead { tr { th { "Name" } th { "Store" } th.num { "Order" } th { "Available" } } }
                tbody { @for d in &rows { tr {
                    td { a href=(format!("/settings/dining/{}", d.id)) { (d.name) } }
                    td { (d.store) } td.num { (d.sort) }
                    td { @if d.available { span.badge.ok { "Yes" } } @else { span.badge { "No" } } }
                } } }
            } }
        }
    }))
}

async fn dining_form(st: &AppState, ctx: &Ctx, d: Option<&Dining>) -> AppResult<Html<String>> {
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let title = if d.is_some() { "Edit dining option" } else { "New dining option" };
    let action = d.map(|d| format!("/settings/dining/{}", d.id)).unwrap_or("/settings/dining/new".into());
    Ok(ui::page(ctx, title, "/settings/dining", html! {
        form.stack method="post" action=(action) {
            div.grid3 {
                label.field { span { "Name" } input name="name" value=(d.map(|d| d.name.as_str()).unwrap_or("")) required autofocus; }
                label.field { span { "Store" } select name="store_id" { (ui::store_options(&stores, d.map(|d| d.store_id), None)) } }
                label.field { span { "Order" } input type="number" name="sort" value=(d.map(|d| d.sort).unwrap_or(0)); }
            }
            label.check { input type="checkbox" name="available" checked[d.map(|d| d.available).unwrap_or(true)]; "Available at the POS" }
            div.form-actions { button.btn.primary type="submit" { "Save" } a.btn href="/settings/dining" { "Cancel" } }
        }
        @if let Some(d) = d { p { (ui::post_button(&format!("/settings/dining/{}/delete", d.id), "Delete", "danger", Some("Delete this dining option?"))) } }
    }))
}

#[derive(Deserialize)]
struct DiningForm {
    name: String,
    store_id: i64,
    sort: Option<String>,
    available: Option<String>,
}

async fn dining_check(st: &AppState, ctx: &Ctx, f: &DiningForm) -> AppResult<()> {
    if f.name.trim().is_empty() {
        return Err(bad("Give the dining option a name."));
    }
    if !db::store_belongs(&st.db, ctx.business_id, f.store_id).await? {
        return Err(AppError::NotFound);
    }
    Ok(())
}

async fn load_dining(st: &AppState, ctx: &Ctx, id: i64) -> AppResult<Dining> {
    sqlx::query_as::<_, Dining>(
        "SELECT d.id, d.store_id, s.name AS store, d.name, d.sort, d.available FROM dining_options d \
         JOIN stores s ON s.id = d.store_id WHERE d.id = ? AND d.business_id = ?",
    )
    .bind(id)
    .bind(ctx.business_id)
    .fetch_optional(&st.db)
    .await?
    .ok_or(AppError::NotFound)
}

async fn dining_new(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    dining_form(&st, &ctx, None).await
}
async fn dining_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<DiningForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    dining_check(&st, &ctx, &f).await?;
    sqlx::query("INSERT INTO dining_options (business_id, store_id, name, sort, available) VALUES (?,?,?,?,?)")
        .bind(ctx.business_id)
        .bind(f.store_id)
        .bind(f.name.trim())
        .bind(f.sort.as_deref().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0))
        .bind(on(&f.available))
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/settings/dining"))
}
async fn dining_edit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let d = load_dining(&st, &ctx, id).await?;
    dining_form(&st, &ctx, Some(&d)).await
}
async fn dining_update(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<DiningForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    load_dining(&st, &ctx, id).await?;
    dining_check(&st, &ctx, &f).await?;
    sqlx::query("UPDATE dining_options SET store_id = ?, name = ?, sort = ?, available = ? WHERE id = ?")
        .bind(f.store_id)
        .bind(f.name.trim())
        .bind(f.sort.as_deref().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0))
        .bind(on(&f.available))
        .bind(id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/settings/dining"))
}
async fn dining_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    load_dining(&st, &ctx, id).await?;
    let used: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM receipts WHERE dining_option_id = ?").bind(id).fetch_one(&st.db).await?;
    if used > 0 {
        sqlx::query("UPDATE dining_options SET available = 0 WHERE id = ?").bind(id).execute(&st.db).await?;
        return Err(bad("This dining option is on past receipts, so it was made unavailable instead of deleted."));
    }
    sqlx::query("DELETE FROM dining_options WHERE id = ?").bind(id).execute(&st.db).await?;
    Ok(Redirect::to("/settings/dining"))
}

// ---------------- stores ----------------

#[derive(sqlx::FromRow, Default)]
struct Store {
    id: i64,
    name: String,
    address: String,
    city: String,
    region: String,
    postcode: String,
    phone: String,
    description: String,
    devices: i64,
}

async fn store_list(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let rows = sqlx::query_as::<_, Store>(
        "SELECT s.id, s.name, s.address, s.city, s.region, s.postcode, s.phone, s.description, \
         (SELECT COUNT(*) FROM pos_devices d WHERE d.store_id = s.id) AS devices FROM stores s WHERE s.business_id = ? ORDER BY s.name",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    Ok(ui::page(&ctx, "Stores", "/settings/stores", html! {
        div.toolbar { span.spacer {} a.btn.primary href="/settings/stores/new" { "+ Add store" } }
        div.table-wrap { table.data {
            thead { tr { th { "Name" } th { "Address" } th { "Phone" } th.num { "POS devices" } } }
            tbody { @for s in &rows { tr {
                td { a href=(format!("/settings/stores/{}", s.id)) { (s.name) } }
                td { (s.address) @if !s.city.is_empty() { ", " (s.city) } }
                td { (s.phone) }
                td.num { (s.devices) }
            } } }
        } }
    }))
}

fn store_form(ctx: &Ctx, s: Option<&Store>) -> Html<String> {
    let d = Store::default();
    let v = s.unwrap_or(&d);
    let title = if s.is_some() { "Edit store" } else { "New store" };
    let action = s.map(|s| format!("/settings/stores/{}", s.id)).unwrap_or("/settings/stores/new".into());
    ui::page(ctx, title, "/settings/stores", html! {
        form.stack method="post" action=(action) {
            label.field { span { "Name" } input name="name" value=(v.name) required autofocus; }
            label.field { span { "Address" } input name="address" value=(v.address); }
            div.grid3 {
                label.field { span { "City" } input name="city" value=(v.city); }
                label.field { span { "State / region" } input name="region" value=(v.region); }
                label.field { span { "Postcode" } input name="postcode" value=(v.postcode); }
            }
            label.field { span { "Phone" } input name="phone" value=(v.phone); }
            label.field { span { "Description" } textarea name="description" { (v.description) } }
            div.form-actions { button.btn.primary type="submit" { "Save" } a.btn href="/settings/stores" { "Cancel" } }
        }
        @if let Some(s) = s { p { (ui::post_button(&format!("/settings/stores/{}/delete", s.id), "Delete store", "danger", Some("Delete this store?"))) } }
    })
}

#[derive(Deserialize)]
struct StoreForm {
    name: String,
    address: String,
    city: String,
    region: String,
    postcode: String,
    phone: String,
    description: String,
}

async fn load_store(st: &AppState, ctx: &Ctx, id: i64) -> AppResult<Store> {
    sqlx::query_as::<_, Store>(
        "SELECT id, name, address, city, region, postcode, phone, description, 0 AS devices FROM stores WHERE id = ? AND business_id = ?",
    )
    .bind(id)
    .bind(ctx.business_id)
    .fetch_optional(&st.db)
    .await?
    .ok_or(AppError::NotFound)
}

async fn store_new(ctx: Ctx) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    Ok(store_form(&ctx, None))
}

async fn store_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<StoreForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    if f.name.trim().is_empty() {
        return Err(bad("Give the store a name."));
    }
    let mut tx = st.db.begin().await?;
    let sid: i64 = sqlx::query_scalar(
        "INSERT INTO stores (business_id, name, address, city, region, postcode, phone, description, created_at) \
         VALUES (?,?,?,?,?,?,?,?,?) RETURNING id",
    )
    .bind(ctx.business_id)
    .bind(f.name.trim())
    .bind(f.address.trim())
    .bind(f.city.trim())
    .bind(f.region.trim())
    .bind(f.postcode.trim())
    .bind(f.phone.trim())
    .bind(f.description.trim())
    .bind(timeutil::now())
    .fetch_one(&mut *tx)
    .await?;
    // new stores sell every existing item by default
    sqlx::query(
        "INSERT OR IGNORE INTO variant_stores (variant_id, store_id) SELECT v.id, ? FROM variants v JOIN items i ON i.id = v.item_id \
         WHERE i.business_id = ? AND i.deleted = 0",
    )
    .bind(sid)
    .bind(ctx.business_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO pos_devices (business_id, store_id, name, created_at) VALUES (?,?,?,?)")
        .bind(ctx.business_id)
        .bind(sid)
        .bind(format!("{} POS", f.name.trim()))
        .bind(timeutil::now())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Redirect::to("/settings/stores"))
}

async fn store_edit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let s = load_store(&st, &ctx, id).await?;
    Ok(store_form(&ctx, Some(&s)))
}

async fn store_update(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<StoreForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    load_store(&st, &ctx, id).await?;
    if f.name.trim().is_empty() {
        return Err(bad("Give the store a name."));
    }
    sqlx::query("UPDATE stores SET name = ?, address = ?, city = ?, region = ?, postcode = ?, phone = ?, description = ? WHERE id = ?")
        .bind(f.name.trim())
        .bind(f.address.trim())
        .bind(f.city.trim())
        .bind(f.region.trim())
        .bind(f.postcode.trim())
        .bind(f.phone.trim())
        .bind(f.description.trim())
        .bind(id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/settings/stores"))
}

async fn store_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    load_store(&st, &ctx, id).await?;
    let stores: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM stores WHERE business_id = ?").bind(ctx.business_id).fetch_one(&st.db).await?;
    if stores <= 1 {
        return Err(bad("You need at least one store."));
    }
    let used: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM receipts WHERE store_id = ?1) + (SELECT COUNT(*) FROM stock_movements WHERE store_id = ?1) \
         + (SELECT COUNT(*) FROM purchase_orders WHERE store_id = ?1) + (SELECT COUNT(*) FROM transfer_orders WHERE from_store_id = ?1 OR to_store_id = ?1) \
         + (SELECT COUNT(*) FROM timecards WHERE store_id = ?1) + (SELECT COUNT(*) FROM shifts WHERE store_id = ?1)",
    )
    .bind(id)
    .fetch_one(&st.db)
    .await?;
    if used > 0 {
        return Err(bad("This store has sales, stock or timecard history, so it can't be deleted."));
    }
    let mut tx = st.db.begin().await?;
    sqlx::query("DELETE FROM pos_devices WHERE store_id = ?").bind(id).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM dining_options WHERE store_id = ?").bind(id).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM stores WHERE id = ?").bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Redirect::to("/settings/stores"))
}

// ---------------- POS devices ----------------

#[derive(sqlx::FromRow)]
struct Device {
    id: i64,
    store_id: i64,
    store: String,
    name: String,
    receipts: i64,
}

async fn device_list(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let rows = sqlx::query_as::<_, Device>(
        "SELECT d.id, d.store_id, s.name AS store, d.name, (SELECT COUNT(*) FROM receipts r WHERE r.device_id = d.id) AS receipts \
         FROM pos_devices d JOIN stores s ON s.id = d.store_id WHERE d.business_id = ? ORDER BY s.name, d.name",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    Ok(ui::page(&ctx, "POS devices", "/settings/devices", html! {
        p.muted { "Each POS device numbers its own receipts. Open the POS from any browser and pick the device." }
        div.toolbar { span.spacer {} a.btn.primary href="/settings/devices/new" { "+ Add POS device" } }
        div.table-wrap { table.data {
            thead { tr { th { "Name" } th { "Store" } th.num { "Receipts" } th {} } }
            tbody { @for d in &rows { tr {
                td { a href=(format!("/settings/devices/{}", d.id)) { (d.name) } }
                td { (d.store) } td.num { (d.receipts) }
                td.num { a.btn.small href=(format!("/pos?device={}", d.id)) { "Open POS" } }
            } } }
        } }
    }))
}

async fn device_form(st: &AppState, ctx: &Ctx, d: Option<&Device>) -> AppResult<Html<String>> {
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let title = if d.is_some() { "Edit POS device" } else { "New POS device" };
    let action = d.map(|d| format!("/settings/devices/{}", d.id)).unwrap_or("/settings/devices/new".into());
    Ok(ui::page(ctx, title, "/settings/devices", html! {
        form.stack method="post" action=(action) {
            div.grid2 {
                label.field { span { "Name" } input name="name" value=(d.map(|d| d.name.as_str()).unwrap_or("")) required autofocus; }
                label.field { span { "Store" } select name="store_id" { (ui::store_options(&stores, d.map(|d| d.store_id), None)) } }
            }
            div.form-actions { button.btn.primary type="submit" { "Save" } a.btn href="/settings/devices" { "Cancel" } }
        }
        @if let Some(d) = d { p { (ui::post_button(&format!("/settings/devices/{}/delete", d.id), "Delete POS device", "danger", Some("Delete this POS device?"))) } }
    }))
}

#[derive(Deserialize)]
struct DeviceForm {
    name: String,
    store_id: i64,
}

async fn load_device(st: &AppState, ctx: &Ctx, id: i64) -> AppResult<Device> {
    sqlx::query_as::<_, Device>(
        "SELECT d.id, d.store_id, s.name AS store, d.name, (SELECT COUNT(*) FROM receipts r WHERE r.device_id = d.id) AS receipts \
         FROM pos_devices d JOIN stores s ON s.id = d.store_id WHERE d.id = ? AND d.business_id = ?",
    )
    .bind(id)
    .bind(ctx.business_id)
    .fetch_optional(&st.db)
    .await?
    .ok_or(AppError::NotFound)
}

async fn device_new(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    device_form(&st, &ctx, None).await
}
async fn device_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<DeviceForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    if f.name.trim().is_empty() {
        return Err(bad("Give the POS device a name."));
    }
    if !db::store_belongs(&st.db, ctx.business_id, f.store_id).await? {
        return Err(AppError::NotFound);
    }
    sqlx::query("INSERT INTO pos_devices (business_id, store_id, name, created_at) VALUES (?,?,?,?)")
        .bind(ctx.business_id)
        .bind(f.store_id)
        .bind(f.name.trim())
        .bind(timeutil::now())
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/settings/devices"))
}
async fn device_edit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let d = load_device(&st, &ctx, id).await?;
    device_form(&st, &ctx, Some(&d)).await
}
async fn device_update(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<DeviceForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    let d = load_device(&st, &ctx, id).await?;
    if f.name.trim().is_empty() {
        return Err(bad("Give the POS device a name."));
    }
    if !db::store_belongs(&st.db, ctx.business_id, f.store_id).await? {
        return Err(AppError::NotFound);
    }
    if d.receipts > 0 && d.store_id != f.store_id {
        return Err(bad("This device already has receipts in its store, so it can't move to another store. Add a new device instead."));
    }
    sqlx::query("UPDATE pos_devices SET name = ?, store_id = ? WHERE id = ?").bind(f.name.trim()).bind(f.store_id).bind(id).execute(&st.db).await?;
    Ok(Redirect::to("/settings/devices"))
}
async fn device_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    let d = load_device(&st, &ctx, id).await?;
    let shifts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM shifts WHERE device_id = ?").bind(id).fetch_one(&st.db).await?;
    if d.receipts > 0 || shifts > 0 {
        return Err(bad("This device has receipts or shifts, so it can't be deleted."));
    }
    sqlx::query("DELETE FROM pos_devices WHERE id = ?").bind(id).execute(&st.db).await?;
    Ok(Redirect::to("/settings/devices"))
}

// ---------------- account ----------------

async fn account(ctx: Ctx) -> AppResult<Html<String>> {
    let b = &ctx.biz;
    Ok(ui::page(&ctx, "Account", "/settings/account", html! {
        @if ctx.is_owner {
            form.stack.card method="post" action="/settings/account" {
                h2 { "Business" }
                label.field { span { "Business name" } input name="name" value=(b.name) required; }
                div.grid3 {
                    label.field { span { "Currency symbol" } input name="currency_symbol" value=(b.currency_symbol) maxlength="5" required; }
                    label.field { span { "Decimal places" } select name="currency_decimals" {
                        @for d in 0..=3 { option value=(d) selected[b.currency_decimals == d] { (d) } }
                    } }
                    label.field { span { "UTC offset (hours)" } input name="utc_offset" value=(money::fmt_pct(b.tz_offset_min as f64 / 60.0)) required; }
                }
                label.field { span { "Owner email (used to sign in)" } input type="email" name="email" value=(ctx.email) required; }
                p.muted { "Changing decimal places doesn't convert existing amounts; set it before you add prices." }
                div.form-actions { button.btn.primary type="submit" { "Save" } }
            }
        } @else {
            div.card { h2 { (b.name) } p { "Signed in as " strong { (ctx.name) } " (" (ctx.email) ")." } }
        }
        form.stack.card method="post" action="/settings/account/password" {
            h2 { "Change your password" }
            label.field { span { "Current password" } input type="password" name="current" required; }
            label.field { span { "New password (at least 8 characters)" } input type="password" name="new_password" minlength="8" required; }
            div.form-actions { button.btn.primary type="submit" { "Change password" } }
        }
    }))
}

#[derive(Deserialize)]
struct AccountForm {
    name: String,
    currency_symbol: String,
    currency_decimals: i64,
    utc_offset: String,
    email: String,
}

async fn account_save(ctx: Ctx, State(st): State<AppState>, Form(f): Form<AccountForm>) -> AppResult<Redirect> {
    if !ctx.is_owner {
        return Err(AppError::Forbidden);
    }
    if f.name.trim().is_empty() || f.currency_symbol.trim().is_empty() || !f.email.contains('@') {
        return Err(bad("Fill in the business name, currency symbol and a valid email."));
    }
    let Some(hours) = money::parse_qty(&f.utc_offset).filter(|h| (-12.0..=14.0).contains(h)) else {
        return Err(bad("The UTC offset must be between -12 and 14 hours."));
    };
    let taken: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM employees WHERE lower(email) = lower(?) AND password_hash IS NOT NULL AND id <> ?",
    )
    .bind(f.email.trim())
    .bind(ctx.employee_id)
    .fetch_optional(&st.db)
    .await?;
    if taken.is_some() {
        return Err(bad("Another account already uses that email."));
    }
    let mut tx = st.db.begin().await?;
    sqlx::query("UPDATE businesses SET name = ?, currency_symbol = ?, currency_decimals = ?, tz_offset_min = ? WHERE id = ?")
        .bind(f.name.trim())
        .bind(f.currency_symbol.trim())
        .bind(f.currency_decimals.clamp(0, 3))
        .bind((hours * 60.0).round() as i64)
        .bind(ctx.business_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE employees SET email = ? WHERE id = ?").bind(f.email.trim()).bind(ctx.employee_id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Redirect::to("/settings/account"))
}

#[derive(Deserialize)]
struct PasswordForm {
    current: String,
    new_password: String,
}

async fn password_save(ctx: Ctx, State(st): State<AppState>, Form(f): Form<PasswordForm>) -> AppResult<Redirect> {
    let hash: Option<String> = sqlx::query_scalar("SELECT password_hash FROM employees WHERE id = ?")
        .bind(ctx.employee_id)
        .fetch_one(&st.db)
        .await?;
    if !hash.map(|h| auth::verify_password(&f.current, &h)).unwrap_or(false) {
        return Err(bad("Your current password is wrong."));
    }
    auth::validate_password(&f.new_password)?;
    let new_hash = auth::hash_password(&f.new_password)?;
    sqlx::query("UPDATE employees SET password_hash = ? WHERE id = ?").bind(new_hash).bind(ctx.employee_id).execute(&st.db).await?;
    Ok(Redirect::to("/settings/account"))
}
