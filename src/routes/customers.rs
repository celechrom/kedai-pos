//! Customers section: customer base (search, paging), customer detail with points adjustment,
//! CSV export and CSV import.

use std::collections::{HashMap, HashSet};

use axum::{
    extract::{Path, Query, State},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use axum_extra::extract::Form;
use maud::{html, Markup, PreEscaped};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    auth::Ctx,
    error::{bad, AppError, AppResult},
    money,
    state::AppState,
    timeutil, ui, webhooks,
};

const PERM: &str = "customers";
const PER_PAGE: i64 = 50;
const MAX_IMPORT_ROWS: usize = 10_000;
const IMPORT_HEADER: &str = "name,email,phone,code,note,points";
const COLUMNS: &str = "id, name, email, phone, address, city, region, postcode, code, note, points, visits, \
                       total_spent, first_visit, last_visit, created_at";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/customers", get(list))
        .route("/customers.csv", get(export_csv))
        .route("/customers/new", get(new_form).post(create))
        .route("/customers/import", get(import_page).post(import_submit))
        .route("/customers/{id}", get(detail))
        .route("/customers/{id}/edit", get(edit_form).post(update))
        .route("/customers/{id}/delete", post(delete))
        .route("/customers/{id}/points", post(set_points))
}

// ---------- data ----------

#[derive(sqlx::FromRow, Clone)]
struct Customer {
    id: i64,
    name: String,
    email: String,
    phone: String,
    address: String,
    city: String,
    region: String,
    postcode: String,
    code: String,
    note: String,
    points: i64,
    visits: i64,
    total_spent: i64,
    first_visit: Option<i64>,
    last_visit: Option<i64>,
    created_at: i64,
}

async fn load_customer(st: &AppState, biz: i64, id: i64) -> AppResult<Customer> {
    let sql = format!("SELECT {COLUMNS} FROM customers WHERE id = ? AND business_id = ?");
    sqlx::query_as::<_, Customer>(&sql)
        .bind(id)
        .bind(biz)
        .fetch_optional(&st.db)
        .await?
        .ok_or(AppError::NotFound)
}

fn customer_json(c: &Customer) -> Value {
    json!({
        "id": c.id,
        "name": c.name,
        "email": c.email,
        "phone": c.phone,
        "address": c.address,
        "city": c.city,
        "region": c.region,
        "postcode": c.postcode,
        "code": c.code,
        "note": c.note,
        "points": c.points,
        "visits": c.visits,
        "total_spent": c.total_spent,
        "first_visit": c.first_visit,
        "last_visit": c.last_visit,
        "created_at": c.created_at,
    })
}

/// Fires `customers.updated` with the customer's current data.
async fn fire_updated(st: &AppState, biz: i64, id: i64) -> AppResult<()> {
    let c = load_customer(st, biz, id).await?;
    webhooks::fire(st, biz, "customers.updated", customer_json(&c));
    Ok(())
}

/// `%term%` for LIKE ... ESCAPE '\', with the wildcards in the term escaped.
fn like_pattern(s: &str) -> String {
    let esc = s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
    format!("%{esc}%")
}

fn valid_email(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else { return false };
    !local.is_empty() && !domain.is_empty() && !domain.contains('@') && !s.contains(char::is_whitespace)
}

const SEARCH_SQL: &str = " AND (name LIKE ? ESCAPE '\\' OR email LIKE ? ESCAPE '\\' OR phone LIKE ? ESCAPE '\\' \
                          OR code LIKE ? ESCAPE '\\')";

/// Customers of the business matching `search` (all when empty), by name. `limit` < 0 means no limit.
async fn search_customers(st: &AppState, biz: i64, search: &str, limit: i64, offset: i64) -> AppResult<Vec<Customer>> {
    let mut sql = format!("SELECT {COLUMNS} FROM customers WHERE business_id = ?");
    if !search.is_empty() {
        sql.push_str(SEARCH_SQL);
    }
    sql.push_str(" ORDER BY name COLLATE NOCASE, id LIMIT ? OFFSET ?");
    let mut q = sqlx::query_as::<_, Customer>(&sql).bind(biz);
    if !search.is_empty() {
        let p = like_pattern(search);
        q = q.bind(p.clone()).bind(p.clone()).bind(p.clone()).bind(p);
    }
    Ok(q.bind(limit).bind(offset).fetch_all(&st.db).await?)
}

// ---------- list ----------

#[derive(Deserialize, Default)]
#[serde(default)]
struct ListQ {
    search: String,
    page: String,
    notice: String,
}

