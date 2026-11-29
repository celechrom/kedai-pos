use axum::{
    http::StatusCode,
    response::{Html, IntoResponse, Response},
};
use maud::html;

use crate::i18n::t;

/// Error type for every handler. `?` converts any anyhow-compatible error into `Internal`.
pub enum AppError {
    NotFound,
    Forbidden,
    BadRequest(String),
    Internal(anyhow::Error),
}

pub type AppResult<T> = Result<T, AppError>;

impl<E> From<E> for AppError
where
    E: Into<anyhow::Error>,
{
    fn from(e: E) -> Self {
        AppError::Internal(e.into())
    }
}

/// Shorthand for a 400 with a user-facing message.
pub fn bad(msg: impl Into<String>) -> AppError {
    AppError::BadRequest(msg.into())
}

fn simple_page(title: &str, msg: &str) -> String {
    html! {
        (maud::DOCTYPE)
        html lang=(crate::i18n::current()) {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) " · Sini Mart" }
                link rel="stylesheet" href="/static/app.css";
            }
            body.auth {
                main.auth-card {
                    h1 { (title) }
                    p { (msg) }
                    p { a.btn href="javascript:history.back()" { (t("Go back")) } " " a.btn href="/" { (t("Home")) } }
                }
            }
        }
    }
    .into_string()
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        match self {
            AppError::NotFound => (
                StatusCode::NOT_FOUND,
                Html(simple_page(t("Not found"), t("That page or record doesn't exist."))),
            )
                .into_response(),
            AppError::Forbidden => (
                StatusCode::FORBIDDEN,
                Html(simple_page(t("No access"), t("Your role doesn't allow this."))),
            )
                .into_response(),
            AppError::BadRequest(m) => {
                (StatusCode::BAD_REQUEST, Html(simple_page(t("Check your input"), &m))).into_response()
            }
            AppError::Internal(e) => {
                tracing::error!("internal error: {e:#}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Html(simple_page(t("Something went wrong"), t("The error has been logged."))),
                )
                    .into_response()
            }
        }
    }
}

/// Malay translations for this module (see src/i18n.rs).
pub const MS: crate::i18n::Dict = &[
    ("Go back", "Kembali"),
    ("Home", "Laman utama"),
    ("Not found", "Tidak dijumpai"),
    ("That page or record doesn't exist.", "Halaman atau rekod itu tidak wujud."),
    ("No access", "Tiada akses"),
    ("Your role doesn't allow this.", "Peranan anda tidak membenarkan ini."),
    ("Check your input", "Semak input anda"),
    ("Something went wrong", "Ada masalah"),
    ("The error has been logged.", "Ralat telah direkodkan."),
];
