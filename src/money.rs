//! Money is i64 minor units (sen/cents). Quantities are f64 (items can be sold by weight).

fn group(int_part: u64) -> String {
    let s = int_part.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// "1,234.50" (no currency symbol). Negative values get a leading minus.
pub fn fmt_amount(minor: i64, decimals: u32) -> String {
    let neg = minor < 0;
    let abs = minor.unsigned_abs();
    let div = 10u64.pow(decimals);
    let int_part = abs / div;
    let frac = abs % div;
    let mut s = group(int_part);
    if decimals > 0 {
        s.push('.');
        s.push_str(&format!("{:0width$}", frac, width = decimals as usize));
    }
    if neg {
        format!("-{s}")
    } else {
        s
    }
}

/// "RM1,234.50" / "-RM3.00"
pub fn fmt_money(minor: i64, symbol: &str, decimals: u32) -> String {
    let a = fmt_amount(minor.abs(), decimals);
    if minor < 0 {
        format!("-{symbol}{a}")
    } else {
        format!("{symbol}{a}")
    }
}

/// Parses "12", "12.5", "1,234.50", "-3" into minor units. Empty or invalid input gives None.
pub fn parse_money(s: &str, decimals: u32) -> Option<i64> {
    let t: String = s.trim().chars().filter(|c| *c != ',' && !c.is_whitespace()).collect();
    if t.is_empty() {
        return None;
    }
    let (neg, t) = match t.strip_prefix('-') {
        Some(r) => (true, r.to_string()),
        None => (false, t),
    };
    let mut parts = t.splitn(2, '.');
    let ip = parts.next()?;
    let fp = parts.next().unwrap_or("");
    if ip.is_empty() && fp.is_empty() {
        return None;
    }
    if !ip.chars().all(|c| c.is_ascii_digit()) || !fp.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let int_v: i64 = if ip.is_empty() { 0 } else { ip.parse().ok()? };
    let d = decimals as usize;
    let mut frac = fp.to_string();
    if frac.len() > d {
        // round half up on the first dropped digit
        let round_up = frac.as_bytes()[d] >= b'5';
        frac.truncate(d);
        let mut v = int_v * 10i64.pow(decimals) + if d > 0 { frac.parse::<i64>().unwrap_or(0) } else { 0 };
        if round_up {
            v += 1;
        }
        return Some(if neg { -v } else { v });
    }
    while frac.len() < d {
        frac.push('0');
    }
    let frac_v: i64 = if d > 0 { frac.parse().ok()? } else { 0 };
    let v = int_v.checked_mul(10i64.pow(decimals))?.checked_add(frac_v)?;
    Some(if neg { -v } else { v })
}

/// Quantity with up to 3 decimals, trailing zeros removed: 2 -> "2", 1.25 -> "1.25", 0.3333 -> "0.333".
pub fn fmt_qty(q: f64) -> String {
    let s = format!("{:.3}", q);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.to_string() }
}

pub fn parse_qty(s: &str) -> Option<f64> {
    let t = s.trim().replace(',', "");
    if t.is_empty() {
        return None;
    }
    t.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Percentage with up to 2 decimals: 6 -> "6", 7.5 -> "7.5".
pub fn fmt_pct(p: f64) -> String {
    let s = format!("{:.2}", p);
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Round a float amount of minor units to the nearest integer.
pub fn round(v: f64) -> i64 {
    v.round() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(fmt_amount(123456, 2), "1,234.56");
        assert_eq!(fmt_amount(5, 2), "0.05");
        assert_eq!(fmt_money(-300, "RM", 2), "-RM3.00");
        assert_eq!(fmt_amount(1000, 0), "1,000");
        assert_eq!(fmt_qty(2.0), "2");
        assert_eq!(fmt_qty(1.25), "1.25");
    }

    #[test]
    fn parses() {
        assert_eq!(parse_money("12", 2), Some(1200));
        assert_eq!(parse_money("12.5", 2), Some(1250));
        assert_eq!(parse_money("1,234.56", 2), Some(123456));
        assert_eq!(parse_money("0.125", 2), Some(13));
        assert_eq!(parse_money("-3", 2), Some(-300));
        assert_eq!(parse_money("abc", 2), None);
        assert_eq!(parse_money("", 2), None);
    }
}
