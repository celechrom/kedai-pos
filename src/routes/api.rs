//! Public REST API under `/api/v1`.
//!
//! - JSON in and out, no cookies. Callers send `Authorization: Bearer <token>` with a token created on
//!   `/integrations/tokens`; every query is scoped to that token's business.
//! - Errors are `{"error": "..."}` with a matching status code (never the HTML error pages).
//! - Lists take `limit` (default 50, max 250) and an id-based `cursor`, and answer
//!   `{"data": [...], "next_cursor": "..." | null}`.
//! - Money fields are integers in minor units; quantities are numbers (items can be sold by weight).
//!
//! `docs/API.md` documents every endpoint; `ENDPOINTS` below feeds the back-office reference page.
//! Keep the three in sync.

use std::collections::HashMap;

use axum::{
    extract::{FromRequest, FromRequestParts, Path, Query, Request, State},
    http::{header, request::Parts, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, get, MethodRouter},
    Json, Router,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::{sqlite::SqliteRow, FromRow, QueryBuilder, Sqlite, SqlitePool};

use crate::{auth, db, state::AppState, timeutil, webhooks};

// ---------- endpoint list (shown on /integrations/api) ----------

pub struct Endpoint {
    pub method: &'static str,
    pub path: &'static str,
    pub params: &'static str,
    pub about: &'static str,
}

const fn ep(method: &'static str, path: &'static str, params: &'static str, about: &'static str) -> Endpoint {
    Endpoint { method, path, params, about }
}

const PAGED: &str = "limit, cursor";

pub const ENDPOINTS: &[Endpoint] = &[
    ep("GET", "/api/v1/business", "", "The token's business: name, currency symbol and decimals, UTC offset"),
    ep("GET", "/api/v1/stores", PAGED, "Stores"),
    ep("GET", "/api/v1/employees", PAGED, "Employees with role and store access (no PINs or passwords)"),
    ep("GET", "/api/v1/categories", PAGED, "Item categories"),
    ep("GET", "/api/v1/payment_types", PAGED, "Payment types"),
    ep("GET", "/api/v1/taxes", PAGED, "Taxes"),
    ep("GET", "/api/v1/discounts", PAGED, "Discounts"),
    ep("GET", "/api/v1/modifiers", PAGED, "Modifiers with their options"),
    ep("GET", "/api/v1/suppliers", PAGED, "Suppliers"),
    ep("GET", "/api/v1/items", PAGED, "Items with category, taxes, modifier ids and variants (per-store availability, price and stock)"),
    ep("GET", "/api/v1/items/{id}", "", "One item"),
    ep("GET", "/api/v1/inventory", "store_id, limit, cursor", "Stock level per variant and store, for items that track stock"),
    ep("GET", "/api/v1/customers", PAGED, "Customers"),
    ep("GET", "/api/v1/customers/{id}", "", "One customer"),
    ep("POST", "/api/v1/customers", "JSON body", "Create a customer (fires customers.updated)"),
    ep("PUT", "/api/v1/customers/{id}", "JSON body", "Update a customer; omitted fields keep their values (fires customers.updated)"),
    ep("GET", "/api/v1/receipts", "created_from, created_to, store_id, limit, cursor", "Receipts with lines, modifiers, discounts, taxes and payments"),
    ep("GET", "/api/v1/receipts/{id}", "", "One receipt"),
];

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/business", only(get(business)))
        .route("/api/v1/stores", only(get(stores)))
        .route("/api/v1/employees", only(get(employees)))
        .route("/api/v1/categories", only(get(categories)))
        .route("/api/v1/payment_types", only(get(payment_types)))
        .route("/api/v1/taxes", only(get(taxes)))
        .route("/api/v1/discounts", only(get(discounts)))
        .route("/api/v1/modifiers", only(get(modifiers)))
        .route("/api/v1/suppliers", only(get(suppliers)))
        .route("/api/v1/items", only(get(items)))
        .route("/api/v1/items/{id}", only(get(item)))
        .route("/api/v1/inventory", only(get(inventory)))
        .route("/api/v1/customers", only(get(customers).post(create_customer)))
        .route("/api/v1/customers/{id}", only(get(customer).put(update_customer)))
        .route("/api/v1/receipts", only(get(receipts)))
        .route("/api/v1/receipts/{id}", only(get(receipt)))
        .route("/api/v1/{*rest}", any(no_such_endpoint))
}

/// JSON 405 for a known path with the wrong method.
fn only(m: MethodRouter<AppState>) -> MethodRouter<AppState> {
    m.fallback(|| async { ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "method not allowed") })
}

async fn no_such_endpoint() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "no such endpoint")
}

// ---------- errors ----------

/// JSON error: `{"error": "..."}` with a status code.
pub struct ApiError {
    status: StatusCode,
    message: String,
}

type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        ApiError { status, message: message.into() }
    }
    fn bad(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
    fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not found")
    }
    fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, message)
    }
}

