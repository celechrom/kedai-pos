//! Employees section: employee list, access rights (roles), timecards and total hours worked.

use std::collections::BTreeSet;

use axum::{
    extract::{Path, Query, State},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use axum_extra::extract::Form;
use chrono::NaiveDateTime;
use maud::{html, Markup};
use serde::Deserialize;

use crate::{
    auth::{self, Ctx},
    db,
    error::{bad, AppError, AppResult},
    state::AppState,
    timeutil::{self, Range, RangeQuery},
    ui,
};

const PERM: &str = "employees";
const TIMECARDS_PER_PAGE: i64 = 100;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/employees", get(list))
        .route("/employees/new", get(new_form).post(create))
        .route("/employees/{id}", get(edit_form).post(update))
        .route("/employees/{id}/delete", post(delete))
        .route("/employees/{id}/deactivate", post(deactivate))
        .route("/employees/{id}/activate", post(activate))
        .route("/employees/roles", get(roles_list))
        .route("/employees/roles/new", get(role_new_form).post(role_create))
        .route("/employees/roles/{id}", get(role_edit_form).post(role_update))
        .route("/employees/roles/{id}/delete", post(role_delete))
        .route("/employees/timecards", get(timecards_list))
        .route("/employees/timecards/new", get(timecard_new_form).post(timecard_create))
        .route("/employees/timecards/{id}", get(timecard_edit_form).post(timecard_update))
        .route("/employees/timecards/{id}/delete", post(timecard_delete))
        .route("/employees/hours", get(hours))
        .route("/employees/hours.csv", get(hours_csv))
}

// ---------- small helpers ----------

/// `%term%` for LIKE ... ESCAPE '\', with the wildcards in the term escaped.
fn like_pattern(s: &str) -> String {
    let esc = s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
    format!("%{esc}%")
}

fn parse_id(s: &str) -> Option<i64> {
    s.trim().parse().ok()
}

fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.is_unique_violation())
}

fn is_fk_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.is_foreign_key_violation())
}

/// A POS PIN is 4 to 6 digits.
fn valid_pin(pin: &str) -> bool {
    (4..=6).contains(&pin.len()) && pin.bytes().all(|b| b.is_ascii_digit())
}

fn valid_email(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else { return false };
    !local.is_empty() && !domain.is_empty() && !domain.contains('@') && !s.contains(char::is_whitespace)
}

/// Parses a `datetime-local` value ("2026-11-29T09:30", seconds optional) entered in the business's
/// local time (`tz_min` minutes east of UTC) into a unix timestamp.
fn parse_local_dt(s: &str, tz_min: i64) -> Option<i64> {
    const FORMATS: &[&str] =
        &["%Y-%m-%dT%H:%M", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M", "%Y-%m-%d %H:%M:%S"];
    let s = s.trim();
    let naive = FORMATS.iter().find_map(|f| NaiveDateTime::parse_from_str(s, f).ok())?;
    Some(naive.and_utc().timestamp() - tz_min * 60)
}

/// A unix timestamp as a `datetime-local` input value in the business's local time.
fn fmt_local_dt(ts: i64, tz_min: i64) -> String {
    timeutil::to_local(ts, tz_min).format("%Y-%m-%dT%H:%M").to_string()
}

/// Decimal hours with two places: 27000 s -> "7.50".
fn decimal_hours(secs: i64) -> String {
    format!("{:.2}", secs.max(0) as f64 / 3600.0)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct NoticeQ {
    notice: String,
}

fn notice_box(msg: Option<&str>) -> Markup {
    html! { @if let Some(m) = msg { div.notice { (m) } } }
}

// ---------- data ----------

#[derive(sqlx::FromRow, Clone)]
struct Employee {
    id: i64,
    role_id: i64,
    name: String,
    email: Option<String>,
    phone: String,
    pin: String,
    password_hash: Option<String>,
    is_owner: bool,
    all_stores: bool,
    active: bool,
}

async fn load_employee(st: &AppState, biz: i64, id: i64) -> AppResult<Employee> {
    sqlx::query_as::<_, Employee>(
        "SELECT id, role_id, name, email, phone, pin, password_hash, is_owner, all_stores, active \
         FROM employees WHERE id = ? AND business_id = ?",
    )
    .bind(id)
    .bind(biz)
    .fetch_optional(&st.db)
    .await?
    .ok_or(AppError::NotFound)
}

#[derive(sqlx::FromRow, Clone)]
struct Role {
    id: i64,
    name: String,
    is_owner: bool,
    pos_access: bool,
    backoffice_access: bool,
    permissions: String,
}

async fn load_role(st: &AppState, biz: i64, id: i64) -> AppResult<Role> {
    sqlx::query_as::<_, Role>(
        "SELECT id, name, is_owner, pos_access, backoffice_access, permissions FROM roles WHERE id = ? AND business_id = ?",
    )
    .bind(id)
    .bind(biz)
    .fetch_optional(&st.db)
    .await?
    .ok_or(AppError::NotFound)
}

async fn all_roles(st: &AppState, biz: i64) -> AppResult<Vec<Role>> {
    Ok(sqlx::query_as::<_, Role>(
        "SELECT id, name, is_owner, pos_access, backoffice_access, permissions FROM roles \
         WHERE business_id = ? ORDER BY is_owner DESC, name COLLATE NOCASE",
    )
    .bind(biz)
    .fetch_all(&st.db)
    .await?)
}

fn access_label(ctx: &Ctx, pos: bool, bo: bool) -> &'static str {
    match (pos, bo) {
        (true, true) => ctx.t("POS and back office"),
        (true, false) => ctx.t("POS only"),
        (false, true) => ctx.t("Back office only"),
        (false, false) => ctx.t("No access"),
    }
}

/// Is `pin` used by another active employee of the business?
async fn pin_taken(st: &AppState, biz: i64, pin: &str, exclude: Option<i64>) -> AppResult<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM employees WHERE business_id = ? AND active = 1 AND pin = ? AND id <> ?",
    )
    .bind(biz)
    .bind(pin)
    .bind(exclude.unwrap_or(0))
    .fetch_one(&st.db)
    .await?;
    Ok(n > 0)
}

// ---------- employee list ----------

#[derive(Deserialize, Default)]
#[serde(default)]
struct ListQ {
    search: String,
    status: String,
    notice: String,
}

#[derive(sqlx::FromRow)]
struct EmpRow {
    id: i64,
    name: String,
    email: Option<String>,
    phone: String,
    is_owner: bool,
    all_stores: bool,
    active: bool,
    has_login: i64,
    role_name: String,
    backoffice_access: bool,
    store_names: Option<String>,
}

fn employee_notice(ctx: &Ctx, code: &str) -> Option<&'static str> {
    match code {
        "created" => Some(ctx.t("Employee added.")),
        "saved" => Some(ctx.t("Changes saved.")),
        "deleted" => Some(ctx.t("Employee deleted.")),
        "deactivated" => Some(ctx.t("Employee deactivated. They can no longer sign in or use the POS.")),
        "kept" => Some(ctx.t(
            "This employee has sales or timecards, so they were deactivated instead of deleted. Their history is kept, and you can reactivate them at any time.",
        )),
        "activated" => Some(ctx.t("Employee reactivated.")),
        _ => None,
    }
}

