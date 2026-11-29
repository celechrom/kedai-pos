//! Settings: features, held sale names (open tickets), payment types (cash rounding, tips), loyalty, taxes (with
//! dining-option exemptions), receipt, dining options, stores, POS devices, account (with the business's language).
//!
//! Sini Mart is a retail POS: open tickets are presented to users as "hold sales" (park a sale, serve the next
//! customer), and dining options are an extra for food and drink businesses.

use std::collections::HashMap;

use axum::{
    extract::{Path, Query, State},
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
    i18n, money,
    state::AppState,
    timeutil, ui,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/settings", get(|| async { Redirect::to("/settings/features") }))
        .route("/settings/features", get(features).post(features_save))
        .route("/settings/open-tickets", get(tickets).post(ticket_create))
        .route("/settings/open-tickets/{id}", post(ticket_update))
        .route("/settings/open-tickets/{id}/delete", post(ticket_delete))
        .route("/settings/payment-types", get(pay_list))
        .route("/settings/payment-types/new", get(pay_new).post(pay_create))
        .route("/settings/payment-types/{id}", get(pay_edit).post(pay_update))
        .route("/settings/payment-types/{id}/delete", post(pay_delete))
        .route("/settings/payment-types/{id}/qr", post(pay_qr_upload))
        .route("/settings/payment-types/{id}/qr/delete", post(pay_qr_delete))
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
            label.check.card id=(name) {
                input type="checkbox" name=(name) checked[checked];
                span { strong { (label) } br; span.muted { (help) } }
            }
        }
    };
    Ok(ui::page(&ctx, ctx.t("Features"), "/settings/features", html! {
        form.stack method="post" {
            (toggle("feat_shifts", ctx.t("Shifts"), ctx.t("Track cash in the drawer per shift. Sales need an open shift."), b.feat_shifts))
            (toggle("feat_timeclock", ctx.t("Time clock"), ctx.t("Employees clock in and out at the POS with their PIN."), b.feat_timeclock))
            (toggle("feat_low_stock_alerts", ctx.t("Low stock notifications"), ctx.t("Highlight items at or below their low-stock level."), b.feat_low_stock_alerts))
            (toggle("feat_negative_stock_alerts", ctx.t("Negative stock alerts"), ctx.t("Warn at the POS when a sale would take stock below zero."), b.feat_negative_stock_alerts))
            (toggle("feat_weight_barcodes", ctx.t("Weight barcodes"),
                ctx.t("Scan scale labels: EAN-13 starting with 2, a 5-digit item SKU, then the weight in grams."), b.feat_weight_barcodes))
            (toggle("feat_open_tickets", ctx.t("Hold sales (open tickets)"),
                ctx.t("Cashiers can park a sale, serve the next customer, and finish the held sale later."), b.feat_open_tickets))
            (toggle("feat_dining_options", ctx.t("Dining options"),
                ctx.t("For food and drink businesses: mark orders as dine in, takeout or delivery."), b.feat_dining_options))
            p.muted { (ctx.t("Names cashiers can pick for held sales are set in")) " " a href="/settings/open-tickets" { (ctx.t("Held sale names")) } "." }
            div.form-actions { button.btn.primary type="submit" { (ctx.t("Save")) } }
        }
    }))
}

#[derive(Deserialize)]
struct FeaturesForm {
    feat_shifts: Option<String>,
    feat_timeclock: Option<String>,
    feat_open_tickets: Option<String>,
    feat_dining_options: Option<String>,
    feat_low_stock_alerts: Option<String>,
    feat_negative_stock_alerts: Option<String>,
    feat_weight_barcodes: Option<String>,
}

async fn features_save(ctx: Ctx, State(st): State<AppState>, Form(f): Form<FeaturesForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    sqlx::query(
        "UPDATE businesses SET feat_shifts = ?, feat_timeclock = ?, feat_open_tickets = ?, feat_dining_options = ?, \
         feat_low_stock_alerts = ?, feat_negative_stock_alerts = ?, feat_weight_barcodes = ? WHERE id = ?",
    )
    .bind(on(&f.feat_shifts))
    .bind(on(&f.feat_timeclock))
    .bind(on(&f.feat_open_tickets))
    .bind(on(&f.feat_dining_options))
    .bind(on(&f.feat_low_stock_alerts))
    .bind(on(&f.feat_negative_stock_alerts))
    .bind(on(&f.feat_weight_barcodes))
    .bind(ctx.business_id)
    .execute(&st.db)
    .await?;
    Ok(Redirect::to("/settings/features"))
}

// ---------------- held sale names (open tickets) ----------------

const TICKETS: &str = "/settings/open-tickets";
const TICKET_NAME_MAX: usize = 40;

#[derive(sqlx::FromRow)]
struct Ticket {
    id: i64,
    store_id: i64,
    name: String,
    sort: i64,
}

#[derive(Deserialize)]
struct StoreQuery {
    store: Option<String>,
}

fn tickets_url(store_id: i64) -> String {
    format!("{TICKETS}?store={store_id}")
}

async fn tickets(ctx: Ctx, State(st): State<AppState>, Query(q): Query<StoreQuery>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let picked = q.store.as_deref().and_then(|s| s.parse::<i64>().ok());
    let store = stores.iter().find(|s| Some(s.0) == picked).or(stores.first()).cloned();
    let rows: Vec<Ticket> = match &store {
        Some((sid, _)) => {
            sqlx::query_as("SELECT id, store_id, name, sort FROM predefined_tickets WHERE business_id = ? AND store_id = ? ORDER BY sort, name, id")
                .bind(ctx.business_id)
                .bind(sid)
                .fetch_all(&st.db)
                .await?
        }
        None => Vec::new(),
    };
    let next_sort = rows.iter().map(|r| r.sort).max().unwrap_or(0) + 1;
    Ok(ui::page(&ctx, ctx.t("Held sale names"), TICKETS, html! {
        div.card {
            h2 { (ctx.t("How holding a sale works")) }
            p { (ctx.t("When a customer steps away to fetch one more item or their wallet, the cashier can hold (park) the sale and serve the next customer in the queue. Held sales belong to a store and can be picked up again on any POS device there, then paid like any other sale.")) }
            p { (ctx.t("Preset names are optional: the cashier can pick one when holding a sale, such as “Counter 1” or “Phone order”, or simply type a name.")) }
            p {
                @if ctx.biz.feat_open_tickets {
                    span.badge.ok { (ctx.t("On")) } " " (ctx.t("Hold sales is turned on."))
                } @else {
                    span.badge.warn { (ctx.t("Off")) } " " (ctx.t("Hold sales is turned off, so the POS doesn't offer it yet."))
                }
                " " a href="/settings/features#feat_open_tickets" { (ctx.t("Change in Features")) }
            }
        }
        @if let Some((sid, store_name)) = &store {
            form.filters method="get" action=(TICKETS) {
                label { span { (ctx.t("Store")) } select name="store" onchange="this.form.submit()" { (ui::store_options(&stores, Some(*sid), None)) } }
                button.btn type="submit" { (ctx.t("Show")) }
            }
            div.card {
                h2 { (ctx.tf("Preset names at {}", &[store_name])) }
                @if rows.is_empty() {
                    p.muted { (ctx.t("No preset names in this store yet.")) }
                } @else {
                    p.muted { (ctx.t("The POS lists the names by their order number. Change a name or a number and press Save on that row.")) }
                    div.table-wrap { table.data {
                        thead { tr { th.num style="width:7rem" { (ctx.t("Order")) } th { (ctx.t("Name")) } th {} } }
                        tbody { @for r in &rows {
                            @let form_id = format!("ticket-{}", r.id);
                            tr {
                                td.num { input type="number" name="sort" value=(r.sort) form=(form_id) aria-label=(ctx.t("Order")); }
                                td { input name="name" value=(r.name) required maxlength=(TICKET_NAME_MAX) form=(form_id) aria-label=(ctx.t("Name")); }
                                td.num {
                                    form.inline id=(form_id) method="post" action=(format!("{TICKETS}/{}", r.id)) {
                                        button.btn.small type="submit" { (ctx.t("Save")) }
                                    }
                                    " "
                                    (ui::post_button(&format!("{TICKETS}/{}/delete", r.id), ctx.t("Delete"), "small danger",
                                        Some(ctx.t("Delete this name?"))))
                                }
                            }
                        } }
                    } }
                }
                form.toolbar method="post" action=(TICKETS) style="margin:14px 0 0" {
                    input type="hidden" name="store_id" value=(sid);
                    input name="name" required maxlength=(TICKET_NAME_MAX) placeholder=(ctx.t("Name, e.g. Counter 1")) aria-label=(ctx.t("Name"));
                    input type="number" name="sort" value=(next_sort) style="width:6rem" aria-label=(ctx.t("Order"));
                    button.btn.primary type="submit" { (ctx.t("+ Add name")) }
                }
            }
        } @else {
            (ui::empty(ctx.t("Add a store first."), Some((ctx.t("Stores"), "/settings/stores"))))
        }
    }))
}

