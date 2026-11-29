//! E-invoice screens: the document list, the monthly consolidated e-invoice (preview and create), document detail
//! (submit, refresh, cancel, JSON), the taxpayer setup (permission `settings`), an individual e-invoice for one
//! receipt issued by staff, and the public buyer request page `/e/{token}` reached from the receipt QR code.

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use axum_extra::extract::Form;
use maud::{html, Markup, PreEscaped};
use serde::Deserialize;

use crate::{
    auth::{self, Business, Ctx},
    einvoice::{self as ei, DocRow, Excluded, Settings, Treatment, Window},
    error::{bad, AppError, AppResult},
    i18n::{self, t},
    money,
    state::AppState,
    timeutil, ui,
};

const LIST: &str = "/einvoice";
const SETUP: &str = "/einvoice/setup";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/einvoice", get(list))
        .route("/einvoice/consolidate", get(preview).post(consolidate))
        .route("/einvoice/setup", get(setup).post(save_setup))
        .route("/einvoice/setup/test", post(test_connection))
        .route("/einvoice/receipts/{id}", get(receipt_page).post(receipt_issue))
        .route("/einvoice/{id}", get(detail))
        .route("/einvoice/{id}/json", get(json_download))
        .route("/einvoice/{id}/submit", post(submit))
        .route("/einvoice/{id}/refresh", post(refresh))
        .route("/einvoice/{id}/cancel", post(cancel))
        .route("/einvoice/{id}/delete", post(delete))
        .route("/e/{token}", get(public_page).post(public_submit))
}

/// Business refusals become a 400 page with their message; anything else is an internal error.
fn refused(e: anyhow::Error) -> AppError {
    match ei::refusal(&e) {
        Some(m) => bad(m),
        None => AppError::from(e),
    }
}

fn status_badge(status: &str) -> Markup {
    let (class, label) = match status {
        "submitted" => ("badge accent", t("Submitted")),
        "valid" => ("badge ok", t("Valid")),
        "invalid" => ("badge danger", t("Invalid")),
        "cancelled" => ("badge warn", t("Cancelled")),
        _ => ("badge", t("Draft")),
    };
    html! { span class=(class) { (label) } }
}

fn kind_label(kind: &str, type_code: &str) -> &'static str {
    match (kind, type_code) {
        ("consolidated", ei::TYPE_REFUND_NOTE) => t("Consolidated refund note"),
        ("consolidated", _) => t("Consolidated"),
        (_, ei::TYPE_REFUND_NOTE) => t("Refund note"),
        _ => t("Individual"),
    }
}

fn month_label(period: &str) -> String {
    match ei::period_bounds(period) {
        Some((from, _)) => timeutil::localize(from.format("%b %Y").to_string(), &i18n::current()),
        None => period.to_string(),
    }
}

fn short_uuid(u: &str) -> String {
    if u.len() > 10 {
        format!("{}…", &u[..10])
    } else {
        u.to_string()
    }
}

fn env_label(env: &str) -> &'static str {
    if env == "production" {
        t("Production (live)")
    } else {
        t("Sandbox (pre-production)")
    }
}

// ---------- list ----------

#[derive(Deserialize, Default)]
struct ListQuery {
    page: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct ListRow {
    id: i64,
    kind: String,
    type_code: String,
    number: String,
    period: Option<String>,
    receipt_id: Option<i64>,
    receipt_number: Option<String>,
    buyer_name: String,
    tax: i64,
    payable: i64,
    status: String,
    uuid: Option<String>,
    long_id: Option<String>,
    environment: String,
    created_at: i64,
}

async fn list(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ListQuery>) -> AppResult<Html<String>> {
    ctx.require("reports")?;
    let page = q.page.unwrap_or(0).max(0);
    let mut conn = st.db.acquire().await?;
    let ready = ei::load_settings(&mut conn, ctx.business_id).await?.map(|s| s.is_ready()).unwrap_or(false);
    let mut rows: Vec<ListRow> = sqlx::query_as(
        "SELECT d.id, d.kind, d.type_code, d.number, d.period, d.receipt_id, r.number AS receipt_number, d.buyer_name, d.tax, \
                d.payable, d.status, d.uuid, d.long_id, d.environment, d.created_at \
         FROM einvoice_documents d LEFT JOIN receipts r ON r.id = d.receipt_id \
         WHERE d.business_id = ? ORDER BY d.created_at DESC, d.id DESC LIMIT 51 OFFSET ?",
    )
    .bind(ctx.business_id)
    .bind(page * 50)
    .fetch_all(&mut *conn)
    .await?;
    let has_more = rows.len() > 50;
    rows.truncate(50);
    let today = timeutil::local_date(timeutil::now(), ctx.tz());
    let body = html! {
        @if !ready {
            div.notice {
                (ctx.t("E-invoicing isn't set up yet."))
                @if ctx.can("settings") { " " a href=(SETUP) { (ctx.t("Fill in your taxpayer details")) } }
            }
        }
        div.toolbar {
            form.inline method="get" action="/einvoice/consolidate" {
                input type="month" name="month" value=(ei::previous_period(today)) required aria-label=(ctx.t("Month"));
                " "
                button.btn.primary type="submit" { (ctx.t("Preview consolidated e-invoice")) }
            }
            span.spacer {}
            @if ctx.can("settings") { a.btn href=(SETUP) { (ctx.t("E-invoice setup")) } }
        }
        p.muted { (ctx.t("Sales without an individual e-invoice are reported to LHDN each month in one consolidated e-invoice, due within 7 days after the month ends. Buyers who want their own e-invoice scan the QR code on their receipt."))
        }
        @if rows.is_empty() {
            (ui::empty(ctx.t("No e-invoices yet."), None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Number")) } th { (ctx.t("Type")) } th { (ctx.t("Period or receipt")) } th { (ctx.t("Buyer")) }
                        th.num { (ctx.t("Tax")) } th.num { (ctx.t("Total")) } th { (ctx.t("Status")) } th { "UUID" } th { (ctx.t("Created")) }
                    } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { a href=(format!("/einvoice/{}", r.id)) { (r.number) } }
                                td { (kind_label(&r.kind, &r.type_code)) }
                                td {
                                    @if let Some(p) = &r.period { (month_label(p)) }
                                    @else if let (Some(rid), Some(n)) = (r.receipt_id, &r.receipt_number) { a href=(format!("/einvoice/receipts/{rid}")) { (n) } }
                                }
                                td { (r.buyer_name) }
                                td.num { (ctx.money(r.tax)) }
                                td.num { (ctx.money(r.payable)) }
                                td { (status_badge(&r.status)) }
                                td {
                                    @if let Some(u) = &r.uuid {
                                        @match (&r.long_id, r.status.as_str()) {
                                            (Some(l), "valid") => { a href=(ei::EnvConfig::from_env(&r.environment).validation_link(u, l)) target="_blank" rel="noopener" title=(ctx.t("Open the validation page")) { code { (short_uuid(u)) } } }
                                            _ => { code { (short_uuid(u)) } }
                                        }
                                    }
                                }
                                td { (ctx.dt(r.created_at)) }
                            }
                        }
                    }
                }
            }
            (ui::pager(LIST, page, has_more))
        }
    };
    Ok(ui::page(&ctx, ctx.t("E-invoices"), LIST, body))
}

// ---------- consolidated e-invoice ----------

#[derive(Deserialize, Default)]
struct MonthQuery {
    month: Option<String>,
}

fn setup_needed(ctx: &Ctx) -> Markup {
    html! {
        div.notice {
            (ctx.t("Fill in the e-invoice setup first."))
            @if ctx.can("settings") { " " a href=(SETUP) { (ctx.t("E-invoice setup")) } }
        }
    }
}

fn treatment_text(ctx: &Ctx, tr: &Treatment) -> Markup {
    match tr {
        Treatment::Netted { sale } => html! { (ctx.tf("Subtracted from receipt {} in this e-invoice", &[sale])) },
        Treatment::ConsolidatedNote { orig } => html! { (ctx.tf("Consolidated refund note referring to {}", &[&orig.number])) },
        Treatment::NotEInvoiced => html! { span.badge.warn { (ctx.t("Consolidated refund note with reference NA: the sale wasn't in any e-invoice")) } },
        Treatment::IndividualNote { orig, .. } => html! { (ctx.tf("Refund note to the buyer of {}", &[&orig.number])) },
        Treatment::Reported { number } => html! { (ctx.tf("Already in {}", &[number])) },
        Treatment::Blocked(msg) => html! { span.badge.danger { (msg) } },
    }
}

