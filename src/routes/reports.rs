//! Reports: sales summary, sales by item / category / employee / payment type / modifier, discounts, taxes,
//! receipts (with cancel) and shifts. Every report has a CSV export at the same path + ".csv" taking the same
//! query string.
//!
//! Amount rules follow `crate::sales`: receipts store positive amounts, refunds (`kind = 'refund'`) are
//! subtracted, cancelled receipts are ignored. The SQL aggregation lives in small functions taking a
//! [`Filter`] so it can be unit tested without HTTP.

use std::collections::{BTreeMap, HashMap};

use axum::{
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use chrono::{Duration, NaiveDate};
use maud::{html, Markup};
use sqlx::SqlitePool;

use crate::{
    auth::Ctx,
    db,
    error::{bad, AppError, AppResult},
    money, sales,
    state::AppState,
    timeutil::{self, Range, RangeQuery},
    ui::{self, csv},
};

const PAGE_SIZE: i64 = 50;

// ---------------------------------------------------------------------------------------------------------
// Filtering
// ---------------------------------------------------------------------------------------------------------

/// Which receipts a report looks at: one business, a `[start, end)` unix interval, optionally one store and
/// one employee.
#[derive(Debug, Clone, Copy)]
pub struct Filter {
    pub business_id: i64,
    pub start: i64,
    pub end: i64,
    pub store: Option<i64>,
    pub employee: Option<i64>,
}

fn filter(ctx: &Ctx, q: &RangeQuery) -> (Filter, Range) {
    let range = Range::from_query(q, ctx.tz());
    let f = Filter {
        business_id: ctx.business_id,
        start: range.start,
        end: range.end,
        store: q.store_id(),
        employee: q.employee_id(),
    };
    (f, range)
}

/// Receipts `r` matching the filter, cancelled ones included. Binds ?1..?5 (see `bind_filter!`); queries using
/// it number any extra parameters from ?6.
const IN_RANGE: &str = "r.business_id = ?1 AND r.created_at >= ?2 AND r.created_at < ?3 \
    AND (?4 IS NULL OR r.store_id = ?4) AND (?5 IS NULL OR r.employee_id = ?5)";
/// Same as `IN_RANGE` without cancelled receipts: the base of every report.
const ACTIVE: &str = "r.business_id = ?1 AND r.cancelled = 0 AND r.created_at >= ?2 AND r.created_at < ?3 \
    AND (?4 IS NULL OR r.store_id = ?4) AND (?5 IS NULL OR r.employee_id = ?5)";

macro_rules! bind_filter {
    ($q:expr, $f:expr) => {
        $q.bind($f.business_id).bind($f.start).bind($f.end).bind($f.store).bind($f.employee)
    };
}

// ---------------------------------------------------------------------------------------------------------
// Receipt-level totals (sales summary, employees, shifts)
// ---------------------------------------------------------------------------------------------------------

/// Receipt-level money totals. Refunds are already subtracted where the definition says so.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, sqlx::FromRow)]
pub struct Totals {
    /// Σ sale gross
    pub gross: i64,
    /// Σ refund gross
    pub refunds: i64,
    /// Σ sale discount − Σ refund discount
    pub discounts: i64,
    /// Σ sale cost − Σ refund cost
    pub cost: i64,
    /// Σ (tax_added + tax_included) of sales − the same of refunds
    pub taxes: i64,
    /// Number of sale receipts
    pub sales: i64,
    /// Number of refund receipts
    pub refund_count: i64,
}

const TOTALS_COLS: &str = "\
    COALESCE(SUM(CASE WHEN r.kind = 'sale' THEN r.gross ELSE 0 END), 0) AS gross, \
    COALESCE(SUM(CASE WHEN r.kind = 'refund' THEN r.gross ELSE 0 END), 0) AS refunds, \
    COALESCE(SUM(CASE WHEN r.kind = 'refund' THEN -r.discount ELSE r.discount END), 0) AS discounts, \
    COALESCE(SUM(CASE WHEN r.kind = 'refund' THEN -r.cost ELSE r.cost END), 0) AS cost, \
    COALESCE(SUM(CASE WHEN r.kind = 'refund' THEN -(r.tax_added + r.tax_included) ELSE r.tax_added + r.tax_included END), 0) AS taxes, \
    COALESCE(SUM(r.kind = 'sale'), 0) AS sales, \
    COALESCE(SUM(r.kind = 'refund'), 0) AS refund_count";

impl Totals {
    /// Net sales = gross − refunds − discounts
    pub fn net(&self) -> i64 {
        self.gross - self.refunds - self.discounts
    }
    /// Gross profit = net sales − cost of goods
    pub fn profit(&self) -> i64 {
        self.net() - self.cost
    }
    pub fn add(&mut self, o: &Totals) {
        self.gross += o.gross;
        self.refunds += o.refunds;
        self.discounts += o.discounts;
        self.cost += o.cost;
        self.taxes += o.taxes;
        self.sales += o.sales;
        self.refund_count += o.refund_count;
    }
}

/// Totals over the whole filter.
pub async fn totals(db: &SqlitePool, f: &Filter) -> anyhow::Result<Totals> {
    let sql = format!("SELECT {TOTALS_COLS} FROM receipts r WHERE {ACTIVE}");
    Ok(bind_filter!(sqlx::query_as::<_, Totals>(&sql), f).fetch_one(db).await?)
}

/// Totals per local day (in the business's UTC offset), days without receipts left out.
pub async fn totals_by_day(db: &SqlitePool, f: &Filter, tz_min: i64) -> anyhow::Result<Vec<(NaiveDate, Totals)>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        day: String,
        #[sqlx(flatten)]
        t: Totals,
    }
    let sql = format!(
        "SELECT date(r.created_at + ?6, 'unixepoch') AS day, {TOTALS_COLS} FROM receipts r WHERE {ACTIVE} \
         GROUP BY day ORDER BY day"
    );
    let rows: Vec<Row> = bind_filter!(sqlx::query_as::<_, Row>(&sql), f).bind(tz_min * 60).fetch_all(db).await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| NaiveDate::parse_from_str(&r.day, "%Y-%m-%d").ok().map(|d| (d, r.t)))
        .collect())
}

/// One bar / table row of the sales summary.
#[derive(Debug, Clone)]
pub struct Bucket {
    pub start: NaiveDate,
    pub label: String,
    pub t: Totals,
}

/// Every `period` bucket (day | week | month) touching the range, oldest first, empty ones included, with the
/// day totals added in.
pub fn buckets(from: NaiveDate, to: NaiveDate, period: &str, days: &[(NaiveDate, Totals)]) -> Vec<Bucket> {
    let mut out: Vec<Bucket> = Vec::new();
    let mut index: HashMap<NaiveDate, usize> = HashMap::new();
    let mut d = from;
    while d <= to {
        let s = timeutil::bucket_start(d, period);
        if !index.contains_key(&s) {
            index.insert(s, out.len());
            out.push(Bucket { start: s, label: timeutil::bucket_label(s, period), t: Totals::default() });
        }
        d += Duration::days(1);
    }
    for (day, t) in days {
        if let Some(i) = index.get(&timeutil::bucket_start(*day, period)) {
            out[*i].t.add(t);
        }
    }
    out
}

/// Per-employee totals, best net sales first.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct EmployeeRow {
    pub name: Option<String>,
    #[sqlx(flatten)]
    pub t: Totals,
}

pub async fn by_employee(db: &SqlitePool, f: &Filter) -> anyhow::Result<Vec<EmployeeRow>> {
    let sql = format!(
        "SELECT MAX(e.name) AS name, {TOTALS_COLS} FROM receipts r LEFT JOIN employees e ON e.id = r.employee_id \
         WHERE {ACTIVE} GROUP BY r.employee_id"
    );
    let mut rows: Vec<EmployeeRow> = bind_filter!(sqlx::query_as::<_, EmployeeRow>(&sql), f).fetch_all(db).await?;
    rows.sort_by(|a, b| b.t.net().cmp(&a.t.net()).then_with(|| a.name.cmp(&b.name)));
    Ok(rows)
}

// ---------------------------------------------------------------------------------------------------------
// Line-level aggregation (items, categories)
// ---------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct LineAgg {
    pub name: String,
    pub variant: String,
    pub category: Option<String>,
    /// Quantity on sale receipts
    pub sold: f64,
    /// Quantity on refund receipts
    pub refunded: f64,
    /// Σ sale line net − Σ refund line net
    pub net: i64,
    /// Σ sale line cost − Σ refund line cost
    pub cost: i64,
}

impl LineAgg {
    pub fn profit(&self) -> i64 {
        self.net - self.cost
    }
    fn label(&self) -> String {
        if self.variant.is_empty() {
            self.name.clone()
        } else {
            format!("{} ({})", self.name, self.variant)
        }
    }
}

const LINE_COLS: &str = "\
    TOTAL(CASE WHEN r.kind = 'sale' THEN l.quantity ELSE 0 END) AS sold, \
    TOTAL(CASE WHEN r.kind = 'refund' THEN l.quantity ELSE 0 END) AS refunded, \
    SUM(CASE WHEN r.kind = 'refund' THEN -l.net ELSE l.net END) AS net, \
    SUM(CASE WHEN r.kind = 'refund' THEN -l.cost ELSE l.cost END) AS cost";

/// Per item + variant, best net sales first.
pub async fn by_item(db: &SqlitePool, f: &Filter) -> anyhow::Result<Vec<LineAgg>> {
    let sql = format!(
        "SELECT MAX(l.name) AS name, MAX(l.variant_name) AS variant, MAX(c.name) AS category, {LINE_COLS} \
         FROM receipt_lines l JOIN receipts r ON r.id = l.receipt_id \
         LEFT JOIN categories c ON c.id = l.category_id AND c.business_id = r.business_id \
         WHERE {ACTIVE} GROUP BY l.item_id, l.variant_id ORDER BY net DESC, name, variant"
    );
    Ok(bind_filter!(sqlx::query_as::<_, LineAgg>(&sql), f).fetch_all(db).await?)
}

/// Per category (lines without a category, or whose category was deleted, go to "No category").
pub async fn by_category(db: &SqlitePool, f: &Filter) -> anyhow::Result<Vec<LineAgg>> {
    let sql = format!(
        "SELECT COALESCE(MAX(c.name), 'No category') AS name, '' AS variant, NULL AS category, {LINE_COLS} \
         FROM receipt_lines l JOIN receipts r ON r.id = l.receipt_id \
         LEFT JOIN categories c ON c.id = l.category_id AND c.business_id = r.business_id \
         WHERE {ACTIVE} GROUP BY c.id ORDER BY net DESC, name"
    );
    Ok(bind_filter!(sqlx::query_as::<_, LineAgg>(&sql), f).fetch_all(db).await?)
}

