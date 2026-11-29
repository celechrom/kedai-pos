//! Database setup and small shared lookups.

use std::str::FromStr;

use sqlx::{
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
    SqliteConnection, SqlitePool,
};

pub async fn connect(url: &str) -> anyhow::Result<SqlitePool> {
    let opts = SqliteConnectOptions::from_str(url)?
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(std::time::Duration::from_secs(5));
    let pool = SqlitePoolOptions::new().max_connections(8).connect_with(opts).await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

/// (id, name) of the business's stores, ordered by name.
pub async fn stores(db: &SqlitePool, business_id: i64) -> anyhow::Result<Vec<(i64, String)>> {
    Ok(sqlx::query_as("SELECT id, name FROM stores WHERE business_id = ? ORDER BY name")
        .bind(business_id)
        .fetch_all(db)
        .await?)
}

/// (id, name) of all employees, ordered by name.
pub async fn employees(db: &SqlitePool, business_id: i64) -> anyhow::Result<Vec<(i64, String)>> {
    Ok(sqlx::query_as("SELECT id, name FROM employees WHERE business_id = ? ORDER BY name")
        .bind(business_id)
        .fetch_all(db)
        .await?)
}

/// (id, name) of suppliers.
pub async fn suppliers(db: &SqlitePool, business_id: i64) -> anyhow::Result<Vec<(i64, String)>> {
    Ok(sqlx::query_as("SELECT id, name FROM suppliers WHERE business_id = ? ORDER BY name")
        .bind(business_id)
        .fetch_all(db)
        .await?)
}

/// (id, name) of categories.
pub async fn categories(db: &SqlitePool, business_id: i64) -> anyhow::Result<Vec<(i64, String)>> {
    Ok(sqlx::query_as("SELECT id, name FROM categories WHERE business_id = ? ORDER BY name")
        .bind(business_id)
        .fetch_all(db)
        .await?)
}

/// Checks that a store belongs to the business.
pub async fn store_belongs(db: &SqlitePool, business_id: i64, store_id: i64) -> anyhow::Result<bool> {
    let r: Option<i64> = sqlx::query_scalar("SELECT id FROM stores WHERE id = ? AND business_id = ?")
        .bind(store_id)
        .bind(business_id)
        .fetch_optional(db)
        .await?;
    Ok(r.is_some())
}

/// Next document number for purchase orders, transfers, adjustments, counts and productions.
pub async fn next_doc_no(conn: &mut SqliteConnection, business_id: i64) -> anyhow::Result<i64> {
    let n: i64 = sqlx::query_scalar(
        "UPDATE businesses SET next_doc_no = next_doc_no + 1 WHERE id = ? RETURNING next_doc_no - 1",
    )
    .bind(business_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(n)
}

/// A variant picker entry: variant id with "Item name (opt / opt) · SKU".
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct VariantPick {
    pub variant_id: i64,
    pub item_id: i64,
    pub item_name: String,
    pub opt1: String,
    pub opt2: String,
    pub opt3: String,
    pub sku: String,
    pub cost: i64,
    pub track_stock: bool,
}

impl VariantPick {
    pub fn variant_name(&self) -> String {
        variant_label(&self.opt1, &self.opt2, &self.opt3)
    }
    pub fn label(&self) -> String {
        let v = self.variant_name();
        let mut s = self.item_name.clone();
        if !v.is_empty() {
            s.push_str(&format!(" ({v})"));
        }
        if !self.sku.is_empty() {
            s.push_str(&format!(" · {}", self.sku));
        }
        s
    }
}

/// "Red / Large" from option values (empty values skipped).
pub fn variant_label(a: &str, b: &str, c: &str) -> String {
    [a, b, c].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" / ")
}

/// All live variants of the business (for inventory document pickers). `stock_only` limits to items that track stock.
pub async fn variant_picks(db: &SqlitePool, business_id: i64, stock_only: bool) -> anyhow::Result<Vec<VariantPick>> {
    let sql = format!(
        "SELECT v.id AS variant_id, i.id AS item_id, i.name AS item_name, v.opt1, v.opt2, v.opt3, v.sku, v.cost, i.track_stock \
         FROM variants v JOIN items i ON i.id = v.item_id \
         WHERE i.business_id = ? AND i.deleted = 0 {} ORDER BY i.name, v.sort, v.id",
        if stock_only { "AND i.track_stock = 1" } else { "" }
    );
    Ok(sqlx::query_as::<_, VariantPick>(&sql).bind(business_id).fetch_all(db).await?)
}