async fn preview(ctx: Ctx, State(st): State<AppState>, Query(q): Query<MonthQuery>) -> AppResult<Html<String>> {
    ctx.require("reports")?;
    let today = timeutil::local_date(timeutil::now(), ctx.tz());
    let period = q.month.filter(|m| !m.trim().is_empty()).unwrap_or_else(|| ei::previous_period(today));
    if ei::period_bounds(&period).is_none() {
        return Err(bad(ctx.t("Pick a month.")));
    }
    let title = ctx.tf("Consolidated e-invoice for {}", &[&month_label(&period)]);
    let mut conn = st.db.acquire().await?;
    let Some(settings) = ei::load_settings(&mut conn, ctx.business_id).await?.filter(|s| s.is_ready()) else {
        return Ok(ui::page(&ctx, &title, LIST, setup_needed(&ctx)));
    };
    let plan = ei::plan_month(&mut conn, ctx.business_id, ctx.tz(), &period, settings.relaxation).await.map_err(refused)?;
    let total = plan.amounts();
    let ended = plan.ended(today);
    let can_create = ended && plan.existing.is_empty() && plan.blockers.is_empty() && plan.has_work();
    let refund_note = plan.refund_note_model();
    let individual_notes = plan.refunds.iter().filter(|r| matches!(r.treatment, Treatment::IndividualNote { .. })).count();
    let parts = plan.invoice_models().len();
    let body = html! {
        div.toolbar {
            a.btn href=(LIST) { "← " (ctx.t("E-invoices")) }
            form.inline method="get" action="/einvoice/consolidate" {
                input type="month" name="month" value=(period) required aria-label=(ctx.t("Month"));
                " " button.btn type="submit" { (ctx.t("Show")) }
            }
        }
        @if !ended {
            div.notice { (ctx.t("This month hasn't ended yet. Buyers can still ask for their own e-invoice until the end of the month, so it can only be consolidated afterwards.")) }
        } @else if today > plan.deadline() && plan.existing.is_empty() {
            p.alert { (ctx.tf("The deadline was {}. Submit as soon as possible.", &[&plan.deadline().format("%Y-%m-%d")])) }
        } @else if plan.existing.is_empty() {
            div.notice { (ctx.tf("Submit by {} (7 days after the month ends).", &[&plan.deadline().format("%Y-%m-%d")])) }
        }
        @if !plan.existing.is_empty() {
            div.notice {
                (ctx.t("This month already has a consolidated e-invoice:")) " "
                @for (id, number, status) in &plan.existing { a href=(format!("/einvoice/{id}")) { (number) } " " (status_badge(status)) " " }
            }
        }
        @for b in &plan.blockers { p.alert { (b) } }
        div.kpis {
            div.kpi { div.label { (ctx.t("Receipts included")) } div.value { (plan.included.len()) } }
            div.kpi { div.label { (ctx.t("Total excluding tax")) } div.value { (ctx.money(total.excl)) } }
            div.kpi { div.label { (ctx.t("Tax")) } div.value { (ctx.money(total.tax())) } }
            div.kpi { div.label { (ctx.t("Total including tax")) } div.value { (ctx.money(total.total())) } }
            div.kpi { div.label { (ctx.t("Cash rounding")) } div.value { (ctx.money(plan.rounding())) } }
        }
        div.card {
            h2 { (ctx.t("Tax per rate")) }
            @if total.taxes.is_empty() { p.muted { (ctx.t("No sales to report.")) } } @else {
                table.data {
                    thead { tr { th { (ctx.t("Tax type")) } th.num { (ctx.t("Rate")) } th.num { (ctx.t("Taxable amount")) } th.num { (ctx.t("Tax")) } } }
                    tbody {
                        @for ((ty, _), (rate, taxable, amount)) in &total.taxes {
                            tr { td { (tax_type_label(ty)) } td.num { (money::fmt_pct(*rate)) "%" } td.num { (ctx.money(*taxable)) } td.num { (ctx.money(*amount)) } }
                        }
                    }
                }
            }
        }
        div.card {
            h2 { (ctx.t("Lines")) }
            p.muted { (ctx.t("Each line is a run of consecutive receipt numbers; any gap starts a new line.")) }
            @if parts > 1 { p.muted { (ctx.tf("The lines are split over {} e-invoices to stay under LHDN's size limit.", &[&parts])) } }
            @if plan.chains.is_empty() { p.muted { (ctx.t("No sales to report.")) } } @else {
                div.table-wrap { table.data {
                    thead { tr { th { (ctx.t("Description")) } th.num { (ctx.t("Receipts")) } th.num { (ctx.t("Excluding tax")) } th.num { (ctx.t("Tax")) } th.num { (ctx.t("Total")) } } }
                    tbody {
                        @for c in &plan.chains {
                            tr { td { (c.line.description) } td.num { (c.line.receipts) } td.num { (ctx.money(c.line.excl)) } td.num { (ctx.money(c.line.tax())) } td.num { (ctx.money(c.line.excl + c.line.tax())) } }
                        }
                    }
                } }
            }
        }
        @if !plan.excluded.is_empty() {
            div.card {
                h2 { (ctx.t("Receipts left out")) }
                div.table-wrap { table.data {
                    thead { tr { th { (ctx.t("Receipt")) } th { (ctx.t("Date")) } th.num { (ctx.t("Total")) } th { (ctx.t("Why")) } } }
                    tbody {
                        @for x in &plan.excluded {
                            tr {
                                td { a href=(format!("/einvoice/receipts/{}", x.id)) { (x.number) } }
                                td { (ctx.dt(x.created_at)) }
                                td.num { (ctx.money(x.total)) }
                                td {
                                    @match &x.reason {
                                        Excluded::Individual { doc_id, number, status } => {
                                            (ctx.t("Has its own e-invoice")) " " a href=(format!("/einvoice/{doc_id}")) { (number) } " " (status_badge(status))
                                        }
                                        Excluded::OverLimit => {
                                            span.badge.danger { (ctx.t("Over RM10,000: needs its own e-invoice")) } " "
                                            a href=(format!("/einvoice/receipts/{}", x.id)) { (ctx.t("Issue e-invoice")) }
                                        }
                                        Excluded::FullyRefunded => { (ctx.t("Refunded in full within the month")) }
                                    }
                                }
                            }
                        }
                    }
                } }
            }
        }
        @if !plan.refunds.is_empty() {
            div.card {
                h2 { (ctx.t("Refunds in this month")) }
                p.muted { (ctx.t("A refund of a sale from the same month is subtracted from that sale. A refund of a sale reported earlier is reported in a refund note that refers to the earlier e-invoice.")) }
                div.table-wrap { table.data {
                    thead { tr { th { (ctx.t("Refund")) } th { (ctx.t("Date")) } th { (ctx.t("Original receipt")) } th.num { (ctx.t("Total")) } th { (ctx.t("How it is reported")) } } }
                    tbody {
                        @for r in &plan.refunds {
                            tr { td { (r.number) } td { (ctx.dt(r.created_at)) } td { (r.orig_number) } td.num { (ctx.money(r.amounts.total())) } td { (treatment_text(&ctx, &r.treatment)) } }
                        }
                    }
                } }
            }
        }
        div.card {
            @if let Some((m, _)) = &refund_note { p { (ctx.tf("A consolidated refund note of {} will also be created.", &[&ctx.money(m.payable())])) } }
            @if individual_notes > 0 { p { (ctx.tf("{} refund notes to buyers with their own e-invoice will also be created.", &[&individual_notes])) } }
            form method="post" action="/einvoice/consolidate" {
                input type="hidden" name="month" value=(period);
                button.btn.primary type="submit" disabled[!can_create] { (ctx.t("Create consolidated e-invoice")) }
            }
            p.muted { (ctx.t("This creates drafts. Nothing is sent to LHDN until you submit them.")) }
        }
    };
    Ok(ui::page(&ctx, &title, LIST, body))
}

fn tax_type_label(code: &str) -> &'static str {
    if code == "06" {
        return t("Not applicable (no tax)");
    }
    ei::TAX_TYPES.iter().find(|(c, _)| *c == code).map(|(_, l)| t(l)).unwrap_or("")
}

#[derive(Deserialize)]
struct MonthForm {
    month: String,
}

async fn consolidate(ctx: Ctx, State(st): State<AppState>, Form(f): Form<MonthForm>) -> AppResult<Redirect> {
    ctx.require("reports")?;
    let today = timeutil::local_date(timeutil::now(), ctx.tz());
    let mut tx = st.db.begin().await?;
    let Some(settings) = ei::load_settings(&mut tx, ctx.business_id).await?.filter(|s| s.is_ready()) else {
        return Err(bad(ctx.t("Fill in the e-invoice setup first.")));
    };
    let plan = ei::plan_month(&mut tx, ctx.business_id, ctx.tz(), f.month.trim(), settings.relaxation).await.map_err(refused)?;
    if !plan.ended(today) {
        return Err(bad(ctx.t("A month can only be consolidated after it has ended.")));
    }
    let ids = ei::create_from_plan(&mut tx, ctx.business_id, &plan, &settings.environment, ctx.employee_id).await.map_err(refused)?;
    tx.commit().await?;
    Ok(Redirect::to(&format!("/einvoice/{}", ids[0])))
}

// ---------- document ----------

async fn load(st: &AppState, ctx: &Ctx, id: i64) -> AppResult<DocRow> {
    let mut conn = st.db.acquire().await?;
    ei::load_doc(&mut conn, ctx.business_id, id).await?.ok_or(AppError::NotFound)
}

/// The JSON as submitted, or (for a draft) a preview built now without signature.
fn document_json(doc: &DocRow, settings: Option<&Settings>) -> Option<String> {
    if !doc.json.is_empty() {
        return Some(doc.json.clone());
    }
    let (m, s) = (doc.model()?, settings.filter(|s| s.is_ready())?);
    Some(ei::build_invoice(&m, &doc.number, &s.supplier(), chrono::Utc::now(), "1.1").to_min())
}