// ---------------------------------------------------------------------------------------------------------
// Payments, modifiers, discounts, taxes
// ---------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PaymentRow {
    pub name: String,
    pub pay_n: i64,
    pub pay_amount: i64,
    pub refund_n: i64,
    pub refund_amount: i64,
}

impl PaymentRow {
    pub fn net(&self) -> i64 {
        self.pay_amount - self.refund_amount
    }
}

/// Payment totals per payment type for receipts `r` matching `where_`.
fn payments_sql(where_: &str) -> String {
    format!(
        "SELECT COALESCE(MAX(pt.name), MAX(p.name)) AS name, \
           COALESCE(SUM(r.kind = 'sale'), 0) AS pay_n, \
           COALESCE(SUM(CASE WHEN r.kind = 'sale' THEN p.amount ELSE 0 END), 0) AS pay_amount, \
           COALESCE(SUM(r.kind = 'refund'), 0) AS refund_n, \
           COALESCE(SUM(CASE WHEN r.kind = 'refund' THEN p.amount ELSE 0 END), 0) AS refund_amount \
         FROM receipt_payments p JOIN receipts r ON r.id = p.receipt_id \
         LEFT JOIN payment_types pt ON pt.id = p.payment_type_id AND pt.business_id = r.business_id \
         WHERE {where_} GROUP BY p.payment_type_id ORDER BY pay_amount - refund_amount DESC, name"
    )
}

