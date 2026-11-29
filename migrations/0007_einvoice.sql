-- LHDN MyInvois e-invoicing (see docs/EINVOICE.md). API credentials and the signing certificate come from
-- environment variables only and are never stored here.

-- The business's taxpayer details as the e-invoice supplier. environment: sandbox | production.
-- id_type: BRN | NRIC | PASSPORT | ARMY. sst_no / ttx_no hold "NA" when not registered.
-- state_code: LHDN state code ("01" Johor ... "14" WP Kuala Lumpur ... "17" Not Applicable).
-- relaxation = 1: the interim relaxation period applies, so every sale may go into the consolidated e-invoice
-- (including single sales over RM10,000).
CREATE TABLE einvoice_settings (
    business_id INTEGER PRIMARY KEY REFERENCES businesses(id),
    environment TEXT NOT NULL DEFAULT 'sandbox',
    legal_name TEXT NOT NULL DEFAULT '',
    tin TEXT NOT NULL DEFAULT '',
    id_type TEXT NOT NULL DEFAULT 'BRN',
    id_number TEXT NOT NULL DEFAULT '',
    sst_no TEXT NOT NULL DEFAULT 'NA',
    ttx_no TEXT NOT NULL DEFAULT 'NA',
    msic_code TEXT NOT NULL DEFAULT '',
    activity TEXT NOT NULL DEFAULT '',
    address1 TEXT NOT NULL DEFAULT '',
    address2 TEXT NOT NULL DEFAULT '',
    address3 TEXT NOT NULL DEFAULT '',
    postcode TEXT NOT NULL DEFAULT '',
    city TEXT NOT NULL DEFAULT '',
    state_code TEXT NOT NULL DEFAULT '14',
    phone TEXT NOT NULL DEFAULT '',
    email TEXT NOT NULL DEFAULT '',
    relaxation INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL
);

-- LHDN tax type for each of the business's taxes: 01 sales tax, 02 service tax, 03 tourism tax,
-- 04 high-value goods tax, 05 sales tax on low value goods. Lines without tax use 06 (not applicable).
CREATE TABLE einvoice_tax_types (
    tax_id INTEGER PRIMARY KEY REFERENCES taxes(id) ON DELETE CASCADE,
    tax_type TEXT NOT NULL
);

-- E-invoices issued by the business.
-- kind: consolidated (buyer "General Public", one month) | individual (one receipt, a named buyer)
-- type_code: 01 invoice | 04 refund note. status: draft | submitted | valid | invalid | cancelled
-- model: the document content (buyer, lines, totals) as JSON; the UBL JSON sent to LHDN is rebuilt from it
-- at submission (issue time must be within 72 hours of submission) and kept in `json`.
-- Amounts are minor units: total_excl (excluding tax), tax, payable (including tax and rounding).
CREATE TABLE einvoice_documents (
    id INTEGER PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    kind TEXT NOT NULL,
    type_code TEXT NOT NULL DEFAULT '01',
    number TEXT NOT NULL,
    period TEXT,
    part INTEGER NOT NULL DEFAULT 1,
    receipt_id INTEGER REFERENCES receipts(id),
    environment TEXT NOT NULL DEFAULT 'sandbox',
    buyer_name TEXT NOT NULL DEFAULT '',
    total_excl INTEGER NOT NULL DEFAULT 0,
    tax INTEGER NOT NULL DEFAULT 0,
    payable INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'draft',
    model TEXT NOT NULL,
    json TEXT NOT NULL DEFAULT '',
    signed INTEGER NOT NULL DEFAULT 0,
    submission_uid TEXT,
    uuid TEXT,
    long_id TEXT,
    error TEXT NOT NULL DEFAULT '',
    created_by INTEGER REFERENCES employees(id),
    created_at INTEGER NOT NULL,
    submitted_at INTEGER,
    validated_at INTEGER,
    cancelled_at INTEGER,
    checked_at INTEGER
);
CREATE UNIQUE INDEX einvoice_documents_number ON einvoice_documents(business_id, number);
CREATE INDEX einvoice_documents_list ON einvoice_documents(business_id, created_at);
-- one active consolidated e-invoice (or refund note) per month and part
CREATE UNIQUE INDEX einvoice_documents_period ON einvoice_documents(business_id, period, type_code, part)
    WHERE kind = 'consolidated' AND status <> 'cancelled';
-- one active individual e-invoice per receipt (an invalid one can be corrected and requested again)
CREATE UNIQUE INDEX einvoice_documents_receipt ON einvoice_documents(business_id, receipt_id, type_code)
    WHERE kind = 'individual' AND status NOT IN ('cancelled', 'invalid');

-- Receipts covered by each document (sales in an invoice, refunds in a refund note).
CREATE TABLE einvoice_document_receipts (
    document_id INTEGER NOT NULL REFERENCES einvoice_documents(id) ON DELETE CASCADE,
    receipt_id INTEGER NOT NULL REFERENCES receipts(id),
    PRIMARY KEY (document_id, receipt_id)
);
CREATE INDEX einvoice_document_receipts_receipt ON einvoice_document_receipts(receipt_id);

-- Buyer request links printed as a QR code on receipts: /e/{token}. One per sale receipt.
-- attempts / window_start limit how often the request form can be sent for one receipt.
CREATE TABLE einvoice_requests (
    token TEXT PRIMARY KEY,
    business_id INTEGER NOT NULL REFERENCES businesses(id),
    receipt_id INTEGER NOT NULL UNIQUE REFERENCES receipts(id),
    created_at INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    window_start INTEGER NOT NULL DEFAULT 0
);
