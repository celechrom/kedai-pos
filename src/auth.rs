//! Sessions, the request context (`Ctx`), permissions, sign-in and sign-up.

use argon2::{
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use axum::{
    extract::{FromRequestParts, State},
    http::request::Parts,
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use axum_extra::extract::{
    cookie::{Cookie, SameSite},
    CookieJar, Form,
};
use maud::{html, Markup};
use serde::Deserialize;
use sqlx::SqlitePool;

use crate::{
    error::{bad, AppError, AppResult},
    i18n::t,
    money,
    state::AppState,
    timeutil,
    ui,
};

pub const SESSION_COOKIE: &str = "kedai_session";
const SESSION_DAYS: i64 = 30;

/// Permission keys stored on roles. Back-office keys gate whole sections; `pos_*` keys gate POS actions.
pub const PERMISSIONS: &[(&str, &str)] = &[
    ("reports", "View sales reports"),
    ("receipts_cancel", "Cancel receipts"),
    ("items", "Manage items, categories, modifiers and discounts"),
    ("inventory", "Manage inventory (orders, transfers, adjustments, counts)"),
    ("employees", "Manage employees, roles and timecards"),
    ("customers", "Manage customers"),
    ("settings", "Edit settings (stores, taxes, payment types...)"),
    ("integrations", "Manage API tokens and webhooks"),
    ("pos_discount", "POS: apply discounts"),
    ("pos_refund", "POS: issue refunds"),
    ("pos_shift", "POS: open and close shifts, pay in and pay out"),
    ("pos_view_receipts", "POS: view all receipts"),
];

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Business {
    pub id: i64,
    pub name: String,
    pub country: String,
    pub currency_symbol: String,
    pub currency_decimals: i64,
    pub tz_offset_min: i64,
    pub loyalty_percent: f64,
    pub feat_shifts: bool,
    pub feat_timeclock: bool,
    pub feat_dining_options: bool,
    pub feat_low_stock_alerts: bool,
    pub feat_negative_stock_alerts: bool,
    pub receipt_header: String,
    pub receipt_footer: String,
    pub receipt_show_customer: bool,
    pub receipt_show_notes: bool,
    pub feat_open_tickets: bool,
    /// en | ms
    pub language: String,
    pub feat_weight_barcodes: bool,
}

pub const BUSINESS_COLUMNS: &str = "id, name, country, currency_symbol, currency_decimals, tz_offset_min, \
    loyalty_percent, feat_shifts, feat_timeclock, feat_dining_options, feat_low_stock_alerts, \
    feat_negative_stock_alerts, receipt_header, receipt_footer, receipt_show_customer, receipt_show_notes, \
    feat_open_tickets, language, feat_weight_barcodes";

/// Who is making the request, for which business, and what they may do.
#[derive(Debug, Clone)]
pub struct Ctx {
    pub employee_id: i64,
    pub business_id: i64,
    pub name: String,
    pub email: String,
    pub is_owner: bool,
    pub backoffice: bool,
    pub pos: bool,
    pub perms: Vec<String>,
    pub biz: Business,
}

impl Ctx {
    pub fn can(&self, perm: &str) -> bool {
        if self.is_owner {
            return true;
        }
        let gate = if perm.starts_with("pos_") { self.pos } else { self.backoffice };
        gate && self.perms.iter().any(|p| p == perm)
    }

    pub fn require(&self, perm: &str) -> AppResult<()> {
        if self.can(perm) {
            Ok(())
        } else {
            Err(AppError::Forbidden)
        }
    }

    pub fn require_pos(&self) -> AppResult<()> {
        if self.is_owner || self.pos {
            Ok(())
        } else {
            Err(AppError::Forbidden)
        }
    }

    pub fn decimals(&self) -> u32 {
        self.biz.currency_decimals as u32
    }
    /// Translate fixed text into the business's language (English is the key).
    pub fn t(&self, s: &'static str) -> &'static str {
        crate::i18n::tr(&self.biz.language, s)
    }
    /// Translate a template and fill its `{}` placeholders in order.
    pub fn tf(&self, template: &'static str, args: &[&dyn std::fmt::Display]) -> String {
        crate::i18n::trf(&self.biz.language, template, args)
    }
    pub fn lang(&self) -> &str {
        &self.biz.language
    }
    /// "RM12.50"
    pub fn money(&self, minor: i64) -> String {
        money::fmt_money(minor, &self.biz.currency_symbol, self.decimals())
    }
    /// "12.50" (for form inputs)
    pub fn amount(&self, minor: i64) -> String {
        money::fmt_amount(minor, self.decimals()).replace(',', "")
    }
    pub fn parse_money(&self, s: &str) -> Option<i64> {
        money::parse_money(s, self.decimals())
    }
    pub fn dt(&self, ts: i64) -> String {
        timeutil::fmt_dt(ts, self.biz.tz_offset_min)
    }
    pub fn date(&self, ts: i64) -> String {
        timeutil::fmt_date(ts, self.biz.tz_offset_min)
    }
    pub fn tz(&self) -> i64 {
        self.biz.tz_offset_min
    }
}

pub async fn load_business(db: &SqlitePool, id: i64) -> anyhow::Result<Business> {
    let sql = format!("SELECT {BUSINESS_COLUMNS} FROM businesses WHERE id = ?");
    Ok(sqlx::query_as::<_, Business>(&sql).bind(id).fetch_one(db).await?)
}

#[derive(sqlx::FromRow)]
struct SessionRow {
    employee_id: i64,
    business_id: i64,
    name: String,
    email: Option<String>,
    is_owner: bool,
    pos_access: bool,
    backoffice_access: bool,
    permissions: String,
}

async fn load_ctx(db: &SqlitePool, token: &str) -> anyhow::Result<Option<Ctx>> {
    let row = sqlx::query_as::<_, SessionRow>(
        "SELECT e.id AS employee_id, e.business_id, e.name, e.email, e.is_owner, r.pos_access, \
                r.backoffice_access, r.permissions \
         FROM sessions s JOIN employees e ON e.id = s.employee_id JOIN roles r ON r.id = e.role_id \
         WHERE s.token = ? AND s.expires_at > ? AND e.active = 1",
    )
    .bind(token)
    .bind(timeutil::now())
    .fetch_optional(db)
    .await?;
    let Some(r) = row else { return Ok(None) };
    let biz = load_business(db, r.business_id).await?;
    Ok(Some(Ctx {
        employee_id: r.employee_id,
        business_id: r.business_id,
        name: r.name,
        email: r.email.unwrap_or_default(),
        is_owner: r.is_owner,
        backoffice: r.is_owner || r.backoffice_access,
        pos: r.is_owner || r.pos_access,
        perms: r.permissions.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        biz,
    }))
}

impl FromRequestParts<AppState> for Ctx {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let jar = CookieJar::from_headers(&parts.headers);
        let Some(token) = jar.get(SESSION_COOKIE).map(|c| c.value().to_string()) else {
            return Err(Redirect::to("/login").into_response());
        };
        match load_ctx(&st.db, &token).await {
            Ok(Some(c)) => Ok(c),
            Ok(None) => Err(Redirect::to("/login").into_response()),
            Err(e) => Err(AppError::from(e).into_response()),
        }
    }
}

pub fn hash_password(pw: &str) -> anyhow::Result<String> {
    // 16 random bytes from the OS RNG (uuid v4 uses getrandom).
    let salt = SaltString::encode_b64(uuid::Uuid::new_v4().as_bytes()).map_err(|e| anyhow::anyhow!("salt: {e}"))?;
    Argon2::default()
        .hash_password(pw.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| anyhow::anyhow!("hash failed: {e}"))
}

pub fn verify_password(pw: &str, hash: &str) -> bool {
    PasswordHash::new(hash).map(|h| Argon2::default().verify_password(pw.as_bytes(), &h).is_ok()).unwrap_or(false)
}

/// A random token for sessions and API tokens.
pub fn new_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

/// SHA-256 hex digest of an API token; only this is stored.
pub fn hash_token(token: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

async fn create_session(db: &SqlitePool, employee_id: i64, business_id: i64) -> anyhow::Result<String> {
    let token = new_token();
    let now = timeutil::now();
    sqlx::query("INSERT INTO sessions (token, employee_id, business_id, created_at, expires_at) VALUES (?,?,?,?,?)")
        .bind(&token)
        .bind(employee_id)
        .bind(business_id)
        .bind(now)
        .bind(now + SESSION_DAYS * 86400)
        .execute(db)
        .await?;
    Ok(token)
}

fn session_cookie(token: String) -> Cookie<'static> {
    Cookie::build((SESSION_COOKIE, token))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .max_age(time_dur(SESSION_DAYS))
        .build()
}

fn time_dur(days: i64) -> time::Duration {
    time::Duration::days(days)
}

// ---------- pages ----------

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/login", get(login_page).post(login_submit))
        .route("/register", get(register_page).post(register_submit))
        .route("/logout", post(logout))
}

fn login_form(err: Option<&str>, email: &str) -> Markup {
    html! {
        h1 { (t("Sign in")) }
        p.muted { (t("Sign in to your Sini Mart back office.")) }
        @if let Some(e) = err { p.alert { (e) } }
        form.stack method="post" action="/login" {
            label.field { span { (t("Email")) } input type="email" name="email" value=(email) required autofocus; }
            label.field { span { (t("Password")) } input type="password" name="password" required; }
            button.btn.primary type="submit" { (t("Sign in")) }
        }
        p.muted { (t("New here?")) " " a href="/register" { (t("Create a business account")) } }
    }
}

async fn login_page() -> Html<String> {
    ui::auth_page(t("Sign in"), login_form(None, ""))
}

#[derive(Deserialize)]
struct LoginForm {
    email: String,
    password: String,
}

async fn login_submit(State(st): State<AppState>, jar: CookieJar, Form(f): Form<LoginForm>) -> AppResult<Response> {
    let row: Option<(i64, i64, String)> = sqlx::query_as(
        "SELECT e.id, e.business_id, e.password_hash FROM employees e JOIN roles r ON r.id = e.role_id \
         WHERE lower(e.email) = lower(?) AND e.password_hash IS NOT NULL AND e.active = 1 \
           AND (e.is_owner = 1 OR r.backoffice_access = 1)",
    )
    .bind(f.email.trim())
    .fetch_optional(&st.db)
    .await?;
    match row {
        Some((eid, bid, hash)) if verify_password(&f.password, &hash) => {
            let token = create_session(&st.db, eid, bid).await?;
            Ok((jar.add(session_cookie(token)), Redirect::to("/")).into_response())
        }
        _ => Ok(ui::auth_page(t("Sign in"), login_form(Some(t("Wrong email or password.")), f.email.trim())).into_response()),
    }
}

async fn logout(State(st): State<AppState>, jar: CookieJar) -> AppResult<Response> {
    if let Some(c) = jar.get(SESSION_COOKIE) {
        sqlx::query("DELETE FROM sessions WHERE token = ?").bind(c.value()).execute(&st.db).await?;
    }
    Ok((jar.remove(Cookie::build(SESSION_COOKIE).path("/").build()), Redirect::to("/login")).into_response())
}

fn register_form(err: Option<&str>, f: Option<&RegisterForm>) -> Markup {
    let v = |g: fn(&RegisterForm) -> &str| f.map(g).unwrap_or("").to_string();
    html! {
        h1 { (t("Create your business")) }
        p.muted { (t("This sets up your back office with one store, one POS device and the owner account.")) }
        @if let Some(e) = err { p.alert { (e) } }
        form.stack method="post" action="/register" {
            label.field { span { (t("Business name")) } input name="business" value=(v(|f| &f.business)) required autofocus; }
            label.field { span { (t("Your name")) } input name="name" value=(v(|f| &f.name)) required; }
            label.field { span { (t("Email")) } input type="email" name="email" value=(v(|f| &f.email)) required; }
            label.field { span { (t("Password (at least 8 characters)")) } input type="password" name="password" minlength="8" required; }
            div.grid2 {
                label.field { span { (t("Currency symbol")) } input name="currency" value=(f.map(|f| f.currency.as_str()).unwrap_or("RM")) required maxlength="5"; }
                label.field { span { (t("UTC offset (hours)")) } input name="utc_offset" value=(f.map(|f| f.utc_offset.as_str()).unwrap_or("8")) required; }
            }
            label.field { span { (t("Language")) } select name="language" {
                @for (code, name) in crate::i18n::LANGUAGES { option value=(code) selected[*code == crate::i18n::current()] { (name) } }
            } }
            button.btn.primary type="submit" { (t("Create account")) }
        }
        p.muted { (t("Already have an account?")) " " a href="/login" { (t("Sign in")) } }
    }
}

async fn register_page() -> Html<String> {
    ui::auth_page(t("Create account"), register_form(None, None))
}

#[derive(Deserialize)]
struct RegisterForm {
    business: String,
    name: String,
    email: String,
    password: String,
    currency: String,
    utc_offset: String,
    #[serde(default)]
    language: String,
}

/// Owner, Administrator, Manager and Cashier roles with sensible defaults.
pub async fn seed_business(
    tx: &mut sqlx::SqliteConnection,
    business: &str,
    owner_name: &str,
    email: &str,
    password_hash: &str,
    currency: &str,
    tz_min: i64,
) -> anyhow::Result<(i64, i64)> {
    let now = timeutil::now();
    let bid: i64 = sqlx::query_scalar(
        "INSERT INTO businesses (name, currency_symbol, tz_offset_min, created_at) VALUES (?,?,?,?) RETURNING id",
    )
    .bind(business)
    .bind(currency)
    .bind(tz_min)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;

    let all_backoffice: Vec<&str> = PERMISSIONS.iter().map(|p| p.0).collect();
    let roles: [(&str, bool, bool, bool, String); 4] = [
        ("Owner", true, true, true, all_backoffice.join(",")),
        ("Administrator", false, true, true, all_backoffice.join(",")),
        (
            "Manager",
            false,
            true,
            true,
            "reports,items,inventory,customers,pos_discount,pos_refund,pos_shift,pos_view_receipts".into(),
        ),
        ("Cashier", false, true, false, "pos_discount".into()),
    ];
    let mut owner_role = 0;
    for (name, is_owner, pos, bo, perms) in roles {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO roles (business_id, name, is_owner, pos_access, backoffice_access, permissions) \
             VALUES (?,?,?,?,?,?) RETURNING id",
        )
        .bind(bid)
        .bind(name)
        .bind(is_owner)
        .bind(pos)
        .bind(bo)
        .bind(perms)
        .fetch_one(&mut *tx)
        .await?;
        if is_owner {
            owner_role = id;
        }
    }

    let eid: i64 = sqlx::query_scalar(
        "INSERT INTO employees (business_id, role_id, name, email, pin, password_hash, is_owner, created_at) \
         VALUES (?,?,?,?,?,?,1,?) RETURNING id",
    )
    .bind(bid)
    .bind(owner_role)
    .bind(owner_name)
    .bind(email)
    .bind("0000")
    .bind(password_hash)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;

    let sid: i64 = sqlx::query_scalar("INSERT INTO stores (business_id, name, created_at) VALUES (?,?,?) RETURNING id")
        .bind(bid)
        .bind(business)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO pos_devices (business_id, store_id, name, created_at) VALUES (?,?,?,?)")
        .bind(bid)
        .bind(sid)
        .bind("POS 1")
        .bind(now)
        .execute(&mut *tx)
        .await?;
    for (i, (name, method)) in [("Cash", "cash"), ("Card", "card")].iter().enumerate() {
        sqlx::query("INSERT INTO payment_types (business_id, name, method, sort) VALUES (?,?,?,?)")
            .bind(bid)
            .bind(name)
            .bind(method)
            .bind(i as i64)
            .execute(&mut *tx)
            .await?;
    }
    for (i, name) in ["Dine in", "Takeout", "Delivery"].iter().enumerate() {
        sqlx::query("INSERT INTO dining_options (business_id, store_id, name, sort) VALUES (?,?,?,?)")
            .bind(bid)
            .bind(sid)
            .bind(name)
            .bind(i as i64)
            .execute(&mut *tx)
            .await?;
    }
    Ok((bid, eid))
}