#[derive(Deserialize)]
struct TicketForm {
    #[serde(default)]
    store_id: Option<i64>,
    name: String,
    #[serde(default)]
    sort: Option<String>,
}

/// Validates a preset name (`predefined_tickets`) and order number for a store. `except` is the row being renamed.
async fn ticket_clean(st: &AppState, ctx: &Ctx, store_id: i64, except: Option<i64>, f: &TicketForm) -> AppResult<(String, Option<i64>)> {
    let name = f.name.trim().to_string();
    if name.is_empty() {
        return Err(bad(ctx.t("Type a name.")));
    }
    if name.chars().count() > TICKET_NAME_MAX {
        return Err(bad(ctx.tf("Names can be at most {} characters.", &[&TICKET_NAME_MAX])));
    }
    let sort = match f.sort.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => Some(s.parse::<i64>().map_err(|_| bad(ctx.t("The order must be a whole number.")))?),
    };
    let taken: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM predefined_tickets WHERE business_id = ? AND store_id = ? AND lower(name) = lower(?) AND id <> ?",
    )
    .bind(ctx.business_id)
    .bind(store_id)
    .bind(&name)
    .bind(except.unwrap_or(0))
    .fetch_optional(&st.db)
    .await?;
    if taken.is_some() {
        return Err(bad(ctx.tf("This store already has the name “{}”.", &[&name])));
    }
    Ok((name, sort))
}

async fn ticket_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<TicketForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    let store_id = f.store_id.ok_or(AppError::NotFound)?;
    if !db::store_belongs(&st.db, ctx.business_id, store_id).await? {
        return Err(AppError::NotFound);
    }
    let (name, sort) = ticket_clean(&st, &ctx, store_id, None, &f).await?;
    let sort = match sort {
        Some(s) => s,
        None => {
            sqlx::query_scalar::<_, i64>("SELECT COALESCE(MAX(sort), 0) + 1 FROM predefined_tickets WHERE store_id = ? AND business_id = ?")
                .bind(store_id)
                .bind(ctx.business_id)
                .fetch_one(&st.db)
                .await?
        }
    };
    sqlx::query("INSERT INTO predefined_tickets (business_id, store_id, name, sort) VALUES (?,?,?,?)")
        .bind(ctx.business_id)
        .bind(store_id)
        .bind(name)
        .bind(sort)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to(&tickets_url(store_id)))
}

async fn load_ticket(st: &AppState, ctx: &Ctx, id: i64) -> AppResult<Ticket> {
    sqlx::query_as::<_, Ticket>("SELECT id, store_id, name, sort FROM predefined_tickets WHERE id = ? AND business_id = ?")
        .bind(id)
        .bind(ctx.business_id)
        .fetch_optional(&st.db)
        .await?
        .ok_or(AppError::NotFound)
}

async fn ticket_update(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<TicketForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    let t = load_ticket(&st, &ctx, id).await?;
    let (name, sort) = ticket_clean(&st, &ctx, t.store_id, Some(id), &f).await?;
    sqlx::query("UPDATE predefined_tickets SET name = ?, sort = ? WHERE id = ?")
        .bind(name)
        .bind(sort.unwrap_or(t.sort))
        .bind(id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to(&tickets_url(t.store_id)))
}

async fn ticket_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    let t = load_ticket(&st, &ctx, id).await?;
    sqlx::query("DELETE FROM predefined_tickets WHERE id = ?").bind(id).execute(&st.db).await?;
    Ok(Redirect::to(&tickets_url(t.store_id)))
}

// ---------------- payment types ----------------

const METHODS: &[(&str, &str)] = &[("cash", "Cash"), ("card", "Card"), ("qr", "QR payment (DuitNow)"), ("check", "Check"), ("other", "Other")];

/// Cash rounding steps in hundredths of the currency unit: 0.05, 0.10, 0.50, 1.00.
const ROUNDING_STEPS: [i64; 4] = [5, 10, 50, 100];
const MAX_TIP_PRESETS: usize = 3;

/// The cash rounding steps offered for a currency, in minor units (5, 10, 50, 100 with 2 decimals). Steps that
/// aren't a whole number of minor units are left out.
fn rounding_options(decimals: u32) -> Vec<i64> {
    ROUNDING_STEPS
        .iter()
        .map(|h| h * 10i64.pow(decimals))
        .filter(|scaled| scaled % 100 == 0)
        .map(|scaled| scaled / 100)
        .collect()
}

/// "10, 15%,20" -> "10,15,20": up to three different percentages, each above 0 and at most 100.
/// The error is a translation key.
fn parse_tip_presets(s: &str) -> Result<String, &'static str> {
    let parts: Vec<&str> = s.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
    if parts.len() > MAX_TIP_PRESETS {
        return Err("Enter at most 3 tip percentages, separated by commas.");
    }
    let mut out: Vec<String> = Vec::new();
    for p in parts {
        let Some(v) = money::parse_qty(p.trim_end_matches('%')).filter(|v| *v > 0.0 && *v <= 100.0) else {
            return Err("Each tip percentage must be a number above 0 and at most 100, like 10,15,20.");
        };
        let v = money::fmt_pct(v);
        if out.contains(&v) {
            return Err("Each tip percentage must be different.");
        }
        out.push(v);
    }
    Ok(out.join(","))
}

#[derive(sqlx::FromRow)]
struct PayType {
    id: i64,
    name: String,
    method: String,
    sort: i64,
    rounding: i64,
    tips_enabled: bool,
    tips_presets: String,
}

const PAY_COLUMNS: &str = "id, name, method, sort, rounding, tips_enabled, tips_presets";

/// "Nearest 0.05 (Malaysia)", "Nearest 0.10", ... for a rounding step in minor units.
fn rounding_label(ctx: &Ctx, minor: i64) -> String {
    let amount = ctx.amount(minor);
    // the 5 sen rule (Malaysia): 0.05 in a 2-decimal currency
    if minor * 100 == 5 * 10i64.pow(ctx.decimals()) {
        ctx.tf("Nearest {} (Malaysia)", &[&amount])
    } else {
        ctx.tf("Nearest {}", &[&amount])
    }
}

fn method_label(ctx: &Ctx, method: &str) -> &'static str {
    ctx.t(METHODS.iter().find(|m| m.0 == method).map(|m| m.1).unwrap_or("Other"))
}

fn tips_label(ctx: &Ctx, p: &PayType) -> String {
    if !p.tips_enabled {
        return ctx.t("Off").into();
    }
    if p.tips_presets.is_empty() {
        return ctx.t("Custom amount only").into();
    }
    p.tips_presets.split(',').map(|v| format!("{v}%")).collect::<Vec<_>>().join(", ")
}

async fn pay_list(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let rows = sqlx::query_as::<_, PayType>(&format!("SELECT {PAY_COLUMNS} FROM payment_types WHERE business_id = ? ORDER BY sort, id"))
        .bind(ctx.business_id)
        .fetch_all(&st.db)
        .await?;
    Ok(ui::page(&ctx, ctx.t("Payment types"), "/settings/payment-types", html! {
        div.toolbar { span.spacer {} a.btn.primary href="/settings/payment-types/new" { (ctx.t("+ Add payment type")) } }
        @if rows.is_empty() { (ui::empty(ctx.t("No payment types yet."), Some((ctx.t("Add payment type"), "/settings/payment-types/new")))) }
        @else {
            div.table-wrap { table.data {
                thead { tr {
                    th { (ctx.t("Name")) } th { (ctx.t("Method")) } th { (ctx.t("Cash rounding")) } th { (ctx.t("Tips")) } th.num { (ctx.t("Order")) }
                } }
                tbody { @for r in &rows { tr {
                    td { a href=(format!("/settings/payment-types/{}", r.id)) { (r.name) } }
                    td { (method_label(&ctx, &r.method)) }
                    td { @if r.rounding > 0 { (rounding_label(&ctx, r.rounding)) } @else { "—" } }
                    td { (tips_label(&ctx, r)) }
                    td.num { (r.sort) }
                } } }
            } }
        }
    }))
}