async fn list(ctx: Ctx, State(st): State<AppState>, Query(q): Query<ListQ>) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    let search = q.search.trim();
    let mut sql = String::from(
        "SELECT e.id, e.name, e.email, e.phone, e.is_owner, e.all_stores, e.active, \
                CASE WHEN e.password_hash IS NULL THEN 0 ELSE 1 END AS has_login, \
                r.name AS role_name, r.backoffice_access, \
                (SELECT group_concat(s.name, ', ') FROM employee_stores es JOIN stores s ON s.id = es.store_id \
                  WHERE es.employee_id = e.id) AS store_names \
         FROM employees e JOIN roles r ON r.id = e.role_id WHERE e.business_id = ?",
    );
    match q.status.as_str() {
        "active" => sql.push_str(" AND e.active = 1"),
        "inactive" => sql.push_str(" AND e.active = 0"),
        _ => {}
    }
    if !search.is_empty() {
        sql.push_str(
            " AND (e.name LIKE ? ESCAPE '\\' OR IFNULL(e.email, '') LIKE ? ESCAPE '\\' OR e.phone LIKE ? ESCAPE '\\')",
        );
    }
    sql.push_str(" ORDER BY e.active DESC, e.is_owner DESC, e.name COLLATE NOCASE");
    let mut query = sqlx::query_as::<_, EmpRow>(&sql).bind(ctx.business_id);
    if !search.is_empty() {
        let p = like_pattern(search);
        query = query.bind(p.clone()).bind(p.clone()).bind(p);
    }
    let rows = query.fetch_all(&st.db).await?;

    let body = html! {
        (notice_box(employee_notice(&ctx, &q.notice)))
        div.toolbar {
            form.inline method="get" action="/employees" {
                input type="search" name="search" value=(search) placeholder=(ctx.t("Search name, email or phone"));
                " "
                select name="status" {
                    option value="" selected[q.status.is_empty()] { (ctx.t("All employees")) }
                    option value="active" selected[q.status == "active"] { (ctx.t("Active")) }
                    option value="inactive" selected[q.status == "inactive"] { (ctx.t("Inactive")) }
                }
                " "
                button.btn type="submit" { (ctx.t("Search")) }
            }
            span.spacer {}
            a.btn.primary href="/employees/new" { (ctx.t("+ Add employee")) }
        }
        @if rows.is_empty() {
            (ui::empty(ctx.t("No employees match these filters."), Some((ctx.t("+ Add employee"), "/employees/new"))))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr { th { (ctx.t("Name")) } th { (ctx.t("Email")) } th { (ctx.t("Phone")) } th { (ctx.t("Role")) } th { (ctx.t("Store access")) } th { (ctx.t("Status")) } } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td {
                                    a href=(format!("/employees/{}", r.id)) { (r.name) }
                                    @if r.is_owner { " " span.badge.accent { (ctx.t("Owner")) } }
                                }
                                td {
                                    (r.email.as_deref().unwrap_or(""))
                                    @if r.has_login != 0 && (r.backoffice_access || r.is_owner) {
                                        " " span.badge title=(ctx.t("Can sign in to the back office")) { (ctx.t("Back office")) }
                                    }
                                }
                                td { (r.phone) }
                                td { (r.role_name) }
                                td {
                                    @if r.all_stores { (ctx.t("All stores")) }
                                    @else { (r.store_names.as_deref().unwrap_or(ctx.t("No stores"))) }
                                }
                                td {
                                    @if r.active { span.badge.ok { (ctx.t("Active")) } } @else { span.badge.warn { (ctx.t("Inactive")) } }
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    Ok(ui::page(&ctx, ctx.t("Employee list"), "/employees", body))
}

// ---------- employee form ----------

#[derive(Deserialize, Default)]
#[serde(default)]
struct EmployeeForm {
    name: String,
    email: String,
    phone: String,
    role_id: String,
    pin: String,
    /// "all" | "selected"
    store_access: String,
    store: Vec<String>,
    password: String,
}

fn employee_form(
    ctx: &Ctx,
    emp: Option<&Employee>,
    roles: &[Role],
    stores: &[(i64, String)],
    selected: &[i64],
) -> Markup {
    let action = emp.map(|e| format!("/employees/{}", e.id)).unwrap_or_else(|| "/employees/new".into());
    let is_owner = emp.is_some_and(|e| e.is_owner);
    let owner_locked = is_owner && !ctx.is_owner;
    let all_stores = emp.map(|e| e.all_stores).unwrap_or(true);
    let has_login = emp.is_some_and(|e| e.password_hash.is_some());
    let default_role = roles
        .iter()
        .find(|r| !r.is_owner && r.name == "Cashier")
        .or_else(|| roles.iter().find(|r| !r.is_owner))
        .map(|r| r.id);
    let role_sel = emp.map(|e| e.role_id).or(default_role);
    let owner_role_name = roles.iter().find(|r| Some(r.id) == emp.map(|e| e.role_id)).map(|r| r.name.as_str());
    html! {
        form.stack method="post" action=(action) {
            label.field {
                span { (ctx.t("Name")) }
                input name="name" value=(emp.map(|e| e.name.as_str()).unwrap_or("")) required maxlength="100" autofocus[emp.is_none()];
            }
            div.grid2 {
                label.field {
                    span { (ctx.t("Email")) }
                    input type="email" name="email" value=(emp.and_then(|e| e.email.as_deref()).unwrap_or("")) disabled[owner_locked];
                }
                label.field {
                    span { (ctx.t("Phone")) }
                    input type="tel" name="phone" value=(emp.map(|e| e.phone.as_str()).unwrap_or(""));
                }
            }
            div.grid2 {
                label.field {
                    span { (ctx.t("Role")) }
                    @if is_owner {
                        input value=(owner_role_name.unwrap_or(ctx.t("Owner"))) disabled;
                        small.muted { (ctx.t("The owner's role can't be changed.")) }
                    } @else {
                        select name="role_id" required {
                            @for r in roles.iter().filter(|r| !r.is_owner) {
                                option value=(r.id) selected[Some(r.id) == role_sel] {
                                    (r.name) " (" (access_label(ctx, r.pos_access, r.backoffice_access)) ")"
                                }
                            }
                        }
                    }
                }
                label.field {
                    span { (ctx.t("POS PIN (4 to 6 digits)")) }
                    input name="pin" value=(emp.map(|e| e.pin.as_str()).unwrap_or("")) inputmode="numeric"
                        pattern="[0-9]{4,6}" maxlength="6" autocomplete="off";
                    small.muted { (ctx.t("Needed when the role can use the POS. Must be unique among active employees.")) }
                }
            }
            div {
                p { strong { (ctx.t("Store access")) } }
                label.check { input type="radio" name="store_access" value="all" checked[all_stores]; (ctx.t("All stores")) }
                label.check { input type="radio" name="store_access" value="selected" checked[!all_stores]; (ctx.t("Only the stores ticked below")) }
                div.grid3 style="margin-top:8px" {
                    @for (id, name) in stores {
                        label.check { input type="checkbox" name="store" value=(id) checked[selected.contains(id)]; (name) }
                    }
                }
            }
            @if owner_locked {
                p.muted { (ctx.t("Only the owner can change the owner's email and password.")) }
            } @else {
                label.field {
                    span { (ctx.t("Back-office password")) }
                    input type="password" name="password" autocomplete="new-password" minlength="8";
                    small.muted {
                        (ctx.t("Only used when the role has back-office access; the employee signs in with their email. At least 8 characters.")) " "
                        @if emp.is_some() {
                            (ctx.t("Leave blank to keep the current password.")) " "
                            @if has_login { (ctx.t("This employee has a password set.")) } @else { (ctx.t("No password is set yet.")) }
                        } @else {
                            (ctx.t("Leave blank if this employee won't sign in to the back office."))
                        }
                    }
                }
            }
            div.form-actions {
                button.btn.primary type="submit" { (ctx.t("Save")) }
                a.btn href="/employees" { (ctx.t("Cancel")) }
            }
        }
    }
}

async fn new_form(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    let roles = all_roles(&st, ctx.business_id).await?;
    let stores = db::stores(&st.db, ctx.business_id).await?;
    Ok(ui::page(&ctx, ctx.t("Add employee"), "/employees", employee_form(&ctx, None, &roles, &stores, &[])))
}

async fn edit_form(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    let e = load_employee(&st, ctx.business_id, id).await?;
    let roles = all_roles(&st, ctx.business_id).await?;
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let selected: Vec<i64> = sqlx::query_scalar("SELECT store_id FROM employee_stores WHERE employee_id = ?")
        .bind(e.id)
        .fetch_all(&st.db)
        .await?;
    let body = html! {
        (employee_form(&ctx, Some(&e), &roles, &stores, &selected))
        div.card style="margin-top:20px; max-width:760px" {
            h2 { (ctx.t("Status")) }
            p {
                @if e.active { span.badge.ok { (ctx.t("Active")) } } @else { span.badge.warn { (ctx.t("Inactive")) } }
                @if e.is_owner { " " span.badge.accent { (ctx.t("Owner")) } }
            }
            @if e.is_owner {
                p.muted { (ctx.t("The owner can't be deleted or deactivated.")) }
            } @else if e.id == ctx.employee_id {
                p.muted { (ctx.t("You can't deactivate or delete your own account while signed in with it.")) }
            } @else {
                div.form-actions {
                    @if e.active {
                        (ui::post_button(&format!("/employees/{}/deactivate", e.id), ctx.t("Deactivate"), "",
                            Some(ctx.t("Deactivate this employee? They won't be able to sign in or use the POS."))))
                    } @else {
                        (ui::post_button(&format!("/employees/{}/activate", e.id), ctx.t("Reactivate"), "", None))
                    }
                    (ui::post_button(&format!("/employees/{}/delete", e.id), ctx.t("Delete"), "danger",
                        Some(ctx.t("Delete this employee? If they have sales or timecards they will be deactivated instead."))))
                }
            }
        }
    };
    Ok(ui::page(&ctx, &ctx.tf("Edit employee: {}", &[&e.name]), "/employees", body))
}

async fn create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<EmployeeForm>) -> AppResult<Response> {
    ctx.require(PERM)?;
    save_employee(&ctx, &st, None, f).await?;
    Ok(Redirect::to("/employees?notice=created").into_response())
}

async fn update(
    ctx: Ctx,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<EmployeeForm>,
) -> AppResult<Response> {
    ctx.require(PERM)?;
    let e = load_employee(&st, ctx.business_id, id).await?;
    save_employee(&ctx, &st, Some(e), f).await?;
    Ok(Redirect::to("/employees?notice=saved").into_response())
}

/// Validates the form and inserts or updates the employee (with store access) in one transaction.
async fn save_employee(ctx: &Ctx, st: &AppState, existing: Option<Employee>, f: EmployeeForm) -> AppResult<i64> {
    let name = f.name.trim();
    if name.is_empty() {
        return Err(bad(ctx.t("Enter the employee's name.")));
    }
    let is_owner = existing.as_ref().is_some_and(|e| e.is_owner);
    // Only the owner may change the owner's sign-in details.
    let owner_locked = is_owner && !ctx.is_owner;

    // Role: the owner keeps the owner role; nobody else can be given it.
    let role = match existing.as_ref().filter(|e| e.is_owner) {
        Some(e) => load_role(st, ctx.business_id, e.role_id).await?,
        None => {
            let rid = parse_id(&f.role_id).ok_or_else(|| bad(ctx.t("Pick a role.")))?;
            let r = load_role(st, ctx.business_id, rid).await?;
            if r.is_owner {
                return Err(bad(ctx.t("The owner role belongs to the account owner and can't be given to other employees.")));
            }
            r
        }
    };

    let email = if owner_locked {
        existing.as_ref().and_then(|e| e.email.clone()).unwrap_or_default()
    } else {
        f.email.trim().to_string()
    };
    if !email.is_empty() && !valid_email(&email) {
        return Err(bad(ctx.t("Enter a valid email address, or leave the email blank.")));
    }

    let pin = f.pin.trim();
    if !pin.is_empty() && !valid_pin(pin) {
        return Err(bad(ctx.t("The POS PIN must be 4 to 6 digits.")));
    }
    if pin.is_empty() && role.pos_access {
        return Err(bad(ctx.tf(
            "Enter a 4 to 6 digit PIN: the {} role can use the POS, and the PIN is how the employee signs in there.",
            &[&role.name],
        )));
    }
    let active = existing.as_ref().map(|e| e.active).unwrap_or(true);
    if !pin.is_empty() && active && pin_taken(st, ctx.business_id, pin, existing.as_ref().map(|e| e.id)).await? {
        return Err(bad(ctx.t("Another active employee already uses this PIN. Pick a different one.")));
    }

    let all_stores = f.store_access != "selected";
    let mut store_ids = BTreeSet::new();
    if !all_stores {
        for s in &f.store {
            let sid = parse_id(s).ok_or(AppError::NotFound)?;
            if !db::store_belongs(&st.db, ctx.business_id, sid).await? {
                return Err(AppError::NotFound);
            }
            store_ids.insert(sid);
        }
        if store_ids.is_empty() {
            return Err(bad(ctx.t("Tick at least one store, or give the employee access to all stores.")));
        }
    }

    let old_hash = existing.as_ref().and_then(|e| e.password_hash.clone());
    let mut login_changed = false;
    let password_hash = if owner_locked {
        old_hash.clone()
    } else if !role.backoffice_access && !role.is_owner {
        if !f.password.is_empty() {
            return Err(bad(ctx.tf(
                "The {} role has no back-office access, so a password isn't used. Leave the password blank or pick a role with back-office access.",
                &[&role.name],
            )));
        }
        // Without back-office access there is nothing to sign in to: drop the password.
        login_changed = old_hash.is_some();
        None
    } else if !f.password.is_empty() {
        auth::validate_password(&f.password)?;
        login_changed = true;
        Some(auth::hash_password(&f.password)?)
    } else {
        old_hash.clone()
    };
    if password_hash.is_some() && email.is_empty() {
        return Err(bad(ctx.t("Enter an email: it's what this employee uses to sign in to the back office.")));
    }
    if let Some(e) = &existing {
        if password_hash.is_some() && e.email.as_deref().unwrap_or("") != email {
            login_changed = true;
        }
    }

    let email_val: Option<&str> = if email.is_empty() { None } else { Some(email.as_str()) };
    let mut tx = st.db.begin().await?;
    let res = match &existing {
        None => {
            sqlx::query_scalar::<_, i64>(
                "INSERT INTO employees (business_id, role_id, name, email, phone, pin, password_hash, all_stores, created_at) \
                 VALUES (?,?,?,?,?,?,?,?,?) RETURNING id",
            )
            .bind(ctx.business_id)
            .bind(role.id)
            .bind(name)
            .bind(email_val)
            .bind(f.phone.trim())
            .bind(pin)
            .bind(&password_hash)
            .bind(all_stores)
            .bind(timeutil::now())
            .fetch_one(&mut *tx)
            .await
        }
        Some(e) => sqlx::query(
            "UPDATE employees SET role_id = ?, name = ?, email = ?, phone = ?, pin = ?, password_hash = ?, all_stores = ? \
             WHERE id = ? AND business_id = ?",
        )
        .bind(role.id)
        .bind(name)
        .bind(email_val)
        .bind(f.phone.trim())
        .bind(pin)
        .bind(&password_hash)
        .bind(all_stores)
        .bind(e.id)
        .bind(ctx.business_id)
        .execute(&mut *tx)
        .await
        .map(|_| e.id),
    };
    let id = match res {
        Ok(id) => id,
        Err(e) if is_unique_violation(&e) => {
            return Err(bad(ctx.t(
                "This email is already used to sign in to a Sini Mart back office. Use a different email, or leave the password blank so the employee doesn't sign in.",
            )))
        }
        Err(e) => return Err(e.into()),
    };
    sqlx::query("DELETE FROM employee_stores WHERE employee_id = ?").bind(id).execute(&mut *tx).await?;
    for sid in &store_ids {
        sqlx::query("INSERT INTO employee_stores (employee_id, store_id) VALUES (?, ?)")
            .bind(id)
            .bind(sid)
            .execute(&mut *tx)
            .await?;
    }
    // Sign the employee out everywhere when their sign-in details change (but not the person making the change).
    if login_changed && id != ctx.employee_id {
        sqlx::query("DELETE FROM sessions WHERE employee_id = ?").bind(id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(id)
}

// ---------- delete / deactivate / reactivate ----------

fn check_removable(ctx: &Ctx, e: &Employee) -> AppResult<()> {
    if e.is_owner {
        return Err(bad(ctx.t("The owner can't be deleted or deactivated.")));
    }
    if e.id == ctx.employee_id {
        return Err(bad(ctx.t("You can't deactivate or delete your own account while signed in with it.")));
    }
    Ok(())
}

async fn set_inactive(st: &AppState, biz: i64, id: i64) -> AppResult<()> {
    let mut tx = st.db.begin().await?;
    sqlx::query("UPDATE employees SET active = 0 WHERE id = ? AND business_id = ?")
        .bind(id)
        .bind(biz)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM sessions WHERE employee_id = ?").bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

async fn delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Response> {
    ctx.require(PERM)?;
    let e = load_employee(&st, ctx.business_id, id).await?;
    check_removable(&ctx, &e)?;
    let history: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM receipts WHERE employee_id = ?) + (SELECT COUNT(*) FROM timecards WHERE employee_id = ?)",
    )
    .bind(e.id)
    .bind(e.id)
    .fetch_one(&st.db)
    .await?;
    if history > 0 {
        set_inactive(&st, ctx.business_id, e.id).await?;
        return Ok(Redirect::to("/employees?notice=kept").into_response());
    }
    match sqlx::query("DELETE FROM employees WHERE id = ? AND business_id = ?")
        .bind(e.id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await
    {
        Ok(_) => Ok(Redirect::to("/employees?notice=deleted").into_response()),
        // Still referenced elsewhere (shifts, stock history, documents): keep the record.
        Err(err) if is_fk_violation(&err) => {
            set_inactive(&st, ctx.business_id, e.id).await?;
            Ok(Redirect::to("/employees?notice=kept").into_response())
        }
        Err(err) => Err(err.into()),
    }
}

async fn deactivate(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Response> {
    ctx.require(PERM)?;
    let e = load_employee(&st, ctx.business_id, id).await?;
    check_removable(&ctx, &e)?;
    set_inactive(&st, ctx.business_id, e.id).await?;
    Ok(Redirect::to("/employees?notice=deactivated").into_response())
}

async fn activate(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Response> {
    ctx.require(PERM)?;
    let e = load_employee(&st, ctx.business_id, id).await?;
    if !e.pin.is_empty() && pin_taken(&st, ctx.business_id, &e.pin, Some(e.id)).await? {
        return Err(bad(ctx.tf(
            "Another active employee uses PIN {}. Give {} a different PIN first, then reactivate them.",
            &[&e.pin, &e.name],
        )));
    }
    sqlx::query("UPDATE employees SET active = 1 WHERE id = ? AND business_id = ?")
        .bind(e.id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/employees?notice=activated").into_response())
}

// ---------- access rights (roles) ----------

#[derive(sqlx::FromRow)]
struct RoleRow {
    id: i64,
    name: String,
    is_owner: bool,
    pos_access: bool,
    backoffice_access: bool,
    permissions: String,
    employees: i64,
}

fn role_notice(ctx: &Ctx, code: &str) -> Option<&'static str> {
    match code {
        "created" => Some(ctx.t("Role added.")),
        "saved" => Some(ctx.t("Changes saved.")),
        "deleted" => Some(ctx.t("Role deleted.")),
        _ => None,
    }
}

async fn roles_list(ctx: Ctx, State(st): State<AppState>, Query(n): Query<NoticeQ>) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    let rows = sqlx::query_as::<_, RoleRow>(
        "SELECT r.id, r.name, r.is_owner, r.pos_access, r.backoffice_access, r.permissions, \
                (SELECT COUNT(*) FROM employees e WHERE e.role_id = r.id) AS employees \
         FROM roles r WHERE r.business_id = ? ORDER BY r.is_owner DESC, r.name COLLATE NOCASE",
    )
    .bind(ctx.business_id)
    .fetch_all(&st.db)
    .await?;
    let body = html! {
        (notice_box(role_notice(&ctx, &n.notice)))
        div.toolbar {
            span.muted { (ctx.t("Roles decide what employees can do on the POS and in the back office.")) }
            span.spacer {}
            a.btn.primary href="/employees/roles/new" { (ctx.t("+ Add role")) }
        }
        div.table-wrap {
            table.data {
                thead { tr { th { (ctx.t("Role")) } th { (ctx.t("Access")) } th { (ctx.t("Permissions")) } th.num { (ctx.t("Employees")) } } }
                tbody {
                    @for r in &rows {
                        @let nperms = r.permissions.split(',').filter(|p| !p.trim().is_empty()).count();
                        tr {
                            td {
                                a href=(format!("/employees/roles/{}", r.id)) { (r.name) }
                                @if r.is_owner { " " span.badge.accent { (ctx.t("Owner")) } }
                            }
                            td { (access_label(&ctx, r.pos_access || r.is_owner, r.backoffice_access || r.is_owner)) }
                            td {
                                @if r.is_owner { (ctx.t("Full access")) }
                                @else { (ctx.tf("{} of {}", &[&nperms, &auth::PERMISSIONS.len()])) }
                            }
                            td.num { (r.employees) }
                        }
                    }
                }
            }
        }
    };
    Ok(ui::page(&ctx, ctx.t("Access rights"), "/employees/roles", body))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RoleForm {
    name: String,
    pos_access: Option<String>,
    backoffice_access: Option<String>,
    perm: Vec<String>,
}

fn role_form(ctx: &Ctx, r: Option<&Role>) -> Markup {
    let readonly = r.is_some_and(|r| r.is_owner);
    let action = r.map(|r| format!("/employees/roles/{}", r.id)).unwrap_or_else(|| "/employees/roles/new".into());
    let perms: Vec<&str> = r.map(|r| r.permissions.split(',').map(str::trim).collect()).unwrap_or_default();
    let has = |k: &str| readonly || perms.contains(&k);
    let pos = r.map(|r| r.pos_access || r.is_owner).unwrap_or(true);
    let bo = r.map(|r| r.backoffice_access || r.is_owner).unwrap_or(false);
    let backoffice_perms = auth::PERMISSIONS.iter().filter(|p| !p.0.starts_with("pos_"));
    let pos_perms = auth::PERMISSIONS.iter().filter(|p| p.0.starts_with("pos_"));
    html! {
        @if readonly {
            div.notice { (ctx.t("The owner role always has full access to the POS and the back office. It can't be changed or deleted.")) }
        }
        form.stack method="post" action=(action) {
            label.field {
                span { (ctx.t("Role name")) }
                input name="name" value=(r.map(|r| r.name.as_str()).unwrap_or("")) required maxlength="60" disabled[readonly] autofocus[r.is_none()];
            }
            div.grid2 {
                label.check { input type="checkbox" name="pos_access" value="1" checked[pos] disabled[readonly]; (ctx.t("Can use the POS")) }
                label.check { input type="checkbox" name="backoffice_access" value="1" checked[bo] disabled[readonly]; (ctx.t("Can sign in to the back office")) }
            }
            div.card {
                h2 { (ctx.t("Back office")) }
                p.muted { (ctx.t("Sections this role can open in the back office (needs back-office access).")) }
                @for (key, desc) in backoffice_perms {
                    label.check { input type="checkbox" name="perm" value=(key) checked[has(*key)] disabled[readonly]; (ctx.t(desc)) }
                }
            }
            div.card {
                h2 { "POS" }
                p.muted { (ctx.t("What this role can do on the POS (needs POS access).")) }
                @for (key, desc) in pos_perms {
                    label.check { input type="checkbox" name="perm" value=(key) checked[has(*key)] disabled[readonly]; (ctx.t(desc)) }
                }
            }
            div.form-actions {
                @if !readonly { button.btn.primary type="submit" { (ctx.t("Save")) } }
                a.btn href="/employees/roles" { @if readonly { (ctx.t("Back")) } @else { (ctx.t("Cancel")) } }
            }
        }
    }
}

async fn role_new_form(ctx: Ctx) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    Ok(ui::page(&ctx, ctx.t("Add role"), "/employees/roles", role_form(&ctx, None)))
}

async fn role_edit_form(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    let r = load_role(&st, ctx.business_id, id).await?;
    let used: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM employees WHERE role_id = ?")
        .bind(r.id)
        .fetch_one(&st.db)
        .await?;
    let body = html! {
        (role_form(&ctx, Some(&r)))
        @if !r.is_owner {
            div style="margin-top:20px" {
                @if used > 0 {
                    p.muted { (ctx.tf("{} employee(s) have this role, so it can't be deleted. Give them another role first.", &[&used])) }
                } @else {
                    (ui::post_button(&format!("/employees/roles/{}/delete", r.id), ctx.t("Delete role"), "danger", Some(ctx.t("Delete this role?"))))
                }
            }
        }
    };
    let title = if r.is_owner { ctx.tf("Role: {}", &[&r.name]) } else { ctx.tf("Edit role: {}", &[&r.name]) };
    Ok(ui::page(&ctx, &title, "/employees/roles", body))
}

async fn save_role(ctx: &Ctx, st: &AppState, id: Option<i64>, f: RoleForm) -> AppResult<()> {
    let name = f.name.trim();
    if name.is_empty() {
        return Err(bad(ctx.t("Enter a role name.")));
    }
    let dup: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM roles WHERE business_id = ? AND lower(name) = lower(?) AND id <> ?",
    )
    .bind(ctx.business_id)
    .bind(name)
    .bind(id.unwrap_or(0))
    .fetch_one(&st.db)
    .await?;
    if dup > 0 {
        return Err(bad(ctx.t("A role with this name already exists.")));
    }
    let pos = f.pos_access.is_some();
    let bo = f.backoffice_access.is_some();
    if !pos && !bo {
        return Err(bad(ctx.t("Give the role POS access, back-office access, or both.")));
    }
    // Keep only known permission keys, in the canonical order.
    let perms: Vec<&str> =
        auth::PERMISSIONS.iter().map(|p| p.0).filter(|k| f.perm.iter().any(|x| x == k)).collect();
    let perms = perms.join(",");
    match id {
        None => {
            sqlx::query(
                "INSERT INTO roles (business_id, name, is_owner, pos_access, backoffice_access, permissions) VALUES (?,?,0,?,?,?)",
            )
            .bind(ctx.business_id)
            .bind(name)
            .bind(pos)
            .bind(bo)
            .bind(perms)
            .execute(&st.db)
            .await?;
        }
        Some(id) => {
            sqlx::query(
                "UPDATE roles SET name = ?, pos_access = ?, backoffice_access = ?, permissions = ? \
                 WHERE id = ? AND business_id = ? AND is_owner = 0",
            )
            .bind(name)
            .bind(pos)
            .bind(bo)
            .bind(perms)
            .bind(id)
            .bind(ctx.business_id)
            .execute(&st.db)
            .await?;
        }
    }
    Ok(())
}

async fn role_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<RoleForm>) -> AppResult<Response> {
    ctx.require(PERM)?;
    save_role(&ctx, &st, None, f).await?;
    Ok(Redirect::to("/employees/roles?notice=created").into_response())
}

async fn role_update(
    ctx: Ctx,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<RoleForm>,
) -> AppResult<Response> {
    ctx.require(PERM)?;
    let r = load_role(&st, ctx.business_id, id).await?;
    if r.is_owner {
        return Err(bad(ctx.t("The owner role can't be changed.")));
    }
    save_role(&ctx, &st, Some(r.id), f).await?;
    Ok(Redirect::to("/employees/roles?notice=saved").into_response())
}

async fn role_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Response> {
    ctx.require(PERM)?;
    let r = load_role(&st, ctx.business_id, id).await?;
    if r.is_owner {
        return Err(bad(ctx.t("The owner role can't be deleted.")));
    }
    let used: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM employees WHERE role_id = ?")
        .bind(r.id)
        .fetch_one(&st.db)
        .await?;
    if used > 0 {
        return Err(bad(ctx.tf(
            "{} employee(s) have the {} role (active or inactive). Give them another role before deleting it.",
            &[&used, &r.name],
        )));
    }
    sqlx::query("DELETE FROM roles WHERE id = ? AND business_id = ?")
        .bind(r.id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    Ok(Redirect::to("/employees/roles?notice=deleted").into_response())
}

// ---------- timecards ----------

#[derive(sqlx::FromRow)]
struct TimecardRow {
    id: i64,
    employee_name: String,
    store_name: String,
    clock_in: i64,
    clock_out: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct Timecard {
    id: i64,
    employee_id: i64,
    store_id: i64,
    clock_in: i64,
    clock_out: Option<i64>,
}

fn timecard_notice(ctx: &Ctx, code: &str) -> Option<&'static str> {
    match code {
        "created" => Some(ctx.t("Timecard added.")),
        "saved" => Some(ctx.t("Timecard saved.")),
        "deleted" => Some(ctx.t("Timecard deleted.")),
        _ => None,
    }
}

async fn timecards_list(
    ctx: Ctx,
    State(st): State<AppState>,
    Query(q): Query<RangeQuery>,
    Query(n): Query<NoticeQ>,
) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    let range = Range::from_query(&q, ctx.tz());
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let emps = db::employees(&st.db, ctx.business_id).await?;
    let page = q.page();
    let mut sql = String::from(
        "SELECT t.id, e.name AS employee_name, s.name AS store_name, t.clock_in, t.clock_out \
         FROM timecards t JOIN employees e ON e.id = t.employee_id JOIN stores s ON s.id = t.store_id \
         WHERE t.business_id = ? AND t.clock_in >= ? AND t.clock_in < ?",
    );
    if q.store_id().is_some() {
        sql.push_str(" AND t.store_id = ?");
    }
    if q.employee_id().is_some() {
        sql.push_str(" AND t.employee_id = ?");
    }
    sql.push_str(" ORDER BY t.clock_in DESC, t.id DESC LIMIT ? OFFSET ?");
    let mut query = sqlx::query_as::<_, TimecardRow>(&sql).bind(ctx.business_id).bind(range.start).bind(range.end);
    if let Some(s) = q.store_id() {
        query = query.bind(s);
    }
    if let Some(e) = q.employee_id() {
        query = query.bind(e);
    }
    let mut rows = query.bind(TIMECARDS_PER_PAGE + 1).bind(page * TIMECARDS_PER_PAGE).fetch_all(&st.db).await?;
    let has_more = rows.len() as i64 > TIMECARDS_PER_PAGE;
    rows.truncate(TIMECARDS_PER_PAGE as usize);
    let base = format!("/employees/timecards{}", ui::range_qs(&q, &range));

    let body = html! {
        (notice_box(timecard_notice(&ctx, &n.notice)))
        (ui::range_filter("/employees/timecards", &q, &range, &stores, Some(&emps), false))
        div.toolbar {
            span.muted { (ctx.tf("Times are in the business's time zone (UTC{}).", &[&fmt_offset(ctx.tz())])) }
            span.spacer {}
            a.btn.primary href="/employees/timecards/new" { (ctx.t("+ Add timecard")) }
        }
        @if rows.is_empty() {
            (ui::empty(ctx.t("No timecards in this period."), Some((ctx.t("+ Add timecard"), "/employees/timecards/new"))))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr { th { (ctx.t("Employee")) } th { (ctx.t("Store")) } th { (ctx.t("Clock in")) } th { (ctx.t("Clock out")) } th.num { (ctx.t("Hours")) } th {} } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td { (r.employee_name) }
                                td { (r.store_name) }
                                td { (ctx.dt(r.clock_in)) }
                                td {
                                    @match r.clock_out {
                                        Some(out) => { (ctx.dt(out)) }
                                        None => { span.badge.accent { (ctx.t("Still clocked in")) } }
                                    }
                                }
                                td.num {
                                    @match r.clock_out {
                                        Some(out) => { (timeutil::fmt_duration(out - r.clock_in)) }
                                        None => { "—" }
                                    }
                                }
                                td.num { a.btn.small href=(format!("/employees/timecards/{}", r.id)) { (ctx.t("Edit")) } }
                            }
                        }
                    }
                }
            }
        }
        (ui::pager(&base, page, has_more))
    };
    Ok(ui::page(&ctx, ctx.t("Timecards"), "/employees/timecards", body))
}