pub async fn by_payment_type(db: &SqlitePool, f: &Filter) -> anyhow::Result<Vec<PaymentRow>> {
    let sql = payments_sql(ACTIVE);
    Ok(bind_filter!(sqlx::query_as::<_, PaymentRow>(&sql), f).fetch_all(db).await?)
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ModifierRow {
    pub modifier: Option<String>,
    pub opt: String,
    /// Number of sale lines carrying the option
    pub qty: i64,
    pub gross: i64,
    pub refunds: i64,
}

impl ModifierRow {
    pub fn net(&self) -> i64 {
        self.gross - self.refunds
    }
}

pub async fn by_modifier(db: &SqlitePool, f: &Filter) -> anyhow::Result<Vec<ModifierRow>> {
    let sql = format!(
        "SELECT MAX(md.name) AS modifier, MAX(m.name) AS opt, \
           COALESCE(SUM(r.kind = 'sale'), 0) AS qty, \
           COALESCE(SUM(CASE WHEN r.kind = 'sale' THEN m.amount ELSE 0 END), 0) AS gross, \
           COALESCE(SUM(CASE WHEN r.kind = 'refund' THEN m.amount ELSE 0 END), 0) AS refunds \
         FROM receipt_line_modifiers m JOIN receipts r ON r.id = m.receipt_id \
         LEFT JOIN modifiers md ON md.id = m.modifier_id AND md.business_id = r.business_id \
         WHERE {ACTIVE} GROUP BY m.modifier_id, m.option_id, CASE WHEN m.option_id IS NULL THEN m.name END \
         ORDER BY gross - refunds DESC, modifier, opt"
    );
    Ok(bind_filter!(sqlx::query_as::<_, ModifierRow>(&sql), f).fetch_all(db).await?)
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DiscountRow {
    pub name: String,
    /// Number of sale receipts it was applied to
    pub applied: i64,
    /// Σ on sales − Σ on refunds
    pub amount: i64,
}

pub async fn by_discount(db: &SqlitePool, f: &Filter) -> anyhow::Result<Vec<DiscountRow>> {
    let sql = format!(
        "SELECT d.name, COALESCE(SUM(r.kind = 'sale'), 0) AS applied, \
           SUM(CASE WHEN r.kind = 'refund' THEN -d.amount ELSE d.amount END) AS amount \
         FROM receipt_discounts d JOIN receipts r ON r.id = d.receipt_id \
         WHERE {ACTIVE} GROUP BY d.name ORDER BY amount DESC, d.name"
    );
    Ok(bind_filter!(sqlx::query_as::<_, DiscountRow>(&sql), f).fetch_all(db).await?)
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TaxRow {
    pub name: String,
    pub rate: f64,
    pub kind: String,
    /// Σ taxable base on sales − on refunds
    pub taxable: i64,
    pub amount: i64,
}

pub async fn by_tax(db: &SqlitePool, f: &Filter) -> anyhow::Result<Vec<TaxRow>> {
    let sql = format!(
        "SELECT t.name, t.rate, MAX(t.kind) AS kind, \
           SUM(CASE WHEN r.kind = 'refund' THEN -t.taxable ELSE t.taxable END) AS taxable, \
           SUM(CASE WHEN r.kind = 'refund' THEN -t.amount ELSE t.amount END) AS amount \
         FROM receipt_taxes t JOIN receipts r ON r.id = t.receipt_id \
         WHERE {ACTIVE} GROUP BY t.tax_id, t.name, t.rate ORDER BY t.name, t.rate"
    );
    Ok(bind_filter!(sqlx::query_as::<_, TaxRow>(&sql), f).fetch_all(db).await?)
}

/// Net sales of lines that carried tax (sales − refunds).
pub async fn taxable_sales(db: &SqlitePool, f: &Filter) -> anyhow::Result<i64> {
    let sql = format!(
        "SELECT COALESCE(SUM(CASE WHEN l.tax = 0 THEN 0 WHEN r.kind = 'refund' THEN -l.net ELSE l.net END), 0) \
         FROM receipt_lines l JOIN receipts r ON r.id = l.receipt_id WHERE {ACTIVE}"
    );
    Ok(bind_filter!(sqlx::query_scalar::<_, i64>(&sql), f).fetch_one(db).await?)
}

// ---------------------------------------------------------------------------------------------------------
// Receipts
// ---------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ReceiptListRow {
    pub id: i64,
    pub number: String,
    pub kind: String,
    pub created_at: i64,
    pub total: i64,
    pub cancelled: bool,
    pub store: Option<String>,
    pub employee: Option<String>,
    pub customer: Option<String>,
}

/// Receipts in the filter (cancelled ones too), newest first, optionally only numbers containing `search`.
/// `limit` -1 means all.
pub async fn receipt_list(
    db: &SqlitePool,
    f: &Filter,
    search: &str,
    limit: i64,
    offset: i64,
) -> anyhow::Result<Vec<ReceiptListRow>> {
    let sql = format!(
        "SELECT r.id, r.number, r.kind, r.created_at, r.total, r.cancelled, s.name AS store, e.name AS employee, \
           c.name AS customer \
         FROM receipts r LEFT JOIN stores s ON s.id = r.store_id LEFT JOIN employees e ON e.id = r.employee_id \
         LEFT JOIN customers c ON c.id = r.customer_id \
         WHERE {IN_RANGE} AND (?6 = '' OR instr(r.number, ?6) > 0) \
         ORDER BY r.created_at DESC, r.id DESC LIMIT ?7 OFFSET ?8"
    );
    Ok(bind_filter!(sqlx::query_as::<_, ReceiptListRow>(&sql), f)
        .bind(search)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?)
}

/// (all, sales, refunds) counts of the non-cancelled receipts in the filter.
pub async fn receipt_counts(db: &SqlitePool, f: &Filter) -> anyhow::Result<(i64, i64, i64)> {
    let sql = format!(
        "SELECT COUNT(*), COALESCE(SUM(r.kind = 'sale'), 0), COALESCE(SUM(r.kind = 'refund'), 0) \
         FROM receipts r WHERE {ACTIVE}"
    );
    Ok(bind_filter!(sqlx::query_as::<_, (i64, i64, i64)>(&sql), f).fetch_one(db).await?)
}

// ---------------------------------------------------------------------------------------------------------
// Shifts
// ---------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ShiftRow {
    pub id: i64,
    pub store: Option<String>,
    pub device: Option<String>,
    pub opened_at: i64,
    pub opened_by: Option<String>,
    pub closed_at: Option<i64>,
    pub closed_by: Option<String>,
    pub starting_cash: i64,
    pub actual_cash: Option<i64>,
    pub cash_payments: i64,
    pub cash_refunds: i64,
    pub paid_in: i64,
    pub paid_out: i64,
}

impl ShiftRow {
    /// start + cash payments − cash refunds + paid in − paid out
    pub fn expected(&self) -> i64 {
        self.starting_cash + self.cash_payments - self.cash_refunds + self.paid_in - self.paid_out
    }
    /// actual − expected (closed shifts only)
    pub fn difference(&self) -> Option<i64> {
        self.actual_cash.map(|a| a - self.expected())
    }
}

const SHIFT_SELECT: &str = "SELECT sh.id, s.name AS store, d.name AS device, sh.opened_at, eo.name AS opened_by, \
      sh.closed_at, ec.name AS closed_by, sh.starting_cash, sh.actual_cash, \
      COALESCE((SELECT SUM(p.amount) FROM receipt_payments p JOIN receipts r ON r.id = p.receipt_id \
        WHERE r.shift_id = sh.id AND r.business_id = sh.business_id AND r.cancelled = 0 AND r.kind = 'sale' \
          AND p.method = 'cash'), 0) AS cash_payments, \
      COALESCE((SELECT SUM(p.amount) FROM receipt_payments p JOIN receipts r ON r.id = p.receipt_id \
        WHERE r.shift_id = sh.id AND r.business_id = sh.business_id AND r.cancelled = 0 AND r.kind = 'refund' \
          AND p.method = 'cash'), 0) AS cash_refunds, \
      COALESCE((SELECT SUM(m.amount) FROM shift_cash_moves m WHERE m.shift_id = sh.id AND m.kind = 'pay_in'), 0) AS paid_in, \
      COALESCE((SELECT SUM(m.amount) FROM shift_cash_moves m WHERE m.shift_id = sh.id AND m.kind = 'pay_out'), 0) AS paid_out \
    FROM shifts sh LEFT JOIN stores s ON s.id = sh.store_id LEFT JOIN pos_devices d ON d.id = sh.device_id \
    LEFT JOIN employees eo ON eo.id = sh.opened_by LEFT JOIN employees ec ON ec.id = sh.closed_by";

/// Shifts overlapping the filter's interval (still-open shifts count as running until now), newest first.
/// The employee filter matches shifts opened or closed by that employee. `limit` -1 means all.
pub async fn shift_list(db: &SqlitePool, f: &Filter, limit: i64, offset: i64) -> anyhow::Result<Vec<ShiftRow>> {
    let sql = format!(
        "{SHIFT_SELECT} WHERE sh.business_id = ?1 AND sh.opened_at < ?3 AND (sh.closed_at IS NULL OR sh.closed_at >= ?2) \
           AND (?4 IS NULL OR sh.store_id = ?4) AND (?5 IS NULL OR sh.opened_by = ?5 OR sh.closed_by = ?5) \
         ORDER BY sh.opened_at DESC, sh.id DESC LIMIT ?6 OFFSET ?7"
    );
    Ok(bind_filter!(sqlx::query_as::<_, ShiftRow>(&sql), f).bind(limit).bind(offset).fetch_all(db).await?)
}

pub async fn shift_get(db: &SqlitePool, business_id: i64, id: i64) -> anyhow::Result<Option<ShiftRow>> {
    let sql = format!("{SHIFT_SELECT} WHERE sh.id = ?1 AND sh.business_id = ?2");
    Ok(sqlx::query_as::<_, ShiftRow>(&sql).bind(id).bind(business_id).fetch_optional(db).await?)
}

/// Sales totals of the shift's non-cancelled receipts.
pub async fn shift_totals(db: &SqlitePool, business_id: i64, shift_id: i64) -> anyhow::Result<Totals> {
    let sql = format!("SELECT {TOTALS_COLS} FROM receipts r WHERE r.business_id = ?1 AND r.shift_id = ?2 AND r.cancelled = 0");
    Ok(sqlx::query_as::<_, Totals>(&sql).bind(business_id).bind(shift_id).fetch_one(db).await?)
}

pub async fn shift_payments(db: &SqlitePool, business_id: i64, shift_id: i64) -> anyhow::Result<Vec<PaymentRow>> {
    let sql = payments_sql("r.business_id = ?1 AND r.shift_id = ?2 AND r.cancelled = 0");
    Ok(sqlx::query_as::<_, PaymentRow>(&sql).bind(business_id).bind(shift_id).fetch_all(db).await?)
}

// ---------------------------------------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------------------------------------

/// A report page and its CSV twin: `handler(ctx, state, query, as_csv)`.
macro_rules! report {
    ($r:expr, $path:literal, $h:ident) => {
        $r.route($path, get(|c: Ctx, s: State<AppState>, q: Query<RangeQuery>| $h(c, s, q, false))).route(
            concat!($path, ".csv"),
            get(|c: Ctx, s: State<AppState>, q: Query<RangeQuery>| $h(c, s, q, true)),
        )
    };
}

pub fn router() -> Router<AppState> {
    let r = Router::new().route("/reports", get(index));
    let r = report!(r, "/reports/sales", sales_summary);
    let r = report!(r, "/reports/items", items_report);
    let r = report!(r, "/reports/categories", categories_report);
    let r = report!(r, "/reports/employees", employees_report);
    let r = report!(r, "/reports/payments", payments_report);
    let r = report!(r, "/reports/receipts", receipts_report);
    let r = report!(r, "/reports/modifiers", modifiers_report);
    let r = report!(r, "/reports/discounts", discounts_report);
    let r = report!(r, "/reports/taxes", taxes_report);
    let r = report!(r, "/reports/shifts", shifts_report);
    r.route("/reports/receipts/{id}", get(receipt_detail))
        .route("/reports/receipts/{id}/cancel", post(receipt_cancel))
        .route("/reports/shifts/{id}", get(shift_detail))
}

async fn index(ctx: Ctx) -> AppResult<Redirect> {
    ctx.require("reports")?;
    Ok(Redirect::to("/reports/sales"))
}

// ---------- small view helpers ----------

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn csv_out(name: &str, range: Option<&Range>, rows: &[Vec<String>]) -> Response {
    let body: String = rows.iter().map(|r| csv::row(r)).collect();
    let file = match range {
        Some(r) => format!("{name}-{}-{}.csv", r.from_str(), r.to_str()),
        None => format!("{name}.csv"),
    };
    csv::download(&file, body)
}

fn kpis(items: &[(&str, String)]) -> Markup {
    html! {
        div.kpis {
            @for (label, value) in items {
                div.kpi { div.label { (label) } div.value { (value) } }
            }
        }
    }
}

/// profit / net as a percentage; None when there are no net sales.
pub fn margin(profit: i64, net: i64) -> Option<f64> {
    (net != 0).then(|| profit as f64 * 100.0 / net as f64)
}

fn fmt_margin(m: Option<f64>) -> String {
    m.map(|v| format!("{}%", money::fmt_pct(v))).unwrap_or_else(|| "—".into())
}

fn csv_margin(m: Option<f64>) -> String {
    m.map(money::fmt_pct).unwrap_or_default()
}

fn or_dash(s: &Option<String>) -> String {
    s.clone().unwrap_or_else(|| "—".into())
}

/// Store/employee lists for the filter bar.
async fn filter_lists(st: &AppState, business_id: i64) -> AppResult<(Vec<(i64, String)>, Vec<(i64, String)>)> {
    Ok((db::stores(&st.db, business_id).await?, db::employees(&st.db, business_id).await?))
}

/// Filter bar, then a toolbar with the range and an "Export CSV" link.
fn head(
    path: &str,
    q: &RangeQuery,
    range: &Range,
    stores: &[(i64, String)],
    emps: Option<&[(i64, String)]>,
    with_period: bool,
) -> Markup {
    let csv_href = format!("{path}.csv{}", ui::range_qs(q, range));
    html! {
        (ui::range_filter(path, q, range, stores, emps, with_period))
        div.toolbar {
            span.muted { (range.from.format("%d %b %Y").to_string()) " – " (range.to.format("%d %b %Y").to_string()) }
            span.spacer {}
            a.btn href=(csv_href) { "Export CSV" }
        }
    }
}

// ---------- 1. Sales summary ----------

fn summary_cells(ctx: &Ctx, label: String, t: &Totals) -> Vec<String> {
    vec![
        label,
        ctx.amount(t.gross),
        ctx.amount(t.refunds),
        ctx.amount(t.discounts),
        ctx.amount(t.net()),
        ctx.amount(t.cost),
        ctx.amount(t.profit()),
        csv_margin(margin(t.profit(), t.net())),
        ctx.amount(t.taxes),
    ]
}

fn summary_tds(ctx: &Ctx, t: &Totals) -> Markup {
    html! {
        td.num { (ctx.money(t.gross)) }
        td.num { (ctx.money(t.refunds)) }
        td.num { (ctx.money(t.discounts)) }
        td.num { (ctx.money(t.net())) }
        td.num { (ctx.money(t.cost)) }
        td.num { (ctx.money(t.profit())) }
        td.num { (fmt_margin(margin(t.profit(), t.net()))) }
        td.num { (ctx.money(t.taxes)) }
    }
}

async fn sales_summary(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>, as_csv: bool) -> AppResult<Response> {
    ctx.require("reports")?;
    let (f, range) = filter(&ctx, &q);
    let period = q.period();
    let days = totals_by_day(&st.db, &f, ctx.tz()).await?;
    let bs = buckets(range.from, range.to, period, &days);
    let mut total = Totals::default();
    for b in &bs {
        total.add(&b.t);
    }
    if as_csv {
        let mut rows = vec![strs(&[
            "Period start", "Gross sales", "Refunds", "Discounts", "Net sales", "Cost of goods", "Gross profit", "Margin %", "Taxes",
        ])];
        for b in &bs {
            rows.push(summary_cells(&ctx, b.start.format("%Y-%m-%d").to_string(), &b.t));
        }
        rows.push(summary_cells(&ctx, "Total".into(), &total));
        return Ok(csv_out("sales-summary", Some(&range), &rows));
    }
    let (stores, emps) = filter_lists(&st, ctx.business_id).await?;
    let max = bs.iter().map(|b| b.t.net()).max().unwrap_or(0).max(1);
    let body = html! {
        (head("/reports/sales", &q, &range, &stores, Some(&emps), true))
        (kpis(&[
            ("Gross sales", ctx.money(total.gross)),
            ("Refunds", ctx.money(total.refunds)),
            ("Discounts", ctx.money(total.discounts)),
            ("Net sales", ctx.money(total.net())),
            ("Gross profit", ctx.money(total.profit())),
        ]))
        div.card {
            h2 { "Net sales by " (period) }
            div.bars {
                @for b in &bs {
                    @let pct = (b.t.net().max(0) as f64) * 100.0 / max as f64;
                    div.bar style=(format!("height:{pct:.1}%")) title=(format!("{}: {}", b.label, ctx.money(b.t.net()))) {}
                }
            }
            div.bars-labels {
                @for b in &bs { span title=(b.label) { (b.label) } }
            }
        }
        div.table-wrap {
            table.data {
                thead { tr {
                    th { "Period" } th.num { "Gross sales" } th.num { "Refunds" } th.num { "Discounts" } th.num { "Net sales" }
                    th.num { "Cost of goods" } th.num { "Gross profit" } th.num { "Margin" } th.num { "Taxes" }
                } }
                tbody {
                    @for b in &bs { tr { td { (b.label) } (summary_tds(&ctx, &b.t)) } }
                }
                tfoot { tr { td { "Total" } (summary_tds(&ctx, &total)) } }
            }
        }
    };
    Ok(ui::page(&ctx, "Sales summary", "/reports/sales", body).into_response())
}

// ---------- 2 & 3. Sales by item / category ----------

fn line_table(ctx: &Ctx, first: &str, rows: &[LineAgg], with_category: bool) -> Markup {
    let mut total = LineAgg { name: String::new(), variant: String::new(), category: None, sold: 0.0, refunded: 0.0, net: 0, cost: 0 };
    for r in rows {
        total.sold += r.sold;
        total.refunded += r.refunded;
        total.net += r.net;
        total.cost += r.cost;
    }
    html! {
        div.table-wrap {
            table.data {
                thead { tr {
                    th { (first) }
                    @if with_category { th { "Category" } }
                    th.num { "Items sold" } th.num { "Items refunded" } th.num { "Net sales" } th.num { "Cost of goods" } th.num { "Gross profit" }
                } }
                tbody {
                    @for r in rows {
                        tr {
                            td { (r.label()) }
                            @if with_category { td { (r.category.clone().unwrap_or_else(|| "No category".into())) } }
                            td.num { (money::fmt_qty(r.sold)) }
                            td.num { (money::fmt_qty(r.refunded)) }
                            td.num { (ctx.money(r.net)) }
                            td.num { (ctx.money(r.cost)) }
                            td.num { (ctx.money(r.profit())) }
                        }
                    }
                }
                tfoot { tr {
                    td { "Total" }
                    @if with_category { td {} }
                    td.num { (money::fmt_qty(total.sold)) }
                    td.num { (money::fmt_qty(total.refunded)) }
                    td.num { (ctx.money(total.net)) }
                    td.num { (ctx.money(total.cost)) }
                    td.num { (ctx.money(total.profit())) }
                } }
            }
        }
    }
}

fn line_csv(ctx: &Ctx, rows: &[LineAgg], with_category: bool) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut header = if with_category { strs(&["Item", "Variant", "Category"]) } else { strs(&["Category"]) };
    header.extend(strs(&["Items sold", "Items refunded", "Net sales", "Cost of goods", "Gross profit"]));
    out.push(header);
    for r in rows {
        let mut row =
            if with_category { vec![r.name.clone(), r.variant.clone(), r.category.clone().unwrap_or_default()] } else { vec![r.name.clone()] };
        row.extend([
            money::fmt_qty(r.sold),
            money::fmt_qty(r.refunded),
            ctx.amount(r.net),
            ctx.amount(r.cost),
            ctx.amount(r.profit()),
        ]);
        out.push(row);
    }
    out
}

