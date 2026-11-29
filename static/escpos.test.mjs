// Tests for static/escpos.js. Run: node static/escpos.test.mjs (exit code 0 = all passed).
// No printer needed: transports are exercised against fake Web Bluetooth / WebUSB / Web Serial objects,
// and receipts are checked byte for byte or rendered back to text by a small ESC/POS interpreter.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const SRC = fs.readFileSync(path.join(here, 'escpos.js'), 'utf8');
const API = ['supported', 'settings', 'saveSettings', 'connect', 'reconnect', 'connected', 'deviceName', 'disconnect',
  'printReceipt', 'openDrawer', 'testPrint', 'panel', 'encodeReceipt'];

const unhandled = [];
process.on('unhandledRejection', (e) => { unhandled.push(e); });

const tests = [];
const test = (name, fn) => tests.push({ name, fn });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const arr = (x) => Array.from(x);
// values created inside the vm context have other prototypes: compare them as plain data
const plain = (x) => JSON.parse(JSON.stringify(x));
const ctr = (s, cols = 32) => ' '.repeat(Math.floor((cols - s.length) / 2)) + s;
const lr = (l, r, cols = 32) => l + ' '.repeat(cols - l.length - r.length) + r;

// ---------------------------------------------------------------- harness
class FakeStorage {
  constructor() { this.m = new Map(); }
  getItem(k) { return this.m.has(k) ? this.m.get(k) : null; }
  setItem(k, v) { this.m.set(k, String(v)); }
  removeItem(k) { this.m.delete(k); }
}
// A browser-like global: window === the context, plus whatever navigator / storage / document a test gives.
function load({ navigator = {}, storage = new FakeStorage(), document } = {}) {
  const g = { navigator, localStorage: storage, document, setTimeout, clearTimeout, console, module: { exports: {} } };
  g.window = g;
  vm.createContext(g);
  vm.runInContext(SRC, g, { filename: 'escpos.js' });
  return { api: g.window.SMPrint, I: g.module.exports._internals, g, storage };
}

// ESC/POS interpreter: returns printed lines (with alignment applied) and the commands seen.
// Throws on unknown commands, non-printable bytes, and lines wider than the paper.
function render(bytes, cols) {
  const b = arr(bytes);
  const lines = [], meta = [], cmds = [];
  let cur = '', align = 0, w = 1, h = 1, bold = false, i = 0, qr = {};
  const push = (text, m) => { lines.push(text); meta.push(m); };
  const flush = () => {
    const vis = cur.length * w;
    if (vis > cols) throw new Error(`line wider than ${cols}: "${cur}"`);
    const pad = align === 1 ? Math.floor((cols - vis) / 2) : align === 2 ? cols - vis : 0;
    push(cur ? ' '.repeat(pad) + cur : '', { bold, w, h });
    cur = '';
  };
  while (i < b.length) {
    const c = b[i];
    if (c === 0x0A) { flush(); i++; continue; }
    if (c === 0x1B) {
      const n = b[i + 1];
      if (n === 0x40) { align = 0; w = 1; h = 1; bold = false; cmds.push('init'); i += 2; continue; }
      if (n === 0x61) { align = b[i + 2]; cmds.push('align' + align); i += 3; continue; }
      if (n === 0x45) { bold = b[i + 2] === 1; i += 3; continue; }
      if (n === 0x64) { if (cur) flush(); for (let k = 0; k < b[i + 2]; k++) push('', { feed: true }); i += 3; continue; }
      if (n === 0x70) { cmds.push('drawer'); i += 5; continue; }
      throw new Error(`unknown ESC 0x${n.toString(16)} at ${i}`);
    }
    if (c === 0x1D) {
      const n = b[i + 1];
      if (n === 0x21) { w = (b[i + 2] >> 4) + 1; h = (b[i + 2] & 0x0F) + 1; i += 3; continue; }
      if (n === 0x56) { cmds.push('cut'); i += 3; continue; }
      if (n === 0x28 && b[i + 2] === 0x6B) {
        const len = b[i + 3] + b[i + 4] * 256, fn = b[i + 6];
        if (fn === 0x41) qr.model = b[i + 7] - 0x30;
        else if (fn === 0x43) qr.size = b[i + 7];
        else if (fn === 0x45) qr.ec = 'LMQH'[b[i + 7] - 48];
        else if (fn === 0x50) qr.data = String.fromCharCode(...b.slice(i + 8, i + 5 + len));
        else if (fn === 0x51) { push(`[QR m${qr.model} s${qr.size} ec${qr.ec} ${qr.data}]`, { qr: true }); cmds.push('qr'); qr = {}; }
        else throw new Error('unknown QR function ' + fn);
        i += 5 + len; continue;
      }
      throw new Error(`unknown GS 0x${n.toString(16)} at ${i}`);
    }
    if (c < 0x20 || c > 0x7E) throw new Error(`non-printable byte 0x${c.toString(16)} at ${i}`);
    cur += String.fromCharCode(c); i++;
  }
  if (cur) throw new Error('unterminated line: ' + cur);
  return { lines, meta, cmds };
}