/// `?` on database and other internal errors gives a logged 500.
impl<E> From<E> for ApiError
where
    E: Into<anyhow::Error>,
{
    fn from(e: E) -> Self {
        tracing::error!("api internal error: {:#}", e.into());
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut res = (self.status, Json(json!({ "error": self.message }))).into_response();
        if self.status == StatusCode::UNAUTHORIZED {
            res.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        res
    }
}

// ---------- extractors ----------

/// The authenticated caller: a valid API token and its business.
struct Api {
    business_id: i64,
}

impl FromRequestParts<AppState> for Api {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let value = parts.headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("").trim();
        let token = match value.split_once(' ') {
            Some((scheme, t)) if scheme.eq_ignore_ascii_case("bearer") && !t.trim().is_empty() => t.trim(),
            _ => return Err(ApiError::unauthorized("missing API token: send the header `Authorization: Bearer <token>`")),
        };
        let row: Option<(i64, i64)> = sqlx::query_as("SELECT id, business_id FROM api_tokens WHERE token = ?")
            .bind(crate::auth::hash_token(token))
            .fetch_optional(&st.db)
            .await?;
        let Some((token_id, business_id)) = row else {
            return Err(ApiError::unauthorized("invalid or revoked API token"));
        };
        sqlx::query("UPDATE api_tokens SET last_used_at = ? WHERE id = ?")
            .bind(timeutil::now())
            .bind(token_id)
            .execute(&st.db)
            .await?;
        Ok(Api { business_id })
    }
}

/// Query string with a JSON 400 on bad input.
struct Q<T>(T);

impl<T: DeserializeOwned + Send> FromRequestParts<AppState> for Q<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        Query::<T>::from_request_parts(parts, st).await.map(|Query(v)| Q(v)).map_err(|e| ApiError::bad(e.body_text()))
    }
}

/// JSON body with JSON errors (400 malformed, 415 wrong content type, 422 wrong field types).
struct Body<T>(T);

impl<T: DeserializeOwned> FromRequest<AppState> for Body<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, st: &AppState) -> Result<Self, Self::Rejection> {
        Json::<T>::from_request(req, st).await.map(|Json(v)| Body(v)).map_err(|e| ApiError::new(e.status(), e.body_text()))
    }
}

/// Numeric `{id}` path segment; anything else is a 404.
struct Id(i64);

impl FromRequestParts<AppState> for Id {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let Path(s) = Path::<String>::from_request_parts(parts, st).await.map_err(|_| ApiError::not_found())?;
        s.parse().map(Id).map_err(|_| ApiError::not_found())
    }
}

// ---------- pagination ----------

/// Query parameters for every list endpoint (each endpoint reads the ones it supports).
#[derive(Debug, Default, Deserialize)]
struct ListQ {
    limit: Option<String>,
    cursor: Option<String>,
    store_id: Option<String>,
    created_from: Option<String>,
    created_to: Option<String>,
}

fn int_param(name: &str, v: Option<&str>) -> ApiResult<Option<i64>> {
    match v.map(str::trim) {
        None | Some("") => Ok(None),
        Some(s) => s.parse().map(Some).map_err(|_| ApiError::bad(format!("{name} must be an integer"))),
    }
}

impl ListQ {
    /// 1..=250, default 50. Larger values are capped at 250.
    fn limit(&self) -> ApiResult<i64> {
        match int_param("limit", self.limit.as_deref())? {
            None => Ok(50),
            Some(n) if n < 1 => Err(ApiError::bad("limit must be at least 1")),
            Some(n) => Ok(n.min(250)),
        }
    }
    /// Rows with an id greater than the cursor (0 = from the start).
    fn after(&self) -> ApiResult<i64> {
        match self.cursor.as_deref().map(str::trim) {
            None | Some("") => Ok(0),
            Some(c) => c.parse::<i64>().ok().filter(|v| *v >= 0).ok_or_else(|| ApiError::bad("invalid cursor")),
        }
    }
    /// Optional store filter; a store of another business is a 404.
    async fn store(&self, db: &SqlitePool, business_id: i64) -> ApiResult<Option<i64>> {
        let Some(id) = int_param("store_id", self.store_id.as_deref())? else { return Ok(None) };
        if db::store_belongs(db, business_id, id).await? {
            Ok(Some(id))
        } else {
            Err(ApiError::not_found())
        }
    }
}

/// Rows are fetched with `limit + 1`; trims to `limit` and returns the next cursor when there is more.
fn take_page<T>(rows: &mut Vec<T>, limit: i64, key: impl Fn(&T) -> String) -> Option<String> {
    if rows.len() as i64 > limit {
        rows.truncate(limit as usize);
        rows.last().map(key)
    } else {
        None
    }
}

fn list_json<T: Serialize>(data: &[T], next: Option<String>) -> Json<Value> {
    Json(json!({ "data": data, "next_cursor": next }))
}

/// One page of `select` (a `SELECT .. FROM table` over a table with `id` and `business_id`).
async fn fetch_rows<T>(
    db: &SqlitePool,
    select: &str,
    extra_where: &str,
    business_id: i64,
    q: &ListQ,
    id: fn(&T) -> i64,
) -> ApiResult<(Vec<T>, Option<String>)>
where
    T: for<'r> FromRow<'r, SqliteRow> + Send + Unpin,
{
    let (limit, after) = (q.limit()?, q.after()?);
    let sql = format!("{select} WHERE business_id = ? AND id > ? {extra_where} ORDER BY id LIMIT ?");
    let mut rows = sqlx::query_as::<_, T>(&sql).bind(business_id).bind(after).bind(limit + 1).fetch_all(db).await?;
    let next = take_page(&mut rows, limit, |r| id(r).to_string());
    Ok((rows, next))
}

