//! Sale, refund and cancellation engine. All money is minor units.
//!
//! Rules (shared with the reports):
//! - line gross = (unit price + modifier prices) x quantity
//! - receipt discounts (percent then amount, in the order given, then redeemed loyalty points) are spread
//!   over lines in proportion to their gross; line net = gross - line discount
//! - taxes are computed per line on its net: included taxes are carved out of the net, added taxes are
//!   charged on top of the pre-tax base
//! - receipt total (amount paid) = net + added taxes
//! - refunds are separate receipts (kind = 'refund') with positive amounts; reports subtract them
//! - cancelled receipts are ignored by reports

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

use crate::{
    db::variant_label,
    i18n::{t, tf},
    money, stock, timeutil,
};

#[derive(Debug, Clone, Deserialize)]
pub struct LineInput {
    pub variant_id: i64,
    pub quantity: f64,
    /// Required for variable-price items, ignored otherwise.
    #[serde(default)]
    pub price: Option<i64>,
    #[serde(default)]
    pub modifier_option_ids: Vec<i64>,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PaymentInput {
    pub payment_type_id: i64,
    pub amount: i64,
    /// Card approval code, DuitNow reference, etc.
    #[serde(default)]
    pub reference: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SaleInput {
    pub store_id: i64,
    #[serde(default)]
    pub device_id: Option<i64>,
    #[serde(default)]
    pub customer_id: Option<i64>,
    #[serde(default)]
    pub dining_option_id: Option<i64>,
    #[serde(default)]
    pub note: String,
    pub lines: Vec<LineInput>,
    #[serde(default)]
    pub discount_ids: Vec<i64>,
    /// Loyalty points to redeem (minor units of currency).
    #[serde(default)]
    pub redeem_points: i64,
    /// Tip added by the customer (minor units), collected on top of the total.
    #[serde(default)]
    pub tip: i64,
    #[serde(default)]
    pub payments: Vec<PaymentInput>,
    /// Offline sales only (Mode::Sync): unique id made by the till, when it happened, and its receipt number.
    #[serde(default)]
    pub client_uuid: Option<String>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub number: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct SaleResult {
    /// 0 for a quote
    pub receipt_id: i64,
    pub number: String,
    pub gross: i64,
    pub discount: i64,
    pub net: i64,
    pub tax_added: i64,
    pub tax_included: i64,
    /// net + added taxes (what reports count)
    pub total: i64,
    pub tip: i64,
    /// signed cash-rounding adjustment
    pub rounding: i64,
    /// money collected: total + tip + rounding
    pub due: i64,
    pub change: i64,
    pub points_earned: i64,
    pub points_redeemed: i64,
}

/// Round a cash amount to the nearest `step` (half up), e.g. 1003 → 1005 for step 5. Step 0 = no rounding.
pub fn round_cash(amount: i64, step: i64) -> i64 {
    if step <= 1 {
        return amount;
    }
    let r = amount.rem_euclid(step);
    if r * 2 >= step { amount - r + step } else { amount - r }
}

/// `Quote` computes the totals without writing anything or checking payments and shifts.
/// `Sync` records a sale the till already completed offline: the money was taken, so it keeps the
/// till's prices, time and receipt number, doesn't need an open shift, accepts items removed since,
/// records payments as tendered, and is idempotent on `client_uuid`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Quote,
    Commit,
    Sync,
}

/// A business-rule failure the cashier should see (as opposed to an internal error).
#[derive(Debug)]
pub struct Rejected(pub String);
impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Rejected {}

fn reject<T>(msg: impl Into<String>) -> anyhow::Result<T> {
    Err(anyhow::Error::new(Rejected(msg.into())))
}

/// If `e` is a business-rule rejection, its message.
pub fn rejection(e: &anyhow::Error) -> Option<String> {
    e.downcast_ref::<Rejected>().map(|r| r.0.clone())
}

#[derive(sqlx::FromRow)]
struct VariantRow {
    item_id: i64,
    item_name: String,
    category_id: Option<i64>,
    opt1: String,
    opt2: String,
    opt3: String,
    price: Option<i64>,
    store_price: Option<i64>,
    available: Option<bool>,
}

#[derive(Clone)]
struct TaxDef {
    id: i64,
    name: String,
    rate: f64,
    included: bool,
}

struct CalcLine {
    variant_id: i64,
    item_id: i64,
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
    note: String,
    modifiers: Vec<(i64, i64, String, i64)>, // modifier_id, option_id, name, amount (price x qty)
    taxes: Vec<TaxDef>,
    /// computed: (tax, taxable base, amount)
    line_taxes: Vec<(TaxDef, i64, i64)>,
}

/// Split `total` over `weights` proportionally, exactly (largest remainder).
pub fn spread(total: i64, weights: &[i64]) -> Vec<i64> {
    let sum: i64 = weights.iter().sum();
    if sum <= 0 || total == 0 {
        return vec![0; weights.len()];
    }
    let mut out: Vec<i64> = Vec::with_capacity(weights.len());
    let mut rems: Vec<(usize, f64)> = Vec::new();
    let mut used = 0;
    for (i, w) in weights.iter().enumerate() {
        let exact = total as f64 * (*w as f64) / sum as f64;
        let fl = exact.floor() as i64;
        out.push(fl);
        used += fl;
        rems.push((i, exact - fl as f64));
    }
    rems.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let mut left = total - used;
    for (i, _) in rems {
        if left <= 0 {
            break;
        }
        out[i] += 1;
        left -= 1;
    }
    out
}

/// Records a sale. Validates everything against the business, moves stock, updates the customer.
/// With `Mode::Quote` it only computes the totals.
pub async fn record_sale(
    conn: &mut SqliteConnection,
    business_id: i64,
    employee_id: i64,
    input: &SaleInput,
    mode: Mode,
) -> anyhow::Result<SaleResult> {
    if input.lines.is_empty() {
        return reject(t("The ticket is empty."));
    }
    let sync = mode == Mode::Sync;
    if sync {
        let Some(uuid) = input.client_uuid.as_deref().filter(|u| !u.trim().is_empty() && u.len() <= 64) else {
            return reject(t("An offline sale is missing its id."));
        };
        // already synced: hand back the same receipt instead of recording it twice
        let existing: Option<(i64, String, i64, i64, i64, i64, i64, i64, i64, i64, i64, i64)> = sqlx::query_as(
            "SELECT id, number, gross, discount, net, tax_added, tax_included, total, tip, rounding, points_earned, points_redeemed \
             FROM receipts WHERE business_id = ? AND client_uuid = ?",
        )
        .bind(business_id)
        .bind(uuid)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some((id, number, gross, discount, net, tax_added, tax_included, total, tip, rounding, earned, redeemed)) = existing {
            return Ok(SaleResult {
                receipt_id: id, number, gross, discount, net, tax_added, tax_included, total, tip, rounding,
                due: total + tip + rounding, change: 0, points_earned: earned, points_redeemed: redeemed,
            });
        }
    }
    let store_ok: Option<i64> = sqlx::query_scalar("SELECT id FROM stores WHERE id = ? AND business_id = ?")
        .bind(input.store_id)
        .bind(business_id)
        .fetch_optional(&mut *conn)
        .await?;
    if store_ok.is_none() {
        return reject(t("Unknown store."));
    }
    if let Some(d) = input.device_id {
        let ok: Option<i64> = sqlx::query_scalar("SELECT id FROM pos_devices WHERE id = ? AND store_id = ? AND business_id = ?")
            .bind(d)
            .bind(input.store_id)
            .bind(business_id)
            .fetch_optional(&mut *conn)
            .await?;
        if ok.is_none() {
            return reject(t("That POS device doesn't belong to this store."));
        }
    }
    if let Some(d) = input.dining_option_id {
        let ok: Option<i64> = sqlx::query_scalar("SELECT id FROM dining_options WHERE id = ? AND store_id = ? AND business_id = ?")
            .bind(d)
            .bind(input.store_id)
            .bind(business_id)
            .fetch_optional(&mut *conn)
            .await?;
        if ok.is_none() {
            return reject(t("Unknown dining option."));
        }
    }
    let customer: Option<(i64, i64)> = match input.customer_id {
        Some(c) => {
            let row: Option<(i64, i64)> = sqlx::query_as("SELECT id, points FROM customers WHERE id = ? AND business_id = ?")
                .bind(c)
                .bind(business_id)
                .fetch_optional(&mut *conn)
                .await?;
            if row.is_none() {
                return reject(t("Unknown customer."));
            }
            row
        }
        None => None,
    };
    let (loyalty_pct, feat_shifts, decimals): (f64, bool, i64) =
        sqlx::query_as("SELECT loyalty_percent, feat_shifts, currency_decimals FROM businesses WHERE id = ?")
            .bind(business_id)
            .fetch_one(&mut *conn)
            .await?;
    let shift_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM shifts WHERE business_id = ? AND store_id = ? AND closed_at IS NULL \
         AND (device_id IS ? OR ? IS NULL) ORDER BY opened_at DESC LIMIT 1",
    )
    .bind(business_id)
    .bind(input.store_id)
    .bind(input.device_id)
    .bind(input.device_id)
    .fetch_optional(&mut *conn)
    .await?;
    if mode == Mode::Commit && feat_shifts && shift_id.is_none() {
        return reject(t("Open a shift before taking sales."));
    }

    // ---- lines ----
    let mut lines: Vec<CalcLine> = Vec::new();
    for li in &input.lines {
        if !(li.quantity > 0.0) || !li.quantity.is_finite() {
            return reject(t("Quantities must be more than zero."));
        }
        let v: Option<VariantRow> = sqlx::query_as(
            "SELECT i.id AS item_id, i.name AS item_name, i.category_id, v.opt1, v.opt2, v.opt3, v.price, \
                    vs.price AS store_price, vs.available \
             FROM variants v JOIN items i ON i.id = v.item_id \
             LEFT JOIN variant_stores vs ON vs.variant_id = v.id AND vs.store_id = ? \
             WHERE v.id = ? AND i.business_id = ? AND (i.deleted = 0 OR ?)",
        )
        .bind(input.store_id)
        .bind(li.variant_id)
        .bind(business_id)
        .bind(sync)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(v) = v else { return reject(t("An item on the ticket no longer exists.")) };
        if v.available == Some(false) && !sync {
            return reject(tf("{} isn't sold in this store.", &[&v.item_name]));
        }
        // an offline sale keeps the price the customer actually paid
        let synced_price = if sync { li.price.filter(|p| *p >= 0) } else { None };
        let unit = match synced_price.or(v.store_price).or(v.price) {
            Some(p) => p,
            None => match li.price {
                Some(p) if p >= 0 => p,
                _ => return reject(tf("Enter a price for {}.", &[&v.item_name])),
            },
        };
        let mut mods = Vec::new();
        let mut mod_unit = 0i64;
        for oid in &li.modifier_option_ids {
            let m: Option<(i64, String, i64)> = sqlx::query_as(
                "SELECT o.modifier_id, o.name, o.price FROM modifier_options o \
                 JOIN item_modifiers im ON im.modifier_id = o.modifier_id \
                 WHERE o.id = ? AND im.item_id = ?",
            )
            .bind(oid)
            .bind(v.item_id)
            .fetch_optional(&mut *conn)
            .await?;
            let Some((mid, mname, mprice)) = m else { return reject(t("A modifier on the ticket isn't available for its item.")) };
            mod_unit += mprice;
            mods.push((mid, *oid, mname, money::round(mprice as f64 * li.quantity)));
        }
        // taxes on the item, minus any the ticket's dining option is exempt from
        let taxes: Vec<(i64, String, f64, String)> = sqlx::query_as(
            "SELECT t.id, t.name, t.rate, t.kind FROM item_taxes it JOIN taxes t ON t.id = it.tax_id WHERE it.item_id = ? \
             AND NOT EXISTS (SELECT 1 FROM tax_dining_exempt x WHERE x.tax_id = t.id AND x.dining_option_id = ?) ORDER BY t.id",
        )
        .bind(v.item_id)
        .bind(input.dining_option_id)
        .fetch_all(&mut *conn)
        .await?;
        let unit_cost = stock::unit_cost(conn, li.variant_id).await?;
        let gross = money::round((unit + mod_unit) as f64 * li.quantity);
        lines.push(CalcLine {
            variant_id: li.variant_id,
            item_id: v.item_id,
            category_id: v.category_id,
            name: v.item_name,
            variant_name: variant_label(&v.opt1, &v.opt2, &v.opt3),
            quantity: li.quantity,
            unit_price: unit,
            gross,
            discount: 0,
            net: gross,
            tax: 0,
            cost: money::round(unit_cost as f64 * li.quantity),
            note: li.note.clone(),
            modifiers: mods,
            taxes: taxes
                .into_iter()
                .map(|(id, name, rate, kind)| TaxDef { id, name, rate, included: kind == "included" })
                .collect(),
            line_taxes: Vec::new(),
        });
    }
    let gross: i64 = lines.iter().map(|l| l.gross).sum();

    // ---- discounts ----
    let mut remaining = gross;
    let mut applied: Vec<(Option<i64>, String, i64)> = Vec::new();
    for did in &input.discount_ids {
        let d: Option<(String, String, f64)> =
            sqlx::query_as("SELECT name, kind, value FROM discounts WHERE id = ? AND business_id = ?")
                .bind(did)
                .bind(business_id)
                .fetch_optional(&mut *conn)
                .await?;
        let Some((name, kind, value)) = d else { return reject(t("Unknown discount.")) };
        let amt = if kind == "percent" {
            money::round(remaining as f64 * value.clamp(0.0, 100.0) / 100.0)
        } else {
            (value.round() as i64).clamp(0, remaining)
        };
        if amt > 0 {
            remaining -= amt;
            applied.push((Some(*did), name, amt));
        }
    }
    let mut redeemed = 0;
    if input.redeem_points > 0 {
        let Some((_, balance)) = customer else { return reject(t("Pick a customer to redeem points.")) };
        if input.redeem_points > balance {
            return reject(t("The customer doesn't have that many points."));
        }
        redeemed = input.redeem_points.min(remaining);
        if redeemed > 0 {
            remaining -= redeemed;
            applied.push((None, t("Loyalty points").into(), redeemed));
        }
    }
    let discount_total = gross - remaining;
    let shares = spread(discount_total, &lines.iter().map(|l| l.gross).collect::<Vec<_>>());

    // ---- taxes ----
    // per tax id: (name, rate, kind, taxable base, amount)
    let mut tax_totals: BTreeMap<i64, (String, f64, &'static str, i64, i64)> = BTreeMap::new();
    let (mut tax_added, mut tax_included) = (0i64, 0i64);
    for (l, share) in lines.iter_mut().zip(shares) {
        l.discount = share;
        l.net = l.gross - share;
        let incl_rate: f64 = l.taxes.iter().filter(|t| t.included).map(|t| t.rate / 100.0).sum();
        let base = l.net as f64 / (1.0 + incl_rate);
        for t in l.taxes.clone() {
            let amt = money::round(base * t.rate / 100.0);
            l.line_taxes.push((t.clone(), money::round(base), amt));
            l.tax += amt;
            if t.included {
                tax_included += amt;
            } else {
                tax_added += amt;
            }
            let e = tax_totals
                .entry(t.id)
                .or_insert((t.name.clone(), t.rate, if t.included { "included" } else { "added" }, 0, 0));
            e.3 += money::round(base);
            e.4 += amt;
        }
    }
    let net: i64 = lines.iter().map(|l| l.net).sum();
    let total = net + tax_added;
    let cost: i64 = lines.iter().map(|l| l.cost).sum();
    if input.tip < 0 {
        return reject(t("The tip can't be negative."));
    }
    let tip = input.tip;
    let points_earned = if customer.is_some() { money::round(total as f64 * loyalty_pct / 100.0).max(0) } else { 0 };
    if mode == Mode::Quote {
        return Ok(SaleResult {
            gross,
            discount: discount_total,
            net,
            tax_added,
            tax_included,
            total,
            tip,
            due: total + tip,
            points_earned,
            points_redeemed: redeemed,
            ..Default::default()
        });
    }

    // ---- payments, with cash rounding ----
    // (payment type id, name, method, amount, rounding step)
    let mut pays: Vec<(i64, String, String, i64, i64, String)> = Vec::new();
    let mut tendered = 0i64;
    for p in &input.payments {
        if p.amount < 0 {
            return reject(t("Payment amounts can't be negative."));
        }
        let pt: Option<(String, String, i64)> =
            sqlx::query_as("SELECT name, method, rounding FROM payment_types WHERE id = ? AND business_id = ?")
                .bind(p.payment_type_id)
                .bind(business_id)
                .fetch_optional(&mut *conn)
                .await?;
        let Some((name, method, step)) = pt else { return reject(t("Unknown payment type.")) };
        tendered += p.amount;
        let step = if method == "cash" { step.max(0) } else { 0 };
        pays.push((p.payment_type_id, name, method, p.amount, step, p.reference.trim().chars().take(60).collect()));
    }
    let due = total + tip;
    // Cash rounding applies to what is left for the rounding cash payment after the other payments.
    let rounding = match pays.iter().find(|p| p.4 > 0) {
        Some(rp) => {
            let others: i64 = pays.iter().filter(|p| p.4 == 0).map(|p| p.3).sum();
            let left = (due - others).max(0);
            round_cash(left, rp.4) - left
        }
        None => 0,
    };
    let collect = due + rounding;
    if tendered < collect && !sync {
        return reject(tf("Payment is short by {}.", &[&money::fmt_amount(collect - tendered, decimals as u32)]));
    }
    let non_cash: i64 = pays.iter().filter(|p| p.2 != "cash").map(|p| p.3).sum();
    if non_cash > due && !sync {
        return reject(t("Only cash payments can be more than the amount due."));
    }
    // record applied amounts so payments add up to what is collected; change comes out of cash
    let mut change = tendered - collect;
    for p in pays.iter_mut().rev() {
        if change == 0 {
            break;
        }
        if p.2 == "cash" {
            let take = change.min(p.3);
            p.3 -= take;
            change -= take;
        }
    }
    let change = (tendered - collect).max(0);

    // ---- persist ----
    let now = match (sync, input.created_at) {
        // offline time, never in the future and at most 30 days back
        (true, Some(at)) => at.clamp(timeutil::now() - 30 * 86400, timeutil::now()),
        _ => timeutil::now(),
    };
    let seq: i64 = sqlx::query_scalar("UPDATE businesses SET next_receipt_no = next_receipt_no + 1 WHERE id = ? RETURNING next_receipt_no - 1")
        .bind(business_id)
        .fetch_one(&mut *conn)
        .await?;
    let number = match input.number.as_deref().map(str::trim).filter(|n| sync && !n.is_empty() && n.len() <= 40) {
        Some(n) => n.to_string(),
        None => format!("{}-{}", input.device_id.unwrap_or(0), 1000 + seq),
    };
    let rid: i64 = sqlx::query_scalar(
        "INSERT INTO receipts (business_id, number, kind, store_id, device_id, employee_id, customer_id, dining_option_id, \
         shift_id, created_at, gross, discount, net, tax_added, tax_included, total, cost, points_earned, points_redeemed, note, \
         tip, rounding, client_uuid, offline) VALUES (?,?,'sale',?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) RETURNING id",
    )
    .bind(business_id)
    .bind(&number)
    .bind(input.store_id)
    .bind(input.device_id)
    .bind(employee_id)
    .bind(input.customer_id)
    .bind(input.dining_option_id)
    .bind(shift_id)
    .bind(now)
    .bind(gross)
    .bind(discount_total)
    .bind(net)
    .bind(tax_added)
    .bind(tax_included)
    .bind(total)
    .bind(cost)
    .bind(points_earned)
    .bind(redeemed)
    .bind(input.note.trim())
    .bind(tip)
    .bind(rounding)
    .bind(if sync { input.client_uuid.as_deref() } else { None })
    .bind(sync)
    .fetch_one(&mut *conn)
    .await?;
    for l in &lines {
        let lid: i64 = sqlx::query_scalar(
            "INSERT INTO receipt_lines (receipt_id, variant_id, item_id, category_id, name, variant_name, quantity, unit_price, \
             gross, discount, net, tax, cost, note) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?) RETURNING id",
        )
        .bind(rid)
        .bind(l.variant_id)
        .bind(l.item_id)
        .bind(l.category_id)
        .bind(&l.name)
        .bind(&l.variant_name)
        .bind(l.quantity)
        .bind(l.unit_price)
        .bind(l.gross)
        .bind(l.discount)
        .bind(l.net)
        .bind(l.tax)
        .bind(l.cost)
        .bind(l.note.trim())
        .fetch_one(&mut *conn)
        .await?;
        for (mid, oid, name, amount) in &l.modifiers {
            sqlx::query("INSERT INTO receipt_line_modifiers (receipt_id, line_id, modifier_id, option_id, name, amount) VALUES (?,?,?,?,?,?)")
                .bind(rid)
                .bind(lid)
                .bind(mid)
                .bind(oid)
                .bind(name)
                .bind(amount)
                .execute(&mut *conn)
                .await?;
        }
        for (t, taxable, amount) in &l.line_taxes {
            sqlx::query(
                "INSERT INTO receipt_line_taxes (receipt_id, line_id, tax_id, name, rate, kind, taxable, amount) VALUES (?,?,?,?,?,?,?,?)",
            )
            .bind(rid)
            .bind(lid)
            .bind(t.id)
            .bind(&t.name)
            .bind(t.rate)
            .bind(if t.included { "included" } else { "added" })
            .bind(taxable)
            .bind(amount)
            .execute(&mut *conn)
            .await?;
        }
        stock::for_sale(conn, business_id, input.store_id, employee_id, l.variant_id, l.quantity, -1.0, rid).await?;
    }
    for (did, name, amt) in &applied {
        sqlx::query("INSERT INTO receipt_discounts (receipt_id, discount_id, name, amount) VALUES (?,?,?,?)")
            .bind(rid)
            .bind(did)
            .bind(name)
            .bind(amt)
            .execute(&mut *conn)
            .await?;
    }
    for (tid, (name, rate, kind, taxable, amt)) in &tax_totals {
        sqlx::query("INSERT INTO receipt_taxes (receipt_id, tax_id, name, rate, kind, taxable, amount) VALUES (?,?,?,?,?,?,?)")
            .bind(rid)
            .bind(tid)
            .bind(name)
            .bind(rate)
            .bind(kind)
            .bind(taxable)
            .bind(amt)
            .execute(&mut *conn)
            .await?;
    }
    for (ptid, name, method, amt, _, reference) in &pays {
        if *amt > 0 || collect == 0 {
            sqlx::query("INSERT INTO receipt_payments (receipt_id, payment_type_id, name, method, amount, reference) VALUES (?,?,?,?,?,?)")
                .bind(rid)
                .bind(ptid)
                .bind(name)
                .bind(method)
                .bind(amt)
                .bind(reference)
                .execute(&mut *conn)
                .await?;
        }
    }
    if let Some((cid, _)) = customer {
        sqlx::query(
            "UPDATE customers SET points = points + ? - ?, visits = visits + 1, total_spent = total_spent + ?, \
             first_visit = COALESCE(first_visit, ?), last_visit = ? WHERE id = ?",
        )
        .bind(points_earned)
        .bind(redeemed)
        .bind(total)
        .bind(now)
        .bind(now)
        .bind(cid)
        .execute(&mut *conn)
        .await?;
    }
    Ok(SaleResult {
        receipt_id: rid,
        number,
        gross,
        discount: discount_total,
        net,
        tax_added,
        tax_included,
        total,
        tip,
        rounding,
        due: collect,
        change,
        points_earned,
        points_redeemed: redeemed,
    })
}

#[derive(Debug, Clone, Deserialize)]
pub struct RefundLineInput {
    pub line_id: i64,
    pub quantity: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RefundInput {
    pub receipt_id: i64,
    pub lines: Vec<RefundLineInput>,
    #[serde(default)]
    pub device_id: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct OrigLine {
    id: i64,
    variant_id: i64,
    item_id: i64,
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
}

/// Refunds some or all of a sale's lines. Amounts are scaled from the original lines; money goes back to the
/// original payment types in proportion; loyalty points earned and redeemed are reversed in proportion.
pub async fn record_refund(
    conn: &mut SqliteConnection,
    business_id: i64,
    employee_id: i64,
    input: &RefundInput,
) -> anyhow::Result<SaleResult> {
    let orig: Option<(i64, String, i64, Option<i64>, Option<i64>, i64, i64, i64, i64, i64, bool)> = sqlx::query_as(
        "SELECT id, kind, store_id, customer_id, dining_option_id, net, tax_added, total, points_earned, points_redeemed, cancelled \
         FROM receipts WHERE id = ? AND business_id = ?",
    )
    .bind(input.receipt_id)
    .bind(business_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((oid, kind, store_id, customer_id, dining, o_net, o_tax_added, o_total, o_earned, o_redeemed, cancelled)) = orig else {
        return reject(t("Receipt not found."));
    };
    if kind != "sale" || cancelled {
        return reject(t("Only active sale receipts can be refunded."));
    }
    let olines: Vec<OrigLine> = sqlx::query_as(
        "SELECT id, variant_id, item_id, category_id, name, variant_name, quantity, unit_price, gross, discount, net, tax, cost, refunded_qty \
         FROM receipt_lines WHERE receipt_id = ?",
    )
    .bind(oid)
    .fetch_all(&mut *conn)
    .await?;

    struct RLine<'a> {
        o: &'a OrigLine,
        qty: f64,
        gross: i64,
        discount: i64,
        net: i64,
        tax: i64,
        cost: i64,
        ratio: f64,
    }
    let mut rl: Vec<RLine> = Vec::new();
    for want in &input.lines {
        if want.quantity <= 0.0 {
            continue;
        }
        let Some(o) = olines.iter().find(|l| l.id == want.line_id) else { return reject(t("That line isn't on this receipt.")) };
        if want.quantity > o.quantity - o.refunded_qty + 1e-9 {
            return reject(tf("Can't refund more {} than was sold.", &[&o.name]));
        }
        let ratio = want.quantity / o.quantity;
        rl.push(RLine {
            o,
            qty: want.quantity,
            gross: money::round(o.gross as f64 * ratio),
            discount: money::round(o.discount as f64 * ratio),
            net: money::round(o.net as f64 * ratio),
            tax: money::round(o.tax as f64 * ratio),
            cost: money::round(o.cost as f64 * ratio),
            ratio,
        });
    }
    if rl.is_empty() {
        return reject(t("Pick at least one item to refund."));
    }
    let gross: i64 = rl.iter().map(|l| l.gross).sum();
    let discount: i64 = rl.iter().map(|l| l.discount).sum();
    let net: i64 = rl.iter().map(|l| l.net).sum();
    let cost: i64 = rl.iter().map(|l| l.cost).sum();
    // Taxes: reverse exactly what each refunded line was charged (scaled by the refunded quantity).
    type LineTax = (Option<i64>, String, f64, String, i64, i64); // tax_id, name, rate, kind, taxable, amount
    let mut line_taxes: Vec<Vec<LineTax>> = Vec::with_capacity(rl.len());
    for l in rl.iter_mut() {
        let orig: Vec<LineTax> = sqlx::query_as(
            "SELECT tax_id, name, rate, kind, taxable, amount FROM receipt_line_taxes WHERE line_id = ? ORDER BY id",
        )
        .bind(l.o.id)
        .fetch_all(&mut *conn)
        .await?;
        let scaled: Vec<LineTax> = if orig.is_empty() && l.o.tax > 0 {
            // receipts recorded before per-line taxes: attribute the line's tax to the receipt's dominant kind
            let kind = if o_tax_added > 0 { "added" } else { "included" };
            vec![(None, "Tax".into(), 0.0, kind.into(), l.net, l.tax)]
        } else {
            orig.into_iter()
                .map(|(id, n, r, k, taxable, amt)| (id, n, r, k, money::round(taxable as f64 * l.ratio), money::round(amt as f64 * l.ratio)))
                .collect()
        };
        l.tax = scaled.iter().map(|t| t.5).sum();
        line_taxes.push(scaled);
    }
    let tax_added: i64 = line_taxes.iter().flatten().filter(|t| t.3 == "added").map(|t| t.5).sum();
    let tax_included: i64 = line_taxes.iter().flatten().filter(|t| t.3 != "added").map(|t| t.5).sum();
    let total = net + tax_added;
    let o_gross: i64 = olines.iter().map(|l| l.gross).sum();
    let gross_share = if o_gross > 0 { gross as f64 / o_gross as f64 } else { 0.0 };
    let total_share = if o_total > 0 { total as f64 / o_total as f64 } else { 0.0 };
    let _ = o_net;
    // points were earned on the amount paid, and redeemed points were spread like a discount (by gross)
    let points_earned_back = money::round(o_earned as f64 * total_share);
    let points_redeemed_back = money::round(o_redeemed as f64 * gross_share);

    let now = timeutil::now();
    let seq: i64 = sqlx::query_scalar("UPDATE businesses SET next_receipt_no = next_receipt_no + 1 WHERE id = ? RETURNING next_receipt_no - 1")
        .bind(business_id)
        .fetch_one(&mut *conn)
        .await?;
    let number = format!("{}-{}", input.device_id.unwrap_or(0), 1000 + seq);
    let shift_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM shifts WHERE business_id = ? AND store_id = ? AND closed_at IS NULL ORDER BY opened_at DESC LIMIT 1",
    )
    .bind(business_id)
    .bind(store_id)
    .fetch_optional(&mut *conn)
    .await?;
    let rid: i64 = sqlx::query_scalar(
        "INSERT INTO receipts (business_id, number, kind, refund_of, store_id, device_id, employee_id, customer_id, dining_option_id, \
         shift_id, created_at, gross, discount, net, tax_added, tax_included, total, cost, points_earned, points_redeemed) \
         VALUES (?,?,'refund',?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) RETURNING id",
    )
    .bind(business_id)
    .bind(&number)
    .bind(oid)
    .bind(store_id)
    .bind(input.device_id)
    .bind(employee_id)
    .bind(customer_id)
    .bind(dining)
    .bind(shift_id)
    .bind(now)
    .bind(gross)
    .bind(discount)
    .bind(net)
    .bind(tax_added)
    .bind(tax_included)
    .bind(total)
    .bind(cost)
    .bind(points_earned_back)
    .bind(points_redeemed_back)
    .fetch_one(&mut *conn)
    .await?;
    for (l, ltaxes) in rl.iter().zip(&line_taxes) {
        let lid: i64 = sqlx::query_scalar(
            "INSERT INTO receipt_lines (receipt_id, variant_id, item_id, category_id, name, variant_name, quantity, unit_price, \
             gross, discount, net, tax, cost) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?) RETURNING id",
        )
        .bind(rid)
        .bind(l.o.variant_id)
        .bind(l.o.item_id)
        .bind(l.o.category_id)
        .bind(&l.o.name)
        .bind(&l.o.variant_name)
        .bind(l.qty)
        .bind(l.o.unit_price)
        .bind(l.gross)
        .bind(l.discount)
        .bind(l.net)
        .bind(l.tax)
        .bind(l.cost)
        .fetch_one(&mut *conn)
        .await?;
        let mods: Vec<(Option<i64>, Option<i64>, String, i64)> =
            sqlx::query_as("SELECT modifier_id, option_id, name, amount FROM receipt_line_modifiers WHERE line_id = ?")
                .bind(l.o.id)
                .fetch_all(&mut *conn)
                .await?;
        for (mid, opt, name, amount) in mods {
            sqlx::query("INSERT INTO receipt_line_modifiers (receipt_id, line_id, modifier_id, option_id, name, amount) VALUES (?,?,?,?,?,?)")
                .bind(rid)
                .bind(lid)
                .bind(mid)
                .bind(opt)
                .bind(name)
                .bind(money::round(amount as f64 * l.ratio))
                .execute(&mut *conn)
                .await?;
        }
        for (tid, name, rate, kind, taxable, amt) in ltaxes {
            sqlx::query(
                "INSERT INTO receipt_line_taxes (receipt_id, line_id, tax_id, name, rate, kind, taxable, amount) VALUES (?,?,?,?,?,?,?,?)",
            )
            .bind(rid)
            .bind(lid)
            .bind(tid)
            .bind(name)
            .bind(rate)
            .bind(kind)
            .bind(taxable)
            .bind(amt)
            .execute(&mut *conn)
            .await?;
        }
        sqlx::query("UPDATE receipt_lines SET refunded_qty = refunded_qty + ? WHERE id = ?")
            .bind(l.qty)
            .bind(l.o.id)
            .execute(&mut *conn)
            .await?;
        stock::for_sale(conn, business_id, store_id, employee_id, l.o.variant_id, l.qty, 1.0, rid).await?;
    }
    // discounts were spread over lines by gross, so each one comes back in proportion to the refunded gross
    let odisc: Vec<(Option<i64>, String, i64)> =
        sqlx::query_as("SELECT discount_id, name, amount FROM receipt_discounts WHERE receipt_id = ?").bind(oid).fetch_all(&mut *conn).await?;
    for (did, name, amt) in odisc {
        sqlx::query("INSERT INTO receipt_discounts (receipt_id, discount_id, name, amount) VALUES (?,?,?,?)")
            .bind(rid)
            .bind(did)
            .bind(name)
            .bind(money::round(amt as f64 * gross_share))
            .execute(&mut *conn)
            .await?;
    }
    // receipt-level taxes = sum of the refunded lines' taxes
    let mut by_tax: BTreeMap<(Option<i64>, String, String), (f64, i64, i64)> = BTreeMap::new();
    for (tid, name, rate, kind, taxable, amt) in line_taxes.iter().flatten() {
        let e = by_tax.entry((*tid, name.clone(), kind.clone())).or_insert((*rate, 0, 0));
        e.1 += taxable;
        e.2 += amt;
    }
    for ((tid, name, kind), (rate, taxable, amt)) in by_tax {
        sqlx::query("INSERT INTO receipt_taxes (receipt_id, tax_id, name, rate, kind, taxable, amount) VALUES (?,?,?,?,?,?,?)")
            .bind(rid)
            .bind(tid)
            .bind(name)
            .bind(rate)
            .bind(kind)
            .bind(taxable)
            .bind(amt)
            .execute(&mut *conn)
            .await?;
    }
    // money back to the original payment types, in proportion
    let opays: Vec<(Option<i64>, String, String, i64)> =
        sqlx::query_as("SELECT payment_type_id, name, method, amount FROM receipt_payments WHERE receipt_id = ?")
            .bind(oid)
            .fetch_all(&mut *conn)
            .await?;
    let parts = spread(total, &opays.iter().map(|p| p.3).collect::<Vec<_>>());
    for ((ptid, name, method, _), amt) in opays.iter().zip(parts) {
        if amt > 0 {
            sqlx::query("INSERT INTO receipt_payments (receipt_id, payment_type_id, name, method, amount) VALUES (?,?,?,?,?)")
                .bind(rid)
                .bind(ptid)
                .bind(name)
                .bind(method)
                .bind(amt)
                .execute(&mut *conn)
                .await?;
        }
    }
    if let Some(cid) = customer_id {
        sqlx::query("UPDATE customers SET points = MAX(points - ? + ?, 0), total_spent = MAX(total_spent - ?, 0) WHERE id = ?")
            .bind(points_earned_back)
            .bind(points_redeemed_back)
            .bind(total)
            .bind(cid)
            .execute(&mut *conn)
            .await?;
    }
    let _ = o_total;
    Ok(SaleResult {
        receipt_id: rid,
        number,
        gross,
        discount,
        net,
        tax_added,
        tax_included,
        total,
        points_earned: points_earned_back,
        points_redeemed: points_redeemed_back,
        ..Default::default()
    })
}

/// Cancels (voids) a receipt: reports ignore it, stock and the customer's points, visits and spend are
/// put back. A sale with active refunds must have those refunds cancelled first.
pub async fn cancel_receipt(conn: &mut SqliteConnection, business_id: i64, receipt_id: i64, employee_id: i64) -> anyhow::Result<()> {
    let r: Option<(String, Option<i64>, i64, Option<i64>, i64, i64, i64, bool)> = sqlx::query_as(
        "SELECT kind, refund_of, store_id, customer_id, total, points_earned, points_redeemed, cancelled \
         FROM receipts WHERE id = ? AND business_id = ?",
    )
    .bind(receipt_id)
    .bind(business_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((kind, refund_of, store_id, customer_id, total, earned, redeemed, cancelled)) = r else {
        return reject(t("Receipt not found."));
    };
    if cancelled {
        return reject(t("This receipt is already cancelled."));
    }
    if kind == "sale" {
        let active_refunds: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM receipts WHERE refund_of = ? AND cancelled = 0")
            .bind(receipt_id)
            .fetch_one(&mut *conn)
            .await?;
        if active_refunds > 0 {
            return reject(t("Cancel this receipt's refunds first."));
        }
    }
    let lines: Vec<(i64, f64)> = sqlx::query_as("SELECT variant_id, quantity FROM receipt_lines WHERE receipt_id = ?")
        .bind(receipt_id)
        .fetch_all(&mut *conn)
        .await?;
    // a cancelled sale puts stock back (+); a cancelled refund takes it out again (-)
    let sign = if kind == "sale" { 1.0 } else { -1.0 };
    for (vid, qty) in &lines {
        stock::for_sale(conn, business_id, store_id, employee_id, *vid, *qty, sign, receipt_id).await?;
    }
    if kind == "refund" {
        if let Some(orig) = refund_of {
            // give the refunded quantities back to the original lines (matched by variant)
            for (vid, qty) in &lines {
                sqlx::query(
                    "UPDATE receipt_lines SET refunded_qty = MAX(refunded_qty - ?, 0) \
                     WHERE id = (SELECT id FROM receipt_lines WHERE receipt_id = ? AND variant_id = ? AND refunded_qty > 0 LIMIT 1)",
                )
                .bind(qty)
                .bind(orig)
                .bind(vid)
                .execute(&mut *conn)
                .await?;
            }
        }
    }
    if let Some(cid) = customer_id {
        if kind == "sale" {
            sqlx::query(
                "UPDATE customers SET points = MAX(points - ? + ?, 0), visits = MAX(visits - 1, 0), total_spent = MAX(total_spent - ?, 0) WHERE id = ?",
            )
            .bind(earned)
            .bind(redeemed)
            .bind(total)
            .bind(cid)
            .execute(&mut *conn)
            .await?;
        } else {
            sqlx::query("UPDATE customers SET points = MAX(points + ? - ?, 0), total_spent = total_spent + ? WHERE id = ?")
                .bind(earned)
                .bind(redeemed)
                .bind(total)
                .bind(cid)
                .execute(&mut *conn)
                .await?;
        }
    }
    sqlx::query("UPDATE receipts SET cancelled = 1 WHERE id = ?").bind(receipt_id).execute(&mut *conn).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::spread;

    #[test]
    fn cash_rounding() {
        use super::round_cash;
        assert_eq!(round_cash(1003, 5), 1005);
        assert_eq!(round_cash(1002, 5), 1000);
        assert_eq!(round_cash(1007, 5), 1005);
        assert_eq!(round_cash(1008, 5), 1010);
        assert_eq!(round_cash(1049, 10), 1050);
        assert_eq!(round_cash(1234, 0), 1234);
    }

    #[test]
    fn spread_is_exact() {
        assert_eq!(spread(100, &[1, 1, 1]), vec![34, 33, 33]);
        assert_eq!(spread(0, &[5, 5]), vec![0, 0]);
        assert_eq!(spread(10, &[0, 0]), vec![0, 0]);
        let s = spread(999, &[333, 333, 334]);
        assert_eq!(s.iter().sum::<i64>(), 999);
    }
}

/// Malay translations for this module (see src/i18n.rs).
pub const MS: crate::i18n::Dict = &[
    ("A modifier on the ticket isn't available for its item.", "Pengubah suai pada tiket tidak tersedia untuk itemnya."),
    ("An item on the ticket no longer exists.", "Satu item pada tiket sudah tidak wujud."),
    ("Can't refund more {} than was sold.", "Tidak boleh pulangkan lebih banyak {} daripada yang dijual."),
    ("Cancel this receipt's refunds first.", "Batalkan bayaran balik resit ini dahulu."),
    ("Enter a price for {}.", "Masukkan harga untuk {}."),
    ("Only active sale receipts can be refunded.", "Hanya resit jualan yang aktif boleh dibayar balik."),
    ("Only cash payments can be more than the amount due.", "Hanya bayaran tunai boleh melebihi jumlah perlu dibayar."),
    ("Open a shift before taking sales.", "Buka syif sebelum membuat jualan."),
    ("Payment amounts can't be negative.", "Jumlah bayaran tidak boleh negatif."),
    ("Payment is short by {}.", "Bayaran kurang sebanyak {}."),
    ("Pick a customer to redeem points.", "Pilih pelanggan untuk menebus mata ganjaran."),
    ("Pick at least one item to refund.", "Pilih sekurang-kurangnya satu item untuk dibayar balik."),
    ("Quantities must be more than zero.", "Kuantiti mesti lebih daripada sifar."),
    ("Receipt not found.", "Resit tidak dijumpai."),
    ("That POS device doesn't belong to this store.", "Peranti POS itu bukan milik kedai ini."),
    ("That line isn't on this receipt.", "Baris itu tiada pada resit ini."),
    ("The customer doesn't have that many points.", "Pelanggan tidak mempunyai mata ganjaran sebanyak itu."),
    ("The ticket is empty.", "Tiket kosong."),
    ("The tip can't be negative.", "Tip tidak boleh negatif."),
    ("This receipt is already cancelled.", "Resit ini sudah dibatalkan."),
    ("Unknown customer.", "Pelanggan tidak dikenali."),
    ("Unknown dining option.", "Pilihan makan tidak dikenali."),
    ("Unknown discount.", "Diskaun tidak dikenali."),
    ("Unknown payment type.", "Jenis bayaran tidak dikenali."),
    ("Unknown store.", "Kedai tidak dikenali."),
    ("{} isn't sold in this store.", "{} tidak dijual di kedai ini."),
    ("Loyalty points", "Mata ganjaran"),
    ("An offline sale is missing its id.", "Jualan luar talian tiada id."),
];
