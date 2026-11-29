-- Kedai schema. Money is stored as integer minor units (cents/sen). Quantities are REAL so items sold by
-- weight work. Timestamps are unix seconds (UTC). Every business-owned table carries business_id.

CREATE TABLE businesses (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    country TEXT NOT NULL DEFAULT 'MY',
    currency_symbol TEXT NOT NULL DEFAULT 'RM',
    currency_decimals INTEGER NOT NULL DEFAULT 2,
    tz_offset_min INTEGER NOT NULL DEFAULT 480,
    loyalty_percent REAL NOT NULL DEFAULT 0,
    feat_shifts INTEGER NOT NULL DEFAULT 1,
    feat_timeclock INTEGER NOT NULL DEFAULT 1,
    feat_dining_options INTEGER NOT NULL DEFAULT 1,
    feat_low_stock_alerts INTEGER NOT NULL DEFAULT 1,
    feat_negative_stock_alerts INTEGER NOT NULL DEFAULT 1,
    receipt_header TEXT NOT NULL DEFAULT '',
    receipt_footer TEXT NOT NULL DEFAULT '',
    receipt_show_customer INTEGER NOT NULL DEFAULT 1,
    receipt_show_notes INTEGER NOT NULL DEFAULT 1,
    next_receipt_no INTEGER NOT NULL DEFAULT 1,
    next_doc_no INTEGER NOT NULL DEFAULT 1001,
    created_at INTEGER NOT NULL
);

-- permissions: comma-separated permission keys (see src/auth.rs PERMISSIONS)
CREATE TABLE roles (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    name TEXT NOT NULL,
    is_owner INTEGER NOT NULL DEFAULT 0,
    pos_access INTEGER NOT NULL DEFAULT 1,
    backoffice_access INTEGER NOT NULL DEFAULT 0,
    permissions TEXT NOT NULL DEFAULT ''
);

CREATE TABLE stores (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    name TEXT NOT NULL,
    address TEXT NOT NULL DEFAULT '',
    city TEXT NOT NULL DEFAULT '',
    region TEXT NOT NULL DEFAULT '',
    postcode TEXT NOT NULL DEFAULT '',
    phone TEXT NOT NULL DEFAULT '',
    description TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);

