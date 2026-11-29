//! LHDN MyInvois e-invoicing: the e-invoice document (UBL 2.1 JSON, version 1.1), its digital signature,
//! the MyInvois API client, the monthly consolidation plan, individual e-invoices requested by buyers, and the
//! request links printed on receipts. Rules, sources and open questions: docs/EINVOICE.md.
//!
//! Credentials never touch the database: `MYINVOIS_CLIENT_ID`, `MYINVOIS_CLIENT_SECRET`, `MYINVOIS_CERT_PATH`
//! (+ `MYINVOIS_CERT_PASSWORD` for a .p12), `PUBLIC_URL`, and the optional `MYINVOIS_API_BASE`,
//! `MYINVOIS_IDENTITY_BASE` and `MYINVOIS_PORTAL_BASE` overrides. Nothing here logs or displays a secret.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write as _,
    sync::{Mutex, OnceLock},
};

use anyhow::anyhow;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

use crate::{
    i18n::{t, tf},
    money, timeutil,
};

// ---------- code lists and limits ----------

/// General TIN for "General Public" (consolidated buyer, or an individual who gives only an ID number).
pub const GENERAL_PUBLIC_TIN: &str = "EI00000000010";
/// General TIN for a foreign buyer who gives only a passport number.
pub const FOREIGN_BUYER_TIN: &str = "EI00000000020";
pub const TYPE_INVOICE: &str = "01";
pub const TYPE_REFUND_NOTE: &str = "04";
/// Classification "Consolidated e-Invoice".
pub const CLASS_CONSOLIDATED: &str = "004";
/// Classification "Others" (retail goods on an individual e-invoice).
pub const CLASS_OTHERS: &str = "022";
/// A single sale above RM10,000.00 can't be consolidated (Specific Guideline 3.7, from 1 January 2026)
/// unless the interim relaxation period applies.
pub const CONSOLIDATION_LIMIT: i64 = 1_000_000;
/// Lines per consolidated e-invoice, keeping each document well under the 300 KB limit.
pub const LINES_PER_DOCUMENT: usize = 250;
/// A validated e-invoice can be cancelled for 72 hours.
pub const CANCEL_WINDOW_SECS: i64 = 72 * 3600;
const CURRENCY: &str = "MYR";

const SANDBOX_API: &str = "https://preprod-api.myinvois.hasil.gov.my";
const SANDBOX_PORTAL: &str = "https://preprod.myinvois.hasil.gov.my";
const PROD_API: &str = "https://api.myinvois.hasil.gov.my";
const PROD_PORTAL: &str = "https://myinvois.hasil.gov.my";

const NS_INVOICE: &str = "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2";
const NS_CAC: &str = "urn:oasis:names:specification:ubl:schema:xsd:CommonAggregateComponents-2";
const NS_CBC: &str = "urn:oasis:names:specification:ubl:schema:xsd:CommonBasicComponents-2";
const XADES_URI: &str = "urn:oasis:names:specification:ubl:dsig:enveloped:xades";
const SIG_ID: &str = "urn:oasis:names:specification:ubl:signature:Invoice";
const SIG_INFO_ID: &str = "urn:oasis:names:specification:ubl:signature:1";
const SHA256_URI: &str = "http://www.w3.org/2001/04/xmlenc#sha256";
const RSA_SHA256_URI: &str = "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256";
const SIGNED_PROPS_TYPE: &str = "http://uri.etsi.org/01903/v1.3.2#SignedProperties";

/// LHDN state codes.
pub const STATES: &[(&str, &str)] = &[
    ("01", "Johor"),
    ("02", "Kedah"),
    ("03", "Kelantan"),
    ("04", "Melaka"),
    ("05", "Negeri Sembilan"),
    ("06", "Pahang"),
    ("07", "Pulau Pinang"),
    ("08", "Perak"),
    ("09", "Perlis"),
    ("10", "Selangor"),
    ("11", "Terengganu"),
    ("12", "Sabah"),
    ("13", "Sarawak"),
    ("14", "Wilayah Persekutuan Kuala Lumpur"),
    ("15", "Wilayah Persekutuan Labuan"),
    ("16", "Wilayah Persekutuan Putrajaya"),
    ("17", "Not Applicable"),
];

/// Registration / identification number types (schemeID).
pub const ID_TYPES: &[(&str, &str)] = &[
    ("BRN", "Business registration number (BRN)"),
    ("NRIC", "MyKad / MyPR / MyKAS number"),
    ("PASSPORT", "Passport number"),
    ("ARMY", "MyTentera number"),
];

/// LHDN tax types a Sini Mart tax can be reported as (06 "Not Applicable" is used for untaxed lines).
pub const TAX_TYPES: &[(&str, &str)] = &[
    ("01", "Sales tax"),
    ("02", "Service tax"),
    ("03", "Tourism tax"),
    ("04", "High-value goods tax"),
    ("05", "Sales tax on low value goods"),
];

pub fn state_name(code: &str) -> &'static str {
    STATES.iter().find(|(c, _)| *c == code).map(|(_, n)| *n).unwrap_or("")
}

// ---------- business-rule refusals ----------

/// A refusal the user should see (as opposed to an internal error).
#[derive(Debug)]
pub struct Refused(pub String);
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Refused {}

fn refuse<T>(msg: impl Into<String>) -> anyhow::Result<T> {
    Err(anyhow::Error::new(Refused(msg.into())))
}

/// If `e` is a refusal, its message.
pub fn refusal(e: &anyhow::Error) -> Option<String> {
    e.downcast_ref::<Refused>().map(|r| r.0.clone())
}

// ---------- environment ----------

fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// Base URL for links in receipt QR codes (`PUBLIC_URL`), without a trailing slash.
pub fn public_url() -> Option<String> {
    env_var("PUBLIC_URL").map(|u| u.trim_end_matches('/').to_string()).filter(|u| !u.is_empty())
}

/// MyInvois connection settings from the environment. Secrets are private fields with no accessor
/// other than the API calls themselves, and the type has no Debug output.
pub struct EnvConfig {
    pub client_id_set: bool,
    client_id: Option<String>,
    client_secret: Option<String>,
    pub cert_path: Option<String>,
    cert_password: Option<String>,
    pub public_url: Option<String>,
    pub api_base: String,
    pub identity_base: String,
    pub portal_base: String,
    pub api_overridden: bool,
    pub identity_overridden: bool,
}

impl EnvConfig {
    pub fn from_env(environment: &str) -> EnvConfig {
        let prod = environment == "production";
        let (api, portal) = if prod { (PROD_API, PROD_PORTAL) } else { (SANDBOX_API, SANDBOX_PORTAL) };
        let api_o = env_var("MYINVOIS_API_BASE");
        let id_o = env_var("MYINVOIS_IDENTITY_BASE");
        let client_id = env_var("MYINVOIS_CLIENT_ID");
        EnvConfig {
            client_id_set: client_id.is_some(),
            client_id,
            client_secret: env_var("MYINVOIS_CLIENT_SECRET"),
            cert_path: env_var("MYINVOIS_CERT_PATH"),
            cert_password: env_var("MYINVOIS_CERT_PASSWORD"),
            public_url: public_url(),
            api_overridden: api_o.is_some(),
            identity_overridden: id_o.is_some(),
            api_base: api_o.unwrap_or_else(|| api.into()).trim_end_matches('/').to_string(),
            identity_base: id_o.unwrap_or_else(|| api.into()).trim_end_matches('/').to_string(),
            portal_base: env_var("MYINVOIS_PORTAL_BASE").unwrap_or_else(|| portal.into()).trim_end_matches('/').to_string(),
        }
    }
    pub fn secret_set(&self) -> bool {
        self.client_secret.is_some()
    }
    pub fn password_set(&self) -> bool {
        self.cert_password.is_some()
    }
    pub fn credentials_set(&self) -> bool {
        self.client_id.is_some() && self.client_secret.is_some()
    }
    /// The MyInvois portal page that validates a document (also the content of its QR code).
    pub fn validation_link(&self, uuid: &str, long_id: &str) -> String {
        format!("{}/{}/share/{}", self.portal_base, uuid, long_id)
    }
}

// ---------- ordered JSON ----------

/// A JSON value that keeps object keys in insertion order and numbers exactly as written, so the minified
/// text that is hashed and signed is byte for byte the text that is submitted.
#[derive(Debug, Clone, PartialEq)]
pub enum J {
    S(String),
    N(String),
    B(bool),
    A(Vec<J>),
    O(Vec<(String, J)>),
}

impl J {
    /// Minified JSON: no whitespace, keys in order, non-ASCII text left as UTF-8.
    pub fn to_min(&self) -> String {
        let mut out = String::with_capacity(4096);
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            J::S(s) => write_json_str(out, s),
            J::N(n) => out.push_str(n),
            J::B(b) => out.push_str(if *b { "true" } else { "false" }),
            J::A(items) => {
                out.push('[');
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    v.write(out);
                }
                out.push(']');
            }
            J::O(pairs) => {
                out.push('{');
                for (i, (k, v)) in pairs.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_str(out, k);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }

    fn push(&mut self, key: &str, value: J) {
        if let J::O(pairs) = self {
            pairs.push((key.to_string(), value));
        }
    }

    fn invoice_mut(&mut self) -> Option<&mut J> {
        let J::O(pairs) = self else { return None };
        let (_, inv) = pairs.iter_mut().find(|(k, _)| k == "Invoice")?;
        let J::A(items) = inv else { return None };
        items.get_mut(0)
    }

    /// Follows a dotted path of keys and array indexes, e.g. "Invoice.0.ID.0._".
    #[cfg(test)]
    pub fn at(&self, path: &str) -> Option<&J> {
        let mut cur = self;
        for part in path.split('.') {
            cur = match cur {
                J::O(pairs) => &pairs.iter().find(|(k, _)| k == part)?.1,
                J::A(items) => items.get(part.parse::<usize>().ok()?)?,
                _ => return None,
            };
        }
        Some(cur)
    }

    #[cfg(test)]
    pub fn text(&self) -> Option<&str> {
        match self {
            J::S(s) | J::N(s) => Some(s),
            _ => None,
        }
    }
}

fn write_json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Indents minified JSON for reading (does not reorder anything).
pub fn pretty(min: &str) -> String {
    let mut out = String::with_capacity(min.len() * 2);
    let (mut depth, mut in_str, mut esc) = (0usize, false, false);
    let nl = |out: &mut String, depth: usize| {
        out.push('\n');
        for _ in 0..depth {
            out.push_str("  ");
        }
    };
    for c in min.chars() {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            '{' | '[' => {
                out.push(c);
                depth += 1;
                nl(&mut out, depth);
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                nl(&mut out, depth);
                out.push(c);
            }
            ',' => {
                out.push(c);
                nl(&mut out, depth);
            }
            ':' => out.push_str(": "),
            c if c.is_whitespace() => {}
            c => out.push(c),
        }
    }
    out
}

fn s(v: impl Into<String>) -> J {
    J::S(v.into())
}
fn arr(items: Vec<J>) -> J {
    J::A(items)
}
fn obj(pairs: Vec<(&str, J)>) -> J {
    J::O(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}
/// `[{"_": "value"}]`, the UBL JSON form of a basic value.
fn val(v: impl Into<String>) -> J {
    arr(vec![obj(vec![("_", s(v))])])
}
/// `[{"_": "value", "attr": "x"}]`
fn val_attrs(v: impl Into<String>, attrs: &[(&str, &str)]) -> J {
    let mut pairs = vec![("_".to_string(), s(v))];
    pairs.extend(attrs.iter().map(|(k, v)| (k.to_string(), s(*v))));
    arr(vec![J::O(pairs)])
}
fn num_val(n: String) -> J {
    arr(vec![obj(vec![("_", J::N(n))])])
}
/// `[{"_": 12.5, "currencyID": "MYR"}]`
fn amt(minor: i64) -> J {
    arr(vec![obj(vec![("_", J::N(dec(minor))), ("currencyID", s(CURRENCY))])])
}

/// Minor units (sen) as a JSON number in its shortest form: 1250 → 12.5, 1200 → 12, 5 → 0.05.
pub fn dec(minor: i64) -> String {
    let a = minor.unsigned_abs();
    let (i, f) = (a / 100, a % 100);
    let mut out = if f == 0 {
        i.to_string()
    } else if f % 10 == 0 {
        format!("{i}.{}", f / 10)
    } else {
        format!("{i}.{f:02}")
    };
    if minor < 0 {
        out.insert(0, '-');
    }
    out
}

fn trimmed_num(v: f64, places: usize) -> String {
    let s = format!("{v:.places$}");
    let s = if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s };
    if s == "-0" || s.is_empty() {
        "0".into()
    } else {
        s
    }
}

pub fn qty_num(q: f64) -> String {
    trimmed_num(q, 5)
}

pub fn rate_num(r: f64) -> String {
    trimmed_num(r, 2)
}

fn sha256(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------- document model ----------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Address {
    pub lines: Vec<String>,
    pub postcode: String,
    pub city: String,
    /// LHDN state code
    pub state: String,
    /// ISO 3166-1 alpha-3
    pub country: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Party {
    pub name: String,
    pub tin: String,
    /// BRN | NRIC | PASSPORT | ARMY
    pub id_type: String,
    pub id_number: String,
    pub sst: String,
    #[serde(default)]
    pub ttx: String,
    pub email: String,
    pub phone: String,
    pub address: Address,
    #[serde(default)]
    pub msic: String,
    #[serde(default)]
    pub activity: String,
}

impl Party {
    /// The buyer of a consolidated e-invoice (Specific Guideline, Appendix 2).
    pub fn general_public() -> Party {
        Party {
            name: "General Public".into(),
            tin: GENERAL_PUBLIC_TIN.into(),
            id_type: "BRN".into(),
            id_number: "NA".into(),
            sst: "NA".into(),
            ttx: String::new(),
            email: String::new(),
            phone: "NA".into(),
            address: Address {
                lines: vec!["NA".into()],
                postcode: String::new(),
                city: "NA".into(),
                state: "17".into(),
                country: "MYS".into(),
            },
            msic: String::new(),
            activity: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LineTax {
    /// 01..05, or 06 (not applicable)
    pub tax_type: String,
    pub rate: f64,
    pub taxable: i64,
    pub amount: i64,
}

/// One invoice line. Amounts are minor units and exclude tax.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Line {
    pub description: String,
    pub quantity: f64,
    /// UN/ECE rec 20 unit ("C62" one, "KGM" kilogram); empty = not stated
    pub unit_code: String,
    pub unit_price: i64,
    /// quantity x price, before discount
    pub subtotal: i64,
    pub discount: i64,
    /// subtotal - discount
    pub excl: i64,
    pub taxes: Vec<LineTax>,
    /// receipts summarised by this line (consolidated e-invoices)
    #[serde(default)]
    pub receipts: i64,
    /// cash rounding of those receipts (not a UBL line field; summed into the document's rounding)
    #[serde(default)]
    pub rounding: i64,
}

impl Line {
    pub fn tax(&self) -> i64 {
        self.taxes.iter().map(|t| t.amount).sum()
    }
    fn taxes_or_default(&self) -> Vec<LineTax> {
        if self.taxes.is_empty() {
            vec![LineTax { tax_type: "06".into(), rate: 0.0, taxable: self.excl, amount: 0 }]
        } else {
            self.taxes.clone()
        }
    }
}

/// An earlier e-invoice that a refund note adjusts (`UUID` "NA" when the sale predates e-invoicing).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct DocRef {
    pub number: String,
    pub uuid: String,
}

/// What a document says, independent of when it is issued and signed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DocModel {
    /// 01 invoice | 04 refund note
    pub type_code: String,
    /// 004 consolidated | 022 others
    pub classification: String,
    /// billing period (consolidated): first and last day, "YYYY-MM-DD"
    pub period: Option<(String, String)>,
    pub buyer: Party,
    pub lines: Vec<Line>,
    /// cash rounding (signed)
    pub rounding: i64,
    pub refs: Vec<DocRef>,
    /// LHDN payment mode code
    pub payment_mode: Option<String>,
}

impl DocModel {
    pub fn excl(&self) -> i64 {
        self.lines.iter().map(|l| l.excl).sum()
    }
    pub fn tax(&self) -> i64 {
        self.lines.iter().map(|l| l.tax()).sum()
    }
    pub fn incl(&self) -> i64 {
        self.excl() + self.tax()
    }
    pub fn payable(&self) -> i64 {
        self.incl() + self.rounding
    }
    /// tax type -> (taxable, tax)
    pub fn tax_by_type(&self) -> BTreeMap<String, (i64, i64)> {
        let mut m: BTreeMap<String, (i64, i64)> = BTreeMap::new();
        for l in &self.lines {
            for t in l.taxes_or_default() {
                let e = m.entry(t.tax_type.clone()).or_default();
                e.0 += t.taxable;
                e.1 += t.amount;
            }
        }
        m
    }
}

/// Excluding-tax amount and taxes of one receipt or a group of receipts.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Amounts {
    pub excl: i64,
    /// (tax type, rate in hundredths of a percent) -> (rate, taxable, tax)
    pub taxes: BTreeMap<(String, i64), (f64, i64, i64)>,
}

fn rate_key(rate: f64) -> i64 {
    (rate * 100.0).round() as i64
}

impl Amounts {
    pub fn tax(&self) -> i64 {
        self.taxes.values().map(|v| v.2).sum()
    }
    pub fn total(&self) -> i64 {
        self.excl + self.tax()
    }
    fn add_tax(&mut self, tax_type: &str, rate: f64, taxable: i64, amount: i64) {
        let e = self.taxes.entry((tax_type.to_string(), rate_key(rate))).or_insert((rate, 0, 0));
        e.1 += taxable;
        e.2 += amount;
    }
    pub fn add(&mut self, o: &Amounts) {
        self.excl += o.excl;
        for ((ty, _), (rate, taxable, amount)) in &o.taxes {
            self.add_tax(ty, *rate, *taxable, *amount);
        }
    }
    pub fn sub(&mut self, o: &Amounts) {
        self.excl -= o.excl;
        for ((ty, _), (rate, taxable, amount)) in &o.taxes {
            self.add_tax(ty, *rate, -taxable, -amount);
        }
        self.taxes.retain(|_, v| v.1 != 0 || v.2 != 0);
    }
    pub fn line_taxes(&self) -> Vec<LineTax> {
        let v: Vec<LineTax> = self
            .taxes
            .iter()
            .filter(|(_, v)| v.1 != 0 || v.2 != 0)
            .map(|((ty, _), (rate, taxable, amount))| LineTax { tax_type: ty.clone(), rate: *rate, taxable: *taxable, amount: *amount })
            .collect();
        if v.is_empty() {
            vec![LineTax { tax_type: "06".into(), rate: 0.0, taxable: self.excl, amount: 0 }]
        } else {
            v
        }
    }
}

// ---------- UBL JSON ----------

fn tax_category(tax_type: &str) -> J {
    arr(vec![obj(vec![
        ("ID", val(tax_type)),
        ("TaxScheme", arr(vec![obj(vec![("ID", val_attrs("OTH", &[("schemeID", "UN/ECE 5153"), ("schemeAgencyID", "6")]))])])),
    ])])
}

fn address_json(a: &Address) -> J {
    let mut f = vec![("CityName", val(&a.city))];
    if !a.postcode.is_empty() {
        f.push(("PostalZone", val(&a.postcode)));
    }
    f.push(("CountrySubentityCode", val(&a.state)));
    let mut lines: Vec<J> = a.lines.iter().filter(|l| !l.is_empty()).map(|l| obj(vec![("Line", val(l))])).collect();
    if lines.is_empty() {
        lines.push(obj(vec![("Line", val("NA"))]));
    }
    f.push(("AddressLine", arr(lines)));
    f.push((
        "Country",
        arr(vec![obj(vec![("IdentificationCode", val_attrs(&a.country, &[("listID", "ISO3166-1"), ("listAgencyID", "6")]))])]),
    ));
    arr(vec![obj(f)])
}

fn or_na(v: &str) -> &str {
    if v.trim().is_empty() {
        "NA"
    } else {
        v
    }
}

fn party_json(p: &Party, supplier: bool) -> J {
    let id = |v: &str, scheme: &str| obj(vec![("ID", val_attrs(v, &[("schemeID", scheme)]))]);
    let mut f = Vec::new();
    if supplier {
        f.push(("IndustryClassificationCode", val_attrs(&p.msic, &[("name", &p.activity)])));
    }
    let mut ids = vec![id(&p.tin, "TIN"), id(or_na(&p.id_number), &p.id_type), id(or_na(&p.sst), "SST")];
    if supplier {
        ids.push(id(or_na(&p.ttx), "TTX"));
    }
    f.push(("PartyIdentification", arr(ids)));
    f.push(("PostalAddress", address_json(&p.address)));
    f.push(("PartyLegalEntity", arr(vec![obj(vec![("RegistrationName", val(&p.name))])])));
    let mut contact = vec![("Telephone", val(or_na(&p.phone)))];
    if !p.email.is_empty() {
        contact.push(("ElectronicMail", val(&p.email)));
    }
    f.push(("Contact", arr(vec![obj(contact)])));
    arr(vec![obj(vec![("Party", arr(vec![obj(f)]))])])
}

fn line_json(n: usize, l: &Line, classification: &str) -> J {
    let mut q = vec![("_", J::N(qty_num(l.quantity)))];
    if !l.unit_code.is_empty() {
        q.push(("unitCode", s(&l.unit_code)));
    }
    let mut f = vec![("ID", val(n.to_string())), ("InvoicedQuantity", arr(vec![obj(q)])), ("LineExtensionAmount", amt(l.excl))];
    if l.discount != 0 {
        f.push((
            "AllowanceCharge",
            arr(vec![obj(vec![
                ("ChargeIndicator", arr(vec![obj(vec![("_", J::B(false))])])),
                ("AllowanceChargeReason", val("Discount")),
                ("Amount", amt(l.discount)),
            ])]),
        ));
    }
    let subtotals: Vec<J> = l
        .taxes_or_default()
        .iter()
        .map(|t| {
            obj(vec![
                ("TaxableAmount", amt(t.taxable)),
                ("TaxAmount", amt(t.amount)),
                ("Percent", num_val(rate_num(t.rate))),
                ("TaxCategory", tax_category(&t.tax_type)),
            ])
        })
        .collect();
    f.push(("TaxTotal", arr(vec![obj(vec![("TaxAmount", amt(l.tax())), ("TaxSubtotal", arr(subtotals))])])));
    f.push((
        "Item",
        arr(vec![obj(vec![
            ("CommodityClassification", arr(vec![obj(vec![("ItemClassificationCode", val_attrs(classification, &[("listID", "CLASS")]))])])),
            ("Description", val(&l.description)),
        ])]),
    ));
    f.push(("Price", arr(vec![obj(vec![("PriceAmount", amt(l.unit_price))])])));
    f.push(("ItemPriceExtension", arr(vec![obj(vec![("Amount", amt(l.subtotal))])])));
    obj(f)
}

/// The unsigned e-invoice document. `version` is "1.1" (signed) or "1.0" (no signature validation).
pub fn build_invoice(m: &DocModel, number: &str, supplier: &Party, issued: DateTime<Utc>, version: &str) -> J {
    let mut inv = vec![
        ("ID", val(number)),
        ("IssueDate", val(issued.format("%Y-%m-%d").to_string())),
        ("IssueTime", val(issued.format("%H:%M:%SZ").to_string())),
        ("InvoiceTypeCode", val_attrs(&m.type_code, &[("listVersionID", version)])),
        ("DocumentCurrencyCode", val(CURRENCY)),
        ("TaxCurrencyCode", val(CURRENCY)),
    ];
    if let Some((from, to)) = &m.period {
        inv.push(("InvoicePeriod", arr(vec![obj(vec![("StartDate", val(from)), ("EndDate", val(to)), ("Description", val("Monthly"))])])));
    }
    if !m.refs.is_empty() {
        let refs = m
            .refs
            .iter()
            .map(|r| obj(vec![("InvoiceDocumentReference", arr(vec![obj(vec![("ID", val(&r.number)), ("UUID", val(&r.uuid))])]))]))
            .collect();
        inv.push(("BillingReference", arr(refs)));
    }
    inv.push(("AccountingSupplierParty", party_json(supplier, true)));
    inv.push(("AccountingCustomerParty", party_json(&m.buyer, false)));
    if let Some(pm) = &m.payment_mode {
        inv.push(("PaymentMeans", arr(vec![obj(vec![("PaymentMeansCode", val(pm))])])));
    }
    let subtotals = m
        .tax_by_type()
        .iter()
        .map(|(ty, (taxable, amount))| {
            obj(vec![("TaxableAmount", amt(*taxable)), ("TaxAmount", amt(*amount)), ("TaxCategory", tax_category(ty))])
        })
        .collect();
    inv.push(("TaxTotal", arr(vec![obj(vec![("TaxAmount", amt(m.tax())), ("TaxSubtotal", arr(subtotals))])])));
    let mut totals = vec![
        ("LineExtensionAmount", amt(m.excl())),
        ("TaxExclusiveAmount", amt(m.excl())),
        ("TaxInclusiveAmount", amt(m.incl())),
    ];
    if m.rounding != 0 {
        totals.push(("PayableRoundingAmount", amt(m.rounding)));
    }
    totals.push(("PayableAmount", amt(m.payable())));
    inv.push(("LegalMonetaryTotal", arr(vec![obj(totals)])));
    inv.push(("InvoiceLine", arr(m.lines.iter().enumerate().map(|(i, l)| line_json(i + 1, l, &m.classification)).collect())));
    obj(vec![("_D", s(NS_INVOICE)), ("_A", s(NS_CAC)), ("_B", s(NS_CBC)), ("Invoice", arr(vec![obj(inv)]))])
}

// ---------- signature (e-invoice v1.1) ----------

/// The signing certificate and its private key, loaded from `MYINVOIS_CERT_PATH`.
pub struct Signer {
    key: rsa::PrivateKey,
    pub cert_der: Vec<u8>,
    pub subject: String,
    pub issuer: String,
    /// serial number in decimal
    pub serial: String,
    pub not_after: i64,
}

fn pem_block(text: &str, label: &str) -> Option<Vec<u8>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let a = text.find(&begin)? + begin.len();
    let b = a + text[a..].find(&end)?;
    let body: String = text[a..b].chars().filter(|c| !c.is_whitespace()).collect();
    B64.decode(body).ok()
}