// ---------------------------------------------------------------- sample data
const SHOP = {
  name: 'Kedai Runcit Sini Mart', address: 'No. 12, Jalan Bunga Raya\n43000 Kajang, Selangor', phone: '03-8733 1234',
  header: 'SST No: W10-1808-32000123', footer: 'Terima kasih, sila datang lagi!', show_customer: true,
  currency_symbol: 'RM', decimals: 2, einvoice_url: 'https://sinimart.my/e/AB12CD34'
};
// RM23.50 gross, 10% discount, 6% tax added, cash part rounded to 5 sen, paid by card + cash.
const SALE = {
  id: 7, number: '1-1042', kind: 'sale', at: '28/11/2026 14:05', gross: 2350, discount: 235, tax_added: 127, tax_included: 0,
  total: 2242, tip: 0, rounding: -2, collected: 2240, points_earned: 21, points_redeemed: 0, customer: 'Siti Aminah',
  employee: 'Ahmad', cancelled: false, change: 760,
  lines: [
    { name: 'Nasi Lemak Ayam Goreng Berempah', variant: 'Besar', quantity: 2, unit_price: 850, net: 1530, modifiers: ['Telur “mata”', 'Sambal × 2'] },
    { name: 'Ikan Kembung', variant: '', quantity: 1.25, unit_price: 520, net: 585, modifiers: [] }
  ],
  payments: [{ name: 'Card', amount: 1000, reference: '**** 4242' }, { name: 'Cash', amount: 1240 }]
};
const REFUND = {
  id: 8, number: '1-1043', kind: 'refund', at: '28/11/2026 15:10', gross: 650, discount: 65, tax_added: 35, tax_included: 0,
  total: 620, tip: 0, rounding: 0, collected: 620, points_earned: 0, points_redeemed: 0, customer: null, employee: 'Ahmad',
  cancelled: false, change: 50,
  lines: [{ name: 'Ikan Kembung', variant: '', quantity: 1.25, unit_price: 520, net: 585, modifiers: [] }],
  payments: [{ name: 'Cash', amount: 620 }]
};

// ---------------------------------------------------------------- encoder bytes
const { I } = load();

test('init, alignment, bold, sizes, feeds', () => {
  const E = () => new I.Encoder(58);
  assert.deepEqual(arr(E().init().bytes()), [0x1B, 0x40]);
  assert.deepEqual(arr(E().align('left').bytes()), [0x1B, 0x61, 0]);
  assert.deepEqual(arr(E().align('center').bytes()), [0x1B, 0x61, 1]);
  assert.deepEqual(arr(E().align('right').bytes()), [0x1B, 0x61, 2]);
  assert.deepEqual(arr(E().bold(true).bytes()), [0x1B, 0x45, 1]);
  assert.deepEqual(arr(E().bold(false).bytes()), [0x1B, 0x45, 0]);
  assert.deepEqual(arr(E().size(2, 2).bytes()), [0x1D, 0x21, 0x11]);
  assert.deepEqual(arr(E().size(2, 1).bytes()), [0x1D, 0x21, 0x10]);
  assert.deepEqual(arr(E().size(1, 2).bytes()), [0x1D, 0x21, 0x01]);
  assert.deepEqual(arr(E().size(1, 1).bytes()), [0x1D, 0x21, 0x00]);
  assert.deepEqual(arr(E().lf().bytes()), [0x0A]);
  assert.deepEqual(arr(E().feed(4).bytes()), [0x1B, 0x64, 4]);
  assert.deepEqual(arr(E().line('Hi').bytes()), [0x48, 0x69, 0x0A]);
});

test('partial cut and cash drawer kick', () => {
  assert.deepEqual(arr(new I.Encoder(58).cut().bytes()), [0x1D, 0x56, 0x01]);
  assert.deepEqual(arr(new I.Encoder(58).drawer().bytes()), [0x1B, 0x70, 0x00, 25, 250]);
});

test('QR code command sequence (GS ( k, model 2, size, EC M, store, print)', () => {
  const url = 'https://x.my/e/1'; // 16 bytes -> pL = 19
  const got = arr(new I.Encoder(58).qr(url, 6, 'M').bytes());
  const want = [
    0x1D, 0x28, 0x6B, 4, 0, 0x31, 0x41, 0x32, 0x00,
    0x1D, 0x28, 0x6B, 3, 0, 0x31, 0x43, 6,
    0x1D, 0x28, 0x6B, 3, 0, 0x31, 0x45, 0x31,
    0x1D, 0x28, 0x6B, 19, 0, 0x31, 0x50, 0x30, ...Buffer.from(url, 'ascii'),
    0x1D, 0x28, 0x6B, 3, 0, 0x31, 0x51, 0x30
  ];
  assert.deepEqual(got, want);
  // length above 255 uses pH
  const long = 'https://x.my/' + 'a'.repeat(287); // 300 bytes -> 303 = 0x012F
  const b = arr(new I.Encoder(80).qr(long, 4, 'M').bytes());
  assert.deepEqual(b.slice(25, 33), [0x1D, 0x28, 0x6B, 0x2F, 0x01, 0x31, 0x50, 0x30]);
  assert.throws(() => new I.Encoder(58).qr('', 6), { name: 'RangeError' });
  assert.throws(() => new I.Encoder(58).qr('x'.repeat(2332), 6), { name: 'RangeError' });
  // non-ASCII in a URL is percent-encoded, never sent raw
  assert.equal(I.qrData('https://x.my/é'), 'https://x.my/%C3%A9');
});

test('QR module size fits the paper', () => {
  assert.equal(I.qrSize(30, 58), 7);   // version 3: 29 modules
  assert.equal(I.qrSize(300, 58), 4);  // version 13: 69 modules, 384 dots
  assert.equal(I.qrSize(300, 80), 7);  // 576 dots
  assert.equal(I.qrSize(2000, 58), 0); // too dense for 58 mm
  assert.equal(I.qrSize(2400, 80), 0); // beyond QR capacity at EC M
});

test('transliteration to printable ASCII', () => {
  assert.equal(I.safe('“Kopi” × 2 – café… naïve ½ ß ✓'), '"Kopi" x 2 - cafe... naive 1/2 ss v');
  assert.equal(I.safe('Crème brûlée — 5€'), 'Creme brulee - 5EUR');
  assert.equal(I.safe('Señor Ñandú, Ærø, Łódź'), 'Senor Nandu, AEro, Lodz');
  assert.equal(I.safe('Ｔｅｈ　Ａｉｓ １２'), 'Teh Ais 12'); // full-width IME input
  assert.equal(I.safe('鸡饭 Chicken rice'), '? Chicken rice');
  assert.equal(I.safe('Tab\there\r\nnew'), 'Tab here  new');
  assert.equal(I.safe('zero​width­soft nbsp'), 'zerowidthsoft nbsp');
  assert.equal(I.safe('A\x1B@B\x1DV\x00C'), 'A@BVC'); // data can't inject printer commands
  assert.equal(I.safe(null), '');
  assert.equal(I.safe(12.5), '12.5');
  for (let cp = 0; cp < 0x3000; cp++) {
    const out = I.safe(String.fromCharCode(cp));
    assert.ok(/^[\x20-\x7E]*$/.test(out), `U+${cp.toString(16)} -> ${JSON.stringify(out)}`);
  }
  assert.deepEqual(arr(new I.Encoder(58).text('A\x1B@ “B”').bytes()), [0x41, 0x40, 0x20, 0x22, 0x42, 0x22]);
});