async fn register_submit(State(st): State<AppState>, jar: CookieJar, Form(f): Form<RegisterForm>) -> AppResult<Response> {
    let err = |m: &str| Ok(ui::auth_page(t("Create account"), register_form(Some(m), Some(&f))).into_response());
    if f.business.trim().is_empty() || f.name.trim().is_empty() || !f.email.contains('@') {
        return err(t("Fill in the business name, your name and a valid email."));
    }
    if f.password.len() < 8 {
        return err(t("The password must be at least 8 characters."));
    }
    let Ok(hours) = f.utc_offset.trim().parse::<f64>() else { return err(t("The UTC offset must be a number of hours, like 8 or -5.")) };
    if !(-12.0..=14.0).contains(&hours) {
        return err(t("The UTC offset must be between -12 and 14 hours."));
    }
    let taken: Option<i64> =
        sqlx::query_scalar("SELECT id FROM employees WHERE lower(email) = lower(?) AND password_hash IS NOT NULL")
            .bind(f.email.trim())
            .fetch_optional(&st.db)
            .await?;
    if taken.is_some() {
        return err(t("An account with this email already exists. Sign in instead."));
    }
    let hash = hash_password(&f.password)?;
    let mut tx = st.db.begin().await?;
    let (bid, eid) = seed_business(
        &mut tx,
        f.business.trim(),
        f.name.trim(),
        f.email.trim(),
        &hash,
        f.currency.trim(),
        (hours * 60.0).round() as i64,
    )
    .await?;
    let language = if f.language == "ms" { "ms" } else { "en" };
    // Retail defaults: no dining options, Malaysian 5-sen cash rounding for ringgit shops.
    sqlx::query("UPDATE businesses SET language = ?, feat_dining_options = 0 WHERE id = ?").bind(language).bind(bid).execute(&mut *tx).await?;
    if f.currency.trim().eq_ignore_ascii_case("RM") {
        sqlx::query("UPDATE payment_types SET rounding = 5 WHERE business_id = ? AND method = 'cash'").bind(bid).execute(&mut *tx).await?;
    }
    if language == "ms" {
        // starting names in Malay for a Malay business
        for (table, en, ms) in [
            ("dining_options", "Dine in", "Makan di sini"),
            ("dining_options", "Takeout", "Bungkus"),
            ("dining_options", "Delivery", "Penghantaran"),
            ("payment_types", "Cash", "Tunai"),
            ("payment_types", "Card", "Kad"),
            ("roles", "Owner", "Pemilik"),
            ("roles", "Administrator", "Pentadbir"),
            ("roles", "Manager", "Pengurus"),
            ("roles", "Cashier", "Juruwang"),
        ] {
            sqlx::query(&format!("UPDATE {table} SET name = ? WHERE business_id = ? AND name = ?"))
                .bind(ms)
                .bind(bid)
                .bind(en)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    let token = create_session(&st.db, eid, bid).await?;
    Ok((jar.add(session_cookie(token)), Redirect::to("/")).into_response())
}

/// For forms that change an employee's password.
pub fn validate_password(pw: &str) -> AppResult<()> {
    if pw.len() < 8 {
        Err(bad(t("The password must be at least 8 characters.")))
    } else {
        Ok(())
    }
}

/// Malay translations for this module (see src/i18n.rs).
pub const MS: crate::i18n::Dict = &[
    ("Sign in", "Log masuk"),
    ("Sign in to your Sini Mart back office.", "Log masuk ke pejabat belakang Sini Mart anda."),
    ("Password", "Kata laluan"),
    ("New here?", "Baru di sini?"),
    ("Create a business account", "Cipta akaun perniagaan"),
    ("Wrong email or password.", "E-mel atau kata laluan salah."),
    ("Create your business", "Cipta perniagaan anda"),
    (
        "This sets up your back office with one store, one POS device and the owner account.",
        "Ini menyediakan pejabat belakang anda dengan satu kedai, satu peranti POS dan akaun pemilik.",
    ),
    ("Business name", "Nama perniagaan"),
    ("Your name", "Nama anda"),
    ("Password (at least 8 characters)", "Kata laluan (sekurang-kurangnya 8 aksara)"),
    ("Currency symbol", "Simbol mata wang"),
    ("UTC offset (hours)", "Zon masa UTC (jam)"),
    ("Language", "Bahasa"),
    ("Create account", "Cipta akaun"),
    ("Already have an account?", "Sudah ada akaun?"),
    ("Fill in the business name, your name and a valid email.", "Isikan nama perniagaan, nama anda dan e-mel yang sah."),
    ("The password must be at least 8 characters.", "Kata laluan mesti sekurang-kurangnya 8 aksara."),
    ("The UTC offset must be a number of hours, like 8 or -5.", "Zon masa UTC mesti nombor jam, seperti 8 atau -5."),
    ("The UTC offset must be between -12 and 14 hours.", "Zon masa UTC mesti antara -12 dan 14 jam."),
    ("An account with this email already exists. Sign in instead.", "Akaun dengan e-mel ini sudah wujud. Sila log masuk."),
    // permission labels (shown on the access rights screen)
    ("View sales reports", "Lihat laporan jualan"),
    ("Cancel receipts", "Batalkan resit"),
    ("Manage items, categories, modifiers and discounts", "Urus item, kategori, pengubah suai dan diskaun"),
    ("Manage employees, roles and timecards", "Urus pekerja, peranan dan kad masa"),
    ("Manage customers", "Urus pelanggan"),
    ("Manage API tokens and webhooks", "Urus token API dan webhook"),
    ("POS: apply discounts", "POS: guna diskaun"),
    ("POS: view all receipts", "POS: lihat semua resit"),
];