fn list_notice(code: &str) -> Option<&'static str> {
    match code {
        "deleted" => Some("Customer deleted."),
        _ => None,
    }
}

async fn list(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ListQ>) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    let search = q.search.trim();
    let page = q.page.trim().parse::<i64>().unwrap_or(0).max(0);
    let mut rows = search_customers(&st, ctx.business_id, search, PER_PAGE + 1, page * PER_PAGE).await?;
    let has_more = rows.len() as i64 > PER_PAGE;
    rows.truncate(PER_PAGE as usize);
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM customers WHERE business_id = ?")
        .bind(ctx.business_id)
        .fetch_one(&st.db)
        .await?;
    let (base, export) = if search.is_empty() {
        ("/customers".to_string(), "/customers.csv".to_string())
    } else {
        (format!("/customers?search={}", ui::urlenc(search)), format!("/customers.csv?search={}", ui::urlenc(search)))
    };
    let body = html! {
        @if let Some(m) = list_notice(&q.notice) { div.notice { (m) } }
        div.toolbar {
            form.inline method="get" action="/customers" {
                input type="search" name="search" value=(search) placeholder="Search name, email, phone or code";
                " "
                button.btn type="submit" { "Search" }
                @if !search.is_empty() { " " a.btn href="/customers" { "Clear" } }
            }
            span.spacer {}
            a.btn href=(export) { "Export CSV" }
            a.btn href="/customers/import" { "Import" }
            a.btn.primary href="/customers/new" { "+ Add customer" }
        }
        @if rows.is_empty() {
            @if total == 0 {
                (ui::empty("No customers yet. Add them here or import a CSV file.", Some(("+ Add customer", "/customers/new"))))
            } @else {
                (ui::empty("No customers match your search.", None))
            }
        } @else {
            div.table-wrap {
                table.data {
                    thead {
                        tr {
                            th { "Customer" } th { "Contact" } th.num { "Points" } th.num { "Visits" }
                            th.num { "Total spent" } th { "Last visit" }
                        }
                    }
                    tbody {
                        @for c in &rows {
                            tr {
                                td {
                                    a href=(format!("/customers/{}", c.id)) { (c.name) }
                                    @if !c.code.is_empty() { " " span.badge { (c.code) } }
                                }
                                td {
                                    @if !c.email.is_empty() { div { (c.email) } }
                                    @if !c.phone.is_empty() { div.muted { (c.phone) } }
                                }
                                td.num { (ctx.money(c.points)) }
                                td.num { (c.visits) }
                                td.num { (ctx.money(c.total_spent)) }
                                td { @if let Some(t) = c.last_visit { (ctx.date(t)) } @else { span.muted { "—" } } }
                            }
                        }
                    }
                }
            }
            p.muted { (total) " customers in total." }
        }
        (ui::pager(&base, page, has_more))
    };
    Ok(ui::page(&ctx, "Customer base", "/customers", body))
}

// ---------- create / edit ----------

#[derive(Deserialize, Default)]
#[serde(default)]
struct CustomerForm {
    name: String,
    email: String,
    phone: String,
    address: String,
    city: String,
    region: String,
    postcode: String,
    code: String,
    note: String,
}

impl CustomerForm {
    fn trimmed(self) -> CustomerForm {
        CustomerForm {
            name: self.name.trim().to_string(),
            email: self.email.trim().to_string(),
            phone: self.phone.trim().to_string(),
            address: self.address.trim().to_string(),
            city: self.city.trim().to_string(),
            region: self.region.trim().to_string(),
            postcode: self.postcode.trim().to_string(),
            code: self.code.trim().to_string(),
            note: self.note.trim().to_string(),
        }
    }
}

fn customer_form(c: Option<&Customer>) -> Markup {
    let action = c.map(|c| format!("/customers/{}/edit", c.id)).unwrap_or_else(|| "/customers/new".into());
    let cancel = c.map(|c| format!("/customers/{}", c.id)).unwrap_or_else(|| "/customers".into());
    let v = |g: fn(&Customer) -> &str| c.map(g).unwrap_or("").to_string();
    html! {
        form.stack method="post" action=(action) {
            label.field { span { "Name" } input name="name" value=(v(|c| &c.name)) required maxlength="120" autofocus; }
            div.grid2 {
                label.field { span { "Email" } input type="email" name="email" value=(v(|c| &c.email)); }
                label.field { span { "Phone" } input type="tel" name="phone" value=(v(|c| &c.phone)); }
            }
            label.field { span { "Address" } input name="address" value=(v(|c| &c.address)); }
            div.grid3 {
                label.field { span { "City" } input name="city" value=(v(|c| &c.city)); }
                label.field { span { "Region" } input name="region" value=(v(|c| &c.region)); }
                label.field { span { "Postcode" } input name="postcode" value=(v(|c| &c.postcode)); }
            }
            label.field {
                span { "Customer code" }
                input name="code" value=(v(|c| &c.code)) maxlength="60";
                small.muted { "Optional, for example a loyalty card number. Must be unique." }
            }
            label.field { span { "Note" } textarea name="note" rows="3" { (v(|c| &c.note)) } }
            div.form-actions {
                button.btn.primary type="submit" { "Save" }
                a.btn href=(cancel) { "Cancel" }
            }
        }
    }
}