test('word wrapping', () => {
  assert.deepEqual(plain(I.wrap('Nasi Lemak Ayam Goreng Berempah Special', 24)), ['Nasi Lemak Ayam Goreng', 'Berempah Special']);
  assert.deepEqual(plain(I.wrap('A'.repeat(40), 32)), ['A'.repeat(32), 'A'.repeat(8)]);
  assert.deepEqual(plain(I.wrap('ab ' + 'X'.repeat(35), 32)), ['ab', 'X'.repeat(32), 'XXX']);
  assert.deepEqual(plain(I.wrap('line one\nline two', 32)), ['line one', 'line two']);
  assert.deepEqual(plain(I.wrap('a    b  ', 32)), ['a b']);
  assert.deepEqual(plain(I.wrap('', 32)), ['']);
  assert.deepEqual(plain(I.wrap('one\n\ntwo', 32)), ['one', '', 'two']);
});

test('two-column rows at 32 and 48 characters', () => {
  const name = 'Nasi Lemak Ayam Goreng Berempah Special';
  assert.deepEqual(plain(I.columns(name, 'RM12.50', 32)), ['Nasi Lemak Ayam Goreng   RM12.50', 'Berempah Special']);
  assert.deepEqual(plain(I.columns(name, 'RM12.50', 48)), ['Nasi Lemak Ayam Goreng Berempah Special  RM12.50']);
  assert.deepEqual(plain(I.columns('Subtotal', 'RM23.50', 32)), ['Subtotal                 RM23.50']);
  assert.deepEqual(plain(I.columns('Subtotal', 'RM23.50', 48)), ['Subtotal                                 RM23.50']);
  assert.deepEqual(plain(I.columns('2 x RM8.50', '', 32, 2)), ['  2 x RM8.50']);
  // indented label still wraps inside its column
  assert.deepEqual(plain(I.columns('+ extra sambal and fried anchovies on the side', '', 32, 2)), ['  + extra sambal and fried', '  anchovies on the side']);
  // amount too wide to share the line: own line, right-aligned
  assert.deepEqual(plain(I.columns('Item', 'R'.repeat(25), 32)), ['Item', ' '.repeat(7) + 'R'.repeat(25)]);
  // long unbroken name next to an amount
  assert.deepEqual(plain(I.columns('X'.repeat(30), 'RM1.00', 32)), ['X'.repeat(25) + ' RM1.00', 'XXXXX']);
  for (const cols of [32, 48]) {
    for (const l of I.columns('Teh “tarik” × kurang manis, ais sikit, bungkus — tapau ' + 'z'.repeat(60), 'RM1,234.56', cols)) {
      assert.ok(l.length <= cols, `${cols}: ${l}`);
    }
  }
});

test('money formatting from integer minor units', () => {
  assert.equal(I.money(123456, { currency_symbol: 'RM', decimals: 2 }), 'RM1,234.56');
  assert.equal(I.money(-5, { currency_symbol: 'RM', decimals: 2 }), '-RM0.05');
  assert.equal(I.money(0, {}), 'RM0.00');
  assert.equal(I.money(1500000, { currency_symbol: 'Rp', decimals: 0 }), 'Rp1,500,000');
  assert.equal(I.money(250, { currency_symbol: '', decimals: 2 }), '2.50');
});

test('chunking', () => {
  const data = new Uint8Array(45).map((_, i) => i);
  const parts = I.chunk(data, 20);
  assert.deepEqual(plain(parts.map((p) => p.length)), [20, 20, 5]);
  assert.deepEqual(plain(parts.flatMap(arr)), arr(data));
  assert.deepEqual(plain(I.chunk(new Uint8Array(40), 20).map((p) => p.length)), [20, 20]);
  assert.equal(I.chunk(new Uint8Array(0), 20).length, 0);
});

// ---------------------------------------------------------------- receipts
test('full sale receipt, 58 mm, English', () => {
  const { api } = load();
  const bytes = api.encodeReceipt(SALE, SHOP, { paper: 58, lang: 'en' });
  assert.deepEqual(arr(bytes.slice(0, 5)), [0x1B, 0x40, 0x1B, 0x61, 1]);
  assert.deepEqual(arr(bytes.slice(-9)), [0x1B, 0x61, 0, 0x1B, 0x64, 4, 0x1D, 0x56, 1]);
  const { lines, meta, cmds } = render(bytes, 32);
  assert.deepEqual(lines, [
    '   SST No: W10-1808-32000123',
    '    Kedai Runcit',
    '       Sini Mart',
    '    No. 12, Jalan Bunga Raya',
    '     43000 Kajang, Selangor',
    '       Tel: 03-8733 1234',
    '',
    '        Receipt #1-1042',
    '28/11/2026 14:05',
    'Cashier: Ahmad',
    'Customer: Siti Aminah',
    '-'.repeat(32),
    'Nasi Lemak Ayam Goreng   RM15.30',
    'Berempah (Besar)',
    '  2 x RM8.50',
    '  + Telur "mata"',
    '  + Sambal x 2',
    'Ikan Kembung              RM5.85',
    '  1.25 x RM5.20',
    '-'.repeat(32),
    lr('Subtotal', 'RM23.50'),
    lr('Discounts', '-RM2.35'),
    lr('Tax', 'RM1.27'),
    lr('TOTAL', 'RM22.42'),
    lr('Rounding', '-RM0.02'),
    lr('Paid', 'RM22.40'),
    lr('Card', 'RM10.00'),
    '  Ref: **** 4242',
    lr('Cash', 'RM12.40'),
    lr('Change', 'RM7.60'),
    '-'.repeat(32),
    lr('Points earned', 'RM0.21'),
    '',
    'Terima kasih, sila datang lagi!',
    '',
    '       Request e-invoice',
    '[QR m2 s7 ecM https://sinimart.my/e/AB12CD34]',
    ' https://sinimart.my/e/AB12CD34',
    '', '', '', ''
  ]);
  const at = (text) => meta[lines.indexOf(text)];
  assert.deepEqual(plain(at('    Kedai Runcit')), { bold: true, w: 2, h: 2 });
  assert.deepEqual(plain(at(lr('TOTAL', 'RM22.42'))), { bold: true, w: 1, h: 2 });
  assert.equal(at(lr('Change', 'RM7.60')).bold, true);
  assert.equal(at(lr('Subtotal', 'RM23.50')).bold, false);
  assert.deepEqual(cmds.filter((c) => c === 'init' || c === 'cut' || c === 'qr' || c === 'drawer'), ['init', 'qr', 'cut']);
});