async fn detail(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("reports")?;
    let doc = load(&st, &ctx, id).await?;
    let mut conn = st.db.acquire().await?;
    let settings = ei::load_settings(&mut conn, ctx.business_id).await?;
    let receipt_number: Option<String> = match doc.receipt_id {
        Some(rid) => sqlx::query_scalar("SELECT number FROM receipts WHERE id = ? AND business_id = ?").bind(rid).bind(ctx.business_id).fetch_optional(&mut *conn).await?,
        None => None,
    };
    drop(conn);
    let model = doc.model();
    let cfg = ei::EnvConfig::from_env(settings.as_ref().map(|s| s.environment.as_str()).unwrap_or("sandbox"));
    let now = timeutil::now();
    let json = document_json(&doc, settings.as_ref());
    let link = doc.validation_link();
    let base = format!("/einvoice/{}", doc.id);
    let body = html! {
        div.toolbar {
            a.btn href=(LIST) { "← " (ctx.t("E-invoices")) }
            span.spacer {}
            @if doc.can_submit() {
                (ui::post_button(&format!("{base}/submit"), ctx.t("Submit to LHDN"), "primary", None))
            }
            @if matches!(doc.status.as_str(), "submitted" | "valid") {
                (ui::post_button(&format!("{base}/refresh"), ctx.t("Refresh status"), "", None))
            }
            @if doc.can_submit() {
                (ui::post_button(&format!("{base}/delete"), ctx.t("Delete"), "danger", Some(ctx.t("Delete this e-invoice? Its receipts become available again."))))
            }
            a.btn href=(format!("{base}/json")) { (ctx.t("Download JSON")) }
        }
        @if doc.can_submit() && !cfg.credentials_set() {
            div.notice { (ctx.t("To submit, set MYINVOIS_CLIENT_ID and MYINVOIS_CLIENT_SECRET on the server.")) }
        }
        @if !doc.error.is_empty() {
            p.alert { strong { (ctx.t("Message from MyInvois:")) } " " (doc.error) }
        }
        @if doc.kind == "individual" && doc.type_code == ei::TYPE_INVOICE && doc.status == "cancelled" {
            @if let Some(rid) = doc.receipt_id {
                div.notice {
                    (ctx.t("This sale is no longer reported in any e-invoice. Issue a corrected e-invoice for the receipt, or leave it for the month's consolidated e-invoice if that hasn't been created yet."))
                    " " a href=(format!("/einvoice/receipts/{rid}")) { (ctx.t("Issue e-invoice")) }
                }
            }
        }
        div.kpis {
            div.kpi { div.label { (ctx.t("Status")) } div.value { (status_badge(&doc.status)) } }
            div.kpi { div.label { (ctx.t("Total excluding tax")) } div.value { (ctx.money(doc.total_excl)) } }
            div.kpi { div.label { (ctx.t("Tax")) } div.value { (ctx.money(doc.tax)) } }
            div.kpi { div.label { (ctx.t("Total payable")) } div.value { (ctx.money(doc.payable)) } }
        }
        div.card {
            h2 { (kind_label(&doc.kind, &doc.type_code)) " " (doc.number) @if doc.part > 1 { " · " (ctx.tf("part {}", &[&doc.part])) } }
            table.data { tbody {
                @if let Some(p) = &doc.period { tr { th { (ctx.t("Period")) } td { (month_label(p)) } } }
                @if let (Some(rid), Some(n)) = (doc.receipt_id, &receipt_number) { tr { th { (ctx.t("Receipt")) } td { a href=(format!("/einvoice/receipts/{rid}")) { (n) } } } }
                @if let Some(m) = &model {
                    tr { th { (ctx.t("Buyer")) } td { (m.buyer.name) " · TIN " (m.buyer.tin) @if m.buyer.id_number != "NA" { " · " (m.buyer.id_type) " " (m.buyer.id_number) } } }
                    @if !m.refs.is_empty() {
                        tr { th { (ctx.t("Refers to")) } td { @for r in &m.refs { code { (r.number) " / " (r.uuid) } " " } } }
                    }
                }
                tr { th { (ctx.t("Environment")) } td { (env_label(&doc.environment)) } }
                @if let Some(u) = &doc.submission_uid { tr { th { (ctx.t("Submission UID")) } td { code { (u) } } } }
                @if let Some(u) = &doc.uuid { tr { th { "UUID" } td { code { (u) } } } }
                @if let Some(l) = &doc.long_id { tr { th { (ctx.t("Long ID")) } td { code { (l) } } } }
                @if doc.submitted_at.is_some() { tr { th { (ctx.t("Signature")) } td { @if doc.signed { (ctx.t("Signed (version 1.1)")) } @else { (ctx.t("Not signed (version 1.0)")) } } } }
                tr { th { (ctx.t("Created")) } td { (ctx.dt(doc.created_at)) } }
                @if let Some(ts) = doc.submitted_at { tr { th { (ctx.t("Submitted")) } td { (ctx.dt(ts)) } } }
                @if let Some(ts) = doc.validated_at { tr { th { (ctx.t("Validated")) } td { (ctx.dt(ts)) } } }
                @if let Some(ts) = doc.cancelled_at { tr { th { (ctx.t("Cancelled")) } td { (ctx.dt(ts)) } } }
                @if let Some(ts) = doc.checked_at { tr { th { (ctx.t("Last checked")) } td { (ctx.dt(ts)) } } }
            } }
        }
        @if let Some(l) = &link {
            div.card {
                h2 { (ctx.t("Validation")) }
                p { a href=(l) target="_blank" rel="noopener" { (l) } }
                div style="max-width:180px" { (PreEscaped(ei::qr_svg(l))) }
            }
        }
        @if let Some(until) = doc.cancel_until(now) {
            div.card {
                h2 { (ctx.t("Cancel")) }
                p.muted { (ctx.tf("A valid e-invoice can be cancelled until {} (72 hours after validation). After that, issue a refund note instead.", &[&ctx.dt(until)])) }
                form.stack method="post" action=(format!("{base}/cancel")) data-confirm=(ctx.t("Cancel this e-invoice at LHDN? This can't be undone.")) {
                    label.field { span { (ctx.t("Reason")) } input name="reason" required minlength="3" maxlength="300" placeholder=(ctx.t("e.g. Wrong buyer details")); }
                    div.form-actions { button.btn.danger type="submit" { (ctx.t("Cancel e-invoice")) } }
                }
            }
        }
        @if let Some(m) = &model {
            div.card {
                h2 { (ctx.t("Lines")) }
                div.table-wrap { table.data {
                    thead { tr {
                        th { "#" } th { (ctx.t("Description")) } th.num { (ctx.t("Quantity")) } th.num { (ctx.t("Unit price")) }
                        th.num { (ctx.t("Discount")) } th.num { (ctx.t("Excluding tax")) } th.num { (ctx.t("Tax")) } th { (ctx.t("Tax type")) }
                    } }
                    tbody {
                        @for (i, l) in m.lines.iter().enumerate() {
                            tr {
                                td { (i + 1) } td { (l.description) } td.num { (money::fmt_qty(l.quantity)) } td.num { (ctx.money(l.unit_price)) }
                                td.num { (ctx.money(l.discount)) } td.num { (ctx.money(l.excl)) } td.num { (ctx.money(l.tax())) }
                                td { @for tx in &l.taxes { (tax_type_label(&tx.tax_type)) " " (money::fmt_pct(tx.rate)) "% " } }
                            }
                        }
                    }
                    tfoot {
                        @if m.rounding != 0 { tr { td colspan="6" { (ctx.t("Cash rounding")) } td.num { (ctx.money(m.rounding)) } td {} } }
                        tr { td colspan="5" { strong { (ctx.t("Total")) } } td.num { (ctx.money(m.excl())) } td.num { (ctx.money(m.tax())) } td { strong { (ctx.money(m.payable())) } } }
                    }
                } }
            }
        }
        @if let Some(j) = &json {
            details.card {
                summary { strong { (ctx.t("Document JSON")) } " " span.muted { @if doc.json.is_empty() { (ctx.t("(preview: the issue time and the signature are added when it is submitted)")) } @else { (ctx.t("(as submitted)")) } } }
                pre style="white-space:pre-wrap;word-break:break-all;max-height:560px;overflow:auto;font-size:12px" { (ei::pretty(j)) }
            }
        }
    };
    Ok(ui::page(&ctx, &format!("{} {}", ctx.t("E-invoice"), doc.number), LIST, body))
}

async fn json_download(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Response> {
    ctx.require("reports")?;
    let doc = load(&st, &ctx, id).await?;
    let mut conn = st.db.acquire().await?;
    let settings = ei::load_settings(&mut conn, ctx.business_id).await?;
    let json = document_json(&doc, settings.as_ref()).ok_or_else(|| bad(ctx.t("Fill in the e-invoice setup first.")))?;
    let name: String = doc.number.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
    Ok((
        [
            (header::CONTENT_TYPE, "application/json; charset=utf-8".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}.json\"")),
        ],
        json,
    )
        .into_response())
}

async fn submit(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("reports")?;
    let doc = load(&st, &ctx, id).await?;
    ei::submit_document(&st.db, &st.http, ctx.business_id, doc.id).await.map_err(refused)?;
    Ok(Redirect::to(&format!("/einvoice/{}", doc.id)))
}

async fn refresh(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("reports")?;
    let doc = load(&st, &ctx, id).await?;
    ei::refresh_document(&st.db, &st.http, ctx.business_id, doc.id).await.map_err(refused)?;
    Ok(Redirect::to(&format!("/einvoice/{}", doc.id)))
}

#[derive(Deserialize)]
struct CancelForm {
    #[serde(default)]
    reason: String,
}

async fn cancel(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<CancelForm>) -> AppResult<Redirect> {
    ctx.require("reports")?;
    let doc = load(&st, &ctx, id).await?;
    ei::cancel_document(&st.db, &st.http, ctx.business_id, doc.id, &f.reason).await.map_err(refused)?;
    Ok(Redirect::to(&format!("/einvoice/{}", doc.id)))
}

async fn delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("reports")?;
    let doc = load(&st, &ctx, id).await?;
    if !doc.can_submit() {
        return Err(bad(ctx.t("Only draft or invalid e-invoices can be deleted.")));
    }
    sqlx::query("DELETE FROM einvoice_documents WHERE id = ? AND business_id = ?").bind(doc.id).bind(ctx.business_id).execute(&st.db).await?;
    Ok(Redirect::to(LIST))
}

// ---------- setup ----------