async fn items_report(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>, as_csv: bool) -> AppResult<Response> {
    ctx.require("reports")?;
    let (f, range) = filter(&ctx, &q);
    let rows = by_item(&st.db, &f).await?;
    if as_csv {
        return Ok(csv_out("sales-by-item", Some(&range), &line_csv(&ctx, &rows, true)));
    }
    let (stores, emps) = filter_lists(&st, ctx.business_id).await?;
    let net_total: i64 = rows.iter().map(|r| r.net).sum();
    let top: Vec<&LineAgg> = rows.iter().filter(|r| r.net > 0).take(5).collect();
    let body = html! {
        (head("/reports/items", &q, &range, &stores, Some(&emps), false))
        @if rows.is_empty() {
            (ui::empty("No items were sold in this period.", None))
        } @else {
            (kpis(&[
                ("Items sold", money::fmt_qty(rows.iter().map(|r| r.sold).sum())),
                ("Net sales", ctx.money(net_total)),
                ("Gross profit", ctx.money(rows.iter().map(|r| r.profit()).sum())),
            ]))
            @if !top.is_empty() {
                div.card {
                    h2 { "Top 5 items" }
                    table.data {
                        thead { tr { th { "#" } th { "Item" } th.num { "Net sales" } th.num { "Share" } } }
                        tbody {
                            @for (i, r) in top.iter().enumerate() {
                                tr {
                                    td { (i + 1) }
                                    td { (r.label()) }
                                    td.num { (ctx.money(r.net)) }
                                    td.num { (fmt_margin(margin(r.net, net_total))) }
                                }
                            }
                        }
                    }
                }
            }
            (line_table(&ctx, "Item", &rows, true))
        }
    };
    Ok(ui::page(&ctx, "Sales by item", "/reports/items", body).into_response())
}

async fn categories_report(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>, as_csv: bool) -> AppResult<Response> {
    ctx.require("reports")?;
    let (f, range) = filter(&ctx, &q);
    let rows = by_category(&st.db, &f).await?;
    if as_csv {
        return Ok(csv_out("sales-by-category", Some(&range), &line_csv(&ctx, &rows, false)));
    }
    let (stores, emps) = filter_lists(&st, ctx.business_id).await?;
    let body = html! {
        (head("/reports/categories", &q, &range, &stores, Some(&emps), false))
        @if rows.is_empty() {
            (ui::empty("No items were sold in this period.", None))
        } @else {
            (line_table(&ctx, "Category", &rows, false))
        }
    };
    Ok(ui::page(&ctx, "Sales by category", "/reports/categories", body).into_response())
}

// ---------- 4. Sales by employee ----------

fn average_sale(t: &Totals) -> i64 {
    if t.sales > 0 {
        money::round(t.net() as f64 / t.sales as f64)
    } else {
        0
    }
}

async fn employees_report(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>, as_csv: bool) -> AppResult<Response> {
    ctx.require("reports")?;
    let (f, range) = filter(&ctx, &q);
    let rows = by_employee(&st.db, &f).await?;
    let mut total = Totals::default();
    for r in &rows {
        total.add(&r.t);
    }
    let cells = |name: String, t: &Totals| {
        vec![
            name,
            ctx.amount(t.gross),
            ctx.amount(t.refunds),
            ctx.amount(t.discounts),
            ctx.amount(t.net()),
            t.sales.to_string(),
            ctx.amount(average_sale(t)),
        ]
    };
    if as_csv {
        let mut out = vec![strs(&["Employee", "Gross sales", "Refunds", "Discounts", "Net sales", "Receipts", "Average sale"])];
        for r in &rows {
            out.push(cells(or_dash(&r.name), &r.t));
        }
        out.push(cells("Total".into(), &total));
        return Ok(csv_out("sales-by-employee", Some(&range), &out));
    }
    let (stores, emps) = filter_lists(&st, ctx.business_id).await?;
    let tds = |t: &Totals| {
        html! {
            td.num { (ctx.money(t.gross)) }
            td.num { (ctx.money(t.refunds)) }
            td.num { (ctx.money(t.discounts)) }
            td.num { (ctx.money(t.net())) }
            td.num { (t.sales) }
            td.num { (ctx.money(average_sale(t))) }
        }
    };
    let body = html! {
        (head("/reports/employees", &q, &range, &stores, Some(&emps), false))
        @if rows.is_empty() {
            (ui::empty("No sales in this period.", None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { "Employee" } th.num { "Gross sales" } th.num { "Refunds" } th.num { "Discounts" }
                        th.num { "Net sales" } th.num { "Receipts" } th.num { "Average sale" }
                    } }
                    tbody { @for r in &rows { tr { td { (or_dash(&r.name)) } (tds(&r.t)) } } }
                    tfoot { tr { td { "Total" } (tds(&total)) } }
                }
            }
        }
    };
    Ok(ui::page(&ctx, "Sales by employee", "/reports/employees", body).into_response())
}

// ---------- 5. Sales by payment type ----------

fn payment_total(rows: &[PaymentRow]) -> PaymentRow {
    let mut t = PaymentRow { name: "Total".into(), pay_n: 0, pay_amount: 0, refund_n: 0, refund_amount: 0 };
    for r in rows {
        t.pay_n += r.pay_n;
        t.pay_amount += r.pay_amount;
        t.refund_n += r.refund_n;
        t.refund_amount += r.refund_amount;
    }
    t
}

fn payment_table(ctx: &Ctx, rows: &[PaymentRow]) -> Markup {
    let total = payment_total(rows);
    let tds = |r: &PaymentRow| {
        html! {
            td.num { (r.pay_n) }
            td.num { (ctx.money(r.pay_amount)) }
            td.num { (r.refund_n) }
            td.num { (ctx.money(r.refund_amount)) }
            td.num { (ctx.money(r.net())) }
        }
    };
    html! {
        div.table-wrap {
            table.data {
                thead { tr {
                    th { "Payment type" } th.num { "Payment transactions" } th.num { "Payment amount" }
                    th.num { "Refund transactions" } th.num { "Refund amount" } th.num { "Net amount" }
                } }
                tbody { @for r in rows { tr { td { (r.name) } (tds(r)) } } }
                tfoot { tr { td { "Total" } (tds(&total)) } }
            }
        }
    }
}

async fn payments_report(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>, as_csv: bool) -> AppResult<Response> {
    ctx.require("reports")?;
    let (f, range) = filter(&ctx, &q);
    let rows = by_payment_type(&st.db, &f).await?;
    if as_csv {
        let mut out = vec![strs(&[
            "Payment type", "Payment transactions", "Payment amount", "Refund transactions", "Refund amount", "Net amount",
        ])];
        for r in rows.iter().chain(std::iter::once(&payment_total(&rows))) {
            out.push(vec![
                r.name.clone(),
                r.pay_n.to_string(),
                ctx.amount(r.pay_amount),
                r.refund_n.to_string(),
                ctx.amount(r.refund_amount),
                ctx.amount(r.net()),
            ]);
        }
        return Ok(csv_out("sales-by-payment-type", Some(&range), &out));
    }
    let (stores, emps) = filter_lists(&st, ctx.business_id).await?;
    let body = html! {
        (head("/reports/payments", &q, &range, &stores, Some(&emps), false))
        @if rows.is_empty() {
            (ui::empty("No payments in this period.", None))
        } @else {
            (payment_table(&ctx, &rows))
        }
    };
    Ok(ui::page(&ctx, "Sales by payment type", "/reports/payments", body).into_response())
}

// ---------- 6. Receipts ----------

fn kind_badge(kind: &str) -> Markup {
    html! {
        @if kind == "refund" { span.badge.warn { "Refund" } } @else { span.badge.ok { "Sale" } }
    }
}

async fn receipts_report(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>, as_csv: bool) -> AppResult<Response> {
    ctx.require("reports")?;
    let (f, range) = filter(&ctx, &q);
    if as_csv {
        let rows = receipt_list(&st.db, &f, q.search(), -1, 0).await?;
        let mut out = vec![strs(&["Receipt", "Date", "Store", "Employee", "Customer", "Type", "Total", "Status"])];
        for r in &rows {
            out.push(vec![
                r.number.clone(),
                ctx.dt(r.created_at),
                r.store.clone().unwrap_or_default(),
                r.employee.clone().unwrap_or_default(),
                r.customer.clone().unwrap_or_default(),
                if r.kind == "refund" { "Refund".into() } else { "Sale".into() },
                ctx.amount(r.total),
                if r.cancelled { "Cancelled".into() } else { String::new() },
            ]);
        }
        return Ok(csv_out("receipts", Some(&range), &out));
    }
    let page = q.page();
    let mut rows = receipt_list(&st.db, &f, q.search(), PAGE_SIZE + 1, page * PAGE_SIZE).await?;
    let has_more = rows.len() as i64 > PAGE_SIZE;
    rows.truncate(PAGE_SIZE as usize);
    let (all, sales_n, refunds_n) = receipt_counts(&st.db, &f).await?;
    let (stores, emps) = filter_lists(&st, ctx.business_id).await?;
    let base = format!("/reports/receipts{}", ui::range_qs(&q, &range));
    let csv_href = format!("/reports/receipts.csv{}", ui::range_qs(&q, &range));
    let body = html! {
        (ui::range_filter("/reports/receipts", &q, &range, &stores, Some(&emps), false))
        (kpis(&[("All receipts", all.to_string()), ("Sales", sales_n.to_string()), ("Refunds", refunds_n.to_string())]))
        div.toolbar {
            form.inline method="get" action="/reports/receipts" {
                input type="hidden" name="from" value=(range.from_str());
                input type="hidden" name="to" value=(range.to_str());
                @if let Some(s) = q.store_id() { input type="hidden" name="store" value=(s); }
                @if let Some(e) = q.employee_id() { input type="hidden" name="employee" value=(e); }
                input type="search" name="search" placeholder="Receipt number" value=(q.search());
                " "
                button.btn type="submit" { "Search" }
            }
            span.spacer {}
            a.btn href=(csv_href) { "Export CSV" }
        }
        @if rows.is_empty() {
            (ui::empty("No receipts match.", None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { "Receipt" } th { "Date" } th { "Store" } th { "Employee" } th { "Customer" } th { "Type" }
                        th.num { "Total" } th {}
                    } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { a href=(format!("/reports/receipts/{}", r.id)) { (r.number) } }
                                td { (ctx.dt(r.created_at)) }
                                td { (or_dash(&r.store)) }
                                td { (or_dash(&r.employee)) }
                                td { (or_dash(&r.customer)) }
                                td { (kind_badge(&r.kind)) }
                                td.num { (ctx.money(r.total)) }
                                td { @if r.cancelled { span.badge.danger { "Cancelled" } } }
                            }
                        }
                    }
                }
            }
        }
        (ui::pager(&base, page, has_more))
    };
    Ok(ui::page(&ctx, "Receipts", "/reports/receipts", body).into_response())
}