async fn simple_list<T>(db: &SqlitePool, select: &str, business_id: i64, q: &ListQ, id: fn(&T) -> i64) -> ApiResult<Json<Value>>
where
    T: for<'r> FromRow<'r, SqliteRow> + Send + Unpin + Serialize,
{
    let (rows, next) = fetch_rows(db, select, "", business_id, q, id).await?;
    Ok(list_json(&rows, next))
}

/// "1,2,3" for an `IN (...)` clause. Only ever built from integer ids read from the database.
fn id_list(ids: impl Iterator<Item = i64>) -> String {
    ids.map(|i| i.to_string()).collect::<Vec<_>>().join(",")
}

fn obj<T: Serialize>(t: &T) -> Map<String, Value> {
    match serde_json::to_value(t) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

fn group<T: Serialize>(rows: &[T], key: impl Fn(&T) -> i64) -> HashMap<i64, Vec<Value>> {
    let mut out: HashMap<i64, Vec<Value>> = HashMap::new();
    for r in rows {
        out.entry(key(r)).or_default().push(Value::Object(obj(r)));
    }
    out
}

// ---------- business and settings lists ----------

async fn business(api: Api, State(st): State<AppState>) -> ApiResult<Json<Value>> {
    let b = auth::load_business(&st.db, api.business_id).await?;
    Ok(Json(json!({
        "id": b.id,
        "name": b.name,
        "country": b.country,
        "currency_symbol": b.currency_symbol,
        "currency_decimals": b.currency_decimals,
        "utc_offset_minutes": b.tz_offset_min,
    })))
}

#[derive(FromRow, Serialize)]
struct Store {
    id: i64,
    name: String,
    address: String,
    city: String,
    region: String,
    postcode: String,
    phone: String,
    description: String,
    created_at: i64,
}

async fn stores(api: Api, State(st): State<AppState>, Q(q): Q<ListQ>) -> ApiResult<Json<Value>> {
    simple_list::<Store>(
        &st.db,
        "SELECT id, name, address, city, region, postcode, phone, description, created_at FROM stores",
        api.business_id,
        &q,
        |r| r.id,
    )
    .await
}

#[derive(FromRow, Serialize)]
struct Category {
    id: i64,
    name: String,
    color: String,
}

async fn categories(api: Api, State(st): State<AppState>, Q(q): Q<ListQ>) -> ApiResult<Json<Value>> {
    simple_list::<Category>(&st.db, "SELECT id, name, color FROM categories", api.business_id, &q, |r| r.id).await
}

#[derive(FromRow, Serialize)]
struct PaymentType {
    id: i64,
    name: String,
    method: String,
    sort: i64,
}

async fn payment_types(api: Api, State(st): State<AppState>, Q(q): Q<ListQ>) -> ApiResult<Json<Value>> {
    simple_list::<PaymentType>(&st.db, "SELECT id, name, method, sort FROM payment_types", api.business_id, &q, |r| r.id).await
}

#[derive(FromRow, Serialize)]
struct Tax {
    id: i64,
    name: String,
    rate: f64,
    kind: String,
}

async fn taxes(api: Api, State(st): State<AppState>, Q(q): Q<ListQ>) -> ApiResult<Json<Value>> {
    simple_list::<Tax>(&st.db, "SELECT id, name, rate, kind FROM taxes", api.business_id, &q, |r| r.id).await
}

#[derive(FromRow, Serialize)]
struct Supplier {
    id: i64,
    name: String,
    contact: String,
    email: String,
    phone: String,
    website: String,
    address: String,
    note: String,
    created_at: i64,
}

async fn suppliers(api: Api, State(st): State<AppState>, Q(q): Q<ListQ>) -> ApiResult<Json<Value>> {
    simple_list::<Supplier>(
        &st.db,
        "SELECT id, name, contact, email, phone, website, address, note, created_at FROM suppliers",
        api.business_id,
        &q,
        |r| r.id,
    )
    .await
}

#[derive(FromRow)]
struct DiscountRow {
    id: i64,
    name: String,
    kind: String,
    value: f64,
    restricted: bool,
}

async fn discounts(api: Api, State(st): State<AppState>, Q(q): Q<ListQ>) -> ApiResult<Json<Value>> {
    let (rows, next) =
        fetch_rows::<DiscountRow>(&st.db, "SELECT id, name, kind, value, restricted FROM discounts", "", api.business_id, &q, |r| r.id)
            .await?;
    let data: Vec<Value> = rows
        .iter()
        .map(|d| {
            let pct = d.kind == "percent";
            json!({
                "id": d.id,
                "name": d.name,
                "kind": d.kind,
                "percent": if pct { Some(d.value) } else { None },
                "amount": if pct { None } else { Some(d.value.round() as i64) },
                "restricted": d.restricted,
            })
        })
        .collect();
    Ok(list_json(&data, next))
}

#[derive(FromRow)]
struct EmployeeRow {
    id: i64,
    name: String,
    email: Option<String>,
    phone: String,
    role_id: i64,
    role_name: String,
    is_owner: bool,
    all_stores: bool,
    active: bool,
    created_at: i64,
}

async fn employees(api: Api, State(st): State<AppState>, Q(q): Q<ListQ>) -> ApiResult<Json<Value>> {
    let (limit, after) = (q.limit()?, q.after()?);
    // Never select pin or password_hash.
    let mut rows = sqlx::query_as::<_, EmployeeRow>(
        "SELECT e.id, e.name, e.email, e.phone, e.role_id, r.name AS role_name, e.is_owner, e.all_stores, e.active, \
                e.created_at \
         FROM employees e JOIN roles r ON r.id = e.role_id \
         WHERE e.business_id = ? AND e.id > ? ORDER BY e.id LIMIT ?",
    )
    .bind(api.business_id)
    .bind(after)
    .bind(limit + 1)
    .fetch_all(&st.db)
    .await?;
    let next = take_page(&mut rows, limit, |r| r.id.to_string());

    let all_stores: Vec<i64> = sqlx::query_scalar("SELECT id FROM stores WHERE business_id = ? ORDER BY id")
        .bind(api.business_id)
        .fetch_all(&st.db)
        .await?;
    let mut assigned: HashMap<i64, Vec<i64>> = HashMap::new();
    if !rows.is_empty() {
        let sql = format!(
            "SELECT employee_id, store_id FROM employee_stores WHERE employee_id IN ({}) ORDER BY store_id",
            id_list(rows.iter().map(|r| r.id))
        );
        let links: Vec<(i64, i64)> = sqlx::query_as(&sql).fetch_all(&st.db).await?;
        for (e, s) in links {
            assigned.entry(e).or_default().push(s);
        }
    }
    let data: Vec<Value> = rows
        .iter()
        .map(|e| {
            let store_ids = if e.all_stores || e.is_owner { all_stores.clone() } else { assigned.remove(&e.id).unwrap_or_default() };
            json!({
                "id": e.id,
                "name": e.name,
                "email": e.email,
                "phone": e.phone,
                "role": { "id": e.role_id, "name": e.role_name },
                "is_owner": e.is_owner,
                "active": e.active,
                "all_stores": e.all_stores,
                "store_ids": store_ids,
                "created_at": e.created_at,
            })
        })
        .collect();
    Ok(list_json(&data, next))
}

#[derive(FromRow)]
struct ModifierRow {
    id: i64,
    name: String,
    sort: i64,
}

#[derive(FromRow, Serialize)]
struct ModifierOption {
    id: i64,
    #[serde(skip)]
    modifier_id: i64,
    name: String,
    price: i64,
    sort: i64,
}

async fn modifiers(api: Api, State(st): State<AppState>, Q(q): Q<ListQ>) -> ApiResult<Json<Value>> {
    let (rows, next) =
        fetch_rows::<ModifierRow>(&st.db, "SELECT id, name, sort FROM modifiers", "", api.business_id, &q, |r| r.id).await?;
    let mut options = HashMap::new();
    if !rows.is_empty() {
        let sql = format!(
            "SELECT id, modifier_id, name, price, sort FROM modifier_options WHERE modifier_id IN ({}) ORDER BY sort, id",
            id_list(rows.iter().map(|r| r.id))
        );
        let opts: Vec<ModifierOption> = sqlx::query_as(&sql).fetch_all(&st.db).await?;
        options = group(&opts, |o| o.modifier_id);
    }
    let data: Vec<Value> = rows
        .iter()
        .map(|m| json!({ "id": m.id, "name": m.name, "sort": m.sort, "options": options.remove(&m.id).unwrap_or_default() }))
        .collect();
    Ok(list_json(&data, next))
}

// ---------- items ----------

const ITEM_SELECT: &str = "SELECT id, category_id, supplier_id, name, description, sold_by, track_stock, is_composite, color, \
    option1, option2, option3, created_at, updated_at FROM items";

#[derive(FromRow)]
struct ItemRow {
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
    created_at: i64,
    updated_at: i64,
}

#[derive(FromRow)]
struct VariantRow {
    id: i64,
    item_id: i64,
    opt1: String,
    opt2: String,
    opt3: String,
    sku: String,
    barcode: String,
    price: Option<i64>,
    cost: i64,
}

#[derive(FromRow)]
struct VariantStoreRow {
    variant_id: i64,
    store_id: i64,
    available: bool,
    price: Option<i64>,
    in_stock: f64,
    low_stock: Option<f64>,
    optimal_stock: Option<f64>,
}

/// Full item objects for a page of item rows (batch-loads everything; no per-item queries).
async fn items_json(db: &SqlitePool, business_id: i64, items: &[ItemRow]) -> ApiResult<Vec<Value>> {
    if items.is_empty() {
        return Ok(vec![]);
    }
    let item_ids = id_list(items.iter().map(|i| i.id));

    let mut categories: HashMap<i64, Value> = HashMap::new();
    let cat_ids: Vec<i64> = items.iter().filter_map(|i| i.category_id).collect();
    if !cat_ids.is_empty() {
        let sql = format!(
            "SELECT id, name, color FROM categories WHERE business_id = ? AND id IN ({})",
            id_list(cat_ids.into_iter())
        );
        let rows: Vec<Category> = sqlx::query_as(&sql).bind(business_id).fetch_all(db).await?;
        categories = rows.iter().map(|c| (c.id, Value::Object(obj(c)))).collect();
    }

    let sql = format!(
        "SELECT it.item_id, t.id, t.name, t.rate, t.kind FROM item_taxes it JOIN taxes t ON t.id = it.tax_id \
         WHERE it.item_id IN ({item_ids}) ORDER BY t.id"
    );
    let tax_rows: Vec<(i64, i64, String, f64, String)> = sqlx::query_as(&sql).fetch_all(db).await?;
    let mut taxes: HashMap<i64, Vec<Value>> = HashMap::new();
    for (item_id, id, name, rate, kind) in tax_rows {
        taxes.entry(item_id).or_default().push(json!({ "id": id, "name": name, "rate": rate, "kind": kind }));
    }

    let sql = format!("SELECT item_id, modifier_id FROM item_modifiers WHERE item_id IN ({item_ids}) ORDER BY modifier_id");
    let mod_rows: Vec<(i64, i64)> = sqlx::query_as(&sql).fetch_all(db).await?;
    let mut modifier_ids: HashMap<i64, Vec<i64>> = HashMap::new();
    for (item_id, m) in mod_rows {
        modifier_ids.entry(item_id).or_default().push(m);
    }

    let sql = format!(
        "SELECT id, item_id, opt1, opt2, opt3, sku, barcode, price, cost FROM variants \
         WHERE item_id IN ({item_ids}) ORDER BY item_id, sort, id"
    );
    let variants: Vec<VariantRow> = sqlx::query_as(&sql).fetch_all(db).await?;

    let store_ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM stores WHERE business_id = ? ORDER BY id")
        .bind(business_id)
        .fetch_all(db)
        .await?;
    let mut per_store: HashMap<(i64, i64), VariantStoreRow> = HashMap::new();
    if !variants.is_empty() {
        let sql = format!(
            "SELECT variant_id, store_id, available, price, in_stock, low_stock, optimal_stock FROM variant_stores \
             WHERE variant_id IN ({})",
            id_list(variants.iter().map(|v| v.id))
        );
        let rows: Vec<VariantStoreRow> = sqlx::query_as(&sql).fetch_all(db).await?;
        per_store = rows.into_iter().map(|r| ((r.variant_id, r.store_id), r)).collect();
    }

    let mut variants_by_item: HashMap<i64, Vec<Value>> = HashMap::new();
    let item_options: HashMap<i64, [&str; 3]> =
        items.iter().map(|i| (i.id, [i.option1.as_str(), i.option2.as_str(), i.option3.as_str()])).collect();
    for v in &variants {
        let names = item_options.get(&v.item_id).copied().unwrap_or(["", "", ""]);
        let options: Vec<Value> = names
            .iter()
            .zip([&v.opt1, &v.opt2, &v.opt3])
            .filter(|(n, _)| !n.is_empty())
            .map(|(n, val)| json!({ "name": n, "value": val }))
            .collect();
        // A variant with no per-store row yet is available at its base price with no stock.
        let stores: Vec<Value> = store_ids
            .iter()
            .map(|s| match per_store.get(&(v.id, *s)) {
                Some(r) => json!({
                    "store_id": s, "available": r.available, "price": r.price, "in_stock": r.in_stock,
                    "low_stock": r.low_stock, "optimal_stock": r.optimal_stock,
                }),
                None => json!({
                    "store_id": s, "available": true, "price": null, "in_stock": 0.0,
                    "low_stock": null, "optimal_stock": null,
                }),
            })
            .collect();
        variants_by_item.entry(v.item_id).or_default().push(json!({
            "id": v.id,
            "sku": v.sku,
            "barcode": v.barcode,
            "price": v.price,
            "cost": v.cost,
            "options": options,
            "stores": stores,
        }));
    }

    Ok(items
        .iter()
        .map(|i| {
            let option_names: Vec<&str> =
                [i.option1.as_str(), i.option2.as_str(), i.option3.as_str()].into_iter().filter(|s| !s.is_empty()).collect();
            json!({
                "id": i.id,
                "name": i.name,
                "description": i.description,
                "category": i.category_id.and_then(|c| categories.get(&c).cloned()),
                "supplier_id": i.supplier_id,
                "sold_by": i.sold_by,
                "track_stock": i.track_stock,
                "is_composite": i.is_composite,
                "color": i.color,
                "option_names": option_names,
                "taxes": taxes.remove(&i.id).unwrap_or_default(),
                "modifier_ids": modifier_ids.remove(&i.id).unwrap_or_default(),
                "variants": variants_by_item.remove(&i.id).unwrap_or_default(),
                "created_at": i.created_at,
                "updated_at": i.updated_at,
            })
        })
        .collect())
}

async fn items(api: Api, State(st): State<AppState>, Q(q): Q<ListQ>) -> ApiResult<Json<Value>> {
    let (rows, next) = fetch_rows::<ItemRow>(&st.db, ITEM_SELECT, "AND deleted = 0", api.business_id, &q, |r| r.id).await?;
    let data = items_json(&st.db, api.business_id, &rows).await?;
    Ok(list_json(&data, next))
}

async fn item(api: Api, State(st): State<AppState>, Id(id): Id) -> ApiResult<Json<Value>> {
    let sql = format!("{ITEM_SELECT} WHERE id = ? AND business_id = ? AND deleted = 0");
    let row = sqlx::query_as::<_, ItemRow>(&sql).bind(id).bind(api.business_id).fetch_optional(&st.db).await?;
    let row = row.ok_or_else(ApiError::not_found)?;
    let mut data = items_json(&st.db, api.business_id, std::slice::from_ref(&row)).await?;
    Ok(Json(data.pop().unwrap_or(Value::Null)))
}

// ---------- inventory ----------

#[derive(FromRow, Serialize)]
struct StockLevel {
    variant_id: i64,
    item_id: i64,
    store_id: i64,
    in_stock: f64,
    low_stock: Option<f64>,
    optimal_stock: Option<f64>,
}

/// One row per (variant, store), ordered by variant id then store id. The cursor is "<variant_id>_<store_id>".
async fn inventory(api: Api, State(st): State<AppState>, Q(q): Q<ListQ>) -> ApiResult<Json<Value>> {
    let limit = q.limit()?;
    let (after_v, after_s) = match q.cursor.as_deref().map(str::trim) {
        None | Some("") => (0, 0),
        Some(c) => c
            .split_once('_')
            .and_then(|(v, s)| Some((v.parse::<i64>().ok()?, s.parse::<i64>().ok()?)))
            .ok_or_else(|| ApiError::bad("invalid cursor"))?,
    };
    let store = q.store(&st.db, api.business_id).await?;

    let mut qb = QueryBuilder::<Sqlite>::new(
        "SELECT v.id AS variant_id, v.item_id, s.id AS store_id, COALESCE(vs.in_stock, 0.0) AS in_stock, \
                vs.low_stock, vs.optimal_stock \
         FROM variants v JOIN items i ON i.id = v.item_id \
         JOIN stores s ON s.business_id = i.business_id \
         LEFT JOIN variant_stores vs ON vs.variant_id = v.id AND vs.store_id = s.id \
         WHERE i.business_id = ",
    );
    qb.push_bind(api.business_id);
    qb.push(" AND i.deleted = 0 AND i.track_stock = 1 AND (v.id > ");
    qb.push_bind(after_v);
    qb.push(" OR (v.id = ");
    qb.push_bind(after_v);
    qb.push(" AND s.id > ");
    qb.push_bind(after_s);
    qb.push("))");
    if let Some(s) = store {
        qb.push(" AND s.id = ");
        qb.push_bind(s);
    }
    qb.push(" ORDER BY v.id, s.id LIMIT ");
    qb.push_bind(limit + 1);
    let mut rows: Vec<StockLevel> = qb.build_query_as().fetch_all(&st.db).await?;
    let next = take_page(&mut rows, limit, |r| format!("{}_{}", r.variant_id, r.store_id));
    Ok(list_json(&rows, next))
}

// ---------- customers ----------

const CUSTOMER_SELECT: &str = "SELECT id, name, email, phone, address, city, region, postcode, code, note, points, visits, \
    total_spent, first_visit, last_visit, created_at FROM customers";

#[derive(Debug, Default, FromRow, Serialize)]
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

/// Writable customer fields. Omitted or null fields are left unchanged; other fields are ignored.
#[derive(Debug, Default, Deserialize)]
struct CustomerIn {
    name: Option<String>,
    email: Option<String>,
    phone: Option<String>,
    address: Option<String>,
    city: Option<String>,
    region: Option<String>,
    postcode: Option<String>,
    code: Option<String>,
    note: Option<String>,
}

fn apply_customer(c: &mut Customer, input: CustomerIn) -> ApiResult<()> {
    fn put(field: &str, src: Option<String>, dst: &mut String, max: usize) -> ApiResult<()> {
        if let Some(v) = src {
            let v = v.trim();
            if v.chars().count() > max {
                return Err(ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, format!("{field} is too long (max {max} characters)")));
            }
            *dst = v.to_string();
        }
        Ok(())
    }
    put("name", input.name, &mut c.name, 200)?;
    put("email", input.email, &mut c.email, 200)?;
    put("phone", input.phone, &mut c.phone, 50)?;
    put("address", input.address, &mut c.address, 500)?;
    put("city", input.city, &mut c.city, 100)?;
    put("region", input.region, &mut c.region, 100)?;
    put("postcode", input.postcode, &mut c.postcode, 20)?;
    put("code", input.code, &mut c.code, 50)?;
    put("note", input.note, &mut c.note, 2000)?;
    if c.name.is_empty() {
        return Err(ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "name is required"));
    }
    if !c.email.is_empty() && !c.email.contains('@') {
        return Err(ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "email must be an email address"));
    }
    Ok(())
}