/// Distinguished name in the order and style the MyInvois samples use ("CN=..., OU=..., O=..., C=MY").
fn dn_string(name: &x509_parser::x509::X509Name<'_>) -> String {
    let mut parts: Vec<String> = Vec::new();
    for rdn in name.iter_rdn() {
        let attrs: Vec<String> = rdn
            .iter()
            .map(|a| {
                let oid = a.attr_type().to_id_string();
                let label = match oid.as_str() {
                    "2.5.4.3" => "CN".to_string(),
                    "2.5.4.6" => "C".into(),
                    "2.5.4.7" => "L".into(),
                    "2.5.4.8" => "S".into(),
                    "2.5.4.9" => "STREET".into(),
                    "2.5.4.10" => "O".into(),
                    "2.5.4.11" => "OU".into(),
                    "2.5.4.12" => "T".into(),
                    "2.5.4.4" => "SN".into(),
                    "2.5.4.42" => "G".into(),
                    "2.5.4.5" => "SERIALNUMBER".into(),
                    "1.2.840.113549.1.9.1" => "E".into(),
                    "0.9.2342.19200300.100.1.25" => "DC".into(),
                    other => format!("OID.{other}"),
                };
                let value = a.as_str().map(str::to_string).unwrap_or_else(|_| String::from_utf8_lossy(a.as_slice()).into_owned());
                let needs_quotes = value.contains([',', '+', '"', '\\', '<', '>', ';', '='])
                    || value.starts_with(' ')
                    || value.ends_with(' ');
                if needs_quotes {
                    format!("{label}=\"{}\"", value.replace('"', "\"\""))
                } else {
                    format!("{label}={value}")
                }
            })
            .collect();
        parts.push(attrs.join(" + "));
    }
    parts.reverse();
    parts.join(", ")
}

/// Big-endian unsigned bytes as a decimal string.
fn decimal_from_be(bytes: &[u8]) -> String {
    let mut digits: Vec<u8> = vec![0]; // little-endian base-10 digits
    for &b in bytes {
        let mut carry = b as u32;
        for d in digits.iter_mut() {
            let v = (*d as u32) * 256 + carry;
            *d = (v % 10) as u8;
            carry = v / 10;
        }
        while carry > 0 {
            digits.push((carry % 10) as u8);
            carry /= 10;
        }
    }
    while digits.len() > 1 && *digits.last().unwrap() == 0 {
        digits.pop();
    }
    digits.iter().rev().map(|d| (b'0' + d) as char).collect()
}

impl Signer {
    /// Loads the certificate named by `MYINVOIS_CERT_PATH`: a .p12/.pfx (with `MYINVOIS_CERT_PASSWORD`), or a PEM
    /// file holding the certificate and an unencrypted private key. `Ok(None)` when no path is set.
    pub fn load(cfg: &EnvConfig) -> anyhow::Result<Option<Signer>> {
        let Some(path) = &cfg.cert_path else { return Ok(None) };
        let data = std::fs::read(path).map_err(|e| anyhow!("{}", tf("Can't read the certificate file ({}).", &[&e.kind()])))?;
        let is_pem = data.windows(10).any(|w| w == b"-----BEGIN");
        let signer = if is_pem {
            Signer::from_pem(std::str::from_utf8(&data).map_err(|_| anyhow!("{}", t("The PEM file isn't text.")))?)?
        } else {
            Signer::from_p12(&data, cfg.cert_password.as_deref().unwrap_or(""))?
        };
        Ok(Some(signer))
    }

    pub fn from_p12(data: &[u8], password: &str) -> anyhow::Result<Signer> {
        use rsa::pkcs8::DecodePrivateKey;
        let ks = p12_keystore::KeyStore::from_pkcs12(data, password, p12_keystore::Pkcs12ImportPolicy::Relaxed)
            .map_err(|_| anyhow!("{}", t("Can't open the .p12 file (wrong password or unsupported format).")))?;
        let (_, chain) = ks.private_key_chain().ok_or_else(|| anyhow!("{}", t("The certificate file has no private key.")))?;
        let key = rsa::PrivateKey::from_pkcs8_der(chain.key().as_der()).map_err(|_| anyhow!("{}", t("The private key isn't an RSA key.")))?;
        let certs: Vec<Vec<u8>> = chain.certs().iter().map(|c| c.as_der().to_vec()).collect();
        Signer::from_parts(certs, key)
    }

    pub fn from_pem(text: &str) -> anyhow::Result<Signer> {
        use rsa::{pkcs1::DecodeRsaPrivateKey, pkcs8::DecodePrivateKey};
        if text.contains("-----BEGIN ENCRYPTED PRIVATE KEY-----") {
            return Err(anyhow!("{}", t("Encrypted PEM keys aren't supported. Use a .p12 file with MYINVOIS_CERT_PASSWORD.")));
        }
        let key = if let Some(der) = pem_block(text, "PRIVATE KEY") {
            rsa::PrivateKey::from_pkcs8_der(&der).map_err(|_| anyhow!("{}", t("The private key isn't an RSA key.")))?
        } else if let Some(der) = pem_block(text, "RSA PRIVATE KEY") {
            rsa::PrivateKey::from_pkcs1_der(&der).map_err(|_| anyhow!("{}", t("The private key isn't an RSA key.")))?
        } else {
            return Err(anyhow!("{}", t("The certificate file has no private key.")));
        };
        let mut certs = Vec::new();
        let mut rest = text;
        while let Some(i) = rest.find("-----BEGIN CERTIFICATE-----") {
            if let Some(der) = pem_block(&rest[i..], "CERTIFICATE") {
                certs.push(der);
            }
            rest = &rest[i + 27..];
        }
        Signer::from_parts(certs, key)
    }

    /// Picks the certificate that matches the private key.
    fn from_parts(certs: Vec<Vec<u8>>, key: rsa::PrivateKey) -> anyhow::Result<Signer> {
        use rsa::pkcs8::EncodePublicKey;
        let spki = key.to_public_key().to_public_key_der().map_err(|_| anyhow!("can't encode the public key"))?;
        for der in certs {
            let Ok((_, cert)) = x509_parser::parse_x509_certificate(&der) else { continue };
            if cert.public_key().raw != spki.as_bytes() {
                continue;
            }
            let subject = dn_string(cert.subject());
            let issuer = dn_string(cert.issuer());
            let serial = decimal_from_be(cert.raw_serial());
            let not_after = cert.validity().not_after.timestamp();
            return Ok(Signer { key, cert_der: der.clone(), subject, issuer, serial, not_after });
        }
        Err(anyhow!("{}", t("No certificate in the file matches the private key.")))
    }

    /// SHA-256 of the certificate (DER), base64.
    pub fn cert_digest(&self) -> String {
        B64.encode(sha256(&self.cert_der))
    }
}

/// DocDigest: SHA-256 of the minified document without UBLExtensions and Signature, base64.
pub fn doc_digest(minified: &str) -> String {
    B64.encode(sha256(minified.as_bytes()))
}

/// The XAdES SignedProperties object.
pub fn signed_properties(signing_time: &str, cert_digest: &str, issuer: &str, serial: &str) -> J {
    obj(vec![
        ("Id", s("id-xades-signed-props")),
        (
            "SignedSignatureProperties",
            arr(vec![obj(vec![
                ("SigningTime", val(signing_time)),
                (
                    "SigningCertificate",
                    arr(vec![obj(vec![(
                        "Cert",
                        arr(vec![obj(vec![
                            (
                                "CertDigest",
                                arr(vec![obj(vec![
                                    ("DigestMethod", val_attrs("", &[("Algorithm", SHA256_URI)])),
                                    ("DigestValue", val(cert_digest)),
                                ])]),
                            ),
                            (
                                "IssuerSerial",
                                arr(vec![obj(vec![("X509IssuerName", val(issuer)), ("X509SerialNumber", val(serial))])]),
                            ),
                        ])]),
                    )])]),
                ),
            ])]),
        ),
    ])
}

/// PropsDigest: SHA-256 of the minified `{"Target":"signature","SignedProperties":[...]}`, base64
/// (the form the SDK's worked example hashes).
pub fn props_digest(props: &J) -> String {
    let wrapper = obj(vec![("Target", s("signature")), ("SignedProperties", arr(vec![props.clone()]))]);
    B64.encode(sha256(wrapper.to_min().as_bytes()))
}

/// Adds the v1.1 signature (UBLExtensions + Signature) to an unsigned document.
pub fn sign_document(unsigned: &J, signer: &Signer, signing_time: &str) -> anyhow::Result<J> {
    let min = unsigned.to_min();
    let digest = doc_digest(&min);
    let sig = signer.key.pkcs1v15_sign::<rsa::sha2::Sha256>(min.as_bytes()).map_err(|_| anyhow!("signing failed"))?;
    let props = signed_properties(signing_time, &signer.cert_digest(), &signer.issuer, &signer.serial);
    let pdigest = props_digest(&props);
    let signature = obj(vec![
        ("Id", s("signature")),
        (
            "Object",
            arr(vec![obj(vec![(
                "QualifyingProperties",
                arr(vec![obj(vec![("Target", s("signature")), ("SignedProperties", arr(vec![props]))])]),
            )])]),
        ),
        (
            "KeyInfo",
            arr(vec![obj(vec![(
                "X509Data",
                arr(vec![obj(vec![
                    ("X509Certificate", val(B64.encode(&signer.cert_der))),
                    ("X509SubjectName", val(&signer.subject)),
                    (
                        "X509IssuerSerial",
                        arr(vec![obj(vec![("X509IssuerName", val(&signer.issuer)), ("X509SerialNumber", val(&signer.serial))])]),
                    ),
                ])]),
            )])]),
        ),
        ("SignatureValue", val(B64.encode(sig))),
        (
            "SignedInfo",
            arr(vec![obj(vec![
                ("SignatureMethod", val_attrs("", &[("Algorithm", RSA_SHA256_URI)])),
                (
                    "Reference",
                    arr(vec![
                        obj(vec![
                            ("Type", s(SIGNED_PROPS_TYPE)),
                            ("URI", s("#id-xades-signed-props")),
                            ("DigestMethod", val_attrs("", &[("Algorithm", SHA256_URI)])),
                            ("DigestValue", val(pdigest)),
                        ]),
                        obj(vec![
                            ("Type", s("")),
                            ("URI", s("")),
                            ("DigestMethod", val_attrs("", &[("Algorithm", SHA256_URI)])),
                            ("DigestValue", val(digest)),
                        ]),
                    ]),
                ),
            ])]),
        ),
    ]);
    let extensions = arr(vec![obj(vec![(
        "UBLExtension",
        arr(vec![obj(vec![
            ("ExtensionURI", val(XADES_URI)),
            (
                "ExtensionContent",
                arr(vec![obj(vec![(
                    "UBLDocumentSignatures",
                    arr(vec![obj(vec![(
                        "SignatureInformation",
                        arr(vec![obj(vec![
                            ("ID", val(SIG_INFO_ID)),
                            ("ReferencedSignatureID", val(SIG_ID)),
                            ("Signature", arr(vec![signature])),
                        ])]),
                    )])]),
                )])]),
            ),
        ])]),
    )])]);
    let mut signed = unsigned.clone();
    let inv = signed.invoice_mut().ok_or_else(|| anyhow!("not an invoice document"))?;
    inv.push("UBLExtensions", extensions);
    inv.push("Signature", arr(vec![obj(vec![("ID", val(SIG_ID)), ("SignatureMethod", val(XADES_URI))])]));
    Ok(signed)
}

// ---------- MyInvois API ----------

/// A failed API call, with a message safe to show (no secrets).
#[derive(Debug)]
pub struct ApiError {
    pub status: Option<u16>,
    pub message: String,
}
impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(s) => write!(f, "HTTP {s}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}
impl std::error::Error for ApiError {}

fn net_err(e: reqwest::Error) -> ApiError {
    let message = if e.is_timeout() {
        t("MyInvois didn't answer in time.")
    } else if e.is_connect() {
        t("Can't connect to MyInvois.")
    } else {
        t("The request to MyInvois failed.")
    };
    ApiError { status: None, message: message.into() }
}

fn form_enc(v: &str) -> String {
    let mut out = String::new();
    for b in v.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

fn collect_errors(v: &Value, out: &mut Vec<String>, depth: usize) {
    if depth > 8 {
        return;
    }
    match v {
        Value::Object(m) => {
            let text = |k: &str| m.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
            let mut bits: Vec<&str> = Vec::new();
            for k in ["errorCode", "code", "error", "message", "error_description"] {
                if let Some(v) = text(k) {
                    bits.push(v);
                }
            }
            if !bits.is_empty() {
                let mut line = bits.join(" - ");
                if let Some(p) = text("propertyPath").or(text("target")) {
                    let _ = write!(line, " ({p})");
                }
                out.push(line);
            }
            for k in ["error", "details", "innerError", "validationResults", "validationSteps"] {
                if let Some(c) = m.get(k) {
                    if c.is_object() || c.is_array() {
                        collect_errors(c, out, depth + 1);
                    }
                }
            }
        }
        Value::Array(items) => {
            for x in items.iter().take(30) {
                collect_errors(x, out, depth + 1);
            }
        }
        _ => {}
    }
}

/// Readable text from a MyInvois error body (OAuth errors, the standard error structure, validation steps).
pub fn error_text(body: &str) -> String {
    let mut parts = Vec::new();
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        collect_errors(&v, &mut parts, 0);
    }
    let mut seen = HashSet::new();
    parts.retain(|p| seen.insert(p.clone()));
    let text = if parts.is_empty() { body.chars().filter(|c| !c.is_control()).collect::<String>() } else { parts.join("; ") };
    let text = text.trim();
    if text.is_empty() {
        return "no details".into();
    }
    text.chars().take(1000).collect()
}

static TOKENS: OnceLock<Mutex<HashMap<String, (String, i64)>>> = OnceLock::new();

fn token_key(cfg: &EnvConfig) -> String {
    format!("{}|{}", cfg.identity_base, hex(&sha256(cfg.client_id.as_deref().unwrap_or("").as_bytes())))
}

/// Requests a new access token (OAuth client credentials). Returns (token, lifetime in seconds).
async fn fetch_token(http: &reqwest::Client, cfg: &EnvConfig) -> Result<(String, i64), ApiError> {
    let (Some(id), Some(secret)) = (&cfg.client_id, &cfg.client_secret) else {
        return Err(ApiError { status: None, message: t("The MyInvois client ID and secret aren't set on the server.").into() });
    };
    let body = format!(
        "client_id={}&client_secret={}&grant_type=client_credentials&scope=InvoicingAPI",
        form_enc(id),
        form_enc(secret)
    );
    let resp = http
        .post(format!("{}/connect/token", cfg.identity_base))
        .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(reqwest::header::ACCEPT, "application/json")
        .body(body)
        .send()
        .await
        .map_err(net_err)?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(ApiError { status: Some(status.as_u16()), message: error_text(&text) });
    }
    let v: Value = serde_json::from_str(&text)
        .map_err(|_| ApiError { status: Some(status.as_u16()), message: t("MyInvois sent an unexpected answer.").into() })?;
    let token = v["access_token"]
        .as_str()
        .filter(|t| !t.is_empty())
        .ok_or_else(|| ApiError { status: Some(status.as_u16()), message: t("MyInvois sent an unexpected answer.").into() })?;
    Ok((token.to_string(), v["expires_in"].as_i64().unwrap_or(3600)))
}

/// A cached access token (tokens last an hour and LHDN asks clients to reuse them).
async fn access_token(http: &reqwest::Client, cfg: &EnvConfig, fresh: bool) -> Result<String, ApiError> {
    let key = token_key(cfg);
    let now = timeutil::now();
    let cache = TOKENS.get_or_init(Default::default);
    if !fresh {
        if let Some((tok, exp)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            if *exp > now + 60 {
                return Ok(tok.clone());
            }
        }
    }
    let (tok, lifetime) = fetch_token(http, cfg).await?;
    cache.lock().unwrap_or_else(|e| e.into_inner()).insert(key, (tok.clone(), now + lifetime));
    Ok(tok)
}

/// "Test connection": requests a fresh token. Returns its lifetime in seconds.
pub async fn test_connection(http: &reqwest::Client, cfg: &EnvConfig) -> Result<i64, ApiError> {
    let (tok, lifetime) = fetch_token(http, cfg).await?;
    TOKENS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner()).insert(token_key(cfg), (tok, timeutil::now() + lifetime));
    Ok(lifetime)
}

async fn call(http: &reqwest::Client, cfg: &EnvConfig, method: reqwest::Method, path: &str, body: Option<&Value>) -> Result<Value, ApiError> {
    for attempt in 0..2 {
        let token = access_token(http, cfg, attempt > 0).await?;
        let mut rb = http
            .request(method.clone(), format!("{}{}", cfg.api_base, path))
            .bearer_auth(&token)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::ACCEPT_LANGUAGE, "en");
        if let Some(b) = body {
            rb = rb.json(b);
        }
        let resp = rb.send().await.map_err(net_err)?;
        let status = resp.status();
        if status.as_u16() == 401 && attempt == 0 {
            continue; // token expired early: get a new one and retry once
        }
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(ApiError { status: Some(status.as_u16()), message: error_text(&text) });
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        return serde_json::from_str(&text).map_err(|_| ApiError { status: Some(status.as_u16()), message: t("MyInvois sent an unexpected answer.").into() });
    }
    Err(ApiError { status: Some(401), message: "unauthorised".into() })
}