#[derive(sqlx::FromRow)]
struct ReceiptHead {
    id: i64,
    number: String,
    kind: String,
    refund_of: Option<i64>,
    orig_number: Option<String>,
    created_at: i64,
    gross: i64,
    discount: i64,
    net: i64,
    tax_added: i64,
    tax_included: i64,
    total: i64,
    points_earned: i64,
    points_redeemed: i64,
    note: String,
    cancelled: bool,
    shift_id: Option<i64>,
    store: Option<String>,
    device: Option<String>,
    employee: Option<String>,
    customer: Option<String>,
    dining: Option<String>,
}

#[derive(sqlx::FromRow)]
struct DetailLine {
    id: i64,
    name: String,
    variant_name: String,
    quantity: f64,
    unit_price: i64,
    gross: i64,
    discount: i64,
    net: i64,
    refunded_qty: f64,
    note: String,
}

fn field(label: &str, value: Markup) -> Markup {
    html! { div { div.muted { (label) } div { (value) } } }
}

async fn receipt_detail(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Response> {
    ctx.require("reports")?;
    let h: ReceiptHead = sqlx::query_as(
        "SELECT r.id, r.number, r.kind, r.refund_of, o.number AS orig_number, r.created_at, r.gross, r.discount, r.net, \
           r.tax_added, r.tax_included, r.total, r.points_earned, r.points_redeemed, r.note, r.cancelled, r.shift_id, \
           s.name AS store, d.name AS device, e.name AS employee, c.name AS customer, dn.name AS dining \
         FROM receipts r LEFT JOIN receipts o ON o.id = r.refund_of AND o.business_id = r.business_id \
         LEFT JOIN stores s ON s.id = r.store_id LEFT JOIN pos_devices d ON d.id = r.device_id \
         LEFT JOIN employees e ON e.id = r.employee_id LEFT JOIN customers c ON c.id = r.customer_id \
         LEFT JOIN dining_options dn ON dn.id = r.dining_option_id \
         WHERE r.id = ? AND r.business_id = ?",
    )
    .bind(id)
    .bind(ctx.business_id)
    .fetch_optional(&st.db)
    .await?
    .ok_or(AppError::NotFound)?;
    let lines: Vec<DetailLine> = sqlx::query_as(
        "SELECT id, name, variant_name, quantity, unit_price, gross, discount, net, refunded_qty, note \
         FROM receipt_lines WHERE receipt_id = ? ORDER BY id",
    )
    .bind(h.id)
    .fetch_all(&st.db)
    .await?;
    let mods: Vec<(i64, Option<String>, String, i64)> = sqlx::query_as(
        "SELECT m.line_id, md.name, m.name, m.amount FROM receipt_line_modifiers m \
         LEFT JOIN modifiers md ON md.id = m.modifier_id AND md.business_id = ? WHERE m.receipt_id = ? ORDER BY m.id",
    )
    .bind(ctx.business_id)
    .bind(h.id)
    .fetch_all(&st.db)
    .await?;
    let mut mods_by_line: BTreeMap<i64, Vec<(Option<String>, String, i64)>> = BTreeMap::new();
    for (lid, m, o, a) in mods {
        mods_by_line.entry(lid).or_default().push((m, o, a));
    }
    let discounts: Vec<(String, i64)> =
        sqlx::query_as("SELECT name, amount FROM receipt_discounts WHERE receipt_id = ? ORDER BY id").bind(h.id).fetch_all(&st.db).await?;
    let taxes: Vec<(String, f64, String, i64)> =
        sqlx::query_as("SELECT name, rate, kind, amount FROM receipt_taxes WHERE receipt_id = ? ORDER BY id")
            .bind(h.id)
            .fetch_all(&st.db)
            .await?;
    let payments: Vec<(String, i64)> =
        sqlx::query_as("SELECT name, amount FROM receipt_payments WHERE receipt_id = ? ORDER BY id").bind(h.id).fetch_all(&st.db).await?;
    let refunds: Vec<(i64, String, i64, i64, bool)> = sqlx::query_as(
        "SELECT id, number, created_at, total, cancelled FROM receipts WHERE refund_of = ? AND business_id = ? ORDER BY created_at, id",
    )
    .bind(h.id)
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;

    let is_refund = h.kind == "refund";
    let any_refunded = lines.iter().any(|l| l.refunded_qty > 0.0);
    let body = html! {
        div.toolbar {
            a.btn href="/reports/receipts" { "← Receipts" }
            (kind_badge(&h.kind))
            @if h.cancelled { span.badge.danger { "Cancelled" } }
            span.spacer {}
            @if !h.cancelled && ctx.can("receipts_cancel") {
                (ui::post_button(&format!("/reports/receipts/{}/cancel", h.id), "Cancel receipt", "danger",
                    Some("Cancel this receipt? Reports will ignore it, and stock and the customer's points and spend are put back.")))
            }
        }
        (kpis(&[
            (if is_refund { "Refunded" } else { "Total" }, ctx.money(h.total)),
            ("Net sales", ctx.money(h.net)),
            ("Taxes", ctx.money(h.tax_added + h.tax_included)),
            ("Points earned", h.points_earned.to_string()),
            ("Points redeemed", h.points_redeemed.to_string()),
        ]))
        div.card {
            h2 { "Details" }
            div.grid3 {
                (field("Date", html! { (ctx.dt(h.created_at)) }))
                (field("Store", html! { (or_dash(&h.store)) }))
                (field("POS device", html! { (or_dash(&h.device)) }))
                (field("Employee", html! { (or_dash(&h.employee)) }))
                (field("Customer", html! { (or_dash(&h.customer)) }))
                (field("Dining option", html! { (or_dash(&h.dining)) }))
                @if let Some(sid) = h.shift_id {
                    (field("Shift", html! { a href=(format!("/reports/shifts/{sid}")) { "View shift" } }))
                }
                @if let Some(oid) = h.refund_of {
                    (field("Refund of", html! {
                        a href=(format!("/reports/receipts/{oid}")) { "Receipt #" (h.orig_number.clone().unwrap_or_default()) }
                    }))
                }
                @if !refunds.is_empty() {
                    (field("Refunds", html! {
                        @for (rid, num, at, total, cancelled) in &refunds {
                            div {
                                a href=(format!("/reports/receipts/{rid}")) { "#" (num) }
                                " · " (ctx.dt(*at)) " · " (ctx.money(*total))
                                @if *cancelled { " " span.badge.danger { "Cancelled" } }
                            }
                        }
                    }))
                }
            }
            @if !h.note.is_empty() { p { span.muted { "Note: " } (h.note) } }
        }
        div.card {
            h2 { "Items" }
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { "Item" } th.num { "Qty" } th.num { "Price" } th.num { "Gross" } th.num { "Discount" } th.num { "Net" }
                        @if any_refunded { th.num { "Refunded" } }
                    } }
                    tbody {
                        @for l in &lines {
                            tr {
                                td {
                                    (l.name)
                                    @if !l.variant_name.is_empty() { " (" (l.variant_name) ")" }
                                    @if let Some(ms) = mods_by_line.get(&l.id) {
                                        @for (m, o, a) in ms {
                                            div.muted {
                                                "+ " @if let Some(m) = m { (m) ": " } (o)
                                                @if *a != 0 { " " (ctx.money(*a)) }
                                            }
                                        }
                                    }
                                    @if !l.note.is_empty() { div.muted { em { (l.note) } } }
                                }
                                td.num { (money::fmt_qty(l.quantity)) }
                                td.num { (ctx.money(l.unit_price)) }
                                td.num { (ctx.money(l.gross)) }
                                td.num { (ctx.money(l.discount)) }
                                td.num { (ctx.money(l.net)) }
                                @if any_refunded { td.num { (money::fmt_qty(l.refunded_qty)) } }
                            }
                        }
                    }
                }
            }
        }
        div.grid2 {
            div.card {
                h2 { "Totals" }
                table.data {
                    tbody {
                        tr { td { "Subtotal" } td.num { (ctx.money(h.gross)) } }
                        @for (name, amt) in &discounts { tr { td { (name) } td.num { "−" (ctx.money(*amt)) } } }
                        @if h.discount != 0 && discounts.len() != 1 { tr { td { "Discounts" } td.num { "−" (ctx.money(h.discount)) } } }
                        tr { td { "Net sales" } td.num { (ctx.money(h.net)) } }
                        @for (name, rate, kind, amt) in &taxes {
                            tr {
                                td { (name) " " (money::fmt_pct(*rate)) "%" @if kind == "included" { span.muted { " (included)" } } }
                                td.num { (ctx.money(*amt)) }
                            }
                        }
                    }
                    tfoot { tr { td { (if is_refund { "Refunded" } else { "Total" }) } td.num { (ctx.money(h.total)) } } }
                }
            }
            div.card {
                h2 { "Payments" }
                table.data {
                    tbody {
                        @for (name, amt) in &payments { tr { td { (name) } td.num { (ctx.money(*amt)) } } }
                        @if payments.is_empty() { tr { td.muted colspan="2" { "No payments recorded." } } }
                        tr { td { "Points earned" } td.num { (h.points_earned) } }
                        tr { td { "Points redeemed" } td.num { (h.points_redeemed) } }
                    }
                }
            }
        }
    };
    Ok(ui::page(&ctx, &format!("Receipt #{}", h.number), "/reports/receipts", body).into_response())
}

