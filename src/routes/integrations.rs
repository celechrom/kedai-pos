//! Integrations (permission `integrations`): API tokens, webhooks and the API reference page.

use axum::{
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use axum_extra::extract::{
    cookie::{Cookie, SameSite},
    CookieJar, Form,
};
use maud::{html, Markup};
use serde::Deserialize;
use serde_json::{json, Value};

use super::api;
use crate::{
    auth::{self, Ctx},
    error::{bad, AppError, AppResult},
    state::AppState,
    timeutil, ui, webhooks,
};

const TOKENS: &str = "/integrations/tokens";
const HOOKS: &str = "/integrations/webhooks";
/// Short-lived cookie carrying a just-created token to the list page, which shows it once and clears it.
const NEW_TOKEN_COOKIE: &str = "kedai_new_api_token";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/integrations/tokens", get(tokens).post(create_token))
        .route("/integrations/tokens/{id}/delete", post(delete_token))
        .route("/integrations/api", get(reference))
        .route("/integrations/webhooks", get(hooks).post(create_hook))
        .route("/integrations/webhooks/new", get(new_hook))
        .route("/integrations/webhooks/{id}", get(edit_hook).post(update_hook))
        .route("/integrations/webhooks/{id}/delete", post(delete_hook))
        .route("/integrations/webhooks/{id}/test", post(test_hook))
}

// ---------- API tokens ----------

#[derive(sqlx::FromRow)]
struct TokenRow {
    id: i64,
    name: String,
    /// SHA-256 hex of the token
    token: String,
    hint: String,
    created_at: i64,
    last_used_at: Option<i64>,
}

/// "••••c21b" (only the last four characters are kept)
fn mask(hint: &str) -> String {
    format!("••••{hint}")
}

const COPY_JS: &str = "var i=document.getElementById('new-token');i.select();\
    if(navigator.clipboard){navigator.clipboard.writeText(i.value);}this.textContent=this.dataset.done;";