/// Ids returned by MyInvois go into URL paths: keep only safe characters.
fn path_id(id: &str) -> String {
    id.chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

/// Submit Documents (one JSON document): base64 document, SHA-256 hex hash, code number.
async fn api_submit(http: &reqwest::Client, cfg: &EnvConfig, code: &str, document: &str) -> Result<Value, ApiError> {
    let body = json!({
        "documents": [{
            "format": "JSON",
            "document": B64.encode(document.as_bytes()),
            "documentHash": hex(&sha256(document.as_bytes())),
            "codeNumber": code,
        }]
    });
    call(http, cfg, reqwest::Method::POST, "/api/v1.0/documentsubmissions/", Some(&body)).await
}

async fn api_submission(http: &reqwest::Client, cfg: &EnvConfig, uid: &str) -> Result<Value, ApiError> {
    let path = format!("/api/v1.0/documentsubmissions/{}?pageNo=1&pageSize=100", path_id(uid));
    call(http, cfg, reqwest::Method::GET, &path, None).await
}

async fn api_details(http: &reqwest::Client, cfg: &EnvConfig, uuid: &str) -> Result<Value, ApiError> {
    call(http, cfg, reqwest::Method::GET, &format!("/api/v1.0/documents/{}/details", path_id(uuid)), None).await
}

async fn api_cancel(http: &reqwest::Client, cfg: &EnvConfig, uuid: &str, reason: &str) -> Result<Value, ApiError> {
    let body = json!({ "status": "cancelled", "reason": reason });
    call(http, cfg, reqwest::Method::PUT, &format!("/api/v1.0/documents/state/{}/state", path_id(uuid)), Some(&body)).await
}

// ---------- settings ----------

#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct Settings {
    pub environment: String,
    pub legal_name: String,
    pub tin: String,
    pub id_type: String,
    pub id_number: String,
    pub sst_no: String,
    pub ttx_no: String,
    pub msic_code: String,
    pub activity: String,
    pub address1: String,
    pub address2: String,
    pub address3: String,
    pub postcode: String,
    pub city: String,
    pub state_code: String,
    pub phone: String,
    pub email: String,
    pub relaxation: bool,
}

pub const SETTINGS_COLUMNS: &str = "environment, legal_name, tin, id_type, id_number, sst_no, ttx_no, \
    msic_code, activity, address1, address2, address3, postcode, city, state_code, phone, email, relaxation";

impl Settings {
    /// Required taxpayer details are filled in.
    pub fn is_ready(&self) -> bool {
        !self.legal_name.trim().is_empty()
            && valid_tin(&self.tin)
            && !self.id_number.trim().is_empty()
            && self.msic_code.len() == 5
            && !self.activity.trim().is_empty()
            && !self.address1.trim().is_empty()
            && !self.city.trim().is_empty()
            && !state_name(&self.state_code).is_empty()
            && !self.phone.trim().is_empty()
    }

    pub fn supplier(&self) -> Party {
        Party {
            name: self.legal_name.clone(),
            tin: self.tin.clone(),
            id_type: self.id_type.clone(),
            id_number: self.id_number.clone(),
            sst: or_na(&self.sst_no).to_string(),
            ttx: or_na(&self.ttx_no).to_string(),
            email: self.email.clone(),
            phone: self.phone.clone(),
            address: Address {
                lines: [&self.address1, &self.address2, &self.address3].iter().filter(|l| !l.trim().is_empty()).map(|l| l.to_string()).collect(),
                postcode: self.postcode.clone(),
                city: self.city.clone(),
                state: self.state_code.clone(),
                country: "MYS".into(),
            },
            msic: self.msic_code.clone(),
            activity: self.activity.clone(),
        }
    }
}

pub async fn load_settings(conn: &mut SqliteConnection, business_id: i64) -> anyhow::Result<Option<Settings>> {
    let sql = format!("SELECT {SETTINGS_COLUMNS} FROM einvoice_settings WHERE business_id = ?");
    Ok(sqlx::query_as::<_, Settings>(&sql).bind(business_id).fetch_optional(&mut *conn).await?)
}

/// A first guess of the LHDN tax type from a tax's name.
pub fn guess_tax_type(name: &str) -> &'static str {
    let n = name.to_lowercase();
    if n.contains("service") || n.contains("perkhidmatan") {
        "02"
    } else if n.contains("tourism") || n.contains("pelancongan") {
        "03"
    } else {
        "01"
    }
}

/// tax id -> LHDN tax type, for every tax of the business.
pub async fn tax_type_map(conn: &mut SqliteConnection, business_id: i64) -> anyhow::Result<HashMap<i64, String>> {
    let rows: Vec<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT t.id, t.name, m.tax_type FROM taxes t LEFT JOIN einvoice_tax_types m ON m.tax_id = t.id WHERE t.business_id = ?",
    )
    .bind(business_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().map(|(id, name, ty)| (id, ty.unwrap_or_else(|| guess_tax_type(&name).to_string()))).collect())
}

fn tax_type_of(map: &HashMap<i64, String>, tax_id: Option<i64>, name: &str) -> String {
    tax_id.and_then(|id| map.get(&id).cloned()).unwrap_or_else(|| guess_tax_type(name).to_string())
}

// ---------- validation ----------

/// A TIN: one or two letters then digits (e.g. IG12345678090, C1234567890, EI00000000010), at most 14 characters.
pub fn valid_tin(tin: &str) -> bool {
    let letters = tin.chars().take_while(|c| c.is_ascii_uppercase()).count();
    let digits = &tin[letters..];
    (1..=2).contains(&letters) && digits.len() >= 4 && tin.len() <= 14 && digits.chars().all(|c| c.is_ascii_digit())
}

/// Trims, drops control characters and limits the length.
pub fn clean(v: &str, max: usize) -> String {
    v.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(max).collect()
}

/// "012-345 6789" → "+60123456789". None when it isn't a phone number.
pub fn normalize_phone(v: &str) -> Option<String> {
    let mut digits: String = v.chars().filter(|c| c.is_ascii_digit()).collect();
    if v.trim().starts_with('+') {
        // already international
    } else if let Some(rest) = digits.strip_prefix('0') {
        digits = format!("60{rest}");
    }
    let out = format!("+{digits}");
    (9..=20).contains(&out.len()).then_some(out)
}

pub fn valid_email(v: &str) -> bool {
    let v = v.trim();
    let Some((a, b)) = v.split_once('@') else { return false };
    !a.is_empty() && b.contains('.') && !b.starts_with('.') && !b.ends_with('.') && v.len() <= 320 && !v.contains(char::is_whitespace)
}

/// Buyer details as typed on the request form.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BuyerForm {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub tin: String,
    #[serde(default)]
    pub id_type: String,
    #[serde(default)]
    pub id_number: String,
    #[serde(default)]
    pub sst: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub address1: String,
    #[serde(default)]
    pub address2: String,
    #[serde(default)]
    pub postcode: String,
    #[serde(default)]
    pub city: String,
    #[serde(default)]
    pub state: String,
    /// left empty by people; bots fill it in
    #[serde(default)]
    pub website: String,
}

impl BuyerForm {
    pub fn from_party(p: &Party) -> BuyerForm {
        BuyerForm {
            name: p.name.clone(),
            tin: if p.tin.starts_with("EI0000000") { String::new() } else { p.tin.clone() },
            id_type: p.id_type.clone(),
            id_number: if p.id_number == "000000000000" { String::new() } else { p.id_number.clone() },
            sst: if p.sst == "NA" { String::new() } else { p.sst.clone() },
            email: p.email.clone(),
            phone: p.phone.clone(),
            address1: p.address.lines.first().cloned().unwrap_or_default(),
            address2: p.address.lines.get(1).cloned().unwrap_or_default(),
            postcode: p.address.postcode.clone(),
            city: p.address.city.clone(),
            state: p.address.state.clone(),
            website: String::new(),
        }
    }
}

/// Validates buyer details and applies the TIN / ID number rules for individuals (Specific Guideline 3.5.7):
/// ID number only → general TIN; TIN only → ID "000000000000".
pub fn buyer_party(f: &BuyerForm) -> Result<Party, String> {
    let name = clean(&f.name, 300);
    if name.is_empty() {
        return Err(t("Enter the buyer's name.").into());
    }
    let id_type = match f.id_type.as_str() {
        "BRN" | "NRIC" | "PASSPORT" | "ARMY" => f.id_type.clone(),
        _ => return Err(t("Choose the type of ID number.").into()),
    };
    let squash = |v: &str| v.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_uppercase();
    let mut tin = squash(&f.tin);
    let mut id = squash(&f.id_number);
    if !tin.is_empty() && !valid_tin(&tin) {
        return Err(t("That TIN doesn't look right. It starts with letters, e.g. IG12345678090 or C1234567890.").into());
    }
    match (tin.is_empty(), id.is_empty()) {
        (true, true) => return Err(t("Enter a TIN or an ID number.").into()),
        (true, false) => match id_type.as_str() {
            "NRIC" | "ARMY" => tin = GENERAL_PUBLIC_TIN.into(),
            "PASSPORT" => tin = FOREIGN_BUYER_TIN.into(),
            _ => return Err(t("A business must enter its TIN.").into()),
        },
        (false, true) => match id_type.as_str() {
            "BRN" => return Err(t("Enter the business registration number.").into()),
            "PASSPORT" => return Err(t("Enter the passport number.").into()),
            _ => id = "000000000000".into(),
        },
        (false, false) => {}
    }
    if id_type == "NRIC" && id != "000000000000" && !(id.len() == 12 && id.chars().all(|c| c.is_ascii_digit())) {
        return Err(t("A MyKad number has 12 digits.").into());
    }
    if id.len() > if id_type == "BRN" { 20 } else { 12 } {
        return Err(t("The ID number is too long.").into());
    }
    let sst = clean(&f.sst, 35).to_ascii_uppercase();
    let sst = if sst.is_empty() { "NA".to_string() } else { sst };
    if !sst.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == ';') {
        return Err(t("The SST registration number can only have letters, digits, dashes and a semicolon.").into());
    }
    let email = clean(&f.email, 320);
    if !email.is_empty() && !valid_email(&email) {
        return Err(t("Enter a valid email address.").into());
    }
    let Some(phone) = normalize_phone(&f.phone) else {
        return Err(t("Enter a phone number, e.g. +60123456789.").into());
    };
    let address1 = clean(&f.address1, 150);
    let city = clean(&f.city, 50);
    if address1.is_empty() || city.is_empty() {
        return Err(t("Enter the address and city.").into());
    }
    if state_name(&f.state).is_empty() {
        return Err(t("Choose a state.").into());
    }
    let address2 = clean(&f.address2, 150);
    Ok(Party {
        name,
        tin,
        id_type,
        id_number: id,
        sst,
        ttx: String::new(),
        email,
        phone,
        address: Address {
            lines: [address1, address2].into_iter().filter(|l| !l.is_empty()).collect(),
            postcode: clean(&f.postcode, 50),
            city,
            state: f.state.clone(),
            country: "MYS".into(),
        },
        msic: String::new(),
        activity: String::new(),
    })
}

// ---------- receipts → amounts and lines ----------

/// Excluding-tax amounts and taxes per receipt, for every non-cancelled receipt created in [start, end).
async fn range_amounts(
    conn: &mut SqliteConnection,
    business_id: i64,
    start: i64,
    end: i64,
    tax_map: &HashMap<i64, String>,
) -> anyhow::Result<HashMap<i64, Amounts>> {
    let mut out: HashMap<i64, Amounts> = HashMap::new();
    let rows: Vec<(i64, i64, i64)> = sqlx::query_as(
        "SELECT id, net, tax_included FROM receipts WHERE business_id = ? AND created_at >= ? AND created_at < ? AND cancelled = 0",
    )
    .bind(business_id)
    .bind(start)
    .bind(end)
    .fetch_all(&mut *conn)
    .await?;
    for (id, net, incl) in rows {
        out.entry(id).or_default().excl = net - incl;
    }
    let taxes: Vec<(i64, Option<i64>, String, f64, i64, i64)> = sqlx::query_as(
        "SELECT rt.receipt_id, rt.tax_id, rt.name, rt.rate, rt.taxable, rt.amount FROM receipt_taxes rt \
         JOIN receipts r ON r.id = rt.receipt_id \
         WHERE r.business_id = ? AND r.created_at >= ? AND r.created_at < ? AND r.cancelled = 0",
    )
    .bind(business_id)
    .bind(start)
    .bind(end)
    .fetch_all(&mut *conn)
    .await?;
    for (rid, tax_id, name, rate, taxable, amount) in taxes {
        let ty = tax_type_of(tax_map, tax_id, &name);
        out.entry(rid).or_default().add_tax(&ty, rate, taxable, amount);
    }
    let untaxed: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT rl.receipt_id, SUM(rl.net) FROM receipt_lines rl JOIN receipts r ON r.id = rl.receipt_id \
         WHERE r.business_id = ? AND r.created_at >= ? AND r.created_at < ? AND r.cancelled = 0 AND rl.tax = 0 \
           AND NOT EXISTS (SELECT 1 FROM receipt_line_taxes x WHERE x.line_id = rl.id) \
         GROUP BY rl.receipt_id",
    )
    .bind(business_id)
    .bind(start)
    .bind(end)
    .fetch_all(&mut *conn)
    .await?;
    for (rid, net) in untaxed {
        if net != 0 {
            out.entry(rid).or_default().add_tax("06", 0.0, net, 0);
        }
    }
    Ok(out)
}

fn payment_mode(method: &str) -> &'static str {
    match method {
        "cash" => "01",
        "check" => "02",
        "card" => "04",
        "qr" => "06",
        _ => "08",
    }
}

