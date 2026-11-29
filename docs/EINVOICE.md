# LHDN MyInvois e-invoicing in Sini Mart

This note covers what Sini Mart does for Malaysian e-invoicing, the rules it follows and where they come from,
and the points where the official material is ambiguous. Research done on 29 November 2026. The code is in
`src/einvoice.rs` (documents, signature, API client, consolidation plan, request links) and
`src/routes/einvoice.rs` (screens). The tables are in `migrations/0007_einvoice.sql`.

## What Sini Mart does

| Screen | Path | Permission |
|---|---|---|
| E-invoice list (consolidated, individual, refund notes; status, UUID, validation link) | `/einvoice` | `reports` |
| Monthly consolidated e-invoice: preview and create | `/einvoice/consolidate?month=YYYY-MM` | `reports` |
| Document detail: submit, refresh status, cancel (72 h), delete draft/invalid, JSON view and download | `/einvoice/{id}` | `reports` |
| One receipt: its e-invoice, the buyer's QR link, and a staff form to issue an individual e-invoice | `/einvoice/receipts/{id}` | `reports` |
| Taxpayer details, tax type mapping, connection status, "Test connection" | `/einvoice/setup` | `settings` |
| Public buyer request page (no sign-in), reached from the QR code on the receipt | `/e/{token}` | none |

The monthly flow:

1. Sales happen at the POS as usual. Each receipt can carry a QR code to `/e/{token}`. The lead prints it by
   calling `einvoice::receipt_request_url(db, business_id, receipt_id)` and `einvoice::qr_svg(&url)`.
2. A buyer who wants their own e-invoice scans it during the month of purchase and enters their details. Sini Mart
   creates an individual e-invoice for that receipt. If the server has MyInvois credentials it submits it at once.
   Otherwise the e-invoice is kept as a draft for the shop to submit.
3. After the month ends (due within 7 days), the owner opens the preview for that month and creates the drafts:
   - the consolidated e-invoice for every other sale,
   - a consolidated refund note for refunds of sales reported in earlier months,
   - a refund note for each refund of a sale that had its own e-invoice.

   They submit each one, refresh its status, and get the validation link.

## Configuration (environment only)

Credentials are read from the environment on every use. They are never stored in the database, never logged,
and never shown. The setup page only says whether each one is set.

| Variable | Meaning |
|---|---|
| `MYINVOIS_CLIENT_ID`, `MYINVOIS_CLIENT_SECRET` | ERP client credentials issued by LHDN for the taxpayer (sandbox and production credentials differ) |
| `MYINVOIS_CERT_PATH` | Signing certificate: a `.p12`/`.pfx`, or a PEM file with the certificate and an unencrypted RSA key. Without it, documents go out as version 1.0 with no signature (see the ambiguities below). |
| `MYINVOIS_CERT_PASSWORD` | Password of the `.p12` |
| `PUBLIC_URL` | Base URL used in the receipt QR links, e.g. `https://pos.example.com` |
| `MYINVOIS_API_BASE`, `MYINVOIS_IDENTITY_BASE` | Overrides for tests. The defaults come from the environment chosen in the setup: sandbox `https://preprod-api.myinvois.hasil.gov.my` for both; production `https://api.myinvois.hasil.gov.my` for both |
| `MYINVOIS_PORTAL_BASE` | Override of the validation portal: sandbox `https://preprod.myinvois.hasil.gov.my`, production `https://myinvois.hasil.gov.my` |

The taxpayer details (TIN, ID type and number, SST and tourism tax registration or `NA`, MSIC code and activity,
address with state code, phone, email, sandbox or production) are kept in `einvoice_settings`. Each Sini Mart tax
is mapped to an LHDN tax type (01 sales tax, 02 service tax, ...) in `einvoice_tax_types`. The default mapping is
guessed from the tax's name. Lines without tax are reported as type 06, "Not Applicable".

## Who must e-invoice in 2026 (implementation timeline)

From the e-Invoice Guideline v4.8 (30 August 2026), §1.5 and §1.6, and the Specific Guideline v4.9
(7 September 2026), §16:

| Phase | Annual turnover or revenue | Mandatory from | Interim relaxation period |
|---|---|---|---|
| 1 | more than RM100 million | 1 Aug 2024 | to 31 Jan 2025 |
| 2 | more than RM25m, up to RM100m | 1 Jan 2025 | to 30 Jun 2025 |
| 3 | more than RM5m, up to RM25m | 1 Jul 2025 | to 31 Dec 2025 |
| 4 | up to RM5m | 1 Jan 2026 (or 1 Jul 2026, see below) | until 31 Dec 2027 |

- **Exemption:** taxpayers with annual turnover or revenue **below RM3,000,000** don't have to issue e-invoices
  (Guideline v4.8 §1.6.1(e)). The threshold was RM150,000 originally, RM500,000 from June 2025, and RM1,000,000 in
  v4.6 (7 Dec 2025). So in practice Phase 4 now covers RM3m to RM5m.
- **New businesses** that started in 2023–2025 with turnover of at least RM3m start on 1 July 2026. A business
  starting in 2026 starts on 1 July 2026 or when it begins operating. One that stays under RM3m starts on 1 January
  of the second year after the year it reaches RM3m.
- **How turnover is measured:** from the FY2022 audited accounts, or the YA2022 tax return. Later changes don't move
  the date.
- **What the relaxation allows** (§16.2 and §16.3):
  - consolidate everything, including the §3.7 activities and single sales over RM10,000;
  - write anything in the line description;
  - refuse individual e-invoices even when a buyer asks;
  - no prosecution under s.120 ITA for non-compliance, as long as consolidated e-invoices are issued.
- Sini Mart's "interim relaxation" setting only lifts the RM10,000 block. Buyers can still ask for their own
  e-invoice, which is more than the relaxation requires.
