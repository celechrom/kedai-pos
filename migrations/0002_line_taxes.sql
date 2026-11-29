-- Per-line tax breakdown, so partial refunds reverse exactly the taxes charged on the refunded lines.
-- receipt_taxes (per receipt, per tax) stays the source for reports; it equals the sum of these rows.
CREATE TABLE receipt_line_taxes (
    id INTEGER PRIMARY KEY,
    receipt_id INTEGER NOT NULL REFERENCES receipts(id) ON DELETE CASCADE,
    line_id INTEGER NOT NULL REFERENCES receipt_lines(id) ON DELETE CASCADE,
    tax_id INTEGER,
    name TEXT NOT NULL,
    rate REAL NOT NULL,
    kind TEXT NOT NULL,
    taxable INTEGER NOT NULL,
    amount INTEGER NOT NULL
);
CREATE INDEX receipt_line_taxes_line ON receipt_line_taxes(line_id);