/// "+08:00" / "-05:30"
fn fmt_offset(tz_min: i64) -> String {
    let sign = if tz_min < 0 { '-' } else { '+' };
    let m = tz_min.abs();
    format!("{sign}{:02}:{:02}", m / 60, m % 60)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TimecardForm {
    employee_id: String,
    store_id: String,
    clock_in: String,
    clock_out: String,
}

fn timecard_form(
    ctx: &Ctx,
    tc: Option<&Timecard>,
    emps: &[(i64, String)],
    stores: &[(i64, String)],
) -> Markup {
    let action = tc.map(|t| format!("/employees/timecards/{}", t.id)).unwrap_or_else(|| "/employees/timecards/new".into());
    let store_sel = tc.map(|t| t.store_id).or_else(|| stores.first().map(|s| s.0));
    html! {
        form.stack method="post" action=(action) {
            div.grid2 {
                label.field {
                    span { (ctx.t("Employee")) }
                    select name="employee_id" required {
                        (ui::options(emps, tc.map(|t| t.employee_id), if tc.is_none() { Some(ctx.t("Pick an employee")) } else { None }))
                    }
                }
                label.field {
                    span { (ctx.t("Store")) }
                    select name="store_id" required { (ui::store_options(stores, store_sel, None)) }
                }
            }
            div.grid2 {
                label.field {
                    span { (ctx.t("Clock in")) }
                    input type="datetime-local" name="clock_in" required
                        value=(tc.map(|t| fmt_local_dt(t.clock_in, ctx.tz())).unwrap_or_default());
                }
                label.field {
                    span { (ctx.t("Clock out")) }
                    input type="datetime-local" name="clock_out"
                        value=(tc.and_then(|t| t.clock_out).map(|t| fmt_local_dt(t, ctx.tz())).unwrap_or_default());
                    small.muted { (ctx.t("Leave blank if the employee is still clocked in.")) }
                }
            }
            p.muted { (ctx.tf("Times are in the business's time zone (UTC{}).", &[&fmt_offset(ctx.tz())])) }
            div.form-actions {
                button.btn.primary type="submit" { (ctx.t("Save")) }
                a.btn href="/employees/timecards" { (ctx.t("Cancel")) }
            }
        }
    }
}

/// Active employees, plus `include` (the timecard's employee, even if inactive).
async fn timecard_employees(st: &AppState, biz: i64, include: Option<i64>) -> AppResult<Vec<(i64, String)>> {
    Ok(sqlx::query_as(
        "SELECT id, name FROM employees WHERE business_id = ? AND (active = 1 OR id = ?) ORDER BY name COLLATE NOCASE",
    )
    .bind(biz)
    .bind(include.unwrap_or(0))
    .fetch_all(&st.db)
    .await?)
}

async fn timecard_new_form(ctx: Ctx, State(st): State<AppState>) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    let emps = timecard_employees(&st, ctx.business_id, None).await?;
    let stores = db::stores(&st.db, ctx.business_id).await?;
    Ok(ui::page(&ctx, ctx.t("Add timecard"), "/employees/timecards", timecard_form(&ctx, None, &emps, &stores)))
}

