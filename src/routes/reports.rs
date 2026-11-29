//! Reports: sales summary, sales by item / category / employee / payment type / modifier, discounts, taxes,
//! receipts (with cancel) and shifts. Every report has a CSV export at the same path + ".csv" taking the same
//! query string.
//!
//! Amount rules follow `crate::sales`: receipts store positive amounts, refunds (`kind = 'refund'`) are
//! subtracted, cancelled receipts are ignored. Money collected on a receipt is total + tip + rounding: net
//! sales, gross profit and taxes leave tips and cash rounding out, while payment amounts (`receipt_payments`)
//! include them. The SQL aggregation lives in small functions taking a [`Filter`] so it can be unit tested
//! without HTTP.
//!
//! Five reports (sales summary, by item, by category, by employee, by payment type) have a "Columns" picker:
//! each employee's hidden columns are kept in `report_columns` and left out of both the table and the CSV.

use std::collections::{BTreeMap, HashMap};

use axum::{
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use axum_extra::extract::Form;
use chrono::{Datelike, Duration, NaiveDate};
use maud::{html, Markup};
use serde::Deserialize;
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
    /// Σ sale tip (refunds never carry a tip). Not part of net sales.
    pub tips: i64,
    /// Σ sale cash rounding, signed (refunds never carry rounding). Not part of net sales.
    pub rounding: i64,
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
    COALESCE(SUM(CASE WHEN r.kind = 'sale' THEN r.tip ELSE 0 END), 0) AS tips, \
    COALESCE(SUM(CASE WHEN r.kind = 'sale' THEN r.rounding ELSE 0 END), 0) AS rounding, \
    COALESCE(SUM(r.kind = 'sale'), 0) AS sales, \
    COALESCE(SUM(r.kind = 'refund'), 0) AS refund_count";

impl Totals {
    /// Net sales = gross − refunds − discounts (tips and rounding are not sales)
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
        self.tips += o.tips;
        self.rounding += o.rounding;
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
            out.push(Bucket { start: s, t: Totals::default() });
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
    /// The item's category (sales by item), or the category itself (sales by category); None = no category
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

/// Per category (lines without a category, or whose category was deleted, go to "No category", with
/// `category` None).
pub async fn by_category(db: &SqlitePool, f: &Filter) -> anyhow::Result<Vec<LineAgg>> {
    let sql = format!(
        "SELECT COALESCE(MAX(c.name), 'No category') AS name, '' AS variant, MAX(c.name) AS category, {LINE_COLS} \
         FROM receipt_lines l JOIN receipts r ON r.id = l.receipt_id \
         LEFT JOIN categories c ON c.id = l.category_id AND c.business_id = r.business_id \
         WHERE {ACTIVE} GROUP BY c.id ORDER BY net DESC, name"
    );
    Ok(bind_filter!(sqlx::query_as::<_, LineAgg>(&sql), f).fetch_all(db).await?)
}

// ---------------------------------------------------------------------------------------------------------
// Payments, modifiers, discounts, taxes
// ---------------------------------------------------------------------------------------------------------

/// Payment totals per payment type. Amounts are what was collected, so they include tips and cash rounding.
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
    /// Cash collected on sales: their cash `receipt_payments`, so cash tips and cash rounding are in it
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
// Column picker
// ---------------------------------------------------------------------------------------------------------

/// A report column the user can hide. `key` is what `report_columns.hidden` stores.
#[derive(Debug, Clone, Copy)]
pub struct Col {
    pub key: &'static str,
    /// On-screen header (English key, translated when shown)
    pub label: &'static str,
    /// CSV header (not translated)
    pub csv: &'static str,
    /// Right-aligned number column
    pub num: bool,
}

const fn num_col(key: &'static str, label: &'static str, csv: &'static str) -> Col {
    Col { key, label, csv, num: true }
}

const GROSS: Col = num_col("gross", "Gross sales", "Gross sales");
const REFUNDS: Col = num_col("refunds", "Refunds", "Refunds");
const DISCOUNTS: Col = num_col("discounts", "Discounts", "Discounts");
const NET: Col = num_col("net", "Net sales", "Net sales");
const COST: Col = num_col("cost", "Cost of goods", "Cost of goods");
const PROFIT: Col = num_col("profit", "Gross profit", "Gross profit");
const TIPS: Col = num_col("tips", "Tips", "Tips");
const SOLD: Col = num_col("sold", "Items sold", "Items sold");
const REFUNDED: Col = num_col("refunded", "Items refunded", "Items refunded");

pub const SUMMARY_COLS: &[Col] = &[
    GROSS,
    REFUNDS,
    DISCOUNTS,
    NET,
    COST,
    PROFIT,
    num_col("margin", "Margin", "Margin %"),
    num_col("taxes", "Taxes", "Taxes"),
    TIPS,
    num_col("rounding", "Rounding", "Rounding"),
];
pub const ITEM_COLS: &[Col] =
    &[Col { key: "category", label: "Category", csv: "Category", num: false }, SOLD, REFUNDED, NET, COST, PROFIT];
pub const CATEGORY_COLS: &[Col] = &[SOLD, REFUNDED, NET, COST, PROFIT];
pub const EMPLOYEE_COLS: &[Col] = &[
    GROSS,
    REFUNDS,
    DISCOUNTS,
    NET,
    num_col("receipts", "Receipts", "Receipts"),
    num_col("average", "Average sale", "Average sale"),
    TIPS,
];
pub const PAYMENT_COLS: &[Col] = &[
    num_col("pay_n", "Payment transactions", "Payment transactions"),
    num_col("pay_amount", "Payment amount", "Payment amount"),
    num_col("refund_n", "Refund transactions", "Refund transactions"),
    num_col("refund_amount", "Refund amount", "Refund amount"),
    num_col("net", "Net amount", "Net amount"),
];

/// Reports with a column picker: report key (the last segment of its path) and its columns.
pub const PICKABLE: &[(&str, &[Col])] = &[
    ("sales", SUMMARY_COLS),
    ("items", ITEM_COLS),
    ("categories", CATEGORY_COLS),
    ("employees", EMPLOYEE_COLS),
    ("payments", PAYMENT_COLS),
];

fn pickable(report: &str) -> Option<&'static [Col]> {
    PICKABLE.iter().find(|(k, _)| *k == report).map(|(_, c)| *c)
}

/// The column keys an employee hid on one report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hidden(Vec<String>);

impl Hidden {
    pub fn shows(&self, key: &str) -> bool {
        !self.0.iter().any(|k| k == key)
    }
    fn parse(s: &str) -> Hidden {
        Hidden(s.split(',').map(str::trim).filter(|k| !k.is_empty()).map(String::from).collect())
    }
}

pub async fn hidden_columns(db: &SqlitePool, employee_id: i64, report: &str) -> anyhow::Result<Hidden> {
    let s: Option<String> = sqlx::query_scalar("SELECT hidden FROM report_columns WHERE employee_id = ? AND report = ?")
        .bind(employee_id)
        .bind(report)
        .fetch_optional(db)
        .await?;
    Ok(s.map(|s| Hidden::parse(&s)).unwrap_or_default())
}

pub async fn save_hidden_columns(db: &SqlitePool, employee_id: i64, report: &str, hidden: &[&str]) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO report_columns (employee_id, report, hidden) VALUES (?, ?, ?) \
         ON CONFLICT (employee_id, report) DO UPDATE SET hidden = excluded.hidden",
    )
    .bind(employee_id)
    .bind(report)
    .bind(hidden.join(","))
    .execute(db)
    .await?;
    Ok(())
}

/// The columns to hide, given the keys left ticked in the picker (unknown keys are ignored).
pub fn hidden_from_shown(cols: &[Col], shown: &[String]) -> Vec<&'static str> {
    cols.iter().filter(|c| !shown.iter().any(|s| s == c.key)).map(|c| c.key).collect()
}

/// One cell: what the page shows and what the CSV gets.
#[derive(Debug, Clone)]
struct Cell {
    show: String,
    csv: String,
}

impl Cell {
    fn money(ctx: &Ctx, v: i64) -> Cell {
        Cell { show: ctx.money(v), csv: ctx.amount(v) }
    }
    fn text(s: String) -> Cell {
        Cell { show: s.clone(), csv: s }
    }
    fn count(n: i64) -> Cell {
        Cell::text(n.to_string())
    }
    fn qty(q: f64) -> Cell {
        Cell::text(money::fmt_qty(q))
    }
    fn margin(m: Option<f64>) -> Cell {
        Cell { show: fmt_margin(m), csv: csv_margin(m) }
    }
}