test('full sale receipt, 80 mm and Malay', () => {
  const { api } = load();
  const { lines } = render(api.encodeReceipt(SALE, SHOP, { paper: 80, lang: 'ms' }), 48);
  const has = (l) => assert.ok(lines.includes(l), `missing ${JSON.stringify(l)}\n${lines.join('\n')}`);
  has('  Kedai Runcit Sini Mart');
  has(ctr('Resit #1-1042', 48));
  has('Juruwang: Ahmad');
  has('Pelanggan: Siti Aminah');
  has(lr('Nasi Lemak Ayam Goreng Berempah (Besar)', 'RM15.30', 48));
  has(lr('Subjumlah', 'RM23.50', 48));
  has(lr('Diskaun', '-RM2.35', 48));
  has(lr('Cukai', 'RM1.27', 48));
  has(lr('JUMLAH', 'RM22.42', 48));
  has(lr('Pembundaran', '-RM0.02', 48));
  has(lr('Dibayar', 'RM22.40', 48));
  has('  Ruj: **** 4242');
  has(lr('Baki', 'RM7.60', 48));
  has(lr('Mata diperoleh', 'RM0.21', 48));
  has(ctr('Mohon e-invois', 48));
  has('-'.repeat(48));
  assert.ok(lines.indexOf('  2 x RM8.50') === lines.indexOf(lr('Nasi Lemak Ayam Goreng Berempah (Besar)', 'RM15.30', 48)) + 1);
});

test('refund receipt is marked and has no change line', () => {
  const { api } = load();
  const en = render(api.encodeReceipt(REFUND, Object.assign({}, SHOP, { show_customer: false }), { paper: 58, lang: 'en' }), 32);
  const i = en.lines.indexOf('          REFUND');
  assert.ok(i > 0, en.lines.join('\n'));
  assert.deepEqual(plain(en.meta[i]), { bold: true, w: 2, h: 2 });
  assert.equal(en.lines[i + 1], '        Receipt #1-1043');
  assert.ok(en.lines.includes(lr('TOTAL REFUND', 'RM6.20')));
  assert.ok(en.lines.includes(lr('Cash', 'RM6.20')));
  assert.ok(!en.lines.some((l) => l.startsWith('Change') || l.startsWith('Paid') || l.startsWith('Customer')));
  const ms = render(api.encodeReceipt(REFUND, SHOP, { paper: 58, lang: 'ms' }), 32);
  assert.ok(ms.lines.includes('   BAYARAN BALIK'), ms.lines.join('\n'));
  assert.ok(ms.lines.includes(lr('JUMLAH BAYARAN BALIK', 'RM6.20')));
});

test('cancelled receipt is marked and gets no e-invoice QR', () => {
  const { api } = load();
  const r = render(api.encodeReceipt(Object.assign({}, SALE, { cancelled: true }), SHOP, { paper: 58, lang: 'en' }), 32);
  assert.ok(r.lines.includes('       CANCELLED'), r.lines.join('\n'));
  assert.ok(!r.cmds.includes('qr'));
  assert.ok(!r.lines.some((l) => l.includes('e-invoice')));
});

test('receipt options and optional fields', () => {
  const { api } = load();
  const noUrl = Object.assign({}, SHOP, { einvoice_url: null, header: '', footer: '' });
  const drawer = arr(api.encodeReceipt(SALE, noUrl, { paper: 58, openDrawer: true }));
  assert.deepEqual(drawer.slice(0, 7), [0x1B, 0x40, 0x1B, 0x70, 0, 25, 250]);
  const r = render(drawer, 32);
  assert.ok(!r.cmds.includes('qr'));
  assert.ok(!r.lines.some((l) => l.includes('e-invoice')));
  const noCut = arr(api.encodeReceipt(SALE, noUrl, { paper: 58, cut: false }));
  assert.ok(!render(noCut, 32).cmds.includes('cut'));
  // per-tax rows when the receipt carries them, tip and "Paid", hidden customer
  const withTaxes = Object.assign({}, SALE, { tip: 300, rounding: 0, collected: 2542, change: 0,
    taxes: [{ name: 'SST', rate: 6, kind: 'added', amount: 127 }, { name: 'Service', rate: 10, kind: 'included', amount: 50 }] });
  const t = render(api.encodeReceipt(withTaxes, Object.assign({}, noUrl, { show_customer: false }), { paper: 58 }), 32).lines;
  assert.ok(t.includes(lr('SST 6%', 'RM1.27')));
  assert.ok(t.includes(lr('Service 10% (incl.)', 'RM0.50')));
  assert.ok(t.includes(lr('Tip', 'RM3.00')));
  assert.ok(t.includes(lr('Paid', 'RM25.42')));
  assert.ok(!t.some((l) => l.startsWith('Change') || l.startsWith('Customer') || l.startsWith('Tax ')));
  // nothing at all still encodes
  render(api.encodeReceipt({}, {}, { paper: 58 }), 32);
  render(api.encodeReceipt(null, null, { paper: 80 }), 48);
});