/// The lines of one receipt (a sale for an individual e-invoice, a refund for a refund note).
pub async fn receipt_model(
    conn: &mut SqliteConnection,
    business_id: i64,
    receipt_id: i64,
    buyer: Party,
    tax_map: &HashMap<i64, String>,
) -> anyhow::Result<DocModel> {
    let r: Option<(String, i64)> = sqlx::query_as("SELECT kind, rounding FROM receipts WHERE id = ? AND business_id = ?")
        .bind(receipt_id)
        .bind(business_id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some((kind, rounding)) = r else { return refuse(t("Receipt not found.")) };
    let rows: Vec<(i64, String, String, f64, i64, i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT rl.id, rl.name, rl.variant_name, rl.quantity, rl.gross, rl.discount, rl.net, i.sold_by \
         FROM receipt_lines rl LEFT JOIN items i ON i.id = rl.item_id WHERE rl.receipt_id = ? ORDER BY rl.id",
    )
    .bind(receipt_id)
    .fetch_all(&mut *conn)
    .await?;
    let ltaxes: Vec<(i64, Option<i64>, String, f64, String, i64, i64)> = sqlx::query_as(
        "SELECT line_id, tax_id, name, rate, kind, taxable, amount FROM receipt_line_taxes WHERE receipt_id = ? ORDER BY id",
    )
    .bind(receipt_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut lines = Vec::new();
    for (lid, name, variant, qty, gross, discount, net, sold_by) in rows {
        let mine: Vec<&(i64, Option<i64>, String, f64, String, i64, i64)> = ltaxes.iter().filter(|t| t.0 == lid).collect();
        let incl: i64 = mine.iter().filter(|t| t.4 == "included").map(|t| t.6).sum();
        let incl_rate: f64 = mine.iter().filter(|t| t.4 == "included").map(|t| t.3 / 100.0).sum();
        let excl = net - incl;
        let ratio = if net != 0 { excl as f64 / net as f64 } else { 1.0 / (1.0 + incl_rate) };
        let disc = if incl == 0 && net != 0 { discount } else { money::round(discount as f64 * ratio) };
        let subtotal = if incl == 0 && net != 0 { gross } else { excl + disc };
        let taxes: Vec<LineTax> = mine
            .iter()
            .map(|(_, tid, tname, rate, _, taxable, amount)| LineTax {
                tax_type: tax_type_of(tax_map, *tid, tname),
                rate: *rate,
                taxable: *taxable,
                amount: *amount,
            })
            .collect();
        let mut description = name.clone();
        if !variant.is_empty() {
            let _ = write!(description, " ({variant})");
        }
        let qty = if qty > 0.0 { qty } else { 1.0 };
        lines.push(Line {
            description: clean(&description, 300),
            quantity: qty,
            unit_code: if sold_by.as_deref() == Some("weight") { "KGM".into() } else { "C62".into() },
            unit_price: money::round(subtotal as f64 / qty),
            subtotal,
            discount: disc,
            excl,
            taxes: if taxes.is_empty() { vec![LineTax { tax_type: "06".into(), rate: 0.0, taxable: excl, amount: 0 }] } else { taxes },
            receipts: 0,
            rounding: 0,
        });
    }
    let pays: Vec<(String, i64)> =
        sqlx::query_as("SELECT method, amount FROM receipt_payments WHERE receipt_id = ? ORDER BY amount DESC, id").bind(receipt_id).fetch_all(&mut *conn).await?;
    Ok(DocModel {
        type_code: if kind == "refund" { TYPE_REFUND_NOTE.into() } else { TYPE_INVOICE.into() },
        classification: CLASS_OTHERS.into(),
        period: None,
        buyer,
        lines,
        rounding: if kind == "refund" { 0 } else { rounding },
        refs: Vec::new(),
        payment_mode: pays.first().map(|(m, _)| payment_mode(m).to_string()),
    })
}

// ---------- monthly consolidation plan ----------

/// "2026-10" → (first day, first day of the next month)
pub fn period_bounds(period: &str) -> Option<(NaiveDate, NaiveDate)> {
    let (y, m) = period.split_once('-')?;
    let (y, m): (i32, u32) = (y.parse().ok()?, m.parse().ok()?);
    let from = NaiveDate::from_ymd_opt(y, m, 1)?;
    let next = if m == 12 { NaiveDate::from_ymd_opt(y + 1, 1, 1)? } else { NaiveDate::from_ymd_opt(y, m + 1, 1)? };
    Some((from, next))
}

pub fn period_of(ts: i64, tz: i64) -> String {
    timeutil::local_date(ts, tz).format("%Y-%m").to_string()
}

/// The month before the one containing `today`.
pub fn previous_period(today: NaiveDate) -> String {
    let first = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today);
    (first - Duration::days(1)).format("%Y-%m").to_string()
}

#[derive(Debug, Clone)]
pub struct PlanReceipt {
    pub id: i64,
    pub number: String,
    /// after refunds made in the same month
    pub amounts: Amounts,
    pub rounding: i64,
}

#[derive(Debug, Clone)]
pub enum Excluded {
    /// has its own e-invoice
    Individual { doc_id: i64, number: String, status: String },
    /// over RM10,000: needs an individual e-invoice
    OverLimit,
    /// refunded in full within the month
    FullyRefunded,
}

#[derive(Debug, Clone)]
pub struct PlanExcluded {
    pub id: i64,
    pub number: String,
    pub created_at: i64,
    pub total: i64,
    pub reason: Excluded,
}

#[derive(Debug, Clone)]
pub enum Treatment {
    /// subtracted from its sale in this month's consolidated e-invoice
    Netted { sale: String },
    /// consolidated refund note referring to the consolidated e-invoice that reported the sale
    ConsolidatedNote { orig: DocRef },
    /// consolidated refund note with reference "NA": the sale wasn't in any e-invoice
    NotEInvoiced,
    /// refund note to the buyer of the sale's individual e-invoice
    IndividualNote { buyer: Party, orig: DocRef },
    /// already in an active refund note
    Reported { number: String },
    Blocked(String),
}

#[derive(Debug, Clone)]
pub struct PlanRefund {
    pub id: i64,
    pub number: String,
    pub created_at: i64,
    pub orig_number: String,
    pub amounts: Amounts,
    pub treatment: Treatment,
}

/// Consecutive receipts summarised as one line (method (b) of the Specific Guideline 3.6.3).
#[derive(Debug, Clone)]
pub struct Chain {
    pub line: Line,
    pub receipt_ids: Vec<i64>,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub period: String,
    pub from: NaiveDate,
    /// last day of the month
    pub to: NaiveDate,
    pub included: Vec<PlanReceipt>,
    pub excluded: Vec<PlanExcluded>,
    pub refunds: Vec<PlanRefund>,
    pub chains: Vec<Chain>,
    pub blockers: Vec<String>,
    /// active consolidated documents already created for the month: (id, number, status)
    pub existing: Vec<(i64, String, String)>,
}

impl Plan {
    pub fn amounts(&self) -> Amounts {
        let mut a = Amounts::default();
        for r in &self.included {
            a.add(&r.amounts);
        }
        a
    }
    pub fn rounding(&self) -> i64 {
        self.included.iter().map(|r| r.rounding).sum()
    }
    /// Consolidated e-invoices are due within 7 days after the month ends.
    pub fn deadline(&self) -> NaiveDate {
        self.to + Duration::days(7)
    }
    pub fn ended(&self, today: NaiveDate) -> bool {
        today > self.to
    }
    fn note_refunds(&self) -> Vec<&PlanRefund> {
        self.refunds.iter().filter(|r| matches!(r.treatment, Treatment::ConsolidatedNote { .. } | Treatment::NotEInvoiced)).collect()
    }
    pub fn has_work(&self) -> bool {
        !self.chains.is_empty() || self.refunds.iter().any(|r| matches!(r.treatment, Treatment::ConsolidatedNote { .. } | Treatment::NotEInvoiced | Treatment::IndividualNote { .. }))
    }

    /// The consolidated e-invoice(s): parts of at most LINES_PER_DOCUMENT lines, with the receipts each covers.
    pub fn invoice_models(&self) -> Vec<(DocModel, Vec<i64>)> {
        self.chains
            .chunks(LINES_PER_DOCUMENT)
            .map(|part| {
                let lines: Vec<Line> = part.iter().map(|c| c.line.clone()).collect();
                let rounding = lines.iter().map(|l| l.rounding).sum();
                (
                    DocModel {
                        type_code: TYPE_INVOICE.into(),
                        classification: CLASS_CONSOLIDATED.into(),
                        period: Some((self.from.to_string(), self.to.to_string())),
                        buyer: Party::general_public(),
                        lines,
                        rounding,
                        refs: Vec::new(),
                        payment_mode: None,
                    },
                    part.iter().flat_map(|c| c.receipt_ids.iter().copied()).collect(),
                )
            })
            .collect()
    }

    /// The consolidated refund note for refunds of sales reported in earlier months.
    pub fn refund_note_model(&self) -> Option<(DocModel, Vec<i64>)> {
        let refunds = self.note_refunds();
        if refunds.is_empty() {
            return None;
        }
        let mut refs: Vec<DocRef> = Vec::new();
        let mut lines = Vec::new();
        for r in &refunds {
            let rf = match &r.treatment {
                Treatment::ConsolidatedNote { orig } => orig.clone(),
                _ => DocRef { number: "NA".into(), uuid: "NA".into() },
            };
            if !refs.contains(&rf) {
                refs.push(rf);
            }
            lines.push(Line {
                description: format!("Refund {} of receipt {}", r.number, r.orig_number),
                quantity: 1.0,
                unit_code: String::new(),
                unit_price: r.amounts.excl,
                subtotal: r.amounts.excl,
                discount: 0,
                excl: r.amounts.excl,
                taxes: r.amounts.line_taxes(),
                receipts: 1,
                rounding: 0,
            });
        }
        Some((
            DocModel {
                type_code: TYPE_REFUND_NOTE.into(),
                classification: CLASS_CONSOLIDATED.into(),
                period: Some((self.from.to_string(), self.to.to_string())),
                buyer: Party::general_public(),
                lines,
                rounding: 0,
                refs,
                payment_mode: None,
            },
            refunds.iter().map(|r| r.id).collect(),
        ))
    }
}

/// The sequence part of a receipt number ("1-1042" → 1042).
pub fn receipt_seq(number: &str) -> Option<i64> {
    number.rsplit('-').next()?.parse().ok()
}

/// Groups receipts into runs of consecutive receipt numbers; any gap starts a new line.
pub fn chain_lines(receipts: &[PlanReceipt]) -> Vec<Chain> {
    let mut sorted: Vec<&PlanReceipt> = receipts.iter().collect();
    sorted.sort_by_key(|r| (receipt_seq(&r.number).unwrap_or(i64::MAX), r.id));
    let mut out = Vec::new();
    let mut cur: Vec<&PlanReceipt> = Vec::new();
    let flush = |cur: &mut Vec<&PlanReceipt>, out: &mut Vec<Chain>| {
        if cur.is_empty() {
            return;
        }
        let mut a = Amounts::default();
        for r in cur.iter() {
            a.add(&r.amounts);
        }
        let description = if cur.len() == 1 {
            format!("Receipt {}", cur[0].number)
        } else {
            format!("Receipts {} to {} ({} receipts)", cur[0].number, cur[cur.len() - 1].number, cur.len())
        };
        out.push(Chain {
            line: Line {
                description,
                quantity: 1.0,
                unit_code: String::new(),
                unit_price: a.excl,
                subtotal: a.excl,
                discount: 0,
                excl: a.excl,
                taxes: a.line_taxes(),
                receipts: cur.len() as i64,
                rounding: cur.iter().map(|r| r.rounding).sum(),
            },
            receipt_ids: cur.iter().map(|r| r.id).collect(),
        });
        cur.clear();
    };
    for r in sorted {
        let consecutive = match (cur.last().and_then(|p| receipt_seq(&p.number)), receipt_seq(&r.number)) {
            (Some(a), Some(b)) => b == a + 1,
            _ => false,
        };
        if !consecutive {
            flush(&mut cur, &mut out);
        }
        cur.push(r);
    }
    flush(&mut cur, &mut out);
    out
}

#[derive(Debug, Clone)]
struct Cover {
    doc_id: i64,
    number: String,
    kind: String,
    type_code: String,
    status: String,
    uuid: Option<String>,
}

impl Cover {
    fn individual_invoice(&self) -> bool {
        self.kind == "individual" && self.type_code == TYPE_INVOICE && matches!(self.status.as_str(), "draft" | "submitted" | "valid")
    }
    fn consolidated_invoice(&self) -> bool {
        self.kind == "consolidated" && self.type_code == TYPE_INVOICE
    }
    fn reference(&self) -> Option<DocRef> {
        match (&self.uuid, self.status.as_str()) {
            (Some(u), "submitted" | "valid") => Some(DocRef { number: self.number.clone(), uuid: u.clone() }),
            _ => None,
        }
    }
}

/// Active documents covering receipts of [start, end) and the original sales of its refunds.
async fn coverage(conn: &mut SqliteConnection, business_id: i64, start: i64, end: i64) -> anyhow::Result<HashMap<i64, Vec<Cover>>> {
    let rows: Vec<(i64, i64, String, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT dr.receipt_id, d.id, d.number, d.kind, d.type_code, d.status, d.uuid \
         FROM einvoice_document_receipts dr JOIN einvoice_documents d ON d.id = dr.document_id \
         JOIN receipts r ON r.id = dr.receipt_id \
         WHERE d.business_id = ? AND d.status <> 'cancelled' \
           AND ((r.created_at >= ? AND r.created_at < ?) \
                OR r.id IN (SELECT refund_of FROM receipts WHERE business_id = ? AND kind = 'refund' AND created_at >= ? AND created_at < ?)) \
         ORDER BY d.id",
    )
    .bind(business_id)
    .bind(start)
    .bind(end)
    .bind(business_id)
    .bind(start)
    .bind(end)
    .fetch_all(&mut *conn)
    .await?;
    let mut out: HashMap<i64, Vec<Cover>> = HashMap::new();
    for (rid, doc_id, number, kind, type_code, status, uuid) in rows {
        out.entry(rid).or_default().push(Cover { doc_id, number, kind, type_code, status, uuid });
    }
    Ok(out)
}

async fn doc_buyer(conn: &mut SqliteConnection, doc_id: i64) -> anyhow::Result<Option<Party>> {
    let model: Option<String> = sqlx::query_scalar("SELECT model FROM einvoice_documents WHERE id = ?").bind(doc_id).fetch_optional(&mut *conn).await?;
    Ok(model.and_then(|m| serde_json::from_str::<DocModel>(&m).ok()).map(|m| m.buyer))
}

/// What the month's consolidated e-invoice would contain, what is left out and why, and how each refund is
/// reported (see docs/EINVOICE.md, "Refunds").
pub async fn plan_month(conn: &mut SqliteConnection, business_id: i64, tz: i64, period: &str, relaxation: bool) -> anyhow::Result<Plan> {
    let Some((from, next)) = period_bounds(period) else { return refuse(t("Pick a month.")) };
    let (start, end) = (timeutil::day_start(from, tz), timeutil::day_start(next, tz));
    let tax_map = tax_type_map(conn, business_id).await?;
    let amounts = range_amounts(conn, business_id, start, end, &tax_map).await?;
    let rows: Vec<(i64, String, String, Option<i64>, i64, i64)> = sqlx::query_as(
        "SELECT id, number, kind, refund_of, created_at, rounding FROM receipts \
         WHERE business_id = ? AND created_at >= ? AND created_at < ? AND cancelled = 0 ORDER BY created_at, id",
    )
    .bind(business_id)
    .bind(start)
    .bind(end)
    .fetch_all(&mut *conn)
    .await?;
    let existing: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, number, status FROM einvoice_documents WHERE business_id = ? AND kind = 'consolidated' AND period = ? \
         AND type_code = '01' AND status <> 'cancelled' ORDER BY part",
    )
    .bind(business_id)
    .bind(period)
    .fetch_all(&mut *conn)
    .await?;
    let cover = coverage(conn, business_id, start, end).await?;
    let mut plan = Plan {
        period: period.to_string(),
        from,
        to: next - Duration::days(1),
        included: Vec::new(),
        excluded: Vec::new(),
        refunds: Vec::new(),
        chains: Vec::new(),
        blockers: Vec::new(),
        existing,
    };
    let sale_ids: HashSet<i64> = rows.iter().filter(|r| r.2 == "sale").map(|r| r.0).collect();
    let mut netted: HashMap<i64, Amounts> = HashMap::new();
    for (id, number, _, refund_of, created_at, _) in rows.iter().filter(|r| r.2 == "refund") {
        let a = amounts.get(id).cloned().unwrap_or_default();
        let Some(orig_id) = *refund_of else { continue };
        let orig_number: String = sqlx::query_scalar("SELECT number FROM receipts WHERE id = ? AND business_id = ?")
            .bind(orig_id)
            .bind(business_id)
            .fetch_optional(&mut *conn)
            .await?
            .unwrap_or_default();
        let none = Vec::new();
        let own = cover.get(id).unwrap_or(&none);
        let orig_cover = cover.get(&orig_id).unwrap_or(&none);
        let treatment = if let Some(c) = own.iter().find(|c| c.type_code == TYPE_REFUND_NOTE) {
            Treatment::Reported { number: c.number.clone() }
        } else if let Some(c) = orig_cover.iter().find(|c| c.individual_invoice()) {
            match (c.reference(), doc_buyer(conn, c.doc_id).await?) {
                (Some(orig), Some(buyer)) => Treatment::IndividualNote { buyer, orig },
                _ => Treatment::Blocked(tf(
                    "Receipt {} has an e-invoice ({}) that hasn't been submitted yet. Submit it so the refund note can refer to it.",
                    &[&orig_number, &c.number],
                )),
            }
        } else if sale_ids.contains(&orig_id) {
            netted.entry(orig_id).or_default().add(&a);
            Treatment::Netted { sale: orig_number.clone() }
        } else if let Some(c) = orig_cover.iter().find(|c| c.consolidated_invoice()) {
            match c.reference() {
                Some(orig) => Treatment::ConsolidatedNote { orig },
                None => Treatment::Blocked(tf(
                    "The consolidated e-invoice {} must be submitted and accepted before refunds of its receipts can be reported.",
                    &[&c.number],
                )),
            }
        } else {
            Treatment::NotEInvoiced
        };
        if let Treatment::Blocked(msg) = &treatment {
            plan.blockers.push(msg.clone());
        }
        plan.refunds.push(PlanRefund { id: *id, number: number.clone(), created_at: *created_at, orig_number, amounts: a, treatment });
    }
    for (id, number, _, _, created_at, rounding) in rows.iter().filter(|r| r.2 == "sale") {
        let mut a = amounts.get(id).cloned().unwrap_or_default();
        let gross_total = a.total();
        if let Some(c) = cover.get(id).and_then(|v| v.iter().find(|c| c.individual_invoice())) {
            plan.excluded.push(PlanExcluded {
                id: *id,
                number: number.clone(),
                created_at: *created_at,
                total: gross_total,
                reason: Excluded::Individual { doc_id: c.doc_id, number: c.number.clone(), status: c.status.clone() },
            });
            continue;
        }
        let refunded = netted.get(id).map(|n| n.total()).unwrap_or(0);
        if let Some(n) = netted.get(id) {
            a.sub(n);
        }
        if refunded > 0 && a.total() <= 0 {
            plan.excluded.push(PlanExcluded { id: *id, number: number.clone(), created_at: *created_at, total: gross_total, reason: Excluded::FullyRefunded });
            continue;
        }
        if a.total() > CONSOLIDATION_LIMIT && !relaxation {
            plan.blockers.push(tf(
                "Receipt {} is over RM10,000 and needs its own e-invoice before the month can be consolidated (or turn on the interim relaxation in the setup if it applies to you).",
                &[number],
            ));
            plan.excluded.push(PlanExcluded { id: *id, number: number.clone(), created_at: *created_at, total: a.total(), reason: Excluded::OverLimit });
            continue;
        }
        plan.included.push(PlanReceipt { id: *id, number: number.clone(), amounts: a, rounding: *rounding });
    }
    plan.chains = chain_lines(&plan.included);
    Ok(plan)
}

// ---------- documents ----------

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DocRow {
    pub id: i64,
    pub kind: String,
    pub type_code: String,
    pub number: String,
    pub period: Option<String>,
    pub part: i64,
    pub receipt_id: Option<i64>,
    pub environment: String,
    pub buyer_name: String,
    pub total_excl: i64,
    pub tax: i64,
    pub payable: i64,
    pub status: String,
    pub model: String,
    pub json: String,
    pub signed: bool,
    pub submission_uid: Option<String>,
    pub uuid: Option<String>,
    pub long_id: Option<String>,
    pub error: String,
    pub created_at: i64,
    pub submitted_at: Option<i64>,
    pub validated_at: Option<i64>,
    pub cancelled_at: Option<i64>,
    pub checked_at: Option<i64>,
}

pub const DOC_COLUMNS: &str = "id, kind, type_code, number, period, part, receipt_id, environment, buyer_name, total_excl, tax, \
    payable, status, model, json, signed, submission_uid, uuid, long_id, error, created_at, submitted_at, validated_at, \
    cancelled_at, checked_at";

impl DocRow {
    pub fn model(&self) -> Option<DocModel> {
        serde_json::from_str(&self.model).ok()
    }
    pub fn validation_link(&self) -> Option<String> {
        match (&self.uuid, &self.long_id) {
            (Some(u), Some(l)) if self.status == "valid" && !l.is_empty() => Some(EnvConfig::from_env(&self.environment).validation_link(u, l)),
            _ => None,
        }
    }
    pub fn can_submit(&self) -> bool {
        matches!(self.status.as_str(), "draft" | "invalid")
    }
    /// End of the 72-hour cancellation window, when it hasn't passed.
    pub fn cancel_until(&self, now: i64) -> Option<i64> {
        if self.status != "valid" {
            return None;
        }
        let until = self.validated_at.or(self.submitted_at)? + CANCEL_WINDOW_SECS;
        (until > now).then_some(until)
    }
}

pub async fn load_doc(conn: &mut SqliteConnection, business_id: i64, id: i64) -> anyhow::Result<Option<DocRow>> {
    let sql = format!("SELECT {DOC_COLUMNS} FROM einvoice_documents WHERE id = ? AND business_id = ?");
    Ok(sqlx::query_as::<_, DocRow>(&sql).bind(id).bind(business_id).fetch_optional(&mut *conn).await?)
}

/// The newest individual e-invoice requested for a sale receipt (any status).
pub async fn receipt_doc(conn: &mut SqliteConnection, business_id: i64, receipt_id: i64) -> anyhow::Result<Option<DocRow>> {
    let sql = format!(
        "SELECT {DOC_COLUMNS} FROM einvoice_documents WHERE business_id = ? AND receipt_id = ? AND kind = 'individual' \
         AND type_code = '01' ORDER BY id DESC LIMIT 1"
    );
    Ok(sqlx::query_as::<_, DocRow>(&sql).bind(business_id).bind(receipt_id).fetch_optional(&mut *conn).await?)
}

async fn unique_number(conn: &mut SqliteConnection, business_id: i64, base: &str) -> anyhow::Result<String> {
    let base: String = base.chars().take(44).collect();
    let mut candidate = base.clone();
    for n in 2..1000 {
        let taken: Option<i64> = sqlx::query_scalar("SELECT id FROM einvoice_documents WHERE business_id = ? AND number = ?")
            .bind(business_id)
            .bind(&candidate)
            .fetch_optional(&mut *conn)
            .await?;
        if taken.is_none() {
            return Ok(candidate);
        }
        candidate = format!("{base}-{n}");
    }
    Err(anyhow!("no free document number"))
}

struct NewDoc<'a> {
    kind: &'a str,
    base_number: &'a str,
    period: Option<&'a str>,
    part: i64,
    receipt_id: Option<i64>,
    environment: &'a str,
    model: &'a DocModel,
    employee_id: Option<i64>,
    receipts: &'a [i64],
}

async fn insert_doc(conn: &mut SqliteConnection, business_id: i64, d: NewDoc<'_>) -> anyhow::Result<i64> {
    let number = unique_number(conn, business_id, d.base_number).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO einvoice_documents (business_id, kind, type_code, number, period, part, receipt_id, environment, buyer_name, \
         total_excl, tax, payable, status, model, created_by, created_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,'draft',?,?,?) RETURNING id",
    )
    .bind(business_id)
    .bind(d.kind)
    .bind(&d.model.type_code)
    .bind(&number)
    .bind(d.period)
    .bind(d.part)
    .bind(d.receipt_id)
    .bind(d.environment)
    .bind(&d.model.buyer.name)
    .bind(d.model.excl())
    .bind(d.model.tax())
    .bind(d.model.payable())
    .bind(serde_json::to_string(d.model)?)
    .bind(d.employee_id)
    .bind(timeutil::now())
    .fetch_one(&mut *conn)
    .await?;
    for rid in d.receipts {
        sqlx::query("INSERT OR IGNORE INTO einvoice_document_receipts (document_id, receipt_id) VALUES (?,?)")
            .bind(id)
            .bind(rid)
            .execute(&mut *conn)
            .await?;
    }
    Ok(id)
}

/// Creates the month's draft documents from a plan: consolidated e-invoice part(s), the consolidated refund note
/// and individual refund notes. Run inside a transaction with a plan made in that transaction.
pub async fn create_from_plan(
    conn: &mut SqliteConnection,
    business_id: i64,
    plan: &Plan,
    environment: &str,
    employee_id: i64,
) -> anyhow::Result<Vec<i64>> {
    if let Some(b) = plan.blockers.first() {
        return refuse(b.clone());
    }
    if !plan.existing.is_empty() {
        return refuse(t("This month already has a consolidated e-invoice."));
    }
    if !plan.has_work() {
        return refuse(t("There is nothing to report for this month."));
    }
    let mut ids = Vec::new();
    let models = plan.invoice_models();
    let parts = models.len();
    for (i, (m, receipts)) in models.iter().enumerate() {
        let base = if parts > 1 { format!("CON-{}-P{}", plan.period, i + 1) } else { format!("CON-{}", plan.period) };
        let nd = NewDoc {
            kind: "consolidated",
            base_number: &base,
            period: Some(&plan.period),
            part: i as i64 + 1,
            receipt_id: None,
            environment,
            model: m,
            employee_id: Some(employee_id),
            receipts,
        };
        ids.push(insert_doc(conn, business_id, nd).await?);
    }
    if let Some((m, refunds)) = plan.refund_note_model() {
        let base = format!("CRN-{}", plan.period);
        let nd = NewDoc {
            kind: "consolidated",
            base_number: &base,
            period: Some(&plan.period),
            part: 1,
            receipt_id: None,
            environment,
            model: &m,
            employee_id: Some(employee_id),
            receipts: &refunds,
        };
        ids.push(insert_doc(conn, business_id, nd).await?);
    }
    let tax_map = tax_type_map(conn, business_id).await?;
    for r in &plan.refunds {
        if let Treatment::IndividualNote { buyer, orig } = &r.treatment {
            let mut m = receipt_model(conn, business_id, r.id, buyer.clone(), &tax_map).await?;
            m.refs = vec![orig.clone()];
            let base = format!("RN-{}", r.number);
            let nd = NewDoc {
                kind: "individual",
                base_number: &base,
                period: None,
                part: 1,
                receipt_id: Some(r.id),
                environment,
                model: &m,
                employee_id: Some(employee_id),
                receipts: &[r.id],
            };
            ids.push(insert_doc(conn, business_id, nd).await?);
        }
    }
    Ok(ids)
}

/// Whether a buyer may still ask for an e-invoice for a receipt.
pub enum Window {
    Open,
    Closed(String),
}

/// Buyers may ask within the calendar month of the purchase (Specific Guideline 3.6.8) and never after the month
/// was consolidated. Staff (`buyer_rule = false`) may still issue one after the month ended, as long as the receipt
/// isn't in an active consolidated e-invoice.
pub async fn request_window(conn: &mut SqliteConnection, business_id: i64, tz: i64, receipt_id: i64, buyer_rule: bool) -> anyhow::Result<Window> {
    let r: Option<(String, bool, i64, i64)> =
        sqlx::query_as("SELECT kind, cancelled, created_at, total FROM receipts WHERE id = ? AND business_id = ?")
            .bind(receipt_id)
            .bind(business_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((kind, cancelled, created_at, total)) = r else { return Ok(Window::Closed(t("Receipt not found.").into())) };
    if kind != "sale" || cancelled {
        return Ok(Window::Closed(t("This receipt can't get an e-invoice.").into()));
    }
    let refunded: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(total), 0) FROM receipts WHERE refund_of = ? AND cancelled = 0")
        .bind(receipt_id)
        .fetch_one(&mut *conn)
        .await?;
    if total > 0 && refunded >= total {
        return Ok(Window::Closed(t("This receipt was refunded in full.").into()));
    }
    let already = || Window::Closed(t("This month's sales have already been reported to LHDN in a consolidated e-invoice, so an individual e-invoice can't be issued any more.").into());
    // the receipt itself is in an active consolidated e-invoice
    let covered: Option<i64> = sqlx::query_scalar(
        "SELECT d.id FROM einvoice_document_receipts dr JOIN einvoice_documents d ON d.id = dr.document_id \
         WHERE dr.receipt_id = ? AND d.business_id = ? AND d.kind = 'consolidated' AND d.type_code = '01' AND d.status <> 'cancelled' LIMIT 1",
    )
    .bind(receipt_id)
    .bind(business_id)
    .fetch_optional(&mut *conn)
    .await?;
    if covered.is_some() {
        return Ok(already());
    }
    if buyer_rule {
        let period = period_of(created_at, tz);
        let consolidated: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM einvoice_documents WHERE business_id = ? AND kind = 'consolidated' AND type_code = '01' \
             AND period = ? AND status <> 'cancelled' LIMIT 1",
        )
        .bind(business_id)
        .bind(&period)
        .fetch_optional(&mut *conn)
        .await?;
        if consolidated.is_some() {
            return Ok(already());
        }
        if period != period_of(timeutil::now(), tz) {
            return Ok(Window::Closed(t("E-invoices can only be requested in the same calendar month as the purchase.").into()));
        }
    }
    // Staff may still issue one for a receipt left out of the consolidated e-invoice (e.g. after cancelling its
    // individual e-invoice), so that the sale is reported somewhere.
    Ok(Window::Open)
}

/// Creates the draft individual e-invoice for a sale receipt (in the caller's transaction, after `request_window`).
pub async fn create_individual(
    conn: &mut SqliteConnection,
    business_id: i64,
    receipt_id: i64,
    buyer: Party,
    environment: &str,
    employee_id: Option<i64>,
) -> anyhow::Result<i64> {
    let active: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM einvoice_documents WHERE business_id = ? AND receipt_id = ? AND kind = 'individual' AND type_code = '01' \
         AND status IN ('draft', 'submitted', 'valid')",
    )
    .bind(business_id)
    .bind(receipt_id)
    .fetch_optional(&mut *conn)
    .await?;
    if active.is_some() {
        return refuse(t("An e-invoice has already been requested for this receipt."));
    }
    let tax_map = tax_type_map(conn, business_id).await?;
    let model = receipt_model(conn, business_id, receipt_id, buyer, &tax_map).await?;
    let number: String = sqlx::query_scalar("SELECT number FROM receipts WHERE id = ?").bind(receipt_id).fetch_one(&mut *conn).await?;
    let base = format!("INV-{number}");
    let nd = NewDoc {
        kind: "individual",
        base_number: &base,
        period: None,
        part: 1,
        receipt_id: Some(receipt_id),
        environment,
        model: &model,
        employee_id,
        receipts: &[receipt_id],
    };
    insert_doc(conn, business_id, nd).await
}