/// A table row: its label on screen, its leading CSV cells, and one cell per column of the report, in order.
struct TableRow {
    label: String,
    csv_label: Vec<String>,
    cells: Vec<Cell>,
}

fn picked_tds(cols: &[Col], hidden: &Hidden, cells: &[Cell]) -> Markup {
    html! {
        @for (c, v) in cols.iter().zip(cells) {
            @if hidden.shows(c.key) { td.num[c.num] { (v.show) } }
        }
    }
}

fn picked_table(ctx: &Ctx, first: &str, cols: &[Col], hidden: &Hidden, rows: &[TableRow], total: Option<&TableRow>) -> Markup {
    html! {
        div.table-wrap {
            table.data {
                thead { tr {
                    th { (first) }
                    @for c in cols { @if hidden.shows(c.key) { th.num[c.num] { (ctx.t(c.label)) } } }
                } }
                tbody { @for r in rows { tr { td { (r.label) } (picked_tds(cols, hidden, &r.cells)) } } }
                @if let Some(t) = total { tfoot { tr { td { (t.label) } (picked_tds(cols, hidden, &t.cells)) } } }
            }
        }
    }
}

fn picked_csv(first: &[&str], cols: &[Col], hidden: &Hidden, rows: &[TableRow], total: Option<&TableRow>) -> Vec<Vec<String>> {
    let mut header = strs(first);
    header.extend(cols.iter().filter(|c| hidden.shows(c.key)).map(|c| c.csv.to_string()));
    let mut out = vec![header];
    for r in rows.iter().chain(total) {
        let mut line = r.csv_label.clone();
        line.extend(cols.iter().zip(&r.cells).filter(|(c, _)| hidden.shows(c.key)).map(|(_, v)| v.csv.clone()));
        out.push(line);
    }
    out
}

/// "Columns" button opening a small form of checkboxes. `back` is the report URL with its filters.
fn column_picker(ctx: &Ctx, report: &str, cols: &[Col], hidden: &Hidden, back: &str) -> Markup {
    html! {
        details style="position:relative" {
            summary.btn style="list-style:none" { (ctx.t("Columns")) }
            form.card method="post" action="/reports/columns"
                style="position:absolute;right:0;z-index:20;min-width:15rem;margin:6px 0 0;display:grid;gap:8px" {
                input type="hidden" name="report" value=(report);
                input type="hidden" name="back" value=(back);
                strong { (ctx.t("Show these columns")) }
                @for c in cols {
                    label.check { input type="checkbox" name="show" value=(c.key) checked[hidden.shows(c.key)]; (ctx.t(c.label)) }
                }
                div.form-actions { button.btn.primary.small type="submit" { (ctx.t("Save")) } }
            }
        }
    }
}

#[derive(Deserialize)]
struct ColumnsForm {
    report: String,
    #[serde(default)]
    show: Vec<String>,
    #[serde(default)]
    back: String,
}

async fn columns_save(ctx: Ctx, State(st): State<AppState>, Form(f): Form<ColumnsForm>) -> AppResult<Redirect> {
    ctx.require("reports")?;
    let cols = pickable(&f.report).ok_or(AppError::NotFound)?;
    let hidden = hidden_from_shown(cols, &f.show);
    if hidden.len() == cols.len() {
        return Err(bad(ctx.t("Keep at least one column.")));
    }
    save_hidden_columns(&st.db, ctx.employee_id, &f.report, &hidden).await?;
    // Only go back to a report page of this app.
    let back = if f.back.starts_with(&format!("/reports/{}", f.report)) && f.back.bytes().all(|b| b.is_ascii_graphic()) {
        f.back
    } else {
        format!("/reports/{}", f.report)
    };
    Ok(Redirect::to(&back))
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
    let r = Router::new().route("/reports", get(index)).route("/reports/columns", post(columns_save));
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

/// KPI tiles; labels are already translated.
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

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

fn month(ctx: &Ctx, d: NaiveDate) -> &'static str {
    ctx.t(MONTHS[d.month0() as usize])
}

/// "29 Nov 2026" in the business's language.
fn fmt_day(ctx: &Ctx, d: NaiveDate) -> String {
    format!("{:02} {} {}", d.day(), month(ctx, d), d.year())
}

/// Label of a summary bucket: "Sun 29 Nov", "Week of 23 Nov", "Nov 2026" (translated).
fn period_label(ctx: &Ctx, d: NaiveDate, period: &str) -> String {
    if ctx.lang() != "ms" {
        return timeutil::bucket_label(d, period);
    }
    match period {
        "week" => ctx.tf("Week of {}", &[&format!("{:02} {}", d.day(), month(ctx, d))]),
        "month" => format!("{} {}", month(ctx, d), d.year()),
        _ => format!("{} {:02} {}", ctx.t(WEEKDAYS[d.weekday().num_days_from_monday() as usize]), d.day(), month(ctx, d)),
    }
}

/// Store/employee lists for the filter bar.
async fn filter_lists(st: &AppState, business_id: i64) -> AppResult<(Vec<(i64, String)>, Vec<(i64, String)>)> {
    Ok((db::stores(&st.db, business_id).await?, db::employees(&st.db, business_id).await?))
}

/// Filter bar, then a toolbar with the range, the column picker (if any) and an "Export CSV" link.
#[allow(clippy::too_many_arguments)]
fn head(
    ctx: &Ctx,
    path: &str,
    q: &RangeQuery,
    range: &Range,
    stores: &[(i64, String)],
    emps: Option<&[(i64, String)]>,
    with_period: bool,
    picker: Option<Markup>,
) -> Markup {
    let csv_href = format!("{path}.csv{}", ui::range_qs(q, range));
    html! {
        (ui::range_filter(path, q, range, stores, emps, with_period))
        div.toolbar {
            span.muted { (fmt_day(ctx, range.from)) " – " (fmt_day(ctx, range.to)) }
            span.spacer {}
            @if let Some(p) = picker { (p) }
            a.btn href=(csv_href) { (ctx.t("Export CSV")) }
        }
    }
}

/// Picker for one of the `PICKABLE` reports, returning to `path` with the current filters.
fn picker_for(ctx: &Ctx, report: &str, cols: &[Col], hidden: &Hidden, q: &RangeQuery, range: &Range) -> Markup {
    let back = format!("/reports/{report}{}", ui::range_qs(q, range));
    column_picker(ctx, report, cols, hidden, &back)
}

// ---------- 1. Sales summary ----------

fn summary_cells(ctx: &Ctx, t: &Totals) -> Vec<Cell> {
    vec![
        Cell::money(ctx, t.gross),
        Cell::money(ctx, t.refunds),
        Cell::money(ctx, t.discounts),
        Cell::money(ctx, t.net()),
        Cell::money(ctx, t.cost),
        Cell::money(ctx, t.profit()),
        Cell::margin(margin(t.profit(), t.net())),
        Cell::money(ctx, t.taxes),
        Cell::money(ctx, t.tips),
        Cell::money(ctx, t.rounding),
    ]
}

fn summary_rows(ctx: &Ctx, period: &str, bs: &[Bucket], total: &Totals) -> (Vec<TableRow>, TableRow) {
    let rows = bs
        .iter()
        .map(|b| TableRow {
            label: period_label(ctx, b.start, period),
            csv_label: vec![b.start.format("%Y-%m-%d").to_string()],
            cells: summary_cells(ctx, &b.t),
        })
        .collect();
    let total = TableRow { label: ctx.t("Total").into(), csv_label: strs(&["Total"]), cells: summary_cells(ctx, total) };
    (rows, total)
}

fn summary_csv(ctx: &Ctx, bs: &[Bucket], total: &Totals, hidden: &Hidden) -> Vec<Vec<String>> {
    let (rows, total) = summary_rows(ctx, "day", bs, total);
    picked_csv(&["Period start"], SUMMARY_COLS, hidden, &rows, Some(&total))
}

fn summary_table(ctx: &Ctx, period: &str, bs: &[Bucket], total: &Totals, hidden: &Hidden) -> Markup {
    let (rows, total) = summary_rows(ctx, period, bs, total);
    picked_table(ctx, ctx.t("Period"), SUMMARY_COLS, hidden, &rows, Some(&total))
}