async fn validate_customer(ctx: &Ctx, st: &AppState, id: Option<i64>, f: &CustomerForm) -> AppResult<()> {
    if f.name.is_empty() {
        return Err(bad("Enter the customer's name."));
    }
    if !f.email.is_empty() && !valid_email(&f.email) {
        return Err(bad("Enter a valid email address, or leave the email blank."));
    }
    if !f.code.is_empty() {
        let other: Option<String> = sqlx::query_scalar(
            "SELECT name FROM customers WHERE business_id = ? AND lower(code) = lower(?) AND id <> ? LIMIT 1",
        )
        .bind(ctx.business_id)
        .bind(&f.code)
        .bind(id.unwrap_or(0))
        .fetch_optional(&st.db)
        .await?;
        if let Some(name) = other {
            return Err(bad(format!("The customer code {} is already used by {name}.", f.code)));
        }
    }
    Ok(())
}

async fn new_form(ctx: Ctx) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    Ok(ui::page(&ctx, "Add customer", "/customers", customer_form(None)))
}

async fn create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<CustomerForm>) -> AppResult<Response> {
    ctx.require(PERM)?;
    let f = f.trimmed();
    validate_customer(&ctx, &st, None, &f).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO customers (business_id, name, email, phone, address, city, region, postcode, code, note, created_at) \
         VALUES (?,?,?,?,?,?,?,?,?,?,?) RETURNING id",
    )
    .bind(ctx.business_id)
    .bind(&f.name)
    .bind(&f.email)
    .bind(&f.phone)
    .bind(&f.address)
    .bind(&f.city)
    .bind(&f.region)
    .bind(&f.postcode)
    .bind(&f.code)
    .bind(&f.note)
    .bind(timeutil::now())
    .fetch_one(&st.db)
    .await?;
    fire_updated(&st, ctx.business_id, id).await?;
    Ok(Redirect::to(&format!("/customers/{id}?notice=created")).into_response())
}

async fn edit_form(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    let c = load_customer(&st, ctx.business_id, id).await?;
    Ok(ui::page(&ctx, &format!("Edit customer: {}", c.name), "/customers", customer_form(Some(&c))))
}

async fn update(
    ctx: Ctx,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<CustomerForm>,
) -> AppResult<Response> {
    ctx.require(PERM)?;
    let c = load_customer(&st, ctx.business_id, id).await?;
    let f = f.trimmed();
    validate_customer(&ctx, &st, Some(c.id), &f).await?;
    sqlx::query(
        "UPDATE customers SET name = ?, email = ?, phone = ?, address = ?, city = ?, region = ?, postcode = ?, \
         code = ?, note = ? WHERE id = ? AND business_id = ?",
    )
    .bind(&f.name)
    .bind(&f.email)
    .bind(&f.phone)
    .bind(&f.address)
    .bind(&f.city)
    .bind(&f.region)
    .bind(&f.postcode)
    .bind(&f.code)
    .bind(&f.note)
    .bind(c.id)
    .bind(ctx.business_id)
    .execute(&st.db)
    .await?;
    fire_updated(&st, ctx.business_id, c.id).await?;
    Ok(Redirect::to(&format!("/customers/{}?notice=saved", c.id)).into_response())
}

async fn delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Response> {
    ctx.require(PERM)?;
    let c = load_customer(&st, ctx.business_id, id).await?;
    let receipts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM receipts WHERE business_id = ? AND customer_id = ?")
        .bind(ctx.business_id)
        .bind(c.id)
        .fetch_one(&st.db)
        .await?;
    if receipts > 0 {
        return Err(bad(format!(
            "{} has {receipts} receipt(s), so the customer can't be deleted: their sales history must be kept.",
            c.name
        )));
    }
    sqlx::query("DELETE FROM customers WHERE id = ? AND business_id = ?")
        .bind(c.id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/customers?notice=deleted").into_response())
}

// ---------- detail ----------

#[derive(Deserialize, Default)]
#[serde(default)]
struct NoticeQ {
    notice: String,
}

fn detail_notice(code: &str) -> Option<&'static str> {
    match code {
        "created" => Some("Customer added."),
        "saved" => Some("Changes saved."),
        "points" => Some("Points balance updated."),
        _ => None,
    }
}

