//! Page layout, navigation and small HTML helpers shared by every screen.
//!
//! Conventions for screens:
//! - `ui::page(&ctx, "Title", "/path/of/active/nav", body)` renders the full back-office page. Pass a title
//!   already translated with `ctx.t(..)`.
//! - Use classes from static/app.css: `.toolbar`, `.card`, `table.data`, `.btn`, `.btn.primary`,
//!   `.btn.danger`, `form.stack`, `label.field`, `.grid2`, `.grid3`, `.muted`, `.badge`, `.empty`, `.num`.
//! - Helpers here translate their own fixed text with the request's language (`i18n::t`).
//!
//! Icons are from Google's Material Icons (Apache License 2.0).

use axum::response::Html;
use maud::{html, Markup, PreEscaped, DOCTYPE};

use crate::{
    auth::Ctx,
    i18n::{self, t},
    timeutil::{Range, RangeQuery},
};

pub const BRAND: &str = "Sini Mart";

pub struct NavItem {
    pub label: &'static str,
    pub href: &'static str,
    /// Permission needed to see it ("" = everyone with back-office access)
    pub perm: &'static str,
}

pub struct NavSection {
    pub label: &'static str,
    pub icon: &'static str,
    pub items: &'static [NavItem],
}

const fn n(label: &'static str, href: &'static str, perm: &'static str) -> NavItem {
    NavItem { label, href, perm }
}

pub const NAV: &[NavSection] = &[
    NavSection {
        label: "Reports",
        icon: "reports",
        items: &[
            n("Sales summary", "/reports/sales", "reports"),
            n("Sales by item", "/reports/items", "reports"),
            n("Sales by category", "/reports/categories", "reports"),
            n("Sales by employee", "/reports/employees", "reports"),
            n("Sales by payment type", "/reports/payments", "reports"),
            n("Receipts", "/reports/receipts", "reports"),
            n("Sales by modifier", "/reports/modifiers", "reports"),
            n("Discounts", "/reports/discounts", "reports"),
            n("Taxes", "/reports/taxes", "reports"),
            n("Shifts", "/reports/shifts", "reports"),
        ],
    },
    NavSection {
        label: "Items",
        icon: "items",
        items: &[
            n("Item list", "/items", "items"),
            n("Categories", "/items/categories", "items"),
            n("Modifiers", "/items/modifiers", "items"),
            n("Discounts", "/items/discounts", "items"),
        ],
    },
    NavSection {
        label: "Inventory management",
        icon: "inventory",
        items: &[
            n("Purchase orders", "/inventory/purchase-orders", "inventory"),
            n("Transfer orders", "/inventory/transfers", "inventory"),
            n("Stock adjustments", "/inventory/adjustments", "inventory"),
            n("Inventory counts", "/inventory/counts", "inventory"),
            n("Productions", "/inventory/productions", "inventory"),
            n("Suppliers", "/inventory/suppliers", "inventory"),
            n("Inventory history", "/inventory/history", "inventory"),
            n("Inventory valuation", "/inventory/valuation", "inventory"),
        ],
    },
    NavSection {
        label: "Employees",
        icon: "employees",
        items: &[
            n("Employee list", "/employees", "employees"),
            n("Access rights", "/employees/roles", "employees"),
            n("Timecards", "/employees/timecards", "employees"),
            n("Total hours worked", "/employees/hours", "employees"),
        ],
    },
    NavSection { label: "Customers", icon: "customers", items: &[n("Customer base", "/customers", "customers")] },
    NavSection {
        label: "E-invoice",
        icon: "einvoice",
        items: &[
            n("E-invoices", "/einvoice", "reports"),
            n("E-invoice setup", "/einvoice/setup", "settings"),
        ],
    },
    NavSection {
        label: "Integrations",
        icon: "integrations",
        items: &[
            n("API tokens", "/integrations/tokens", "integrations"),
            n("Webhooks", "/integrations/webhooks", "integrations"),
        ],
    },
    NavSection {
        label: "Settings",
        icon: "settings",
        items: &[
            n("Features", "/settings/features", "settings"),
            n("Payment types", "/settings/payment-types", "settings"),
            n("Loyalty", "/settings/loyalty", "settings"),
            n("Taxes", "/settings/taxes", "settings"),
            n("Receipt", "/settings/receipt", "settings"),
            n("Held sale names", "/settings/open-tickets", "settings"),
            n("Dining options", "/settings/dining", "settings"),
            n("Stores", "/settings/stores", "settings"),
            n("POS devices", "/settings/devices", "settings"),
            n("Account", "/settings/account", ""),
        ],
    },
];