- **Ambiguous:** news reports disagree with the guideline.
  - [FMT, 5 Jan 2026](https://www.freemalaysiatoday.com/category/nation/2026/01/05/govt-to-postpone-e-invoicing-for-companies-earning-up-to-rm5mil-by-another-year)
    reported the Prime Minister postponing mandatory e-invoicing for RM1m–RM5m businesses "by another year".
  - Later reports, citing an April 2026 announcement, say the change was a relaxation extended to 31 Dec 2027.
  - The official guideline keeps 1 Jan 2026 as the date and extends the relaxation to 31 Dec 2027.
  - LHDN's timeline page (updated 30 Aug 2026) agrees with the guideline.

## The document (e-invoice v1.1, UBL 2.1 JSON)

Field reference: [Invoice v1.1](https://sdk.myinvois.hasil.gov.my/documents/invoice-v1-1/). Sini Mart builds the
JSON itself (`einvoice::J`), keeping keys in order and numbers in their shortest form, so the text that is hashed
is exactly the text that is sent. Every value uses the UBL JSON form `[{"_": value, "attribute": "..."}]`. The
root object is `{"_D": "...Invoice-2", "_A": "...CommonAggregateComponents-2", "_B": "...CommonBasicComponents-2",
"Invoice": [{...}]}`.

`Invoice[0]` contains, in order:

- **Header:**
  - `ID`, the number: `CON-2026-10`, `CON-2026-10-P2`, `CRN-2026-10`, `INV-<receipt>`, `RN-<refund receipt>`.
  - `IssueDate` and `IssueTime`, set to the current UTC time **at submission**. The FAQ says documents older than
    72 hours are refused.
  - `InvoiceTypeCode`: 01 invoice or 04 refund note, with `listVersionID` "1.1" (signed) or "1.0".
  - `DocumentCurrencyCode` and `TaxCurrencyCode`: always `MYR`.
- **Consolidated documents only:** `InvoicePeriod` with the first and last day of the month and "Monthly".
- **Refund notes only:** `BillingReference[].InvoiceDocumentReference` with the earlier document's `ID` and `UUID`.
  Both are "NA" when the sale was never e-invoiced.
- **`AccountingSupplierParty`:**
  - `IndustryClassificationCode`: the MSIC code, with `name` set to the activity;
  - `PartyIdentification`: TIN, BRN/NRIC/PASSPORT/ARMY, SST, TTX;
  - `PostalAddress`: `CityName`, `PostalZone`, `CountrySubentityCode` (state code), `AddressLine[]`,
    `Country.IdentificationCode` (`MYS`, listID ISO3166-1, listAgencyID 6);
  - `PartyLegalEntity.RegistrationName`;
  - `Contact.Telephone` (E.164, e.g. `+60312345678`) and `Contact.ElectronicMail`.
- **`AccountingCustomerParty`:** the same structure, without MSIC or TTX. For consolidated documents it holds the
  "General Public" values below.
- **`PaymentMeans.PaymentMeansCode`** (individual only): 01 cash, 02 cheque, 04 card, 06 e-wallet (DuitNow QR),
  08 other. It is taken from the receipt's largest payment.
- **`TaxTotal`:** `TaxAmount` and one `TaxSubtotal` per tax type, each with `TaxableAmount`, `TaxAmount` and
  `TaxCategory.ID`, plus `TaxScheme.ID` "OTH" (schemeID "UN/ECE 5153", schemeAgencyID "6").
- **`LegalMonetaryTotal`:** `LineExtensionAmount` = `TaxExclusiveAmount` = sum of the lines; `TaxInclusiveAmount`;
  `PayableRoundingAmount` (cash rounding, when not zero); `PayableAmount`.
- **`InvoiceLine[]`:**
  - `ID`, `InvoicedQuantity` with `unitCode` (C62 each, KGM for items sold by weight), and `LineExtensionAmount`
    (excluding tax);
  - an `AllowanceCharge` for the line's discount;
  - `TaxTotal` with one `TaxSubtotal` per tax, each with `Percent`;
  - `Item`: `CommodityClassification.ItemClassificationCode` (listID CLASS: 004 for consolidated documents, 022
    "Others" for individual ones) and `Description`;
  - `Price.PriceAmount` and `ItemPriceExtension.Amount` (the subtotal before discount).

How receipt amounts are mapped:

- **Taxes inside the price** ("included") are taken out, so every amount is shown excluding tax. The line discount
  is scaled the same way.
- **Cash rounding** becomes `PayableRoundingAmount`. **Tips** are left out because they aren't a sale. *(This is an
  interpretation.)*

Code lists used:
- [classification codes](https://sdk.myinvois.hasil.gov.my/codes/classification-codes/) (004 consolidated, 022 others)
- [tax types](https://sdk.myinvois.hasil.gov.my/codes/tax-types/) (01–06, E)
- [payment methods](https://sdk.myinvois.hasil.gov.my/codes/payment-methods/)
- [state codes](https://sdk.myinvois.hasil.gov.my/codes/state-codes/) (01–16, 17 Not Applicable)

## Digital signature (v1.1)

Source: [Signature Creation (JSON)](https://sdk.myinvois.hasil.gov.my/signature-creation-json/) and
[Signature Creation](https://sdk.myinvois.hasil.gov.my/signature-creation/). Sini Mart (`sign_document`):

1. Builds the document without `UBLExtensions` and `Signature`, minified, with keys in a fixed order.
2. **DocDigest** = base64(SHA-256(UTF-8 bytes of that text)).
3. **SignatureValue** = base64(RSA PKCS#1 v1.5 signature with SHA-256 over the same bytes). The SDK's pseudo code
   calls `SignHash` on the document hash.
4. **CertDigest** = base64(SHA-256(certificate DER)).
5. **SignedProperties** holds `SigningTime` (UTC), `SigningCertificate.Cert.CertDigest` (DigestMethod
   `http://www.w3.org/2001/04/xmlenc#sha256`, DigestValue) and `IssuerSerial` (`X509IssuerName`, and
   `X509SerialNumber` in decimal).
6. **PropsDigest** = base64(SHA-256 of the minified `{"Target":"signature","SignedProperties":[{...}]}`).
   A unit test reproduces the SDK's published sample digest `Rzuzz+70GSnGBF1YxhHnjSzFpQ1MW4vyX/Q9bTHkE2c=` exactly.
7. Appends `UBLExtensions` to `Invoice[0]`:
   - `UBLExtension.ExtensionURI` = `urn:oasis:names:specification:ubl:dsig:enveloped:xades`;
   - `SignatureInformation`: ID `urn:oasis:names:specification:ubl:signature:1` and ReferencedSignatureID
     `urn:oasis:names:specification:ubl:signature:Invoice`;
   - `Signature` with `Id` "signature", `Object.QualifyingProperties` (`Target`, `SignedProperties`),
     `KeyInfo.X509Data` (certificate, subject, issuer and serial), `SignatureValue` and `SignedInfo`;
   - `SignedInfo`: SignatureMethod rsa-sha256, a reference to `#id-xades-signed-props` with the PropsDigest, and a
     reference with `URI` "" and the DocDigest.

   It then appends `Signature` = `{ID: ...signature:Invoice, SignatureMethod: ...enveloped:xades}`. Because both
   are appended last, removing them gives back exactly the hashed text.

## API

| Call | Request | Notes |
|---|---|---|
| [Login as taxpayer system](https://sdk.myinvois.hasil.gov.my/api/07-login-as-taxpayer-system) | `POST {identity}/connect/token`, form: `client_id`, `client_secret`, `grant_type=client_credentials`, `scope=InvoicingAPI` | token lasts 3600 s; reuse it (Sini Mart caches it in memory); 12 RPM |
| [Submit documents](https://sdk.myinvois.hasil.gov.my/einvoicingapi/02-submit-documents/) | `POST /api/v1.0/documentsubmissions/` `{"documents":[{"format":"JSON","document":base64,"documentHash":sha256,"codeNumber":ID}]}` | 202 with `submissionUid`, `acceptedDocuments[{uuid, invoiceCodeNumber}]`, `rejectedDocuments[{invoiceCodeNumber, error}]`; at most 100 docs and 5 MB per submission, 300 KB per document; 422 duplicate within 10 min; 100 RPM |
| [Get submission](https://sdk.myinvois.hasil.gov.my/einvoicingapi/06-get-submission/) | `GET /api/v1.0/documentsubmissions/{uid}?pageNo=1&pageSize=100` | `overallStatus` (in progress / valid / partially valid / invalid), `documentSummary[]` with `uuid`, `longId` (valid documents only), `status` (Submitted, Valid, Invalid, Cancelled), `dateTimeValidated`; poll every 3–5 s; 300 RPM |
| [Get document details](https://sdk.myinvois.hasil.gov.my/einvoicingapi/08-get-document-details/) | `GET /api/v1.0/documents/{uuid}/details` | `validationResults.validationSteps[].error` explains invalid documents; 125 RPM |
| [Cancel document](https://sdk.myinvois.hasil.gov.my/einvoicingapi/03-cancel-document/) | `PUT /api/v1.0/documents/state/{uuid}/state` `{"status":"cancelled","reason":"..."}` | within 72 hours from validation; errors OperationPeriodOver, IncorrectState, ActiveReferencingDocuments; 12 RPM |

Rate limits come from [Integration Practices](https://sdk.myinvois.hasil.gov.my/integration-practices/). A 429
response carries `Retry-After`. Sini Mart calls the API only when someone clicks Submit, Refresh, Cancel or Test
connection, when a buyer submits the request form, and from the buyer page while a document is "submitted" (at most
once every 10 s per document).

**Validation link and QR** ([SDK FAQ](https://sdk.myinvois.hasil.gov.my/faq)): `{portal}/{uuid}/share/{longId}`.
The QR code is simply that link. Sini Mart shows it on the document page and on the buyer page once the document is
valid.

## Consolidated e-invoice for retail sales (B2C)

Specific Guideline v4.9:

- **§3.6.1–3.6.2:** a buyer who doesn't want an e-invoice gets a normal receipt. The supplier aggregates those
  sales monthly into a consolidated e-invoice **within 7 calendar days after the month ends**.
- **§3.6.3:** the lines can be
  - (a) a summary of each receipt;
  - (b) runs of continuous receipt numbers, where a break in the chain starts a new line;
  - (c) either of these per branch.

  Every receipt number must be in the description. Sini Mart uses **(b)**. Receipt numbers are business-wide
  (`{device}-{1000+sequence}`), so a run is consecutive sequence numbers whose receipts are all in the e-invoice.
  Any refund, cancelled receipt or individually invoiced receipt breaks the run.
- **§3.6.4:** the 5 MB, 100-document and 300 KB limits apply, and splitting into several consolidated e-invoices is
  allowed. Sini Mart starts a new part every 250 lines.
- **§3.6.11 / Appendix 2:** the buyer is "General Public" with TIN `EI00000000010`. The registration number, address,
  contact number and SST number are all "NA". The address state is 17 (SDK: consolidated submissions use 17).
- **§3.6.10:** a consolidated e-invoice is proof of income for the supplier. It isn't shared with buyers, and buyers
  can't reject it.
- **§3.7, Table 3.6 item 7:** from 1 January 2026 **any single transaction with a value exceeding RM10,000** needs
  its own e-invoice, in every industry. Consolidating it isn't allowed, except during the interim relaxation.
  - Sini Mart blocks creating the month's consolidated e-invoice while such a receipt has no individual e-invoice.
  - The preview links to the receipt page, where staff can issue one.
  - The "interim relaxation" setting lifts the block.
  - *Ambiguous:* the guideline doesn't say whether "value" includes tax, or whether exactly RM10,000 counts. Sini
    Mart compares the total including tax, and only a total strictly above RM10,000.00 is blocked.

## Buyer-requested individual e-invoices

- **§3.5:** the buyer gives their details (Table 3.1): name, TIN, ID or passport number, address, contact number,
  and SST number if any.
- **§3.5.4 / §3.5.7, Table 3.3:**
  - an individual may give only a TIN (the ID number is then `000000000000`) or only a MyKad/MyTentera number (the
    TIN is then `EI00000000010`);
  - a foreigner without a TIN uses `EI00000000020` with their passport number (Appendix 1);
  - businesses give both a TIN and a BRN.

  Sini Mart applies these rules in `buyer_party`.
- **§3.6.8:** the buyer must ask **within the month of the transaction**. Example 5: a request on 1 October for a
  30 September purchase may be refused once September has been consolidated.
  - The public page accepts requests only in the calendar month of the purchase (business time zone), never after
    that month's consolidated e-invoice exists, and not for cancelled or fully refunded receipts.
  - Staff can still issue one from `/einvoice/receipts/{id}` after the month ends, as long as the receipt isn't in an
    active consolidated e-invoice. This covers over-RM10,000 sales and re-issuing after a cancellation.
- The individual e-invoice uses the receipt's own lines, classification 022, and the payment mode.

### Protection of the public page

- The token is 32 random hex characters (UUID v4) and is checked before any database lookup.
- Unknown tokens return 404 and count against the caller's IP.
- In-memory limits per IP: 300 page views per hour, 20 form posts per hour, 30 unknown tokens per hour.
- Each receipt accepts at most 5 form posts per hour (stored in the database).
- A hidden honeypot field catches bots.
- Responses send `Cache-Control: no-store`, `Referrer-Policy: no-referrer` and `X-Robots-Tag: noindex`.
- Once a request is active the form is replaced by its status. Only one active individual e-invoice per receipt is
  allowed (a unique index).
- If LHDN marks it invalid, the buyer can correct the details and send them again.

## Refunds

What LHDN says:

- FAQ Q54: a refund note e-invoice is required when money is returned to a buyer.
- FAQ Q53: adjustments can be made to consolidated e-invoices. One credit, debit or refund note may adjust several
  originals, listing each original's UUID. "NA" is allowed when the original was issued before e-invoicing began.
- FAQ Q52: there is no time limit for adjustments.

What Sini Mart does:

| Refund of ... | Treatment |
|---|---|
| a sale in the **same month** that goes into the consolidated e-invoice | **Subtracted** from that receipt (its excluding-tax amount and taxes per rate). A receipt refunded in full is left out. The refund receipt itself isn't listed. |
| a sale in an **earlier month** that was in a consolidated e-invoice | Line in the month's **consolidated refund note** (type 04, General Public), referring to that consolidated e-invoice's number and UUID. That e-invoice must be submitted first. |
| a sale that was **never e-invoiced** (before e-invoicing was set up) | Line in the consolidated refund note with reference "NA". The preview flags it. |
| a sale with its **own e-invoice** | A **refund note to that buyer** (type 04) with the refund receipt's lines, referring to that e-invoice. That e-invoice must be submitted first. |

**Ambiguous:** LHDN doesn't say how a refund made before the month is consolidated should be shown. Sini Mart nets
it, so the consolidated e-invoice shows the month's net revenue from those receipts. The other choice is to report
the gross sale and then issue a refund note against a consolidated e-invoice that doesn't exist yet. That seemed
worse.

## Ambiguities and points not verifiable without real credentials

- **Canonical form for the DocDigest.**
  - The SDK says to minify and to keep key order. It doesn't say whether LHDN hashes the submitted text with the
    two properties removed, or re-serializes a parsed document.
  - Sini Mart sends numbers in their shortest form (12.5, not 12.50) and leaves non-ASCII text as UTF-8.
  - The fake server re-derives the digest the way a JSON parser keeping order would, and it matches.
  - A .NET re-serializer could still escape non-ASCII characters (e.g. `ñ`). Only the real validator can settle this.
- **SignatureValue.**
  - The JSON guide's text says to sign the document digest, and its pseudo code signs the document hash.
  - XAdES would normally sign `SignedInfo`. Sini Mart follows the pseudo code.
  - The XML guide says "HEX-to-Base64" for DocDigest, but the JSON pseudo code base64-encodes the raw hash. Sini
    Mart follows the pseudo code.
- **Signature details.**
  - The document reference has `Type` and `URI` as empty strings and no `Id`, as in the JSON example.
  - `X509IssuerName` and `X509SubjectName` are written most-specific-first ("CN=..., OU=..., O=..., C=MY"), as in
    the SDK sample (the .NET style). Whether LHDN compares these strings exactly is unknown.
- **documentHash** is "the SHA256 hash of the document". The SDK doesn't say hex or base64. Sini Mart sends
  lowercase hex, as community clients do.
- **Unsigned version 1.0.**
  - The SDK says v1.0 differs from v1.1 only in that the signature isn't validated.
  - Since SDK 1.0 there are also SVDP versions 1.2 (unsigned) and 1.3 (signed).
  - Whether plain v1.0 is still accepted for normal submissions isn't stated. Configure a certificate for production.
- **Fields LHDN might want that we leave out:** invoice-level `AllowanceTotalAmount`, and `TaxExchangeRate` (the
  field list says "0.00 if not applicable" but marks it "where applicable").
- **Not checked against LHDN:**
  - the real validation of codes and the TIN–ID pairing (LHDN also has a Validate TIN API that Sini Mart doesn't
    call);
  - the `longId` format and the sandbox portal link;
  - sandbox rate limits (lower since 28 April 2025);
  - the scope a real token is issued with;
  - the email LHDN sends to buyers.
- **Business currency:** e-invoices are always in MYR with 2 decimals. The setup page warns when the business's
  currency symbol isn't RM or its decimals aren't 2.

## Data

- `einvoice_settings`: one row per business.
- `einvoice_tax_types`: tax id → LHDN tax type.
- `einvoice_documents`:
  - kind, type, number, period/part or receipt, environment, totals and status;
  - `model`: the content, as JSON;
  - `json`: the exact submitted document;
  - `submission_uid`, `uuid`, `long_id`, the last MyInvois `error`, and timestamps.
  - Unique indexes allow one active consolidated document per month, type and part, and one active individual
    e-invoice per receipt.
- `einvoice_document_receipts`: the receipts each document covers.
- `einvoice_requests`: the request token per sale receipt, plus attempt counters.

## Sources

- MyInvois SDK: https://sdk.myinvois.hasil.gov.my/ (pages linked above), FAQ https://sdk.myinvois.hasil.gov.my/faq
- e-Invoice Guideline v4.8 (30 Aug 2026): https://www.hasil.gov.my/wp-content/uploads/IRBM-e-Invoice-Guideline.pdf
- e-Invoice Specific Guideline v4.9 (7 Sep 2026): https://www.hasil.gov.my/wp-content/uploads/IRBM-e-Invoice-Specific-Guideline.pdf
- e-Invoice General FAQs (updated 4 Sep 2026): https://www.hasil.gov.my/wp-content/uploads/lhdnm-e-invoice-general-faqs.pdf
- Implementation timeline (updated 30 Aug 2026): https://www.hasil.gov.my/en/e-invois/pelaksanaan-e-invois-di-malaysia/garis-masa-pelaksanaan-e-invois/
- e-Invoice Guideline v4.6 (7 Dec 2025, RM1m exemption), for history: https://www.hasil.gov.my/media/fzagbaj2/irbm-e-invoice-guideline.pdf
- News on the 2026 changes: FMT, 5 Jan 2026 (link above). Business Today, 20 Apr 2026 (relaxation extended to 31 Dec
  2027, https://www.businesstoday.com.my/2026/04/20/government-extends-e-invoice-transition-for-mid-size-companies-to-31-dec-2027/,
  not fetched: it refused automated access).