#[derive(Deserialize, Default)]
struct SetupForm {
    #[serde(default)]
    environment: String,
    #[serde(default)]
    legal_name: String,
    #[serde(default)]
    tin: String,
    #[serde(default)]
    id_type: String,
    #[serde(default)]
    id_number: String,
    #[serde(default)]
    sst_no: String,
    #[serde(default)]
    ttx_no: String,
    #[serde(default)]
    msic_code: String,
    #[serde(default)]
    activity: String,
    #[serde(default)]
    address1: String,
    #[serde(default)]
    address2: String,
    #[serde(default)]
    address3: String,
    #[serde(default)]
    postcode: String,
    #[serde(default)]
    city: String,
    #[serde(default)]
    state_code: String,
    #[serde(default)]
    phone: String,
    #[serde(default)]
    email: String,
    relaxation: Option<String>,
    #[serde(default)]
    tax_id: Vec<String>,
    #[serde(default)]
    tax_type: Vec<String>,
}

/// Credentials and certificate status, read from the environment. Shows whether each value is set, never the value
/// of a secret.
fn credentials_card(ctx: &Ctx, environment: &str) -> Markup {
    let cfg = ei::EnvConfig::from_env(environment);
    let set = |b: bool| html! { @if b { span.badge.ok { (ctx.t("Set")) } } @else { span.badge.warn { (ctx.t("Not set")) } } };
    let signer = ei::Signer::load(&cfg);
    html! {
        div.card {
            h2 { (ctx.t("Connection")) }
            p.muted { (ctx.t("Credentials come only from environment variables on the server and are never stored in Sini Mart.")) }
            table.data { tbody {
                tr { th { code { "MYINVOIS_CLIENT_ID" } } td { (set(cfg.client_id_set)) } }
                tr { th { code { "MYINVOIS_CLIENT_SECRET" } } td { (set(cfg.secret_set())) } }
                tr { th { code { "MYINVOIS_CERT_PATH" } } td {
                    @match (&cfg.cert_path, &signer) {
                        (None, _) => { (set(false)) " " span.muted { (ctx.t("Without a certificate, documents are sent as version 1.0 without a signature.")) } }
                        (Some(p), Ok(Some(s))) => {
                            span.badge.ok { (ctx.t("Certificate loaded")) } " " code { (p) } br;
                            span.muted { (s.subject) " · " (ctx.t("issued by")) " " (s.issuer) " · " (ctx.t("valid until")) " " (ctx.date(s.not_after)) }
                            @if s.not_after < timeutil::now() { br; span.badge.danger { (ctx.t("Expired")) } }
                        }
                        (Some(p), Err(e)) => { span.badge.danger { (ctx.t("Can't use the certificate")) } " " code { (p) } br; span.muted { (e) } }
                        (Some(p), Ok(None)) => { code { (p) } }
                    }
                } }
                tr { th { code { "MYINVOIS_CERT_PASSWORD" } } td { (set(cfg.password_set())) " " span.muted { (ctx.t("(for a .p12 file)")) } } }
                tr { th { code { "PUBLIC_URL" } } td {
                    @match &cfg.public_url { Some(u) => { code { (u) } } None => { (set(false)) " " span.muted { (ctx.t("Needed for the e-invoice QR code on receipts.")) } } }
                } }
                tr { th { code { "MYINVOIS_API_BASE" } } td { code { (cfg.api_base) } " " @if cfg.api_overridden { span.badge.accent { (ctx.t("overridden")) } } } }
                tr { th { code { "MYINVOIS_IDENTITY_BASE" } } td { code { (cfg.identity_base) } " " @if cfg.identity_overridden { span.badge.accent { (ctx.t("overridden")) } } } }
                tr { th { (ctx.t("Validation portal")) } td { code { (cfg.portal_base) } } }
                tr { th { (ctx.t("Document version")) } td {
                    @if matches!(signer, Ok(Some(_))) { (ctx.t("1.1 (signed)")) } @else { (ctx.t("1.0 (not signed)")) }
                } }
            } }
            form.inline method="post" action="/einvoice/setup/test" {
                button.btn type="submit" disabled[!cfg.credentials_set()] { (ctx.t("Test connection")) }
            }
        }
    }
}

async fn setup_page(ctx: &Ctx, st: &AppState, s: &Settings, message: Option<Markup>) -> AppResult<Html<String>> {
    let mut conn = st.db.acquire().await?;
    let taxes: Vec<(i64, String, f64)> =
        sqlx::query_as("SELECT id, name, rate FROM taxes WHERE business_id = ? ORDER BY name").bind(ctx.business_id).fetch_all(&mut *conn).await?;
    let map = ei::tax_type_map(&mut conn, ctx.business_id).await?;
    let currency_ok = ctx.biz.currency_symbol.eq_ignore_ascii_case("RM") && ctx.biz.currency_decimals == 2;
    let body = html! {
        @if let Some(m) = message { (m) }
        @if !currency_ok { p.alert { (ctx.t("E-invoices are issued in ringgit (MYR) with 2 decimals; this business uses another currency setting.")) } }
        (credentials_card(ctx, &s.environment))
        form.stack.card method="post" action=(SETUP) {
            h2 { (ctx.t("Taxpayer details")) }
            p.muted { (ctx.t("These appear as the supplier on every e-invoice. They must match your registration with LHDN.")) }
            label.field { span { (ctx.t("Environment")) }
                select name="environment" {
                    option value="sandbox" selected[s.environment != "production"] { (ctx.t("Sandbox (pre-production)")) }
                    option value="production" selected[s.environment == "production"] { (ctx.t("Production (live)")) }
                }
            }
            label.field { span { (ctx.t("Registered name")) } input name="legal_name" value=(s.legal_name) required maxlength="300"; }
            div.grid3 {
                label.field { span { (ctx.t("TIN")) } input name="tin" value=(s.tin) required maxlength="14" placeholder="C1234567890"; }
                label.field { span { (ctx.t("ID type")) }
                    select name="id_type" { @for (code, label) in ei::ID_TYPES { option value=(code) selected[s.id_type == *code] { (ctx.t(label)) } } }
                }
                label.field { span { (ctx.t("ID number")) } input name="id_number" value=(s.id_number) required maxlength="20"; }
            }
            div.grid2 {
                label.field { span { (ctx.t("SST registration number (or NA)")) } input name="sst_no" value=(s.sst_no) maxlength="35"; }
                label.field { span { (ctx.t("Tourism tax registration number (or NA)")) } input name="ttx_no" value=(s.ttx_no) maxlength="17"; }
            }
            div.grid2 {
                label.field { span { (ctx.t("MSIC code")) } input name="msic_code" value=(s.msic_code) required pattern="[0-9]{5}" maxlength="5" placeholder="47191"; }
                label.field { span { (ctx.t("Business activity description")) } input name="activity" value=(s.activity) required maxlength="300"; }
            }
            label.field { span { (ctx.t("Address")) } input name="address1" value=(s.address1) required maxlength="150"; }
            label.field { span { (ctx.t("Address line 2")) } input name="address2" value=(s.address2) maxlength="150"; }
            label.field { span { (ctx.t("Address line 3")) } input name="address3" value=(s.address3) maxlength="150"; }
            div.grid3 {
                label.field { span { (ctx.t("Postcode")) } input name="postcode" value=(s.postcode) maxlength="10"; }
                label.field { span { (ctx.t("City")) } input name="city" value=(s.city) required maxlength="50"; }
                label.field { span { (ctx.t("State")) } select name="state_code" { @for (code, name) in ei::STATES { option value=(code) selected[s.state_code == *code] { (ctx.t(name)) } } } }
            }
            div.grid2 {
                label.field { span { (ctx.t("Phone")) } input type="tel" name="phone" value=(s.phone) required maxlength="20" placeholder="+60312345678"; }
                label.field { span { (ctx.t("Email")) } input type="email" name="email" value=(s.email) maxlength="320"; }
            }
            label.check { input type="checkbox" name="relaxation" checked[s.relaxation];
                (ctx.t("The interim relaxation period applies to us (consolidate every sale, including single sales over RM10,000)")) }
            @if !taxes.is_empty() {
                h2 { (ctx.t("Tax types")) }
                p.muted { (ctx.t("How each tax is reported to LHDN. Lines without tax are reported as \"not applicable\".")) }
                table.data {
                    thead { tr { th { (ctx.t("Tax")) } th.num { (ctx.t("Rate")) } th { (ctx.t("LHDN tax type")) } } }
                    tbody {
                        @for (id, name, rate) in &taxes {
                            tr {
                                td { (name) input type="hidden" name="tax_id" value=(id); }
                                td.num { (money::fmt_pct(*rate)) "%" }
                                td { select name="tax_type" aria-label=(ctx.t("LHDN tax type")) {
                                    @for (code, label) in ei::TAX_TYPES { option value=(code) selected[map.get(id).map(String::as_str) == Some(*code)] { (code) " · " (ctx.t(label)) } }
                                } }
                            }
                        }
                    }
                }
            }
            div.form-actions { button.btn.primary type="submit" { (ctx.t("Save")) } a.btn href=(LIST) { (ctx.t("Cancel")) } }
        }
    };
    Ok(ui::page(ctx, ctx.t("E-invoice setup"), SETUP, body))
}

async fn current_settings(ctx: &Ctx, st: &AppState) -> AppResult<Settings> {
    let mut conn = st.db.acquire().await?;
    Ok(ei::load_settings(&mut conn, ctx.business_id).await?.unwrap_or_else(|| Settings {
        environment: "sandbox".into(),
        legal_name: ctx.biz.name.clone(),
        id_type: "BRN".into(),
        sst_no: "NA".into(),
        ttx_no: "NA".into(),
        state_code: "14".into(),
        ..Default::default()
    }))
}

async fn setup(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let s = current_settings(&ctx, &st).await?;
    setup_page(&ctx, &st, &s, None).await
}