const PAY_FORM_JS: &str = "(function(){var m=document.querySelector('select[name=method]'),c=document.querySelector('[data-cash-only]');\
    if(!m||!c)return;function u(){c.hidden=m.value!=='cash'}m.addEventListener('change',u);u()})()";

fn pay_form(ctx: &Ctx, p: Option<&PayType>, qr_at: Option<i64>) -> Html<String> {
    let title = if p.is_some() { ctx.t("Edit payment type") } else { ctx.t("New payment type") };
    let action = p.map(|p| format!("/settings/payment-types/{}", p.id)).unwrap_or("/settings/payment-types/new".into());
    let rounding = p.map(|p| p.rounding).unwrap_or(0);
    let mut steps = rounding_options(ctx.decimals());
    if rounding > 0 && !steps.contains(&rounding) {
        steps.push(rounding); // saved before the currency's decimals changed: keep showing it
    }
    ui::page(ctx, title, "/settings/payment-types", html! {
        form.stack method="post" action=(action) {
            div.grid3 {
                label.field { span { (ctx.t("Name")) } input name="name" value=(p.map(|p| p.name.as_str()).unwrap_or("")) required autofocus; }
                label.field { span { (ctx.t("Method")) } select name="method" {
                    @for (k, l) in METHODS { option value=(k) selected[p.map(|p| p.method == *k).unwrap_or(false)] { (ctx.t(l)) } }
                } }
                label.field { span { (ctx.t("Order")) } input type="number" name="sort" value=(p.map(|p| p.sort).unwrap_or(0)); }
            }
            p.muted { (ctx.t("Cash payments can be more than the amount due; the POS gives change. Other methods must match it.")) }
            div.card data-cash-only {
                h2 { (ctx.t("Cash rounding")) }
                label.field { span { (ctx.t("Round the amount due on cash payments to")) }
                    select name="rounding" {
                        option value="0" selected[rounding == 0] { (ctx.t("No rounding")) }
                        @for m in &steps { option value=(m) selected[rounding == *m] { (rounding_label(ctx, *m)) } }
                    }
                }
                p.muted { (ctx.t("Only for the Cash method. The difference is recorded on the receipt as rounding and isn't part of net sales.")) }
            }
            div.card {
                h2 { (ctx.t("Tips")) }
                label.check { input type="checkbox" name="tips_enabled" checked[p.map(|p| p.tips_enabled).unwrap_or(false)]; (ctx.t("Ask for a tip when paying with this payment type")) }
                label.field { span { (ctx.t("Tip percentages offered (up to 3, separated by commas)")) }
                    input name="tips_presets" value=(p.map(|p| p.tips_presets.as_str()).unwrap_or("10,15,20")) placeholder="10,15,20"; }
                p.muted { (ctx.t("The POS offers these percentages and a custom amount. Tips are reported on their own and aren't part of net sales.")) }
            }
            div.form-actions { button.btn.primary type="submit" { (ctx.t("Save")) } a.btn href="/settings/payment-types" { (ctx.t("Cancel")) } }
        }
        @if let Some(p) = p {
            @if p.method == "qr" {
                div.card style="max-width:760px" {
                    h2 { (ctx.t("QR code")) }
                    p.muted { (ctx.t("Upload your shop's DuitNow QR (or any payment QR). The POS shows it to the customer with the amount to pay, and the cashier confirms when the payment arrives.")) }
                    @if let Some(at) = qr_at {
                        img src=(format!("/pos/qr/{}?v={at}", p.id)) alt=(ctx.t("QR code")) style="width:200px;height:auto;border-radius:10px;background:#fff;padding:8px;border:1px solid var(--line)";
                        p { (ui::post_button(&format!("/settings/payment-types/{}/qr/delete", p.id), ctx.t("Remove QR code"), "danger small", Some(ctx.t("Remove this QR code?")))) }
                    }
                    form method="post" enctype="multipart/form-data" action=(format!("/settings/payment-types/{}/qr", p.id)) style="display:flex;gap:8px;flex-wrap:wrap;align-items:center" {
                        input type="file" name="image" accept="image/png,image/jpeg,image/webp" required;
                        button.btn.primary type="submit" { @if qr_at.is_some() { (ctx.t("Replace QR code")) } @else { (ctx.t("Upload QR code")) } }
                    }
                    p.muted { (ctx.t("PNG, JPEG or WebP, up to 1 MB.")) }
                }
            }
            p { (ui::post_button(&format!("/settings/payment-types/{}/delete", p.id), ctx.t("Delete payment type"), "danger", Some(ctx.t("Delete this payment type?")))) }
        }
        script { (ui::raw(PAY_FORM_JS)) }
    })
}

#[derive(Deserialize)]
struct PayForm {
    name: String,
    method: String,
    sort: Option<String>,
    rounding: Option<String>,
    tips_enabled: Option<String>,
    tips_presets: Option<String>,
}

struct PayClean {
    name: String,
    method: String,
    sort: i64,
    rounding: i64,
    tips_enabled: bool,
    tips_presets: String,
}

/// `current_rounding` is the saved value, still accepted if the currency's decimals changed since.
fn pay_clean(ctx: &Ctx, f: &PayForm, current_rounding: i64) -> AppResult<PayClean> {
    let name = f.name.trim().to_string();
    if name.is_empty() {
        return Err(bad(ctx.t("Give the payment type a name.")));
    }
    let method = if METHODS.iter().any(|m| m.0 == f.method) { f.method.clone() } else { "other".into() };
    let rounding = match f.rounding.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => 0,
        Some(s) => {
            let v = s.parse::<i64>().map_err(|_| bad(ctx.t("Pick a cash rounding from the list.")))?;
            if v != 0 && v != current_rounding && !rounding_options(ctx.decimals()).contains(&v) {
                return Err(bad(ctx.t("Pick a cash rounding from the list.")));
            }
            v
        }
    };
    let tips_presets = parse_tip_presets(f.tips_presets.as_deref().unwrap_or("")).map_err(|k| bad(ctx.t(k)))?;
    Ok(PayClean {
        name,
        // rounding only applies to cash
        rounding: if method == "cash" { rounding } else { 0 },
        method,
        sort: f.sort.as_deref().and_then(|s| s.trim().parse().ok()).unwrap_or(0),
        tips_enabled: on(&f.tips_enabled),
        tips_presets,
    })
}

async fn pay_new(ctx: Ctx) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    Ok(pay_form(&ctx, None, None))
}

async fn pay_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<PayForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    let p = pay_clean(&ctx, &f, 0)?;
    sqlx::query(
        "INSERT INTO payment_types (business_id, name, method, sort, rounding, tips_enabled, tips_presets) VALUES (?,?,?,?,?,?,?)",
    )
    .bind(ctx.business_id)
    .bind(p.name)
    .bind(p.method)
    .bind(p.sort)
    .bind(p.rounding)
    .bind(p.tips_enabled)
    .bind(p.tips_presets)
    .execute(&st.db)
    .await?;
    Ok(Redirect::to("/settings/payment-types"))
}

async fn load_pay(st: &AppState, ctx: &Ctx, id: i64) -> AppResult<PayType> {
    sqlx::query_as::<_, PayType>(&format!("SELECT {PAY_COLUMNS} FROM payment_types WHERE id = ? AND business_id = ?"))
        .bind(id)
        .bind(ctx.business_id)
        .fetch_optional(&st.db)
        .await?
        .ok_or(AppError::NotFound)
}

async fn pay_edit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let p = load_pay(&st, &ctx, id).await?;
    let qr_at: Option<i64> = sqlx::query_scalar("SELECT updated_at FROM payment_qr WHERE payment_type_id = ?").bind(id).fetch_optional(&st.db).await?;
    Ok(pay_form(&ctx, Some(&p), qr_at))
}