async fn load_customer(db: &SqlitePool, business_id: i64, id: i64) -> ApiResult<Customer> {
    let sql = format!("{CUSTOMER_SELECT} WHERE id = ? AND business_id = ?");
    sqlx::query_as::<_, Customer>(&sql).bind(id).bind(business_id).fetch_optional(db).await?.ok_or_else(ApiError::not_found)
}

async fn customers(api: Api, State(st): State<AppState>, Q(q): Q<ListQ>) -> ApiResult<Json<Value>> {
    simple_list::<Customer>(&st.db, CUSTOMER_SELECT, api.business_id, &q, |r| r.id).await
}

async fn customer(api: Api, State(st): State<AppState>, Id(id): Id) -> ApiResult<Json<Customer>> {
    Ok(Json(load_customer(&st.db, api.business_id, id).await?))
}

async fn create_customer(api: Api, State(st): State<AppState>, Body(input): Body<CustomerIn>) -> ApiResult<Response> {
    let mut c = Customer::default();
    apply_customer(&mut c, input)?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO customers (business_id, name, email, phone, address, city, region, postcode, code, note, created_at) \
         VALUES (?,?,?,?,?,?,?,?,?,?,?) RETURNING id",
    )
    .bind(api.business_id)
    .bind(&c.name)
    .bind(&c.email)
    .bind(&c.phone)
    .bind(&c.address)
    .bind(&c.city)
    .bind(&c.region)
    .bind(&c.postcode)
    .bind(&c.code)
    .bind(&c.note)
    .bind(timeutil::now())
    .fetch_one(&st.db)
    .await?;
    let c = load_customer(&st.db, api.business_id, id).await?;
    webhooks::fire(&st, api.business_id, "customers.updated", serde_json::to_value(&c)?);
    let location = HeaderValue::from_str(&format!("/api/v1/customers/{id}"))?;
    Ok((StatusCode::CREATED, [(header::LOCATION, location)], Json(c)).into_response())
}