/// Validates the setup form into settings, or returns the message to show.
fn validate_setup(ctx: &Ctx, f: &SetupForm) -> Result<Settings, &'static str> {
    let upper = |v: &str| ei::clean(v, 300).to_ascii_uppercase();
    let tin: String = upper(&f.tin).chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    if !ei::valid_tin(&tin) {
        return Err(ctx.t("That TIN doesn't look right. It starts with letters, e.g. IG12345678090 or C1234567890."));
    }
    let id_type = if ei::ID_TYPES.iter().any(|(c, _)| *c == f.id_type) { f.id_type.clone() } else { "BRN".into() };
    let id_number: String = upper(&f.id_number).chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    if id_number.is_empty() || id_number.len() > if id_type == "BRN" { 20 } else { 12 } {
        return Err(ctx.t("Enter the registration or ID number."));
    }
    let na = |v: &str, max: usize| {
        let v = upper(v);
        if v.is_empty() { "NA".to_string() } else { v.chars().take(max).collect() }
    };
    let sst_no = na(&f.sst_no, 35);
    if !sst_no.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == ';') {
        return Err(ctx.t("The SST registration number can only have letters, digits, dashes and a semicolon."));
    }
    let ttx_no = na(&f.ttx_no, 17);
    if !ttx_no.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(ctx.t("The tourism tax registration number can only have letters, digits and dashes."));
    }
    let msic_code = f.msic_code.trim().to_string();
    if msic_code.len() != 5 || !msic_code.chars().all(|c| c.is_ascii_digit()) {
        return Err(ctx.t("The MSIC code has 5 digits."));
    }
    let activity = ei::clean(&f.activity, 300);
    if activity.is_empty() {
        return Err(ctx.t("Describe the business activity."));
    }
    let (address1, city) = (ei::clean(&f.address1, 150), ei::clean(&f.city, 50));
    if address1.is_empty() || city.is_empty() {
        return Err(ctx.t("Enter the address and city."));
    }
    if ei::state_name(&f.state_code).is_empty() {
        return Err(ctx.t("Choose a state."));
    }
    let Some(phone) = ei::normalize_phone(&f.phone) else { return Err(ctx.t("Enter a phone number, e.g. +60123456789.")) };
    let email = ei::clean(&f.email, 320);
    if !email.is_empty() && !ei::valid_email(&email) {
        return Err(ctx.t("Enter a valid email address."));
    }
    let legal_name = ei::clean(&f.legal_name, 300);
    Ok(Settings {
        environment: if f.environment == "production" { "production".into() } else { "sandbox".into() },
        legal_name: if legal_name.is_empty() { ctx.biz.name.clone() } else { legal_name },
        tin,
        id_type,
        id_number,
        sst_no,
        ttx_no,
        msic_code,
        activity,
        address1,
        address2: ei::clean(&f.address2, 150),
        address3: ei::clean(&f.address3, 150),
        postcode: ei::clean(&f.postcode, 10),
        city,
        state_code: f.state_code.clone(),
        phone,
        email,
        relaxation: f.relaxation.is_some(),
    })
}