test('test print page renders at both widths', () => {
  for (const [paper, cols] of [[58, 32], [80, 48]]) {
    const r = render(I.encodeTest({ name: 'Sini Mart', currency_symbol: 'RM' }, { paper, lang: 'ms', now: new Date(2026, 10, 28, 9, 5) }), cols);
    assert.ok(r.lines.includes('12345678901234567890123456789012345678901234567890'.slice(0, cols)));
    assert.ok(r.lines.some((l) => l.includes('Ujian pencetak')));
    assert.ok(r.lines.some((l) => l.includes('2026-11-28 09:05')));
    assert.deepEqual(r.cmds.filter((c) => c === 'qr' || c === 'cut'), ['qr', 'cut']);
  }
});

// ---------------------------------------------------------------- API surface, settings, translations
test('public API is exactly the contract; Node require() works', () => {
  const { api } = load();
  assert.deepEqual(Object.keys(api).sort(), API.slice().sort());
  const req = createRequire(import.meta.url)('./escpos.js');
  assert.deepEqual(Object.keys(req).filter((k) => k !== '_internals').sort(), API.slice().sort());
  assert.deepEqual(req.supported(), { bluetooth: false, usb: false, serial: false });
  assert.ok(req.encodeReceipt(SALE, SHOP, { paper: 58 }) instanceof Uint8Array);
});

test('settings defaults, validation and persistence', () => {
  const storage = new FakeStorage();
  const { api } = load({ storage });
  assert.deepEqual(plain(api.settings()), { paper: 58, autoPrint: false, openDrawerOnCash: false, baud: 9600 });
  assert.deepEqual(plain(api.saveSettings({ paper: 80, baud: 'fast', autoPrint: 1 })), { paper: 80, autoPrint: true, openDrawerOnCash: false, baud: 9600 });
  assert.equal(api.saveSettings({ baud: 19200, paper: 99 }).paper, 58);
  assert.deepEqual(plain(load({ storage }).api.settings()), { paper: 58, autoPrint: true, openDrawerOnCash: false, baud: 19200 });
  // storage that throws (private mode): still works in memory
  const broken = { getItem() { throw new Error('denied'); }, setItem() { throw new Error('denied'); }, removeItem() { throw new Error('denied'); } };
  const b = load({ storage: broken }).api;
  assert.equal(b.saveSettings({ paper: 80 }).paper, 80);
  assert.equal(b.settings().paper, 80);
});

test('every translated string has a Malay entry', () => {
  const keys = new Set(Object.keys(I.MS));
  const used = new Set();
  const re = /\b(?:L|tr|tf)\((?:[\w.]+,\s*)?'((?:[^'\\]|\\.)*)'/g;
  for (const m of SRC.matchAll(re)) used.add(m[1].replace(/\\'/g, "'"));
  // labels picked by a ternary or a lookup table
  ['TOTAL REFUND', 'TOTAL', 'Refunded', 'Paid', 'Bluetooth', 'USB', 'Serial port', '80 mm (48 characters)', '58 mm (32 characters)',
    'Bluetooth printer not in the list? Many are "classic" Bluetooth: pair it in the system settings, then use Serial port.',
    'Bluetooth printer not in the list? It may be a "classic" Bluetooth printer, which this browser can\'t use. Use a BLE or USB printer.']
    .forEach((s) => used.add(s));
  assert.ok(used.size > 40, 'scan found ' + used.size);
  for (const s of used) assert.ok(keys.has(s), 'no Malay for: ' + s);
  for (const k of keys) assert.ok(I.MS[k].trim(), 'blank Malay for: ' + k);
  const want = { Subtotal: 'Subjumlah', Cashier: 'Juruwang', Change: 'Baki', Rounding: 'Pembundaran', 'Request e-invoice': 'Mohon e-invois' };
  for (const [en, ms] of Object.entries(want)) assert.equal(I.MS[en], ms);
});

// ---------------------------------------------------------------- transports (fakes)
function fakeBle({ failResp = false, noResp = false } = {}) {
  const log = { writes: [], requests: [], connects: 0 };
  const ch = {
    uuid: '00002af1-0000-1000-8000-00805f9b34fb',
    properties: noResp ? { writeWithoutResponse: true } : { write: true, writeWithoutResponse: true },
    async writeValueWithResponse(d) {
      if (failResp) { const e = new Error('GATT operation failed for unknown reason.'); e.name = 'NotSupportedError'; throw e; }
      log.writes.push(['resp', arr(d)]);
    },
    async writeValueWithoutResponse(d) { log.writes.push(['noresp', arr(d)]); }
  };
  const notifyCh = { uuid: '00002af0-0000-1000-8000-00805f9b34fb', properties: { notify: true, write: true },
    async writeValueWithResponse() { throw new Error('wrong characteristic'); } };
  const svc = { uuid: '000018f0-0000-1000-8000-00805f9b34fb', async getCharacteristics() { return [notifyCh, ch]; } };
  const other = { uuid: '0000180a-0000-1000-8000-00805f9b34fb', async getCharacteristics() { return []; } };
  const server = { async getPrimaryServices() { return [other, svc]; } };
  const device = {
    id: 'ble-1', name: 'MTP-II',
    gatt: { connected: false, async connect() { log.connects++; this.connected = true; return server; }, disconnect() { this.connected = false; } },
    addEventListener() {}
  };
  const bluetooth = { async requestDevice(o) { log.requests.push(o); return device; }, async getDevices() { return [device]; } };
  return { bluetooth, device, log };
}
const bleBytes = (log, mode) => log.writes.filter((w) => !mode || w[0] === mode).flatMap((w) => w[1]);