async fn update_customer(
    api: Api,
    State(st): State<AppState>,
    Id(id): Id,
    Body(input): Body<CustomerIn>,
) -> ApiResult<Json<Customer>> {
    let mut c = load_customer(&st.db, api.business_id, id).await?;
    apply_customer(&mut c, input)?;
    sqlx::query(
        "UPDATE customers SET name = ?, email = ?, phone = ?, address = ?, city = ?, region = ?, postcode = ?, code = ?, \
         note = ? WHERE id = ? AND business_id = ?",
    )
    .bind(&c.name)
    .bind(&c.email)
    .bind(&c.phone)
    .bind(&c.address)
    .bind(&c.city)
    .bind(&c.region)
    .bind(&c.postcode)
    .bind(&c.code)
    .bind(&c.note)
    .bind(id)
    .bind(api.business_id)
    .execute(&st.db)
    .await?;
    let c = load_customer(&st.db, api.business_id, id).await?;
    webhooks::fire(&st, api.business_id, "customers.updated", serde_json::to_value(&c)?);
    Ok(Json(c))
}

// ---------- receipts ----------

const RECEIPT_SELECT: &str = "SELECT id, number, kind, refund_of, store_id, device_id, employee_id, customer_id, \
    dining_option_id, shift_id, created_at, gross, discount, net, tax_added, tax_included, total, cost, points_earned, \
    points_redeemed, note, cancelled FROM receipts";