async fn save_setup(ctx: Ctx, State(st): State<AppState>, Form(f): Form<SetupForm>) -> AppResult<Response> {
    ctx.require("settings")?;
    let s = match validate_setup(&ctx, &f) {
        Ok(s) => s,
        Err(msg) => {
            // keep what was typed
            let typed = Settings {
                environment: f.environment.clone(),
                legal_name: f.legal_name.clone(),
                tin: f.tin.clone(),
                id_type: f.id_type.clone(),
                id_number: f.id_number.clone(),
                sst_no: f.sst_no.clone(),
                ttx_no: f.ttx_no.clone(),
                msic_code: f.msic_code.clone(),
                activity: f.activity.clone(),
                address1: f.address1.clone(),
                address2: f.address2.clone(),
                address3: f.address3.clone(),
                postcode: f.postcode.clone(),
                city: f.city.clone(),
                state_code: f.state_code.clone(),
                phone: f.phone.clone(),
                email: f.email.clone(),
                relaxation: f.relaxation.is_some(),
            };
            let page = setup_page(&ctx, &st, &typed, Some(html! { p.alert { (msg) } })).await?;
            return Ok((StatusCode::BAD_REQUEST, page).into_response());
        }
    };
    let mut tx = st.db.begin().await?;
    sqlx::query(
        "INSERT INTO einvoice_settings (business_id, environment, legal_name, tin, id_type, id_number, sst_no, ttx_no, msic_code, activity, \
         address1, address2, address3, postcode, city, state_code, phone, email, relaxation, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) \
         ON CONFLICT(business_id) DO UPDATE SET environment = excluded.environment, legal_name = excluded.legal_name, tin = excluded.tin, \
         id_type = excluded.id_type, id_number = excluded.id_number, sst_no = excluded.sst_no, ttx_no = excluded.ttx_no, \
         msic_code = excluded.msic_code, activity = excluded.activity, address1 = excluded.address1, address2 = excluded.address2, \
         address3 = excluded.address3, postcode = excluded.postcode, city = excluded.city, state_code = excluded.state_code, \
         phone = excluded.phone, email = excluded.email, relaxation = excluded.relaxation, updated_at = excluded.updated_at",
    )
    .bind(ctx.business_id)
    .bind(&s.environment)
    .bind(&s.legal_name)
    .bind(&s.tin)
    .bind(&s.id_type)
    .bind(&s.id_number)
    .bind(&s.sst_no)
    .bind(&s.ttx_no)
    .bind(&s.msic_code)
    .bind(&s.activity)
    .bind(&s.address1)
    .bind(&s.address2)
    .bind(&s.address3)
    .bind(&s.postcode)
    .bind(&s.city)
    .bind(&s.state_code)
    .bind(&s.phone)
    .bind(&s.email)
    .bind(s.relaxation)
    .bind(timeutil::now())
    .execute(&mut *tx)
    .await?;
    for (tid, ty) in f.tax_id.iter().zip(&f.tax_type) {
        let Ok(tid) = tid.parse::<i64>() else { continue };
        if !ei::TAX_TYPES.iter().any(|(c, _)| c == ty) {
            continue;
        }
        let mine: Option<i64> = sqlx::query_scalar("SELECT id FROM taxes WHERE id = ? AND business_id = ?").bind(tid).bind(ctx.business_id).fetch_optional(&mut *tx).await?;
        if mine.is_none() {
            return Err(AppError::NotFound);
        }
        sqlx::query("INSERT INTO einvoice_tax_types (tax_id, tax_type) VALUES (?,?) ON CONFLICT(tax_id) DO UPDATE SET tax_type = excluded.tax_type")
            .bind(tid)
            .bind(ty)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(Redirect::to(SETUP).into_response())
}

async fn test_connection(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require("settings")?;
    let s = current_settings(&ctx, &st).await?;
    let cfg = ei::EnvConfig::from_env(&s.environment);
    let message = match ei::test_connection(&st.http, &cfg).await {
        Ok(secs) => html! { div.notice { strong { (ctx.t("Connected.")) } " " (ctx.tf("MyInvois issued an access token valid for {} minutes.", &[&(secs / 60)])) } },
        Err(e) => html! { p.alert { strong { (ctx.t("The connection failed.")) } " " (e) } },
    };
    setup_page(&ctx, &st, &s, Some(message)).await
}

// ---------- buyer form (staff and public) ----------

fn buyer_form(action: &str, f: &ei::BuyerForm, button: &str) -> Markup {
    html! {
        form.stack method="post" action=(action) {
            label.field { span { (t("Name (as on MyKad, passport or business registration)")) } input name="name" value=(f.name) required maxlength="300" autocomplete="name"; }
            div.grid2 {
                label.field { span { (t("ID type")) }
                    select name="id_type" {
                        @for (code, label) in ei::ID_TYPES {
                            option value=(code) selected[f.id_type == *code || (f.id_type.is_empty() && *code == "NRIC")] { (t(label)) }
                        }
                    }
                }
                label.field { span { (t("ID number")) } input name="id_number" value=(f.id_number) maxlength="24"; }
            }
            label.field { span { (t("TIN (tax identification number)")) } input name="tin" value=(f.tin) maxlength="16" placeholder="IG12345678090"; }
            p.muted { (t("Individuals may give only their MyKad number or only their TIN. Businesses give both their TIN and registration number.")) }
            div.grid2 {
                label.field { span { (t("Email")) } input type="email" name="email" value=(f.email) maxlength="320" autocomplete="email"; }
                label.field { span { (t("Phone")) } input type="tel" name="phone" value=(f.phone) required maxlength="20" autocomplete="tel"; }
            }
            label.field { span { (t("SST registration number (if any)")) } input name="sst" value=(f.sst) maxlength="35"; }
            label.field { span { (t("Address")) } input name="address1" value=(f.address1) required maxlength="150" autocomplete="address-line1"; }
            label.field { span { (t("Address line 2")) } input name="address2" value=(f.address2) maxlength="150" autocomplete="address-line2"; }
            div.grid3 {
                label.field { span { (t("Postcode")) } input name="postcode" value=(f.postcode) maxlength="10" autocomplete="postal-code"; }
                label.field { span { (t("City")) } input name="city" value=(f.city) required maxlength="50" autocomplete="address-level2"; }
                label.field { span { (t("State")) }
                    select name="state" {
                        @for (code, name) in ei::STATES {
                            option value=(code) selected[f.state == *code || (f.state.is_empty() && *code == "14")] { (t(name)) }
                        }
                    }
                }
            }
            div style="position:absolute;left:-10000px;top:auto;width:1px;height:1px;overflow:hidden" aria-hidden="true" {
                label { (t("Leave this empty")) input name="website" tabindex="-1" autocomplete="off"; }
            }
            div.form-actions { button.btn.primary type="submit" { (button) } }
        }
    }
}

// ---------- one receipt (staff) ----------

async fn receipt_view(ctx: &Ctx, st: &AppState, id: i64, form: Option<&ei::BuyerForm>, error: Option<String>) -> AppResult<Html<String>> {
    let mut conn = st.db.acquire().await?;
    let r: Option<(String, String, i64, i64, bool)> =
        sqlx::query_as("SELECT number, kind, created_at, total, cancelled FROM receipts WHERE id = ? AND business_id = ?")
            .bind(id)
            .bind(ctx.business_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((number, kind, created_at, total, cancelled)) = r else { return Err(AppError::NotFound) };
    let settings = ei::load_settings(&mut conn, ctx.business_id).await?.filter(|s| s.is_ready());
    let doc = ei::receipt_doc(&mut conn, ctx.business_id, id).await?;
    let window = ei::request_window(&mut conn, ctx.business_id, ctx.tz(), id, false).await?;
    drop(conn);
    let url = if kind == "sale" { ei::receipt_request_url(&st.db, ctx.business_id, id).await? } else { None };
    let active = doc.as_ref().map(|d| matches!(d.status.as_str(), "draft" | "submitted" | "valid")).unwrap_or(false);
    let prefill = form.cloned().or_else(|| doc.as_ref().and_then(|d| d.model()).map(|m| ei::BuyerForm::from_party(&m.buyer))).unwrap_or_default();
    let body = html! {
        div.toolbar { a.btn href=(LIST) { "← " (ctx.t("E-invoices")) } }
        @if settings.is_none() { (setup_needed(ctx)) }
        div.kpis {
            div.kpi { div.label { (ctx.t("Receipt")) } div.value { (number) } }
            div.kpi { div.label { (ctx.t("Date")) } div.value { (ctx.dt(created_at)) } }
            div.kpi { div.label { (ctx.t("Total")) } div.value { (ctx.money(total)) } }
        }
        @if cancelled { p.alert { (ctx.t("This receipt is cancelled.")) } }
        @if let Some(d) = &doc {
            div.card {
                h2 { (ctx.t("E-invoice")) }
                p { a href=(format!("/einvoice/{}", d.id)) { (d.number) } " " (status_badge(&d.status)) " · " (d.buyer_name) }
            }
        }
        @if let Some(u) = &url {
            div.card {
                h2 { (ctx.t("Buyer's request link")) }
                p.muted { (ctx.t("The buyer can scan this code to enter their own details. It is also printed on the receipt.")) }
                div style="max-width:160px" { (PreEscaped(ei::qr_svg(u))) }
                p { a href=(u) target="_blank" rel="noopener" { (u) } }
            }
        }
        @if settings.is_some() && !active {
            div.card {
                h2 { (ctx.t("Issue an e-invoice for this receipt")) }
                @match &window {
                    Window::Closed(msg) => { p.muted { (msg) } }
                    Window::Open => {
                        @if let Some(e) = &error { p.alert { (e) } }
                        (buyer_form(&format!("/einvoice/receipts/{id}"), &prefill, ctx.t("Create e-invoice")))
                    }
                }
            }
        }
    };
    Ok(ui::page(ctx, &ctx.tf("Receipt {}", &[&number]), LIST, body))
}

async fn receipt_page(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require("reports")?;
    receipt_view(&ctx, &st, id, None, None).await
}

async fn receipt_issue(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<ei::BuyerForm>) -> AppResult<Response> {
    ctx.require("reports")?;
    let buyer = match ei::buyer_party(&f) {
        Ok(b) => b,
        Err(msg) => return Ok((StatusCode::BAD_REQUEST, receipt_view(&ctx, &st, id, Some(&f), Some(msg)).await?).into_response()),
    };
    let mut tx = st.db.begin().await?;
    let Some(settings) = ei::load_settings(&mut tx, ctx.business_id).await?.filter(|s| s.is_ready()) else {
        return Err(bad(ctx.t("Fill in the e-invoice setup first.")));
    };
    if let Window::Closed(msg) = ei::request_window(&mut tx, ctx.business_id, ctx.tz(), id, false).await? {
        return Err(bad(msg));
    }
    let doc_id = ei::create_individual(&mut tx, ctx.business_id, id, buyer, &settings.environment, Some(ctx.employee_id)).await.map_err(refused)?;
    tx.commit().await?;
    if ei::EnvConfig::from_env(&settings.environment).credentials_set() {
        // a failure is kept on the document and shown there
        let _ = ei::submit_document(&st.db, &st.http, ctx.business_id, doc_id).await;
    }
    Ok(Redirect::to(&format!("/einvoice/{doc_id}")).into_response())
}

// ---------- public buyer page ----------

fn client_ip(h: &HeaderMap) -> String {
    let first = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).and_then(|v| v.split(',').next()).map(|v| v.trim().to_string());
    first("x-forwarded-for").or_else(|| first("x-real-ip")).filter(|v| !v.is_empty()).unwrap_or_else(|| "-".into())
}

/// No caching, no indexing, and no Referer that would leak the token.
fn public_response(status: StatusCode, page: Html<String>) -> Response {
    let mut resp = (status, page).into_response();
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert("x-robots-tag", HeaderValue::from_static("noindex, nofollow"));
    resp
}

fn public_message(status: StatusCode, msg: &str) -> Response {
    public_response(status, ui::auth_page(t("E-invoice request"), html! { h1 { (t("E-invoice request")) } p { (msg) } }))
}

async fn public_view(st: &AppState, biz: &Business, receipt_id: i64, token: &str, form: Option<&ei::BuyerForm>, error: Option<&str>) -> AppResult<Response> {
    let mut conn = st.db.acquire().await?;
    let Some(settings) = ei::load_settings(&mut conn, biz.id).await?.filter(|s| s.is_ready()) else {
        return Ok(public_message(StatusCode::OK, t("This shop doesn't issue e-invoices online yet. Please ask at the counter.")));
    };
    let r: Option<(String, i64, i64, i64)> = sqlx::query_as("SELECT number, created_at, total, rounding FROM receipts WHERE id = ? AND business_id = ?")
        .bind(receipt_id)
        .bind(biz.id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some((number, created_at, total, rounding)) = r else { return Ok(public_message(StatusCode::NOT_FOUND, t("This link isn't valid."))) };
    let mut doc = ei::receipt_doc(&mut conn, biz.id, receipt_id).await?;
    if let Some(d) = doc.clone() {
        if d.status == "submitted" {
            drop(conn);
            ei::refresh_if_due(&st.db, &st.http, biz.id, &d).await;
            conn = st.db.acquire().await?;
            doc = ei::receipt_doc(&mut conn, biz.id, receipt_id).await?;
        }
    }
    let window = ei::request_window(&mut conn, biz.id, biz.tz_offset_min, receipt_id, true).await?;
    drop(conn);
    let money = |m: i64| money::fmt_money(m, &biz.currency_symbol, biz.currency_decimals as u32);
    let status = doc.as_ref().map(|d| d.status.clone()).unwrap_or_default();
    let show_form = matches!(window, Window::Open) && matches!(status.as_str(), "" | "invalid" | "cancelled");
    let prefill = form.cloned().or_else(|| doc.as_ref().and_then(|d| d.model()).map(|m| ei::BuyerForm::from_party(&m.buyer))).unwrap_or_default();
    let link = doc.as_ref().and_then(|d| d.validation_link());
    let body = html! {
        h1 { (t("E-invoice request")) }
        p.muted { (settings.legal_name) }
        table.data { tbody {
            tr { th { (t("Receipt")) } td { (number) } }
            tr { th { (t("Date")) } td { (timeutil::fmt_dt(created_at, biz.tz_offset_min)) } }
            tr { th { (t("Total")) } td { (money(total + rounding)) } }
        } }
        @match status.as_str() {
            "valid" => {
                div.notice { strong { (t("Your e-invoice has been validated by LHDN.")) } }
                @if let (Some(d), Some(l)) = (&doc, &link) {
                    p { (t("E-invoice")) " " strong { (d.number) } }
                    div style="max-width:180px;margin:auto" { (PreEscaped(ei::qr_svg(l))) }
                    p { a.btn.primary href=(l) target="_blank" rel="noopener" { (t("View it on MyInvois")) } }
                }
            }
            "submitted" => { div.notice { (t("Your e-invoice has been sent to LHDN and is being validated. Refresh this page in a minute.")) } }
            "draft" => { div.notice { (t("We have your request. The shop will issue your e-invoice soon.")) } }
            "invalid" => {
                p.alert { (t("LHDN couldn't validate the e-invoice. Check your details and send them again.")) }
                @if let Some(d) = &doc { @if !d.error.is_empty() { p.muted { (d.error) } } }
            }
            _ => {}
        }
        @if show_form {
            @if let Some(e) = error { p.alert { (e) } }
            p { (t("Enter your details to receive an e-invoice for this purchase. LHDN emails the validated e-invoice to the address registered with your TIN.")) }
            (buyer_form(&format!("/e/{token}"), &prefill, t("Request e-invoice")))
        } @else if let Window::Closed(msg) = &window {
            @if status.is_empty() || status == "cancelled" || status == "invalid" { p.muted { (msg) } }
        }
    };
    Ok(public_response(if error.is_some() { StatusCode::BAD_REQUEST } else { StatusCode::OK }, ui::auth_page(t("E-invoice request"), body)))
}

/// Finds the request for a token, counting misses against the caller.
async fn find_request(st: &AppState, token: &str, ip: &str) -> AppResult<Option<(Business, i64)>> {
    match ei::request_by_token(&st.db, token).await? {
        Some((biz_id, receipt_id)) => Ok(Some((auth::load_business(&st.db, biz_id).await?, receipt_id))),
        None => {
            ei::rate_ok(&format!("einv-miss:{ip}"), 30, 3600);
            Ok(None)
        }
    }
}

async fn public_page(State(st): State<AppState>, Path(token): Path<String>, headers: HeaderMap) -> AppResult<Response> {
    let ip = client_ip(&headers);
    if !ei::rate_ok(&format!("einv-get:{ip}"), 300, 3600) || !ei::rate_ok(&format!("einv-miss:{ip}"), 30, 3600) {
        return Ok(public_message(StatusCode::TOO_MANY_REQUESTS, t("Too many attempts. Please try again later.")));
    }
    let Some((biz, receipt_id)) = find_request(&st, &token, &ip).await? else {
        return Ok(public_message(StatusCode::NOT_FOUND, t("This link isn't valid.")));
    };
    let lang = biz.language.clone();
    i18n::LANG.scope(lang, public_view(&st, &biz, receipt_id, &token, None, None)).await
}

async fn public_submit(State(st): State<AppState>, Path(token): Path<String>, headers: HeaderMap, Form(f): Form<ei::BuyerForm>) -> AppResult<Response> {
    let ip = client_ip(&headers);
    if !ei::rate_ok(&format!("einv-post:{ip}"), 20, 3600) || !ei::rate_ok(&format!("einv-miss:{ip}"), 30, 3600) {
        return Ok(public_message(StatusCode::TOO_MANY_REQUESTS, t("Too many attempts. Please try again later.")));
    }
    let Some((biz, receipt_id)) = find_request(&st, &token, &ip).await? else {
        return Ok(public_message(StatusCode::NOT_FOUND, t("This link isn't valid.")));
    };
    let lang = biz.language.clone();
    i18n::LANG
        .scope(lang, async move {
            let back = Redirect::to(&format!("/e/{token}")).into_response();
            if !f.website.is_empty() {
                return Ok(back); // a bot filled in the hidden field
            }
            if !ei::count_attempt(&st.db, &token, 5).await? {
                return Ok(public_message(StatusCode::TOO_MANY_REQUESTS, t("Too many attempts. Please try again later.")));
            }
            let buyer = match ei::buyer_party(&f) {
                Ok(b) => b,
                Err(msg) => return public_view(&st, &biz, receipt_id, &token, Some(&f), Some(&msg)).await,
            };
            let mut tx = st.db.begin().await?;
            let Some(settings) = ei::load_settings(&mut tx, biz.id).await?.filter(|s| s.is_ready()) else {
                return Ok(back);
            };
            if let Window::Closed(msg) = ei::request_window(&mut tx, biz.id, biz.tz_offset_min, receipt_id, true).await? {
                drop(tx);
                return public_view(&st, &biz, receipt_id, &token, Some(&f), Some(&msg)).await;
            }
            let doc_id = match ei::create_individual(&mut tx, biz.id, receipt_id, buyer, &settings.environment, None).await {
                Ok(id) => id,
                Err(e) => match ei::refusal(&e) {
                    Some(msg) => {
                        drop(tx);
                        return public_view(&st, &biz, receipt_id, &token, Some(&f), Some(&msg)).await;
                    }
                    None => return Err(e.into()),
                },
            };
            tx.commit().await?;
            if ei::EnvConfig::from_env(&settings.environment).credentials_set() {
                // a failure stays on the document as a draft for the shop to retry
                let _ = ei::submit_document(&st.db, &st.http, biz.id, doc_id).await;
            }
            Ok(back)
        })
        .await
}

/// Malay translations for this module (see src/i18n.rs).
pub const MS: crate::i18n::Dict = &[
    ("Submitted", "Dihantar"),
    ("Valid", "Sah"),
    ("Invalid", "Tidak sah"),
    ("Cancelled", "Dibatalkan"),
    ("Draft", "Draf"),
    ("Consolidated refund note", "Nota bayaran balik disatukan"),
    ("Consolidated", "Disatukan"),
    ("Refund note", "Nota bayaran balik"),
    ("Individual", "Individu"),
    ("Production (live)", "Produksi (sebenar)"),
    ("Sandbox (pre-production)", "Sandbox (pra-produksi)"),
    ("E-invoicing isn't set up yet.", "E-invois belum disediakan."),
    ("Fill in your taxpayer details", "Isikan butiran pembayar cukai anda"),
    ("Month", "Bulan"),
    ("Preview consolidated e-invoice", "Pratonton e-invois disatukan"),
    ("E-invoice setup", "Tetapan e-invois"),
    ("Sales without an individual e-invoice are reported to LHDN each month in one consolidated e-invoice, due within 7 days after the month ends. Buyers who want their own e-invoice scan the QR code on their receipt.", "Jualan tanpa e-invois individu dilaporkan kepada LHDN setiap bulan dalam satu e-invois disatukan, yang perlu dihantar dalam masa 7 hari selepas bulan tamat. Pembeli yang mahukan e-invois sendiri boleh mengimbas kod QR pada resit mereka."),
    ("No e-invoices yet.", "Belum ada e-invois."),
    ("Number", "Nombor"),
    ("Type", "Jenis"),
    ("Period or receipt", "Tempoh atau resit"),
    ("Buyer", "Pembeli"),
    ("Tax", "Cukai"),
    ("Created", "Dicipta"),
    ("Open the validation page", "Buka halaman pengesahan"),
    ("E-invoices", "E-invois"),
    ("Fill in the e-invoice setup first.", "Lengkapkan tetapan e-invois dahulu."),
    ("Subtracted from receipt {} in this e-invoice", "Ditolak daripada resit {} dalam e-invois ini"),
    ("Consolidated refund note referring to {}", "Nota bayaran balik disatukan yang merujuk {}"),
    ("Consolidated refund note with reference NA: the sale wasn't in any e-invoice", "Nota bayaran balik disatukan dengan rujukan NA: jualan itu tiada dalam mana-mana e-invois"),
    ("Refund note to the buyer of {}", "Nota bayaran balik kepada pembeli {}"),
    ("Already in {}", "Sudah dalam {}"),
    ("Pick a month.", "Pilih bulan."),
    ("Consolidated e-invoice for {}", "E-invois disatukan bagi {}"),
    ("Show", "Papar"),
    ("This month hasn't ended yet. Buyers can still ask for their own e-invoice until the end of the month, so it can only be consolidated afterwards.", "Bulan ini belum tamat. Pembeli masih boleh memohon e-invois sendiri sehingga akhir bulan, jadi ia hanya boleh disatukan selepas itu."),
    ("The deadline was {}. Submit as soon as possible.", "Tarikh akhir ialah {}. Hantar secepat mungkin."),
    ("Submit by {} (7 days after the month ends).", "Hantar sebelum {} (7 hari selepas bulan tamat)."),
    ("This month already has a consolidated e-invoice:", "Bulan ini sudah mempunyai e-invois disatukan:"),
    ("Receipts included", "Resit disertakan"),
    ("Total excluding tax", "Jumlah tidak termasuk cukai"),
    ("Total including tax", "Jumlah termasuk cukai"),
    ("Cash rounding", "Pembundaran tunai"),
    ("Tax per rate", "Cukai mengikut kadar"),
    ("No sales to report.", "Tiada jualan untuk dilaporkan."),
    ("Tax type", "Jenis cukai"),
    ("Rate", "Kadar"),
    ("Taxable amount", "Amaun bercukai"),
    ("Lines", "Baris"),
    ("Each line is a run of consecutive receipt numbers; any gap starts a new line.", "Setiap baris ialah rangkaian nombor resit berturutan; sebarang jurang memulakan baris baharu."),
    ("The lines are split over {} e-invoices to stay under LHDN's size limit.", "Baris dibahagikan kepada {} e-invois supaya tidak melebihi had saiz LHDN."),
    ("Description", "Keterangan"),
    ("Receipts", "Resit"),
    ("Excluding tax", "Tidak termasuk cukai"),
    ("Receipts left out", "Resit yang tidak disertakan"),
    ("Receipt", "Resit"),
    ("Why", "Sebab"),
    ("Has its own e-invoice", "Mempunyai e-invois sendiri"),
    ("Over RM10,000: needs its own e-invoice", "Melebihi RM10,000: perlu e-invois sendiri"),
    ("Issue e-invoice", "Keluarkan e-invois"),
    ("Refunded in full within the month", "Dibayar balik sepenuhnya dalam bulan itu"),
    ("Refunds in this month", "Bayaran balik dalam bulan ini"),
    ("A refund of a sale from the same month is subtracted from that sale. A refund of a sale reported earlier is reported in a refund note that refers to the earlier e-invoice.", "Bayaran balik bagi jualan dalam bulan yang sama ditolak daripada jualan itu. Bayaran balik bagi jualan yang telah dilaporkan lebih awal dilaporkan dalam nota bayaran balik yang merujuk e-invois terdahulu."),
    ("Refund", "Bayaran balik"),
    ("Original receipt", "Resit asal"),
    ("How it is reported", "Cara dilaporkan"),
    ("A consolidated refund note of {} will also be created.", "Nota bayaran balik disatukan sebanyak {} juga akan dicipta."),
    ("{} refund notes to buyers with their own e-invoice will also be created.", "{} nota bayaran balik kepada pembeli yang mempunyai e-invois sendiri juga akan dicipta."),
    ("Create consolidated e-invoice", "Cipta e-invois disatukan"),
    ("This creates drafts. Nothing is sent to LHDN until you submit them.", "Ini mencipta draf. Tiada apa-apa dihantar ke LHDN sehingga anda menghantarnya."),
    ("Not applicable (no tax)", "Tidak berkenaan (tiada cukai)"),
    ("A month can only be consolidated after it has ended.", "Sesuatu bulan hanya boleh disatukan selepas ia tamat."),
    ("Submit to LHDN", "Hantar ke LHDN"),
    ("Refresh status", "Kemas kini status"),
    ("Delete this e-invoice? Its receipts become available again.", "Padam e-invois ini? Resitnya akan tersedia semula."),
    ("Download JSON", "Muat turun JSON"),
    ("To submit, set MYINVOIS_CLIENT_ID and MYINVOIS_CLIENT_SECRET on the server.", "Untuk menghantar, tetapkan MYINVOIS_CLIENT_ID dan MYINVOIS_CLIENT_SECRET pada pelayan."),
    ("Message from MyInvois:", "Mesej daripada MyInvois:"),
    ("This sale is no longer reported in any e-invoice. Issue a corrected e-invoice for the receipt, or leave it for the month's consolidated e-invoice if that hasn't been created yet.", "Jualan ini tidak lagi dilaporkan dalam mana-mana e-invois. Keluarkan e-invois yang betul untuk resit ini, atau biarkan ia untuk e-invois disatukan bulan itu jika ia belum dicipta."),
    ("Total payable", "Jumlah perlu dibayar"),
    ("part {}", "bahagian {}"),
    ("Period", "Tempoh"),
    ("Refers to", "Merujuk"),
    ("Environment", "Persekitaran"),
    ("Submission UID", "UID penghantaran"),
    ("Long ID", "ID panjang"),
    ("Signature", "Tandatangan"),
    ("Signed (version 1.1)", "Ditandatangani (versi 1.1)"),
    ("Not signed (version 1.0)", "Tidak ditandatangani (versi 1.0)"),
    ("Validated", "Disahkan"),
    ("Last checked", "Kali terakhir disemak"),
    ("Validation", "Pengesahan"),
    ("A valid e-invoice can be cancelled until {} (72 hours after validation). After that, issue a refund note instead.", "E-invois yang sah boleh dibatalkan sehingga {} (72 jam selepas pengesahan). Selepas itu, keluarkan nota bayaran balik."),
    ("Cancel this e-invoice at LHDN? This can't be undone.", "Batalkan e-invois ini di LHDN? Tindakan ini tidak boleh dibuat asal."),
    ("Reason", "Sebab"),
    ("e.g. Wrong buyer details", "cth. Butiran pembeli salah"),
    ("Cancel e-invoice", "Batalkan e-invois"),
    ("Unit price", "Harga seunit"),
    ("Discount", "Diskaun"),
    ("Document JSON", "JSON dokumen"),
    ("(preview: the issue time and the signature are added when it is submitted)", "(pratonton: masa pengeluaran dan tandatangan ditambah semasa dihantar)"),
    ("(as submitted)", "(seperti yang dihantar)"),
    ("E-invoice", "E-invois"),
    ("Only draft or invalid e-invoices can be deleted.", "Hanya e-invois draf atau tidak sah boleh dipadam."),
    ("Set", "Ditetapkan"),
    ("Not set", "Belum ditetapkan"),
    ("Connection", "Sambungan"),
    ("Credentials come only from environment variables on the server and are never stored in Sini Mart.", "Kelayakan hanya datang daripada pemboleh ubah persekitaran pada pelayan dan tidak pernah disimpan dalam Sini Mart."),
    ("Without a certificate, documents are sent as version 1.0 without a signature.", "Tanpa sijil, dokumen dihantar sebagai versi 1.0 tanpa tandatangan."),
    ("Certificate loaded", "Sijil dimuatkan"),
    ("issued by", "dikeluarkan oleh"),
    ("valid until", "sah sehingga"),
    ("Expired", "Tamat tempoh"),
    ("Can't use the certificate", "Sijil tidak boleh digunakan"),
    ("(for a .p12 file)", "(untuk fail .p12)"),
    ("Needed for the e-invoice QR code on receipts.", "Diperlukan untuk kod QR e-invois pada resit."),
    ("overridden", "diganti"),
    ("Validation portal", "Portal pengesahan"),
    ("Document version", "Versi dokumen"),
    ("1.1 (signed)", "1.1 (ditandatangani)"),
    ("1.0 (not signed)", "1.0 (tidak ditandatangani)"),
    ("Test connection", "Uji sambungan"),
    ("E-invoices are issued in ringgit (MYR) with 2 decimals; this business uses another currency setting.", "E-invois dikeluarkan dalam ringgit (MYR) dengan 2 tempat perpuluhan; perniagaan ini menggunakan tetapan mata wang lain."),
    ("Taxpayer details", "Butiran pembayar cukai"),
    ("These appear as the supplier on every e-invoice. They must match your registration with LHDN.", "Butiran ini dipaparkan sebagai pembekal pada setiap e-invois. Ia mesti sepadan dengan pendaftaran anda dengan LHDN."),
    ("Registered name", "Nama berdaftar"),
    ("TIN", "TIN"),
    ("ID type", "Jenis pengenalan"),
    ("ID number", "Nombor pengenalan"),
    ("SST registration number (or NA)", "Nombor pendaftaran SST (atau NA)"),
    ("Tourism tax registration number (or NA)", "Nombor pendaftaran cukai pelancongan (atau NA)"),
    ("MSIC code", "Kod MSIC"),
    ("Business activity description", "Keterangan aktiviti perniagaan"),
    ("Address line 2", "Alamat baris 2"),
    ("Address line 3", "Alamat baris 3"),
    ("Postcode", "Poskod"),
    ("City", "Bandar"),
    ("State", "Negeri"),
    ("The interim relaxation period applies to us (consolidate every sale, including single sales over RM10,000)", "Tempoh kelonggaran interim terpakai kepada kami (satukan setiap jualan, termasuk jualan tunggal melebihi RM10,000)"),
    ("Tax types", "Jenis-jenis cukai"),
    ("How each tax is reported to LHDN. Lines without tax are reported as \"not applicable\".", "Cara setiap cukai dilaporkan kepada LHDN. Baris tanpa cukai dilaporkan sebagai \"tidak berkenaan\"."),
    ("LHDN tax type", "Jenis cukai LHDN"),
    ("That TIN doesn't look right. It starts with letters, e.g. IG12345678090 or C1234567890.", "TIN itu nampaknya tidak betul. Ia bermula dengan huruf, cth. IG12345678090 atau C1234567890."),
    ("Enter the registration or ID number.", "Masukkan nombor pendaftaran atau pengenalan."),
    ("The SST registration number can only have letters, digits, dashes and a semicolon.", "Nombor pendaftaran SST hanya boleh mengandungi huruf, digit, sengkang dan koma bertitik."),
    ("The tourism tax registration number can only have letters, digits and dashes.", "Nombor pendaftaran cukai pelancongan hanya boleh mengandungi huruf, digit dan sengkang."),
    ("The MSIC code has 5 digits.", "Kod MSIC mempunyai 5 digit."),
    ("Describe the business activity.", "Terangkan aktiviti perniagaan."),
    ("Enter the address and city.", "Masukkan alamat dan bandar."),
    ("Choose a state.", "Pilih negeri."),
    ("Enter a phone number, e.g. +60123456789.", "Masukkan nombor telefon, cth. +60123456789."),
    ("Enter a valid email address.", "Masukkan alamat e-mel yang sah."),
    ("Connected.", "Bersambung."),
    ("MyInvois issued an access token valid for {} minutes.", "MyInvois mengeluarkan token akses yang sah selama {} minit."),
    ("The connection failed.", "Sambungan gagal."),
    ("Name (as on MyKad, passport or business registration)", "Nama (seperti dalam MyKad, pasport atau pendaftaran perniagaan)"),
    ("TIN (tax identification number)", "TIN (nombor pengenalan cukai)"),
    ("Individuals may give only their MyKad number or only their TIN. Businesses give both their TIN and registration number.", "Individu boleh memberi nombor MyKad sahaja atau TIN sahaja. Perniagaan memberi TIN dan nombor pendaftaran."),
    ("SST registration number (if any)", "Nombor pendaftaran SST (jika ada)"),
    ("Leave this empty", "Biarkan kosong"),
    ("This receipt is cancelled.", "Resit ini telah dibatalkan."),
    ("Buyer's request link", "Pautan permohonan pembeli"),
    ("The buyer can scan this code to enter their own details. It is also printed on the receipt.", "Pembeli boleh mengimbas kod ini untuk memasukkan butiran sendiri. Kod ini juga dicetak pada resit."),
    ("Issue an e-invoice for this receipt", "Keluarkan e-invois untuk resit ini"),
    ("Create e-invoice", "Cipta e-invois"),
    ("Receipt {}", "Resit {}"),
    ("E-invoice request", "Permohonan e-invois"),
    ("This shop doesn't issue e-invoices online yet. Please ask at the counter.", "Kedai ini belum mengeluarkan e-invois dalam talian. Sila tanya di kaunter."),
    ("This link isn't valid.", "Pautan ini tidak sah."),
    ("Your e-invoice has been validated by LHDN.", "E-invois anda telah disahkan oleh LHDN."),
    ("View it on MyInvois", "Lihat di MyInvois"),
    ("Your e-invoice has been sent to LHDN and is being validated. Refresh this page in a minute.", "E-invois anda telah dihantar ke LHDN dan sedang disahkan. Muat semula halaman ini sebentar lagi."),
    ("We have your request. The shop will issue your e-invoice soon.", "Permohonan anda telah diterima. Kedai akan mengeluarkan e-invois anda tidak lama lagi."),
    ("LHDN couldn't validate the e-invoice. Check your details and send them again.", "LHDN tidak dapat mengesahkan e-invois. Semak butiran anda dan hantar semula."),
    ("Enter your details to receive an e-invoice for this purchase. LHDN emails the validated e-invoice to the address registered with your TIN.", "Masukkan butiran anda untuk menerima e-invois bagi pembelian ini. LHDN akan menghantar e-invois yang disahkan ke alamat e-mel yang didaftarkan dengan TIN anda."),
    ("Request e-invoice", "Mohon e-invois"),
    ("Too many attempts. Please try again later.", "Terlalu banyak cubaan. Sila cuba lagi kemudian."),
];