#[derive(sqlx::FromRow)]
struct ReceiptRow {
    id: i64,
    number: String,
    kind: String,
    created_at: i64,
    total: i64,
    points_earned: i64,
    points_redeemed: i64,
    cancelled: bool,
    store_name: String,
}

const RECENT_RECEIPTS: i64 = 20;

async fn detail(
    ctx: Ctx,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Query(n): Query<NoticeQ>,
) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    let c = load_customer(&st, ctx.business_id, id).await?;
    let receipts = sqlx::query_as::<_, ReceiptRow>(
        "SELECT r.id, r.number, r.kind, r.created_at, r.total, r.points_earned, r.points_redeemed, r.cancelled, \
                s.name AS store_name \
         FROM receipts r JOIN stores s ON s.id = r.store_id \
         WHERE r.business_id = ? AND r.customer_id = ? ORDER BY r.created_at DESC, r.id DESC LIMIT ?",
    )
    .bind(ctx.business_id)
    .bind(c.id)
    .bind(RECENT_RECEIPTS)
    .fetch_all(&st.db)
    .await?;
    let receipt_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM receipts WHERE business_id = ? AND customer_id = ?")
        .bind(ctx.business_id)
        .bind(c.id)
        .fetch_one(&st.db)
        .await?;
    let opt_date = |t: Option<i64>| t.map(|t| ctx.date(t)).unwrap_or_else(|| "—".into());
    let address: Vec<&str> =
        [c.address.as_str(), c.city.as_str(), c.region.as_str(), c.postcode.as_str()].into_iter().filter(|s| !s.is_empty()).collect();

    let body = html! {
        @if let Some(m) = detail_notice(&n.notice) { div.notice { (m) } }
        div.toolbar {
            a.btn href="/customers" { "← Customer base" }
            span.spacer {}
            a.btn href=(format!("/customers/{}/edit", c.id)) { "Edit" }
            (ui::post_button(&format!("/customers/{}/delete", c.id), "Delete", "danger",
                Some("Delete this customer? Customers with receipts can't be deleted.")))
        }
        div.kpis {
            div.kpi { div.label { "Points balance" } div.value { (ctx.money(c.points)) } }
            div.kpi { div.label { "Visits" } div.value { (c.visits) } }
            div.kpi { div.label { "Total spent" } div.value { (ctx.money(c.total_spent)) } }
            div.kpi { div.label { "First visit" } div.value { (opt_date(c.first_visit)) } }
            div.kpi { div.label { "Last visit" } div.value { (opt_date(c.last_visit)) } }
        }
        div.grid2 {
            div.card {
                h2 { "Contact" }
                table.data {
                    tbody {
                        tr { th { "Email" } td { @if c.email.is_empty() { span.muted { "—" } } @else { a href=(format!("mailto:{}", c.email)) { (c.email) } } } }
                        tr { th { "Phone" } td { @if c.phone.is_empty() { span.muted { "—" } } @else { (c.phone) } } }
                        tr { th { "Address" } td { @if address.is_empty() { span.muted { "—" } } @else { (address.join(", ")) } } }
                        tr { th { "Customer code" } td { @if c.code.is_empty() { span.muted { "—" } } @else { (c.code) } } }
                        tr { th { "Customer since" } td { (ctx.date(c.created_at)) } }
                    }
                }
                @if !c.note.is_empty() { p { strong { "Note: " } (c.note) } }
            }
            div.card {
                h2 { "Adjust points" }
                p.muted {
                    "Points are worth their face value: one point is " (ctx.money(1)) ". "
                    "Enter the new balance as an amount."
                }
                form.stack method="post" action=(format!("/customers/{}/points", c.id)) {
                    label.field {
                        span { "New points balance" }
                        input name="points" value=(ctx.amount(c.points)) inputmode="decimal" required;
                    }
                    div.form-actions { button.btn.primary type="submit" { "Set balance" } }
                }
            }
        }
        div.card {
            h2 { "Recent receipts" }
            @if receipts.is_empty() {
                p.muted { "No receipts for this customer yet." }
            } @else {
                div.table-wrap {
                    table.data {
                        thead {
                            tr {
                                th { "Receipt" } th { "Date" } th { "Store" } th { "Type" } th.num { "Total" }
                                th.num { "Points earned" } th.num { "Points redeemed" }
                            }
                        }
                        tbody {
                            @for r in &receipts {
                                tr {
                                    td { a href=(format!("/reports/receipts/{}", r.id)) { (r.number) } }
                                    td { (ctx.dt(r.created_at)) }
                                    td { (r.store_name) }
                                    td {
                                        @if r.kind == "refund" { span.badge.warn { "Refund" } } @else { span.badge { "Sale" } }
                                        @if r.cancelled { " " span.badge.danger { "Cancelled" } }
                                    }
                                    td.num { (ctx.money(r.total)) }
                                    td.num { (ctx.money(r.points_earned)) }
                                    td.num { (ctx.money(r.points_redeemed)) }
                                }
                            }
                        }
                    }
                }
                @if receipt_count > receipts.len() as i64 {
                    p.muted { "Showing the latest " (receipts.len()) " of " (receipt_count) " receipts." }
                }
            }
        }
    };
    Ok(ui::page(&ctx, &c.name, "/customers", body))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PointsForm {
    points: String,
}