async fn tokens(ctx: Ctx, State(st): State<AppState>, jar: CookieJar) -> AppResult<Response> {
    ctx.require("integrations")?;
    let rows = sqlx::query_as::<_, TokenRow>(
        "SELECT id, name, token, hint, created_at, last_used_at FROM api_tokens WHERE business_id = ? \
         ORDER BY created_at DESC, id DESC",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    // Only show a token from the cookie if it is one of this business's tokens.
    let flash = jar.get(NEW_TOKEN_COOKIE).map(|c| c.value().to_string());
    let fresh = flash
        .as_deref()
        .and_then(|t| rows.iter().find(|r| r.token == auth::hash_token(t)).map(|r| (r, t.to_string())));

    let body = html! {
        @if let Some((t, plain)) = &fresh {
            div.notice {
                p { strong { (ctx.tf("Token “{}” created.", &[&t.name])) } " " (ctx.t("Copy it now and store it somewhere safe: it won't be shown again.")) }
                div.toolbar {
                    input #new-token readonly value=(plain) onfocus="this.select()" aria-label=(ctx.t("New API token"));
                    button.btn.small type="button" onclick=(COPY_JS) data-done=(ctx.t("Copied")) { (ctx.t("Copy")) }
                }
                p.muted { (ctx.t("Use it as")) " " code { "Authorization: Bearer <token>" } " " (ctx.t("on requests to")) " " code { "/api/v1/..." } "." }
            }
        }
        div.toolbar {
            form.inline method="post" action=(TOKENS) {
                input name="name" placeholder=(ctx.t("Token name, e.g. Accounting sync")) required maxlength="100" aria-label=(ctx.t("Token name"));
                " "
                button.btn.primary type="submit" { (ctx.t("+ Create token")) }
            }
            span.spacer {}
            a.btn href="/integrations/api" { (ctx.t("API reference")) }
        }
        @if rows.is_empty() {
            (ui::empty(ctx.t("No API tokens yet. Create one to let another app read your data through the Sini Mart API."), None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr { th { (ctx.t("Name")) } th { (ctx.t("Token")) } th { (ctx.t("Created")) } th { (ctx.t("Last used")) } th {} } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { (r.name) }
                                td { code { (mask(&r.hint)) } }
                                td { (ctx.dt(r.created_at)) }
                                td { @if let Some(t) = r.last_used_at { (ctx.dt(t)) } @else { span.muted { (ctx.t("Never")) } } }
                                td.num {
                                    (ui::post_button(&format!("{TOKENS}/{}/delete", r.id), ctx.t("Delete"), "small danger",
                                        Some(ctx.t("Delete this token? Apps using it will stop working."))))
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    let page = ui::page(&ctx, ctx.t("API tokens"), TOKENS, body);
    if flash.is_some() {
        let jar = jar.remove(Cookie::build(NEW_TOKEN_COOKIE).path(TOKENS));
        Ok((jar, page).into_response())
    } else {
        Ok(page.into_response())
    }
}

#[derive(Deserialize)]
struct TokenForm {
    name: String,
}

async fn create_token(ctx: Ctx, State(st): State<AppState>, jar: CookieJar, Form(f): Form<TokenForm>) -> AppResult<Response> {
    ctx.require("integrations")?;
    let name = f.name.trim();
    if name.is_empty() {
        return Err(bad(ctx.t("Give the token a name so you can tell it apart later.")));
    }
    if name.chars().count() > 100 {
        return Err(bad(ctx.t("The token name can be at most 100 characters.")));
    }
    let token = auth::new_token();
    sqlx::query("INSERT INTO api_tokens (business_id, name, token, hint, created_at) VALUES (?,?,?,?,?)")
        .bind(ctx.business_id)
        .bind(name)
        .bind(auth::hash_token(&token))
        .bind(&token[token.len() - 4..])
        .bind(timeutil::now())
        .execute(&st.db)
        .await?;
    let cookie = Cookie::build((NEW_TOKEN_COOKIE, token))
        .path(TOKENS)
        .http_only(true)
        .same_site(SameSite::Strict)
        .max_age(time::Duration::minutes(5))
        .build();
    Ok((jar.add(cookie), Redirect::to(TOKENS)).into_response())
}

async fn delete_token(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("integrations")?;
    let r = sqlx::query("DELETE FROM api_tokens WHERE id = ? AND business_id = ?")
        .bind(id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    if r.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    Ok(Redirect::to(TOKENS))
}

// ---------- API reference ----------

async fn reference(ctx: Ctx) -> AppResult<Response> {
    ctx.require("integrations")?;
    let body = html! {
        div.toolbar {
            p.muted { (ctx.t("The REST API lets other apps read your catalog, stock, customers and receipts, and create or update customers.")) }
            span.spacer {}
            a.btn href=(TOKENS) { "← " (ctx.t("API tokens")) }
        }
        div.card {
            h2 { (ctx.t("Basics")) }
            ul {
                li { strong { (ctx.t("Authentication:")) " " } (ctx.t("send")) " " code { "Authorization: Bearer <token>" }
                     " " (ctx.t("with a token from")) " " a href=(TOKENS) { (ctx.t("API tokens")) } ". " (ctx.t("Missing or wrong tokens get")) " "
                     code { "401" } ". " (ctx.t("Cookies are not used.")) }
                li { strong { (ctx.t("Format:")) " " } (ctx.t("JSON only. Errors look like")) " " code { r#"{"error": "..."}"# }
                     " " (ctx.t("with a matching status code")) " (400, 401, 404, 405, 415, 422, 500)." }
                li { strong { (ctx.t("Pagination:")) " " } (ctx.t("lists accept")) " " code { "limit" } " " (ctx.t("(default 50, max 250) and"))
                     " " code { "cursor" } ", " (ctx.t("and return")) " " code { r#"{"data": [...], "next_cursor": "..."}"# }
                     ". " (ctx.t("Pass")) " " code { "next_cursor" } " " (ctx.t("back as")) " " code { "cursor" } " " (ctx.t("until it is")) " " code { "null" } "." }
                li { strong { (ctx.t("Money:")) " " } (ctx.t("every amount is an integer in minor units (e.g. 1250 =")) " "
                     (ctx.money(1250)) "). " code { "GET /api/v1/business" } " " (ctx.t("returns"))
                     " " code { "currency_decimals" } ". " (ctx.t("Quantities and stock are decimal numbers.")) }
                li { strong { (ctx.t("Times:")) " " } (ctx.t("unix seconds (UTC).")) }
                li { strong { (ctx.t("Scope:")) " " } (ctx.t("a token only sees its own business; ids from another business answer")) " " code { "404" } "." }
            }
        }
        div.card {
            h2 { (ctx.t("Endpoints")) }
            div.table-wrap {
                table.data {
                    thead { tr { th { (ctx.t("Method")) } th { (ctx.t("Path")) } th { (ctx.t("Parameters")) } th { (ctx.t("Returns")) } } }
                    tbody {
                        @for e in api::ENDPOINTS {
                            tr {
                                td { span.badge.accent[e.method != "GET"] { (e.method) } }
                                td { code { (e.path) } }
                                td { @if e.params.is_empty() { span.muted { "—" } } @else { code { (e.params) } } }
                                td { (ctx.t(e.about)) }
                            }
                        }
                    }
                }
            }
            p.muted { (ctx.t("Customer bodies accept")) " " code { "name" } " (" (ctx.t("required on create")) "), " code { "email" } ", "
                      code { "phone" } ", " code { "address" } ", " code { "city" } ", " code { "region" } ", "
                      code { "postcode" } ", " code { "code" } " " (ctx.t("and")) " " code { "note" } ". " (ctx.t("Receipt filters"))
                      " " code { "created_from" } " (" (ctx.t("inclusive")) ") " (ctx.t("and")) " " code { "created_to" } " (" (ctx.t("exclusive")) ") " (ctx.t("are unix seconds.")) }
            p.muted { (ctx.t("Full field lists and example responses are in docs/API.md.")) }
        }
    };
    Ok(ui::page(&ctx, ctx.t("API reference"), TOKENS, body).into_response())
}

// ---------- webhooks ----------

#[derive(sqlx::FromRow)]
struct HookRow {
    id: i64,
    event: String,
    url: String,
    enabled: bool,
    last_status: String,
    last_at: Option<i64>,
}

fn status_badge(status: &str) -> Markup {
    let class = if status.starts_with('2') { "badge ok" } else { "badge danger" };
    html! { span class=(class) { (status) } }
}

fn event_label(event: &str) -> &'static str {
    webhooks::EVENTS.iter().find(|(k, _)| *k == event).map(|(_, d)| *d).unwrap_or("")
}

#[derive(Deserialize, Default)]
struct HooksQuery {
    tested: Option<String>,
}

async fn hooks(ctx: Ctx, State(st): State<AppState>, Query(q): Query<HooksQuery>) -> AppResult<Response> {
    ctx.require("integrations")?;
    let rows = sqlx::query_as::<_, HookRow>(
        "SELECT id, event, url, enabled, last_status, last_at FROM webhooks WHERE business_id = ? ORDER BY event, id",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let tested_id = q.tested.as_deref().and_then(|s| s.parse::<i64>().ok());
    let tested = tested_id.and_then(|id| rows.iter().find(|r| r.id == id));

    let body = html! {
        @if let Some(h) = tested {
            div.notice {
                (ctx.t("Test delivery of")) " " code { (h.event) } " " (ctx.t("to")) " " code { (h.url) } ": " (status_badge(&h.last_status))
                @if !h.last_status.starts_with('2') { " " (ctx.t("The receiving server should answer with a 2xx status.")) }
            }
        }
        div.toolbar {
            p.muted { (ctx.t("Sini Mart sends a POST with JSON")) " " code { r#"{"event", "created_at", "data"}"# } " " (ctx.t("to each enabled webhook when its event happens.")) }
            span.spacer {}
            a.btn.primary href=(format!("{HOOKS}/new")) { (ctx.t("+ Add webhook")) }
        }
        @if rows.is_empty() {
            (ui::empty(ctx.t("No webhooks yet. Add one to notify another app when receipts, customers, items or stock change."),
                Some((ctx.t("+ Add webhook"), "/integrations/webhooks/new"))))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr { th { (ctx.t("Event")) } th { "URL" } th { (ctx.t("Status")) } th { (ctx.t("Last delivery")) } th {} } }
                    tbody {
                        @for h in &rows {
                            tr {
                                td { a href=(format!("{HOOKS}/{}", h.id)) { code { (h.event) } } br; span.muted { (ctx.t(event_label(&h.event))) } }
                                td { (h.url) }
                                td { @if h.enabled { span.badge.ok { (ctx.t("Enabled")) } } @else { span.badge { (ctx.t("Disabled")) } } }
                                td {
                                    @if let Some(at) = h.last_at {
                                        (status_badge(&h.last_status)) br; span.muted { (ctx.dt(at)) }
                                    } @else { span.muted { (ctx.t("Never")) } }
                                }
                                td.num {
                                    (ui::post_button(&format!("{HOOKS}/{}/test", h.id), ctx.t("Send test"), "small", None))
                                    " "
                                    a.btn.small href=(format!("{HOOKS}/{}", h.id)) { (ctx.t("Edit")) }
                                    " "
                                    (ui::post_button(&format!("{HOOKS}/{}/delete", h.id), ctx.t("Delete"), "small danger", Some(ctx.t("Delete this webhook?"))))
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    Ok(ui::page(&ctx, ctx.t("Webhooks"), HOOKS, body).into_response())
}

fn hook_form(ctx: &Ctx, action: &str, event: &str, url: &str, enabled: bool) -> Markup {
    html! {
        form.stack method="post" action=(action) {
            label.field {
                span { (ctx.t("Event")) }
                select name="event" required {
                    @for (key, about) in webhooks::EVENTS {
                        option value=(key) selected[*key == event] { (key) " · " (ctx.t(about)) }
                    }
                }
            }
            label.field {
                span { "URL" }
                input type="url" name="url" value=(url) required maxlength="2000" placeholder="https://example.com/hooks/sinimart";
            }
            label.check { input type="checkbox" name="enabled" value="1" checked[enabled]; (ctx.t("Enabled")) }
            p.muted { (ctx.t("The URL must start with http:// or https://. Use")) " " strong { (ctx.t("Send test")) } " " (ctx.t("on the webhook list to check it.")) }
            div.form-actions {
                button.btn.primary type="submit" { (ctx.t("Save")) }
                a.btn href=(HOOKS) { (ctx.t("Cancel")) }
            }
        }
    }
}

async fn new_hook(ctx: Ctx) -> AppResult<Response> {
    ctx.require("integrations")?;
    let body = html! { div.card { (hook_form(&ctx, HOOKS, webhooks::EVENTS[0].0, "", true)) } };
    Ok(ui::page(&ctx, ctx.t("Add webhook"), HOOKS, body).into_response())
}

async fn edit_hook(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Response> {
    ctx.require("integrations")?;
    let h = sqlx::query_as::<_, HookRow>(
        "SELECT id, event, url, enabled, last_status, last_at FROM webhooks WHERE id = ? AND business_id = ?",
    )
    .bind(id)
    .bind(ctx.business_id)
    .fetch_optional(&st.db)
    .await?
    .ok_or(AppError::NotFound)?;
    let body = html! {
        div.card { (hook_form(&ctx, &format!("{HOOKS}/{}", h.id), &h.event, &h.url, h.enabled)) }
        div.card {
            h2 { (ctx.t("Deliveries")) }
            p {
                (ctx.t("Last delivery:")) " "
                @if let Some(at) = h.last_at { (status_badge(&h.last_status)) " " span.muted { (ctx.dt(at)) } } @else { span.muted { (ctx.t("never")) } }
            }
            div.form-actions {
                (ui::post_button(&format!("{HOOKS}/{}/test", h.id), ctx.t("Send test"), "", None))
                (ui::post_button(&format!("{HOOKS}/{}/delete", h.id), ctx.t("Delete webhook"), "danger", Some(ctx.t("Delete this webhook?"))))
            }
        }
    };
    Ok(ui::page(&ctx, ctx.t("Edit webhook"), HOOKS, body).into_response())
}

#[derive(Deserialize)]
struct HookForm {
    event: String,
    url: String,
    enabled: Option<String>,
}

/// (event, url, enabled) after validation.
fn validate_hook(ctx: &Ctx, f: &HookForm) -> AppResult<(&'static str, String, bool)> {
    let event = webhooks::EVENTS
        .iter()
        .map(|(k, _)| *k)
        .find(|k| *k == f.event.trim())
        .ok_or_else(|| bad(ctx.t("Pick an event from the list.")))?;
    let url = f.url.trim();
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(bad(ctx.t("The URL must start with http:// or https://.")));
    }
    if url.len() > 2000 || url.chars().any(char::is_whitespace) || reqwest::Url::parse(url).map(|u| u.host().is_none()).unwrap_or(true) {
        return Err(bad(ctx.t("That doesn't look like a valid URL.")));
    }
    Ok((event, url.to_string(), f.enabled.is_some()))
}

async fn create_hook(ctx: Ctx, State(st): State<AppState>, Form(f): Form<HookForm>) -> AppResult<Redirect> {
    ctx.require("integrations")?;
    let (event, url, enabled) = validate_hook(&ctx, &f)?;
    sqlx::query("INSERT INTO webhooks (business_id, event, url, enabled, created_at) VALUES (?,?,?,?,?)")
        .bind(ctx.business_id)
        .bind(event)
        .bind(&url)
        .bind(enabled)
        .bind(timeutil::now())
        .execute(&st.db)
        .await?;
    Ok(Redirect::to(HOOKS))
}

async fn update_hook(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>, Form(f): Form<HookForm>) -> AppResult<Redirect> {
    ctx.require("integrations")?;
    let (event, url, enabled) = validate_hook(&ctx, &f)?;
    let r = sqlx::query("UPDATE webhooks SET event = ?, url = ?, enabled = ? WHERE id = ? AND business_id = ?")
        .bind(event)
        .bind(&url)
        .bind(enabled)
        .bind(id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    if r.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    Ok(Redirect::to(HOOKS))
}

async fn delete_hook(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("integrations")?;
    let r = sqlx::query("DELETE FROM webhooks WHERE id = ? AND business_id = ?")
        .bind(id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    if r.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    Ok(Redirect::to(HOOKS))
}

/// Delivers a sample payload for the webhook's event right now (even when disabled) and records the outcome.
async fn test_hook(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Redirect> {
    ctx.require("integrations")?;
    let (event, url): (String, String) = sqlx::query_as("SELECT event, url FROM webhooks WHERE id = ? AND business_id = ?")
        .bind(id)
        .bind(ctx.business_id)
        .fetch_optional(&st.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let status = webhooks::deliver(&st, &url, &event, &sample_payload(&event)).await;
    sqlx::query("UPDATE webhooks SET last_status = ?, last_at = ? WHERE id = ? AND business_id = ?")
        .bind(&status)
        .bind(timeutil::now())
        .bind(id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to(&format!("{HOOKS}?tested={id}")))
}

/// Example `data` for a test delivery, shaped like the real deliveries of that event (see docs/API.md,
/// "Webhooks"), with id 0 and `"test": true` so receivers can tell it apart.
fn sample_payload(event: &str) -> Value {
    let now = timeutil::now();
    match event {
        "receipts.created" => json!({ "test": true, "receipt_id": 0, "number": "TEST-1", "kind": "sale", "total": 1060 }),
        "customers.updated" => json!({
            "test": true, "id": 0, "name": "Sample customer", "email": "customer@example.com", "phone": "",
            "address": "", "city": "", "region": "", "postcode": "", "code": "", "note": "",
            "points": 0, "visits": 0, "total_spent": 0, "first_visit": null, "last_visit": null, "created_at": now,
        }),
        "items.updated" => json!({ "test": true, "item_id": 0, "name": "Sample item" }),
        _ => json!({ "test": true, "item_id": 0 }),
    }
}

/// Malay translations for this module (see src/i18n.rs).
pub const MS: crate::i18n::Dict = &[
    ("Token “{}” created.", "Token “{}” telah dicipta."),
    ("Copy it now and store it somewhere safe: it won't be shown again.", "Salin sekarang dan simpan di tempat selamat: token ini tidak akan dipaparkan lagi."),
    ("New API token", "Token API baharu"),
    ("Copied", "Disalin"),
    ("Copy", "Salin"),
    ("Use it as", "Gunakannya sebagai"),
    ("on requests to", "pada permintaan ke"),
    ("Token name, e.g. Accounting sync", "Nama token, cth. Segerak perakaunan"),
    ("Token name", "Nama token"),
    ("+ Create token", "+ Cipta token"),
    ("API reference", "Rujukan API"),
    ("No API tokens yet. Create one to let another app read your data through the Sini Mart API.", "Belum ada token API. Cipta satu supaya aplikasi lain boleh membaca data anda melalui API Sini Mart."),
    ("Token", "Token"),
    ("Created", "Dicipta"),
    ("Last used", "Terakhir digunakan"),
    ("Never", "Tidak pernah"),
    ("Delete this token? Apps using it will stop working.", "Padam token ini? Aplikasi yang menggunakannya akan berhenti berfungsi."),
    ("API tokens", "Token API"),
    ("Give the token a name so you can tell it apart later.", "Berikan nama kepada token supaya mudah dibezakan kelak."),
    ("The token name can be at most 100 characters.", "Nama token paling banyak 100 aksara."),
    ("The REST API lets other apps read your catalog, stock, customers and receipts, and create or update customers.", "API REST membolehkan aplikasi lain membaca katalog, stok, pelanggan dan resit anda, serta mencipta atau mengemas kini pelanggan."),
    ("Basics", "Asas"),
    ("Authentication:", "Pengesahan:"),
    ("send", "hantar"),
    ("with a token from", "dengan token daripada"),
    ("Missing or wrong tokens get", "Token yang tiada atau salah akan mendapat"),
    ("Cookies are not used.", "Kuki tidak digunakan."),
    ("Format:", "Format:"),
    ("JSON only. Errors look like", "JSON sahaja. Ralat berbentuk"),
    ("with a matching status code", "dengan kod status yang sepadan"),
    ("Pagination:", "Penomboran halaman:"),
    ("lists accept", "senarai menerima"),
    ("(default 50, max 250) and", "(lalai 50, maksimum 250) dan"),
    ("and return", "dan memulangkan"),
    ("Pass", "Hantar"),
    ("back as", "semula sebagai"),
    ("until it is", "sehingga ia bernilai"),
    ("Money:", "Wang:"),
    ("every amount is an integer in minor units (e.g. 1250 =", "setiap jumlah ialah integer dalam unit kecil (cth. 1250 ="),
    ("returns", "memulangkan"),
    ("Quantities and stock are decimal numbers.", "Kuantiti dan stok ialah nombor perpuluhan."),
    ("Times:", "Masa:"),
    ("unix seconds (UTC).", "saat unix (UTC)."),
    ("Scope:", "Skop:"),
    ("a token only sees its own business; ids from another business answer", "token hanya melihat perniagaannya sendiri; id daripada perniagaan lain dijawab dengan"),
    ("Endpoints", "Titik akhir"),
    ("Method", "Kaedah"),
    ("Path", "Laluan"),
    ("Parameters", "Parameter"),
    ("Returns", "Pulangan"),
    ("The token's business: name, currency symbol and decimals, UTC offset", "Perniagaan token: nama, simbol mata wang dan perpuluhan, ofset UTC"),
    ("Stores", "Kedai"),
    ("Employees with role and store access (no PINs or passwords)", "Pekerja dengan peranan dan akses kedai (tanpa PIN atau kata laluan)"),
    ("Item categories", "Kategori item"),
    ("Payment types", "Jenis pembayaran"),
    ("Taxes", "Cukai"),
    ("Discounts", "Diskaun"),
    ("Modifiers with their options", "Pengubah suai beserta pilihannya"),
    ("Suppliers", "Pembekal"),
    ("Items with category, taxes, modifier ids and variants (per-store availability, price and stock)", "Item beserta kategori, cukai, id pengubah suai dan varian (ketersediaan, harga dan stok mengikut kedai)"),
    ("One item", "Satu item"),
    ("Stock level per variant and store, for items that track stock", "Paras stok bagi setiap varian dan kedai, untuk item yang menjejak stok"),
    ("Customers", "Pelanggan"),
    ("One customer", "Satu pelanggan"),
    ("Create a customer (fires customers.updated)", "Cipta pelanggan (mencetuskan customers.updated)"),
    ("Update a customer; omitted fields keep their values (fires customers.updated)", "Kemas kini pelanggan; medan yang tidak dihantar mengekalkan nilainya (mencetuskan customers.updated)"),
    ("Receipts with lines, modifiers, discounts, taxes and payments", "Resit beserta baris, pengubah suai, diskaun, cukai dan pembayaran"),
    ("One receipt", "Satu resit"),
    ("Customer bodies accept", "Badan permintaan pelanggan menerima"),
    ("required on create", "wajib semasa mencipta"),
    ("and", "dan"),
    ("Receipt filters", "Penapis resit"),
    ("inclusive", "termasuk"),
    ("exclusive", "tidak termasuk"),
    ("are unix seconds.", "ialah saat unix."),
    ("Full field lists and example responses are in docs/API.md.", "Senarai medan lengkap dan contoh respons terdapat dalam docs/API.md."),
    ("Test delivery of", "Penghantaran ujian bagi"),
    ("to", "ke"),
    ("The receiving server should answer with a 2xx status.", "Pelayan penerima sepatutnya menjawab dengan status 2xx."),
    ("Sini Mart sends a POST with JSON", "Sini Mart menghantar POST dengan JSON"),
    ("to each enabled webhook when its event happens.", "kepada setiap webhook yang diaktifkan apabila peristiwanya berlaku."),
    ("+ Add webhook", "+ Tambah webhook"),
    ("No webhooks yet. Add one to notify another app when receipts, customers, items or stock change.", "Belum ada webhook. Tambah satu untuk memaklumkan aplikasi lain apabila resit, pelanggan, item atau stok berubah."),
    ("Event", "Peristiwa"),
    ("Last delivery", "Penghantaran terakhir"),
    ("Enabled", "Diaktifkan"),
    ("Disabled", "Dinyahaktifkan"),
    ("Send test", "Hantar ujian"),
    ("Delete this webhook?", "Padam webhook ini?"),
    ("Webhooks", "Webhook"),
    ("Receipt created (sale or refund)", "Resit dicipta (jualan atau bayaran balik)"),
    ("Customer created or changed", "Pelanggan dicipta atau diubah"),
    ("Item created or changed", "Item dicipta atau diubah"),
    ("Stock level changed by an inventory document", "Paras stok diubah oleh dokumen inventori"),
    ("The URL must start with http:// or https://. Use", "URL mesti bermula dengan http:// atau https://. Gunakan"),
    ("on the webhook list to check it.", "pada senarai webhook untuk mengujinya."),
    ("Add webhook", "Tambah webhook"),
    ("Deliveries", "Penghantaran"),
    ("Last delivery:", "Penghantaran terakhir:"),
    ("never", "tidak pernah"),
    ("Delete webhook", "Padam webhook"),
    ("Edit webhook", "Sunting webhook"),
    ("Pick an event from the list.", "Pilih satu peristiwa daripada senarai."),
    ("The URL must start with http:// or https://.", "URL mesti bermula dengan http:// atau https://."),
    ("That doesn't look like a valid URL.", "URL itu tidak kelihatan sah."),
];
