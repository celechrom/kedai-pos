//! The single place where stock levels change. Every change writes a `stock_movements` row, so inventory
//! history and valuation stay consistent no matter which screen caused the change.

use sqlx::SqliteConnection;

use crate::timeutil;

/// One stock change for one variant in one store.
pub struct Move<'a> {
    pub business_id: i64,
    pub store_id: i64,
    pub variant_id: i64,
    pub employee_id: Option<i64>,
    /// sale | refund | receive | transfer_out | transfer_in | loss | damage | count | production | disassembly | edit
    pub reason: &'a str,
    /// Source document type: receipt | purchase_order | transfer | adjustment | count | production | item
    pub ref_kind: &'a str,
    pub ref_id: Option<i64>,
    /// Positive adds stock, negative removes it.
    pub qty: f64,
    /// Unit cost recorded with the movement (minor units).
    pub cost: i64,
}

/// Make sure the per-store row exists for a variant.
pub async fn ensure_variant_store(conn: &mut SqliteConnection, variant_id: i64, store_id: i64) -> anyhow::Result<()> {
    sqlx::query("INSERT OR IGNORE INTO variant_stores (variant_id, store_id) VALUES (?, ?)")
        .bind(variant_id)
        .bind(store_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Current stock of a variant in a store (0 if never stocked).
pub async fn level(conn: &mut SqliteConnection, variant_id: i64, store_id: i64) -> anyhow::Result<f64> {
    let v: Option<f64> = sqlx::query_scalar("SELECT in_stock FROM variant_stores WHERE variant_id = ? AND store_id = ?")
        .bind(variant_id)
        .bind(store_id)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(v.unwrap_or(0.0))
}

/// Apply a stock change and record it. Returns the stock level after the change.
pub async fn apply(conn: &mut SqliteConnection, m: Move<'_>) -> anyhow::Result<f64> {
    ensure_variant_store(conn, m.variant_id, m.store_id).await?;
    let after: f64 = sqlx::query_scalar(
        "UPDATE variant_stores SET in_stock = in_stock + ? WHERE variant_id = ? AND store_id = ? RETURNING in_stock",
    )
    .bind(m.qty)
    .bind(m.variant_id)
    .bind(m.store_id)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO stock_movements (business_id, store_id, variant_id, employee_id, reason, ref_kind, ref_id, \
         quantity_change, stock_after, cost, created_at) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
    )
    .bind(m.business_id)
    .bind(m.store_id)
    .bind(m.variant_id)
    .bind(m.employee_id)
    .bind(m.reason)
    .bind(m.ref_kind)
    .bind(m.ref_id)
    .bind(m.qty)
    .bind(after)
    .bind(m.cost)
    .bind(timeutil::now())
    .execute(&mut *conn)
    .await?;
    Ok(after)
}

/// Set stock to an exact level (inventory counts, item edits). Records the difference as a movement.
pub async fn set_level(conn: &mut SqliteConnection, m: Move<'_>, new_level: f64) -> anyhow::Result<f64> {
    let current = level(conn, m.variant_id, m.store_id).await?;
    let diff = new_level - current;
    if diff.abs() < 1e-9 {
        ensure_variant_store(conn, m.variant_id, m.store_id).await?;
        return Ok(current);
    }
    apply(conn, Move { qty: diff, ..m }).await
}

/// Stock effect of selling (`sign = -1.0`) or refunding (`sign = 1.0`) `qty` of a variant.
/// - Item tracks stock (including composite items made through productions): its own stock moves.
/// - Composite item that doesn't track its own stock: its tracked components move.
/// - Anything else: no stock change.
pub async fn for_sale(
    conn: &mut SqliteConnection,
    business_id: i64,
    store_id: i64,
    employee_id: i64,
    variant_id: i64,
    qty: f64,
    sign: f64,
    receipt_id: i64,
) -> anyhow::Result<()> {
    let (track, composite): (bool, bool) = sqlx::query_as(
        "SELECT i.track_stock, i.is_composite FROM variants v JOIN items i ON i.id = v.item_id WHERE v.id = ?",
    )
    .bind(variant_id)
    .fetch_one(&mut *conn)
    .await?;
    let reason = if sign < 0.0 { "sale" } else { "refund" };
    if composite && !track {
        let comps: Vec<(i64, f64, i64, bool)> = sqlx::query_as(
            "SELECT c.component_variant_id, c.quantity, v.cost, i.track_stock FROM composite_components c \
             JOIN variants v ON v.id = c.component_variant_id JOIN items i ON i.id = v.item_id WHERE c.variant_id = ?",
        )
        .bind(variant_id)
        .fetch_all(&mut *conn)
        .await?;
        for (cid, cq, cost, ctrack) in comps {
            if ctrack {
                apply(
                    conn,
                    Move {
                        business_id,
                        store_id,
                        variant_id: cid,
                        employee_id: Some(employee_id),
                        reason,
                        ref_kind: "receipt",
                        ref_id: Some(receipt_id),
                        qty: sign * qty * cq,
                        cost,
                    },
                )
                .await?;
            }
        }
    } else if track {
        let cost: i64 = sqlx::query_scalar("SELECT cost FROM variants WHERE id = ?").bind(variant_id).fetch_one(&mut *conn).await?;
        apply(
            conn,
            Move {
                business_id,
                store_id,
                variant_id,
                employee_id: Some(employee_id),
                reason,
                ref_kind: "receipt",
                ref_id: Some(receipt_id),
                qty: sign * qty,
                cost,
            },
        )
        .await?;
    }
    Ok(())
}

/// Unit cost of a variant; for composite items, the sum of component costs.
pub async fn unit_cost(conn: &mut SqliteConnection, variant_id: i64) -> anyhow::Result<i64> {
    let composite: bool = sqlx::query_scalar(
        "SELECT i.is_composite FROM variants v JOIN items i ON i.id = v.item_id WHERE v.id = ?",
    )
    .bind(variant_id)
    .fetch_one(&mut *conn)
    .await?;
    if composite {
        let c: Option<f64> = sqlx::query_scalar(
            "SELECT SUM(c.quantity * v.cost) FROM composite_components c JOIN variants v ON v.id = c.component_variant_id \
             WHERE c.variant_id = ?",
        )
        .bind(variant_id)
        .fetch_one(&mut *conn)
        .await?;
        Ok(c.unwrap_or(0.0).round() as i64)
    } else {
        Ok(sqlx::query_scalar("SELECT cost FROM variants WHERE id = ?").bind(variant_id).fetch_one(&mut *conn).await?)
    }
}