async fn pay_update(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<PayForm>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    let old = load_pay(&st, &ctx, id).await?;
    let p = pay_clean(&ctx, &f, old.rounding)?;
    sqlx::query("UPDATE payment_types SET name = ?, method = ?, sort = ?, rounding = ?, tips_enabled = ?, tips_presets = ? WHERE id = ?")
        .bind(p.name)
        .bind(p.method)
        .bind(p.sort)
        .bind(p.rounding)
        .bind(p.tips_enabled)
        .bind(p.tips_presets)
        .bind(id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/settings/payment-types"))
}

/// Image type from the file's first bytes; only PNG, JPEG and WebP are accepted.
fn image_type(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if b.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

async fn pay_qr_upload(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, mut mp: axum::extract::Multipart) -> AppResult<Redirect> {
    ctx.require("settings")?;
    load_pay(&st, &ctx, id).await?;
    let mut data: Option<Vec<u8>> = None;
    while let Some(field) = mp.next_field().await.map_err(|_| bad(ctx.t("The upload didn't arrive in one piece. Try again.")))? {
        if field.name() == Some("image") {
            let bytes = field.bytes().await.map_err(|_| bad(ctx.t("The upload didn't arrive in one piece. Try again.")))?;
            data = Some(bytes.to_vec());
        }
    }
    let Some(data) = data.filter(|d| !d.is_empty()) else { return Err(bad(ctx.t("Choose an image to upload."))) };
    if data.len() > 1024 * 1024 {
        return Err(bad(ctx.t("The image is larger than 1 MB.")));
    }
    let Some(ct) = image_type(&data) else { return Err(bad(ctx.t("Upload a PNG, JPEG or WebP image."))) };
    sqlx::query("INSERT OR REPLACE INTO payment_qr (payment_type_id, content_type, data, updated_at) VALUES (?,?,?,?)")
        .bind(id)
        .bind(ct)
        .bind(data)
        .bind(timeutil::now())
        .execute(&st.db)
        .await?;
    Ok(Redirect::to(&format!("/settings/payment-types/{id}")))
}

async fn pay_qr_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    load_pay(&st, &ctx, id).await?;
    sqlx::query("DELETE FROM payment_qr WHERE payment_type_id = ?").bind(id).execute(&st.db).await?;
    Ok(Redirect::to(&format!("/settings/payment-types/{id}")))
}

async fn pay_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    load_pay(&st, &ctx, id).await?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM payment_types WHERE business_id = ?")
        .bind(ctx.business_id)
        .fetch_one(&st.db)
        .await?;
    if count <= 1 {
        return Err(bad(ctx.t("Keep at least one payment type.")));
    }
    // receipts keep the payment name and method, so history is unaffected
    sqlx::query("DELETE FROM payment_types WHERE id = ?").bind(id).execute(&st.db).await?;
    Ok(Redirect::to("/settings/payment-types"))
}

// ---------------- loyalty ----------------