test('Bluetooth: chooser options, characteristic choice, 20-byte chunks', async () => {
  const f = fakeBle();
  const storage = new FakeStorage();
  const { api } = load({ navigator: { bluetooth: f.bluetooth }, storage });
  assert.deepEqual(plain(api.supported()), { bluetooth: true, usb: false, serial: false });
  assert.deepEqual(plain(await api.connect('bluetooth')), { name: 'MTP-II' });
  const req = f.log.requests[0];
  assert.equal(req.acceptAllDevices, true);
  for (const u of ['000018f0-0000-1000-8000-00805f9b34fb', 'e7810a71-73ae-499d-8c15-faa9aef0c3f2', '49535343-fe7d-4ae5-8fa9-9fafd205e455']) {
    assert.ok(req.optionalServices.includes(u), u);
  }
  assert.equal(api.connected(), true);
  assert.equal(api.deviceName(), 'MTP-II');
  await api.printReceipt(SALE, SHOP, 'en');
  assert.ok(f.log.writes.length > 10);
  assert.ok(f.log.writes.every((w) => w[0] === 'resp' && w[1].length <= 20 && w[1].length > 0));
  assert.deepEqual(bleBytes(f.log), arr(api.encodeReceipt(SALE, SHOP, { paper: 58, lang: 'en' })));
  assert.equal(JSON.parse(storage.getItem('sm.print.last')).kind, 'bluetooth');
  // the printer dropped the link (sleep): the next job reconnects by itself
  f.device.gatt.connected = false;
  f.log.writes.length = 0;
  await api.openDrawer();
  assert.equal(f.log.connects, 2);
  assert.deepEqual(bleBytes(f.log), [0x1B, 0x70, 0, 25, 250]);
});

test('Bluetooth: falls back to unacknowledged writes when acknowledged ones fail', async () => {
  const f = fakeBle({ failResp: true });
  const { api } = load({ navigator: { bluetooth: f.bluetooth } });
  await api.connect('bluetooth');
  await api.openDrawer();
  assert.deepEqual(f.log.writes, [['noresp', [0x1B, 0x70, 0, 25, 250]]]);
  const g = fakeBle({ noResp: true });
  const b = load({ navigator: { bluetooth: g.bluetooth } }).api;
  await b.connect('bluetooth');
  await b.testPrint(SHOP, 'en');
  assert.ok(g.log.writes.every((w) => w[0] === 'noresp' && w[1].length <= 20));
});

test('Bluetooth: silent reconnect from a remembered device', async () => {
  const f = fakeBle();
  const storage = new FakeStorage();
  await load({ navigator: { bluetooth: f.bluetooth }, storage }).api.connect('bluetooth');
  f.device.gatt.connected = false;
  const { api } = load({ navigator: { bluetooth: f.bluetooth }, storage }); // page reload
  assert.equal(api.connected(), false);
  assert.equal(await api.reconnect(), true);
  assert.equal(api.deviceName(), 'MTP-II');
});

test('Bluetooth: cancelled chooser and missing printer service', async () => {
  const cancel = { async requestDevice() { const e = new Error('User cancelled the requestDevice() chooser.'); e.name = 'NotFoundError'; throw e; } };
  const a = load({ navigator: { bluetooth: cancel } }).api;
  await assert.rejects(a.connect('bluetooth'), { code: 'CANCELLED', message: 'No printer was chosen.' });
  const f = fakeBle();
  f.device.gatt.connect = async () => ({ async getPrimaryServices() { return []; }, async getPrimaryService() { throw Object.assign(new Error('x'), { name: 'NotFoundError' }); } });
  const b = load({ navigator: { bluetooth: f.bluetooth } }).api;
  await assert.rejects(b.connect('bluetooth'), (e) => e.code === 'BLE_NO_SERVICE' && /classic Bluetooth/.test(e.message));
  assert.equal(b.connected(), false);
});

function fakeUsb({ claimFails = false } = {}) {
  const log = { out: [], claimed: [], listeners: {} };
  const cfg = { interfaces: [
    { interfaceNumber: 0, alternates: [{ alternateSetting: 0, interfaceClass: 3, endpoints: [{ endpointNumber: 1, direction: 'in', type: 'interrupt' }] }] },
    { interfaceNumber: 1, alternates: [{ alternateSetting: 0, interfaceClass: 0xFF, endpoints: [{ endpointNumber: 2, direction: 'out', type: 'bulk' }] }] },
    { interfaceNumber: 2, alternates: [{ alternateSetting: 0, interfaceClass: 7, endpoints: [{ endpointNumber: 4, direction: 'in', type: 'bulk' }, { endpointNumber: 3, direction: 'out', type: 'bulk' }] }] }
  ] };
  const device = {
    vendorId: 0x0416, productId: 0x5011, serialNumber: 'SN1', productName: 'POS-80', opened: false, configuration: null,
    async open() { this.opened = true; }, async close() { this.opened = false; },
    async selectConfiguration() { this.configuration = cfg; },
    async claimInterface(n) {
      if (claimFails) { const e = new Error('Unable to claim interface.'); e.name = 'NetworkError'; throw e; }
      log.claimed.push(n);
    },
    async releaseInterface() {}, async selectAlternateInterface() {},
    async transferOut(ep, data) { log.out.push([ep, arr(data)]); return { status: 'ok', bytesWritten: data.length }; },
    async clearHalt() {}
  };
  const usb = { async requestDevice(o) { log.req = o; return device; }, async getDevices() { return [device]; },
    addEventListener(t, fn) { log.listeners[t] = fn; } };
  return { usb, device, log, cfg };
}

