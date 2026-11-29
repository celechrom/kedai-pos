-- Open tickets, tips, cash rounding, dining-option taxes, item images and tile shapes, report columns,
-- language.

-- Features and language. language: en | ms
ALTER TABLE businesses ADD COLUMN feat_open_tickets INTEGER NOT NULL DEFAULT 0;
ALTER TABLE businesses ADD COLUMN language TEXT NOT NULL DEFAULT 'en';

-- Cash rounding step in minor units (0 = none; 5 = nearest 0.05; 10, 50, 100).
-- Tips: when enabled, the POS offers the preset percentages (comma-separated, e.g. "10,15,20") and a custom amount.
ALTER TABLE payment_types ADD COLUMN rounding INTEGER NOT NULL DEFAULT 0;
ALTER TABLE payment_types ADD COLUMN tips_enabled INTEGER NOT NULL DEFAULT 0;
ALTER TABLE payment_types ADD COLUMN tips_presets TEXT NOT NULL DEFAULT '10,15,20';

-- tip: added by the customer on top of the total. rounding: signed cash-rounding adjustment.
-- Amount collected = total + tip + rounding. Reports keep net sales and taxes free of both.
ALTER TABLE receipts ADD COLUMN tip INTEGER NOT NULL DEFAULT 0;
ALTER TABLE receipts ADD COLUMN rounding INTEGER NOT NULL DEFAULT 0;

-- A tax is NOT charged when the ticket's dining option is listed here.
CREATE TABLE tax_dining_exempt (
    tax_id INTEGER NOT NULL REFERENCES taxes(id) ON DELETE CASCADE,
    dining_option_id INTEGER NOT NULL REFERENCES dining_options(id) ON DELETE CASCADE,
    PRIMARY KEY (tax_id, dining_option_id)
);

-- Saved ticket names offered when saving an open ticket (e.g. "Table 1").
CREATE TABLE predefined_tickets (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    store_id INTEGER NOT NULL REFERENCES stores(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    sort INTEGER NOT NULL DEFAULT 0
);

-- Tickets parked at the POS. payload is the POS's JSON ticket (lines, customer, discounts, dining option).
CREATE TABLE open_tickets (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    store_id INTEGER NOT NULL REFERENCES stores(id) ON DELETE CASCADE,
    device_id INTEGER REFERENCES pos_devices(id) ON DELETE SET NULL,
    employee_id INTEGER REFERENCES employees(id) ON DELETE SET NULL,
    name TEXT NOT NULL,
    comment TEXT NOT NULL DEFAULT '',
    payload TEXT NOT NULL,
    total INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

-- POS tile: colour + shape, or an uploaded image. shape: square | circle | hexagon | octagon
ALTER TABLE items ADD COLUMN shape TEXT NOT NULL DEFAULT 'square';
ALTER TABLE items ADD COLUMN use_image INTEGER NOT NULL DEFAULT 0;
CREATE TABLE item_images (
    item_id INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    content_type TEXT NOT NULL,
    data BLOB NOT NULL,
    updated_at INTEGER NOT NULL
);

-- Columns each employee chose to hide, per report (comma-separated column keys).
CREATE TABLE report_columns (
    employee_id INTEGER NOT NULL REFERENCES employees(id) ON DELETE CASCADE,
    report TEXT NOT NULL,
    hidden TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (employee_id, report)
);