async fn sales_summary(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>, as_csv: bool) -> AppResult<Response> {
    ctx.require("reports")?;
    let (f, range) = filter(&ctx, &q);
    let period = q.period();
    let hidden = hidden_columns(&st.db, ctx.employee_id, "sales").await?;
    let days = totals_by_day(&st.db, &f, ctx.tz()).await?;
    let bs = buckets(range.from, range.to, period, &days);
    let mut total = Totals::default();
    for b in &bs {
        total.add(&b.t);
    }
    if as_csv {
        return Ok(csv_out("sales-summary", Some(&range), &summary_csv(&ctx, &bs, &total, &hidden)));
    }
    let (stores, emps) = filter_lists(&st, ctx.business_id).await?;
    let max = bs.iter().map(|b| b.t.net()).max().unwrap_or(0).max(1);
    let chart_title = match period {
        "week" => ctx.t("Net sales by week"),
        "month" => ctx.t("Net sales by month"),
        _ => ctx.t("Net sales by day"),
    };
    let picker = picker_for(&ctx, "sales", SUMMARY_COLS, &hidden, &q, &range);
    let body = html! {
        (head(&ctx, "/reports/sales", &q, &range, &stores, Some(&emps), true, Some(picker)))
        (kpis(&[
            (ctx.t("Gross sales"), ctx.money(total.gross)),
            (ctx.t("Refunds"), ctx.money(total.refunds)),
            (ctx.t("Discounts"), ctx.money(total.discounts)),
            (ctx.t("Net sales"), ctx.money(total.net())),
            (ctx.t("Gross profit"), ctx.money(total.profit())),
            (ctx.t("Tips"), ctx.money(total.tips)),
        ]))
        div.card {
            h2 { (chart_title) }
            div.bars {
                @for b in &bs {
                    @let pct = (b.t.net().max(0) as f64) * 100.0 / max as f64;
                    @let label = period_label(&ctx, b.start, period);
                    div.bar style=(format!("height:{pct:.1}%")) title=(format!("{label}: {}", ctx.money(b.t.net()))) {}
                }
            }
            div.bars-labels {
                @for b in &bs { @let label = period_label(&ctx, b.start, period); span title=(label) { (label) } }
            }
        }
        (summary_table(&ctx, period, &bs, &total, &hidden))
        p.muted { (ctx.t("Net sales, gross profit and taxes don't include tips or cash rounding.")) }
    };
    Ok(ui::page(&ctx, ctx.t("Sales summary"), "/reports/sales", body).into_response())
}

// ---------- 2 & 3. Sales by item / category ----------

/// Rows of sales by item (`items`) or by category, plus the total row.
fn line_rows(ctx: &Ctx, rows: &[LineAgg], items: bool) -> (Vec<TableRow>, TableRow) {
    let no_category = ctx.t("No category");
    let cells = |category: Option<Cell>, sold: f64, refunded: f64, net: i64, cost: i64| {
        let mut v: Vec<Cell> = category.into_iter().collect();
        v.extend([
            Cell::qty(sold),
            Cell::qty(refunded),
            Cell::money(ctx, net),
            Cell::money(ctx, cost),
            Cell::money(ctx, net - cost),
        ]);
        v
    };
    let mut out = Vec::new();
    let (mut sold, mut refunded, mut net, mut cost) = (0.0, 0.0, 0, 0);
    for r in rows {
        sold += r.sold;
        refunded += r.refunded;
        net += r.net;
        cost += r.cost;
        out.push(if items {
            let category = Cell {
                show: r.category.clone().unwrap_or_else(|| no_category.into()),
                csv: r.category.clone().unwrap_or_default(),
            };
            TableRow {
                label: r.label(),
                csv_label: vec![r.name.clone(), r.variant.clone()],
                cells: cells(Some(category), r.sold, r.refunded, r.net, r.cost),
            }
        } else {
            TableRow {
                label: r.category.clone().unwrap_or_else(|| no_category.into()),
                csv_label: vec![r.name.clone()],
                cells: cells(None, r.sold, r.refunded, r.net, r.cost),
            }
        });
    }
    let total = TableRow {
        label: ctx.t("Total").into(),
        csv_label: if items { strs(&["Total", ""]) } else { strs(&["Total"]) },
        cells: cells(items.then(|| Cell::text(String::new())), sold, refunded, net, cost),
    };
    (out, total)
}

fn line_cols(items: bool) -> &'static [Col] {
    if items {
        ITEM_COLS
    } else {
        CATEGORY_COLS
    }
}

fn line_table(ctx: &Ctx, rows: &[LineAgg], items: bool, hidden: &Hidden) -> Markup {
    let (rows, total) = line_rows(ctx, rows, items);
    let first = if items { ctx.t("Item") } else { ctx.t("Category") };
    picked_table(ctx, first, line_cols(items), hidden, &rows, Some(&total))
}

fn line_csv(ctx: &Ctx, rows: &[LineAgg], items: bool, hidden: &Hidden) -> Vec<Vec<String>> {
    let (rows, _) = line_rows(ctx, rows, items);
    let first: &[&str] = if items { &["Item", "Variant"] } else { &["Category"] };
    picked_csv(first, line_cols(items), hidden, &rows, None)
}

