-- Offline till: sales made without internet are queued in the browser and synced later.
-- client_uuid makes syncing idempotent (a retried upload never creates a second receipt).
ALTER TABLE receipts ADD COLUMN client_uuid TEXT;
ALTER TABLE receipts ADD COLUMN offline INTEGER NOT NULL DEFAULT 0;
CREATE UNIQUE INDEX receipts_client_uuid ON receipts(business_id, client_uuid) WHERE client_uuid IS NOT NULL;

-- Payment references: card terminal approval code, DuitNow transaction reference, etc.
ALTER TABLE receipt_payments ADD COLUMN reference TEXT NOT NULL DEFAULT '';

-- DuitNow (or any) static QR shown on the till when that payment type is chosen. method 'qr'.
CREATE TABLE payment_qr (
    payment_type_id INTEGER PRIMARY KEY REFERENCES payment_types(id) ON DELETE CASCADE,
    content_type TEXT NOT NULL,
    data BLOB NOT NULL,
    updated_at INTEGER NOT NULL
);