test('USB: claims the printer-class interface and writes to its bulk OUT endpoint', async () => {
  const f = fakeUsb();
  const { api, I: In } = load({ navigator: { usb: f.usb } });
  assert.deepEqual(plain(In.findBulkOut(f.cfg)), { iface: 2, alt: 0, ep: 3, score: 2 });
  assert.deepEqual(plain(await api.connect('usb')), { name: 'POS-80' });
  assert.deepEqual(plain(f.log.req), { filters: [] });
  assert.deepEqual(f.log.claimed, [2]);
  await api.printReceipt(SALE, SHOP, 'ms');
  assert.ok(f.log.out.every((o) => o[0] === 3 && o[1].length <= 4096));
  assert.deepEqual(f.log.out.flatMap((o) => o[1]), arr(api.encodeReceipt(SALE, SHOP, { paper: 58, lang: 'ms' })));
});

test('USB: unplug clears the connection, plugging back in reconnects', async () => {
  const f = fakeUsb();
  const { api } = load({ navigator: { usb: f.usb } });
  await api.connect('usb');
  f.device.opened = false;
  f.log.listeners.disconnect({ device: f.device });
  assert.equal(api.connected(), false);
  f.log.listeners.connect({ device: f.device });
  for (let i = 0; i < 50 && !api.connected(); i++) await sleep(5);
  assert.equal(api.connected(), true);
  await api.openDrawer();
  assert.deepEqual(f.log.out.at(-1), [3, [0x1B, 0x70, 0, 25, 250]]);
});

test('USB: a driver holding the device gives a clear message', async () => {
  const f = fakeUsb({ claimFails: true });
  const { api } = load({ navigator: { usb: f.usb } });
  await assert.rejects(api.connect('usb'), (e) => e.code === 'USB_BUSY' && /WinUSB/.test(e.message));
  assert.equal(f.device.opened, false);
  assert.equal(api.connected(), false);
});

function fakeSerial({ openFails = false } = {}) {
  const log = { opens: [], written: [], closes: 0 };
  const port = {
    readable: null, writable: null,
    getInfo() { return { usbVendorId: 0x0416, usbProductId: 0x5011 }; },
    async open(o) {
      if (openFails) { const e = new Error('Failed to open serial port.'); e.name = 'NetworkError'; throw e; }
      log.opens.push(o);
      this.readable = {};
      this.writable = { getWriter: () => ({ async write(c) { log.written.push(...arr(c)); }, releaseLock() {}, abort: async () => {} }) };
    },
    async close() { log.closes++; this.readable = null; this.writable = null; }
  };
  const serial = { async requestPort(o) { log.req = o; return port; }, async getPorts() { return [port]; }, addEventListener() {} };
  return { serial, port, log };
}

test('Serial: default 9600 baud, reopens at a new baud rate, remembered port', async () => {
  const f = fakeSerial();
  const storage = new FakeStorage();
  const { api } = load({ navigator: { serial: f.serial }, storage });
  assert.deepEqual(plain(await api.connect('serial')), { name: 'Serial printer (USB 0416:5011)' });
  assert.deepEqual(plain(f.log.req.allowedBluetoothServiceClassIds), ['00001101-0000-1000-8000-00805f9b34fb']);
  assert.equal(f.log.opens[0].baudRate, 9600);
  await api.openDrawer();
  assert.deepEqual(f.log.written, [0x1B, 0x70, 0, 25, 250]);
  api.saveSettings({ baud: 19200 });
  await api.openDrawer(); // queued after the reopen
  assert.equal(f.log.opens.at(-1).baudRate, 19200);
  assert.equal(f.log.closes, 1);
  await f.port.close();
  const again = load({ navigator: { serial: f.serial }, storage }).api;
  assert.equal(await again.reconnect(), true);
  assert.equal(f.log.opens.at(-1).baudRate, 19200);
});

test('Serial: a busy port gives a clear message', async () => {
  const f = fakeSerial({ openFails: true });
  const { api } = load({ navigator: { serial: f.serial } });
  await assert.rejects(api.connect('serial'), { code: 'SERIAL_BUSY' });
});

// ---------------------------------------------------------------- failure paths
test('no printer: clear, translated rejections; reconnect() resolves false', async () => {
  const { api } = load();
  await assert.rejects(api.printReceipt(SALE, SHOP, 'en'), { code: 'NO_PRINTER', message: 'No printer connected.' });
  await assert.rejects(api.printReceipt(SALE, SHOP, 'ms'), { code: 'NO_PRINTER', message: 'Tiada pencetak disambungkan.' });
  await assert.rejects(api.openDrawer(), { code: 'NO_PRINTER' });
  await assert.rejects(api.testPrint(SHOP, 'en'), { code: 'NO_PRINTER' });
  await assert.rejects(api.connect('bluetooth'), { code: 'UNSUPPORTED' });
  await assert.rejects(api.connect('fax'), { code: 'UNSUPPORTED' });
  assert.equal(await api.reconnect(), false);
  await api.disconnect();
  assert.equal(api.connected(), false);
  assert.equal(api.deviceName(), '');
  // a remembered device whose lookup throws still just resolves false
  const storage = new FakeStorage();
  storage.setItem('sm.print.last', JSON.stringify({ kind: 'usb', vendorId: 1, productId: 2 }));
  const b = load({ storage, navigator: { usb: { requestDevice() {}, async getDevices() { throw new Error('boom'); } } } }).api;
  assert.equal(await b.reconnect(), false);
});

test('disconnect() forgets the printer', async () => {
  const f = fakeUsb();
  const storage = new FakeStorage();
  const { api } = load({ navigator: { usb: f.usb }, storage });
  await api.connect('usb');
  await api.disconnect();
  assert.equal(api.connected(), false);
  assert.equal(storage.getItem('sm.print.last'), null);
  assert.equal(f.device.opened, false);
  assert.equal(await api.reconnect(), false);
});

test('timeouts reject with TIMEOUT and late failures are swallowed', async () => {
  const { I: In } = load();
  await assert.rejects(In.withTimeout(new Promise(() => {}), 10), { code: 'TIMEOUT' });
  const late = new Promise((_, rej) => setTimeout(() => rej(new Error('late')), 20));
  await assert.rejects(In.withTimeout(late, 5), { code: 'TIMEOUT' });
  await sleep(40);
  assert.equal(await In.withTimeout(Promise.resolve(5), 10), 5);
});