#[derive(FromRow, Serialize)]
struct Receipt {
    id: i64,
    number: String,
    kind: String,
    refund_of: Option<i64>,
    store_id: i64,
    device_id: Option<i64>,
    employee_id: i64,
    customer_id: Option<i64>,
    dining_option_id: Option<i64>,
    shift_id: Option<i64>,
    created_at: i64,
    gross: i64,
    discount: i64,
    net: i64,
    tax_added: i64,
    tax_included: i64,
    total: i64,
    cost: i64,
    points_earned: i64,
    points_redeemed: i64,
    note: String,
    cancelled: bool,
}

#[derive(FromRow, Serialize)]
struct ReceiptLine {
    id: i64,
    #[serde(skip)]
    receipt_id: i64,
    item_id: i64,
    variant_id: i64,
    category_id: Option<i64>,
    name: String,
    variant_name: String,
    quantity: f64,
    unit_price: i64,
    gross: i64,
    discount: i64,
    net: i64,
    tax: i64,
    cost: i64,
    refunded_qty: f64,
    note: String,
}

#[derive(FromRow, Serialize)]
struct LineModifier {
    #[serde(skip)]
    line_id: i64,
    modifier_id: Option<i64>,
    option_id: Option<i64>,
    name: String,
    amount: i64,
}