async fn loyalty(ctx: Ctx) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let pct = ctx.biz.loyalty_percent;
    Ok(ui::page(&ctx, ctx.t("Loyalty"), "/settings/loyalty", html! {
        form.stack method="post" {
            div.card {
                p { (ctx.tf("Customers earn points worth a percentage of what they pay. One point is worth {}, and points can be spent at the POS like money.", &[&ctx.money(1)])) }
                label.field { span { (ctx.t("Points earned (% of the amount paid)")) }
                    input type="number" name="percent" step="0.01" min="0" max="100" value=(money::fmt_pct(pct)); }
                p.muted { (ctx.tf("Set to 0 to turn loyalty off. Example: at 5%, a {} sale earns {} in points.", &[&ctx.money(10000), &ctx.money(500)])) }
            }
            div.form-actions { button.btn.primary type="submit" { (ctx.t("Save")) } }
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
        return Err(bad(ctx.t("The loyalty percentage must be between 0 and 100.")));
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

/// "Takeout (Main store)"
fn dining_label(name: &str, store: &str) -> String {
    format!("{name} ({store})")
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
    let exempt: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT x.tax_id, d.name, s.name FROM tax_dining_exempt x JOIN taxes t ON t.id = x.tax_id \
         JOIN dining_options d ON d.id = x.dining_option_id JOIN stores s ON s.id = d.store_id \
         WHERE t.business_id = ? ORDER BY s.name, d.sort, d.id",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let mut exempt_by_tax: HashMap<i64, Vec<String>> = HashMap::new();
    for (tax_id, dining, store) in &exempt {
        exempt_by_tax.entry(*tax_id).or_default().push(dining_label(dining, store));
    }
    Ok(ui::page(&ctx, ctx.t("Taxes"), "/settings/taxes", html! {
        div.toolbar { span.spacer {} a.btn.primary href="/settings/taxes/new" { (ctx.t("+ Add tax")) } }
        @if rows.is_empty() { (ui::empty(ctx.t("No taxes yet. Add one, then pick it on your items."), Some((ctx.t("Add tax"), "/settings/taxes/new")))) }
        @else {
            div.table-wrap { table.data {
                thead { tr {
                    th { (ctx.t("Name")) } th.num { (ctx.t("Rate")) } th { (ctx.t("Type")) } th { (ctx.t("Not charged for")) } th.num { (ctx.t("Items")) }
                } }
                tbody { @for t in &rows { tr {
                    td { a href=(format!("/settings/taxes/{}", t.id)) { (t.name) } }
                    td.num { (money::fmt_pct(t.rate)) "%" }
                    td { @if t.kind == "included" { (ctx.t("Included in the price")) } @else { (ctx.t("Added to the price")) } }
                    td { @match exempt_by_tax.get(&t.id) { Some(v) => (v.join(", ")), None => span.muted { "—" } } }
                    td.num { (t.items) }
                } } }
            } }
        }
    }))
}

async fn tax_form(st: &AppState, ctx: &Ctx, t: Option<&Tax>) -> AppResult<Html<String>> {
    let title = if t.is_some() { ctx.t("Edit tax") } else { ctx.t("New tax") };
    let action = t.map(|t| format!("/settings/taxes/{}", t.id)).unwrap_or("/settings/taxes/new".into());
    let tax_id = t.map(|t| t.id).unwrap_or(0);
    let items: Vec<(i64, String, bool)> = sqlx::query_as(
        "SELECT i.id, i.name, EXISTS(SELECT 1 FROM item_taxes it WHERE it.item_id = i.id AND it.tax_id = ?) \
         FROM items i WHERE i.business_id = ? AND i.deleted = 0 ORDER BY i.name",
    )
    .bind(tax_id)
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let dining: Vec<(i64, String, String, bool)> = sqlx::query_as(
        "SELECT d.id, d.name, s.name, EXISTS(SELECT 1 FROM tax_dining_exempt x WHERE x.dining_option_id = d.id AND x.tax_id = ?) \
         FROM dining_options d JOIN stores s ON s.id = d.store_id WHERE d.business_id = ? ORDER BY s.name, d.sort, d.id",
    )
    .bind(tax_id)
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    Ok(ui::page(ctx, title, "/settings/taxes", html! {
        form.stack method="post" action=(action) {
            div.grid3 {
                label.field { span { (ctx.t("Name")) } input name="name" value=(t.map(|t| t.name.as_str()).unwrap_or("")) required autofocus; }
                label.field { span { (ctx.t("Rate (%)")) } input type="number" step="0.001" min="0" name="rate" value=(t.map(|t| money::fmt_pct(t.rate)).unwrap_or_default()) required; }
                label.field { span { (ctx.t("Type")) } select name="kind" {
                    option value="added" selected[t.map(|t| t.kind == "added").unwrap_or(true)] { (ctx.t("Added to the price")) }
                    option value="included" selected[t.map(|t| t.kind == "included").unwrap_or(false)] { (ctx.t("Included in the price")) }
                } }
            }
            div.card {
                h2 { (ctx.t("Apply to items")) }
                @if items.is_empty() { p.muted { (ctx.t("No items yet.")) } }
                @else {
                    label.check { input type="checkbox" data-check-all="item_ids"; strong { (ctx.t("All items")) } }
                    div.grid3 { @for (id, name, checked) in &items {
                        label.check { input type="checkbox" name="item_ids" value=(id) checked[*checked]; (name) }
                    } }
                }
            }
            div.card {
                h2 { (ctx.t("Dining options")) }
                p.muted { (ctx.t("For food and drink businesses: tick the dining options this tax doesn't apply to, e.g. a service charge that's only for dine-in.")) }
                @if !ctx.biz.feat_dining_options {
                    p.notice { (ctx.t("Dining options are turned off in")) " " a href="/settings/features" { (ctx.t("Features")) } ". " (ctx.t("These choices apply once you turn them on.")) }
                }
                @if dining.is_empty() { p.muted { (ctx.t("No dining options yet.")) } }
                @for (id, name, store, checked) in &dining {
                    label.check {
                        input type="checkbox" name="exempt_dining_ids" value=(id) checked[*checked];
                        (ctx.tf("Don't charge this tax for {}", &[&dining_label(name, store)]))
                    }
                }
            }
            div.form-actions { button.btn.primary type="submit" { (ctx.t("Save")) } a.btn href="/settings/taxes" { (ctx.t("Cancel")) } }
        }
        @if let Some(t) = t { p { (ui::post_button(&format!("/settings/taxes/{}/delete", t.id), ctx.t("Delete tax"), "danger", Some(ctx.t("Delete this tax? Items stop charging it.")))) } }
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
    #[serde(default)]
    exempt_dining_ids: Vec<i64>,
}

async fn tax_save(st: &AppState, ctx: &Ctx, id: Option<i64>, f: &TaxForm) -> AppResult<()> {
    let name = f.name.trim();
    if name.is_empty() {
        return Err(bad(ctx.t("Give the tax a name.")));
    }
    let Some(rate) = money::parse_qty(&f.rate).filter(|r| (0.0..=100.0).contains(r)) else {
        return Err(bad(ctx.t("The rate must be a percentage between 0 and 100.")));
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
    sqlx::query("DELETE FROM tax_dining_exempt WHERE tax_id = ?").bind(id).execute(&mut *tx).await?;
    for dining in &f.exempt_dining_ids {
        sqlx::query(
            "INSERT OR IGNORE INTO tax_dining_exempt (tax_id, dining_option_id) SELECT ?, id FROM dining_options WHERE id = ? AND business_id = ?",
        )
        .bind(id)
        .bind(dining)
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
    Ok(ui::page(&ctx, ctx.t("Receipt"), "/settings/receipt", html! {
        form.stack method="post" {
            label.field { span { (ctx.t("Header (printed at the top)")) } textarea name="header" { (b.receipt_header) } }
            label.field { span { (ctx.t("Footer (printed at the bottom)")) } textarea name="footer" { (b.receipt_footer) } }
            label.check { input type="checkbox" name="show_customer" checked[b.receipt_show_customer]; (ctx.t("Show customer name and points")) }
            label.check { input type="checkbox" name="show_notes" checked[b.receipt_show_notes]; (ctx.t("Show item and ticket notes")) }
            div.form-actions { button.btn.primary type="submit" { (ctx.t("Save")) } }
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
    Ok(ui::page(&ctx, ctx.t("Dining options"), "/settings/dining", html! {
        @if !ctx.biz.feat_dining_options { p.notice { (ctx.t("Dining options are turned off in")) " " a href="/settings/features" { (ctx.t("Features")) } "." } }
        div.toolbar { span.spacer {} a.btn.primary href="/settings/dining/new" { (ctx.t("+ Add dining option")) } }
        @if rows.is_empty() { (ui::empty(ctx.t("No dining options yet."), Some((ctx.t("Add dining option"), "/settings/dining/new")))) }
        @else {
            div.table-wrap { table.data {
                thead { tr { th { (ctx.t("Name")) } th { (ctx.t("Store")) } th.num { (ctx.t("Order")) } th { (ctx.t("Available")) } } }
                tbody { @for d in &rows { tr {
                    td { a href=(format!("/settings/dining/{}", d.id)) { (d.name) } }
                    td { (d.store) } td.num { (d.sort) }
                    td { @if d.available { span.badge.ok { (ctx.t("Yes")) } } @else { span.badge { (ctx.t("No")) } } }
                } } }
            } }
        }
    }))
}

async fn dining_form(st: &AppState, ctx: &Ctx, d: Option<&Dining>) -> AppResult<Html<String>> {
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let title = if d.is_some() { ctx.t("Edit dining option") } else { ctx.t("New dining option") };
    let action = d.map(|d| format!("/settings/dining/{}", d.id)).unwrap_or("/settings/dining/new".into());
    Ok(ui::page(ctx, title, "/settings/dining", html! {
        form.stack method="post" action=(action) {
            div.grid3 {
                label.field { span { (ctx.t("Name")) } input name="name" value=(d.map(|d| d.name.as_str()).unwrap_or("")) required autofocus; }
                label.field { span { (ctx.t("Store")) } select name="store_id" { (ui::store_options(&stores, d.map(|d| d.store_id), None)) } }
                label.field { span { (ctx.t("Order")) } input type="number" name="sort" value=(d.map(|d| d.sort).unwrap_or(0)); }
            }
            label.check { input type="checkbox" name="available" checked[d.map(|d| d.available).unwrap_or(true)]; (ctx.t("Available at the POS")) }
            div.form-actions { button.btn.primary type="submit" { (ctx.t("Save")) } a.btn href="/settings/dining" { (ctx.t("Cancel")) } }
        }
        @if let Some(d) = d { p { (ui::post_button(&format!("/settings/dining/{}/delete", d.id), ctx.t("Delete"), "danger", Some(ctx.t("Delete this dining option?")))) } }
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
        return Err(bad(ctx.t("Give the dining option a name.")));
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
        return Err(bad(ctx.t("This dining option is on past receipts, so it was made unavailable instead of deleted.")));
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
    Ok(ui::page(&ctx, ctx.t("Stores"), "/settings/stores", html! {
        div.toolbar { span.spacer {} a.btn.primary href="/settings/stores/new" { (ctx.t("+ Add store")) } }
        div.table-wrap { table.data {
            thead { tr { th { (ctx.t("Name")) } th { (ctx.t("Address")) } th { (ctx.t("Phone")) } th.num { (ctx.t("POS devices")) } } }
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
    let title = if s.is_some() { ctx.t("Edit store") } else { ctx.t("New store") };
    let action = s.map(|s| format!("/settings/stores/{}", s.id)).unwrap_or("/settings/stores/new".into());
    ui::page(ctx, title, "/settings/stores", html! {
        form.stack method="post" action=(action) {
            label.field { span { (ctx.t("Name")) } input name="name" value=(v.name) required autofocus; }
            label.field { span { (ctx.t("Address")) } input name="address" value=(v.address); }
            div.grid3 {
                label.field { span { (ctx.t("City")) } input name="city" value=(v.city); }
                label.field { span { (ctx.t("State / region")) } input name="region" value=(v.region); }
                label.field { span { (ctx.t("Postcode")) } input name="postcode" value=(v.postcode); }
            }
            label.field { span { (ctx.t("Phone")) } input name="phone" value=(v.phone); }
            label.field { span { (ctx.t("Description")) } textarea name="description" { (v.description) } }
            div.form-actions { button.btn.primary type="submit" { (ctx.t("Save")) } a.btn href="/settings/stores" { (ctx.t("Cancel")) } }
        }
        @if let Some(s) = s { p { (ui::post_button(&format!("/settings/stores/{}/delete", s.id), ctx.t("Delete store"), "danger", Some(ctx.t("Delete this store?")))) } }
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
        return Err(bad(ctx.t("Give the store a name.")));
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
        return Err(bad(ctx.t("Give the store a name.")));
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
        return Err(bad(ctx.t("You need at least one store.")));
    }
    let used: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM receipts WHERE store_id = ?1) + (SELECT COUNT(*) FROM stock_movements WHERE store_id = ?1) \
         + (SELECT COUNT(*) FROM purchase_orders WHERE store_id = ?1) + (SELECT COUNT(*) FROM transfer_orders WHERE from_store_id = ?1 OR to_store_id = ?1) \
         + (SELECT COUNT(*) FROM timecards WHERE store_id = ?1) + (SELECT COUNT(*) FROM shifts WHERE store_id = ?1) \
         + (SELECT COUNT(*) FROM open_tickets WHERE store_id = ?1)",
    )
    .bind(id)
    .fetch_one(&st.db)
    .await?;
    if used > 0 {
        return Err(bad(ctx.t("This store has sales, stock, timecard history or held sales, so it can't be deleted.")));
    }
    let mut tx = st.db.begin().await?;
    sqlx::query("DELETE FROM pos_devices WHERE store_id = ?").bind(id).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM dining_options WHERE store_id = ?").bind(id).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM predefined_tickets WHERE store_id = ?").bind(id).execute(&mut *tx).await?;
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
    Ok(ui::page(&ctx, ctx.t("POS devices"), "/settings/devices", html! {
        p.muted { (ctx.t("Each POS device numbers its own receipts. Open the POS from any browser and pick the device.")) }
        div.toolbar { span.spacer {} a.btn.primary href="/settings/devices/new" { (ctx.t("+ Add POS device")) } }
        div.table-wrap { table.data {
            thead { tr { th { (ctx.t("Name")) } th { (ctx.t("Store")) } th.num { (ctx.t("Receipts")) } th {} } }
            tbody { @for d in &rows { tr {
                td { a href=(format!("/settings/devices/{}", d.id)) { (d.name) } }
                td { (d.store) } td.num { (d.receipts) }
                td.num { a.btn.small href=(format!("/pos?device={}", d.id)) { (ctx.t("Open POS")) } }
            } } }
        } }
    }))
}

async fn device_form(st: &AppState, ctx: &Ctx, d: Option<&Device>) -> AppResult<Html<String>> {
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let title = if d.is_some() { ctx.t("Edit POS device") } else { ctx.t("New POS device") };
    let action = d.map(|d| format!("/settings/devices/{}", d.id)).unwrap_or("/settings/devices/new".into());
    Ok(ui::page(ctx, title, "/settings/devices", html! {
        form.stack method="post" action=(action) {
            div.grid2 {
                label.field { span { (ctx.t("Name")) } input name="name" value=(d.map(|d| d.name.as_str()).unwrap_or("")) required autofocus; }
                label.field { span { (ctx.t("Store")) } select name="store_id" { (ui::store_options(&stores, d.map(|d| d.store_id), None)) } }
            }
            div.form-actions { button.btn.primary type="submit" { (ctx.t("Save")) } a.btn href="/settings/devices" { (ctx.t("Cancel")) } }
        }
        @if let Some(d) = d { p { (ui::post_button(&format!("/settings/devices/{}/delete", d.id), ctx.t("Delete POS device"), "danger", Some(ctx.t("Delete this POS device?")))) } }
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
        return Err(bad(ctx.t("Give the POS device a name.")));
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
        return Err(bad(ctx.t("Give the POS device a name.")));
    }
    if !db::store_belongs(&st.db, ctx.business_id, f.store_id).await? {
        return Err(AppError::NotFound);
    }
    if d.receipts > 0 && d.store_id != f.store_id {
        return Err(bad(ctx.t("This device already has receipts in its store, so it can't move to another store. Add a new device instead.")));
    }
    sqlx::query("UPDATE pos_devices SET name = ?, store_id = ? WHERE id = ?").bind(f.name.trim()).bind(f.store_id).bind(id).execute(&st.db).await?;
    Ok(Redirect::to("/settings/devices"))
}
async fn device_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("settings")?;
    let d = load_device(&st, &ctx, id).await?;
    let shifts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM shifts WHERE device_id = ?").bind(id).fetch_one(&st.db).await?;
    if d.receipts > 0 || shifts > 0 {
        return Err(bad(ctx.t("This device has receipts or shifts, so it can't be deleted.")));
    }
    sqlx::query("DELETE FROM pos_devices WHERE id = ?").bind(id).execute(&st.db).await?;
    Ok(Redirect::to("/settings/devices"))
}

// ---------------- account ----------------

async fn account(ctx: Ctx) -> AppResult<Html<String>> {
    let b = &ctx.biz;
    Ok(ui::page(&ctx, ctx.t("Account"), "/settings/account", html! {
        @if ctx.is_owner {
            form.stack.card method="post" action="/settings/account" {
                h2 { (ctx.t("Business")) }
                label.field { span { (ctx.t("Business name")) } input name="name" value=(b.name) required; }
                div.grid3 {
                    label.field { span { (ctx.t("Currency symbol")) } input name="currency_symbol" value=(b.currency_symbol) maxlength="5" required; }
                    label.field { span { (ctx.t("Decimal places")) } select name="currency_decimals" {
                        @for d in 0..=3 { option value=(d) selected[b.currency_decimals == d] { (d) } }
                    } }
                    label.field { span { (ctx.t("UTC offset (hours)")) } input name="utc_offset" value=(money::fmt_pct(b.tz_offset_min as f64 / 60.0)) required; }
                }
                label.field { span { (ctx.t("Language")) } select name="language" {
                    // each language is shown in its own name
                    @for (code, name) in i18n::LANGUAGES { option value=(code) selected[b.language == *code] { (name) } }
                } }
                p.muted { (ctx.t("The back office and the POS show text in this language for everyone in the business.")) }
                label.field { span { (ctx.t("Owner email (used to sign in)")) } input type="email" name="email" value=(ctx.email) required; }
                p.muted { (ctx.t("Changing decimal places doesn't convert existing amounts; set it before you add prices.")) }
                div.form-actions { button.btn.primary type="submit" { (ctx.t("Save")) } }
            }
        } @else {
            div.card { h2 { (b.name) } p { (ctx.tf("Signed in as {} ({}).", &[&ctx.name, &ctx.email])) } }
        }
        form.stack.card method="post" action="/settings/account/password" {
            h2 { (ctx.t("Change your password")) }
            label.field { span { (ctx.t("Current password")) } input type="password" name="current" required; }
            label.field { span { (ctx.t("New password (at least 8 characters)")) } input type="password" name="new_password" minlength="8" required; }
            div.form-actions { button.btn.primary type="submit" { (ctx.t("Change password")) } }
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
    /// Missing = keep the current language
    language: Option<String>,
}

async fn account_save(ctx: Ctx, State(st): State<AppState>, Form(f): Form<AccountForm>) -> AppResult<Redirect> {
    if !ctx.is_owner {
        return Err(AppError::Forbidden);
    }
    if f.name.trim().is_empty() || f.currency_symbol.trim().is_empty() || !f.email.contains('@') {
        return Err(bad(ctx.t("Fill in the business name, currency symbol and a valid email.")));
    }
    let Some(hours) = money::parse_qty(&f.utc_offset).filter(|h| (-12.0..=14.0).contains(h)) else {
        return Err(bad(ctx.t("The UTC offset must be between -12 and 14 hours.")));
    };
    let language = match f.language.as_deref().map(str::trim) {
        None => ctx.biz.language.clone(),
        Some(l) => match i18n::LANGUAGES.iter().find(|(code, _)| *code == l) {
            Some((code, _)) => code.to_string(),
            None => return Err(bad(ctx.t("Pick a language from the list."))),
        },
    };
    let taken: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM employees WHERE lower(email) = lower(?) AND password_hash IS NOT NULL AND id <> ?",
    )
    .bind(f.email.trim())
    .bind(ctx.employee_id)
    .fetch_optional(&st.db)
    .await?;
    if taken.is_some() {
        return Err(bad(ctx.t("Another account already uses that email.")));
    }
    let mut tx = st.db.begin().await?;
    sqlx::query("UPDATE businesses SET name = ?, currency_symbol = ?, currency_decimals = ?, tz_offset_min = ?, language = ? WHERE id = ?")
        .bind(f.name.trim())
        .bind(f.currency_symbol.trim())
        .bind(f.currency_decimals.clamp(0, 3))
        .bind((hours * 60.0).round() as i64)
        .bind(language)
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
        return Err(bad(ctx.t("Your current password is wrong.")));
    }
    auth::validate_password(&f.new_password)?;
    let new_hash = auth::hash_password(&f.new_password)?;
    sqlx::query("UPDATE employees SET password_hash = ? WHERE id = ?").bind(new_hash).bind(ctx.employee_id).execute(&st.db).await?;
    Ok(Redirect::to("/settings/account"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_steps_follow_the_currency_decimals() {
        assert_eq!(rounding_options(2), vec![5, 10, 50, 100]);
        assert_eq!(rounding_options(3), vec![50, 100, 500, 1000]);
        assert_eq!(rounding_options(0), vec![1]);
    }

    #[test]
    fn tip_presets_are_validated() {
        assert_eq!(parse_tip_presets("10, 15,20"), Ok("10,15,20".into()));
        assert_eq!(parse_tip_presets(" 12.5% , 5 "), Ok("12.5,5".into()));
        assert_eq!(parse_tip_presets(""), Ok(String::new()));
        assert_eq!(parse_tip_presets("10,,15"), Ok("10,15".into()));
        assert!(parse_tip_presets("5,10,15,20").is_err());
        assert!(parse_tip_presets("0").is_err());
        assert!(parse_tip_presets("150").is_err());
        assert!(parse_tip_presets("ten").is_err());
        assert!(parse_tip_presets("-5").is_err());
        assert!(parse_tip_presets("10,10").is_err());
        // every error is a key with a Malay translation
        for bad_input in ["1,2,3,4", "x", "5,5"] {
            let key = parse_tip_presets(bad_input).unwrap_err();
            assert!(MS.iter().any(|(en, _)| *en == key), "{key}");
        }
    }

    /// Every fixed-text key this file translates (ctx.t / ctx.tf literals) and every payment method label has a
    /// Malay translation (here or in `i18n::COMMON`).
    #[test]
    fn every_key_has_malay() {
        let src = include_str!("settings.rs");
        let mut keys: Vec<&str> = Vec::new();
        for pat in ["ctx.t(\"", "ctx.tf(\""] {
            for (i, _) in src.match_indices(pat) {
                let rest = &src[i + pat.len()..];
                keys.push(&rest[..rest.find('"').unwrap()]);
            }
        }
        keys.extend(METHODS.iter().map(|m| m.1));
        // i18n::COMMON words whose Malay is spelled the same (so `tr` can't tell they're translated)
        const SAME_IN_COMMON: &[&str] = &["Item", "Items", "Status"];
        let missing: Vec<&str> = keys
            .into_iter()
            .filter(|k| !MS.iter().any(|(en, _)| en == k) && crate::i18n::tr("ms", k) == *k && !SAME_IN_COMMON.contains(k))
            .collect();
        assert!(missing.is_empty(), "no Malay for {missing:?}");
    }
}

/// Malay translations for this module (see src/i18n.rs).
pub const MS: crate::i18n::Dict = &[
    // features
    ("Features", "Ciri-ciri"),
    ("Shifts", "Syif"),
    ("Track cash in the drawer per shift. Sales need an open shift.", "Jejak tunai dalam laci bagi setiap syif. Jualan memerlukan syif yang dibuka."),
    ("Time clock", "Jam waktu"),
    ("Employees clock in and out at the POS with their PIN.", "Pekerja daftar masuk dan keluar di POS dengan PIN mereka."),
    ("Weight barcodes", "Kod bar berat"),
    ("Scan scale labels: EAN-13 starting with 2, a 5-digit item SKU, then the weight in grams.", "Imbas label penimbang: EAN-13 bermula dengan 2, SKU item 5 digit, kemudian berat dalam gram."),
    ("Hold sales (open tickets)", "Tahan jualan"),
    ("Cashiers can park a sale, serve the next customer, and finish the held sale later.", "Juruwang boleh menahan jualan, melayan pelanggan seterusnya, dan menyelesaikan jualan yang ditahan kemudian."),
    ("Dining options", "Pilihan makan"),
    ("For food and drink businesses: mark orders as dine in, takeout or delivery.", "Untuk perniagaan makanan dan minuman: tandakan pesanan sebagai makan di sini, bungkus atau penghantaran."),
    ("Low stock notifications", "Pemberitahuan stok rendah"),
    ("Highlight items at or below their low-stock level.", "Serlahkan item yang berada pada atau di bawah paras stok rendah."),
    ("Negative stock alerts", "Amaran stok negatif"),
    ("Warn at the POS when a sale would take stock below zero.", "Beri amaran di POS apabila jualan akan menjadikan stok kurang daripada sifar."),
    ("Names cashiers can pick for held sales are set in", "Nama yang boleh dipilih juruwang untuk jualan ditahan ditetapkan dalam"),
    // held sale names (open tickets)
    ("Held sale names", "Nama jualan ditahan"),
    ("How holding a sale works", "Cara menahan jualan"),
    ("When a customer steps away to fetch one more item or their wallet, the cashier can hold (park) the sale and serve the next customer in the queue. Held sales belong to a store and can be picked up again on any POS device there, then paid like any other sale.", "Apabila pelanggan beredar sebentar untuk mengambil satu lagi barang atau dompetnya, juruwang boleh menahan jualan itu dan melayan pelanggan seterusnya dalam barisan. Jualan yang ditahan dimiliki oleh kedai dan boleh disambung semula pada mana-mana peranti POS di kedai itu, kemudian dibayar seperti jualan biasa."),
    ("Preset names are optional: the cashier can pick one when holding a sale, such as “Counter 1” or “Phone order”, or simply type a name.", "Nama pratetap adalah pilihan sahaja: juruwang boleh memilih satu semasa menahan jualan, seperti “Kaunter 1” atau “Pesanan telefon”, atau hanya menaip nama."),
    ("On", "Hidup"),
    ("Off", "Mati"),
    ("Hold sales is turned on.", "Tahan jualan dihidupkan."),
    ("Hold sales is turned off, so the POS doesn't offer it yet.", "Tahan jualan dimatikan, jadi POS belum menawarkannya."),
    ("Change in Features", "Tukar dalam Ciri-ciri"),
    ("Show", "Papar"),
    ("Preset names at {}", "Nama pratetap di {}"),
    ("No preset names in this store yet.", "Belum ada nama pratetap di kedai ini."),
    ("The POS lists the names by their order number. Change a name or a number and press Save on that row.", "POS menyenaraikan nama mengikut nombor susunan. Tukar nama atau nombor dan tekan Simpan pada baris itu."),
    ("Order", "Susunan"),
    ("Delete this name?", "Padam nama ini?"),
    ("Name, e.g. Counter 1", "Nama, cth. Kaunter 1"),
    ("+ Add name", "+ Tambah nama"),
    ("Add a store first.", "Tambah kedai dahulu."),
    ("Stores", "Kedai"),
    ("Type a name.", "Taip nama."),
    ("Names can be at most {} characters.", "Nama paling banyak {} aksara."),
    ("The order must be a whole number.", "Susunan mestilah nombor bulat."),
    ("This store already has the name “{}”.", "Kedai ini sudah ada nama “{}”."),
    // payment types
    ("Cash", "Tunai"),
    ("Card", "Kad"),
    ("Check", "Cek"),
    ("Other", "Lain-lain"),
    ("QR payment (DuitNow)", "Bayaran QR (DuitNow)"),
    ("QR code", "Kod QR"),
    ("Upload your shop's DuitNow QR (or any payment QR). The POS shows it to the customer with the amount to pay, and the cashier confirms when the payment arrives.",
     "Muat naik kod QR DuitNow kedai anda (atau mana-mana QR bayaran). POS menunjukkannya kepada pelanggan bersama jumlah perlu dibayar, dan juruwang mengesahkan apabila bayaran diterima."),
    ("Remove QR code", "Buang kod QR"),
    ("Remove this QR code?", "Buang kod QR ini?"),
    ("Replace QR code", "Ganti kod QR"),
    ("Upload QR code", "Muat naik kod QR"),
    ("PNG, JPEG or WebP, up to 1 MB.", "PNG, JPEG atau WebP, sehingga 1 MB."),
    ("The upload didn't arrive in one piece. Try again.", "Muat naik tidak lengkap. Cuba lagi."),
    ("Choose an image to upload.", "Pilih imej untuk dimuat naik."),
    ("The image is larger than 1 MB.", "Imej lebih besar daripada 1 MB."),
    ("Upload a PNG, JPEG or WebP image.", "Muat naik imej PNG, JPEG atau WebP."),
    ("Enter at most 3 tip percentages, separated by commas.", "Masukkan paling banyak 3 peratusan tip, dipisahkan dengan koma."),
    ("Each tip percentage must be a number above 0 and at most 100, like 10,15,20.", "Setiap peratusan tip mestilah nombor melebihi 0 dan tidak melebihi 100, seperti 10,15,20."),
    ("Each tip percentage must be different.", "Setiap peratusan tip mestilah berbeza."),
    ("Custom amount only", "Amaun sendiri sahaja"),
    ("Payment types", "Jenis pembayaran"),
    ("+ Add payment type", "+ Tambah jenis pembayaran"),
    ("No payment types yet.", "Belum ada jenis pembayaran."),
    ("Add payment type", "Tambah jenis pembayaran"),
    ("Method", "Kaedah"),
    ("Cash rounding", "Pembundaran tunai"),
    ("Tips", "Tip"),
    ("Nearest {}", "{} terdekat"),
    ("Nearest {} (Malaysia)", "{} terdekat (Malaysia)"),
    ("Edit payment type", "Sunting jenis pembayaran"),
    ("New payment type", "Jenis pembayaran baharu"),
    ("Cash payments can be more than the amount due; the POS gives change. Other methods must match it.", "Bayaran tunai boleh melebihi amaun perlu dibayar; POS akan memberi baki. Kaedah lain mesti sama dengan amaun itu."),
    ("Round the amount due on cash payments to", "Bundarkan amaun perlu dibayar bagi bayaran tunai kepada"),
    ("No rounding", "Tiada pembundaran"),
    ("Only for the Cash method. The difference is recorded on the receipt as rounding and isn't part of net sales.", "Hanya untuk kaedah Tunai. Perbezaannya direkodkan pada resit sebagai pembundaran dan bukan sebahagian daripada jualan bersih."),
    ("Ask for a tip when paying with this payment type", "Minta tip apabila membayar dengan jenis pembayaran ini"),
    ("Tip percentages offered (up to 3, separated by commas)", "Peratusan tip yang ditawarkan (sehingga 3, dipisahkan dengan koma)"),
    ("The POS offers these percentages and a custom amount. Tips are reported on their own and aren't part of net sales.", "POS menawarkan peratusan ini dan amaun sendiri. Tip dilaporkan secara berasingan dan bukan sebahagian daripada jualan bersih."),
    ("Delete payment type", "Padam jenis pembayaran"),
    ("Delete this payment type?", "Padam jenis pembayaran ini?"),
    ("Give the payment type a name.", "Berikan nama kepada jenis pembayaran."),
    ("Pick a cash rounding from the list.", "Pilih pembundaran tunai daripada senarai."),
    ("Keep at least one payment type.", "Kekalkan sekurang-kurangnya satu jenis pembayaran."),
    // loyalty
    ("Loyalty", "Kesetiaan"),
    ("Customers earn points worth a percentage of what they pay. One point is worth {}, and points can be spent at the POS like money.", "Pelanggan memperoleh mata bernilai peratusan daripada amaun yang dibayar. Satu mata bernilai {}, dan mata boleh dibelanjakan di POS seperti wang."),
    ("Points earned (% of the amount paid)", "Mata diperoleh (% daripada amaun dibayar)"),
    ("Set to 0 to turn loyalty off. Example: at 5%, a {} sale earns {} in points.", "Tetapkan 0 untuk mematikan kesetiaan. Contoh: pada 5%, jualan {} memperoleh mata bernilai {}."),
    ("The loyalty percentage must be between 0 and 100.", "Peratusan kesetiaan mestilah antara 0 dan 100."),
    // taxes
    ("Taxes", "Cukai"),
    ("+ Add tax", "+ Tambah cukai"),
    ("No taxes yet. Add one, then pick it on your items.", "Belum ada cukai. Tambah satu, kemudian pilih cukai itu pada item anda."),
    ("Add tax", "Tambah cukai"),
    ("Rate", "Kadar"),
    ("Type", "Jenis"),
    ("Not charged for", "Tidak dikenakan untuk"),
    ("Included in the price", "Termasuk dalam harga"),
    ("Added to the price", "Ditambah pada harga"),
    ("Edit tax", "Sunting cukai"),
    ("New tax", "Cukai baharu"),
    ("Rate (%)", "Kadar (%)"),
    ("Apply to items", "Kenakan pada item"),
    ("No items yet.", "Belum ada item."),
    ("All items", "Semua item"),
    ("For food and drink businesses: tick the dining options this tax doesn't apply to, e.g. a service charge that's only for dine-in.", "Untuk perniagaan makanan dan minuman: tandakan pilihan makan yang tidak dikenakan cukai ini, cth. caj perkhidmatan yang hanya untuk makan di sini."),
    ("Dining options are turned off in", "Pilihan makan dimatikan dalam"),
    ("These choices apply once you turn them on.", "Pilihan ini berkuat kuasa sebaik sahaja anda menghidupkannya."),
    ("No dining options yet.", "Belum ada pilihan makan."),
    ("Don't charge this tax for {}", "Jangan kenakan cukai ini untuk {}"),
    ("Delete tax", "Padam cukai"),
    ("Delete this tax? Items stop charging it.", "Padam cukai ini? Item tidak akan mengenakannya lagi."),
    ("Give the tax a name.", "Berikan nama kepada cukai."),
    ("The rate must be a percentage between 0 and 100.", "Kadar mestilah peratusan antara 0 dan 100."),
    // receipt
    ("Receipt", "Resit"),
    ("Header (printed at the top)", "Pengepala (dicetak di bahagian atas)"),
    ("Footer (printed at the bottom)", "Pengaki (dicetak di bahagian bawah)"),
    ("Show customer name and points", "Papar nama dan mata pelanggan"),
    ("Show item and ticket notes", "Papar nota item dan tiket"),
    // dining options
    ("+ Add dining option", "+ Tambah pilihan makan"),
    ("Add dining option", "Tambah pilihan makan"),
    ("Available", "Tersedia"),
    ("Edit dining option", "Sunting pilihan makan"),
    ("New dining option", "Pilihan makan baharu"),
    ("Available at the POS", "Tersedia di POS"),
    ("Delete this dining option?", "Padam pilihan makan ini?"),
    ("Give the dining option a name.", "Berikan nama kepada pilihan makan."),
    ("This dining option is on past receipts, so it was made unavailable instead of deleted.", "Pilihan makan ini ada pada resit lama, jadi ia dijadikan tidak tersedia dan bukan dipadam."),
    // stores
    ("+ Add store", "+ Tambah kedai"),
    ("POS devices", "Peranti POS"),
    ("Edit store", "Sunting kedai"),
    ("New store", "Kedai baharu"),
    ("City", "Bandar"),
    ("State / region", "Negeri / wilayah"),
    ("Postcode", "Poskod"),
    ("Description", "Keterangan"),
    ("Delete store", "Padam kedai"),
    ("Delete this store?", "Padam kedai ini?"),
    ("Give the store a name.", "Berikan nama kepada kedai."),
    ("You need at least one store.", "Anda memerlukan sekurang-kurangnya satu kedai."),
    ("This store has sales, stock, timecard history or held sales, so it can't be deleted.", "Kedai ini mempunyai jualan, stok, sejarah kad waktu atau jualan ditahan, jadi ia tidak boleh dipadam."),
    // POS devices
    ("Each POS device numbers its own receipts. Open the POS from any browser and pick the device.", "Setiap peranti POS menomborkan resitnya sendiri. Buka POS daripada mana-mana pelayar dan pilih peranti itu."),
    ("+ Add POS device", "+ Tambah peranti POS"),
    ("Receipts", "Resit"),
    ("Open POS", "Buka POS"),
    ("Edit POS device", "Sunting peranti POS"),
    ("New POS device", "Peranti POS baharu"),
    ("Delete POS device", "Padam peranti POS"),
    ("Delete this POS device?", "Padam peranti POS ini?"),
    ("Give the POS device a name.", "Berikan nama kepada peranti POS."),
    ("This device already has receipts in its store, so it can't move to another store. Add a new device instead.", "Peranti ini sudah mempunyai resit di kedainya, jadi ia tidak boleh dipindahkan ke kedai lain. Tambah peranti baharu sebagai ganti."),
    ("This device has receipts or shifts, so it can't be deleted.", "Peranti ini mempunyai resit atau syif, jadi ia tidak boleh dipadam."),
    // account
    ("Account", "Akaun"),
    ("Business", "Perniagaan"),
    ("Business name", "Nama perniagaan"),
    ("Currency symbol", "Simbol mata wang"),
    ("Decimal places", "Tempat perpuluhan"),
    ("UTC offset (hours)", "Zon masa UTC (jam)"),
    ("Language", "Bahasa"),
    ("The back office and the POS show text in this language for everyone in the business.", "Pejabat belakang dan POS memaparkan teks dalam bahasa ini untuk semua orang dalam perniagaan."),
    ("Owner email (used to sign in)", "E-mel pemilik (untuk log masuk)"),
    ("Changing decimal places doesn't convert existing amounts; set it before you add prices.", "Menukar tempat perpuluhan tidak menukar amaun sedia ada; tetapkannya sebelum anda menambah harga."),
    ("Signed in as {} ({}).", "Log masuk sebagai {} ({})."),
    ("Change your password", "Tukar kata laluan anda"),
    ("Current password", "Kata laluan semasa"),
    ("New password (at least 8 characters)", "Kata laluan baharu (sekurang-kurangnya 8 aksara)"),
    ("Change password", "Tukar kata laluan"),
    ("Fill in the business name, currency symbol and a valid email.", "Isikan nama perniagaan, simbol mata wang dan e-mel yang sah."),
    ("The UTC offset must be between -12 and 14 hours.", "Zon masa UTC mesti antara -12 dan 14 jam."),
    ("Pick a language from the list.", "Pilih bahasa daripada senarai."),
    ("Another account already uses that email.", "Akaun lain sudah menggunakan e-mel itu."),
    ("Your current password is wrong.", "Kata laluan semasa anda salah."),
];
