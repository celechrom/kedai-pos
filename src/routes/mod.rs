//! Route wiring. Each section module exposes `pub fn router() -> Router<AppState>` with absolute paths.

use axum::{
    response::{IntoResponse, Redirect, Response},
    routing::get,
    Router,
};
use tower_http::services::ServeDir;

use crate::{auth::Ctx, state::AppState};

pub mod api;
pub mod customers;
pub mod employees;
pub mod integrations;
pub mod inventory;
pub mod items;
pub mod pos;
pub mod reports;
pub mod settings;

pub fn router(st: AppState) -> Router {
    Router::new()
        .route("/", get(home))
        .merge(crate::auth::router())
        .merge(settings::router())
        .merge(items::router())
        .merge(inventory::router())
        .merge(employees::router())
        .merge(customers::router())
        .merge(reports::router())
        .merge(integrations::router())
        .merge(pos::router())
        .merge(api::router())
        .nest_service("/static", ServeDir::new(concat!(env!("CARGO_MANIFEST_DIR"), "/static")))
        .with_state(st)
}

/// Land on the first section the signed-in user can use.
async fn home(ctx: Ctx) -> Response {
    let target = if ctx.can("reports") {
        "/reports/sales"
    } else if ctx.can("items") {
        "/items"
    } else if ctx.can("inventory") {
        "/inventory/purchase-orders"
    } else if ctx.can("customers") {
        "/customers"
    } else if ctx.pos {
        "/pos"
    } else {
        "/settings/account"
    };
    Redirect::to(target).into_response()
}