async fn items_report(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>, as_csv: bool) -> AppResult<Response> {
    ctx.require("reports")?;
    let (f, range) = filter(&ctx, &q);
    let hidden = hidden_columns(&st.db, ctx.employee_id, "items").await?;
    let rows = by_item(&st.db, &f).await?;
    if as_csv {
        return Ok(csv_out("sales-by-item", Some(&range), &line_csv(&ctx, &rows, true, &hidden)));
    }
    let (stores, emps) = filter_lists(&st, ctx.business_id).await?;
    let net_total: i64 = rows.iter().map(|r| r.net).sum();
    let top: Vec<&LineAgg> = rows.iter().filter(|r| r.net > 0).take(5).collect();
    let picker = picker_for(&ctx, "items", ITEM_COLS, &hidden, &q, &range);
    let body = html! {
        (head(&ctx, "/reports/items", &q, &range, &stores, Some(&emps), false, Some(picker)))
        @if rows.is_empty() {
            (ui::empty(ctx.t("No items were sold in this period."), None))
        } @else {
            (kpis(&[
                (ctx.t("Items sold"), money::fmt_qty(rows.iter().map(|r| r.sold).sum())),
                (ctx.t("Net sales"), ctx.money(net_total)),
                (ctx.t("Gross profit"), ctx.money(rows.iter().map(|r| r.profit()).sum())),
            ]))
            @if !top.is_empty() {
                div.card {
                    h2 { (ctx.t("Top 5 items")) }
                    table.data {
                        thead { tr { th { "#" } th { (ctx.t("Item")) } th.num { (ctx.t("Net sales")) } th.num { (ctx.t("Share")) } } }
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
            (line_table(&ctx, &rows, true, &hidden))
        }
    };
    Ok(ui::page(&ctx, ctx.t("Sales by item"), "/reports/items", body).into_response())
}

async fn categories_report(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>, as_csv: bool) -> AppResult<Response> {
    ctx.require("reports")?;
    let (f, range) = filter(&ctx, &q);
    let hidden = hidden_columns(&st.db, ctx.employee_id, "categories").await?;
    let rows = by_category(&st.db, &f).await?;
    if as_csv {
        return Ok(csv_out("sales-by-category", Some(&range), &line_csv(&ctx, &rows, false, &hidden)));
    }
    let (stores, emps) = filter_lists(&st, ctx.business_id).await?;
    let picker = picker_for(&ctx, "categories", CATEGORY_COLS, &hidden, &q, &range);
    let body = html! {
        (head(&ctx, "/reports/categories", &q, &range, &stores, Some(&emps), false, Some(picker)))
        @if rows.is_empty() {
            (ui::empty(ctx.t("No items were sold in this period."), None))
        } @else {
            (line_table(&ctx, &rows, false, &hidden))
        }
    };
    Ok(ui::page(&ctx, ctx.t("Sales by category"), "/reports/categories", body).into_response())
}

// ---------- 4. Sales by employee ----------

fn average_sale(t: &Totals) -> i64 {
    if t.sales > 0 {
        money::round(t.net() as f64 / t.sales as f64)
    } else {
        0
    }
}

fn employee_cells(ctx: &Ctx, t: &Totals) -> Vec<Cell> {
    vec![
        Cell::money(ctx, t.gross),
        Cell::money(ctx, t.refunds),
        Cell::money(ctx, t.discounts),
        Cell::money(ctx, t.net()),
        Cell::count(t.sales),
        Cell::money(ctx, average_sale(t)),
        Cell::money(ctx, t.tips),
    ]
}

async fn employees_report(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>, as_csv: bool) -> AppResult<Response> {
    ctx.require("reports")?;
    let (f, range) = filter(&ctx, &q);
    let hidden = hidden_columns(&st.db, ctx.employee_id, "employees").await?;
    let rows = by_employee(&st.db, &f).await?;
    let mut total = Totals::default();
    for r in &rows {
        total.add(&r.t);
    }
    let table_rows: Vec<TableRow> = rows
        .iter()
        .map(|r| TableRow {
            label: or_dash(&r.name),
            csv_label: vec![or_dash(&r.name)],
            cells: employee_cells(&ctx, &r.t),
        })
        .collect();
    let total_row = TableRow { label: ctx.t("Total").into(), csv_label: strs(&["Total"]), cells: employee_cells(&ctx, &total) };
    if as_csv {
        let out = picked_csv(&["Employee"], EMPLOYEE_COLS, &hidden, &table_rows, Some(&total_row));
        return Ok(csv_out("sales-by-employee", Some(&range), &out));
    }
    let (stores, emps) = filter_lists(&st, ctx.business_id).await?;
    let picker = picker_for(&ctx, "employees", EMPLOYEE_COLS, &hidden, &q, &range);
    let body = html! {
        (head(&ctx, "/reports/employees", &q, &range, &stores, Some(&emps), false, Some(picker)))
        @if rows.is_empty() {
            (ui::empty(ctx.t("No sales in this period."), None))
        } @else {
            (picked_table(&ctx, ctx.t("Employee"), EMPLOYEE_COLS, &hidden, &table_rows, Some(&total_row)))
        }
    };
    Ok(ui::page(&ctx, ctx.t("Sales by employee"), "/reports/employees", body).into_response())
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

fn payment_rows(ctx: &Ctx, rows: &[PaymentRow]) -> (Vec<TableRow>, TableRow) {
    let row = |label: String, csv_label: String, r: &PaymentRow| TableRow {
        label,
        csv_label: vec![csv_label],
        cells: vec![
            Cell::count(r.pay_n),
            Cell::money(ctx, r.pay_amount),
            Cell::count(r.refund_n),
            Cell::money(ctx, r.refund_amount),
            Cell::money(ctx, r.net()),
        ],
    };
    let out = rows.iter().map(|r| row(r.name.clone(), r.name.clone(), r)).collect();
    let total = row(ctx.t("Total").into(), "Total".into(), &payment_total(rows));
    (out, total)
}

fn payment_table(ctx: &Ctx, rows: &[PaymentRow], hidden: &Hidden) -> Markup {
    let (rows, total) = payment_rows(ctx, rows);
    picked_table(ctx, ctx.t("Payment type"), PAYMENT_COLS, hidden, &rows, Some(&total))
}

async fn payments_report(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>, as_csv: bool) -> AppResult<Response> {
    ctx.require("reports")?;
    let (f, range) = filter(&ctx, &q);
    let hidden = hidden_columns(&st.db, ctx.employee_id, "payments").await?;
    let rows = by_payment_type(&st.db, &f).await?;
    if as_csv {
        let (table_rows, total) = payment_rows(&ctx, &rows);
        let out = picked_csv(&["Payment type"], PAYMENT_COLS, &hidden, &table_rows, Some(&total));
        return Ok(csv_out("sales-by-payment-type", Some(&range), &out));
    }
    let (stores, emps) = filter_lists(&st, ctx.business_id).await?;
    let picker = picker_for(&ctx, "payments", PAYMENT_COLS, &hidden, &q, &range);
    let body = html! {
        (head(&ctx, "/reports/payments", &q, &range, &stores, Some(&emps), false, Some(picker)))
        @if rows.is_empty() {
            (ui::empty(ctx.t("No payments in this period."), None))
        } @else {
            (payment_table(&ctx, &rows, &hidden))
            p.muted { (ctx.t("Payment amounts are what was collected, so they include tips and cash rounding.")) }
        }
    };
    Ok(ui::page(&ctx, ctx.t("Sales by payment type"), "/reports/payments", body).into_response())
}

// ---------- 6. Receipts ----------

fn kind_badge(ctx: &Ctx, kind: &str) -> Markup {
    html! {
        @if kind == "refund" { span.badge.warn { (ctx.t("Refund")) } } @else { span.badge.ok { (ctx.t("Sale")) } }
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
        (kpis(&[
            (ctx.t("All receipts"), all.to_string()),
            (ctx.t("Sales"), sales_n.to_string()),
            (ctx.t("Refunds"), refunds_n.to_string()),
        ]))
        div.toolbar {
            form.inline method="get" action="/reports/receipts" {
                input type="hidden" name="from" value=(range.from_str());
                input type="hidden" name="to" value=(range.to_str());
                @if let Some(s) = q.store_id() { input type="hidden" name="store" value=(s); }
                @if let Some(e) = q.employee_id() { input type="hidden" name="employee" value=(e); }
                input type="search" name="search" placeholder=(ctx.t("Receipt number")) value=(q.search());
                " "
                button.btn type="submit" { (ctx.t("Search")) }
            }
            span.spacer {}
            a.btn href=(csv_href) { (ctx.t("Export CSV")) }
        }
        @if rows.is_empty() {
            (ui::empty(ctx.t("No receipts match."), None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Receipt")) } th { (ctx.t("Date")) } th { (ctx.t("Store")) } th { (ctx.t("Employee")) }
                        th { (ctx.t("Customer")) } th { (ctx.t("Type")) } th.num { (ctx.t("Total")) } th {}
                    } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { a href=(format!("/reports/receipts/{}", r.id)) { (r.number) } }
                                td { (ctx.dt(r.created_at)) }
                                td { (or_dash(&r.store)) }
                                td { (or_dash(&r.employee)) }
                                td { (or_dash(&r.customer)) }
                                td { (kind_badge(&ctx, &r.kind)) }
                                td.num { (ctx.money(r.total)) }
                                td { @if r.cancelled { span.badge.danger { (ctx.t("Cancelled")) } } }
                            }
                        }
                    }
                }
            }
        }
        (ui::pager(&base, page, has_more))
    };
    Ok(ui::page(&ctx, ctx.t("Receipts"), "/reports/receipts", body).into_response())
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
    tip: i64,
    rounding: i64,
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
           r.tax_added, r.tax_included, r.total, r.tip, r.rounding, r.points_earned, r.points_redeemed, r.note, \
           r.cancelled, r.shift_id, s.name AS store, d.name AS device, e.name AS employee, c.name AS customer, \
           dn.name AS dining \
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
    let total_label = if is_refund { ctx.t("Refunded") } else { ctx.t("Total") };
    let any_refunded = lines.iter().any(|l| l.refunded_qty > 0.0);
    let body = html! {
        div.toolbar {
            a.btn href="/reports/receipts" { (ctx.t("← Receipts")) }
            (kind_badge(&ctx, &h.kind))
            @if h.cancelled { span.badge.danger { (ctx.t("Cancelled")) } }
            span.spacer {}
            @if !h.cancelled && h.kind == "sale" && ctx.can("reports") {
                a.btn href=(format!("/einvoice/receipts/{}", h.id)) { (ctx.t("E-invoice")) }
            }
            @if !h.cancelled && ctx.can("receipts_cancel") {
                (ui::post_button(&format!("/reports/receipts/{}/cancel", h.id), ctx.t("Cancel receipt"), "danger",
                    Some(ctx.t("Cancel this receipt? Reports will ignore it, and stock and the customer's points and spend are put back."))))
            }
        }
        (kpis(&[
            (total_label, ctx.money(h.total)),
            (ctx.t("Net sales"), ctx.money(h.net)),
            (ctx.t("Taxes"), ctx.money(h.tax_added + h.tax_included)),
            (ctx.t("Points earned"), h.points_earned.to_string()),
            (ctx.t("Points redeemed"), h.points_redeemed.to_string()),
        ]))
        div.card {
            h2 { (ctx.t("Details")) }
            div.grid3 {
                (field(ctx.t("Date"), html! { (ctx.dt(h.created_at)) }))
                (field(ctx.t("Store"), html! { (or_dash(&h.store)) }))
                (field(ctx.t("POS device"), html! { (or_dash(&h.device)) }))
                (field(ctx.t("Employee"), html! { (or_dash(&h.employee)) }))
                (field(ctx.t("Customer"), html! { (or_dash(&h.customer)) }))
                (field(ctx.t("Dining option"), html! { (or_dash(&h.dining)) }))
                @if let Some(sid) = h.shift_id {
                    (field(ctx.t("Shift"), html! { a href=(format!("/reports/shifts/{sid}")) { (ctx.t("View shift")) } }))
                }
                @if let Some(oid) = h.refund_of {
                    (field(ctx.t("Refund of"), html! {
                        a href=(format!("/reports/receipts/{oid}")) { (ctx.tf("Receipt #{}", &[&h.orig_number.clone().unwrap_or_default()])) }
                    }))
                }
                @if !refunds.is_empty() {
                    (field(ctx.t("Refunds"), html! {
                        @for (rid, num, at, total, cancelled) in &refunds {
                            div {
                                a href=(format!("/reports/receipts/{rid}")) { "#" (num) }
                                " · " (ctx.dt(*at)) " · " (ctx.money(*total))
                                @if *cancelled { " " span.badge.danger { (ctx.t("Cancelled")) } }
                            }
                        }
                    }))
                }
            }
            @if !h.note.is_empty() { p { span.muted { (ctx.t("Note")) ": " } (h.note) } }
        }
        div.card {
            h2 { (ctx.t("Items")) }
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Item")) } th.num { (ctx.t("Quantity")) } th.num { (ctx.t("Price")) } th.num { (ctx.t("Gross")) }
                        th.num { (ctx.t("Discount")) } th.num { (ctx.t("Net")) }
                        @if any_refunded { th.num { (ctx.t("Refunded")) } }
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
                h2 { (ctx.t("Totals")) }
                table.data {
                    tbody {
                        tr { td { (ctx.t("Subtotal")) } td.num { (ctx.money(h.gross)) } }
                        @for (name, amt) in &discounts { tr { td { (name) } td.num { "−" (ctx.money(*amt)) } } }
                        @if h.discount != 0 && discounts.len() != 1 { tr { td { (ctx.t("Discounts")) } td.num { "−" (ctx.money(h.discount)) } } }
                        tr { td { (ctx.t("Net sales")) } td.num { (ctx.money(h.net)) } }
                        @for (name, rate, kind, amt) in &taxes {
                            tr {
                                td { (name) " " (money::fmt_pct(*rate)) "%" @if kind == "included" { span.muted { " " (ctx.t("(included)")) } } }
                                td.num { (ctx.money(*amt)) }
                            }
                        }
                    }
                    tfoot {
                        tr { td { (total_label) } td.num { (ctx.money(h.total)) } }
                        @if h.tip != 0 { tr { td { (ctx.t("Tip")) } td.num { (ctx.money(h.tip)) } } }
                        @if h.rounding != 0 { tr { td { (ctx.t("Rounding")) } td.num { (ctx.money(h.rounding)) } } }
                        @if h.tip != 0 || h.rounding != 0 {
                            tr { td { (ctx.t("Amount paid")) } td.num { (ctx.money(h.total + h.tip + h.rounding)) } }
                        }
                    }
                }
            }
            div.card {
                h2 { (ctx.t("Payments")) }
                table.data {
                    tbody {
                        @for (name, amt) in &payments { tr { td { (name) } td.num { (ctx.money(*amt)) } } }
                        @if payments.is_empty() { tr { td.muted colspan="2" { (ctx.t("No payments recorded.")) } } }
                        tr { td { (ctx.t("Points earned")) } td.num { (h.points_earned) } }
                        tr { td { (ctx.t("Points redeemed")) } td.num { (h.points_redeemed) } }
                    }
                }
            }
        }
    };
    Ok(ui::page(&ctx, &ctx.tf("Receipt #{}", &[&h.number]), "/reports/receipts", body).into_response())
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
        (head(&ctx, "/reports/modifiers", &q, &range, &stores, Some(&emps), false, None))
        @if rows.is_empty() {
            (ui::empty(ctx.t("No modifiers were sold in this period."), None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Modifier")) } th { (ctx.t("Option")) } th.num { (ctx.t("Quantity sold")) }
                        th.num { (ctx.t("Gross sales")) } th.num { (ctx.t("Refunds")) } th.num { (ctx.t("Net sales")) }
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
                        td { (ctx.t("Total")) } td {}
                        td.num { (qty) } td.num { (ctx.money(gross)) } td.num { (ctx.money(refunds)) } td.num { (ctx.money(gross - refunds)) }
                    } }
                }
            }
        }
    };
    Ok(ui::page(&ctx, ctx.t("Sales by modifier"), "/reports/modifiers", body).into_response())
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
        (head(&ctx, "/reports/discounts", &q, &range, &stores, Some(&emps), false, None))
        @if rows.is_empty() {
            (ui::empty(ctx.t("No discounts were applied in this period."), None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr { th { (ctx.t("Discount")) } th.num { (ctx.t("Applied")) } th.num { (ctx.t("Amount")) } } }
                    tbody {
                        @for r in &rows { tr { td { (r.name) } td.num { (r.applied) } td.num { (ctx.money(r.amount)) } } }
                    }
                    tfoot { tr { td { (ctx.t("Total")) } td.num { (applied) } td.num { (ctx.money(amount)) } } }
                }
            }
        }
    };
    Ok(ui::page(&ctx, ctx.t("Discounts"), "/reports/discounts", body).into_response())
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
        (head(&ctx, "/reports/taxes", &q, &range, &stores, Some(&emps), false, None))
        (kpis(&[
            (ctx.t("Taxable sales"), ctx.money(taxable)),
            (ctx.t("Non-taxable sales"), ctx.money(net - taxable)),
            (ctx.t("Net sales"), ctx.money(net)),
            (ctx.t("Total taxes"), ctx.money(t.taxes)),
        ]))
        @if rows.is_empty() {
            (ui::empty(ctx.t("No taxes were charged in this period."), None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Tax")) } th.num { (ctx.t("Rate")) } th { (ctx.t("Type")) }
                        th.num { (ctx.t("Taxable sales")) } th.num { (ctx.t("Tax amount")) }
                    } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { (r.name) }
                                td.num { (money::fmt_pct(r.rate)) "%" }
                                td { @if r.kind == "included" { (ctx.t("Included in price")) } @else { (ctx.t("Added to price")) } }
                                td.num { (ctx.money(r.taxable)) }
                                td.num { (ctx.money(r.amount)) }
                            }
                        }
                    }
                    tfoot { tr {
                        td { (ctx.t("Total")) } td {} td {} td {}
                        td.num { (ctx.money(rows.iter().map(|r| r.amount).sum::<i64>())) }
                    } }
                }
            }
        }
    };
    Ok(ui::page(&ctx, ctx.t("Taxes"), "/reports/taxes", body).into_response())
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
        (head(&ctx, "/reports/shifts", &q, &range, &stores, Some(&emps), false, None))
        @if rows.is_empty() {
            (ui::empty(ctx.t("No shifts in this period."), None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr {
                        th { (ctx.t("Store")) } th { (ctx.t("POS device")) } th { (ctx.t("Opened")) } th { (ctx.t("Closed")) }
                        th.num { (ctx.t("Expected cash")) } th.num { (ctx.t("Actual cash")) } th.num { (ctx.t("Difference")) }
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
                                        span.badge.accent { (ctx.t("Open")) }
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
    Ok(ui::page(&ctx, ctx.t("Shifts"), "/reports/shifts", body).into_response())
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
    // (English label = CSV text and translation key, amount)
    let drawer: Vec<(&'static str, i64)> = vec![
        ("Starting cash", s.starting_cash),
        ("Cash payments", s.cash_payments),
        ("Cash refunds", -s.cash_refunds),
        ("Paid in", s.paid_in),
        ("Paid out", -s.paid_out),
    ];
    let sales_rows: Vec<(&'static str, i64)> = vec![
        ("Gross sales", t.gross),
        ("Refunds", -t.refunds),
        ("Discounts", -t.discounts),
        ("Net sales", t.net()),
        ("Taxes", t.taxes),
        ("Tips", t.tips),
        ("Rounding", t.rounding),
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
            a.btn href="/reports/shifts" { (ctx.t("← Shifts")) }
            @if s.closed_at.is_none() { span.badge.accent { (ctx.t("Open")) } } @else { span.badge { (ctx.t("Closed")) } }
            span.spacer {}
            a.btn href=(format!("/reports/shifts/{id}.csv")) { (ctx.t("Export CSV")) }
        }
        (kpis(&[
            (ctx.t("Expected cash"), ctx.money(s.expected())),
            (ctx.t("Actual cash"), opt_money(&ctx, s.actual_cash)),
            (ctx.t("Difference"), opt_money(&ctx, s.difference())),
            (ctx.t("Net sales"), ctx.money(t.net())),
        ]))
        div.card {
            h2 { (ctx.t("Details")) }
            div.grid3 {
                (field(ctx.t("Store"), html! { (or_dash(&s.store)) }))
                (field(ctx.t("POS device"), html! { (or_dash(&s.device)) }))
                (field(ctx.t("Opened"), html! { (ctx.dt(s.opened_at)) " · " (or_dash(&s.opened_by)) }))
                (field(ctx.t("Closed"), html! {
                    @if let Some(c) = s.closed_at { (ctx.dt(c)) " · " (or_dash(&s.closed_by)) } @else { (ctx.t("Still open")) }
                }))
                (field(ctx.t("Receipts"), html! {
                    a href=(format!("/reports/receipts?from={}&to={}", ctx.date(s.opened_at), ctx.date(s.closed_at.unwrap_or_else(timeutil::now))))
                        { (ctx.tf("{} sales, {} refunds", &[&t.sales, &t.refund_count])) }
                }))
            }
        }
        div.grid2 {
            div.card {
                h2 { (ctx.t("Cash drawer")) }
                table.data {
                    tbody {
                        @for (label, v) in &drawer { tr { td { (ctx.t(label)) } td.num { (ctx.money(*v)) } } }
                    }
                    tfoot {
                        tr { td { (ctx.t("Expected cash")) } td.num { (ctx.money(s.expected())) } }
                        tr { td { (ctx.t("Actual cash")) } td.num { (opt_money(&ctx, s.actual_cash)) } }
                        tr { td { (ctx.t("Difference")) } td.num { (opt_money(&ctx, s.difference())) } }
                    }
                }
                p.muted { (ctx.t("Cash payments include cash tips and cash rounding.")) }
            }
            div.card {
                h2 { (ctx.t("Sales")) }
                table.data {
                    tbody {
                        @for (label, v) in &sales_rows { tr { td { (ctx.t(label)) } td.num { (ctx.money(*v)) } } }
                    }
                }
            }
        }
        div.card {
            h2 { (ctx.t("Payments")) }
            @if pays.is_empty() {
                p.muted { (ctx.t("No payments in this shift.")) }
            } @else {
                (payment_table(&ctx, &pays, &Hidden::default()))
            }
        }
        div.card {
            h2 { (ctx.t("Pay in / pay out")) }
            @if moves.is_empty() {
                p.muted { (ctx.t("No cash was paid in or out.")) }
            } @else {
                table.data {
                    thead { tr { th { (ctx.t("Time")) } th { (ctx.t("Employee")) } th { (ctx.t("Comment")) } th.num { (ctx.t("Amount")) } } }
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
    Ok(ui::page(&ctx, &ctx.tf("Shift {}", &[&ctx.dt(s.opened_at)]), "/reports/shifts", body).into_response())
}

// ---------------------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sales::{RefundInput, SaleInput};
    use serde_json::{json, Value};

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

    impl Fx {
        fn cleanup(self) {
            drop(self.db);
            for ext in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{ext}", self.path.display()));
            }
        }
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

    /// A ticket line as the POS sends it (JSON, so new optional fields in the sales engine keep these tests building).
    fn line(variant_id: i64, quantity: f64, mods: Vec<i64>) -> Value {
        json!({ "variant_id": variant_id, "quantity": quantity, "modifier_option_ids": mods })
    }

    async fn sell(fx: &Fx, lines: Vec<Value>, discount_ids: Vec<i64>, payment_type_id: i64, amount: i64) -> i64 {
        let input: SaleInput = serde_json::from_value(json!({
            "store_id": fx.store,
            "device_id": fx.device,
            "lines": lines,
            "discount_ids": discount_ids,
            "payments": [{ "payment_type_id": payment_type_id, "amount": amount }],
        }))
        .unwrap();
        let mut tx = fx.db.begin().await.unwrap();
        let r = sales::record_sale(&mut tx, fx.bid, fx.eid, &input, sales::Mode::Commit).await.unwrap();
        tx.commit().await.unwrap();
        r.receipt_id
    }

    async fn refund_all(fx: &Fx, receipt_id: i64, line_id: i64, quantity: f64) -> i64 {
        let input: RefundInput = serde_json::from_value(json!({
            "receipt_id": receipt_id,
            "lines": [{ "line_id": line_id, "quantity": quantity }],
            "device_id": fx.device,
        }))
        .unwrap();
        let mut tx = fx.db.begin().await.unwrap();
        let r = sales::record_refund(&mut tx, fx.bid, fx.eid, &input).await.unwrap().receipt_id;
        tx.commit().await.unwrap();
        r
    }

    async fn cancel(fx: &Fx, receipt_id: i64) -> anyhow::Result<()> {
        let mut tx = fx.db.begin().await.unwrap();
        sales::cancel_receipt(&mut tx, fx.bid, receipt_id, fx.eid).await?;
        tx.commit().await.unwrap();
        Ok(())
    }

    /// Adds a tip and a rounding adjustment to a recorded sale, the way the POS stores them: the receipt's
    /// payment grows by tip + rounding so payments still add up to the money collected.
    async fn add_tip_and_rounding(fx: &Fx, receipt_id: i64, tip: i64, rounding: i64) {
        sqlx::query("UPDATE receipts SET tip = ?, rounding = ? WHERE id = ?")
            .bind(tip)
            .bind(rounding)
            .bind(receipt_id)
            .execute(&fx.db)
            .await
            .unwrap();
        sqlx::query("UPDATE receipt_payments SET amount = amount + ? WHERE id = (SELECT MIN(id) FROM receipt_payments WHERE receipt_id = ?)")
            .bind(tip + rounding)
            .bind(receipt_id)
            .execute(&fx.db)
            .await
            .unwrap();
    }

    async fn ctx_for(fx: &Fx) -> Ctx {
        Ctx {
            employee_id: fx.eid,
            business_id: fx.bid,
            name: "Owner".into(),
            email: "owner@example.test".into(),
            is_owner: true,
            backoffice: true,
            pos: true,
            perms: vec![],
            biz: crate::auth::load_business(&fx.db, fx.bid).await.unwrap(),
        }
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
        let refund = refund_all(&fx, b, b_line, 1.0).await;

        // ---- summary ----
        let t = totals(&fx.db, &f).await.unwrap();
        assert_eq!(
            t,
            Totals { gross: 2500, refunds: 700, discounts: 150, cost: 600, taxes: 108, tips: 0, rounding: 0, sales: 3, refund_count: 1 }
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
        assert_eq!(drinks.category.as_deref(), Some("Drinks"));
        assert_eq!((drinks.sold, drinks.refunded, drinks.net, drinks.cost), (3.0, 1.0, 1080, 400));
        let none = find(&cats, |r| r.name == "No category");
        assert_eq!(none.category, None);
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

        fx.cleanup();
    }

    #[tokio::test]
    async fn tips_and_rounding_stay_out_of_net_sales_and_taxes() {
        let fx = setup().await;
        let f = Filter { business_id: fx.bid, start: 0, end: timeutil::now() + 86_400, store: None, employee: None };
        // A: 1 large coffee on card: net 700, VAT 70, total 770; the customer adds a 1.50 tip -> card 920.
        let a = sell(&fx, vec![line(fx.large, 1.0, vec![])], vec![], fx.card, 770).await;
        // B: 1 small coffee + 1 cookie in cash: net 800, VAT 50, total 850; tip 1.00 and rounding −0.02 -> cash 948.
        let b = sell(&fx, vec![line(fx.small, 1.0, vec![]), line(fx.cookie, 1.0, vec![])], vec![], fx.cash, 850).await;
        // R: the cookie of B comes back (refunds never carry tip or rounding): cash refund 300.
        let cookie_line: i64 = sqlx::query_scalar("SELECT id FROM receipt_lines WHERE receipt_id = ? AND variant_id = ?")
            .bind(b)
            .bind(fx.cookie)
            .fetch_one(&fx.db)
            .await
            .unwrap();
        refund_all(&fx, b, cookie_line, 1.0).await;

        let before = totals(&fx.db, &f).await.unwrap();
        let taxes_before = by_tax(&fx.db, &f).await.unwrap();
        assert_eq!((before.tips, before.rounding), (0, 0));
        add_tip_and_rounding(&fx, a, 150, 0).await;
        add_tip_and_rounding(&fx, b, 100, -2).await;

        // Net sales, profit and taxes don't move; tips and rounding get their own totals.
        let t = totals(&fx.db, &f).await.unwrap();
        assert_eq!(t, Totals { tips: 250, rounding: -2, ..before });
        assert_eq!((t.gross, t.refunds, t.net(), t.profit(), t.taxes), (1500, 300, 1200, 700, 120));
        let taxes = by_tax(&fx.db, &f).await.unwrap();
        assert_eq!(
            taxes.iter().map(|r| (r.taxable, r.amount)).collect::<Vec<_>>(),
            taxes_before.iter().map(|r| (r.taxable, r.amount)).collect::<Vec<_>>()
        );
        assert_eq!(taxable_sales(&fx.db, &f).await.unwrap(), 1200);
        let days = totals_by_day(&fx.db, &f, 480).await.unwrap();
        assert_eq!(days[0].1, t);
        let emps = by_employee(&fx.db, &f).await.unwrap();
        assert_eq!((emps[0].t.tips, emps[0].t.net()), (250, 1200));

        // Payment types report what was collected, tips and rounding included.
        let pays = by_payment_type(&fx.db, &f).await.unwrap();
        let card = find(&pays, |p| p.name == "Card");
        assert_eq!((card.pay_amount, card.net()), (920, 920));
        let cash = find(&pays, |p| p.name == "Cash");
        assert_eq!((cash.pay_amount, cash.refund_amount, cash.net()), (948, 300, 648));

        // Expected cash: 10000 + cash 948 − refund 300 + paid in 500 − paid out 200.
        let s = shift_get(&fx.db, fx.bid, fx.shift).await.unwrap().unwrap();
        assert_eq!(s.expected(), 10948);
        assert_eq!(shift_totals(&fx.db, fx.bid, fx.shift).await.unwrap(), t);

        // The summary's KPI/columns: Tips and Rounding columns carry them, Net sales and Taxes don't.
        let ctx = ctx_for(&fx).await;
        let today = timeutil::local_date(timeutil::now(), 480);
        let bs = buckets(today, today, "day", &days);
        let csv = summary_csv(&ctx, &bs, &t, &Hidden::default());
        let col = |name: &str| csv[0].iter().position(|h| h == name).unwrap();
        let total_row = csv.last().unwrap();
        assert_eq!(total_row[0], "Total");
        assert_eq!(total_row[col("Net sales")], "12.00");
        assert_eq!(total_row[col("Taxes")], "1.20");
        assert_eq!(total_row[col("Tips")], "2.50");
        assert_eq!(total_row[col("Rounding")], "-0.02");
        assert_eq!(csv[1][col("Tips")], "2.50");

        fx.cleanup();
    }

    #[tokio::test]
    async fn column_picker_hides_columns_in_table_and_csv() {
        let fx = setup().await;
        let f = Filter { business_id: fx.bid, start: 0, end: timeutil::now() + 86_400, store: None, employee: None };
        let a = sell(&fx, vec![line(fx.large, 1.0, vec![])], vec![], fx.card, 770).await;
        add_tip_and_rounding(&fx, a, 150, 0).await;
        let ctx = ctx_for(&fx).await;

        // Nothing saved yet: every column shows.
        assert_eq!(hidden_columns(&fx.db, fx.eid, "sales").await.unwrap(), Hidden::default());
        let all = strs(&SUMMARY_COLS.iter().map(|c| c.key).collect::<Vec<_>>());
        assert!(hidden_from_shown(SUMMARY_COLS, &all).is_empty());

        // The picker posts the ticked keys; unknown keys are ignored.
        let shown: Vec<String> = all.iter().filter(|k| *k != "tips" && *k != "cost").cloned().chain(["bogus".to_string()]).collect();
        let hide = hidden_from_shown(SUMMARY_COLS, &shown);
        assert_eq!(hide, vec!["cost", "tips"]);
        save_hidden_columns(&fx.db, fx.eid, "sales", &hide).await.unwrap();
        let hidden = hidden_columns(&fx.db, fx.eid, "sales").await.unwrap();
        assert!(!hidden.shows("tips") && !hidden.shows("cost") && hidden.shows("net"));
        // Per employee and per report.
        assert_eq!(hidden_columns(&fx.db, fx.eid, "items").await.unwrap(), Hidden::default());
        assert_eq!(hidden_columns(&fx.db, fx.eid + 1, "sales").await.unwrap(), Hidden::default());
        // Saving again replaces the previous choice.
        save_hidden_columns(&fx.db, fx.eid, "items", &["category"]).await.unwrap();
        save_hidden_columns(&fx.db, fx.eid, "items", &["refunded"]).await.unwrap();
        let item_hidden = hidden_columns(&fx.db, fx.eid, "items").await.unwrap();
        assert!(item_hidden.shows("category") && !item_hidden.shows("refunded"));

        // CSV: hidden columns are gone from the header and every row.
        let t = totals(&fx.db, &f).await.unwrap();
        let today = timeutil::local_date(timeutil::now(), 480);
        let bs = buckets(today, today, "day", &totals_by_day(&fx.db, &f, 480).await.unwrap());
        let full = summary_csv(&ctx, &bs, &t, &Hidden::default());
        let picked = summary_csv(&ctx, &bs, &t, &hidden);
        assert_eq!(full[0].len(), 1 + SUMMARY_COLS.len());
        assert_eq!(picked[0].len(), full[0].len() - 2);
        assert!(!picked[0].iter().any(|h| h == "Tips" || h == "Cost of goods"));
        assert!(picked[0].iter().any(|h| h == "Net sales"));
        assert!(picked.iter().all(|r| r.len() == picked[0].len()));
        assert_eq!(picked.last().unwrap()[picked[0].iter().position(|h| h == "Net sales").unwrap()], "7.00");

        // Table: the same columns disappear.
        let html_full = summary_table(&ctx, "day", &bs, &t, &Hidden::default()).into_string();
        let html_picked = summary_table(&ctx, "day", &bs, &t, &hidden).into_string();
        assert!(html_full.contains(">Tips</th>") && html_full.contains(">Cost of goods</th>"));
        assert!(!html_picked.contains(">Tips</th>") && !html_picked.contains(">Cost of goods</th>"));
        assert!(html_picked.contains(">Net sales</th>"));
        assert!(!html_picked.contains("RM1.50"), "the tip amount is no longer shown");

        // Sales by item: hiding the category drops it from the CSV but keeps item and variant.
        let items = by_item(&fx.db, &f).await.unwrap();
        let only_cat = Hidden::parse("category");
        let item_csv = line_csv(&ctx, &items, true, &only_cat);
        assert_eq!(item_csv[0], strs(&["Item", "Variant", "Items sold", "Items refunded", "Net sales", "Cost of goods", "Gross profit"]));
        assert_eq!(item_csv[1][..3], strs(&["Coffee", "Large", "1"])[..]);
        assert!(!line_table(&ctx, &items, true, &only_cat).into_string().contains(">Category</th>"));

        // Payment types and employees use the same picker.
        let pays = by_payment_type(&fx.db, &f).await.unwrap();
        let (prow, ptotal) = payment_rows(&ctx, &pays);
        let pcsv = picked_csv(&["Payment type"], PAYMENT_COLS, &Hidden::parse("pay_n,refund_n"), &prow, Some(&ptotal));
        assert_eq!(pcsv[0], strs(&["Payment type", "Payment amount", "Refund amount", "Net amount"]));
        assert_eq!(pcsv[1], strs(&["Card", "9.20", "0.00", "9.20"]));
        assert!(pickable("employees").is_some() && pickable("receipts").is_none());

        fx.cleanup();
    }

    /// Every fixed-text key this file translates (ctx.t / ctx.tf literals), every column label, month and day
    /// name has a Malay translation (here or in `i18n::COMMON`).
    #[test]
    fn every_key_has_malay() {
        let src = include_str!("reports.rs");
        let mut keys: Vec<&str> = Vec::new();
        for pat in ["ctx.t(\"", "ctx.tf(\""] {
            for (i, _) in src.match_indices(pat) {
                let rest = &src[i + pat.len()..];
                keys.push(&rest[..rest.find('"').unwrap()]);
            }
        }
        keys.extend(PICKABLE.iter().flat_map(|(_, cols)| cols.iter().map(|c| c.label)));
        keys.extend(MONTHS);
        keys.extend(WEEKDAYS);
        keys.extend([
            "Starting cash", "Cash payments", "Cash refunds", "Paid in", "Paid out", "Gross sales", "Refunds", "Discounts",
            "Net sales", "Taxes", "Tips", "Rounding",
        ]);
        // i18n::COMMON words whose Malay is spelled the same (so `tr` can't tell they're translated)
        const SAME_IN_COMMON: &[&str] = &["Item", "Items", "Status"];
        let missing: Vec<&str> = keys
            .into_iter()
            .filter(|k| !MS.iter().any(|(en, _)| en == k) && crate::i18n::tr("ms", k) == *k && !SAME_IN_COMMON.contains(k))
            .collect();
        assert!(missing.is_empty(), "no Malay for {missing:?}");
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

/// Malay translations for this module (see src/i18n.rs).
pub const MS: crate::i18n::Dict = &[
    // report names
    ("Sales summary", "Ringkasan jualan"),
    ("Sales by item", "Jualan mengikut item"),
    ("Sales by category", "Jualan mengikut kategori"),
    ("Sales by employee", "Jualan mengikut pekerja"),
    ("Sales by payment type", "Jualan mengikut jenis pembayaran"),
    ("Receipts", "Resit"),
    ("Sales by modifier", "Jualan mengikut pengubah suai"),
    ("Discounts", "Diskaun"),
    ("Taxes", "Cukai"),
    ("Shifts", "Syif"),
    // money
    ("Gross sales", "Jualan kasar"),
    ("Refunds", "Bayaran balik"),
    ("Net sales", "Jualan bersih"),
    ("Cost of goods", "Kos barangan"),
    ("Gross profit", "Untung kasar"),
    ("Margin", "Margin"),
    ("Tips", "Tip"),
    ("Tip", "Tip"),
    ("Rounding", "Pembundaran"),
    ("Net sales, gross profit and taxes don't include tips or cash rounding.", "Jualan bersih, untung kasar dan cukai tidak termasuk tip atau pembundaran tunai."),
    // summary
    ("Period", "Tempoh"),
    ("Net sales by day", "Jualan bersih mengikut hari"),
    ("Net sales by week", "Jualan bersih mengikut minggu"),
    ("Net sales by month", "Jualan bersih mengikut bulan"),
    ("Week of {}", "Minggu bermula {}"),
    // column picker
    ("Columns", "Lajur"),
    ("Show these columns", "Papar lajur ini"),
    ("Keep at least one column.", "Kekalkan sekurang-kurangnya satu lajur."),
    // items & categories
    ("Items sold", "Item dijual"),
    ("Items refunded", "Item dipulangkan"),
    ("Top 5 items", "5 item teratas"),
    ("Share", "Bahagian"),
    ("No category", "Tiada kategori"),
    ("No items were sold in this period.", "Tiada item dijual dalam tempoh ini."),
    // employees
    ("Average sale", "Purata jualan"),
    ("No sales in this period.", "Tiada jualan dalam tempoh ini."),
    // payment types
    ("Payment type", "Jenis pembayaran"),
    ("Payment transactions", "Transaksi bayaran"),
    ("Payment amount", "Amaun bayaran"),
    ("Refund transactions", "Transaksi bayaran balik"),
    ("Refund amount", "Amaun bayaran balik"),
    ("Net amount", "Amaun bersih"),
    ("No payments in this period.", "Tiada bayaran dalam tempoh ini."),
    ("Payment amounts are what was collected, so they include tips and cash rounding.", "Amaun bayaran ialah wang yang diterima, jadi ia termasuk tip dan pembundaran tunai."),
    // receipts
    ("Refund", "Bayaran balik"),
    ("Sale", "Jualan"),
    ("Sales", "Jualan"),
    ("Cancelled", "Dibatalkan"),
    ("All receipts", "Semua resit"),
    ("Receipt number", "Nombor resit"),
    ("No receipts match.", "Tiada resit yang sepadan."),
    ("Receipt", "Resit"),
    ("Type", "Jenis"),
    ("← Receipts", "← Resit"),
    ("Cancel receipt", "Batalkan resit"),
    ("Cancel this receipt? Reports will ignore it, and stock and the customer's points and spend are put back.", "Batalkan resit ini? Laporan tidak akan mengambil kiranya, dan stok serta mata dan perbelanjaan pelanggan akan dikembalikan."),
    ("Refunded", "Dibayar balik"),
    ("Points earned", "Mata diperoleh"),
    ("Points redeemed", "Mata ditebus"),
    ("Details", "Butiran"),
    ("POS device", "Peranti POS"),
    ("Dining option", "Pilihan makan"),
    ("Shift", "Syif"),
    ("View shift", "Lihat syif"),
    ("Refund of", "Bayaran balik bagi"),
    ("Receipt #{}", "Resit #{}"),
    ("Gross", "Kasar"),
    ("Discount", "Diskaun"),
    ("Net", "Bersih"),
    ("Totals", "Jumlah"),
    ("Subtotal", "Subjumlah"),
    ("(included)", "(termasuk)"),
    ("Amount paid", "Amaun dibayar"),
    ("Payments", "Bayaran"),
    ("No payments recorded.", "Tiada bayaran direkodkan."),
    // modifiers, discounts, taxes
    ("Modifier", "Pengubah suai"),
    ("Option", "Pilihan"),
    ("Quantity sold", "Kuantiti dijual"),
    ("No modifiers were sold in this period.", "Tiada pengubah suai dijual dalam tempoh ini."),
    ("Applied", "Digunakan"),
    ("Amount", "Jumlah"),
    ("No discounts were applied in this period.", "Tiada diskaun digunakan dalam tempoh ini."),
    ("Taxable sales", "Jualan bercukai"),
    ("Non-taxable sales", "Jualan tidak bercukai"),
    ("Total taxes", "Jumlah cukai"),
    ("No taxes were charged in this period.", "Tiada cukai dikenakan dalam tempoh ini."),
    ("Tax", "Cukai"),
    ("Rate", "Kadar"),
    ("Tax amount", "Amaun cukai"),
    ("Included in price", "Termasuk dalam harga"),
    ("Added to price", "Ditambah pada harga"),
    // shifts
    ("No shifts in this period.", "Tiada syif dalam tempoh ini."),
    ("Opened", "Dibuka"),
    ("Closed", "Ditutup"),
    ("Open", "Terbuka"),
    ("Expected cash", "Tunai dijangka"),
    ("Actual cash", "Tunai sebenar"),
    ("Difference", "Perbezaan"),
    ("← Shifts", "← Syif"),
    ("Still open", "Masih dibuka"),
    ("{} sales, {} refunds", "{} jualan, {} bayaran balik"),
    ("Cash drawer", "Laci tunai"),
    ("Starting cash", "Tunai permulaan"),
    ("Cash payments", "Bayaran tunai"),
    ("Cash refunds", "Bayaran balik tunai"),
    ("Paid in", "Tunai masuk"),
    ("Paid out", "Tunai keluar"),
    ("Cash payments include cash tips and cash rounding.", "Bayaran tunai termasuk tip tunai dan pembundaran tunai."),
    ("No payments in this shift.", "Tiada bayaran dalam syif ini."),
    ("Pay in / pay out", "Masuk / keluar tunai"),
    ("No cash was paid in or out.", "Tiada wang tunai dimasukkan atau dikeluarkan."),
    ("Time", "Masa"),
    ("Comment", "Komen"),
    ("Shift {}", "Syif {}"),
    // dates
    ("Jan", "Jan"),
    ("Feb", "Feb"),
    ("Mar", "Mac"),
    ("Apr", "Apr"),
    ("May", "Mei"),
    ("Jun", "Jun"),
    ("Jul", "Jul"),
    ("Aug", "Ogo"),
    ("Sep", "Sep"),
    ("Oct", "Okt"),
    ("Nov", "Nov"),
    ("Dec", "Dis"),
    ("Mon", "Isn"),
    ("Tue", "Sel"),
    ("Wed", "Rab"),
    ("Thu", "Kha"),
    ("Fri", "Jum"),
    ("Sat", "Sab"),
    ("Sun", "Ahd"),
];