async fn receipt_cancel(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Response> {
    ctx.require("receipts_cancel")?;
    let found: Option<i64> = sqlx::query_scalar("SELECT id FROM receipts WHERE id = ? AND business_id = ?")
        .bind(id)
        .bind(ctx.business_id)
        .fetch_optional(&st.db)
        .await?;
    if found.is_none() {
        return Err(AppError::NotFound);
    }
    let mut tx = st.db.begin().await?;
    if let Err(e) = sales::cancel_receipt(&mut *tx, ctx.business_id, id, ctx.employee_id).await {
        return Err(match sales::rejection(&e) {
            Some(m) => bad(m),
            None => AppError::from(e),
        });
    }
    tx.commit().await?;
    Ok(Redirect::to(&format!("/reports/receipts/{id}")).into_response())
}

// ---------- 7. Sales by modifier ----------

async fn modifiers_report(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>, as_csv: bool) -> AppResult<Response> {
    ctx.require("reports")?;
    let (f, range) = filter(&ctx, &q);
    let rows = by_modifier(&st.db, &f).await?;
    let (qty, gross, refunds) =
        rows.iter().fold((0, 0, 0), |(q, g, r), m| (q + m.qty, g + m.gross, r + m.refunds));
    if as_csv {
        let mut out = vec![strs(&["Modifier", "Option", "Quantity sold", "Gross sales", "Refunds", "Net sales"])];
        for r in &rows {
            out.push(vec![
                r.modifier.clone().unwrap_or_default(),
                r.opt.clone(),
                r.qty.to_string(),
                ctx.amount(r.gross),
                ctx.amount(r.refunds),
                ctx.amount(r.net()),
            ]);
        }
        out.push(vec!["Total".into(), String::new(), qty.to_string(), ctx.amount(gross), ctx.amount(refunds), ctx.amount(gross - refunds)]);
        return Ok(csv_out("sales-by-modifier", Some(&range), &out));
    }
    let (stores, emps) = filter_lists(&st, ctx.business_id).await?;
    let body = html! {
        (head("/reports/modifiers", &q, &range, &stores, Some(&emps), false))
        @if rows.is_empty() {
            (ui::empty("No modifiers were sold in this period.", None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { "Modifier" } th { "Option" } th.num { "Quantity sold" } th.num { "Gross sales" } th.num { "Refunds" } th.num { "Net sales" }
                    } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { (or_dash(&r.modifier)) }
                                td { (r.opt) }
                                td.num { (r.qty) }
                                td.num { (ctx.money(r.gross)) }
                                td.num { (ctx.money(r.refunds)) }
                                td.num { (ctx.money(r.net())) }
                            }
                        }
                    }
                    tfoot { tr {
                        td { "Total" } td {}
                        td.num { (qty) } td.num { (ctx.money(gross)) } td.num { (ctx.money(refunds)) } td.num { (ctx.money(gross - refunds)) }
                    } }
                }
            }
        }
    };
    Ok(ui::page(&ctx, "Sales by modifier", "/reports/modifiers", body).into_response())
}

// ---------- 8. Discounts ----------

async fn discounts_report(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>, as_csv: bool) -> AppResult<Response> {
    ctx.require("reports")?;
    let (f, range) = filter(&ctx, &q);
    let rows = by_discount(&st.db, &f).await?;
    let applied: i64 = rows.iter().map(|r| r.applied).sum();
    let amount: i64 = rows.iter().map(|r| r.amount).sum();
    if as_csv {
        let mut out = vec![strs(&["Discount", "Applied", "Amount"])];
        for r in &rows {
            out.push(vec![r.name.clone(), r.applied.to_string(), ctx.amount(r.amount)]);
        }
        out.push(vec!["Total".into(), applied.to_string(), ctx.amount(amount)]);
        return Ok(csv_out("discounts", Some(&range), &out));
    }
    let (stores, emps) = filter_lists(&st, ctx.business_id).await?;
    let body = html! {
        (head("/reports/discounts", &q, &range, &stores, Some(&emps), false))
        @if rows.is_empty() {
            (ui::empty("No discounts were applied in this period.", None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr { th { "Discount" } th.num { "Applied" } th.num { "Amount" } } }
                    tbody {
                        @for r in &rows { tr { td { (r.name) } td.num { (r.applied) } td.num { (ctx.money(r.amount)) } } }
                    }
                    tfoot { tr { td { "Total" } td.num { (applied) } td.num { (ctx.money(amount)) } } }
                }
            }
        }
    };
    Ok(ui::page(&ctx, "Discounts", "/reports/discounts", body).into_response())
}

// ---------- 9. Taxes ----------

async fn taxes_report(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>, as_csv: bool) -> AppResult<Response> {
    ctx.require("reports")?;
    let (f, range) = filter(&ctx, &q);
    let rows = by_tax(&st.db, &f).await?;
    let t = totals(&st.db, &f).await?;
    let taxable = taxable_sales(&st.db, &f).await?;
    let net = t.net();
    if as_csv {
        let mut out = vec![strs(&["Tax", "Rate %", "Type", "Taxable sales", "Tax amount"])];
        for r in &rows {
            out.push(vec![r.name.clone(), money::fmt_pct(r.rate), r.kind.clone(), ctx.amount(r.taxable), ctx.amount(r.amount)]);
        }
        out.push(vec![]);
        out.push(vec!["Taxable sales".into(), String::new(), String::new(), ctx.amount(taxable)]);
        out.push(vec!["Non-taxable sales".into(), String::new(), String::new(), ctx.amount(net - taxable)]);
        out.push(vec!["Net sales".into(), String::new(), String::new(), ctx.amount(net)]);
        out.push(vec!["Total taxes".into(), String::new(), String::new(), String::new(), ctx.amount(t.taxes)]);
        return Ok(csv_out("taxes", Some(&range), &out));
    }
    let (stores, emps) = filter_lists(&st, ctx.business_id).await?;
    let body = html! {
        (head("/reports/taxes", &q, &range, &stores, Some(&emps), false))
        (kpis(&[
            ("Taxable sales", ctx.money(taxable)),
            ("Non-taxable sales", ctx.money(net - taxable)),
            ("Net sales", ctx.money(net)),
            ("Total taxes", ctx.money(t.taxes)),
        ]))
        @if rows.is_empty() {
            (ui::empty("No taxes were charged in this period.", None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr { th { "Tax" } th.num { "Rate" } th { "Type" } th.num { "Taxable sales" } th.num { "Tax amount" } } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { (r.name) }
                                td.num { (money::fmt_pct(r.rate)) "%" }
                                td { @if r.kind == "included" { "Included in price" } @else { "Added to price" } }
                                td.num { (ctx.money(r.taxable)) }
                                td.num { (ctx.money(r.amount)) }
                            }
                        }
                    }
                    tfoot { tr {
                        td { "Total" } td {} td {} td {}
                        td.num { (ctx.money(rows.iter().map(|r| r.amount).sum::<i64>())) }
                    } }
                }
            }
        }
    };
    Ok(ui::page(&ctx, "Taxes", "/reports/taxes", body).into_response())
}

// ---------- 10. Shifts ----------

fn opt_money(ctx: &Ctx, v: Option<i64>) -> String {
    v.map(|x| ctx.money(x)).unwrap_or_else(|| "—".into())
}

fn opt_amount(ctx: &Ctx, v: Option<i64>) -> String {
    v.map(|x| ctx.amount(x)).unwrap_or_default()
}