/// Signs (when a certificate is configured) and submits a draft or invalid document. Failures are kept on the
/// document (`error`) and returned as a refusal.
pub async fn submit_document(db: &SqlitePool, http: &reqwest::Client, business_id: i64, doc_id: i64) -> anyhow::Result<()> {
    let mut conn = db.acquire().await?;
    let Some(doc) = load_doc(&mut conn, business_id, doc_id).await? else { return refuse(t("Not found")) };
    if !doc.can_submit() {
        return refuse(t("Only draft or invalid e-invoices can be submitted."));
    }
    let Some(settings) = load_settings(&mut conn, business_id).await?.filter(|s| s.is_ready()) else {
        return refuse(t("Fill in the e-invoice setup first."));
    };
    let cfg = EnvConfig::from_env(&settings.environment);
    if !cfg.credentials_set() {
        return refuse(t("The MyInvois client ID and secret aren't set on the server."));
    }
    let model = doc.model().ok_or_else(|| anyhow!("document {} has an unreadable model", doc.id))?;
    let signer = match Signer::load(&cfg) {
        Ok(s) => s,
        Err(e) => return refuse(tf("The signing certificate can't be used: {}", &[&e])),
    };
    drop(conn); // no pool connection held during the HTTP call
    let now = Utc::now();
    let version = if signer.is_some() { "1.1" } else { "1.0" };
    let unsigned = build_invoice(&model, &doc.number, &settings.supplier(), now, version);
    let document = match &signer {
        Some(sg) => sign_document(&unsigned, sg, &now.format("%Y-%m-%dT%H:%M:%SZ").to_string())?.to_min(),
        None => unsigned.to_min(),
    };
    let result = api_submit(http, &cfg, &doc.number, &document).await;
    let ts = timeutil::now();
    match result {
        Err(e) => {
            sqlx::query("UPDATE einvoice_documents SET error = ?, checked_at = ? WHERE id = ?").bind(e.to_string()).bind(ts).bind(doc.id).execute(db).await?;
            refuse(tf("MyInvois didn't accept the submission: {}", &[&e]))
        }
        Ok(v) => {
            let uid = v.get("submissionUid").or_else(|| v.get("submissionUID")).and_then(Value::as_str).unwrap_or("").to_string();
            let mine = |list: &str| {
                v.get(list)
                    .and_then(Value::as_array)
                    .and_then(|a| a.iter().find(|d| d.get("invoiceCodeNumber").and_then(Value::as_str) == Some(doc.number.as_str())).cloned())
            };
            if let Some(uuid) = mine("acceptedDocuments").and_then(|d| d.get("uuid").and_then(Value::as_str).map(str::to_string)) {
                sqlx::query(
                    "UPDATE einvoice_documents SET status = 'submitted', uuid = ?, submission_uid = ?, long_id = NULL, json = ?, signed = ?, \
                     environment = ?, error = '', submitted_at = ?, validated_at = NULL, checked_at = ? WHERE id = ?",
                )
                .bind(&uuid)
                .bind(&uid)
                .bind(&document)
                .bind(signer.is_some())
                .bind(&settings.environment)
                .bind(ts)
                .bind(ts)
                .bind(doc.id)
                .execute(db)
                .await?;
                Ok(())
            } else if let Some(rej) = mine("rejectedDocuments") {
                let msg = error_text(&rej.get("error").map(|e| e.to_string()).unwrap_or_default());
                sqlx::query(
                    "UPDATE einvoice_documents SET status = 'invalid', submission_uid = ?, json = ?, signed = ?, environment = ?, error = ?, \
                     submitted_at = ?, checked_at = ? WHERE id = ?",
                )
                .bind(&uid)
                .bind(&document)
                .bind(signer.is_some())
                .bind(&settings.environment)
                .bind(&msg)
                .bind(ts)
                .bind(ts)
                .bind(doc.id)
                .execute(db)
                .await?;
                refuse(tf("MyInvois rejected the document: {}", &[&msg]))
            } else {
                sqlx::query("UPDATE einvoice_documents SET error = ?, checked_at = ? WHERE id = ?")
                    .bind("unexpected submission response")
                    .bind(ts)
                    .bind(doc.id)
                    .execute(db)
                    .await?;
                refuse(t("MyInvois sent an unexpected answer. Try refreshing later."))
            }
        }
    }
}

fn parse_ts(v: Option<&Value>) -> Option<i64> {
    let s = v?.as_str()?;
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.timestamp())
        .ok()
        .or_else(|| chrono::NaiveDateTime::parse_from_str(s.trim_end_matches('Z'), "%Y-%m-%dT%H:%M:%S%.f").ok().map(|d| d.and_utc().timestamp()))
}

/// Asks MyInvois for the document's current status (Get Submission, plus Get Document Details for errors).
pub async fn refresh_document(db: &SqlitePool, http: &reqwest::Client, business_id: i64, doc_id: i64) -> anyhow::Result<()> {
    let mut conn = db.acquire().await?;
    let Some(doc) = load_doc(&mut conn, business_id, doc_id).await? else { return refuse(t("Not found")) };
    drop(conn);
    let (Some(uid), Some(uuid)) = (doc.submission_uid.clone(), doc.uuid.clone()) else {
        return refuse(t("This e-invoice hasn't been submitted yet."));
    };
    if !matches!(doc.status.as_str(), "submitted" | "valid") {
        return refuse(t("Only submitted or valid e-invoices can be refreshed."));
    }
    let cfg = EnvConfig::from_env(&doc.environment);
    let ts = timeutil::now();
    let v = match api_submission(http, &cfg, &uid).await {
        Ok(v) => v,
        Err(e) => {
            sqlx::query("UPDATE einvoice_documents SET error = ?, checked_at = ? WHERE id = ?").bind(e.to_string()).bind(ts).bind(doc.id).execute(db).await?;
            return refuse(tf("Couldn't get the status from MyInvois: {}", &[&e]));
        }
    };
    let summary = v
        .get("documentSummary")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().find(|d| d.get("uuid").and_then(Value::as_str) == Some(uuid.as_str())).cloned());
    let Some(summary) = summary else {
        sqlx::query("UPDATE einvoice_documents SET checked_at = ? WHERE id = ?").bind(ts).bind(doc.id).execute(db).await?;
        return Ok(()); // still being processed
    };
    let status = match summary.get("status").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase().as_str() {
        "valid" => "valid",
        "invalid" => "invalid",
        "cancelled" => "cancelled",
        _ => "submitted",
    };
    let long_id = summary.get("longId").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let validated = parse_ts(summary.get("dateTimeValidated")).or(if status == "valid" { Some(ts) } else { None });
    let mut error = String::new();
    if status == "invalid" {
        error = match api_details(http, &cfg, &uuid).await {
            Ok(d) => error_text(&d.get("validationResults").map(|r| r.to_string()).unwrap_or_default()),
            Err(e) => e.to_string(),
        };
    } else if let Some(reason) = summary.get("documentStatusReason").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        error = reason.chars().take(500).collect();
    }
    sqlx::query(
        "UPDATE einvoice_documents SET status = ?, long_id = COALESCE(?, long_id), validated_at = COALESCE(validated_at, ?), \
         cancelled_at = CASE WHEN ? = 'cancelled' THEN COALESCE(cancelled_at, ?) ELSE cancelled_at END, error = ?, checked_at = ? WHERE id = ?",
    )
    .bind(status)
    .bind(long_id)
    .bind(if status == "valid" { validated } else { None })
    .bind(status)
    .bind(ts)
    .bind(&error)
    .bind(ts)
    .bind(doc.id)
    .execute(db)
    .await?;
    Ok(())
}

/// Refreshes a submitted document at most every 10 seconds (for pages that poll, such as the buyer's page).
pub async fn refresh_if_due(db: &SqlitePool, http: &reqwest::Client, business_id: i64, doc: &DocRow) {
    if doc.status == "submitted" && doc.checked_at.map(|c| timeutil::now() - c >= 10).unwrap_or(true) {
        let _ = refresh_document(db, http, business_id, doc.id).await;
    }
}

/// Cancels a valid e-invoice within 72 hours of validation.
pub async fn cancel_document(db: &SqlitePool, http: &reqwest::Client, business_id: i64, doc_id: i64, reason: &str) -> anyhow::Result<()> {
    let mut conn = db.acquire().await?;
    let Some(doc) = load_doc(&mut conn, business_id, doc_id).await? else { return refuse(t("Not found")) };
    drop(conn);
    if doc.cancel_until(timeutil::now()).is_none() {
        return refuse(t("Only a valid e-invoice can be cancelled, within 72 hours of validation."));
    }
    let reason = clean(reason, 300);
    if reason.chars().count() < 3 {
        return refuse(t("Give a reason for cancelling."));
    }
    let Some(uuid) = doc.uuid.clone() else { return refuse(t("This e-invoice hasn't been submitted yet.")) };
    let cfg = EnvConfig::from_env(&doc.environment);
    let ts = timeutil::now();
    match api_cancel(http, &cfg, &uuid, &reason).await {
        Ok(_) => {
            sqlx::query("UPDATE einvoice_documents SET status = 'cancelled', cancelled_at = ?, error = '', checked_at = ? WHERE id = ?")
                .bind(ts)
                .bind(ts)
                .bind(doc.id)
                .execute(db)
                .await?;
            Ok(())
        }
        Err(e) => {
            sqlx::query("UPDATE einvoice_documents SET error = ?, checked_at = ? WHERE id = ?").bind(e.to_string()).bind(ts).bind(doc.id).execute(db).await?;
            refuse(tf("MyInvois didn't cancel the e-invoice: {}", &[&e]))
        }
    }
}

// ---------- buyer request links ----------

/// Request tokens are 32 lowercase hex characters.
pub fn valid_token(token: &str) -> bool {
    token.len() == 32 && token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// (business id, receipt id) for a request token.
pub async fn request_by_token(db: &SqlitePool, token: &str) -> anyhow::Result<Option<(i64, i64)>> {
    if !valid_token(token) {
        return Ok(None);
    }
    Ok(sqlx::query_as("SELECT business_id, receipt_id FROM einvoice_requests WHERE token = ?").bind(token).fetch_optional(db).await?)
}

/// Counts a form submission for a request token: at most `max` per hour per receipt.
pub async fn count_attempt(db: &SqlitePool, token: &str, max: i64) -> anyhow::Result<bool> {
    let now = timeutil::now();
    let n: Option<i64> = sqlx::query_scalar(
        "UPDATE einvoice_requests SET \
            attempts = CASE WHEN window_start < ? THEN 1 ELSE attempts + 1 END, \
            window_start = CASE WHEN window_start < ? THEN ? ELSE window_start END \
         WHERE token = ? RETURNING attempts",
    )
    .bind(now - 3600)
    .bind(now - 3600)
    .bind(now)
    .bind(token)
    .fetch_optional(db)
    .await?;
    Ok(n.map(|n| n <= max).unwrap_or(false))
}

async fn request_url_with(db: &SqlitePool, business_id: i64, receipt_id: i64, base: Option<&str>) -> anyhow::Result<Option<String>> {
    let Some(base) = base.map(|b| b.trim_end_matches('/')).filter(|b| !b.is_empty()) else { return Ok(None) };
    let mut conn = db.acquire().await?;
    if !load_settings(&mut conn, business_id).await?.map(|s| s.is_ready()).unwrap_or(false) {
        return Ok(None);
    }
    let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM receipts WHERE id = ? AND business_id = ?")
        .bind(receipt_id)
        .bind(business_id)
        .fetch_optional(&mut *conn)
        .await?;
    if kind.as_deref() != Some("sale") {
        return Ok(None);
    }
    sqlx::query("INSERT OR IGNORE INTO einvoice_requests (token, business_id, receipt_id, created_at) VALUES (?,?,?,?)")
        .bind(uuid::Uuid::new_v4().simple().to_string())
        .bind(business_id)
        .bind(receipt_id)
        .bind(timeutil::now())
        .execute(&mut *conn)
        .await?;
    let token: String = sqlx::query_scalar("SELECT token FROM einvoice_requests WHERE receipt_id = ? AND business_id = ?")
        .bind(receipt_id)
        .bind(business_id)
        .fetch_one(&mut *conn)
        .await?;
    Ok(Some(format!("{base}/e/{token}")))
}

/// The buyer's e-invoice request link for a sale receipt (for the QR code on the receipt). Creates the token on
/// first use. `None` when e-invoicing isn't set up, `PUBLIC_URL` is missing, or the receipt isn't a sale.
pub async fn receipt_request_url(db: &SqlitePool, business_id: i64, receipt_id: i64) -> anyhow::Result<Option<String>> {
    request_url_with(db, business_id, receipt_id, public_url().as_deref()).await
}

/// Inline SVG markup of a QR code (error correction M, 4-module quiet zone, black on white). Size it with CSS;
/// the default is 4 px per module. Empty when the data is too long for a QR code.
pub fn qr_svg(data: &str) -> String {
    use qrcode::{Color, EcLevel, QrCode};
    let Ok(code) = QrCode::with_error_correction_level(data.as_bytes(), EcLevel::M) else { return String::new() };
    let w = code.width();
    let colors = code.to_colors();
    let quiet = 4;
    let size = w + 2 * quiet;
    let mut d = String::new();
    for y in 0..w {
        let mut x = 0;
        while x < w {
            if colors[y * w + x] == Color::Dark {
                let start = x;
                while x < w && colors[y * w + x] == Color::Dark {
                    x += 1;
                }
                let _ = write!(d, "M{} {}h{}v1h-{}z", start + quiet, y + quiet, x - start, x - start);
            } else {
                x += 1;
            }
        }
    }
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {size} {size}\" width=\"{px}\" height=\"{px}\" \
         shape-rendering=\"crispEdges\" role=\"img\" aria-label=\"{label}\"><rect width=\"{size}\" height=\"{size}\" fill=\"#fff\"/>\
         <path fill=\"#000\" d=\"{d}\"/></svg>",
        px = size * 4,
        label = t("QR code"),
    )
}

// ---------- abuse protection for the public page ----------

static HITS: OnceLock<Mutex<HashMap<String, (i64, u32)>>> = OnceLock::new();