/// Inline SVG icon (Material Icons paths, 24×24).
pub fn icon(name: &str) -> PreEscaped<String> {
    let d = match name {
        "reports" => "M5 9.2h3V19H5V9.2zM10.6 5h2.8v14h-2.8V5zm5.6 8H19v6h-2.8v-6z",
        "items" => "M17.21 9l-4.38-6.56c-.19-.28-.51-.42-.83-.42-.32 0-.64.14-.83.43L6.79 9H2c-.55 0-1 .45-1 1 0 .09.01.18.04.27l2.54 9.27c.23.84 1 1.46 1.92 1.46h13c.92 0 1.69-.62 1.93-1.46l2.54-9.27L23 10c0-.55-.45-1-1-1h-4.79zM9 9l3-4.4L15 9H9zm3 8c-1.1 0-2-.9-2-2s.9-2 2-2 2 .9 2 2-.9 2-2 2z",
        "inventory" => "M20 2H4c-1 0-2 .9-2 2v3.01c0 .72.43 1.34 1 1.69V20c0 1.1 1.1 2 2 2h14c.9 0 2-.9 2-2V8.7c.57-.35 1-.97 1-1.69V4c0-1.1-1-2-2-2zm-5 12H9v-2h6v2zm5-7H4V4l16-.02V7z",
        "employees" => "M16 11c1.66 0 2.99-1.34 2.99-3S17.66 5 16 5c-1.66 0-3 1.34-3 3s1.34 3 3 3zm-8 0c1.66 0 2.99-1.34 2.99-3S9.66 5 8 5C6.34 5 5 6.34 5 8s1.34 3 3 3zm0 2c-2.33 0-7 1.17-7 3.5V19h14v-2.5c0-2.33-4.67-3.5-7-3.5zm8 0c-.29 0-.62.02-.97.05 1.16.84 1.97 1.97 1.97 3.45V19h6v-2.5c0-2.33-4.67-3.5-7-3.5z",
        "customers" => "M3 5v14c0 1.1.89 2 2 2h14c1.1 0 2-.9 2-2V5c0-1.1-.9-2-2-2H5c-1.11 0-2 .9-2 2zm12 4c0 1.66-1.34 3-3 3s-3-1.34-3-3 1.34-3 3-3 3 1.34 3 3zm-9 8c0-2 4-3.1 6-3.1s6 1.1 6 3.1v1H6v-1z",
        "integrations" => "M20.5 11H19V7c0-1.1-.9-2-2-2h-4V3.5C13 2.12 11.88 1 10.5 1S8 2.12 8 3.5V5H4c-1.1 0-1.99.9-1.99 2v3.8H3.5c1.49 0 2.7 1.21 2.7 2.7s-1.21 2.7-2.7 2.7H2V20c0 1.1.9 2 2 2h3.8v-1.5c0-1.49 1.21-2.7 2.7-2.7 1.49 0 2.7 1.21 2.7 2.7V22H17c1.1 0 2-.9 2-2v-4h1.5c1.38 0 2.5-1.12 2.5-2.5S21.88 11 20.5 11z",
        "settings" => "M19.14 12.94c.04-.3.06-.61.06-.94 0-.32-.02-.64-.07-.94l2.03-1.58c.18-.14.23-.41.12-.61l-1.92-3.32c-.12-.22-.37-.29-.59-.22l-2.39.96c-.5-.38-1.03-.7-1.62-.94l-.36-2.54c-.04-.24-.24-.41-.48-.41h-3.84c-.24 0-.43.17-.47.41l-.36 2.54c-.59.24-1.13.57-1.62.94l-2.39-.96c-.22-.08-.47 0-.59.22L2.74 8.87c-.12.21-.08.47.12.61l2.03 1.58c-.05.3-.09.63-.09.94s.02.64.07.94l-2.03 1.58c-.18.14-.23.41-.12.61l1.92 3.32c.12.22.37.29.59.22l2.39-.96c.5.38 1.03.7 1.62.94l.36 2.54c.05.24.24.41.48.41h3.84c.24 0 .44-.17.47-.41l.36-2.54c.59-.24 1.13-.56 1.62-.94l2.39.96c.22.08.47 0 .59-.22l1.92-3.32c.12-.22.07-.47-.12-.61l-2.01-1.58zM12 15.6c-1.98 0-3.6-1.62-3.6-3.6s1.62-3.6 3.6-3.6 3.6 1.62 3.6 3.6-1.62 3.6-3.6 3.6z",
        "einvoice" => "M19.5 3.5L18 2l-1.5 1.5L15 2l-1.5 1.5L12 2l-1.5 1.5L9 2 7.5 3.5 6 2 4.5 3.5 3 2v20l1.5-1.5L6 22l1.5-1.5L9 22l1.5-1.5L12 22l1.5-1.5L15 22l1.5-1.5L18 22l1.5-1.5L21 22V2l-1.5 1.5zM19 19.09H5V4.91h14v14.18zM6 15h12v2H6zm0-4h12v2H6zm0-4h12v2H6z",
        "menu" => "M3 18h18v-2H3v2zm0-5h18v-2H3v2zm0-7v2h18V6H3z",
        "logout" => "M17 7l-1.41 1.41L18.17 11H8v2h10.17l-2.58 2.58L17 17l5-5zM4 5h8V3H4c-1.1 0-2 .9-2 2v14c0 1.1.9 2 2 2h8v-2H4V5z",
        _ => "M12 2a10 10 0 100 20 10 10 0 000-20z",
    };
    PreEscaped(format!(
        "<svg class=\"ic\" viewBox=\"0 0 24 24\" width=\"24\" height=\"24\" aria-hidden=\"true\"><path fill=\"currentColor\" d=\"{d}\"/></svg>"
    ))
}

