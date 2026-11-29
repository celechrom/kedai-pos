//! Translations. The English text is the key. Each module keeps its own Malay table:
//!
//! ```ignore
//! pub const MS: crate::i18n::Dict = &[("Item list", "Senarai item"), ("Delete this item?", "Padam item ini?")];
//! ```
//!
//! and screens write `ctx.t("Item list")` for fixed text, or `ctx.tf("{} isn't sold here.", &[&name])` for text
//! with values (`{}` placeholders are filled in order after translating). Missing translations fall back to
//! English, so untranslated text never breaks a page.

use std::{collections::HashMap, fmt::Display, sync::OnceLock};

pub type Dict = &'static [(&'static str, &'static str)];

pub const LANGUAGES: &[(&str, &str)] = &[("en", "English"), ("ms", "Bahasa Melayu")];

fn tables() -> [Dict; 16] {
    [
        crate::ui::MS,
        crate::auth::MS,
        crate::error::MS,
        crate::routes::settings::MS,
        crate::routes::items::MS,
        crate::routes::inventory::MS,
        crate::routes::employees::MS,
        crate::routes::customers::MS,
        crate::routes::reports::MS,
        crate::routes::integrations::MS,
        crate::routes::pos::MS,
        crate::routes::pos::MS_CLIENT,
        crate::sales::MS,
        crate::einvoice::MS,
        crate::routes::einvoice::MS,
        COMMON,
    ]
}

/// Words used everywhere.
const COMMON: Dict = &[
    ("Save", "Simpan"),
    ("Cancel", "Batal"),
    ("Delete", "Padam"),
    ("Edit", "Sunting"),
    ("Close", "Tutup"),
    ("Back", "Kembali"),
    ("Search", "Cari"),
    ("Filter", "Tapis"),
    ("Apply", "Guna"),
    ("Name", "Nama"),
    ("Store", "Kedai"),
    ("All stores", "Semua kedai"),
    ("Employee", "Pekerja"),
    ("All employees", "Semua pekerja"),
    ("Date", "Tarikh"),
    ("From", "Dari"),
    ("To", "Hingga"),
    ("Total", "Jumlah"),
    ("Status", "Status"),
    ("Yes", "Ya"),
    ("No", "Tidak"),
    ("Export CSV", "Eksport CSV"),
    ("Download CSV", "Muat turun CSV"),
    ("Print", "Cetak"),
    ("Notes", "Nota"),
    ("Note", "Nota"),
    ("Quantity", "Kuantiti"),
    ("Price", "Harga"),
    ("Cost", "Kos"),
    ("Item", "Item"),
    ("Items", "Item"),
    ("Category", "Kategori"),
    ("Supplier", "Pembekal"),
    ("Customer", "Pelanggan"),
    ("Phone", "Telefon"),
    ("Email", "E-mel"),
    ("Address", "Alamat"),
    ("Done", "Selesai"),
    ("Previous", "Sebelumnya"),
    ("Next", "Seterusnya"),
    ("Page", "Halaman"),
];

tokio::task_local! {
    /// The language of the current request, set by the language middleware in `routes::router`.
    pub static LANG: String;
}

/// Language of the current request ("en" outside a request).
pub fn current() -> String {
    LANG.try_with(|l| l.clone()).unwrap_or_else(|_| "en".into())
}

/// Translate fixed text into the current request's language. For helpers that don't have a `Ctx`.
pub fn t(s: &'static str) -> &'static str {
    LANG.try_with(|l| tr(l, s)).unwrap_or(s)
}

/// Template version of [`t`].
pub fn tf(template: &'static str, args: &[&dyn Display]) -> String {
    trf(&current(), template, args)
}

static MS_MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();

fn ms() -> &'static HashMap<&'static str, &'static str> {
    MS_MAP.get_or_init(|| tables().iter().flat_map(|t| t.iter().copied()).collect())
}

/// Translate fixed text for a language code ("en" | "ms").
pub fn tr(lang: &str, s: &'static str) -> &'static str {
    if lang == "ms" {
        ms().get(s).copied().unwrap_or(s)
    } else {
        s
    }
}

/// Translate a template, then fill `{}` placeholders in order.
pub fn trf(lang: &str, template: &'static str, args: &[&dyn Display]) -> String {
    let t = tr(lang, template);
    let mut out = String::with_capacity(t.len() + 16);
    let mut it = args.iter();
    let mut rest = t;
    while let Some(i) = rest.find("{}") {
        out.push_str(&rest[..i]);
        match it.next() {
            Some(a) => out.push_str(&a.to_string()),
            None => out.push_str("{}"),
        }
        rest = &rest[i + 2..];
    }
    out.push_str(rest);
    out
}

/// All translations for the browser (the POS script), as a JSON object for the current language.
pub fn client_table(lang: &str, keys: Dict) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    if lang == "ms" {
        for (en, _) in keys {
            m.insert((*en).to_string(), serde_json::Value::String(tr(lang, en).to_string()));
        }
    }
    serde_json::Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn falls_back_and_formats() {
        assert_eq!(tr("ms", "Save"), "Simpan");
        assert_eq!(tr("en", "Save"), "Save");
        assert_eq!(tr("ms", "Something untranslated"), "Something untranslated");
        assert_eq!(trf("en", "{} of {}", &[&1, &"two"]), "1 of two");
    }

    #[test]
    fn no_key_has_two_different_translations() {
        let mut seen: HashMap<&str, &str> = HashMap::new();
        let mut clashes = Vec::new();
        for t in tables() {
            for (en, ms) in t.iter() {
                if let Some(prev) = seen.insert(en, ms) {
                    if prev != *ms {
                        clashes.push(format!("{en:?}: {prev:?} vs {ms:?}"));
                    }
                }
            }
        }
        assert!(clashes.is_empty(), "same English key translated differently:\n{}", clashes.join("\n"));
    }

    #[test]
    fn tables_have_no_blank_entries() {
        for t in tables() {
            for (en, ms) in t.iter() {
                assert!(!en.trim().is_empty() && !ms.trim().is_empty(), "blank translation for {en:?}");
            }
        }
    }
}