CREATE TABLE employees (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    role_id INTEGER NOT NULL REFERENCES roles(id),
    name TEXT NOT NULL,
    email TEXT,
    phone TEXT NOT NULL DEFAULT '',
    pin TEXT NOT NULL DEFAULT '',
    password_hash TEXT,
    is_owner INTEGER NOT NULL DEFAULT 0,
    all_stores INTEGER NOT NULL DEFAULT 1,
    active INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX employees_login_email ON employees(lower(email)) WHERE password_hash IS NOT NULL;

CREATE TABLE employee_stores (
    employee_id INTEGER NOT NULL REFERENCES employees(id) ON DELETE CASCADE,
    store_id INTEGER NOT NULL REFERENCES stores(id) ON DELETE CASCADE,
    PRIMARY KEY (employee_id, store_id)
);

CREATE TABLE sessions (
    token TEXT PRIMARY KEY,
    employee_id INTEGER NOT NULL REFERENCES employees(id) ON DELETE CASCADE,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);

CREATE TABLE pos_devices (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    store_id INTEGER NOT NULL REFERENCES stores(id),
    name TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

-- method: cash | card | check | other
CREATE TABLE payment_types (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    name TEXT NOT NULL,
    method TEXT NOT NULL DEFAULT 'other',
    sort INTEGER NOT NULL DEFAULT 0
);

-- kind: added (on top of price) | included (inside price). rate is a percentage, e.g. 6.0
CREATE TABLE taxes (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    name TEXT NOT NULL,
    rate REAL NOT NULL,
    kind TEXT NOT NULL DEFAULT 'added'
);

CREATE TABLE dining_options (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    store_id INTEGER NOT NULL REFERENCES stores(id),
    name TEXT NOT NULL,
    sort INTEGER NOT NULL DEFAULT 0,
    available INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE categories (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    name TEXT NOT NULL,
    color TEXT NOT NULL DEFAULT '#9e9e9e'
);

CREATE TABLE suppliers (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    name TEXT NOT NULL,
    contact TEXT NOT NULL DEFAULT '',
    email TEXT NOT NULL DEFAULT '',
    phone TEXT NOT NULL DEFAULT '',
    website TEXT NOT NULL DEFAULT '',
    address TEXT NOT NULL DEFAULT '',
    note TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);

-- sold_by: each | weight. Every item has at least one variant (a single default variant when it has no options).
CREATE TABLE items (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    category_id INTEGER REFERENCES categories(id) ON DELETE SET NULL,
    supplier_id INTEGER REFERENCES suppliers(id) ON DELETE SET NULL,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    sold_by TEXT NOT NULL DEFAULT 'each',
    track_stock INTEGER NOT NULL DEFAULT 0,
    is_composite INTEGER NOT NULL DEFAULT 0,
    color TEXT NOT NULL DEFAULT '#9e9e9e',
    option1 TEXT NOT NULL DEFAULT '',
    option2 TEXT NOT NULL DEFAULT '',
    option3 TEXT NOT NULL DEFAULT '',
    deleted INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

-- price NULL means variable price (entered at the POS)
CREATE TABLE variants (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    opt1 TEXT NOT NULL DEFAULT '',
    opt2 TEXT NOT NULL DEFAULT '',
    opt3 TEXT NOT NULL DEFAULT '',
    sku TEXT NOT NULL DEFAULT '',
    barcode TEXT NOT NULL DEFAULT '',
    price INTEGER,
    cost INTEGER NOT NULL DEFAULT 0,
    sort INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX variants_item ON variants(item_id);
CREATE UNIQUE INDEX variants_sku ON variants(business_id, sku) WHERE sku <> '';

-- Per-store availability, price override, stock level and stock thresholds.
CREATE TABLE variant_stores (
    variant_id INTEGER NOT NULL REFERENCES variants(id) ON DELETE CASCADE,
    store_id INTEGER NOT NULL REFERENCES stores(id) ON DELETE CASCADE,
    available INTEGER NOT NULL DEFAULT 1,
    price INTEGER,
    in_stock REAL NOT NULL DEFAULT 0,
    low_stock REAL,
    optimal_stock REAL,
    PRIMARY KEY (variant_id, store_id)
);

-- Components of a composite item variant.
CREATE TABLE composite_components (
    variant_id INTEGER NOT NULL REFERENCES variants(id) ON DELETE CASCADE,
    component_variant_id INTEGER NOT NULL REFERENCES variants(id),
    quantity REAL NOT NULL,
    PRIMARY KEY (variant_id, component_variant_id)
);

CREATE TABLE item_taxes (
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    tax_id INTEGER NOT NULL REFERENCES taxes(id) ON DELETE CASCADE,
    PRIMARY KEY (item_id, tax_id)
);

CREATE TABLE modifiers (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    name TEXT NOT NULL,
    sort INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE modifier_options (
    id INTEGER PRIMARY KEY,
    modifier_id INTEGER NOT NULL REFERENCES modifiers(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    price INTEGER NOT NULL DEFAULT 0,
    sort INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE item_modifiers (
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    modifier_id INTEGER NOT NULL REFERENCES modifiers(id) ON DELETE CASCADE,
    PRIMARY KEY (item_id, modifier_id)
);

-- kind: percent (value = percentage, e.g. 10.0) | amount (value = minor units)
CREATE TABLE discounts (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    name TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT 'percent',
    value REAL NOT NULL DEFAULT 0,
    restricted INTEGER NOT NULL DEFAULT 0
);

-- points are stored in minor units of currency (1 point = 1 sen/cent)
CREATE TABLE customers (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    name TEXT NOT NULL,
    email TEXT NOT NULL DEFAULT '',
    phone TEXT NOT NULL DEFAULT '',
    address TEXT NOT NULL DEFAULT '',
    city TEXT NOT NULL DEFAULT '',
    region TEXT NOT NULL DEFAULT '',
    postcode TEXT NOT NULL DEFAULT '',
    code TEXT NOT NULL DEFAULT '',
    note TEXT NOT NULL DEFAULT '',
    points INTEGER NOT NULL DEFAULT 0,
    visits INTEGER NOT NULL DEFAULT 0,
    total_spent INTEGER NOT NULL DEFAULT 0,
    first_visit INTEGER,
    last_visit INTEGER,
    created_at INTEGER NOT NULL
);

-- ===== Inventory documents =====
-- status: draft | pending | partial | closed
CREATE TABLE purchase_orders (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    number INTEGER NOT NULL,
    supplier_id INTEGER NOT NULL REFERENCES suppliers(id),
    store_id INTEGER NOT NULL REFERENCES stores(id),
    status TEXT NOT NULL DEFAULT 'draft',
    expected_on TEXT NOT NULL DEFAULT '',
    notes TEXT NOT NULL DEFAULT '',
    created_by INTEGER REFERENCES employees(id),
    created_at INTEGER NOT NULL,
    closed_at INTEGER
);
CREATE TABLE purchase_order_lines (
    id INTEGER PRIMARY KEY,
    po_id INTEGER NOT NULL REFERENCES purchase_orders(id) ON DELETE CASCADE,
    variant_id INTEGER NOT NULL REFERENCES variants(id),
    quantity REAL NOT NULL,
    received REAL NOT NULL DEFAULT 0,
    cost INTEGER NOT NULL DEFAULT 0
);

-- status: draft | in_transit | received
CREATE TABLE transfer_orders (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    number INTEGER NOT NULL,
    from_store_id INTEGER NOT NULL REFERENCES stores(id),
    to_store_id INTEGER NOT NULL REFERENCES stores(id),
    status TEXT NOT NULL DEFAULT 'draft',
    notes TEXT NOT NULL DEFAULT '',
    created_by INTEGER REFERENCES employees(id),
    created_at INTEGER NOT NULL,
    received_at INTEGER
);
CREATE TABLE transfer_order_lines (
    id INTEGER PRIMARY KEY,
    transfer_id INTEGER NOT NULL REFERENCES transfer_orders(id) ON DELETE CASCADE,
    variant_id INTEGER NOT NULL REFERENCES variants(id),
    quantity REAL NOT NULL
);

-- reason: receive | loss | damage | count
CREATE TABLE stock_adjustments (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    number INTEGER NOT NULL,
    store_id INTEGER NOT NULL REFERENCES stores(id),
    reason TEXT NOT NULL,
    notes TEXT NOT NULL DEFAULT '',
    created_by INTEGER REFERENCES employees(id),
    created_at INTEGER NOT NULL
);
CREATE TABLE stock_adjustment_lines (
    id INTEGER PRIMARY KEY,
    adjustment_id INTEGER NOT NULL REFERENCES stock_adjustments(id) ON DELETE CASCADE,
    variant_id INTEGER NOT NULL REFERENCES variants(id),
    quantity_change REAL NOT NULL,
    cost INTEGER NOT NULL DEFAULT 0,
    stock_after REAL NOT NULL DEFAULT 0
);

-- kind: full | partial ; status: in_progress | completed
CREATE TABLE inventory_counts (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    number INTEGER NOT NULL,
    store_id INTEGER NOT NULL REFERENCES stores(id),
    kind TEXT NOT NULL DEFAULT 'full',
    status TEXT NOT NULL DEFAULT 'in_progress',
    notes TEXT NOT NULL DEFAULT '',
    created_by INTEGER REFERENCES employees(id),
    created_at INTEGER NOT NULL,
    completed_at INTEGER
);
CREATE TABLE inventory_count_lines (
    id INTEGER PRIMARY KEY,
    count_id INTEGER NOT NULL REFERENCES inventory_counts(id) ON DELETE CASCADE,
    variant_id INTEGER NOT NULL REFERENCES variants(id),
    expected REAL NOT NULL DEFAULT 0,
    counted REAL
);

-- kind: production | disassembly
CREATE TABLE productions (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    number INTEGER NOT NULL,
    store_id INTEGER NOT NULL REFERENCES stores(id),
    kind TEXT NOT NULL DEFAULT 'production',
    notes TEXT NOT NULL DEFAULT '',
    created_by INTEGER REFERENCES employees(id),
    created_at INTEGER NOT NULL
);
CREATE TABLE production_lines (
    id INTEGER PRIMARY KEY,
    production_id INTEGER NOT NULL REFERENCES productions(id) ON DELETE CASCADE,
    variant_id INTEGER NOT NULL REFERENCES variants(id),
    quantity REAL NOT NULL
);

-- Every stock change, from any source. reason: sale | refund | receive | transfer_out | transfer_in |
-- loss | damage | count | production | disassembly | edit
CREATE TABLE stock_movements (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    store_id INTEGER NOT NULL REFERENCES stores(id),
    variant_id INTEGER NOT NULL REFERENCES variants(id),
    employee_id INTEGER REFERENCES employees(id),
    reason TEXT NOT NULL,
    ref_kind TEXT NOT NULL DEFAULT '',
    ref_id INTEGER,
    quantity_change REAL NOT NULL,
    stock_after REAL NOT NULL,
    cost INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);
CREATE INDEX stock_movements_lookup ON stock_movements(business_id, created_at);

-- ===== Sales =====
CREATE TABLE shifts (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    store_id INTEGER NOT NULL REFERENCES stores(id),
    device_id INTEGER REFERENCES pos_devices(id),
    opened_by INTEGER NOT NULL REFERENCES employees(id),
    closed_by INTEGER REFERENCES employees(id),
    opened_at INTEGER NOT NULL,
    closed_at INTEGER,
    starting_cash INTEGER NOT NULL DEFAULT 0,
    actual_cash INTEGER
);
-- kind: pay_in | pay_out
CREATE TABLE shift_cash_moves (
    id INTEGER PRIMARY KEY,
    shift_id INTEGER NOT NULL REFERENCES shifts(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    amount INTEGER NOT NULL,
    comment TEXT NOT NULL DEFAULT '',
    employee_id INTEGER REFERENCES employees(id),
    created_at INTEGER NOT NULL
);

-- kind: sale | refund. All amounts are positive; refunds are subtracted in reports.
-- gross = sum of line gross; discount = all discounts incl. redeemed points; net = gross - discount;
-- tax_added = taxes charged on top; tax_included = taxes inside prices; total = net + tax_added (amount paid)
CREATE TABLE receipts (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    number TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT 'sale',
    refund_of INTEGER REFERENCES receipts(id),
    store_id INTEGER NOT NULL REFERENCES stores(id),
    device_id INTEGER REFERENCES pos_devices(id),
    employee_id INTEGER NOT NULL REFERENCES employees(id),
    customer_id INTEGER REFERENCES customers(id),
    dining_option_id INTEGER REFERENCES dining_options(id),
    shift_id INTEGER REFERENCES shifts(id),
    created_at INTEGER NOT NULL,
    gross INTEGER NOT NULL DEFAULT 0,
    discount INTEGER NOT NULL DEFAULT 0,
    net INTEGER NOT NULL DEFAULT 0,
    tax_added INTEGER NOT NULL DEFAULT 0,
    tax_included INTEGER NOT NULL DEFAULT 0,
    total INTEGER NOT NULL DEFAULT 0,
    cost INTEGER NOT NULL DEFAULT 0,
    points_earned INTEGER NOT NULL DEFAULT 0,
    points_redeemed INTEGER NOT NULL DEFAULT 0,
    note TEXT NOT NULL DEFAULT '',
    cancelled INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX receipts_lookup ON receipts(business_id, created_at);

CREATE TABLE receipt_lines (
    id INTEGER PRIMARY KEY,
    receipt_id INTEGER NOT NULL REFERENCES receipts(id) ON DELETE CASCADE,
    variant_id INTEGER NOT NULL REFERENCES variants(id),
    item_id INTEGER NOT NULL REFERENCES items(id),
    category_id INTEGER,
    name TEXT NOT NULL,
    variant_name TEXT NOT NULL DEFAULT '',
    quantity REAL NOT NULL,
    unit_price INTEGER NOT NULL,
    gross INTEGER NOT NULL,
    discount INTEGER NOT NULL DEFAULT 0,
    net INTEGER NOT NULL,
    tax INTEGER NOT NULL DEFAULT 0,
    cost INTEGER NOT NULL DEFAULT 0,
    refunded_qty REAL NOT NULL DEFAULT 0,
    note TEXT NOT NULL DEFAULT ''
);
CREATE TABLE receipt_line_modifiers (
    id INTEGER PRIMARY KEY,
    receipt_id INTEGER NOT NULL REFERENCES receipts(id) ON DELETE CASCADE,
    line_id INTEGER NOT NULL REFERENCES receipt_lines(id) ON DELETE CASCADE,
    modifier_id INTEGER,
    option_id INTEGER,
    name TEXT NOT NULL,
    amount INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE receipt_discounts (
    id INTEGER PRIMARY KEY,
    receipt_id INTEGER NOT NULL REFERENCES receipts(id) ON DELETE CASCADE,
    discount_id INTEGER,
    name TEXT NOT NULL,
    amount INTEGER NOT NULL
);
CREATE TABLE receipt_taxes (
    id INTEGER PRIMARY KEY,
    receipt_id INTEGER NOT NULL REFERENCES receipts(id) ON DELETE CASCADE,
    tax_id INTEGER,
    name TEXT NOT NULL,
    rate REAL NOT NULL,
    kind TEXT NOT NULL,
    taxable INTEGER NOT NULL,
    amount INTEGER NOT NULL
);
CREATE TABLE receipt_payments (
    id INTEGER PRIMARY KEY,
    receipt_id INTEGER NOT NULL REFERENCES receipts(id) ON DELETE CASCADE,
    payment_type_id INTEGER,
    name TEXT NOT NULL,
    method TEXT NOT NULL,
    amount INTEGER NOT NULL
);

CREATE TABLE timecards (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    employee_id INTEGER NOT NULL REFERENCES employees(id) ON DELETE CASCADE,
    store_id INTEGER NOT NULL REFERENCES stores(id),
    clock_in INTEGER NOT NULL,
    clock_out INTEGER
);

-- ===== Integrations =====
CREATE TABLE api_tokens (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    name TEXT NOT NULL,
    token TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER
);

-- event: receipts.created | customers.updated | items.updated | inventory.updated
CREATE TABLE webhooks (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    event TEXT NOT NULL,
    url TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    last_status TEXT NOT NULL DEFAULT '',
    last_at INTEGER,
    created_at INTEGER NOT NULL
);