fn head(title: &str) -> Markup {
    html! {
        meta charset="utf-8";
        meta name="viewport" content="width=device-width, initial-scale=1";
        meta name="theme-color" content="#ff7518";
        title { (title) " · " (BRAND) }
        link rel="icon" type="image/png" href="/static/brand/icon-192.png";
        link rel="apple-touch-icon" href="/static/brand/icon-192.png";
        link rel="stylesheet" href="/static/app.css";
        script src="/static/app.js" defer {}
    }
}

fn visible<'a>(ctx: &Ctx, sec: &'a NavSection) -> Vec<&'a NavItem> {
    sec.items.iter().filter(|i| i.perm.is_empty() || ctx.can(i.perm)).collect()
}

/// Full back-office page. `active` is the href of the current nav entry.
pub fn page(ctx: &Ctx, title: &str, active: &str, body: Markup) -> Html<String> {
    let current = NAV.iter().find(|s| s.items.iter().any(|i| i.href == active));
    let in_settings = current.map(|s| s.icon == "settings").unwrap_or(false);
    let markup = html! {
        (DOCTYPE)
        html lang=(ctx.lang()) {
            head { (head(title)) }
            body {
                header.topbar {
                    button.icon-btn.menu-toggle type="button" aria-label=(ctx.t("Menu")) data-toggle-nav { (icon("menu")) }
                    a.brand href="/" title=(BRAND) { img src="/static/brand/mascot.png" alt=(BRAND) width="30" height="36"; }
                    h1.app-title { (title) }
                    span.spacer {}
                    span.biz { (ctx.biz.name) }
                    a.btn.small.pos-btn href="/pos" { (ctx.t("Open POS")) }
                    form.inline method="post" action="/logout" {
                        button.icon-btn type="submit" title=(ctx.tf("Sign out ({})", &[&ctx.name])) aria-label=(ctx.t("Sign out")) { (icon("logout")) }
                    }
                }
                div.shell {
                    nav.sidebar id="sidebar" aria-label=(ctx.t("Menu")) {
                        @for sec in NAV {
                            @let items = visible(ctx, sec);
                            @if !items.is_empty() {
                                @let here = current.map(|c| std::ptr::eq(c, sec)).unwrap_or(false);
                                div.navsec.here[here] {
                                    a.navhead href=(items[0].href) title=(ctx.t(sec.label)) {
                                        (icon(sec.icon)) span.lbl { (ctx.t(sec.label)) }
                                    }
                                    @if items.len() > 1 {
                                        ul.sub {
                                            @for it in &items {
                                                li { a.active[it.href == active] href=(it.href) { (ctx.t(it.label)) } }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    main.content {
                        @if in_settings {
                            @let items = visible(ctx, current.unwrap());
                            div.settings-layout {
                                nav.card.settings-menu {
                                    div.settings-head { (icon("settings")) div { strong { (ctx.t("Settings")) } div.muted { (ctx.t("System settings")) } } }
                                    ul { @for it in &items { li { a.active[it.href == active] href=(it.href) { (ctx.t(it.label)) } } } }
                                }
                                div.settings-body { h2.section-title { (title) } (body) }
                            }
                        } @else {
                            @if let Some(sec) = current {
                                @let items = visible(ctx, sec);
                                @if items.len() > 1 {
                                    nav.subnav {
                                        @for it in &items { a.active[it.href == active] href=(it.href) { (ctx.t(it.label)) } }
                                    }
                                }
                            }
                            (body)
                        }
                    }
                }
            }
        }
    };
    Html(markup.into_string())
}

/// Centered card layout for sign-in and sign-up.
pub fn auth_page(title: &str, body: Markup) -> Html<String> {
    let markup = html! {
        (DOCTYPE)
        html lang=(i18n::current()) {
            head { (head(title)) }
            body.auth {
                main.auth-card {
                    img.brand-banner src="/static/brand/logo-banner.png" alt=(BRAND);
                    (body)
                }
            }
        }
    };
    Html(markup.into_string())
}

/// `<option>`s for a store picker. `all_label` adds a first "all stores" option with an empty value.
pub fn store_options(stores: &[(i64, String)], selected: Option<i64>, all_label: Option<&str>) -> Markup {
    html! {
        @if let Some(a) = all_label { option value="" selected[selected.is_none()] { (a) } }
        @for (id, name) in stores {
            option value=(id) selected[selected == Some(*id)] { (name) }
        }
    }
}

/// Generic `<option>`s from (id, label) pairs.
pub fn options(rows: &[(i64, String)], selected: Option<i64>, none_label: Option<&str>) -> Markup {
    html! {
        @if let Some(a) = none_label { option value="" selected[selected.is_none()] { (a) } }
        @for (id, name) in rows {
            option value=(id) selected[selected == Some(*id)] { (name) }
        }
    }
}

/// Date-range + store (+ optional employee) filter bar used by reports and history screens.
/// Submits as GET to `action`, preserving `period` when `with_period` is set and any active search.
pub fn range_filter(
    action: &str,
    q: &RangeQuery,
    range: &Range,
    stores: &[(i64, String)],
    employees: Option<&[(i64, String)]>,
    with_period: bool,
) -> Markup {
    html! {
        form.filters method="get" action=(action) {
            label { span { (t("From")) } input type="date" name="from" value=(range.from_str()); }
            label { span { (t("To")) } input type="date" name="to" value=(range.to_str()); }
            label { span { (t("Store")) } select name="store" { (store_options(stores, q.store_id(), Some(t("All stores")))) } }
            @if let Some(emps) = employees {
                label { span { (t("Employee")) } select name="employee" { (options(emps, q.employee_id(), Some(t("All employees")))) } }
            }
            @if with_period {
                label { span { (t("Group by")) }
                    select name="period" {
                        option value="day" selected[q.period() == "day"] { (t("Day")) }
                        option value="week" selected[q.period() == "week"] { (t("Week")) }
                        option value="month" selected[q.period() == "month"] { (t("Month")) }
                    }
                }
            }
            @if !q.search().is_empty() { input type="hidden" name="search" value=(q.search()); }
            button.btn type="submit" { (t("Apply")) }
        }
    }
}

/// Small "previous / next" pager. `base` is the current URL without the page parameter
/// (it may already contain a query string).
pub fn pager(base: &str, page: i64, has_more: bool) -> Markup {
    let sep = if base.contains('?') { '&' } else { '?' };
    html! {
        @if page > 0 || has_more {
            div.pager {
                @if page > 0 { a.btn href=(format!("{base}{sep}page={}", page - 1)) { "← " (t("Previous")) } }
                span.muted { (t("Page")) " " (page + 1) }
                @if has_more { a.btn href=(format!("{base}{sep}page={}", page + 1)) { (t("Next")) " →" } }
            }
        }
    }
}

/// A "nothing here yet" panel with an optional call to action (pass translated text).
pub fn empty(msg: &str, cta: Option<(&str, &str)>) -> Markup {
    html! {
        div.empty {
            p { (msg) }
            @if let Some((label, href)) = cta { a.btn.primary href=(href) { (label) } }
        }
    }
}

/// A POST form with a single button, for delete/approve/etc. Asks for confirmation when `confirm` is set.
pub fn post_button(action: &str, label: &str, class: &str, confirm: Option<&str>) -> Markup {
    html! {
        form.inline method="post" action=(action) data-confirm=[confirm] {
            button type="submit" class=(format!("btn {class}")) { (label) }
        }
    }
}

/// Percent-encode a value for use in a query string.
pub fn urlenc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Builds "?from=..&to=..&store=..&employee=..&period=..&search=.." for links that keep the current filters.
pub fn range_qs(q: &RangeQuery, range: &Range) -> String {
    let mut s = format!("?from={}&to={}", range.from_str(), range.to_str());
    if let Some(v) = q.store_id() {
        s.push_str(&format!("&store={v}"));
    }
    if let Some(v) = q.employee_id() {
        s.push_str(&format!("&employee={v}"));
    }
    if q.period.is_some() {
        s.push_str(&format!("&period={}", q.period()));
    }
    if !q.search().is_empty() {
        s.push_str(&format!("&search={}", urlenc(q.search())));
    }
    s
}

/// Raw HTML passthrough (trusted, static strings only).
pub fn raw(s: &'static str) -> PreEscaped<&'static str> {
    PreEscaped(s)
}

/// CSV helpers for report and list exports.
pub mod csv {
    use axum::{
        http::header,
        response::{IntoResponse, Response},
    };

    /// Quote when needed, and neutralise text that a spreadsheet would run as a formula
    /// (leading =, +, @, tab, or a minus that isn't a negative number).
    pub fn cell(s: &str) -> String {
        let mut chars = s.chars();
        let first = chars.next();
        let formula = match first {
            Some('=') | Some('+') | Some('@') | Some('\t') | Some('\r') => true,
            Some('-') => !matches!(chars.next(), Some(c) if c.is_ascii_digit() || c == '.'),
            _ => false,
        };
        let s = if formula { format!("'{s}") } else { s.to_string() };
        if s.contains([',', '"', '\n', '\r']) {
            format!("\"{}\"", s.replace('"', "\"\""))
        } else {
            s
        }
    }

    pub fn row(cells: &[String]) -> String {
        let mut line = cells.iter().map(|c| cell(c)).collect::<Vec<_>>().join(",");
        line.push_str("\r\n");
        line
    }

    /// Download response for CSV content (with a BOM so Excel reads UTF-8).
    pub fn download(filename: &str, body: String) -> Response {
        (
            [
                (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
                (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{filename}\"")),
            ],
            format!("\u{feff}{body}"),
        )
            .into_response()
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn cells() {
            assert_eq!(super::cell("=SUM(A1)"), "'=SUM(A1)");
            assert_eq!(super::cell("-3.50"), "-3.50");
            assert_eq!(super::cell("-x"), "'-x");
            assert_eq!(super::cell("a,b"), "\"a,b\"");
            assert_eq!(super::cell("plain"), "plain");
        }
    }
}

/// Malay translations for this module (see src/i18n.rs).
pub const MS: crate::i18n::Dict = &[
    ("Menu", "Menu"),
    ("Open POS", "Buka POS"),
    ("Sign out", "Log keluar"),
    ("Sign out ({})", "Log keluar ({})"),
    ("Settings", "Tetapan"),
    ("System settings", "Tetapan sistem"),
    ("Reports", "Laporan"),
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
    ("Item list", "Senarai item"),
    ("Categories", "Kategori"),
    ("Modifiers", "Pengubah suai"),
    ("Inventory management", "Pengurusan inventori"),
    ("Purchase orders", "Pesanan belian"),
    ("Transfer orders", "Pesanan pindahan"),
    ("Stock adjustments", "Pelarasan stok"),
    ("Inventory counts", "Kiraan inventori"),
    ("Productions", "Pengeluaran"),
    ("Suppliers", "Pembekal"),
    ("Inventory history", "Sejarah inventori"),
    ("Inventory valuation", "Penilaian inventori"),
    ("Employees", "Pekerja"),
    ("Employee list", "Senarai pekerja"),
    ("Access rights", "Hak akses"),
    ("Timecards", "Kad masa"),
    ("Total hours worked", "Jumlah jam bekerja"),
    ("Customers", "Pelanggan"),
    ("Customer base", "Pangkalan pelanggan"),
    ("Integrations", "Integrasi"),
    ("E-invoice", "E-invois"),
    ("E-invoices", "E-invois"),
    ("E-invoice setup", "Tetapan e-invois"),
    ("API tokens", "Token API"),
    ("Webhooks", "Webhook"),
    ("Features", "Ciri-ciri"),
    ("Payment types", "Jenis pembayaran"),
    ("Loyalty", "Kesetiaan"),
    ("Receipt", "Resit"),
    ("Held sale names", "Nama jualan ditahan"),
    ("Dining options", "Pilihan makan"),
    ("Stores", "Kedai"),
    ("POS devices", "Peranti POS"),
    ("Account", "Akaun"),
    ("Group by", "Kumpulkan mengikut"),
    ("Day", "Hari"),
    ("Week", "Minggu"),
    ("Month", "Bulan"),
];