async fn shifts_report(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>, as_csv: bool) -> AppResult<Response> {
    ctx.require("reports")?;
    let (f, range) = filter(&ctx, &q);
    if as_csv {
        let rows = shift_list(&st.db, &f, -1, 0).await?;
        let mut out = vec![strs(&[
            "Shift", "Store", "POS device", "Opened at", "Opened by", "Closed at", "Closed by", "Starting cash", "Cash payments",
            "Cash refunds", "Paid in", "Paid out", "Expected cash", "Actual cash", "Difference",
        ])];
        for s in &rows {
            out.push(vec![
                s.id.to_string(),
                s.store.clone().unwrap_or_default(),
                s.device.clone().unwrap_or_default(),
                ctx.dt(s.opened_at),
                s.opened_by.clone().unwrap_or_default(),
                s.closed_at.map(|t| ctx.dt(t)).unwrap_or_default(),
                s.closed_by.clone().unwrap_or_default(),
                ctx.amount(s.starting_cash),
                ctx.amount(s.cash_payments),
                ctx.amount(s.cash_refunds),
                ctx.amount(s.paid_in),
                ctx.amount(s.paid_out),
                ctx.amount(s.expected()),
                opt_amount(&ctx, s.actual_cash),
                opt_amount(&ctx, s.difference()),
            ]);
        }
        return Ok(csv_out("shifts", Some(&range), &out));
    }
    let page = q.page();
    let mut rows = shift_list(&st.db, &f, PAGE_SIZE + 1, page * PAGE_SIZE).await?;
    let has_more = rows.len() as i64 > PAGE_SIZE;
    rows.truncate(PAGE_SIZE as usize);
    let (stores, emps) = filter_lists(&st, ctx.business_id).await?;
    let base = format!("/reports/shifts{}", ui::range_qs(&q, &range));
    let body = html! {
        (head("/reports/shifts", &q, &range, &stores, Some(&emps), false))
        @if rows.is_empty() {
            (ui::empty("No shifts in this period.", None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { "Store" } th { "POS device" } th { "Opened" } th { "Closed" }
                        th.num { "Expected cash" } th.num { "Actual cash" } th.num { "Difference" }
                    } }
                    tbody {
                        @for s in &rows {
                            tr {
                                td { (or_dash(&s.store)) }
                                td { (or_dash(&s.device)) }
                                td {
                                    a href=(format!("/reports/shifts/{}", s.id)) { (ctx.dt(s.opened_at)) }
                                    div.muted { (or_dash(&s.opened_by)) }
                                }
                                td {
                                    @if let Some(c) = s.closed_at {
                                        (ctx.dt(c)) div.muted { (or_dash(&s.closed_by)) }
                                    } @else {
                                        span.badge.accent { "Open" }
                                    }
                                }
                                td.num { (ctx.money(s.expected())) }
                                td.num { (opt_money(&ctx, s.actual_cash)) }
                                td.num {
                                    @match s.difference() {
                                        Some(d) if d < 0 => span.badge.danger { (ctx.money(d)) },
                                        Some(d) => (ctx.money(d)),
                                        None => "—",
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        (ui::pager(&base, page, has_more))
    };
    Ok(ui::page(&ctx, "Shifts", "/reports/shifts", body).into_response())
}

async fn shift_detail(ctx: Ctx, State(st): State<AppState>, Path(id): Path<String>) -> AppResult<Response> {
    ctx.require("reports")?;
    let (id, as_csv) = match id.strip_suffix(".csv") {
        Some(s) => (s, true),
        None => (id.as_str(), false),
    };
    let id: i64 = id.parse().map_err(|_| AppError::NotFound)?;
    let s = shift_get(&st.db, ctx.business_id, id).await?.ok_or(AppError::NotFound)?;
    let t = shift_totals(&st.db, ctx.business_id, id).await?;
    let pays = shift_payments(&st.db, ctx.business_id, id).await?;
    let moves: Vec<(String, i64, String, i64, Option<String>)> = sqlx::query_as(
        "SELECT m.kind, m.amount, m.comment, m.created_at, e.name FROM shift_cash_moves m \
         LEFT JOIN employees e ON e.id = m.employee_id WHERE m.shift_id = ? ORDER BY m.created_at, m.id",
    )
    .bind(id)
    .fetch_all(&st.db)
    .await?;
    let drawer: Vec<(&str, i64)> = vec![
        ("Starting cash", s.starting_cash),
        ("Cash payments", s.cash_payments),
        ("Cash refunds", -s.cash_refunds),
        ("Paid in", s.paid_in),
        ("Paid out", -s.paid_out),
    ];
    let sales_rows: Vec<(&str, i64)> = vec![
        ("Gross sales", t.gross),
        ("Refunds", -t.refunds),
        ("Discounts", -t.discounts),
        ("Net sales", t.net()),
        ("Taxes", t.taxes),
    ];
    if as_csv {
        let mut out = vec![strs(&["Field", "Value"])];
        out.push(vec!["Store".into(), s.store.clone().unwrap_or_default()]);
        out.push(vec!["POS device".into(), s.device.clone().unwrap_or_default()]);
        out.push(vec!["Opened at".into(), ctx.dt(s.opened_at)]);
        out.push(vec!["Opened by".into(), s.opened_by.clone().unwrap_or_default()]);
        out.push(vec!["Closed at".into(), s.closed_at.map(|x| ctx.dt(x)).unwrap_or_default()]);
        out.push(vec!["Closed by".into(), s.closed_by.clone().unwrap_or_default()]);
        for (label, v) in drawer.iter().chain(&[("Expected cash", s.expected())]) {
            out.push(vec![label.to_string(), ctx.amount(*v)]);
        }
        out.push(vec!["Actual cash".into(), opt_amount(&ctx, s.actual_cash)]);
        out.push(vec!["Difference".into(), opt_amount(&ctx, s.difference())]);
        for (label, v) in &sales_rows {
            out.push(vec![label.to_string(), ctx.amount(*v)]);
        }
        for p in &pays {
            out.push(vec![format!("{} (net)", p.name), ctx.amount(p.net())]);
        }
        for (kind, amount, comment, at, _) in &moves {
            let label = if kind == "pay_in" { "Pay in" } else { "Pay out" };
            out.push(vec![format!("{label} {}", ctx.dt(*at)), ctx.amount(*amount), comment.clone()]);
        }
        return Ok(csv_out(&format!("shift-{id}"), None, &out));
    }
    let body = html! {
        div.toolbar {
            a.btn href="/reports/shifts" { "← Shifts" }
            @if s.closed_at.is_none() { span.badge.accent { "Open" } } @else { span.badge { "Closed" } }
            span.spacer {}
            a.btn href=(format!("/reports/shifts/{id}.csv")) { "Export CSV" }
        }
        (kpis(&[
            ("Expected cash", ctx.money(s.expected())),
            ("Actual cash", opt_money(&ctx, s.actual_cash)),
            ("Difference", opt_money(&ctx, s.difference())),
            ("Net sales", ctx.money(t.net())),
        ]))
        div.card {
            h2 { "Details" }
            div.grid3 {
                (field("Store", html! { (or_dash(&s.store)) }))
                (field("POS device", html! { (or_dash(&s.device)) }))
                (field("Opened", html! { (ctx.dt(s.opened_at)) " · " (or_dash(&s.opened_by)) }))
                (field("Closed", html! {
                    @if let Some(c) = s.closed_at { (ctx.dt(c)) " · " (or_dash(&s.closed_by)) } @else { "Still open" }
                }))
                (field("Receipts", html! {
                    a href=(format!("/reports/receipts?from={}&to={}", ctx.date(s.opened_at), ctx.date(s.closed_at.unwrap_or_else(timeutil::now))))
                        { (t.sales) " sales, " (t.refund_count) " refunds" }
                }))
            }
        }
        div.grid2 {
            div.card {
                h2 { "Cash drawer" }
                table.data {
                    tbody {
                        @for (label, v) in &drawer { tr { td { (label) } td.num { (ctx.money(*v)) } } }
                    }
                    tfoot {
                        tr { td { "Expected cash" } td.num { (ctx.money(s.expected())) } }
                        tr { td { "Actual cash" } td.num { (opt_money(&ctx, s.actual_cash)) } }
                        tr { td { "Difference" } td.num { (opt_money(&ctx, s.difference())) } }
                    }
                }
            }
            div.card {
                h2 { "Sales" }
                table.data {
                    tbody {
                        @for (label, v) in &sales_rows { tr { td { (label) } td.num { (ctx.money(*v)) } } }
                    }
                }
            }
        }
        div.card {
            h2 { "Payments" }
            @if pays.is_empty() {
                p.muted { "No payments in this shift." }
            } @else {
                (payment_table(&ctx, &pays))
            }
        }
        div.card {
            h2 { "Pay in / pay out" }
            @if moves.is_empty() {
                p.muted { "No cash was paid in or out." }
            } @else {
                table.data {
                    thead { tr { th { "Time" } th { "Employee" } th { "Comment" } th.num { "Amount" } } }
                    tbody {
                        @for (kind, amount, comment, at, emp) in &moves {
                            tr {
                                td { (ctx.dt(*at)) }
                                td { (or_dash(emp)) }
                                td { (comment) }
                                td.num { @if kind == "pay_out" { "−" } @else { "+" } (ctx.money(*amount)) }
                            }
                        }
                    }
                }
            }
        }
    };
    Ok(ui::page(&ctx, &format!("Shift {}", ctx.dt(s.opened_at)), "/reports/shifts", body).into_response())
}

// ---------------------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sales::{LineInput, PaymentInput, RefundInput, RefundLineInput, SaleInput};

    struct Fx {
        db: SqlitePool,
        path: std::path::PathBuf,
        bid: i64,
        eid: i64,
        store: i64,
        device: i64,
        cash: i64,
        card: i64,
        small: i64,
        large: i64,
        cookie: i64,
        oat: i64,
        promo: i64,
        shift: i64,
    }

    async fn id(db: &SqlitePool, sql: &str, binds: &[&str]) -> i64 {
        let mut q = sqlx::query_scalar::<_, i64>(sql);
        for b in binds {
            q = q.bind(*b);
        }
        q.fetch_one(db).await.unwrap()
    }

    async fn setup() -> Fx {
        let path = std::env::temp_dir().join(format!("kedai-reports-test-{}.db", uuid::Uuid::new_v4().simple()));
        let db = crate::db::connect(&format!("sqlite://{}", path.display())).await.unwrap();
        let mut tx = db.begin().await.unwrap();
        let (bid, eid) =
            crate::auth::seed_business(&mut tx, "Test Cafe", "Owner", "owner@example.test", "x", "RM", 480).await.unwrap();
        tx.commit().await.unwrap();
        let b = bid.to_string();
        let store = id(&db, "SELECT id FROM stores WHERE business_id = ?", &[&b]).await;
        let device = id(&db, "SELECT id FROM pos_devices WHERE business_id = ?", &[&b]).await;
        let cash = id(&db, "SELECT id FROM payment_types WHERE business_id = ? AND method = 'cash'", &[&b]).await;
        let card = id(&db, "SELECT id FROM payment_types WHERE business_id = ? AND method = 'card'", &[&b]).await;
        let drinks = id(&db, "INSERT INTO categories (business_id, name) VALUES (?, 'Drinks') RETURNING id", &[&b]).await;
        let vat = id(&db, "INSERT INTO taxes (business_id, name, rate, kind) VALUES (?, 'VAT', 10.0, 'added') RETURNING id", &[&b]).await;
        let coffee = id(
            &db,
            "INSERT INTO items (business_id, category_id, name, option1, created_at, updated_at) VALUES (?, ?, 'Coffee', 'Size', 0, 0) RETURNING id",
            &[&b, &drinks.to_string()],
        )
        .await;
        let c = coffee.to_string();
        let small =
            id(&db, "INSERT INTO variants (business_id, item_id, opt1, price, cost) VALUES (?, ?, 'Small', 500, 200) RETURNING id", &[&b, &c]).await;
        let large =
            id(&db, "INSERT INTO variants (business_id, item_id, opt1, price, cost) VALUES (?, ?, 'Large', 700, 300) RETURNING id", &[&b, &c]).await;
        let cookie_item =
            id(&db, "INSERT INTO items (business_id, name, created_at, updated_at) VALUES (?, 'Cookie', 0, 0) RETURNING id", &[&b]).await;
        let cookie = id(
            &db,
            "INSERT INTO variants (business_id, item_id, price, cost) VALUES (?, ?, 300, 100) RETURNING id",
            &[&b, &cookie_item.to_string()],
        )
        .await;
        id(&db, "INSERT INTO item_taxes (item_id, tax_id) VALUES (?, ?) RETURNING item_id", &[&c, &vat.to_string()]).await;
        let milk = id(&db, "INSERT INTO modifiers (business_id, name) VALUES (?, 'Milk') RETURNING id", &[&b]).await;
        let oat =
            id(&db, "INSERT INTO modifier_options (modifier_id, name, price) VALUES (?, 'Oat', 100) RETURNING id", &[&milk.to_string()]).await;
        id(&db, "INSERT INTO item_modifiers (item_id, modifier_id) VALUES (?, ?) RETURNING item_id", &[&c, &milk.to_string()]).await;
        let promo =
            id(&db, "INSERT INTO discounts (business_id, name, kind, value) VALUES (?, 'Promo', 'percent', 10.0) RETURNING id", &[&b]).await;
        let now = timeutil::now().to_string();
        let shift = id(
            &db,
            "INSERT INTO shifts (business_id, store_id, device_id, opened_by, opened_at, starting_cash) VALUES (?, ?, ?, ?, ?, 10000) RETURNING id",
            &[&b, &store.to_string(), &device.to_string(), &eid.to_string(), &now],
        )
        .await;
        let sh = shift.to_string();
        id(&db, "INSERT INTO shift_cash_moves (shift_id, kind, amount, created_at) VALUES (?, 'pay_in', 500, ?) RETURNING id", &[&sh, &now]).await;
        id(&db, "INSERT INTO shift_cash_moves (shift_id, kind, amount, created_at) VALUES (?, 'pay_out', 200, ?) RETURNING id", &[&sh, &now]).await;
        Fx { db, path, bid, eid, store, device, cash, card, small, large, cookie, oat, promo, shift }
    }

    fn line(variant_id: i64, quantity: f64, mods: Vec<i64>) -> LineInput {
        LineInput { variant_id, quantity, price: None, modifier_option_ids: mods, note: String::new() }
    }

    async fn sell(fx: &Fx, lines: Vec<LineInput>, discount_ids: Vec<i64>, payment_type_id: i64, amount: i64) -> i64 {
        let input = SaleInput {
            store_id: fx.store,
            device_id: Some(fx.device),
            customer_id: None,
            dining_option_id: None,
            note: String::new(),
            lines,
            discount_ids,
            redeem_points: 0,
            payments: vec![PaymentInput { payment_type_id, amount }],
        };
        let mut tx = fx.db.begin().await.unwrap();
        let r = sales::record_sale(&mut tx, fx.bid, fx.eid, &input, sales::Mode::Commit).await.unwrap();
        tx.commit().await.unwrap();
        r.receipt_id
    }

    async fn cancel(fx: &Fx, receipt_id: i64) -> anyhow::Result<()> {
        let mut tx = fx.db.begin().await.unwrap();
        sales::cancel_receipt(&mut tx, fx.bid, receipt_id, fx.eid).await?;
        tx.commit().await.unwrap();
        Ok(())
    }

    fn find<'a, T>(rows: &'a [T], pred: impl Fn(&T) -> bool) -> &'a T {
        rows.iter().find(|r| pred(r)).expect("row present")
    }

    #[tokio::test]
    async fn report_numbers_follow_the_sales_engine() {
        let fx = setup().await;
        let f = Filter { business_id: fx.bid, start: 0, end: timeutil::now() + 86_400, store: None, employee: None };

        // A: 2 small coffees with oat milk + 1 cookie, 10% promo, card.
        //    gross 1200 + 300 = 1500, discount 150 (120 + 30), net 1350, VAT 10% on 1080 = 108, total 1458, cost 500
        let a = sell(&fx, vec![line(fx.small, 2.0, vec![fx.oat]), line(fx.cookie, 1.0, vec![])], vec![fx.promo], fx.card, 1458).await;
        // B: 1 large coffee, cash 1000 tendered: net 700, VAT 70, total 770 recorded as cash, cost 300
        let b = sell(&fx, vec![line(fx.large, 1.0, vec![])], vec![], fx.cash, 1000).await;
        // C: 1 cookie, cash: net 300, total 300, cost 100
        let c = sell(&fx, vec![line(fx.cookie, 1.0, vec![])], vec![], fx.cash, 300).await;
        // R: full refund of B
        let b_line: i64 = sqlx::query_scalar("SELECT id FROM receipt_lines WHERE receipt_id = ?").bind(b).fetch_one(&fx.db).await.unwrap();
        let mut tx = fx.db.begin().await.unwrap();
        let refund = sales::record_refund(
            &mut tx,
            fx.bid,
            fx.eid,
            &RefundInput { receipt_id: b, lines: vec![RefundLineInput { line_id: b_line, quantity: 1.0 }], device_id: Some(fx.device) },
        )
        .await
        .unwrap()
        .receipt_id;
        tx.commit().await.unwrap();

        // ---- summary ----
        let t = totals(&fx.db, &f).await.unwrap();
        assert_eq!(
            t,
            Totals { gross: 2500, refunds: 700, discounts: 150, cost: 600, taxes: 108, sales: 3, refund_count: 1 }
        );
        assert_eq!(t.net(), 1650);
        assert_eq!(t.profit(), 1050);
        let days = totals_by_day(&fx.db, &f, 480).await.unwrap();
        assert_eq!(days.len(), 1);
        assert_eq!(days[0].1, t);
        let today = timeutil::local_date(timeutil::now(), 480);
        let bs = buckets(today - Duration::days(6), today, "day", &days);
        assert_eq!(bs.len(), 7);
        assert_eq!(bs.last().unwrap().t, t);
        assert!(bs[..6].iter().all(|b| b.t == Totals::default()));

        // ---- items & categories ----
        let items = by_item(&fx.db, &f).await.unwrap();
        assert_eq!(items.len(), 3);
        let small = find(&items, |r| r.variant == "Small");
        assert_eq!((small.name.as_str(), small.category.as_deref()), ("Coffee", Some("Drinks")));
        assert_eq!((small.sold, small.refunded, small.net, small.cost, small.profit()), (2.0, 0.0, 1080, 400, 680));
        let large = find(&items, |r| r.variant == "Large");
        assert_eq!((large.sold, large.refunded, large.net, large.cost), (1.0, 1.0, 0, 0));
        let cookie = find(&items, |r| r.name == "Cookie");
        assert_eq!((cookie.category.as_deref(), cookie.sold, cookie.net, cookie.cost), (None, 2.0, 570, 200));
        assert_eq!(items[0].variant, "Small", "sorted by net sales");
        let cats = by_category(&fx.db, &f).await.unwrap();
        let drinks = find(&cats, |r| r.name == "Drinks");
        assert_eq!((drinks.sold, drinks.refunded, drinks.net, drinks.cost), (3.0, 1.0, 1080, 400));
        let none = find(&cats, |r| r.name == "No category");
        assert_eq!((none.sold, none.net, none.cost), (2.0, 570, 200));
        assert_eq!(cats.iter().map(|r| r.net).sum::<i64>(), t.net());

        // ---- employees ----
        let emps = by_employee(&fx.db, &f).await.unwrap();
        assert_eq!(emps.len(), 1);
        assert_eq!(emps[0].name.as_deref(), Some("Owner"));
        assert_eq!(emps[0].t, t);
        assert_eq!(average_sale(&emps[0].t), 550);

        // ---- payment types ----
        let pays = by_payment_type(&fx.db, &f).await.unwrap();
        let card = find(&pays, |p| p.name == "Card");
        assert_eq!((card.pay_n, card.pay_amount, card.refund_n, card.refund_amount, card.net()), (1, 1458, 0, 0, 1458));
        let cash = find(&pays, |p| p.name == "Cash");
        assert_eq!((cash.pay_n, cash.pay_amount, cash.refund_n, cash.refund_amount, cash.net()), (2, 1070, 1, 770, 300));

        // ---- taxes ----
        let taxes = by_tax(&fx.db, &f).await.unwrap();
        assert_eq!(taxes.len(), 1);
        assert_eq!((taxes[0].name.as_str(), taxes[0].rate, taxes[0].kind.as_str()), ("VAT", 10.0, "added"));
        assert_eq!((taxes[0].taxable, taxes[0].amount), (1080, 108));
        assert_eq!(taxable_sales(&fx.db, &f).await.unwrap(), 1080);

        // ---- modifiers & discounts ----
        let mods = by_modifier(&fx.db, &f).await.unwrap();
        assert_eq!(mods.len(), 1);
        assert_eq!((mods[0].modifier.as_deref(), mods[0].opt.as_str()), (Some("Milk"), "Oat"));
        assert_eq!((mods[0].qty, mods[0].gross, mods[0].refunds, mods[0].net()), (1, 200, 0, 200));
        let discs = by_discount(&fx.db, &f).await.unwrap();
        assert_eq!(discs.len(), 1);
        assert_eq!((discs[0].name.as_str(), discs[0].applied, discs[0].amount), ("Promo", 1, 150));

        // ---- receipts ----
        assert_eq!(receipt_counts(&fx.db, &f).await.unwrap(), (4, 3, 1));
        let all = receipt_list(&fx.db, &f, "", -1, 0).await.unwrap();
        assert_eq!(all.len(), 4);
        let a_no: String = sqlx::query_scalar("SELECT number FROM receipts WHERE id = ?").bind(a).fetch_one(&fx.db).await.unwrap();
        let found = receipt_list(&fx.db, &f, &a_no, -1, 0).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, a);
        assert_eq!(receipt_list(&fx.db, &f, "", 2, 0).await.unwrap().len(), 2);

        // ---- shift: 10000 + cash 1070 − cash refunds 770 + paid in 500 − paid out 200 ----
        let s = shift_get(&fx.db, fx.bid, fx.shift).await.unwrap().unwrap();
        assert_eq!((s.cash_payments, s.cash_refunds, s.paid_in, s.paid_out), (1070, 770, 500, 200));
        assert_eq!(s.expected(), 10600);
        assert_eq!(s.difference(), None);
        assert_eq!(shift_totals(&fx.db, fx.bid, fx.shift).await.unwrap(), t);
        assert_eq!(shift_list(&fx.db, &f, -1, 0).await.unwrap().len(), 1);
        assert!(shift_get(&fx.db, fx.bid + 1, fx.shift).await.unwrap().is_none());

        // ---- cancelling C drops it out everywhere ----
        cancel(&fx, c).await.unwrap();
        let t2 = totals(&fx.db, &f).await.unwrap();
        assert_eq!((t2.gross, t2.net(), t2.cost, t2.sales), (2200, 1350, 500, 2));
        let items = by_item(&fx.db, &f).await.unwrap();
        let cookie = find(&items, |r| r.name == "Cookie");
        assert_eq!((cookie.sold, cookie.net, cookie.cost), (1.0, 270, 100));
        let pays = by_payment_type(&fx.db, &f).await.unwrap();
        let cash = find(&pays, |p| p.name == "Cash");
        assert_eq!((cash.pay_n, cash.pay_amount, cash.net()), (1, 770, 0));
        assert_eq!(receipt_counts(&fx.db, &f).await.unwrap(), (3, 2, 1));
        assert_eq!(receipt_list(&fx.db, &f, "", -1, 0).await.unwrap().iter().filter(|r| r.cancelled).count(), 1);
        assert_eq!(shift_get(&fx.db, fx.bid, fx.shift).await.unwrap().unwrap().expected(), 10300);

        // a sale with an active refund can't be cancelled; cancelling the refund brings B back in full
        let err = cancel(&fx, b).await.unwrap_err();
        assert_eq!(sales::rejection(&err).as_deref(), Some("Cancel this receipt's refunds first."));
        cancel(&fx, refund).await.unwrap();
        let t3 = totals(&fx.db, &f).await.unwrap();
        assert_eq!((t3.gross, t3.refunds, t3.net(), t3.taxes, t3.refund_count), (2200, 0, 2050, 178, 0));
        let taxes = by_tax(&fx.db, &f).await.unwrap();
        assert_eq!((taxes[0].taxable, taxes[0].amount), (1780, 178));

        // filters: another store sees nothing
        let other = Filter { store: Some(fx.store + 1000), ..f };
        assert_eq!(totals(&fx.db, &other).await.unwrap(), Totals::default());
        assert!(by_item(&fx.db, &other).await.unwrap().is_empty());

        drop(fx.db);
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", fx.path.display()));
        }
    }

    #[test]
    fn buckets_include_empty_periods() {
        let d = |m, day| NaiveDate::from_ymd_opt(2026, m, day).unwrap();
        let t = Totals { gross: 100, sales: 1, ..Totals::default() };
        // 1–30 Nov 2026 by week: weeks start Mon 26 Oct, 2, 9, 16, 23, 30 Nov
        let bs = buckets(d(11, 1), d(11, 30), "week", &[(d(11, 3), t), (d(11, 4), t)]);
        assert_eq!(bs.len(), 6);
        assert_eq!(bs[0].start, d(10, 26));
        assert_eq!(bs[1].t.gross, 200);
        assert_eq!(bs[5].start, d(11, 30));
        let ms = buckets(d(10, 15), d(12, 2), "month", &[(d(12, 1), t)]);
        assert_eq!(ms.iter().map(|b| b.start).collect::<Vec<_>>(), vec![d(10, 1), d(11, 1), d(12, 1)]);
        assert_eq!(ms[2].t.gross, 100);
        assert_eq!(margin(50, 0), None);
        assert_eq!(fmt_margin(margin(25, 100)), "25%");
    }
}