#[derive(FromRow, Serialize)]
struct ReceiptDiscount {
    #[serde(skip)]
    receipt_id: i64,
    discount_id: Option<i64>,
    name: String,
    amount: i64,
}

#[derive(FromRow, Serialize)]
struct ReceiptTax {
    #[serde(skip)]
    receipt_id: i64,
    tax_id: Option<i64>,
    name: String,
    rate: f64,
    kind: String,
    taxable: i64,
    amount: i64,
}

#[derive(FromRow, Serialize)]
struct ReceiptPayment {
    #[serde(skip)]
    receipt_id: i64,
    payment_type_id: Option<i64>,
    name: String,
    method: String,
    amount: i64,
}

/// Full receipt objects for a page of receipts (batch-loaded children).
async fn receipts_json(db: &SqlitePool, receipts: &[Receipt]) -> ApiResult<Vec<Value>> {
    if receipts.is_empty() {
        return Ok(vec![]);
    }
    let ids = id_list(receipts.iter().map(|r| r.id));
    let lines: Vec<ReceiptLine> = sqlx::query_as(&format!(
        "SELECT id, receipt_id, item_id, variant_id, category_id, name, variant_name, quantity, unit_price, gross, \
                discount, net, tax, cost, refunded_qty, note \
         FROM receipt_lines WHERE receipt_id IN ({ids}) ORDER BY id"
    ))
    .fetch_all(db)
    .await?;
    let mods: Vec<LineModifier> = sqlx::query_as(&format!(
        "SELECT line_id, modifier_id, option_id, name, amount FROM receipt_line_modifiers \
         WHERE receipt_id IN ({ids}) ORDER BY id"
    ))
    .fetch_all(db)
    .await?;
    let discounts: Vec<ReceiptDiscount> = sqlx::query_as(&format!(
        "SELECT receipt_id, discount_id, name, amount FROM receipt_discounts WHERE receipt_id IN ({ids}) ORDER BY id"
    ))
    .fetch_all(db)
    .await?;
    let taxes: Vec<ReceiptTax> = sqlx::query_as(&format!(
        "SELECT receipt_id, tax_id, name, rate, kind, taxable, amount FROM receipt_taxes \
         WHERE receipt_id IN ({ids}) ORDER BY id"
    ))
    .fetch_all(db)
    .await?;
    let payments: Vec<ReceiptPayment> = sqlx::query_as(&format!(
        "SELECT receipt_id, payment_type_id, name, method, amount FROM receipt_payments \
         WHERE receipt_id IN ({ids}) ORDER BY id"
    ))
    .fetch_all(db)
    .await?;

    let mut mods = group(&mods, |m| m.line_id);
    let mut discounts = group(&discounts, |d| d.receipt_id);
    let mut taxes = group(&taxes, |t| t.receipt_id);
    let mut payments = group(&payments, |p| p.receipt_id);
    let mut lines_by_receipt: HashMap<i64, Vec<Value>> = HashMap::new();
    for l in &lines {
        let mut o = obj(l);
        o.insert("modifiers".into(), Value::Array(mods.remove(&l.id).unwrap_or_default()));
        lines_by_receipt.entry(l.receipt_id).or_default().push(Value::Object(o));
    }

    Ok(receipts
        .iter()
        .map(|r| {
            let mut o = obj(r);
            o.insert("lines".into(), Value::Array(lines_by_receipt.remove(&r.id).unwrap_or_default()));
            o.insert("discounts".into(), Value::Array(discounts.remove(&r.id).unwrap_or_default()));
            o.insert("taxes".into(), Value::Array(taxes.remove(&r.id).unwrap_or_default()));
            o.insert("payments".into(), Value::Array(payments.remove(&r.id).unwrap_or_default()));
            Value::Object(o)
        })
        .collect())
}

