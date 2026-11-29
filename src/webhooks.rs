//! Outbound webhooks. `fire` is fire-and-forget: it never blocks or fails the request that caused it.

use serde_json::{json, Value};

use crate::{state::AppState, timeutil};

pub const EVENTS: &[(&str, &str)] = &[
    ("receipts.created", "Receipt created (sale or refund)"),
    ("customers.updated", "Customer created or changed"),
    ("items.updated", "Item created or changed"),
    ("inventory.updated", "Stock level changed by an inventory document"),
];

/// POST `{event, created_at, data}` to every enabled webhook of the business subscribed to `event`.
pub fn fire(st: &AppState, business_id: i64, event: &'static str, data: Value) {
    let st = st.clone();
    tokio::spawn(async move {
        let hooks: Vec<(i64, String)> = match sqlx::query_as(
            "SELECT id, url FROM webhooks WHERE business_id = ? AND event = ? AND enabled = 1",
        )
        .bind(business_id)
        .bind(event)
        .fetch_all(&st.db)
        .await
        {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("webhook lookup failed: {e}");
                return;
            }
        };
        for (id, url) in hooks {
            let status = deliver(&st, &url, event, &data).await;
            let _ = sqlx::query("UPDATE webhooks SET last_status = ?, last_at = ? WHERE id = ?")
                .bind(&status)
                .bind(timeutil::now())
                .bind(id)
                .execute(&st.db)
                .await;
        }
    });
}

/// Send one delivery and describe the outcome ("200 OK", "error: ...").
pub async fn deliver(st: &AppState, url: &str, event: &str, data: &Value) -> String {
    let body = json!({ "event": event, "created_at": timeutil::now(), "data": data });
    match st.http.post(url).json(&body).send().await {
        Ok(r) => r.status().to_string(),
        Err(e) => format!("error: {e}"),
    }
}