async fn load_timecard(st: &AppState, biz: i64, id: i64) -> AppResult<Timecard> {
    sqlx::query_as::<_, Timecard>(
        "SELECT id, employee_id, store_id, clock_in, clock_out FROM timecards WHERE id = ? AND business_id = ?",
    )
    .bind(id)
    .bind(biz)
    .fetch_optional(&st.db)
    .await?
    .ok_or(AppError::NotFound)
}

async fn timecard_edit_form(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    let tc = load_timecard(&st, ctx.business_id, id).await?;
    let emps = timecard_employees(&st, ctx.business_id, Some(tc.employee_id)).await?;
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let body = html! {
        (timecard_form(&ctx, Some(&tc), &emps, &stores))
        div style="margin-top:20px" {
            (ui::post_button(&format!("/employees/timecards/{}/delete", tc.id), ctx.t("Delete timecard"), "danger", Some(ctx.t("Delete this timecard?"))))
        }
    };
    Ok(ui::page(&ctx, ctx.t("Edit timecard"), "/employees/timecards", body))
}

/// Validated timecard: (employee_id, store_id, clock_in, clock_out).
async fn validate_timecard(
    ctx: &Ctx,
    st: &AppState,
    id: Option<i64>,
    f: &TimecardForm,
) -> AppResult<(i64, i64, i64, Option<i64>)> {
    let emp_id = parse_id(&f.employee_id).ok_or_else(|| bad(ctx.t("Pick an employee.")))?;
    let emp_name: String = sqlx::query_scalar("SELECT name FROM employees WHERE id = ? AND business_id = ?")
        .bind(emp_id)
        .bind(ctx.business_id)
        .fetch_optional(&st.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let store_id = parse_id(&f.store_id).ok_or_else(|| bad(ctx.t("Pick a store.")))?;
    if !db::store_belongs(&st.db, ctx.business_id, store_id).await? {
        return Err(AppError::NotFound);
    }
    let clock_in = parse_local_dt(&f.clock_in, ctx.tz()).ok_or_else(|| bad(ctx.t("Enter the clock-in date and time.")))?;
    let clock_out = if f.clock_out.trim().is_empty() {
        None
    } else {
        Some(parse_local_dt(&f.clock_out, ctx.tz()).ok_or_else(|| bad(ctx.t("The clock-out date and time isn't valid.")))?)
    };
    if let Some(out) = clock_out {
        if out <= clock_in {
            return Err(bad(ctx.t("Clock out must be after clock in.")));
        }
    }
    // Overlap with another timecard of the same employee; an open timecard runs until it is clocked out.
    let clash: Option<(i64, Option<i64>)> = sqlx::query_as(
        "SELECT clock_in, clock_out FROM timecards \
         WHERE business_id = ? AND employee_id = ? AND id <> ? AND clock_in < ? AND (clock_out IS NULL OR clock_out > ?) \
         ORDER BY clock_in LIMIT 1",
    )
    .bind(ctx.business_id)
    .bind(emp_id)
    .bind(id.unwrap_or(0))
    .bind(clock_out.unwrap_or(i64::MAX))
    .bind(clock_in)
    .fetch_optional(&st.db)
    .await?;
    if let Some((cin, cout)) = clash {
        let until = cout.map(|t| ctx.dt(t)).unwrap_or_else(|| ctx.t("still clocked in").into());
        return Err(bad(ctx.tf(
            "This overlaps another timecard for {} ({} to {}). Timecards of the same employee can't overlap.",
            &[&emp_name, &ctx.dt(cin), &until],
        )));
    }
    Ok((emp_id, store_id, clock_in, clock_out))
}

/// Back to the list, showing the dates around the saved timecard.
fn timecards_redirect(ctx: &Ctx, clock_in: i64, notice: &str) -> Response {
    let day = timeutil::local_date(clock_in, ctx.tz());
    let today = timeutil::local_date(timeutil::now(), ctx.tz());
    let to = day.max(today);
    Redirect::to(&format!(
        "/employees/timecards?from={}&to={}&notice={notice}",
        day.format("%Y-%m-%d"),
        to.format("%Y-%m-%d")
    ))
    .into_response()
}

async fn timecard_create(ctx: Ctx, State(st): State<AppState>, Form(f): Form<TimecardForm>) -> AppResult<Response> {
    ctx.require(PERM)?;
    let (emp, store, cin, cout) = validate_timecard(&ctx, &st, None, &f).await?;
    sqlx::query("INSERT INTO timecards (business_id, employee_id, store_id, clock_in, clock_out) VALUES (?,?,?,?,?)")
        .bind(ctx.business_id)
        .bind(emp)
        .bind(store)
        .bind(cin)
        .bind(cout)
        .execute(&st.db)
        .await?;
    Ok(timecards_redirect(&ctx, cin, "created"))
}

async fn timecard_update(
    ctx: Ctx,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<TimecardForm>,
) -> AppResult<Response> {
    ctx.require(PERM)?;
    let tc = load_timecard(&st, ctx.business_id, id).await?;
    let (emp, store, cin, cout) = validate_timecard(&ctx, &st, Some(tc.id), &f).await?;
    sqlx::query(
        "UPDATE timecards SET employee_id = ?, store_id = ?, clock_in = ?, clock_out = ? WHERE id = ? AND business_id = ?",
    )
    .bind(emp)
    .bind(store)
    .bind(cin)
    .bind(cout)
    .bind(tc.id)
    .bind(ctx.business_id)
    .execute(&st.db)
    .await?;
    Ok(timecards_redirect(&ctx, cin, "saved"))
}

async fn timecard_delete(ctx: Ctx, State(st): State<AppState>, Path(id): Path<i64>) -> AppResult<Response> {
    ctx.require(PERM)?;
    let tc = load_timecard(&st, ctx.business_id, id).await?;
    sqlx::query("DELETE FROM timecards WHERE id = ? AND business_id = ?")
        .bind(tc.id)
        .bind(ctx.business_id)
        .execute(&st.db)
        .await?;
    Ok(timecards_redirect(&ctx, tc.clock_in, "deleted"))
}

// ---------- total hours worked ----------

#[derive(sqlx::FromRow)]
struct HoursRow {
    id: i64,
    name: String,
    cards: i64,
    open_cards: i64,
    secs: i64,
}

/// Per employee: timecards that clocked in within the range, and the hours of the closed ones.
async fn hours_rows(ctx: &Ctx, st: &AppState, q: &RangeQuery, range: &Range) -> AppResult<Vec<HoursRow>> {
    let mut sql = String::from(
        "SELECT e.id, e.name, COUNT(t.id) AS cards, \
                SUM(CASE WHEN t.clock_out IS NULL THEN 1 ELSE 0 END) AS open_cards, \
                SUM(CASE WHEN t.clock_out IS NULL THEN 0 ELSE t.clock_out - t.clock_in END) AS secs \
         FROM timecards t JOIN employees e ON e.id = t.employee_id \
         WHERE t.business_id = ? AND t.clock_in >= ? AND t.clock_in < ?",
    );
    if q.store_id().is_some() {
        sql.push_str(" AND t.store_id = ?");
    }
    sql.push_str(" GROUP BY e.id, e.name ORDER BY e.name COLLATE NOCASE");
    let mut query = sqlx::query_as::<_, HoursRow>(&sql).bind(ctx.business_id).bind(range.start).bind(range.end);
    if let Some(s) = q.store_id() {
        query = query.bind(s);
    }
    Ok(query.fetch_all(&st.db).await?)
}

async fn hours(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>) -> AppResult<Html<String>> {
    ctx.require(PERM)?;
    let range = Range::from_query(&q, ctx.tz());
    let stores = db::stores(&st.db, ctx.business_id).await?;
    let rows = hours_rows(&ctx, &st, &q, &range).await?;
    let total_secs: i64 = rows.iter().map(|r| r.secs).sum();
    let total_cards: i64 = rows.iter().map(|r| r.cards).sum();
    let open: i64 = rows.iter().map(|r| r.open_cards).sum();
    let qs = ui::range_qs(&q, &range);
    let body = html! {
        (ui::range_filter("/employees/hours", &q, &range, &stores, None, false))
        div.toolbar {
            span.muted {
                (ctx.t("Timecards that clocked in during the period."))
                @if open > 0 { " " (ctx.tf("{} still clocked in (not counted in hours).", &[&open])) }
            }
            span.spacer {}
            a.btn href=(format!("/employees/hours.csv{qs}")) { (ctx.t("Export CSV")) }
        }
        @if rows.is_empty() {
            (ui::empty(ctx.t("No timecards in this period."), None))
        } @else {
            div.table-wrap {
                table.data {
                    thead { tr { th { (ctx.t("Employee")) } th.num { (ctx.t("Timecards")) } th.num { (ctx.t("Total hours (h:mm)")) } th.num { (ctx.t("Hours")) } } }
                    tbody {
                        @for r in &rows {
                            tr {
                                td {
                                    a href=(format!("/employees/timecards{qs}&employee={}", r.id)) { (r.name) }
                                }
                                td.num { (r.cards) }
                                td.num { (timeutil::fmt_duration(r.secs)) }
                                td.num { (decimal_hours(r.secs)) }
                            }
                        }
                    }
                    tfoot {
                        tr {
                            td { (ctx.t("Total")) }
                            td.num { (total_cards) }
                            td.num { (timeutil::fmt_duration(total_secs)) }
                            td.num { (decimal_hours(total_secs)) }
                        }
                    }
                }
            }
        }
    };
    Ok(ui::page(&ctx, ctx.t("Total hours worked"), "/employees/hours", body))
}

async fn hours_csv(ctx: Ctx, State(st): State<AppState>, Query(q): Query<RangeQuery>) -> AppResult<Response> {
    ctx.require(PERM)?;
    let range = Range::from_query(&q, ctx.tz());
    let rows = hours_rows(&ctx, &st, &q, &range).await?;
    let mut out = ui::csv::row(&[
        "Employee".into(),
        "Timecards".into(),
        "Still clocked in".into(),
        "Hours".into(),
        "Duration (h:mm)".into(),
    ]);
    for r in &rows {
        out.push_str(&ui::csv::row(&[
            r.name.clone(),
            r.cards.to_string(),
            r.open_cards.to_string(),
            decimal_hours(r.secs),
            timeutil::fmt_duration(r.secs),
        ]));
    }
    Ok(ui::csv::download(&format!("hours-worked-{}-to-{}.csv", range.from_str(), range.to_str()), out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn datetime_local_uses_business_offset() {
        // 2026-11-29 09:30 at UTC+8 is 01:30 UTC.
        let utc_0130 = chrono::NaiveDate::from_ymd_opt(2026, 11, 29)
            .unwrap()
            .and_hms_opt(1, 30, 0)
            .unwrap()
            .and_utc()
            .timestamp();
        assert_eq!(parse_local_dt("2026-11-29T09:30", 480), Some(utc_0130));
        // Same wall-clock time at UTC-5 is 14:30 UTC.
        assert_eq!(parse_local_dt("2026-11-29T09:30", -300), Some(utc_0130 + 13 * 3600));
        // UTC+5:30
        assert_eq!(parse_local_dt("2026-11-29T07:00", 330), Some(utc_0130));
        // Seconds and a space separator are accepted; whitespace trimmed.
        assert_eq!(parse_local_dt(" 2026-11-29T09:30:15 ", 480), Some(utc_0130 + 15));
        assert_eq!(parse_local_dt("2026-11-29 09:30", 480), Some(utc_0130));
        // Crossing midnight backwards: 00:15 at UTC+8 is 16:15 the previous day UTC.
        assert_eq!(parse_local_dt("2026-11-30T00:15", 480), Some(utc_0130 + 15 * 3600 - 15 * 60 + 0));
    }

    #[test]
    fn datetime_local_rejects_garbage() {
        assert_eq!(parse_local_dt("", 480), None);
        assert_eq!(parse_local_dt("2026-11-29", 480), None);
        assert_eq!(parse_local_dt("2026-13-01T10:00", 480), None);
        assert_eq!(parse_local_dt("29/11/2026 10:00", 480), None);
        assert_eq!(parse_local_dt("2026-11-29T25:00", 480), None);
    }

    #[test]
    fn datetime_local_round_trips() {
        for tz in [480, -300, 0, 330, 345, -720, 840] {
            let ts = parse_local_dt("2026-02-28T23:45", tz).unwrap();
            assert_eq!(fmt_local_dt(ts, tz), "2026-02-28T23:45", "tz {tz}");
        }
    }

    #[test]
    fn pins() {
        assert!(valid_pin("0000"));
        assert!(valid_pin("123456"));
        assert!(!valid_pin("123"));
        assert!(!valid_pin("1234567"));
        assert!(!valid_pin("12a4"));
        assert!(!valid_pin("١٢٣٤")); // non-ASCII digits
    }

    #[test]
    fn emails_and_helpers() {
        assert!(valid_email("ana@example.com"));
        assert!(!valid_email("ana"));
        assert!(!valid_email("@example.com"));
        assert!(!valid_email("ana@"));
        assert!(!valid_email("a b@example.com"));
        assert_eq!(like_pattern("50%_off\\"), "%50\\%\\_off\\\\%");
        assert_eq!(fmt_offset(480), "+08:00");
        assert_eq!(fmt_offset(-330), "-05:30");
        assert_eq!(decimal_hours(27000), "7.50");
    }
}

/// Malay translations for this module (see src/i18n.rs).
pub const MS: crate::i18n::Dict = &[
    ("POS and back office", "POS dan pejabat belakang"),
    ("POS only", "POS sahaja"),
    ("Back office only", "Pejabat belakang sahaja"),
    ("No access", "Tiada akses"),
    ("Employee added.", "Pekerja telah ditambah."),
    ("Changes saved.", "Perubahan telah disimpan."),
    ("Employee deleted.", "Pekerja telah dipadam."),
    ("Employee deactivated. They can no longer sign in or use the POS.", "Pekerja telah dinyahaktifkan. Mereka tidak lagi boleh log masuk atau menggunakan POS."),
    ("This employee has sales or timecards, so they were deactivated instead of deleted. Their history is kept, and you can reactivate them at any time.", "Pekerja ini mempunyai jualan atau kad masa, jadi mereka dinyahaktifkan dan bukan dipadam. Sejarah mereka disimpan dan anda boleh mengaktifkannya semula pada bila-bila masa."),
    ("Employee reactivated.", "Pekerja telah diaktifkan semula."),
    ("Search name, email or phone", "Cari nama, e-mel atau telefon"),
    ("Active", "Aktif"),
    ("Inactive", "Tidak aktif"),
    ("+ Add employee", "+ Tambah pekerja"),
    ("No employees match these filters.", "Tiada pekerja sepadan dengan penapis ini."),
    ("Role", "Peranan"),
    ("Store access", "Akses kedai"),
    ("Owner", "Pemilik"),
    ("Can sign in to the back office", "Boleh log masuk ke pejabat belakang"),
    ("Back office", "Pejabat belakang"),
    ("No stores", "Tiada kedai"),
    ("Employee list", "Senarai pekerja"),
    ("The owner's role can't be changed.", "Peranan pemilik tidak boleh diubah."),
    ("POS PIN (4 to 6 digits)", "PIN POS (4 hingga 6 digit)"),
    ("Needed when the role can use the POS. Must be unique among active employees.", "Diperlukan jika peranan boleh menggunakan POS. Mesti unik dalam kalangan pekerja aktif."),
    ("Only the stores ticked below", "Hanya kedai yang ditandakan di bawah"),
    ("Only the owner can change the owner's email and password.", "Hanya pemilik boleh menukar e-mel dan kata laluan pemilik."),
    ("Back-office password", "Kata laluan pejabat belakang"),
    ("Only used when the role has back-office access; the employee signs in with their email. At least 8 characters.", "Hanya digunakan apabila peranan mempunyai akses pejabat belakang; pekerja log masuk dengan e-mel mereka. Sekurang-kurangnya 8 aksara."),
    ("Leave blank to keep the current password.", "Biarkan kosong untuk mengekalkan kata laluan semasa."),
    ("This employee has a password set.", "Pekerja ini telah menetapkan kata laluan."),
    ("No password is set yet.", "Belum ada kata laluan ditetapkan."),
    ("Leave blank if this employee won't sign in to the back office.", "Biarkan kosong jika pekerja ini tidak akan log masuk ke pejabat belakang."),
    ("Add employee", "Tambah pekerja"),
    ("The owner can't be deleted or deactivated.", "Pemilik tidak boleh dipadam atau dinyahaktifkan."),
    ("You can't deactivate or delete your own account while signed in with it.", "Anda tidak boleh menyahaktifkan atau memadam akaun anda sendiri semasa sedang log masuk dengannya."),
    ("Deactivate", "Nyahaktifkan"),
    ("Deactivate this employee? They won't be able to sign in or use the POS.", "Nyahaktifkan pekerja ini? Mereka tidak akan dapat log masuk atau menggunakan POS."),
    ("Reactivate", "Aktifkan semula"),
    ("Delete this employee? If they have sales or timecards they will be deactivated instead.", "Padam pekerja ini? Jika mereka mempunyai jualan atau kad masa, mereka akan dinyahaktifkan sebagai ganti."),
    ("Edit employee: {}", "Sunting pekerja: {}"),
    ("Enter the employee's name.", "Masukkan nama pekerja."),
    ("Pick a role.", "Pilih peranan."),
    ("The owner role belongs to the account owner and can't be given to other employees.", "Peranan pemilik milik pemilik akaun dan tidak boleh diberikan kepada pekerja lain."),
    ("Enter a valid email address, or leave the email blank.", "Masukkan alamat e-mel yang sah, atau biarkan e-mel kosong."),
    ("The POS PIN must be 4 to 6 digits.", "PIN POS mestilah 4 hingga 6 digit."),
    ("Enter a 4 to 6 digit PIN: the {} role can use the POS, and the PIN is how the employee signs in there.", "Masukkan PIN 4 hingga 6 digit: peranan {} boleh menggunakan POS, dan PIN ialah cara pekerja log masuk di sana."),
    ("Another active employee already uses this PIN. Pick a different one.", "Pekerja aktif lain sudah menggunakan PIN ini. Pilih PIN yang berbeza."),
    ("Tick at least one store, or give the employee access to all stores.", "Tandakan sekurang-kurangnya satu kedai, atau beri pekerja akses ke semua kedai."),
    ("The {} role has no back-office access, so a password isn't used. Leave the password blank or pick a role with back-office access.", "Peranan {} tiada akses pejabat belakang, jadi kata laluan tidak digunakan. Biarkan kata laluan kosong atau pilih peranan yang mempunyai akses pejabat belakang."),
    ("Enter an email: it's what this employee uses to sign in to the back office.", "Masukkan e-mel: ia digunakan oleh pekerja ini untuk log masuk ke pejabat belakang."),
    ("This email is already used to sign in to a Sini Mart back office. Use a different email, or leave the password blank so the employee doesn't sign in.", "E-mel ini sudah digunakan untuk log masuk ke pejabat belakang Sini Mart. Gunakan e-mel lain, atau biarkan kata laluan kosong supaya pekerja tidak log masuk."),
    ("Another active employee uses PIN {}. Give {} a different PIN first, then reactivate them.", "Pekerja aktif lain menggunakan PIN {}. Berikan {} PIN yang berbeza dahulu, kemudian aktifkan semula mereka."),
    ("Role added.", "Peranan telah ditambah."),
    ("Role deleted.", "Peranan telah dipadam."),
    ("Roles decide what employees can do on the POS and in the back office.", "Peranan menentukan apa yang boleh dilakukan pekerja pada POS dan di pejabat belakang."),
    ("+ Add role", "+ Tambah peranan"),
    ("Access", "Akses"),
    ("Permissions", "Kebenaran"),
    ("Employees", "Pekerja"),
    ("Full access", "Akses penuh"),
    ("{} of {}", "{} daripada {}"),
    ("Access rights", "Hak akses"),
    ("The owner role always has full access to the POS and the back office. It can't be changed or deleted.", "Peranan pemilik sentiasa mempunyai akses penuh ke POS dan pejabat belakang. Ia tidak boleh diubah atau dipadam."),
    ("Role name", "Nama peranan"),
    ("Can use the POS", "Boleh menggunakan POS"),
    ("Sections this role can open in the back office (needs back-office access).", "Bahagian yang boleh dibuka oleh peranan ini di pejabat belakang (memerlukan akses pejabat belakang)."),
    ("What this role can do on the POS (needs POS access).", "Apa yang boleh dilakukan oleh peranan ini pada POS (memerlukan akses POS)."),
    ("Add role", "Tambah peranan"),
    ("{} employee(s) have this role, so it can't be deleted. Give them another role first.", "{} pekerja mempunyai peranan ini, jadi ia tidak boleh dipadam. Beri mereka peranan lain dahulu."),
    ("Delete role", "Padam peranan"),
    ("Delete this role?", "Padam peranan ini?"),
    ("Role: {}", "Peranan: {}"),
    ("Edit role: {}", "Sunting peranan: {}"),
    ("Enter a role name.", "Masukkan nama peranan."),
    ("A role with this name already exists.", "Peranan dengan nama ini sudah wujud."),
    ("Give the role POS access, back-office access, or both.", "Berikan peranan akses POS, akses pejabat belakang, atau kedua-duanya."),
    ("The owner role can't be changed.", "Peranan pemilik tidak boleh diubah."),
    ("The owner role can't be deleted.", "Peranan pemilik tidak boleh dipadam."),
    ("{} employee(s) have the {} role (active or inactive). Give them another role before deleting it.", "{} pekerja mempunyai peranan {} (aktif atau tidak aktif). Beri mereka peranan lain sebelum memadamnya."),
    ("Timecard added.", "Kad masa telah ditambah."),
    ("Timecard saved.", "Kad masa telah disimpan."),
    ("Timecard deleted.", "Kad masa telah dipadam."),
    ("Times are in the business's time zone (UTC{}).", "Masa mengikut zon waktu perniagaan (UTC{})."),
    ("+ Add timecard", "+ Tambah kad masa"),
    ("No timecards in this period.", "Tiada kad masa dalam tempoh ini."),
    ("Clock in", "Masuk kerja"),
    ("Clock out", "Keluar kerja"),
    ("Hours", "Jam"),
    ("Still clocked in", "Masih bekerja"),
    ("Timecards", "Kad masa"),
    ("Pick an employee", "Pilih pekerja"),
    ("Leave blank if the employee is still clocked in.", "Biarkan kosong jika pekerja masih bekerja."),
    ("Add timecard", "Tambah kad masa"),
    ("Delete timecard", "Padam kad masa"),
    ("Delete this timecard?", "Padam kad masa ini?"),
    ("Edit timecard", "Sunting kad masa"),
    ("Pick an employee.", "Pilih pekerja."),
    ("Pick a store.", "Pilih kedai."),
    ("Enter the clock-in date and time.", "Masukkan tarikh dan masa masuk kerja."),
    ("The clock-out date and time isn't valid.", "Tarikh dan masa keluar kerja tidak sah."),
    ("Clock out must be after clock in.", "Masa keluar kerja mesti selepas masa masuk kerja."),
    ("still clocked in", "masih bekerja"),
    ("This overlaps another timecard for {} ({} to {}). Timecards of the same employee can't overlap.", "Ini bertindih dengan kad masa lain bagi {} ({} hingga {}). Kad masa pekerja yang sama tidak boleh bertindih."),
    ("Timecards that clocked in during the period.", "Kad masa yang bermula dalam tempoh ini."),
    ("{} still clocked in (not counted in hours).", "{} masih bekerja (tidak dikira dalam jam)."),
    ("Total hours (h:mm)", "Jumlah jam (j:mm)"),
    ("Total hours worked", "Jumlah jam bekerja"),
    ("View sales reports", "Lihat laporan jualan"),
    ("Cancel receipts", "Batalkan resit"),
    ("Manage items, categories, modifiers and discounts", "Urus item, kategori, pengubah suai dan diskaun"),
    ("Manage inventory (orders, transfers, adjustments, counts)", "Urus inventori (pesanan, pemindahan, pelarasan, kiraan)"),
    ("Manage employees, roles and timecards", "Urus pekerja, peranan dan kad masa"),
    ("Manage customers", "Urus pelanggan"),
    ("Edit settings (stores, taxes, payment types...)", "Sunting tetapan (kedai, cukai, jenis pembayaran...)"),
    ("Manage API tokens and webhooks", "Urus token API dan webhook"),
    ("POS: apply discounts", "POS: guna diskaun"),
    ("POS: issue refunds", "POS: keluarkan bayaran balik"),
    ("POS: open and close shifts, pay in and pay out", "POS: buka dan tutup syif, bayar masuk dan bayar keluar"),
    ("POS: view all receipts", "POS: lihat semua resit"),
];
