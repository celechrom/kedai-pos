//! Page layout, navigation and small HTML helpers shared by every screen.
//!
//! Conventions for screens:
//! - `ui::page(&ctx, "Title", "/path/of/active/nav", body)` renders the full back-office page.
//! - Use classes from static/app.css: `.toolbar`, `.card`, `table.data`, `.btn`, `.btn.primary`,
//!   `.btn.danger`, `form.stack`, `label.field`, `.grid2`, `.grid3`, `.muted`, `.badge`, `.empty`, `.num`.

use axum::response::Html;
use maud::{html, Markup, PreEscaped, DOCTYPE};

use crate::{auth::Ctx, timeutil::{Range, RangeQuery}};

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
        icon: "▤",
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
        icon: "▦",
        items: &[
            n("Item list", "/items", "items"),
            n("Categories", "/items/categories", "items"),
            n("Modifiers", "/items/modifiers", "items"),
            n("Discounts", "/items/discounts", "items"),
        ],
    },
    NavSection {
        label: "Inventory",
        icon: "⇅",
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
        icon: "☺",
        items: &[
            n("Employee list", "/employees", "employees"),
            n("Access rights", "/employees/roles", "employees"),
            n("Timecards", "/employees/timecards", "employees"),
            n("Total hours worked", "/employees/hours", "employees"),
        ],
    },
    NavSection { label: "Customers", icon: "♥", items: &[n("Customer base", "/customers", "customers")] },
    NavSection {
        label: "Integrations",
        icon: "⚙",
        items: &[
            n("API tokens", "/integrations/tokens", "integrations"),
            n("Webhooks", "/integrations/webhooks", "integrations"),
        ],
    },
    NavSection {
        label: "Settings",
        icon: "⚒",
        items: &[
            n("Features", "/settings/features", "settings"),
            n("Payment types", "/settings/payment-types", "settings"),
            n("Loyalty", "/settings/loyalty", "settings"),
            n("Taxes", "/settings/taxes", "settings"),
            n("Receipt", "/settings/receipt", "settings"),
            n("Dining options", "/settings/dining", "settings"),
            n("Stores", "/settings/stores", "settings"),
            n("POS devices", "/settings/devices", "settings"),
            n("Account", "/settings/account", ""),
        ],
    },
];

fn head(title: &str) -> Markup {
    html! {
        meta charset="utf-8";
        meta name="viewport" content="width=device-width, initial-scale=1";
        title { (title) " · Kedai" }
        link rel="stylesheet" href="/static/app.css";
        script src="/static/app.js" defer {}
    }
}

/// Full back-office page with the sidebar. `active` is the href of the current nav entry.
pub fn page(ctx: &Ctx, title: &str, active: &str, body: Markup) -> Html<String> {
    let markup = html! {
        (DOCTYPE)
        html lang="en" {
            head { (head(title)) }
            body {
                header.topbar {
                    button.menu-toggle type="button" aria-label="Menu" data-toggle-nav { "☰" }
                    a.brand href="/" { span.logo { "K" } " Kedai" }
                    span.biz { (ctx.biz.name) }
                    span.spacer {}
                    a.btn.pos-btn href="/pos" { "Open POS" }
                    form.inline method="post" action="/logout" {
                        button.linkish type="submit" title=(format!("Signed in as {}", ctx.name)) { "Sign out" }
                    }
                }
                div.shell {
                    nav.sidebar id="sidebar" {
                        @for sec in NAV {
                            @let visible: Vec<&NavItem> = sec.items.iter().filter(|i| i.perm.is_empty() || ctx.can(i.perm)).collect();
                            @if !visible.is_empty() {
                                @let open = visible.iter().any(|i| i.href == active);
                                details.navsec open[open] {
                                    summary { span.icon { (sec.icon) } (sec.label) }
                                    ul {
                                        @for it in &visible {
                                            li { a.active[it.href == active] href=(it.href) { (it.label) } }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    main.content {
                        h1.page-title { (title) }
                        (body)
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
        html lang="en" {
            head { (head(title)) }
            body.auth {
                main.auth-card {
                    div.brand-lg { span.logo { "K" } " Kedai" }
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
/// Submits as GET to `action`, preserving `period` when `with_period` is set.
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
            label { span { "From" } input type="date" name="from" value=(range.from_str()); }
            label { span { "To" } input type="date" name="to" value=(range.to_str()); }
            label { span { "Store" } select name="store" { (store_options(stores, q.store_id(), Some("All stores"))) } }
            @if let Some(emps) = employees {
                label { span { "Employee" } select name="employee" { (options(emps, q.employee_id(), Some("All employees"))) } }
            }
            @if with_period {
                label { span { "Group by" }
                    select name="period" {
                        option value="day" selected[q.period() == "day"] { "Day" }
                        option value="week" selected[q.period() == "week"] { "Week" }
                        option value="month" selected[q.period() == "month"] { "Month" }
                    }
                }
            }
            @if !q.search().is_empty() { input type="hidden" name="search" value=(q.search()); }
            button.btn type="submit" { "Apply" }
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
                @if page > 0 { a.btn href=(format!("{base}{sep}page={}", page - 1)) { "← Previous" } }
                span.muted { "Page " (page + 1) }
                @if has_more { a.btn href=(format!("{base}{sep}page={}", page + 1)) { "Next →" } }
            }
        }
    }
}

/// A "nothing here yet" panel with an optional call to action.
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

    pub fn row(cells: &[String]) -> String {
        let mut line = cells.iter().map(|c| cell(c)).collect::<Vec<_>>().join(",");
        line.push_str("\r\n");
        line
    }

    /// Download response for CSV content.
    pub fn download(filename: &str, body: String) -> Response {
        (
            [
                (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
                (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{filename}\"")),
            ],
            body,
        )
            .into_response()
    }
}