async fn receipts(api: Api, State(st): State<AppState>, Q(q): Q<ListQ>) -> ApiResult<Json<Value>> {
    let (limit, after) = (q.limit()?, q.after()?);
    let from = int_param("created_from", q.created_from.as_deref())?;
    let to = int_param("created_to", q.created_to.as_deref())?;
    let store = q.store(&st.db, api.business_id).await?;

    let mut qb = QueryBuilder::<Sqlite>::new(RECEIPT_SELECT);
    qb.push(" WHERE business_id = ");
    qb.push_bind(api.business_id);
    qb.push(" AND id > ");
    qb.push_bind(after);
    if let Some(f) = from {
        qb.push(" AND created_at >= ");
        qb.push_bind(f);
    }
    if let Some(t) = to {
        qb.push(" AND created_at < ");
        qb.push_bind(t);
    }
    if let Some(s) = store {
        qb.push(" AND store_id = ");
        qb.push_bind(s);
    }
    qb.push(" ORDER BY id LIMIT ");
    qb.push_bind(limit + 1);
    let mut rows: Vec<Receipt> = qb.build_query_as().fetch_all(&st.db).await?;
    let next = take_page(&mut rows, limit, |r| r.id.to_string());
    let data = receipts_json(&st.db, &rows).await?;
    Ok(list_json(&data, next))
}

async fn receipt(api: Api, State(st): State<AppState>, Id(id): Id) -> ApiResult<Json<Value>> {
    let sql = format!("{RECEIPT_SELECT} WHERE id = ? AND business_id = ?");
    let row = sqlx::query_as::<_, Receipt>(&sql).bind(id).bind(api.business_id).fetch_optional(&st.db).await?;
    let row = row.ok_or_else(ApiError::not_found)?;
    let mut data = receipts_json(&st.db, std::slice::from_ref(&row)).await?;
    Ok(Json(data.pop().unwrap_or(Value::Null)))
}
