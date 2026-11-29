-- Retail: scale labels with the weight embedded in the barcode (EAN-13: "2" + 5-digit SKU + 5-digit grams + check digit).
ALTER TABLE businesses ADD COLUMN feat_weight_barcodes INTEGER NOT NULL DEFAULT 0;