/// Fixed-window rate limit kept in memory: at most `max` hits per `window` seconds for `key`.
pub fn rate_ok(key: &str, max: u32, window: i64) -> bool {
    let now = timeutil::now();
    let mut m = HITS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if m.len() > 20_000 {
        m.retain(|_, (start, _)| now - *start < 3600);
    }
    let e = m.entry(key.to_string()).or_insert((now, 0));
    if now - e.0 >= window {
        *e = (now, 0);
    }
    e.1 += 1;
    e.1 <= max
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    // Throwaway self-signed certificate and RSA key made for these tests only (openssl req -x509 ...).
    // The .p12 copies use the password "test-only" (one modern AES/PBKDF2, one legacy 3DES/RC2).
    const TEST_CERT_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIDhDCCAmygAwIBAgIQeomZorO+0AwmW2BRdWpMxTANBgkqhkiG9w0BAQsFADBk
MQswCQYDVQQGEwJNWTEXMBUGA1UECgwOU2luaSBNYXJ0IFRlc3QxHDAaBgNVBAsM
E0UtaW52b2ljZSBUZXN0IFVuaXQxHjAcBgNVBAMMFVNpbmkgTWFydCBUZXN0IFNp
Z25lcjAeFw0yNjExMjkwMTQ0MzBaFw0zNjExMjYwMTQ0MzBaMGQxCzAJBgNVBAYT
Ak1ZMRcwFQYDVQQKDA5TaW5pIE1hcnQgVGVzdDEcMBoGA1UECwwTRS1pbnZvaWNl
IFRlc3QgVW5pdDEeMBwGA1UEAwwVU2luaSBNYXJ0IFRlc3QgU2lnbmVyMIIBIjAN
BgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAqu08VRDrwdaSnXmu3ovy4nHw99Xm
rJDXFGv+sQ+rJx1+r8emdOABCxxP9d83ljyqCx2YEeCGCSWOXq5JXaIe2qRz1+Al
z8AXWDGFhnl7wbhX/qqXIzWg45WjxAqW9qk64KrVFRb/crQO8wSLY/o7MRZNSrXy
ZP6OgXlh9qMEzD7lxfKco1QFckwv+ZCKd9gHWzkElbCwlzb1qbt0vB3QrZast3Hv
SzXF7DQ5Y3mQ2Ij5O+N09QbVThLsYYbD+kuxJBzUehyp4AUPbrd7XH1oRj7znAf4
R/Jc+PPr94bcoLEgXeRjkGk3erC+/NoqvMLobDDM/6Frl2YBVKGafvCZ6wIDAQAB
ozIwMDAdBgNVHQ4EFgQUEZM06NK55g+n/xsSnqNqSWRvxQ4wDwYDVR0TAQH/BAUw
AwEB/zANBgkqhkiG9w0BAQsFAAOCAQEApgFrM6R374KkAT9QdQ/T0PLb6euWqTpm
hg+Hta1Sn2+uZaTBict96LOQV6Cvdo32ZZQe7eWM7zRquxWpEjo5bS5lP443jlka
kdgDpeZL02rQOYS6d7KeipSwruWRdaltbnjyTkfIWD5XEHkrMel6hbu3Nu2ydnhp
UVqulSn/sCX9NBppS3CQrx1xbiZqETAiaSTjnyNGdsdjaPyNFlXD+1KadEGlkYi3
GMU/31V2/kX6ZXrPARLMT2QPwwoxJNds8rMTDz7331VeRUPptlsztEVPGHXbIdLs
KwJc7EaFT32pPQDvteVNHIFvuDsQ1bBKzz8X4ZI5HKfWG/Lqh/rCdg==
-----END CERTIFICATE-----";
    const TEST_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCq7TxVEOvB1pKd
ea7ei/LicfD31easkNcUa/6xD6snHX6vx6Z04AELHE/13zeWPKoLHZgR4IYJJY5e
rkldoh7apHPX4CXPwBdYMYWGeXvBuFf+qpcjNaDjlaPECpb2qTrgqtUVFv9ytA7z
BItj+jsxFk1KtfJk/o6BeWH2owTMPuXF8pyjVAVyTC/5kIp32AdbOQSVsLCXNvWp
u3S8HdCtlqy3ce9LNcXsNDljeZDYiPk743T1BtVOEuxhhsP6S7EkHNR6HKngBQ9u
t3tcfWhGPvOcB/hH8lz48+v3htygsSBd5GOQaTd6sL782iq8wuhsMMz/oWuXZgFU
oZp+8JnrAgMBAAECggEAHIRUCoU2MDLSZz+D81E6Bpmn8FFZmPTZTWjvJy9MCMyc
9ErE9L7ira3dkVHaflBEtnILiwAAnMoNRLKjPuHrb+L8CMo2xMBxpJ8ufc8K3Lka
xTxE1vT9kLrIhc6WfTSixBT8U/ZwS/zKebUKZHW9JmVoI8zTUhI+SE+uDm4IQOL/
s01X62NBIC91QVg83rjJyLbIGpP/HavNcyr+7pwcRL+bJL6k2wCXlYkqNOVPJBOV
w1hgu0WtQ3gJ7kabT/eGEns8bF6JvNGg/pfwjXnSyiA9BFTEQM6cP670c5Lwq5l+
fO3/dtPxAqjQggcV+C5zI4nSXHsor+/24CvV5hZ6MQKBgQDXBtlhYdBIB22VY1MR
pSXrXYvI0t2zdjP3zlhTE1TgAMrQeFHIy+R4Ma/bvyLTxVU96TfqoYpSy3p8/cLc
cpl1+jzAwoMcNlY93tSf6U/O+LT1iUzlvgjcPQIlCG+cuWNh9BH1VfMwOE9Uyg3X
Dk0l8RepVnoRfRqlp8iFIiiPbQKBgQDLfyf0BA0F3vxCEO/sIk8DRzpNYfwcCsth
5v1gFpGGH/IGwbq71cWnTfS1WK29vrXRuyLyJgIjzODjvvh0Cu5a9WYqq97mmerO
v0yoeDoAanQlBPgG15OxMU9hQuyhwhKlld/QT3QEw3AvRWXS7Q6d9N8HssOtkYvF
r+ADGhd/twKBgBYmZ3gnmkwBL+GmpKT5rSlMrpyWVC4ra/kH8YNFR4X3ruzAqDQW
BMf43lO1ocHM3xYMky0BTP1wZoK/pTYOPA6yI1X784OReVrQPHjokMcSSZnNdfVo
mQMO6cykzNKJKlqpyLvMCcwa0Nk8IybXG01gQ363IMXybC9KVFaaiTEVAoGBAMVX
q6QtJX/zDcj36eOiJeO0+GpAwp9jLHbl7gN3/2oFos1ApFkx5zrnE4+lzt96iZI5
m5seluam8dSKxyCp1RqqboilIkWZMCeNRsb9yKnMkpOv7OOdveGRQzy8DQSVU0X3
QRQfaRCRg0KkVymksI8n//3UM4Un51cvxtrbO7yjAoGAcqC+kAs0yuN5CA6voPRE
WlKyedejaWrK/7Pvo/bvb5jDIghMf1vbdCyW8w5wBlFBvkVG3Y2O3Z0v+535tKhn
kofNXGbsqmEg5X/xXrH+3TJY5NzKLg2dVb2MQiUg0+Tyh3HgZ2OLWzyXgXis+f6y
gcqxYVBK/zPHIm/W054rBu0=
-----END PRIVATE KEY-----";
    const TEST_P12_B64: &str = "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";
    const TEST_P12_LEGACY_B64: &str = "MIIJ0QIBAzCCCY8GCSqGSIb3DQEHAaCCCYAEggl8MIIJeDCCBC8GCSqGSIb3DQEHBqCCBCAwggQcAgEAMIIEFQYJKoZIhvcNAQcBMBwGCiqGSIb3DQEMAQYwDgQIQDtE1/d9prQCAggAgIID6ARyWXhyPcR8hhw5AatzapfMGbFjSzO94GofWRONwDbkNqsI+TAeiYg5/UjcRI04v/o7/VJEunz2TSDc9uuJPSAd7dUDifpQOad0mriYrT9jnOMDlGYqJUNwnKXQ/L4YZnEfagLlKtj3QUNabuKiXQNg8oHsNm5VenWFjsaJu+v2kmw3CWN1nygs6pi5KVJn0Ci7G4X5Xi+rnRRDU+cg5oINr+dhaBx+9rIRHI33Q7wAFHwSPmVQyXI9BLfAEOuOcW9NDckC0SEaguWRQfZecOyAmEzc60yVXX+N6GZZihm6MbBqgOLjcHk5Er5nbdFfiqBVNc7zIe/fZZRNjAu/aHgHK21PrhBROmK+uX/BGMR8U3EcUQXK+yIIATRf47WaV281Hq8C8zqJi14nBh8WI3uxNjQxFdKsBZVBlOqCjouRKUkFNF8+E/oskmxD3Pe+unfCTlsJ55gGFxh5wWJixo8wuZb/6T6jAVBwXZ+A35SlfJOlBSq/1KK4mv6cfmkTaTuU15kjbPQvsfnSqVnmJOpIswX3xHVhPJLl3Cgg7MYsde6LZDFapUR6vScHWX9d8h/Wt/9/nnE+y/qU2YXU8c9t/Pa+G0NchhLnIIjG/xA3RugSGvk7iKk6HgW4Ps15N5qqpF3CPGVslhqy4DYeSDUbtkCj1glwjxRAFbi4o8tTXTv/ovddHsXhokHLrn04OQ1VtOG+rIgl9VCwqsU1jr4tTmWsogvJyegkqqioeeJYpF06KAp7avmfzgpsIYa2CtEg1S9xkSVRKJlQzgkqV7eF4jxgL8nIi5uoso+7mVVhem5KuSmUWqb2DtNuU1Kj1n4a1hvS++/wpmzeaMj0XIK0qBpdQpaBVp1s6D6WvOKnmg/7GRMAdN8GNrgC1CPOhAFIE8GuoYQZ/Ocdsn2GsnxNhjKtscfNg5kX+QlgDcIYg5SA0BHJiKz7ZyOpKVxJUds52yl9CPMcUYzFQ89GNBPUwGtnR7covmi3uRitWAXpWH62kArYfnezi6FXcisrZmIFuOjYKAqIkj+t58Quj/zAyoVXKYf1dO9LOngtC5LyxKpfY7ISYzjB4tJDve80nXxaffdY88QpjyzwncmpFIUiQ3iwUw990Ke/R6/9Ylbjh+vmwzvbK4/B2M/EjBUVvUvgxc6ObFAtlBbUdY4YavKtSEwkmEamo5B6q8Vq7RTlz73DEKWL+YhCS+3AVpaOpFiGRNr2J5cP3n48OvUOEwYSdi0yO0V/3DWW3hvxTkBx1n6dKr4s/Hm+0WnuaSb/1yEeUPOtFq1G1YZa/ou2x2PQ95/ne9B9vV7uTO8f6HfZaVYyH3NjddUwggVBBgkqhkiG9w0BBwGgggUyBIIFLjCCBSowggUmBgsqhkiG9w0BDAoBAqCCBO4wggTqMBwGCiqGSIb3DQEMAQMwDgQIK1aWaqQQqLACAggABIIEyO3Q5lp8I9LHVxGjZ3emA4hzNe3rO3i7+PxGTdlOiqILOKyMPKDvxg+wKqpnas8uGqQtbup6gdJ3mEpbdT3a6LY0DKg8uuqD23QoSediDo4CZ+7MExhX9vHCGqc+WAPy42OUhdeXarduI9xOZOV0UZ/pWpG8qK2AHXAdSkX+744g8ZNvX937o2V6MmWMFBJPYWZiTErEH91WjOaKraURS5myGxl/YBUabzzX6GBqNxSnSjCE+jzMOk1WeXS3OLYToPhHNoFZuAtJKb3VErlvcASvhABtVb/qARP/traVCtWNnYCTWPKh4sXK/acCXugfUSxg+M1dEsIry8PNifGIa6zWBWU9xogEf4sstdsKjWLLUGry8P5RTTJrXwrLxTWQo0nULh9Clh8ZIq0bt3kghzELSsvxhJe1CdIjWvWqeGvbxwkd1k64iCqbScftNgbXYgcq3ZTpvXa7nzWpxtz6CztPZNDNG0q15Db7d9nc//lnnoZukWWqUmcezTHvwdqeszff974h/kTQcRviON86KbUuBBZZHV7uX3OBW2O0kcSolP0bbX35L21KcbSmiiF6m/lkZFx7/PvTvX7Zwm8w+lFdouYSfKrt0gUvXQPpqXAXypH/nr9sd1lNo04wFM01UXtJ3E2izCabqJfGvU+2WcBrxG7G7bPai1N7qwkInMU50Cl3G0cxhNHv3XQ2OnVWCx1vSUhFhnOkH4AYRZqx94SywfmHAPhVmNRJYqBtc6sBn6zRrHuyr3DfLtQzgzI2XiSmUnyFKoau5S0ArtzttcfJDcoz89R96Dnp0wVOBMTCJdX7JP1I3QxUtqSQE9GP840P7MeKsoFTKwEVl8GgAiavk3c2tcnMMjBQr41ChhZWV5E8UwKYucVSe0YDqUGYKpeKQsxFBSHWM57GjiRu701fn8/RYg3jMw7gRSOpikoTu3ZOKm4fMqQlTUTNTFJXco5CdA3KZL+fZk8thLsrmFDvM8WQ9mD+8eApd4Fg+Nx9tePyRa5+pefRSgdyTGp2KhbkY4WciHGZWNGFa9F5RsWzTDihgsrQP5/QJCUehq3o8eNKhbygzRY2nW7smAbWiQjbEsjQ+lhmS0xsPKqkltGVHoDZ0cjkHYmiwSIUexagiaKmCkB4YuTEuv+x8ZTdF1OcYgFvqz4xEOeNZinm+ynlxIq+0wxQ6Vcnk26dW8TV4H4tahH/q28TTy9vIPboqAHc7bXRhYINXmpTgb3gYms+z319WQA2CrPh7OFKJ9x/vvXjMB0SOcs4TWL83hFRh1rzeFf8mTAi3nr86OUTySZ1RvddgF0ZmqxMg2Bw0e3F1g6X3zN5YFMbgc2vyRL0WXmZfoLbzDFji2ZNNp6mYnq6quktXSDIQ1W4EhPySBRX8WWVxPRA9vWHXuc2F0YsfIT66C99LrspVH2Sw9EOFPs47Cvh9BsIAJU+GO2WTPMq9FG3m+gp72hG4YvhRT+1pCjJcQNOC+s4WSkGD1mIEZea9b3s9FRGZ1DhHBjbQWR3usaQhibg2qwDtjiB3z1kbY+9LqyWZdE6sqZMlR+PbqbNjMtEgFd/PrgPgfnb6bkSoxdSdriYc4zMltWOWvGO7u9cLKXVtAWDc2i3WXM4hQqY+JP0NE0KnDElMCMGCSqGSIb3DQEJFTEWBBR0Quz8cUDGbfbITaSMWlcX3svCcTA5MCEwCQYFKw4DAhoFAAQU6DDXCHYXWFyN7CVAW3YSng5oiSMEEJvLrZWDvY2DTpMQQ4u0EasCAggA";
    /// openssl x509 -outform DER | openssl dgst -sha256 -binary | base64
    const TEST_CERT_SHA256_B64: &str = "fLt/VQ1ftHDJsI4phTCdaGPRfDAVX4LNbQbqNmXLSZk=";
    /// serial 0x7A8999A2B3BED00C265B6051756A4CC5 in decimal
    const TEST_CERT_SERIAL: &str = "162880276254639189035871514749821406405";

    fn test_signer() -> Signer {
        Signer::from_pem(&format!("{TEST_CERT_PEM}\n{TEST_KEY_PEM}")).expect("test certificate loads")
    }

    fn supplier() -> Party {
        Party {
            name: "Kedai Runcit Maju Sdn Bhd".into(),
            tin: "C2584563200".into(),
            id_type: "BRN".into(),
            id_number: "202001012345".into(),
            sst: "NA".into(),
            ttx: "NA".into(),
            email: "akaun@maju.example".into(),
            phone: "+60312345678".into(),
            address: Address {
                lines: vec!["12 Jalan Maju".into(), "Taman Sentosa".into()],
                postcode: "50450".into(),
                city: "Kuala Lumpur".into(),
                state: "14".into(),
                country: "MYS".into(),
            },
            msic: "47111".into(),
            activity: "Retail sale in non-specialized stores".into(),
        }
    }

    fn issued() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 2, 3, 4, 5).unwrap()
    }

    fn amounts(excl: i64, taxes: &[(&str, f64, i64, i64)]) -> Amounts {
        let mut a = Amounts { excl, ..Default::default() };
        for (ty, rate, taxable, amount) in taxes {
            a.add_tax(ty, *rate, *taxable, *amount);
        }
        a
    }

    fn receipt(id: i64, number: &str, a: Amounts, rounding: i64) -> PlanReceipt {
        PlanReceipt { id, number: number.into(), amounts: a, rounding }
    }

    fn txt<'a>(j: &'a J, path: &str) -> &'a str {
        j.at(path).and_then(J::text).unwrap_or_else(|| panic!("no text at {path}"))
    }

    fn plan_with(receipts: Vec<PlanReceipt>) -> Plan {
        let chains = chain_lines(&receipts);
        Plan {
            period: "2026-10".into(),
            from: NaiveDate::from_ymd_opt(2026, 10, 1).unwrap(),
            to: NaiveDate::from_ymd_opt(2026, 10, 31).unwrap(),
            included: receipts,
            excluded: Vec::new(),
            refunds: Vec::new(),
            chains,
            blockers: Vec::new(),
            existing: Vec::new(),
        }
    }

    #[test]
    fn minified_json_keeps_order_and_escapes() {
        let j = obj(vec![("b", val("x\"y\\z\n")), ("a", J::N("1.5".into())), ("ü", arr(vec![J::B(true), s("ñ")]))]);
        assert_eq!(j.to_min(), r#"{"b":[{"_":"x\"y\\z\n"}],"a":1.5,"ü":[true,"ñ"]}"#);
        assert_eq!(pretty(r#"{"a":[1,{"b":"x,{y}"}]}"#), "{\n  \"a\": [\n    1,\n    {\n      \"b\": \"x,{y}\"\n    }\n  ]\n}");
    }

    #[test]
    fn numbers_use_the_shortest_form() {
        assert_eq!(dec(1250), "12.5");
        assert_eq!(dec(1200), "12");
        assert_eq!(dec(5), "0.05");
        assert_eq!(dec(0), "0");
        assert_eq!(dec(-30), "-0.3");
        assert_eq!(dec(123456789), "1234567.89");
        assert_eq!(qty_num(1.0), "1");
        assert_eq!(qty_num(0.375), "0.375");
        assert_eq!(qty_num(2.123456), "2.12346");
        assert_eq!(rate_num(6.0), "6");
        assert_eq!(rate_num(10.0), "10");
        assert_eq!(rate_num(0.0), "0");
    }

    #[test]
    fn props_digest_matches_the_sdk_sample() {
        // Values from the SDK's "Signature Creation (JSON)" worked example; its published digest is
        // Rzuzz+70GSnGBF1YxhHnjSzFpQ1MW4vyX/Q9bTHkE2c=
        let props = signed_properties(
            "2024-07-23T15:14:54Z",
            "KKBSTyiPKGkGl1AFqcPziKCEIDYGtnYUTQN4ukO7G40=",
            "CN=Trial LHDNM Sub CA V1, OU=Terms of use at http://www.posdigicert.com.my, O=LHDNM, C=MY",
            "162880276254639189035871514749820882117",
        );
        assert_eq!(props_digest(&props), "Rzuzz+70GSnGBF1YxhHnjSzFpQ1MW4vyX/Q9bTHkE2c=");
    }

    #[test]
    fn document_digest_of_fixed_input() {
        assert_eq!(doc_digest(r#"{"a":1}"#), "AVq9f1zFei3ZS3WQ8ErYCEJzkF7jPsXOvq5iJ2qX+GI=");
        let j = obj(vec![("Invoice", arr(vec![obj(vec![("ID", val("Kedai ñ"))])]))]);
        assert_eq!(doc_digest(&j.to_min()), "UQVu+PBqlKfNzKngQi8+EU5G1Q2aI3LcWtHVi24YWDI=");
    }

    #[test]
    fn chains_break_on_gaps() {
        let r = |id, n: &str| receipt(id, n, amounts(1000, &[("01", 10.0, 1000, 100)]), 0);
        // receipt numbers are business-wide, so 1-1001 and 2-1002 (another till) are consecutive
        let chains = chain_lines(&[r(4, "1-1006"), r(1, "1-1001"), r(2, "2-1002"), r(3, "1-1004"), r(5, "1-1007")]);
        let d: Vec<&str> = chains.iter().map(|c| c.line.description.as_str()).collect();
        assert_eq!(d, vec!["Receipts 1-1001 to 2-1002 (2 receipts)", "Receipt 1-1004", "Receipts 1-1006 to 1-1007 (2 receipts)"]);
        assert_eq!(chains[0].receipt_ids, vec![1, 2]);
        assert_eq!(chains[0].line.excl, 2000);
        assert_eq!(chains[0].line.tax(), 200);
        assert_eq!(chains[2].line.receipts, 2);
    }

    #[test]
    fn consolidated_document_structure_and_totals() {
        let plan = plan_with(vec![
            receipt(1, "1-1001", amounts(3000, &[("01", 10.0, 3000, 300)]), 2),
            receipt(2, "1-1002", amounts(2000, &[("06", 0.0, 2000, 0)]), -1),
            receipt(3, "1-1003", amounts(1500, &[("01", 10.0, 1000, 100), ("06", 0.0, 500, 0)]), 0),
            receipt(4, "1-1007", amounts(4000, &[("02", 8.0, 4000, 320)]), 0),
        ]);
        let models = plan.invoice_models();
        assert_eq!(models.len(), 1);
        let (m, receipts) = &models[0];
        assert_eq!(receipts, &vec![1, 2, 3, 4]);
        assert_eq!((m.excl(), m.tax(), m.rounding, m.payable()), (10500, 720, 1, 11221));
        let j = build_invoice(m, "CON-2026-10", &supplier(), issued(), "1.1");
        assert_eq!(txt(&j, "_D"), "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2");
        let inv = j.at("Invoice.0").unwrap();
        assert_eq!(txt(inv, "ID.0._"), "CON-2026-10");
        assert_eq!(txt(inv, "IssueDate.0._"), "2026-11-02");
        assert_eq!(txt(inv, "IssueTime.0._"), "03:04:05Z");
        assert_eq!(txt(inv, "InvoiceTypeCode.0._"), "01");
        assert_eq!(txt(inv, "InvoiceTypeCode.0.listVersionID"), "1.1");
        assert_eq!(txt(inv, "DocumentCurrencyCode.0._"), "MYR");
        assert_eq!(txt(inv, "InvoicePeriod.0.StartDate.0._"), "2026-10-01");
        assert_eq!(txt(inv, "InvoicePeriod.0.EndDate.0._"), "2026-10-31");
        assert_eq!(txt(inv, "InvoicePeriod.0.Description.0._"), "Monthly");
        // supplier
        let sp = inv.at("AccountingSupplierParty.0.Party.0").unwrap();
        assert_eq!(txt(sp, "IndustryClassificationCode.0._"), "47111");
        assert_eq!(txt(sp, "IndustryClassificationCode.0.name"), "Retail sale in non-specialized stores");
        assert_eq!(txt(sp, "PartyIdentification.0.ID.0.schemeID"), "TIN");
        assert_eq!(txt(sp, "PartyIdentification.1.ID.0.schemeID"), "BRN");
        assert_eq!(txt(sp, "PartyIdentification.3.ID.0.schemeID"), "TTX");
        assert_eq!(txt(sp, "PostalAddress.0.AddressLine.1.Line.0._"), "Taman Sentosa");
        assert_eq!(txt(sp, "PostalAddress.0.Country.0.IdentificationCode.0._"), "MYS");
        assert_eq!(txt(sp, "PostalAddress.0.Country.0.IdentificationCode.0.listID"), "ISO3166-1");
        // buyer "General Public" (Specific Guideline Appendix 2)
        let b = inv.at("AccountingCustomerParty.0.Party.0").unwrap();
        assert_eq!(txt(b, "PartyLegalEntity.0.RegistrationName.0._"), "General Public");
        assert_eq!(txt(b, "PartyIdentification.0.ID.0._"), GENERAL_PUBLIC_TIN);
        assert_eq!(txt(b, "PartyIdentification.1.ID.0._"), "NA");
        assert_eq!(txt(b, "PartyIdentification.1.ID.0.schemeID"), "BRN");
        assert_eq!(txt(b, "PartyIdentification.2.ID.0._"), "NA");
        assert!(b.at("PartyIdentification.3").is_none(), "no TTX for the buyer");
        assert_eq!(txt(b, "PostalAddress.0.AddressLine.0.Line.0._"), "NA");
        assert_eq!(txt(b, "PostalAddress.0.CityName.0._"), "NA");
        assert_eq!(txt(b, "PostalAddress.0.CountrySubentityCode.0._"), "17");
        assert_eq!(txt(b, "Contact.0.Telephone.0._"), "NA");
        assert!(b.at("IndustryClassificationCode").is_none());
        // lines: 1-1001..1-1003 are consecutive, 1-1007 isn't
        assert_eq!(txt(inv, "InvoiceLine.0.Item.0.Description.0._"), "Receipts 1-1001 to 1-1003 (3 receipts)");
        assert_eq!(txt(inv, "InvoiceLine.0.Item.0.CommodityClassification.0.ItemClassificationCode.0._"), "004");
        assert_eq!(txt(inv, "InvoiceLine.0.Item.0.CommodityClassification.0.ItemClassificationCode.0.listID"), "CLASS");
        assert_eq!(txt(inv, "InvoiceLine.0.LineExtensionAmount.0._"), "65");
        assert_eq!(txt(inv, "InvoiceLine.0.LineExtensionAmount.0.currencyID"), "MYR");
        assert_eq!(txt(inv, "InvoiceLine.0.TaxTotal.0.TaxAmount.0._"), "4");
        assert_eq!(txt(inv, "InvoiceLine.0.TaxTotal.0.TaxSubtotal.0.TaxCategory.0.ID.0._"), "01");
        assert_eq!(txt(inv, "InvoiceLine.0.TaxTotal.0.TaxSubtotal.0.TaxableAmount.0._"), "40");
        assert_eq!(txt(inv, "InvoiceLine.0.TaxTotal.0.TaxSubtotal.0.Percent.0._"), "10");
        assert_eq!(txt(inv, "InvoiceLine.0.TaxTotal.0.TaxSubtotal.0.TaxCategory.0.TaxScheme.0.ID.0._"), "OTH");
        assert_eq!(txt(inv, "InvoiceLine.0.TaxTotal.0.TaxSubtotal.0.TaxCategory.0.TaxScheme.0.ID.0.schemeID"), "UN/ECE 5153");
        assert_eq!(txt(inv, "InvoiceLine.0.TaxTotal.0.TaxSubtotal.1.TaxCategory.0.ID.0._"), "06");
        assert_eq!(txt(inv, "InvoiceLine.0.TaxTotal.0.TaxSubtotal.1.TaxableAmount.0._"), "25");
        assert_eq!(txt(inv, "InvoiceLine.0.Price.0.PriceAmount.0._"), "65");
        assert_eq!(txt(inv, "InvoiceLine.0.ItemPriceExtension.0.Amount.0._"), "65");
        assert_eq!(txt(inv, "InvoiceLine.1.Item.0.Description.0._"), "Receipt 1-1007");
        assert_eq!(txt(inv, "InvoiceLine.1.TaxTotal.0.TaxSubtotal.0.TaxCategory.0.ID.0._"), "02");
        // invoice totals: per tax type
        assert_eq!(txt(inv, "TaxTotal.0.TaxAmount.0._"), "7.2");
        assert_eq!(txt(inv, "TaxTotal.0.TaxSubtotal.0.TaxCategory.0.ID.0._"), "01");
        assert_eq!(txt(inv, "TaxTotal.0.TaxSubtotal.0.TaxAmount.0._"), "4");
        assert_eq!(txt(inv, "TaxTotal.0.TaxSubtotal.1.TaxCategory.0.ID.0._"), "02");
        assert_eq!(txt(inv, "TaxTotal.0.TaxSubtotal.2.TaxCategory.0.ID.0._"), "06");
        assert_eq!(txt(inv, "TaxTotal.0.TaxSubtotal.2.TaxableAmount.0._"), "25");
        let t = inv.at("LegalMonetaryTotal.0").unwrap();
        assert_eq!(txt(t, "LineExtensionAmount.0._"), "105");
        assert_eq!(txt(t, "TaxExclusiveAmount.0._"), "105");
        assert_eq!(txt(t, "TaxInclusiveAmount.0._"), "112.2");
        assert_eq!(txt(t, "PayableRoundingAmount.0._"), "0.01");
        assert_eq!(txt(t, "PayableAmount.0._"), "112.21");
        assert!(inv.at("UBLExtensions").is_none() && inv.at("Signature").is_none());
        assert!(inv.at("BillingReference").is_none() && inv.at("PaymentMeans").is_none());
    }

    #[test]
    fn large_months_split_into_parts() {
        // every other receipt number: no two are consecutive, so one line each
        let receipts: Vec<PlanReceipt> =
            (0..260).map(|i| receipt(i + 1, &format!("1-{}", 2000 + i * 2), amounts(100, &[("06", 0.0, 100, 0)]), 0)).collect();
        let plan = plan_with(receipts);
        let models = plan.invoice_models();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].0.lines.len(), LINES_PER_DOCUMENT);
        assert_eq!(models[1].0.lines.len(), 10);
        assert_eq!(models[0].1.len() + models[1].1.len(), 260);
        assert_eq!(models.iter().map(|m| m.0.payable()).sum::<i64>(), 26000);
    }

    #[test]
    fn refunds_net_and_refund_notes_refer_to_the_original() {
        let mut sale = amounts(5000, &[("01", 10.0, 5000, 500)]);
        sale.sub(&amounts(2000, &[("01", 10.0, 2000, 200)]));
        assert_eq!((sale.excl, sale.tax(), sale.total()), (3000, 300, 3300));
        let mut gone = amounts(1000, &[("06", 0.0, 1000, 0)]);
        gone.sub(&amounts(1000, &[("06", 0.0, 1000, 0)]));
        assert_eq!(gone.total(), 0);
        assert!(gone.taxes.is_empty());

        let mut plan = plan_with(vec![]);
        let orig = DocRef { number: "CON-2026-09".into(), uuid: "F9D425P6DS7D8IU".into() };
        plan.refunds = vec![
            PlanRefund { id: 10, number: "1-1050".into(), created_at: 0, orig_number: "1-1001".into(), amounts: amounts(2000, &[("01", 10.0, 2000, 200)]), treatment: Treatment::ConsolidatedNote { orig: orig.clone() } },
            PlanRefund { id: 11, number: "1-1051".into(), created_at: 0, orig_number: "1-1002".into(), amounts: amounts(500, &[("06", 0.0, 500, 0)]), treatment: Treatment::ConsolidatedNote { orig: orig.clone() } },
            PlanRefund { id: 12, number: "1-1052".into(), created_at: 0, orig_number: "1-0900".into(), amounts: amounts(700, &[("06", 0.0, 700, 0)]), treatment: Treatment::NotEInvoiced },
            PlanRefund { id: 13, number: "1-1053".into(), created_at: 0, orig_number: "1-1010".into(), amounts: amounts(900, &[]), treatment: Treatment::Netted { sale: "1-1010".into() } },
        ];
        assert!(plan.has_work());
        let (m, ids) = plan.refund_note_model().expect("a refund note");
        assert_eq!(ids, vec![10, 11, 12]);
        assert_eq!(m.refs, vec![orig.clone(), DocRef { number: "NA".into(), uuid: "NA".into() }]);
        assert_eq!((m.excl(), m.tax(), m.payable()), (3200, 200, 3400));
        let j = build_invoice(&m, "CRN-2026-10", &supplier(), issued(), "1.1");
        let inv = j.at("Invoice.0").unwrap();
        assert_eq!(txt(inv, "InvoiceTypeCode.0._"), "04");
        assert_eq!(txt(inv, "BillingReference.0.InvoiceDocumentReference.0.ID.0._"), "CON-2026-09");
        assert_eq!(txt(inv, "BillingReference.0.InvoiceDocumentReference.0.UUID.0._"), "F9D425P6DS7D8IU");
        assert_eq!(txt(inv, "BillingReference.1.InvoiceDocumentReference.0.UUID.0._"), "NA");
        assert_eq!(txt(inv, "InvoiceLine.0.Item.0.Description.0._"), "Refund 1-1050 of receipt 1-1001");
        assert_eq!(txt(inv, "AccountingCustomerParty.0.Party.0.PartyLegalEntity.0.RegistrationName.0._"), "General Public");
        assert_eq!(txt(inv, "LegalMonetaryTotal.0.PayableAmount.0._"), "34");
    }

    #[test]
    fn buyer_details_follow_the_tin_and_id_rules() {
        let base = BuyerForm {
            name: " Siti Aminah ".into(),
            id_type: "NRIC".into(),
            id_number: "900101-14-5678".into(),
            phone: "012-345 6789".into(),
            address1: "1 Jalan Mawar".into(),
            city: "Shah Alam".into(),
            state: "10".into(),
            ..Default::default()
        };
        let p = buyer_party(&base).unwrap();
        assert_eq!((p.name.as_str(), p.tin.as_str(), p.id_number.as_str()), ("Siti Aminah", GENERAL_PUBLIC_TIN, "900101145678"));
        assert_eq!((p.phone.as_str(), p.sst.as_str()), ("+60123456789", "NA"));
        // TIN only → ID 000000000000
        let p = buyer_party(&BuyerForm { tin: "ig 1234567809-0".into(), id_number: String::new(), ..base.clone() }).unwrap();
        assert_eq!((p.tin.as_str(), p.id_number.as_str()), ("IG12345678090", "000000000000"));
        // passport only → foreign buyer TIN
        let p = buyer_party(&BuyerForm { id_type: "PASSPORT".into(), id_number: "A1234567".into(), ..base.clone() }).unwrap();
        assert_eq!(p.tin, FOREIGN_BUYER_TIN);
        // businesses need both
        assert!(buyer_party(&BuyerForm { id_type: "BRN".into(), id_number: "202001012345".into(), ..base.clone() }).is_err());
        assert!(buyer_party(&BuyerForm { id_type: "BRN".into(), tin: "C1234567890".into(), id_number: String::new(), ..base.clone() }).is_err());
        let p = buyer_party(&BuyerForm { id_type: "BRN".into(), tin: "C1234567890".into(), id_number: "202001012345".into(), sst: "W10-1808-31000001".into(), email: "beli@co.example".into(), ..base.clone() }).unwrap();
        assert_eq!((p.tin.as_str(), p.id_type.as_str(), p.sst.as_str()), ("C1234567890", "BRN", "W10-1808-31000001"));
        // other checks
        assert!(buyer_party(&BuyerForm { id_number: "12345".into(), ..base.clone() }).is_err(), "MyKad has 12 digits");
        assert!(buyer_party(&BuyerForm { tin: "12345".into(), ..base.clone() }).is_err(), "TIN starts with letters");
        assert!(buyer_party(&BuyerForm { phone: "12".into(), ..base.clone() }).is_err());
        assert!(buyer_party(&BuyerForm { state: "99".into(), ..base.clone() }).is_err());
        assert!(buyer_party(&BuyerForm { email: "not-an-email".into(), ..base.clone() }).is_err());
        assert!(buyer_party(&BuyerForm { name: "  ".into(), ..base }).is_err());
        assert!(valid_tin("EI00000000010") && valid_tin("C2584563200") && !valid_tin("C12") && !valid_tin("ABC1234567"));
        assert_eq!(normalize_phone("+60 3-1234 5678").as_deref(), Some("+60312345678"));
    }

    #[test]
    fn individual_document_carries_the_buyer_and_payment() {
        let buyer = buyer_party(&BuyerForm {
            name: "Lim Ah Kow".into(),
            id_type: "NRIC".into(),
            tin: "IG12345678090".into(),
            id_number: "880808088888".into(),
            email: "lim@example.com".into(),
            phone: "0198765432".into(),
            address1: "8 Lorong Bunga".into(),
            postcode: "10200".into(),
            city: "George Town".into(),
            state: "07".into(),
            ..Default::default()
        })
        .unwrap();
        let m = DocModel {
            type_code: TYPE_INVOICE.into(),
            classification: CLASS_OTHERS.into(),
            period: None,
            buyer,
            lines: vec![Line {
                description: "Beras 5kg".into(),
                quantity: 2.0,
                unit_code: "C62".into(),
                unit_price: 1000,
                subtotal: 2000,
                discount: 200,
                excl: 1800,
                taxes: vec![LineTax { tax_type: "01".into(), rate: 6.0, taxable: 1800, amount: 108 }],
                receipts: 0,
                rounding: 0,
            }],
            rounding: 2,
            refs: Vec::new(),
            payment_mode: Some("01".into()),
        };
        let j = build_invoice(&m, "INV-1-1042", &supplier(), issued(), "1.0");
        let inv = j.at("Invoice.0").unwrap();
        assert_eq!(txt(inv, "InvoiceTypeCode.0.listVersionID"), "1.0");
        assert!(inv.at("InvoicePeriod").is_none());
        let b = inv.at("AccountingCustomerParty.0.Party.0").unwrap();
        assert_eq!(txt(b, "PartyIdentification.0.ID.0._"), "IG12345678090");
        assert_eq!(txt(b, "PartyIdentification.1.ID.0._"), "880808088888");
        assert_eq!(txt(b, "PartyIdentification.1.ID.0.schemeID"), "NRIC");
        assert_eq!(txt(b, "PostalAddress.0.CountrySubentityCode.0._"), "07");
        assert_eq!(txt(b, "Contact.0.Telephone.0._"), "+60198765432");
        assert_eq!(txt(b, "Contact.0.ElectronicMail.0._"), "lim@example.com");
        assert_eq!(txt(inv, "PaymentMeans.0.PaymentMeansCode.0._"), "01");
        let l = inv.at("InvoiceLine.0").unwrap();
        assert_eq!(txt(l, "InvoicedQuantity.0._"), "2");
        assert_eq!(txt(l, "InvoicedQuantity.0.unitCode"), "C62");
        assert_eq!(txt(l, "AllowanceCharge.0.Amount.0._"), "2");
        assert_eq!(l.at("AllowanceCharge.0.ChargeIndicator.0._"), Some(&J::B(false)));
        assert_eq!(txt(l, "LineExtensionAmount.0._"), "18");
        assert_eq!(txt(l, "Price.0.PriceAmount.0._"), "10");
        assert_eq!(txt(l, "ItemPriceExtension.0.Amount.0._"), "20");
        assert_eq!(txt(l, "Item.0.CommodityClassification.0.ItemClassificationCode.0._"), "022");
        assert_eq!(txt(inv, "LegalMonetaryTotal.0.TaxInclusiveAmount.0._"), "19.08");
        assert_eq!(txt(inv, "LegalMonetaryTotal.0.PayableRoundingAmount.0._"), "0.02");
        assert_eq!(txt(inv, "LegalMonetaryTotal.0.PayableAmount.0._"), "19.1");
    }

    #[test]
    fn signature_digests_and_verification() {
        let signer = test_signer();
        assert_eq!(signer.cert_digest(), TEST_CERT_SHA256_B64);
        assert_eq!(signer.serial, TEST_CERT_SERIAL);
        assert_eq!(signer.issuer, "CN=Sini Mart Test Signer, OU=E-invoice Test Unit, O=Sini Mart Test, C=MY");
        assert_eq!(signer.subject, signer.issuer);
        let m = plan_with(vec![receipt(1, "1-1001", amounts(1000, &[("01", 10.0, 1000, 100)]), 0)]).invoice_models().remove(0).0;
        let unsigned = build_invoice(&m, "CON-2026-10", &supplier(), issued(), "1.1");
        let signed = sign_document(&unsigned, &signer, "2026-11-02T03:04:05Z").unwrap();
        let (u, sg) = (unsigned.to_min(), signed.to_min());
        // removing UBLExtensions and Signature gives back exactly the hashed text
        assert!(sg.starts_with(&u[..u.len() - 3]) && sg.ends_with("}]}") && u.ends_with("}]}"));
        let inv = signed.at("Invoice.0").unwrap();
        let sig = inv.at("UBLExtensions.0.UBLExtension.0.ExtensionContent.0.UBLDocumentSignatures.0.SignatureInformation.0.Signature.0").unwrap();
        assert_eq!(txt(inv, "UBLExtensions.0.UBLExtension.0.ExtensionURI.0._"), XADES_URI);
        assert_eq!(txt(inv, "Signature.0.ID.0._"), SIG_ID);
        assert_eq!(txt(inv, "Signature.0.SignatureMethod.0._"), XADES_URI);
        assert_eq!(txt(sig, "Id"), "signature");
        assert_eq!(txt(sig, "SignedInfo.0.Reference.1.DigestValue.0._"), doc_digest(&u));
        assert_eq!(txt(sig, "SignedInfo.0.Reference.0.URI"), "#id-xades-signed-props");
        let props = sig.at("Object.0.QualifyingProperties.0.SignedProperties.0").unwrap();
        assert_eq!(txt(sig, "Object.0.QualifyingProperties.0.Target"), "signature");
        assert_eq!(txt(sig, "SignedInfo.0.Reference.0.DigestValue.0._"), props_digest(props));
        assert_eq!(txt(props, "SignedSignatureProperties.0.SigningTime.0._"), "2026-11-02T03:04:05Z");
        assert_eq!(txt(props, "SignedSignatureProperties.0.SigningCertificate.0.Cert.0.CertDigest.0.DigestValue.0._"), TEST_CERT_SHA256_B64);
        assert_eq!(txt(props, "SignedSignatureProperties.0.SigningCertificate.0.Cert.0.IssuerSerial.0.X509SerialNumber.0._"), TEST_CERT_SERIAL);
        assert_eq!(B64.decode(txt(sig, "KeyInfo.0.X509Data.0.X509Certificate.0._")).unwrap(), signer.cert_der);
        // RSA-SHA256 over the minified unsigned document verifies with the certificate's public key
        let value = B64.decode(txt(sig, "SignatureValue.0._")).unwrap();
        signer.key.to_public_key().pkcs1v15_verify::<rsa::sha2::Sha256>(u.as_bytes(), &value).expect("signature verifies");
        assert!(signer.key.to_public_key().pkcs1v15_verify::<rsa::sha2::Sha256>(sg.as_bytes(), &value).is_err());
        // PKCS#1 v1.5 is deterministic: same input, same signature
        assert_eq!(sign_document(&unsigned, &signer, "2026-11-02T03:04:05Z").unwrap().to_min(), sg);
    }

    #[test]
    fn p12_certificates_load() {
        for b64 in [TEST_P12_B64, TEST_P12_LEGACY_B64] {
            let data = B64.decode(b64).unwrap();
            let s = Signer::from_p12(&data, "test-only").expect("p12 opens");
            assert_eq!(s.cert_digest(), TEST_CERT_SHA256_B64);
            assert_eq!(s.serial, TEST_CERT_SERIAL);
            assert!(Signer::from_p12(&data, "wrong").is_err());
        }
        assert!(Signer::from_pem(TEST_CERT_PEM).is_err(), "a key is needed");
        assert!(Signer::from_pem(TEST_KEY_PEM).is_err(), "a certificate is needed");
    }

    #[test]
    fn request_tokens_are_validated() {
        assert!(valid_token("0123456789abcdef0123456789abcdef"));
        assert!(!valid_token("0123456789ABCDEF0123456789ABCDEF"));
        assert!(!valid_token("0123456789abcdef0123456789abcde"));
        assert!(!valid_token("../../etc/passwd0123456789abcdef"));
        assert!(!valid_token(""));
        let t = uuid::Uuid::new_v4().simple().to_string();
        assert!(valid_token(&t));
    }

    #[test]
    fn qr_code_svg() {
        let svg = qr_svg("https://shop.example/e/0123456789abcdef0123456789abcdef");
        assert!(svg.starts_with("<svg") && svg.contains("<path") && svg.ends_with("</svg>"));
        assert_eq!(svg, qr_svg("https://shop.example/e/0123456789abcdef0123456789abcdef"));
        assert_eq!(qr_svg(&"x".repeat(5000)), "");
    }

    #[test]
    fn api_errors_are_readable() {
        assert_eq!(error_text(r#"{"error":"invalid_client","error_description":"bad"}"#), "invalid_client - bad");
        let body = r#"{"error":{"code":"BadStructure","message":"Wrong","details":[{"code":"CF404","message":"Missing TIN","target":"Invoice.Party"}]}}"#;
        assert_eq!(error_text(body), "BadStructure - Wrong; CF404 - Missing TIN (Invoice.Party)");
        let steps = r#"{"status":"Invalid","validationSteps":[{"status":"Valid","name":"Step01"},{"status":"Invalid","name":"Step03","error":{"propertyPath":"Invoice.TaxTotal","errorCode":"CV302","error":"Tax amount mismatch","innerError":[{"errorCode":"CV303","error":"Line 1"}]}}]}"#;
        assert_eq!(error_text(steps), "CV302 - Tax amount mismatch (Invoice.TaxTotal); CV303 - Line 1");
        assert_eq!(error_text("plain text"), "plain text");
        assert_eq!(error_text(""), "no details");
    }

    // ---------- database ----------

    struct Fx {
        db: SqlitePool,
        path: std::path::PathBuf,
        bid: i64,
        eid: i64,
        store: i64,
        item: i64,
        variant: i64,
        tax: i64,
    }

    impl Drop for Fx {
        fn drop(&mut self) {
            for ext in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{ext}", self.path.display()));
            }
        }
    }

    async fn fixture() -> Fx {
        let path = std::env::temp_dir().join(format!("sinimart-einv-{}.db", uuid::Uuid::new_v4().simple()));
        let db = crate::db::connect(&format!("sqlite://{}", path.display())).await.unwrap();
        let mut c = db.acquire().await.unwrap();
        let (bid, eid) = crate::auth::seed_business(&mut c, "Kedai Ujian", "Owner", "owner@ujian.example", "x", "RM", 480).await.unwrap();
        let store: i64 = sqlx::query_scalar("SELECT id FROM stores WHERE business_id = ?").bind(bid).fetch_one(&mut *c).await.unwrap();
        let tax: i64 = sqlx::query_scalar("INSERT INTO taxes (business_id, name, rate, kind) VALUES (?, 'SST', 10, 'added') RETURNING id")
            .bind(bid)
            .fetch_one(&mut *c)
            .await
            .unwrap();
        let item: i64 = sqlx::query_scalar("INSERT INTO items (business_id, name, created_at, updated_at) VALUES (?, 'Barang', 0, 0) RETURNING id")
            .bind(bid)
            .fetch_one(&mut *c)
            .await
            .unwrap();
        let variant: i64 = sqlx::query_scalar("INSERT INTO variants (business_id, item_id, price) VALUES (?, ?, 1000) RETURNING id")
            .bind(bid)
            .bind(item)
            .fetch_one(&mut *c)
            .await
            .unwrap();
        drop(c);
        Fx { db, path, bid, eid, store, item, variant, tax }
    }

    fn at(y: i32, m: u32, d: u32) -> i64 {
        timeutil::day_start(NaiveDate::from_ymd_opt(y, m, d).unwrap(), 480) + 3600
    }

    /// A receipt with one line per (net, taxed); taxed lines carry a 10% added tax.
    async fn add_receipt(fx: &Fx, number: &str, kind: &str, refund_of: Option<i64>, ts: i64, lines: &[(i64, bool)]) -> i64 {
        let mut c = fx.db.acquire().await.unwrap();
        let net: i64 = lines.iter().map(|l| l.0).sum();
        let tax: i64 = lines.iter().filter(|l| l.1).map(|l| l.0 / 10).sum();
        let rid: i64 = sqlx::query_scalar(
            "INSERT INTO receipts (business_id, number, kind, refund_of, store_id, employee_id, created_at, gross, net, tax_added, total) \
             VALUES (?,?,?,?,?,?,?,?,?,?,?) RETURNING id",
        )
        .bind(fx.bid)
        .bind(number)
        .bind(kind)
        .bind(refund_of)
        .bind(fx.store)
        .bind(fx.eid)
        .bind(ts)
        .bind(net)
        .bind(net)
        .bind(tax)
        .bind(net + tax)
        .fetch_one(&mut *c)
        .await
        .unwrap();
        for (n, taxed) in lines {
            let t = if *taxed { n / 10 } else { 0 };
            let lid: i64 = sqlx::query_scalar(
                "INSERT INTO receipt_lines (receipt_id, variant_id, item_id, name, quantity, unit_price, gross, net, tax) VALUES (?,?,?,?,1,?,?,?,?) RETURNING id",
            )
            .bind(rid)
            .bind(fx.variant)
            .bind(fx.item)
            .bind("Barang")
            .bind(n)
            .bind(n)
            .bind(n)
            .bind(t)
            .fetch_one(&mut *c)
            .await
            .unwrap();
            if *taxed {
                sqlx::query("INSERT INTO receipt_line_taxes (receipt_id, line_id, tax_id, name, rate, kind, taxable, amount) VALUES (?,?,?,'SST',10,'added',?,?)")
                    .bind(rid)
                    .bind(lid)
                    .bind(fx.tax)
                    .bind(n)
                    .bind(t)
                    .execute(&mut *c)
                    .await
                    .unwrap();
            }
        }
        if tax > 0 {
            let taxable: i64 = lines.iter().filter(|l| l.1).map(|l| l.0).sum();
            sqlx::query("INSERT INTO receipt_taxes (receipt_id, tax_id, name, rate, kind, taxable, amount) VALUES (?,?,'SST',10,'added',?,?)")
                .bind(rid)
                .bind(fx.tax)
                .bind(taxable)
                .bind(tax)
                .execute(&mut *c)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO receipt_payments (receipt_id, name, method, amount) VALUES (?, 'Card', 'card', ?)")
            .bind(rid)
            .bind(net + tax)
            .execute(&mut *c)
            .await
            .unwrap();
        rid
    }

    async fn ready_settings(fx: &Fx) {
        sqlx::query(
            "INSERT INTO einvoice_settings (business_id, legal_name, tin, id_number, msic_code, activity, address1, city, state_code, phone, updated_at) \
             VALUES (?, 'Kedai Ujian Sdn Bhd', 'C2584563200', '202001012345', '47111', 'Retail', '1 Jalan', 'Kuala Lumpur', '14', '+60312345678', 0)",
        )
        .bind(fx.bid)
        .execute(&fx.db)
        .await
        .unwrap();
    }

    fn buyer() -> Party {
        buyer_party(&BuyerForm {
            name: "Pembeli".into(),
            id_type: "NRIC".into(),
            id_number: "900101145678".into(),
            phone: "0123456789".into(),
            address1: "1 Jalan".into(),
            city: "Ipoh".into(),
            state: "08".into(),
            ..Default::default()
        })
        .unwrap()
    }

    #[tokio::test]
    async fn month_plan_handles_refunds_and_exclusions() {
        let fx = fixture().await;
        ready_settings(&fx).await;
        // September: one sale reported in a valid consolidated e-invoice, one never e-invoiced
        let s1 = add_receipt(&fx, "1-1001", "sale", None, at(2026, 9, 20), &[(5000, true)]).await;
        let s2 = add_receipt(&fx, "1-1002", "sale", None, at(2026, 9, 21), &[(1000, false)]).await;
        let sep: i64 = sqlx::query_scalar(
            "INSERT INTO einvoice_documents (business_id, kind, type_code, number, period, model, status, uuid, created_at) \
             VALUES (?, 'consolidated', '01', 'CON-2026-09', '2026-09', '{}', 'valid', 'UUIDSEP', 0) RETURNING id",
        )
        .bind(fx.bid)
        .fetch_one(&fx.db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO einvoice_document_receipts (document_id, receipt_id) VALUES (?, ?)").bind(sep).bind(s1).execute(&fx.db).await.unwrap();
        // October
        let r3 = add_receipt(&fx, "1-1003", "sale", None, at(2026, 10, 1), &[(5000, true)]).await;
        add_receipt(&fx, "1-1004", "sale", None, at(2026, 10, 2), &[(2000, false)]).await;
        add_receipt(&fx, "1-1005", "sale", None, at(2026, 10, 3), &[(3000, true)]).await;
        add_receipt(&fx, "1-1006", "refund", Some(r3), at(2026, 10, 4), &[(2000, true)]).await;
        let r7 = add_receipt(&fx, "1-1007", "sale", None, at(2026, 10, 5), &[(1000, true)]).await;
        add_receipt(&fx, "1-1008", "refund", Some(r7), at(2026, 10, 6), &[(1000, true)]).await;
        let r9 = add_receipt(&fx, "1-1009", "sale", None, at(2026, 10, 7), &[(3000, true), (500, false)]).await;
        add_receipt(&fx, "1-1010", "refund", Some(r9), at(2026, 10, 8), &[(500, false)]).await;
        add_receipt(&fx, "1-1011", "refund", Some(s1), at(2026, 10, 9), &[(5000, true)]).await;
        add_receipt(&fx, "1-1012", "refund", Some(s2), at(2026, 10, 10), &[(1000, false)]).await;
        let big = add_receipt(&fx, "1-1013", "sale", None, at(2026, 10, 11), &[(1_200_000, false)]).await;
        add_receipt(&fx, "1-1014", "sale", None, at(2026, 10, 31), &[(4000, true)]).await;
        add_receipt(&fx, "1-1015", "sale", None, at(2026, 11, 1), &[(9000, true)]).await; // next month

        // 1-1009 has its own e-invoice, validated
        let mut c = fx.db.acquire().await.unwrap();
        let ind = create_individual(&mut c, fx.bid, r9, buyer(), "sandbox", None).await.unwrap();
        let doc = load_doc(&mut c, fx.bid, ind).await.unwrap().unwrap();
        let m = doc.model().unwrap();
        assert_eq!((doc.number.as_str(), m.excl(), m.tax(), m.lines.len()), ("INV-1-1009", 3500, 300, 2));
        assert_eq!(m.lines[1].taxes[0].tax_type, "06");
        assert_eq!(m.payment_mode.as_deref(), Some("04"));
        assert!(create_individual(&mut c, fx.bid, r9, buyer(), "sandbox", None).await.is_err(), "one active e-invoice per receipt");
        sqlx::query("UPDATE einvoice_documents SET status = 'valid', uuid = 'UUIDIND' WHERE id = ?").bind(ind).execute(&mut *c).await.unwrap();

        let plan = plan_month(&mut c, fx.bid, 480, "2026-10", false).await.unwrap();
        let included: Vec<&str> = plan.included.iter().map(|r| r.number.as_str()).collect();
        assert_eq!(included, vec!["1-1003", "1-1004", "1-1005", "1-1014"]);
        let r1003 = &plan.included[0];
        assert_eq!((r1003.amounts.excl, r1003.amounts.tax()), (3000, 300), "same-month refund netted");
        let excluded: Vec<(&str, &str)> = plan
            .excluded
            .iter()
            .map(|x| {
                (
                    x.number.as_str(),
                    match x.reason {
                        Excluded::Individual { .. } => "individual",
                        Excluded::OverLimit => "over",
                        Excluded::FullyRefunded => "refunded",
                    },
                )
            })
            .collect();
        assert_eq!(excluded, vec![("1-1007", "refunded"), ("1-1009", "individual"), ("1-1013", "over")]);
        assert_eq!(plan.blockers.len(), 1);
        let treat: Vec<(&str, String)> = plan
            .refunds
            .iter()
            .map(|r| {
                (
                    r.number.as_str(),
                    match &r.treatment {
                        Treatment::Netted { sale } => format!("netted {sale}"),
                        Treatment::ConsolidatedNote { orig } => format!("note {}", orig.uuid),
                        Treatment::NotEInvoiced => "na".into(),
                        Treatment::IndividualNote { orig, buyer } => format!("individual {} {}", orig.uuid, buyer.name),
                        Treatment::Reported { number } => format!("reported {number}"),
                        Treatment::Blocked(m) => format!("blocked {m}"),
                    },
                )
            })
            .collect();
        assert_eq!(
            treat,
            vec![
                ("1-1006", "netted 1-1003".to_string()),
                ("1-1008", "netted 1-1007".to_string()),
                ("1-1010", "individual UUIDIND Pembeli".to_string()),
                ("1-1011", "note UUIDSEP".to_string()),
                ("1-1012", "na".to_string()),
            ]
        );
        assert_eq!(plan.chains.len(), 2);
        assert_eq!(plan.chains[0].line.description, "Receipts 1-1003 to 1-1005 (3 receipts)");
        let total = plan.amounts();
        assert_eq!((total.excl, total.tax(), total.total()), (12000, 1000, 13000));
        let mut tx = fx.db.begin().await.unwrap();
        assert!(create_from_plan(&mut tx, fx.bid, &plan, "sandbox", fx.eid).await.is_err(), "blocked by the RM10,000 sale");
        drop(tx);

        // with the interim relaxation the big sale is consolidated too
        let plan = plan_month(&mut c, fx.bid, 480, "2026-10", true).await.unwrap();
        assert!(plan.blockers.is_empty());
        assert_eq!(plan.included.len(), 5);
        assert_eq!(plan.chains[1].line.description, "Receipts 1-1013 to 1-1014 (2 receipts)");
        drop(c);
        let mut tx = fx.db.begin().await.unwrap();
        let ids = create_from_plan(&mut tx, fx.bid, &plan, "sandbox", fx.eid).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(ids.len(), 3);
        let mut c = fx.db.acquire().await.unwrap();
        let docs: Vec<DocRow> = {
            let mut v = Vec::new();
            for id in &ids {
                v.push(load_doc(&mut c, fx.bid, *id).await.unwrap().unwrap());
            }
            v
        };
        assert_eq!((docs[0].number.as_str(), docs[0].kind.as_str(), docs[0].type_code.as_str()), ("CON-2026-10", "consolidated", "01"));
        assert_eq!(docs[0].payable, 13000 + 1_200_000);
        assert_eq!((docs[1].number.as_str(), docs[1].type_code.as_str()), ("CRN-2026-10", "04"));
        let crn = docs[1].model().unwrap();
        assert_eq!(crn.refs, vec![DocRef { number: "CON-2026-09".into(), uuid: "UUIDSEP".into() }, DocRef { number: "NA".into(), uuid: "NA".into() }]);
        assert_eq!(crn.payable(), 5500 + 1000);
        assert_eq!((docs[2].number.as_str(), docs[2].kind.as_str(), docs[2].type_code.as_str()), ("RN-1-1010", "individual", "04"));
        let rn = docs[2].model().unwrap();
        assert_eq!((rn.buyer.name.as_str(), rn.refs[0].uuid.as_str(), rn.payable()), ("Pembeli", "UUIDIND", 500));
        let covered: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM einvoice_document_receipts WHERE document_id = ?").bind(ids[0]).fetch_one(&mut *c).await.unwrap();
        assert_eq!(covered, 5);
        assert!(big > 0);

        // planning again: the month is taken and the refunds are already reported
        let again = plan_month(&mut c, fx.bid, 480, "2026-10", true).await.unwrap();
        assert_eq!(again.existing.len(), 1);
        assert!(again.refunds.iter().filter(|r| !matches!(r.treatment, Treatment::Netted { .. })).all(|r| matches!(r.treatment, Treatment::Reported { .. })));
        let mut tx = fx.db.begin().await.unwrap();
        assert!(create_from_plan(&mut tx, fx.bid, &again, "sandbox", fx.eid).await.is_err());
        drop(tx);

        // buyers can't ask for October receipts any more
        assert!(matches!(request_window(&mut c, fx.bid, 480, r3, false).await.unwrap(), Window::Closed(_)));
        // a cancelled individual e-invoice leaves its sale unreported: staff may issue a new one, buyers may not
        sqlx::query("UPDATE einvoice_documents SET status = 'cancelled' WHERE id = ?").bind(ind).execute(&mut *c).await.unwrap();
        assert!(matches!(request_window(&mut c, fx.bid, 480, r9, false).await.unwrap(), Window::Open));
        assert!(matches!(request_window(&mut c, fx.bid, 480, r9, true).await.unwrap(), Window::Closed(_)));
        // a refund of an October sale in November refers to the October consolidated e-invoice once it is submitted
        add_receipt(&fx, "1-1016", "refund", Some(r3), at(2026, 11, 2), &[(1000, true)]).await;
        let nov = plan_month(&mut c, fx.bid, 480, "2026-11", false).await.unwrap();
        assert!(matches!(&nov.refunds[0].treatment, Treatment::Blocked(_)), "October not submitted yet");
        sqlx::query("UPDATE einvoice_documents SET status = 'submitted', uuid = 'UUIDOCT' WHERE id = ?").bind(ids[0]).execute(&mut *c).await.unwrap();
        let nov = plan_month(&mut c, fx.bid, 480, "2026-11", false).await.unwrap();
        assert!(matches!(&nov.refunds[0].treatment, Treatment::ConsolidatedNote { orig } if orig.uuid == "UUIDOCT"));
    }

    #[tokio::test]
    async fn request_links_and_the_request_window() {
        let fx = fixture().await;
        let now = timeutil::now();
        let sale = add_receipt(&fx, "1-2001", "sale", None, now, &[(1000, true)]).await;
        let refund = add_receipt(&fx, "1-2002", "refund", Some(sale), now, &[(100, true)]).await;
        let old = add_receipt(&fx, "1-2003", "sale", None, at(2026, 1, 15), &[(1000, true)]).await;
        let base = Some("https://shop.example/");
        assert_eq!(request_url_with(&fx.db, fx.bid, sale, base).await.unwrap(), None, "not set up yet");
        ready_settings(&fx).await;
        assert_eq!(request_url_with(&fx.db, fx.bid, sale, None).await.unwrap(), None, "no PUBLIC_URL");
        let url = request_url_with(&fx.db, fx.bid, sale, base).await.unwrap().unwrap();
        let token = url.strip_prefix("https://shop.example/e/").unwrap();
        assert!(valid_token(token));
        assert_eq!(request_url_with(&fx.db, fx.bid, sale, base).await.unwrap().as_deref(), Some(url.as_str()), "same link every time");
        assert_eq!(request_by_token(&fx.db, token).await.unwrap(), Some((fx.bid, sale)));
        assert_eq!(request_by_token(&fx.db, "ffffffffffffffffffffffffffffffff").await.unwrap(), None);
        assert_eq!(request_by_token(&fx.db, "not a token").await.unwrap(), None);
        assert_eq!(request_url_with(&fx.db, fx.bid, refund, base).await.unwrap(), None, "refunds get no link");
        assert_eq!(request_url_with(&fx.db, fx.bid + 99, sale, base).await.unwrap(), None, "other business");
        for _ in 0..5 {
            assert!(count_attempt(&fx.db, token, 5).await.unwrap());
        }
        assert!(!count_attempt(&fx.db, token, 5).await.unwrap(), "sixth form submission in an hour");
        let mut c = fx.db.acquire().await.unwrap();
        assert!(matches!(request_window(&mut c, fx.bid, 480, sale, true).await.unwrap(), Window::Open));
        assert!(matches!(request_window(&mut c, fx.bid, 480, old, true).await.unwrap(), Window::Closed(_)), "only in the month of purchase");
        assert!(matches!(request_window(&mut c, fx.bid, 480, old, false).await.unwrap(), Window::Open), "staff may still issue it");
        assert!(matches!(request_window(&mut c, fx.bid, 480, refund, true).await.unwrap(), Window::Closed(_)));
        sqlx::query("INSERT INTO einvoice_documents (business_id, kind, type_code, number, period, model, created_at) VALUES (?, 'consolidated', '01', 'CON-X', ?, '{}', 0)")
            .bind(fx.bid)
            .bind(period_of(now, 480))
            .execute(&mut *c)
            .await
            .unwrap();
        assert!(matches!(request_window(&mut c, fx.bid, 480, sale, true).await.unwrap(), Window::Closed(_)), "closed once consolidated");
        add_receipt(&fx, "1-2004", "refund", Some(old), at(2026, 1, 16), &[(1000, true)]).await;
        assert!(matches!(request_window(&mut c, fx.bid, 480, old, false).await.unwrap(), Window::Closed(_)), "refunded in full");
    }

    #[tokio::test]
    async fn receipt_lines_with_included_tax() {
        let fx = fixture().await;
        let mut c = fx.db.acquire().await.unwrap();
        // 2 x RM10.60 with 6% tax included, RM2.12 off: net RM19.08 with RM1.08 tax inside, cash rounding +2 sen
        let rid: i64 = sqlx::query_scalar(
            "INSERT INTO receipts (business_id, number, kind, store_id, employee_id, created_at, gross, discount, net, tax_included, total, rounding) \
             VALUES (?, '1-3001', 'sale', ?, ?, ?, 2120, 212, 1908, 108, 1908, 2) RETURNING id",
        )
        .bind(fx.bid)
        .bind(fx.store)
        .bind(fx.eid)
        .bind(timeutil::now())
        .fetch_one(&mut *c)
        .await
        .unwrap();
        let lid: i64 = sqlx::query_scalar(
            "INSERT INTO receipt_lines (receipt_id, variant_id, item_id, name, variant_name, quantity, unit_price, gross, discount, net, tax) \
             VALUES (?, ?, ?, 'Teh', 'Besar', 2, 1060, 2120, 212, 1908, 108) RETURNING id",
        )
        .bind(rid)
        .bind(fx.variant)
        .bind(fx.item)
        .fetch_one(&mut *c)
        .await
        .unwrap();
        sqlx::query("INSERT INTO receipt_line_taxes (receipt_id, line_id, tax_id, name, rate, kind, taxable, amount) VALUES (?, ?, ?, 'SST', 6, 'included', 1800, 108)")
            .bind(rid)
            .bind(lid)
            .bind(fx.tax)
            .execute(&mut *c)
            .await
            .unwrap();
        sqlx::query("INSERT INTO receipt_payments (receipt_id, name, method, amount) VALUES (?, 'Tunai', 'cash', 1910)").bind(rid).execute(&mut *c).await.unwrap();
        let map = HashMap::from([(fx.tax, "02".to_string())]);
        let m = receipt_model(&mut c, fx.bid, rid, buyer(), &map).await.unwrap();
        let l = &m.lines[0];
        assert_eq!((l.description.as_str(), l.unit_code.as_str()), ("Teh (Besar)", "C62"));
        assert_eq!((l.quantity, l.unit_price, l.subtotal, l.discount, l.excl, l.tax()), (2.0, 1000, 2000, 200, 1800, 108));
        assert_eq!(l.taxes[0].tax_type, "02");
        assert_eq!((m.excl(), m.tax(), m.incl(), m.rounding, m.payable()), (1800, 108, 1908, 2, 1910));
        assert_eq!((m.type_code.as_str(), m.classification.as_str(), m.payment_mode.as_deref()), ("01", "022", Some("01")));
    }
}

/// Malay translations for this module (see src/i18n.rs).
pub const MS: crate::i18n::Dict = &[
    ("Can't read the certificate file ({}).", "Tidak dapat membaca fail sijil ({})."),
    ("The PEM file isn't text.", "Fail PEM itu bukan teks."),
    ("Can't open the .p12 file (wrong password or unsupported format).", "Tidak dapat membuka fail .p12 (kata laluan salah atau format tidak disokong)."),
    ("The certificate file has no private key.", "Fail sijil tiada kunci peribadi."),
    ("The private key isn't an RSA key.", "Kunci peribadi itu bukan kunci RSA."),
    ("Encrypted PEM keys aren't supported. Use a .p12 file with MYINVOIS_CERT_PASSWORD.", "Kunci PEM yang disulitkan tidak disokong. Gunakan fail .p12 dengan MYINVOIS_CERT_PASSWORD."),
    ("No certificate in the file matches the private key.", "Tiada sijil dalam fail yang sepadan dengan kunci peribadi."),
    ("MyInvois didn't answer in time.", "MyInvois tidak menjawab dalam masa yang ditetapkan."),
    ("Can't connect to MyInvois.", "Tidak dapat menyambung ke MyInvois."),
    ("The request to MyInvois failed.", "Permintaan kepada MyInvois gagal."),
    ("The MyInvois client ID and secret aren't set on the server.", "ID klien dan rahsia MyInvois belum ditetapkan pada pelayan."),
    ("MyInvois sent an unexpected answer.", "MyInvois memberi jawapan yang tidak dijangka."),
    ("Enter the buyer's name.", "Masukkan nama pembeli."),
    ("Choose the type of ID number.", "Pilih jenis nombor pengenalan."),
    ("That TIN doesn't look right. It starts with letters, e.g. IG12345678090 or C1234567890.", "TIN itu nampaknya tidak betul. Ia bermula dengan huruf, cth. IG12345678090 atau C1234567890."),
    ("Enter a TIN or an ID number.", "Masukkan TIN atau nombor pengenalan."),
    ("A business must enter its TIN.", "Perniagaan mesti memasukkan TINnya."),
    ("Enter the business registration number.", "Masukkan nombor pendaftaran perniagaan."),
    ("Enter the passport number.", "Masukkan nombor pasport."),
    ("A MyKad number has 12 digits.", "Nombor MyKad mempunyai 12 digit."),
    ("The ID number is too long.", "Nombor pengenalan terlalu panjang."),
    ("The SST registration number can only have letters, digits, dashes and a semicolon.", "Nombor pendaftaran SST hanya boleh mengandungi huruf, digit, sengkang dan koma bertitik."),
    ("Enter a valid email address.", "Masukkan alamat e-mel yang sah."),
    ("Enter a phone number, e.g. +60123456789.", "Masukkan nombor telefon, cth. +60123456789."),
    ("Enter the address and city.", "Masukkan alamat dan bandar."),
    ("Choose a state.", "Pilih negeri."),
    ("Receipt not found.", "Resit tidak dijumpai."),
    ("Pick a month.", "Pilih bulan."),
    ("Receipt {} has an e-invoice ({}) that hasn't been submitted yet. Submit it so the refund note can refer to it.", "Resit {} mempunyai e-invois ({}) yang belum dihantar. Hantar e-invois itu supaya nota bayaran balik boleh merujuknya."),
    ("The consolidated e-invoice {} must be submitted and accepted before refunds of its receipts can be reported.", "E-invois disatukan {} mesti dihantar dan diterima sebelum bayaran balik bagi resitnya boleh dilaporkan."),
    ("Receipt {} is over RM10,000 and needs its own e-invoice before the month can be consolidated (or turn on the interim relaxation in the setup if it applies to you).", "Resit {} melebihi RM10,000 dan memerlukan e-invois sendiri sebelum bulan ini boleh disatukan (atau hidupkan tempoh kelonggaran interim dalam tetapan jika ia terpakai kepada anda)."),
    ("This month already has a consolidated e-invoice.", "Bulan ini sudah mempunyai e-invois disatukan."),
    ("There is nothing to report for this month.", "Tiada apa-apa untuk dilaporkan bagi bulan ini."),
    ("This receipt can't get an e-invoice.", "Resit ini tidak boleh mendapat e-invois."),
    ("This receipt was refunded in full.", "Resit ini telah dibayar balik sepenuhnya."),
    ("This month's sales have already been reported to LHDN in a consolidated e-invoice, so an individual e-invoice can't be issued any more.", "Jualan bulan ini sudah dilaporkan kepada LHDN dalam e-invois disatukan, jadi e-invois individu tidak boleh dikeluarkan lagi."),
    ("E-invoices can only be requested in the same calendar month as the purchase.", "E-invois hanya boleh dimohon dalam bulan kalendar yang sama dengan pembelian."),
    ("An e-invoice has already been requested for this receipt.", "E-invois sudah dimohon untuk resit ini."),
    ("Not found", "Tidak dijumpai"),
    ("Only draft or invalid e-invoices can be submitted.", "Hanya e-invois draf atau tidak sah boleh dihantar."),
    ("Fill in the e-invoice setup first.", "Lengkapkan tetapan e-invois dahulu."),
    ("The signing certificate can't be used: {}", "Sijil tandatangan tidak boleh digunakan: {}"),
    ("MyInvois didn't accept the submission: {}", "MyInvois tidak menerima penghantaran: {}"),
    ("MyInvois rejected the document: {}", "MyInvois menolak dokumen: {}"),
    ("MyInvois sent an unexpected answer. Try refreshing later.", "MyInvois memberi jawapan yang tidak dijangka. Cuba kemas kini kemudian."),
    ("This e-invoice hasn't been submitted yet.", "E-invois ini belum dihantar."),
    ("Only submitted or valid e-invoices can be refreshed.", "Hanya e-invois yang telah dihantar atau sah boleh dikemas kini."),
    ("Couldn't get the status from MyInvois: {}", "Tidak dapat mendapatkan status daripada MyInvois: {}"),
    ("Only a valid e-invoice can be cancelled, within 72 hours of validation.", "Hanya e-invois yang sah boleh dibatalkan, dalam tempoh 72 jam selepas pengesahan."),
    ("Give a reason for cancelling.", "Nyatakan sebab pembatalan."),
    ("MyInvois didn't cancel the e-invoice: {}", "MyInvois tidak membatalkan e-invois: {}"),
    ("QR code", "Kod QR"),
    ("Business registration number (BRN)", "Nombor pendaftaran perniagaan (BRN)"),
    ("MyKad / MyPR / MyKAS number", "Nombor MyKad / MyPR / MyKAS"),
    ("Passport number", "Nombor pasport"),
    ("MyTentera number", "Nombor MyTentera"),
    ("Sales tax", "Cukai jualan"),
    ("Service tax", "Cukai perkhidmatan"),
    ("Tourism tax", "Cukai pelancongan"),
    ("High-value goods tax", "Cukai barangan bernilai tinggi"),
    ("Sales tax on low value goods", "Cukai jualan barangan bernilai rendah"),
    ("Not Applicable", "Tidak Berkenaan"),
    ("Johor", "Johor"),
    ("Kedah", "Kedah"),
    ("Kelantan", "Kelantan"),
    ("Melaka", "Melaka"),
    ("Negeri Sembilan", "Negeri Sembilan"),
    ("Pahang", "Pahang"),
    ("Pulau Pinang", "Pulau Pinang"),
    ("Perak", "Perak"),
    ("Perlis", "Perlis"),
    ("Selangor", "Selangor"),
    ("Terengganu", "Terengganu"),
    ("Sabah", "Sabah"),
    ("Sarawak", "Sarawak"),
    ("Wilayah Persekutuan Kuala Lumpur", "Wilayah Persekutuan Kuala Lumpur"),
    ("Wilayah Persekutuan Labuan", "Wilayah Persekutuan Labuan"),
    ("Wilayah Persekutuan Putrajaya", "Wilayah Persekutuan Putrajaya"),
];