async fn set_points(
    ctx: Ctx,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<PointsForm>,
) -> AppResult<Response> {
    ctx.require(PERM)?;
    let c = load_customer(&st, ctx.business_id, id).await?;
    let points = ctx
        .parse_money(&f.points)
        .ok_or_else(|| bad("Enter the new points balance as an amount, for example 12.50."))?;
    if points < 0 {
        return Err(bad("The points balance can't be negative."));
    }
    sqlx::query("UPDATE customers SET points = ? WHERE id = ? AND business_id = ?")
        .bind(points)
        .bind(c.id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    fire_updated(&st, ctx.business_id, c.id).await?;
    Ok(Redirect::to(&format!("/customers/{}?notice=points", c.id)).into_response())
}

// ---------- export ----------

#[derive(Deserialize, Default)]
#[serde(default)]
struct ExportQ {
    search: String,
}

async fn export_csv(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ExportQ>) -> AppResult<Response> {
    ctx.require(PERM)?;
    let rows = search_customers(&st, ctx.business_id, q.search.trim(), -1, 0).await?;
    let header = [
        "name", "email", "phone", "code", "note", "points", "address", "city", "region", "postcode", "visits",
        "total_spent", "first_visit", "last_visit",
    ];
    let mut out = ui::csv::row(&header.map(String::from));
    let opt_date = |t: Option<i64>| t.map(|t| ctx.date(t)).unwrap_or_default();
    for c in &rows {
        out.push_str(&ui::csv::row(&[
            c.name.clone(),
            c.email.clone(),
            c.phone.clone(),
            c.code.clone(),
            c.note.clone(),
            ctx.amount(c.points),
            c.address.clone(),
            c.city.clone(),
            c.region.clone(),
            c.postcode.clone(),
            c.visits.to_string(),
            ctx.amount(c.total_spent),
            opt_date(c.first_visit),
            opt_date(c.last_visit),
        ]));
    }
    Ok(ui::csv::download("customers.csv", out))
}

// ---------- import ----------

/// One CSV record: the 1-based line it starts on and its fields.
#[derive(Debug, PartialEq)]
struct Record {
    line: usize,
    fields: Vec<String>,
}

/// Splits CSV text into records (RFC 4180 quoting: `"a, b"`, `"say ""hi"""`, quoted line breaks;
/// CRLF or LF line ends; a leading BOM is ignored). Err(line) when a quoted value is never closed.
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

#[derive(Debug, Default, Clone, PartialEq)]
struct ImportRow {
    line: usize,
    name: String,
    email: String,
    phone: String,
    code: String,
    note: String,
    points: i64,
    address: String,
    city: String,
    region: String,
    postcode: String,
}

#[derive(Debug, Default)]
struct ImportParse {
    rows: Vec<ImportRow>,
    /// (line, reason)
    skipped: Vec<(usize, String)>,
}

/// Parses import CSV. The first non-blank line is the header; columns are matched by name (any order,
/// case-insensitive): `name` is required; `email, phone, code, note, points` and `address, city, region,
/// postcode` are optional; other columns (e.g. `visits` from an export) are ignored. Points are money
/// amounts in the business currency. Blank lines are ignored. Rows that can't be imported are reported in
/// `skipped`. Err when the text as a whole can't be used.
fn parse_import(text: &str, decimals: u32) -> Result<ImportParse, String> {
    let records = csv_records(text).map_err(|l| format!("Line {l} opens a quoted value that is never closed."))?;
    let mut records = records.into_iter().filter(|r| r.fields.iter().any(|f| !f.trim().is_empty()));
    let header = records
        .next()
        .ok_or_else(|| format!("The CSV is empty. Paste the header line ({IMPORT_HEADER}) and at least one customer."))?;
    let cols: Vec<String> = header.fields.iter().map(|h| h.trim().to_ascii_lowercase()).collect();
    let col = |name: &str| cols.iter().position(|c| c == name);
    let Some(name_i) = col("name") else {
        return Err(format!(
            "Line {}: the first line must be the header naming the columns, for example {IMPORT_HEADER}.",
            header.line
        ));
    };
    let (email_i, phone_i, code_i, note_i, points_i) = (col("email"), col("phone"), col("code"), col("note"), col("points"));
    let (address_i, city_i, region_i, postcode_i) = (col("address"), col("city"), col("region"), col("postcode"));

    let mut out = ImportParse::default();
    let mut seen_codes: HashMap<String, usize> = HashMap::new();
    let mut seen_emails: HashMap<String, usize> = HashMap::new();
    for r in records {
        let line = r.line;
        let mut skip = |reason: String| out.skipped.push((line, reason));
        if r.fields.len() > cols.len() {
            skip(format!(
                "it has {} values but the header has {} columns (put quotes around values that contain commas)",
                r.fields.len(),
                cols.len()
            ));
            continue;
        }
        let get = |i: Option<usize>| i.and_then(|i| r.fields.get(i)).map(|s| s.trim().to_string()).unwrap_or_default();
        let name = get(Some(name_i));
        if name.is_empty() {
            skip("the name is missing".into());
            continue;
        }
        let email = get(email_i);
        if !email.is_empty() && !valid_email(&email) {
            skip(format!("\"{email}\" is not a valid email address"));
            continue;
        }
        let points_s = get(points_i);
        let points = if points_s.is_empty() {
            0
        } else {
            match money::parse_money(&points_s, decimals) {
                Some(p) if p >= 0 => p,
                Some(_) => {
                    skip("points can't be negative".into());
                    continue;
                }
                None => {
                    skip(format!("points \"{points_s}\" is not an amount"));
                    continue;
                }
            }
        };
        let code = get(code_i);
        if !code.is_empty() {
            if let Some(prev) = seen_codes.get(&code.to_lowercase()) {
                skip(format!("customer code \"{code}\" is already used on line {prev}"));
                continue;
            }
        }
        if !email.is_empty() {
            if let Some(prev) = seen_emails.get(&email.to_lowercase()) {
                skip(format!("email {email} is already used on line {prev}"));
                continue;
            }
        }
        if !code.is_empty() {
            seen_codes.insert(code.to_lowercase(), line);
        }
        if !email.is_empty() {
            seen_emails.insert(email.to_lowercase(), line);
        }
        out.rows.push(ImportRow {
            line,
            name,
            email,
            phone: get(phone_i),
            code,
            note: get(note_i),
            points,
            address: get(address_i),
            city: get(city_i),
            region: get(region_i),
            postcode: get(postcode_i),
        });
        if out.rows.len() > MAX_IMPORT_ROWS {
            return Err(format!("Import at most {MAX_IMPORT_ROWS} customers at a time."));
        }
    }
    Ok(out)
}

const FILE_LOADER_JS: &str = r#"
(function () {
  var input = document.getElementById('csv-file');
  var area = document.getElementById('csv-text');
  if (!input || !area || !window.FileReader) return;
  input.addEventListener('change', function () {
    var f = input.files && input.files[0];
    if (!f) return;
    var r = new FileReader();
    r.onload = function () { area.value = r.result; };
    r.readAsText(f);
  });
})();
"#;

fn import_form(ctx: &Ctx, err: Option<&str>, text: &str) -> Markup {
    html! {
        @if let Some(e) = err { p.alert { (e) } }
        div.card {
            p {
                "Paste CSV text below, or choose a .csv file to load it into the box. The first line must be the header:"
            }
            pre { code { (IMPORT_HEADER) } }
            ul.muted {
                li { "Only " strong { "name" } " is required; the other columns can be left empty or left out." }
                li { "Points are amounts in your currency: 12.50 means " (ctx.money(1250)) " (1,250 points)." }
                li { "Optional extra columns: address, city, region, postcode. Other columns are ignored, so a Kedai export can be imported back." }
                li { "Rows whose email or customer code already belongs to a customer are skipped." }
            }
        }
        form.stack method="post" action="/customers/import" {
            label.field {
                span { "CSV file (optional)" }
                input type="file" id="csv-file" accept=".csv,text/csv,text/plain";
            }
            label.field {
                span { "CSV text" }
                textarea name="csv" id="csv-text" rows="12" required spellcheck="false" { (text) }
            }
            div.form-actions {
                button.btn.primary type="submit" { "Import" }
                a.btn href="/customers" { "Cancel" }
            }
        }
        script { (PreEscaped(FILE_LOADER_JS)) }
    }
}

async fn import_page(ctx: Ctx) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    let sample = format!("{IMPORT_HEADER}\n");
    Ok(ui::page(&ctx, "Import customers", "/customers", import_form(&ctx, None, &sample)))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ImportForm {
    csv: String,
}

async fn import_submit(ctx: Ctx, State(st): State<AppState>, Form(f): Form<ImportForm>) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    let parsed = match parse_import(&f.csv, ctx.decimals()) {
        Ok(p) => p,
        Err(e) => return Ok(ui::page(&ctx, "Import customers", "/customers", import_form(&ctx, Some(&e), &f.csv))),
    };
    let mut skipped = parsed.skipped;

    // Skip customers that already exist (same email or code).
    let existing: Vec<(String, String)> =
        sqlx::query_as("SELECT lower(code), lower(email) FROM customers WHERE business_id = ?")
            .bind(ctx.business_id)
            .fetch_all(&st.db)
            .await?;
    let codes: HashSet<String> = existing.iter().map(|e| e.0.clone()).filter(|s| !s.is_empty()).collect();
    let emails: HashSet<String> = existing.iter().map(|e| e.1.clone()).filter(|s| !s.is_empty()).collect();
    let mut to_insert = Vec::new();
    for r in parsed.rows {
        if !r.code.is_empty() && codes.contains(&r.code.to_lowercase()) {
            skipped.push((r.line, format!("a customer with code \"{}\" already exists", r.code)));
        } else if !r.email.is_empty() && emails.contains(&r.email.to_lowercase()) {
            skipped.push((r.line, format!("a customer with email {} already exists", r.email)));
        } else {
            to_insert.push(r);
        }
    }
    skipped.sort_by_key(|s| s.0);

    let now = timeutil::now();
    let mut created: Vec<Value> = Vec::with_capacity(to_insert.len());
    let mut tx = st.db.begin().await?;
    for r in &to_insert {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO customers (business_id, name, email, phone, address, city, region, postcode, code, note, points, created_at) \
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?) RETURNING id",
        )
        .bind(ctx.business_id)
        .bind(&r.name)
        .bind(&r.email)
        .bind(&r.phone)
        .bind(&r.address)
        .bind(&r.city)
        .bind(&r.region)
        .bind(&r.postcode)
        .bind(&r.code)
        .bind(&r.note)
        .bind(r.points)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        created.push(json!({
            "id": id, "name": r.name, "email": r.email, "phone": r.phone, "address": r.address, "city": r.city,
            "region": r.region, "postcode": r.postcode, "code": r.code, "note": r.note, "points": r.points,
            "visits": 0, "total_spent": 0, "first_visit": null, "last_visit": null, "created_at": now,
        }));
    }
    tx.commit().await?;

    // One customers.updated event per new customer, only when someone is listening.
    let hooks: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM webhooks WHERE business_id = ? AND event = 'customers.updated' AND enabled = 1",
    )
    .bind(ctx.business_id)
    .fetch_one(&st.db)
    .await?;
    if hooks > 0 {
        for c in created.iter().cloned() {
            webhooks::fire(&st, ctx.business_id, "customers.updated", c);
        }
    }

    let n = created.len();
    let body = html! {
        div.notice {
            "Created " (n) @if n == 1 { " customer." } @else { " customers." }
            @if !skipped.is_empty() {
                " " (skipped.len()) @if skipped.len() == 1 { " line was" } @else { " lines were" } " skipped."
            }
        }
        @if !skipped.is_empty() {
            div.card {
                h2 { "Skipped lines" }
                table.data {
                    thead { tr { th.num { "Line" } th { "Reason" } } }
                    tbody {
                        @for (line, reason) in &skipped {
                            tr { td.num { (line) } td { (reason) } }
                        }
                    }
                }
            }
        }
        div.form-actions {
            a.btn.primary href="/customers" { "Go to customers" }
            a.btn href="/customers/import" { "Import more" }
        }
    };
    Ok(ui::page(&ctx, "Import customers", "/customers", body))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(line: usize, f: &[&str]) -> Record {
        Record { line, fields: f.iter().map(|s| s.to_string()).collect() }
    }

    #[test]
    fn csv_basic_and_quoting() {
        let t = "name,note\r\nAna,\"likes tea, no sugar\"\nBo,\"says \"\"hi\"\"\"\n";
        assert_eq!(
            csv_records(t).unwrap(),
            vec![rec(1, &["name", "note"]), rec(2, &["Ana", "likes tea, no sugar"]), rec(3, &["Bo", "says \"hi\""])]
        );
    }

    #[test]
    fn csv_multiline_bom_and_no_trailing_newline() {
        let t = "\u{feff}name,note\nAna,\"line one\r\nline two\"\nBo,x";
        assert_eq!(
            csv_records(t).unwrap(),
            vec![rec(1, &["name", "note"]), rec(2, &["Ana", "line one\nline two"]), rec(4, &["Bo", "x"])]
        );
        // Empty trailing fields are kept.
        assert_eq!(csv_records("a,,\n").unwrap(), vec![rec(1, &["a", "", ""])]);
    }

    #[test]
    fn csv_unterminated_quote() {
        assert_eq!(csv_records("name\n\"Ana\nBo\n"), Err(2));
    }

    #[test]
    fn import_rows_and_points() {
        let t = "name,email,phone,code,note,points\n\
                 Ana Lim,ana@example.com,0123,C1,VIP,12.50\n\
                 \n\
                 Bo,,,,,\n\
                 \"Chan, Mei\",mei@example.com,,C2,\"note, with comma\",\"1,000\"\n";
        let p = parse_import(t, 2).unwrap();
        assert!(p.skipped.is_empty(), "{:?}", p.skipped);
        assert_eq!(p.rows.len(), 3);
        assert_eq!(p.rows[0].line, 2);
        assert_eq!(p.rows[0].points, 1250);
        assert_eq!(p.rows[0].code, "C1");
        assert_eq!(p.rows[1].line, 4);
        assert_eq!(p.rows[1].name, "Bo");
        assert_eq!(p.rows[1].points, 0);
        assert_eq!(p.rows[2].name, "Chan, Mei");
        assert_eq!(p.rows[2].note, "note, with comma");
        assert_eq!(p.rows[2].points, 100_000);
        // Zero-decimal currency: points are whole units.
        assert_eq!(parse_import("name,points\nA,150\n", 0).unwrap().rows[0].points, 150);
    }

    #[test]
    fn import_header_by_name_and_extra_columns() {
        let t = "Points,NAME,visits,city\n5,Ana,3,Ipoh\n";
        let p = parse_import(t, 2).unwrap();
        assert_eq!(p.rows.len(), 1);
        assert_eq!(p.rows[0].name, "Ana");
        assert_eq!(p.rows[0].points, 500);
        assert_eq!(p.rows[0].city, "Ipoh");
        assert_eq!(p.rows[0].email, "");
    }

    #[test]
    fn import_skips_with_reasons() {
        let t = "name,email,phone,code,note,points\n\
                 ,a@x.com,,,,\n\
                 Bad Email,not-an-email,,,,\n\
                 Neg,,,,,-5\n\
                 NaN,,,,,abc\n\
                 Ok One,one@x.com,,K1,,1\n\
                 Dup Code,,,k1,,\n\
                 Dup Mail,ONE@x.com,,,,\n\
                 Too,many,fields,a,b,c,d\n";
        let p = parse_import(t, 2).unwrap();
        assert_eq!(p.rows.len(), 1);
        assert_eq!(p.rows[0].name, "Ok One");
        let lines: Vec<usize> = p.skipped.iter().map(|s| s.0).collect();
        assert_eq!(lines, vec![2, 3, 4, 5, 7, 8, 9]);
        assert!(p.skipped[0].1.contains("name is missing"));
        assert!(p.skipped[1].1.contains("not a valid email"));
        assert!(p.skipped[2].1.contains("negative"));
        assert!(p.skipped[3].1.contains("not an amount"));
        assert!(p.skipped[4].1.contains("line 6"));
        assert!(p.skipped[5].1.contains("line 6"));
        assert!(p.skipped[6].1.contains("7 values"));
    }

    #[test]
    fn import_rejects_missing_header_or_empty() {
        assert!(parse_import("", 2).is_err());
        assert!(parse_import("\n\n", 2).is_err());
        let e = parse_import("Ana,ana@x.com\n", 2).unwrap_err();
        assert!(e.contains("header"), "{e}");
        assert!(parse_import("name\n\"Ana\n", 2).unwrap_err().contains("never closed"));
    }
}