// ---------------------------------------------------------------- setup panel (minimal fake DOM)
class El {
  constructor(tag) { this.tagName = tag; this.children = []; this.attrs = {}; this.on = {}; this._text = ''; this.className = ''; this.style = {}; }
  appendChild(c) { this.children.push(c); return c; }
  setAttribute(k, v) { this.attrs[k] = String(v); }
  addEventListener(t, f) { (this.on[t] = this.on[t] || []).push(f); }
  set textContent(v) { this.children = []; this._text = String(v); }
  get textContent() { return this._text + this.children.map((c) => c.textContent).join(''); }
  fire(t) { (this.on[t] || []).forEach((f) => f({ target: this })); }
  all() { return [this, ...this.children.flatMap((c) => (c.all ? c.all() : []))]; }
}
const fakeDoc = () => ({ createElement: (t) => new El(t), createTextNode: (s) => ({ textContent: s }) });
const find = (root, tag, text) => root.all().find((e) => e.tagName === tag && (text === undefined || e.textContent.includes(text)));

test('panel: connect buttons only for supported kinds, Malay text, CSS classes', () => {
  const f = fakeUsb(), b = fakeBle();
  const { api } = load({ navigator: { usb: f.usb, bluetooth: b.bluetooth }, document: fakeDoc() });
  const el = api.panel('ms', SHOP);
  const buttons = el.all().filter((e) => e.tagName === 'button').map((e) => [e.className, e.textContent]);
  assert.deepEqual(buttons, [
    ['btn', 'Sambung Bluetooth'], ['btn', 'Sambung USB'],
    ['btn primary', 'Cetakan ujian'], ['btn', 'Buka laci'], ['btn', 'Putuskan sambungan']
  ]);
  assert.ok(!find(el, 'select', '115200'), 'no baud rate without Web Serial');
  const badge = el.all().find((e) => e.tagName === 'span' && e.className.startsWith('badge'));
  assert.equal(badge.className, 'badge warn');
  assert.equal(badge.textContent, 'Tidak disambungkan');
  assert.ok(el.all().some((e) => e.tagName === 'label' && e.className === 'field' && e.textContent.includes('Lebar kertas')));
  assert.equal(el.all().filter((e) => e.tagName === 'label' && e.className === 'check').length, 2);
  assert.ok(el.all().some((e) => e.className === 'muted'));
  assert.ok(find(el, 'button', 'Cetakan ujian').disabled, 'test print needs a printer');
});

test('panel: connecting, settings controls, baud for serial', async () => {
  const f = fakeUsb(), s = fakeSerial();
  const { api } = load({ navigator: { usb: f.usb, serial: s.serial }, document: fakeDoc() });
  const el = api.panel('en', SHOP);
  assert.ok(find(el, 'select', '115200'), 'baud rate select');
  find(el, 'button', 'Connect USB').fire('click');
  for (let i = 0; i < 50 && !api.connected(); i++) await sleep(5);
  await sleep(5);
  const badge = el.all().find((e) => e.tagName === 'span' && e.className.startsWith('badge'));
  assert.equal(badge.className, 'badge ok');
  assert.equal(badge.textContent, 'Connected: POS-80');
  assert.equal(find(el, 'button', 'Test print').disabled, false);
  const paper = find(el, 'select', '80 mm');
  paper.value = '80'; paper.fire('change');
  assert.equal(api.settings().paper, 80);
  const auto = find(el, 'label', 'after each sale').children[0];
  auto.checked = true; auto.fire('change');
  assert.equal(api.settings().autoPrint, true);
  const baud = find(el, 'select', '115200');
  baud.value = '38400'; baud.fire('change');
  assert.equal(api.settings().baud, 38400);
});

test('panel: reconnects the remembered printer in the background', async () => {
  const f = fakeUsb();
  const storage = new FakeStorage();
  storage.setItem('sm.print.last', JSON.stringify({ kind: 'usb', name: 'POS-80', vendorId: 0x0416, productId: 0x5011, serialNumber: 'SN1' }));
  const { api } = load({ navigator: { usb: f.usb }, storage, document: fakeDoc() });
  const el = api.panel('en', SHOP);
  assert.ok(el.textContent.includes('Connecting...'));
  assert.equal(find(el, 'button', 'Connect USB').disabled, false, 'buttons stay usable while reconnecting');
  for (let i = 0; i < 50 && !api.connected(); i++) await sleep(5);
  await sleep(5);
  assert.ok(el.textContent.includes('Connected: POS-80'));
  assert.equal(el.all().find((e) => e.tagName === 'span' && e.className.startsWith('badge')).className, 'badge ok');
});

test('panel: iPhone/iPad (no APIs) explains the print-dialog fallback', () => {
  const { api } = load({ document: fakeDoc() });
  const el = api.panel('en', SHOP);
  assert.ok(el.textContent.includes('iPhone and iPad'));
  assert.ok(!el.all().some((e) => e.tagName === 'button'));
  assert.ok(find(el, 'label', 'Print the receipt after each sale'));
});

// ---------------------------------------------------------------- run
let failed = 0;
for (const t of tests) {
  try {
    await t.fn();
    console.log('ok   ' + t.name);
  } catch (e) {
    failed++;
    console.log('FAIL ' + t.name + '\n     ' + String((e && e.stack) || e).split('\n').slice(0, 12).join('\n     '));
  }
}
await sleep(60);
if (unhandled.length) {
  failed++;
  console.log('FAIL unhandled promise rejections: ' + unhandled.map((e) => (e && e.message) || e).join('; '));
}
const testFailures = failed - (unhandled.length ? 1 : 0);
console.log(`\n${tests.length - testFailures}/${tests.length} passed` + (unhandled.length ? ', but there were unhandled rejections' : ''));
process.exit(failed ? 1 : 0);
