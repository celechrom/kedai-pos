// Sini Mart: receipt printing on thermal ESC/POS printers, and the cash drawer (kicked through the printer).
// No dependencies. Loaded by the till as a plain <script>; exposes window.SMPrint. Also loads in Node
// (module.exports) so static/escpos.test.mjs can check the bytes without hardware.
//
// Transports (Chrome / Edge on desktop and Android; iPhone and iPad have none of these APIs):
//   - Web Bluetooth: BLE printers. Data goes to a writable characteristic in 20-byte chunks.
//   - WebUSB: printers that show up as a raw USB device with a bulk OUT endpoint.
//   - Web Serial: USB "virtual COM" printers and paired classic-Bluetooth (SPP) printers.
// The last connection is remembered in localStorage; reconnect() reopens it without a user gesture
// when the browser still has permission for that device.
//
// Every user-visible string goes through the small en/ms dictionary at the bottom of this file.
// Everything printed goes through safe(): printable ASCII only, so cheap printers never print garbage
// and data (item names...) can never inject printer commands.
//
// Every function returning a Promise rejects only to its caller, with an Error that has a translated
// `message` and a `code` (NO_PRINTER, CANCELLED, TIMEOUT, UNSUPPORTED, ...). Callers should .catch().
(function (root, factory) {
  'use strict';
  var made = factory(root);
  if (typeof window !== 'undefined' && window) window.SMPrint = made.api;
  if (typeof module === 'object' && module && module.exports) {
    var out = {};
    Object.keys(made.api).forEach(function (k) { out[k] = made.api[k]; });
    out._internals = made.internals; // for the Node tests only; not part of window.SMPrint
    module.exports = out;
  }
})(typeof window !== 'undefined' ? window : (typeof globalThis !== 'undefined' ? globalThis : this), function (root) {
  'use strict';

  // ---------------------------------------------------------------- constants
  var ESC = 0x1B, GS = 0x1D, LF = 0x0A;
  var COLS = { 58: 32, 80: 48 };   // characters per line, font A
  var DOTS = { 58: 384, 80: 576 }; // printable dots per line at 203 dpi
  var BAUDS = [9600, 19200, 38400, 57600, 115200];
  var DEFAULTS = { paper: 58, autoPrint: false, openDrawerOnCash: false, baud: 9600 };
  var KEY_SETTINGS = 'sm.print.settings', KEY_LAST = 'sm.print.last';
  // BLE services used by common ESC/POS printers. The first three cover most cheap 58/80 mm printers.
  var BLE_SERVICES = [
    '000018f0-0000-1000-8000-00805f9b34fb',
    'e7810a71-73ae-499d-8c15-faa9aef0c3f2',
    '49535343-fe7d-4ae5-8fa9-9fafd205e455',
    '0000ff00-0000-1000-8000-00805f9b34fb',
    '0000ffe0-0000-1000-8000-00805f9b34fb',
    '0000fff0-0000-1000-8000-00805f9b34fb',
    '6e400001-b5a3-f393-e0a9-e50e24dcca9e'
  ];
  var SPP_UUID = '00001101-0000-1000-8000-00805f9b34fb'; // classic Bluetooth serial port profile
  var BLE_CHUNK = 20;    // fits the default ATT MTU (23) of every BLE module
  var BLE_GAP_MS = 20;   // pause between unacknowledged BLE writes so small printer buffers keep up
  var USB_CHUNK = 4096, SERIAL_CHUNK = 1024;
  var T_CONNECT = 12000, T_OPEN = 8000, T_WRITE = 10000, T_BLE_WRITE = 5000;
  // QR model 2, error correction M, byte mode: capacity per version 1..40.
  var QR_M_BYTES = [14, 26, 42, 62, 84, 106, 122, 152, 180, 213, 251, 287, 331, 362, 412, 450, 504, 560, 624, 666,
    711, 779, 857, 911, 997, 1059, 1125, 1190, 1264, 1370, 1452, 1538, 1628, 1722, 1809, 1911, 1989, 2099, 2213, 2331];
  var QR_EC = { L: 48, M: 49, Q: 50, H: 51 };

  function noop() {}
  function normLang(l) { return l === 'ms' ? 'ms' : 'en'; }
  function normPaper(p) { return Number(p) === 80 ? 80 : 58; }
  function num(v) { v = Number(v); return isFinite(v) ? v : 0; }

  // ---------------------------------------------------------------- text
  // Characters that NFKD + stripping accents doesn't turn into ASCII.
  var TRANSLIT = {
    '‘': "'", '’': "'", '‚': "'", '‛': "'", '′': "'", '´': "'", '‹': '<', '›': '>',
    '“': '"', '”': '"', '„': '"', '‟': '"', '″': '"', '«': '"', '»': '"',
    '×': 'x', '÷': '/', '⁄': '/', '∕': '/',
    '‐': '-', '‑': '-', '‒': '-', '–': '-', '—': '-', '―': '-', '−': '-',
    '•': '*', '∙': '*', '●': '*', '·': '-', '‧': '-', '…': '...',
    ' ': ' ', ' ': ' ', ' ': ' ', '　': ' ', ' ': ' ', ' ': ' ',
    '­': '', '​': '', '‌': '', '‍': '', '⁠': '', '﻿': '',
    'ß': 'ss', 'ẞ': 'SS', 'æ': 'ae', 'Æ': 'AE', 'œ': 'oe', 'Œ': 'OE',
    'ø': 'o', 'Ø': 'O', 'đ': 'd', 'Đ': 'D', 'ł': 'l', 'Ł': 'L', 'ı': 'i',
    'þ': 'th', 'Þ': 'Th', 'ð': 'd', 'Ð': 'D', 'ħ': 'h', 'Ħ': 'H',
    '©': '(c)', '®': '(R)', '°': 'deg', '±': '+/-', '¡': '!', '¿': '?', '§': 'S',
    '€': 'EUR', '£': 'GBP', '¥': 'JPY', '¢': 'c', '₹': 'Rs', '฿': 'THB', '₱': 'PHP',
    '₩': 'KRW', '₫': 'VND', '¤': '',
    '←': '<-', '→': '->', '≤': '<=', '≥': '>=', '≠': '!=', '≈': '~',
    '✓': 'v', '✔': 'v', '✕': 'x', '✖': 'x', '✗': 'x'
  };
  // One line of printable ASCII. Control characters (including ESC/GS) are dropped, anything that
  // can't be transliterated (e.g. Chinese or Tamil script) becomes a single '?'.
  function safe(s) {
    s = s === null || s === undefined ? '' : String(s);
    if (typeof s.normalize === 'function') {
      try { s = s.normalize('NFKD'); } catch (e) { /* keep as is */ }
    }
    s = s.replace(/[̀-ͯ]/g, '')
      .replace(/[\t\r\n\v\f]/g, ' ')
      .replace(/[\x00-\x1F\x7F-\x9F]/g, '')
      .replace(/[^\x20-\x7E]/g, function (c) { return Object.prototype.hasOwnProperty.call(TRANSLIT, c) ? TRANSLIT[c] : '￿'; })
      .replace(/￿+/g, '?');
    return s;
  }
  function wrapPara(text, width) {
    var words = safe(text).split(' ').filter(function (w) { return w.length; });
    var out = [], line = '';
    words.forEach(function (w) {
      if (line && line.length + 1 + w.length <= width) { line += ' ' + w; return; }
      if (line) { out.push(line); line = ''; }
      while (w.length > width) { out.push(w.slice(0, width)); w = w.slice(width); }
      line = w;
    });
    if (line || !out.length) out.push(line);
    return out;
  }
  // Word-wrap to `width` characters. Newlines in the text start new lines; words longer than a line are split.
  function wrap(text, width) {
    width = Math.max(1, Math.floor(width) || 1);
    var paras = (text === null || text === undefined ? '' : String(text)).split(/\r\n|\r|\n/);
    var out = [];
    paras.forEach(function (p) { out = out.concat(wrapPara(p, width)); });
    return out;
  }
  function spaces(n) { return n > 0 ? new Array(n + 1).join(' ') : ''; }
  // Label left, amount right. The label wraps in the space left of the amount (amount on the first line);
  // if the amount is too wide to share a line, it goes on its own line, right-aligned.
  function columns(left, right, cols, indent) {
    indent = indent || 0;
    right = safe(right).trim();
    var pad = spaces(indent);
    if (!right) return wrap(left, cols - indent).map(function (l) { return l ? pad + l : l; });
    var lw = cols - right.length - 1;
    if (lw - indent < Math.min(10, Math.floor(cols / 2))) {
      var ls = wrap(left, cols - indent).map(function (l) { return l ? pad + l : l; });
      if (right.length > cols) return ls.concat(wrap(right, cols));
      return ls.concat([spaces(cols - right.length) + right]);
    }
    var lines = wrap(left, lw - indent).map(function (l) { return l ? pad + l : l; });
    lines[0] = lines[0] + spaces(cols - right.length - lines[0].length) + right;
    return lines;
  }
  function chunk(bytes, size) {
    var out = [];
    for (var i = 0; i < bytes.length; i += size) out.push(bytes.slice(i, i + size));
    return out;
  }
  function money(m, shop) {
    shop = shop || {};
    var d = Math.min(4, Math.max(0, Math.floor(shop.decimals === undefined || shop.decimals === null ? 2 : num(shop.decimals))));
    var sym = shop.currency_symbol === undefined || shop.currency_symbol === null ? 'RM' : String(shop.currency_symbol);
    m = Math.round(num(m));
    var neg = m < 0, a = Math.abs(m), div = Math.pow(10, d);
    var ip = Math.floor(a / div).toString().replace(/\B(?=(\d{3})+(?!\d))/g, ',');
    var s = d > 0 ? ip + '.' + String(a % div).padStart(d, '0') : ip;
    return (neg ? '-' : '') + sym + s;
  }
  function qtyText(q) { return String(Math.round(num(q) * 1000) / 1000); }
  function pctText(p) { return String(Math.round(num(p) * 100) / 100); }

  // ---------------------------------------------------------------- encoder
  function Encoder(paper) {
    this.paper = normPaper(paper);
    this.cols = COLS[this.paper];
    this.w = 1; // current character width multiplier, for wrapping
    this.buf = [];
  }
  Encoder.prototype = {
    raw: function (arr) { for (var i = 0; i < arr.length; i++) this.buf.push(arr[i] & 0xFF); return this; },
    init: function () { this.w = 1; return this.raw([ESC, 0x40]); },
    align: function (a) { return this.raw([ESC, 0x61, a === 'center' ? 1 : a === 'right' ? 2 : 0]); },
    bold: function (on) { return this.raw([ESC, 0x45, on ? 1 : 0]); },
    // w, h: 1 (normal) or 2 (double)
    size: function (w, h) {
      w = w === 2 ? 2 : 1; h = h === 2 ? 2 : 1;
      this.w = w;
      return this.raw([GS, 0x21, ((w - 1) << 4) | (h - 1)]);
    },
    lf: function () { return this.raw([LF]); },
    feed: function (n) { return this.raw([ESC, 0x64, Math.max(0, Math.min(255, n | 0))]); },
    text: function (s) {
      s = safe(s);
      for (var i = 0; i < s.length; i++) this.buf.push(s.charCodeAt(i));
      return this;
    },
    line: function (s) { return this.text(s).lf(); },
    wrapped: function (s) {
      var self = this;
      wrap(s, Math.floor(this.cols / this.w)).forEach(function (l) { self.line(l); });
      return this;
    },
    cols2: function (left, right, indent) {
      var self = this;
      columns(left, right, Math.floor(this.cols / this.w), indent).forEach(function (l) { self.line(l); });
      return this;
    },
    rule: function () { return this.line(new Array(Math.floor(this.cols / this.w) + 1).join('-')); },
    // QR code (GS ( k): model 2, module size 1..16, error correction L/M/Q/H, then print.
    qr: function (data, size, ec) {
      var d = qrData(data);
      if (!d.length || d.length > QR_M_BYTES[39]) throw new RangeError('QR data must be 1 to ' + QR_M_BYTES[39] + ' bytes');
      var k = d.length + 3;
      size = Math.max(1, Math.min(16, size | 0 || 6));
      this.raw([GS, 0x28, 0x6B, 4, 0, 0x31, 0x41, 0x32, 0x00]);
      this.raw([GS, 0x28, 0x6B, 3, 0, 0x31, 0x43, size]);
      this.raw([GS, 0x28, 0x6B, 3, 0, 0x31, 0x45, QR_EC[ec] || QR_EC.M]);
      this.raw([GS, 0x28, 0x6B, k & 0xFF, (k >> 8) & 0xFF, 0x31, 0x50, 0x30]);
      for (var i = 0; i < d.length; i++) this.buf.push(d.charCodeAt(i));
      return this.raw([GS, 0x28, 0x6B, 3, 0, 0x31, 0x51, 0x30]);
    },
    cut: function () { return this.raw([GS, 0x56, 0x01]); },        // partial cut
    drawer: function () { return this.raw([ESC, 0x70, 0, 25, 250]); }, // pulse pin 2: 50 ms on, 500 ms off
    bytes: function () { return new Uint8Array(this.buf); }
  };
  // QR payloads are URLs: percent-encode anything outside printable ASCII.
  function qrData(s) {
    s = String(s === null || s === undefined ? '' : s).trim();
    if (/[^\x21-\x7E]/.test(s)) {
      try { s = encodeURI(s); } catch (e) { s = safe(s); }
    }
    return s.replace(/[^\x21-\x7E]/g, '');
  }
  // Largest module size (dots) that keeps the code plus its quiet zone on the paper; 0 if it can't fit.
  function qrSize(len, paper) {
    var v = 0;
    while (v < QR_M_BYTES.length && QR_M_BYTES[v] < len) v++;
    if (v >= QR_M_BYTES.length || len < 1) return 0;
    var modules = 17 + 4 * (v + 1);
    var size = Math.min(7, Math.floor(DOTS[normPaper(paper)] / (modules + 8)));
    return size >= 3 ? size : 0;
  }

  // ---------------------------------------------------------------- receipt layout
  // receipt: the /pos/receipts/{id} JSON (+ optional `change`, `taxes[{name, rate, kind, amount}]`,
  // payments[].reference). shop: {name, address, phone, header, footer, show_customer, currency_symbol,
  // decimals, einvoice_url}. opts: {paper: 58|80, lang: 'en'|'ms', openDrawer: bool, cut: bool (default true)}.
  function encodeReceipt(r, shop, opts) {
    r = r || {}; shop = shop || {}; opts = opts || {};
    var lang = normLang(opts.lang);
    var L = function (s) { return tr(lang, s); };
    var M = function (m) { return money(m, shop); };
    var e = new Encoder(opts.paper === undefined ? settings().paper : opts.paper);
    var refund = r.kind === 'refund';
    e.init();
    if (opts.openDrawer) e.drawer();
    e.align('center');
    if (shop.header) e.wrapped(shop.header);
    if (shop.name) e.bold(true).size(2, 2).wrapped(shop.name).size(1, 1).bold(false);
    if (shop.address) e.wrapped(shop.address);
    if (shop.phone) e.wrapped(L('Tel') + ': ' + shop.phone);
    e.lf();
    if (refund || r.cancelled) {
      e.bold(true).size(2, 2);
      if (refund) e.wrapped(L('REFUND'));
      if (r.cancelled) e.wrapped(L('CANCELLED'));
      e.size(1, 1).bold(false);
    }
    e.bold(true).wrapped(L('Receipt') + ' #' + (r.number === undefined || r.number === null ? '' : r.number)).bold(false);
    e.align('left');
    if (r.at) e.wrapped(r.at);
    if (r.employee) e.wrapped(L('Cashier') + ': ' + r.employee);
    if (shop.show_customer && r.customer) e.wrapped(L('Customer') + ': ' + r.customer);
    e.rule();
    (Array.isArray(r.lines) ? r.lines : []).forEach(function (l) {
      if (!l) return;
      e.cols2(String(l.name || '') + (l.variant ? ' (' + l.variant + ')' : ''), M(l.net));
      e.cols2(qtyText(l.quantity) + ' x ' + M(l.unit_price), '', 2);
      (Array.isArray(l.modifiers) ? l.modifiers : []).forEach(function (m) { if (m) e.cols2('+ ' + m, '', 2); });
    });
    e.rule();
    e.cols2(L('Subtotal'), M(r.gross));
    if (num(r.discount)) e.cols2(L('Discounts'), '-' + M(r.discount));
    if (Array.isArray(r.taxes) && r.taxes.length) {
      r.taxes.forEach(function (t) {
        if (!t) return;
        var label = String(t.name || L('Tax')) + (t.rate !== undefined && t.rate !== null ? ' ' + pctText(t.rate) + '%' : '');
        e.cols2(label + (t.kind === 'included' ? ' (' + L('incl.') + ')' : ''), M(t.amount));
      });
    } else {
      if (num(r.tax_added)) e.cols2(L('Tax'), M(r.tax_added));
      if (num(r.tax_included)) e.cols2(L('Tax') + ' (' + L('incl.') + ')', M(r.tax_included));
    }
    e.bold(true).size(1, 2).cols2(L(refund ? 'TOTAL REFUND' : 'TOTAL'), M(r.total)).size(1, 1).bold(false);
    var tip = num(r.tip), rounding = num(r.rounding);
    if (tip) e.cols2(L('Tip'), M(tip));
    if (rounding) e.cols2(L('Rounding'), M(rounding));
    if (tip || rounding) {
      var collected = r.collected === undefined || r.collected === null ? num(r.total) + tip + rounding : r.collected;
      e.bold(true).cols2(L(refund ? 'Refunded' : 'Paid'), M(collected)).bold(false);
    }
    (Array.isArray(r.payments) ? r.payments : []).forEach(function (p) {
      if (!p) return;
      e.cols2(String(p.name || ''), M(p.amount));
      if (p.reference) e.cols2(L('Ref') + ': ' + p.reference, '', 2);
    });
    if (!refund && num(r.change) > 0) e.bold(true).cols2(L('Change'), M(r.change)).bold(false);
    if (num(r.points_earned) > 0 || num(r.points_redeemed) > 0) {
      e.rule();
      if (num(r.points_earned) > 0) e.cols2(L('Points earned'), M(r.points_earned));
      if (num(r.points_redeemed) > 0) e.cols2(L('Points used'), M(r.points_redeemed));
    }
    if (shop.footer) e.lf().align('center').wrapped(shop.footer);
    var url = shop.einvoice_url ? qrData(shop.einvoice_url) : '';
    if (url && !r.cancelled) {
      e.lf().align('center').bold(true).wrapped(L('Request e-invoice')).bold(false);
      var sz = qrSize(url.length, e.paper);
      if (sz) e.qr(url, sz, 'M');
      e.wrapped(url); // for printers without QR support, and for typing in by hand
    }
    e.align('left').feed(4);
    if (opts.cut !== false) e.cut();
    return e.bytes();
  }

  function pad2(n) { return (n < 10 ? '0' : '') + n; }
  function encodeTest(shop, opts) {
    shop = shop || {}; opts = opts || {};
    var lang = normLang(opts.lang);
    var L = function (s) { return tr(lang, s); };
    var e = new Encoder(opts.paper === undefined ? settings().paper : opts.paper);
    var d = opts.now && typeof opts.now.getFullYear === 'function' ? opts.now : new Date();
    e.init().align('center').bold(true).size(2, 2).wrapped(L('Printer test')).size(1, 1).bold(false);
    if (shop.name) e.wrapped(shop.name);
    e.wrapped(d.getFullYear() + '-' + pad2(d.getMonth() + 1) + '-' + pad2(d.getDate()) + ' ' + pad2(d.getHours()) + ':' + pad2(d.getMinutes()));
    e.wrapped(L('Paper') + ': ' + L(e.paper === 80 ? '80 mm (48 characters)' : '58 mm (32 characters)'));
    e.lf().align('left');
    var ruler = '';
    for (var i = 1; i <= e.cols; i++) ruler += String(i % 10);
    e.line(ruler).rule();
    e.cols2(L('A sample item with a long name, to show how names wrap'), money(1250, shop));
    e.cols2('2 x ' + money(625, shop), '', 2);
    e.bold(true).size(1, 2).cols2(L('TOTAL'), money(1250, shop)).size(1, 1).bold(false).rule();
    e.wrapped(L('If you can read this, the printer works.'));
    e.lf().align('center').qr('Sini Mart printer test OK', qrSize(25, e.paper) || 4, 'M');
    e.align('left').feed(4).cut();
    return e.bytes();
  }

  // ---------------------------------------------------------------- storage + settings
  var mem = {};
  function storage() {
    if (typeof window === 'undefined') return null; // plain Node: no localStorage
    try { return root.localStorage || null; } catch (e) { return null; }
  }
  function load(key) {
    var s = storage(), v = null;
    try { v = s ? s.getItem(key) : (Object.prototype.hasOwnProperty.call(mem, key) ? mem[key] : null); } catch (e) { v = mem[key] || null; }
    if (!v) return null;
    try { return JSON.parse(v); } catch (e) { return null; }
  }
  function save(key, val) {
    var v = val === null ? null : JSON.stringify(val);
    var s = storage();
    try {
      if (s) { if (v === null) s.removeItem(key); else s.setItem(key, v); return; }
    } catch (e) { /* private mode or quota: fall back to memory */ }
    if (v === null) delete mem[key]; else mem[key] = v;
  }
  function normSettings(s) {
    s = s || {};
    var baud = Math.floor(Number(s.baud));
    return {
      paper: normPaper(s.paper === undefined ? DEFAULTS.paper : s.paper),
      autoPrint: s.autoPrint === undefined ? DEFAULTS.autoPrint : !!s.autoPrint,
      openDrawerOnCash: s.openDrawerOnCash === undefined ? DEFAULTS.openDrawerOnCash : !!s.openDrawerOnCash,
      baud: baud >= 300 && baud <= 921600 ? baud : DEFAULTS.baud
    };
  }
  function settings() { return normSettings(load(KEY_SETTINGS)); }
  function saveSettings(partial) {
    var before = settings();
    var next = normSettings(Object.assign({}, before, partial || {}));
    save(KEY_SETTINGS, next);
    var c = state.conn;
    if (c && c.kind === 'serial' && next.baud !== before.baud) {
      // reopen the port at the new speed, after any print in progress
      enqueue(function () { return c.reopen(); }).catch(function (e) { state.error = friendly(e, 'serial', state.lang); }).then(notify);
    }
    notify();
    return next;
  }

  // ---------------------------------------------------------------- errors + async helpers
  function perr(code, message) {
    var e = new Error(message);
    e.code = code;
    e.smPrint = true;
    return e;
  }
  function sleep(ms) { return new Promise(function (res) { setTimeout(res, ms); }); }
  // Rejects with TIMEOUT if `p` takes longer than `ms`. A late rejection of `p` is swallowed.
  function withTimeout(p, ms) {
    var timer;
    var guarded = Promise.resolve(p);
    guarded.catch(noop);
    var limit = new Promise(function (res, rej) {
      timer = setTimeout(function () { rej(perr('TIMEOUT', tr(state.lang, 'The printer did not respond in time. Check it is on and in range, then try again.'))); }, ms);
    });
    return Promise.race([guarded, limit]).then(function (v) { clearTimeout(timer); return v; }, function (e) { clearTimeout(timer); throw e; });
  }
  // Browser errors -> a clear, translated message.
  function friendly(e, kind, lang) {
    if (e && e.smPrint) return e;
    var name = (e && e.name) || '', msg = (e && e.message) || String(e || '');
    var L = function (s) { return tr(lang, s); };
    if (name === 'NotFoundError' && /cancel|no (device|port) selected|chooser/i.test(msg)) return perr('CANCELLED', L('No printer was chosen.'));
    if (/bluetooth adapter|adapter not available|bluetooth.*(unavailable|turned off|disabled)/i.test(msg)) return perr('BT_OFF', L('Bluetooth is off or not available on this device.'));
    if (name === 'NotFoundError' && kind === 'bluetooth') return perr('BLE_NO_SERVICE', L('This Bluetooth device has no printing service this app knows. It may be a classic Bluetooth printer: pair it in the system settings and use Serial port.'));
    if (kind === 'usb' && (name === 'SecurityError' || name === 'NetworkError' || name === 'InvalidStateError' || /claim|access denied/i.test(msg))) {
      return perr('USB_BUSY', L('Another driver or app is using this USB printer. On Windows, replace its driver with WinUSB (Zadig), or connect it as a Serial port instead.'));
    }
    if (name === 'SecurityError' || name === 'NotAllowedError') return perr('BLOCKED', L('The browser blocked access to the printer. Connect from a button on an https page.'));
    if (kind === 'serial' && (name === 'InvalidStateError' || name === 'NetworkError')) return perr('SERIAL_BUSY', L('The serial port could not be opened. Close other apps or tabs using it, check the baud rate, and try again.'));
    if (kind === 'bluetooth' && name === 'NetworkError') return perr('BLE_LOST', L('Lost the Bluetooth connection. Turn the printer off and on, then try again.'));
    var out = perr('PRINTER', tf(lang, 'Printer error: {}', msg || name || '?'));
    out.cause = e;
    return out;
  }
  function nav() { return root.navigator || {}; }
  function supported() {
    var n = nav();
    return {
      bluetooth: !!(n.bluetooth && typeof n.bluetooth.requestDevice === 'function'),
      usb: !!(n.usb && typeof n.usb.requestDevice === 'function'),
      serial: !!(n.serial && typeof n.serial.requestPort === 'function')
    };
  }

  // ---------------------------------------------------------------- state
  var state = { conn: null, lang: 'en', queue: Promise.resolve(), reconnecting: null, error: null };
  var listeners = [];
  function notify() {
    listeners.slice().forEach(function (fn) { try { fn(); } catch (e) { /* a panel's problem, not ours */ } });
  }
  // Print jobs run one at a time so receipts and drawer kicks never interleave on the wire.
  function enqueue(fn) {
    var run = state.queue.then(fn, fn);
    state.queue = run.catch(noop);
    return run;
  }

  // ---------------------------------------------------------------- Web Bluetooth
  var watched = typeof WeakSet === 'function' ? new WeakSet() : null;
  function bleConn(device, lang) {
    var c = { kind: 'bluetooth', device: device, name: safeName(device.name) || tr(lang, 'Bluetooth printer'), ch: null, mode: null };
    c.isOpen = function () { return !!(device.gatt && device.gatt.connected && c.ch); };
    c.reopen = function () { return bleAttach(c); };
    c.write = function (bytes) { return bleWrite(c, bytes); };
    c.close = function () {
      try { if (device.gatt && device.gatt.connected) device.gatt.disconnect(); } catch (e) { /* already gone */ }
      c.ch = null;
      return Promise.resolve();
    };
    c.info = function () { return { id: device.id || null }; };
    return c;
  }
  function bleScore(ch) {
    var p = ch && ch.properties;
    if (!p || !(p.write || p.writeWithoutResponse)) return -1;
    return (p.notify || p.indicate ? 0 : 2) + (p.write ? 1 : 0);
  }
  async function bleAttach(c) {
    var d = c.device;
    if (!d.gatt) throw perr('BLE_NO_GATT', tr(state.lang, 'This Bluetooth device has no printing service this app knows. It may be a classic Bluetooth printer: pair it in the system settings and use Serial port.'));
    c.ch = null;
    var server;
    try {
      server = await withTimeout(d.gatt.connect(), T_CONNECT);
    } catch (e) {
      try { d.gatt.disconnect(); } catch (x) { /* cancels a connect still pending after a timeout */ }
      throw e;
    }
    var services = [];
    try { services = (await withTimeout(server.getPrimaryServices(), T_OPEN)) || []; } catch (e) { services = []; }
    if (!services.length) {
      for (var i = 0; i < BLE_SERVICES.length; i++) {
        try { services.push(await withTimeout(server.getPrimaryService(BLE_SERVICES[i]), T_OPEN)); } catch (e) { /* not on this printer */ }
      }
    }
    var rank = function (s) { var i = BLE_SERVICES.indexOf(String(s.uuid || '').toLowerCase()); return i < 0 ? 99 : i; };
    services.sort(function (a, b) { return rank(a) - rank(b); });
    for (var j = 0; j < services.length && !c.ch; j++) {
      var chars = [];
      try { chars = (await withTimeout(services[j].getCharacteristics(), T_OPEN)) || []; } catch (e) { chars = []; }
      var best = null;
      chars.forEach(function (ch) { if (bleScore(ch) >= 0 && (!best || bleScore(ch) > bleScore(best))) best = ch; });
      c.ch = best;
    }
    if (!c.ch) {
      try { d.gatt.disconnect(); } catch (e) { /* ignore */ }
      throw perr('BLE_NO_SERVICE', tr(state.lang, 'This Bluetooth device has no printing service this app knows. It may be a classic Bluetooth printer: pair it in the system settings and use Serial port.'));
    }
    // Acknowledged writes when possible: slower, but nothing gets lost and errors surface.
    c.mode = c.ch.properties.write && typeof c.ch.writeValueWithResponse === 'function' ? 'resp' : 'noresp';
    if (watched && !watched.has(d) && typeof d.addEventListener === 'function') {
      watched.add(d);
      d.addEventListener('gattserverdisconnected', function () { if (state.conn && state.conn.device === d) notify(); });
    }
  }
  function bleWriteOne(c, part) {
    var ch = c.ch, p;
    if (c.mode === 'resp') p = ch.writeValueWithResponse(part);
    else if (typeof ch.writeValueWithoutResponse === 'function') p = ch.writeValueWithoutResponse(part);
    else p = ch.writeValue(part);
    return withTimeout(p, T_BLE_WRITE).then(function () { return c.mode === 'resp' ? null : sleep(BLE_GAP_MS); });
  }
  async function bleWrite(c, bytes) {
    if (!c.isOpen()) await bleAttach(c);
    var parts = chunk(bytes, BLE_CHUNK);
    for (var i = 0; i < parts.length; i++) {
      try {
        await bleWriteOne(c, parts[i]);
      } catch (e) {
        // Some printers advertise acknowledged writes but reject them: switch mode once, from the start.
        if (i === 0 && c.mode === 'resp' && c.ch.properties.writeWithoutResponse) { c.mode = 'noresp'; i = -1; continue; }
        throw e;
      }
    }
  }
  function waitAdvert(device, ms) {
    if (typeof device.watchAdvertisements !== 'function') return Promise.reject(new Error('no watchAdvertisements'));
    var ctl = typeof AbortController === 'function' ? new AbortController() : null;
    var onAd;
    var seen = new Promise(function (res) { onAd = function () { res(); }; device.addEventListener('advertisementreceived', onAd); });
    var watching = Promise.resolve().then(function () { return device.watchAdvertisements(ctl ? { signal: ctl.signal } : undefined); });
    return withTimeout(watching.then(function () { return seen; }), ms).then(function (v) { cleanup(); return v; }, function (e) { cleanup(); throw e; });
    function cleanup() {
      try { device.removeEventListener('advertisementreceived', onAd); } catch (e) { /* ignore */ }
      try { if (ctl) ctl.abort(); } catch (e) { /* ignore */ }
    }
  }
  async function bleRevive(device) {
    var c = bleConn(device, state.lang);
    try {
      await bleAttach(c);
    } catch (e) {
      // A remembered printer usually has to be seen advertising before Chrome can connect to it again.
      await waitAdvert(device, 6000);
      await bleAttach(c);
    }
    return c;
  }

  // ---------------------------------------------------------------- WebUSB
  function findBulkOut(cfg) {
    var best = null;
    ((cfg && cfg.interfaces) || []).forEach(function (itf) {
      (itf.alternates || []).forEach(function (alt) {
        (alt.endpoints || []).forEach(function (ep) {
          if (ep.direction !== 'out' || ep.type !== 'bulk') return;
          var score = alt.interfaceClass === 7 ? 2 : alt.interfaceClass === 0xFF ? 1 : 0; // 7 = printer class
          if (!best || score > best.score) best = { iface: itf.interfaceNumber, alt: alt.alternateSetting || 0, ep: ep.endpointNumber, score: score };
        });
      });
    });
    return best;
  }
  function usbConn(device, lang) {
    var c = { kind: 'usb', device: device, name: safeName(device.productName) || tr(lang, 'USB printer'), ep: null, iface: null };
    c.isOpen = function () { return !!device.opened && c.ep !== null; };
    c.reopen = function () { return usbAttach(c); };
    c.write = async function (bytes) {
      if (!c.isOpen()) await usbAttach(c);
      var parts = chunk(bytes, USB_CHUNK);
      for (var i = 0; i < parts.length; i++) {
        var res = await withTimeout(device.transferOut(c.ep, parts[i]), T_WRITE);
        if (!res || res.status !== 'ok') {
          if (res && res.status === 'stall') { try { await device.clearHalt('out', c.ep); } catch (e) { /* ignore */ } }
          throw perr('WRITE', tf(state.lang, 'The printer did not accept the data ({}).', (res && res.status) || '?'));
        }
      }
    };
    c.close = async function () {
      try { if (c.iface !== null && device.opened) await device.releaseInterface(c.iface); } catch (e) { /* ignore */ }
      try { if (device.opened) await device.close(); } catch (e) { /* ignore */ }
      c.ep = null; c.iface = null;
    };
    c.info = function () { return { vendorId: device.vendorId, productId: device.productId, serialNumber: device.serialNumber || null }; };
    return c;
  }
  async function usbAttach(c) {
    var d = c.device;
    try {
      if (!d.opened) await withTimeout(d.open(), T_OPEN);
      if (!d.configuration) await withTimeout(d.selectConfiguration(1), T_OPEN);
      var pick = findBulkOut(d.configuration);
      if (!pick) throw perr('USB_NO_ENDPOINT', tr(state.lang, 'This USB device has no printer output. Choose the printer itself, or connect it as a Serial port.'));
      await withTimeout(d.claimInterface(pick.iface), T_OPEN);
      if (pick.alt) { try { await d.selectAlternateInterface(pick.iface, pick.alt); } catch (e) { /* most printers have one setting */ } }
      c.ep = pick.ep; c.iface = pick.iface;
    } catch (e) {
      try { if (d.opened) await d.close(); } catch (x) { /* ignore */ }
      throw friendly(e, 'usb', state.lang);
    }
  }

  // ---------------------------------------------------------------- Web Serial
  function hex4(n) { return ('0000' + Number(n).toString(16)).slice(-4); }
  function serialConn(port, lang) {
    var info = {};
    try { info = (typeof port.getInfo === 'function' && port.getInfo()) || {}; } catch (e) { info = {}; }
    var name = info.bluetoothServiceClassId ? tr(lang, 'Bluetooth serial printer')
      : info.usbVendorId !== undefined && info.usbVendorId !== null ? tr(lang, 'Serial printer') + ' (USB ' + hex4(info.usbVendorId) + ':' + hex4(info.usbProductId) + ')'
      : tr(lang, 'Serial printer');
    var c = { kind: 'serial', port: port, name: name, baud: null };
    c.isOpen = function () { return !!port.writable; };
    c.reopen = function () { return serialAttach(c, settings().baud); };
    c.write = async function (bytes) {
      if (!port.writable || c.baud !== settings().baud) await serialAttach(c, settings().baud);
      var w = port.writable.getWriter();
      try {
        var parts = chunk(bytes, SERIAL_CHUNK);
        for (var i = 0; i < parts.length; i++) await withTimeout(w.write(parts[i]), T_WRITE);
      } catch (e) {
        // A stuck write: abort so the port can be reopened on the next print.
        try { var a = w.abort(); if (a && a.catch) a.catch(noop); } catch (x) { /* ignore */ }
        throw e;
      } finally {
        try { w.releaseLock(); } catch (x) { /* ignore */ }
      }
    };
    c.close = async function () {
      try { if (port.writable || port.readable) await withTimeout(port.close(), 3000); } catch (e) { /* ignore */ }
    };
    c.info = function () {
      return { usbVendorId: info.usbVendorId === undefined ? null : info.usbVendorId, usbProductId: info.usbProductId === undefined ? null : info.usbProductId,
               bluetoothServiceClassId: info.bluetoothServiceClassId || null };
    };
    return c;
  }
  async function serialAttach(c, baud) {
    var p = c.port;
    if (p.writable && c.baud === baud) return;
    if (p.writable || p.readable) { try { await withTimeout(p.close(), 3000); } catch (e) { /* reopen anyway */ } }
    try {
      await withTimeout(p.open({ baudRate: baud, dataBits: 8, stopBits: 1, parity: 'none', flowControl: 'none' }), T_OPEN);
    } catch (e) {
      throw friendly(e, 'serial', state.lang);
    }
    c.baud = baud;
  }

  // ---------------------------------------------------------------- connection management
  function safeName(n) { return n ? safe(n).trim().slice(0, 60) : ''; }
  function remember(c) {
    var rec = c.info();
    rec.kind = c.kind;
    rec.name = c.name;
    save(KEY_LAST, rec);
  }
  function handle(c) { return c ? c.device || c.port : null; }
  async function setConn(c) {
    var old = state.conn;
    state.conn = c;
    state.error = null;
    // closing a stale wrapper of the same device would cut the link we just opened
    if (old && old !== c && handle(old) !== handle(c)) { try { await old.close(); } catch (e) { /* ignore */ } }
    remember(c);
    notify();
  }
  async function open(kind, dev) {
    var c = kind === 'bluetooth' ? bleConn(dev, state.lang) : kind === 'usb' ? usbConn(dev, state.lang) : serialConn(dev, state.lang);
    if (state.conn && handle(state.conn) === dev) {
      // same device picked again: release it before reopening
      var old = state.conn; state.conn = null;
      try { await old.close(); } catch (e) { /* ignore */ }
    }
    try {
      if (kind === 'bluetooth') await bleAttach(c);
      else if (kind === 'usb') await usbAttach(c);
      else await serialAttach(c, settings().baud);
    } catch (e) {
      throw friendly(e, kind, state.lang);
    }
    await setConn(c);
    return c;
  }
  var KIND_LABEL = { bluetooth: 'Bluetooth', usb: 'USB', serial: 'Serial port' };
  // Must be called from a user gesture (click): it opens the browser's device chooser.
  function connect(kind) {
    var lang = state.lang, n = nav(), req;
    try {
      if (!KIND_LABEL[kind]) throw perr('UNSUPPORTED', tf(lang, 'Unknown printer type: {}', kind));
      if (!supported()[kind]) throw perr('UNSUPPORTED', tf(lang, 'This browser does not support {} printers.', tr(lang, KIND_LABEL[kind])));
      if (kind === 'bluetooth') req = n.bluetooth.requestDevice({ acceptAllDevices: true, optionalServices: BLE_SERVICES.slice() });
      else if (kind === 'usb') req = n.usb.requestDevice({ filters: [] });
      else req = n.serial.requestPort({ allowedBluetoothServiceClassIds: [SPP_UUID] });
    } catch (e) {
      return Promise.reject(friendly(e, kind, lang));
    }
    return Promise.resolve(req)
      .catch(function (e) { throw friendly(e, kind, lang); })
      .then(function (dev) {
        if (!dev) throw perr('CANCELLED', tr(lang, 'No printer was chosen.'));
        return enqueue(function () { return open(kind, dev); });
      })
      .then(function (c) { return { name: c.name }; }, function (e) { state.error = e.code === 'CANCELLED' ? state.error : e; notify(); throw e; });
  }
  function matchUsb(d, last) {
    return d && d.vendorId === last.vendorId && d.productId === last.productId && (!last.serialNumber || !d.serialNumber || d.serialNumber === last.serialNumber);
  }
  function portInfo(p) { try { return (typeof p.getInfo === 'function' && p.getInfo()) || {}; } catch (e) { return {}; } }
  function matchPort(p, last) {
    var i = portInfo(p);
    if (last.bluetoothServiceClassId) return i.bluetoothServiceClassId === last.bluetoothServiceClassId;
    if (last.usbVendorId !== null && last.usbVendorId !== undefined) return i.usbVendorId === last.usbVendorId && i.usbProductId === last.usbProductId;
    return false;
  }
  async function revive(last) {
    var n = nav();
    if (last.kind === 'usb' && n.usb && typeof n.usb.getDevices === 'function') {
      var devs = (await n.usb.getDevices()) || [];
      var d = devs.filter(function (x) { return matchUsb(x, last); })[0];
      if (!d) return null;
      var u = usbConn(d, state.lang); await usbAttach(u); return u;
    }
    if (last.kind === 'serial' && n.serial && typeof n.serial.getPorts === 'function') {
      var ports = (await n.serial.getPorts()) || [];
      var p = ports.filter(function (x) { return matchPort(x, last); })[0] || (ports.length === 1 ? ports[0] : null);
      if (!p) return null;
      var s = serialConn(p, state.lang); await serialAttach(s, settings().baud); return s;
    }
    if (last.kind === 'bluetooth' && n.bluetooth && typeof n.bluetooth.getDevices === 'function') {
      var bds = (await n.bluetooth.getDevices()) || [];
      var b = bds.filter(function (x) { return last.id && x.id === last.id; })[0];
      if (!b) return null;
      return bleRevive(b);
    }
    return null;
  }
  // Silently reopen the last printer (no chooser). Resolves true/false; never rejects.
  function reconnect() {
    if (state.conn && state.conn.isOpen()) return Promise.resolve(true);
    if (state.reconnecting) return state.reconnecting;
    var p = (async function () {
      if (state.conn) {
        try { await state.conn.reopen(); } catch (e) { /* fall through to the stored device */ }
        if (state.conn && state.conn.isOpen()) return true;
      }
      var last = load(KEY_LAST);
      if (!last || !last.kind) return false;
      var c = await revive(last);
      if (!c) return false;
      await setConn(c);
      return true;
    })().catch(function () { return false; }).then(function (ok) { state.reconnecting = null; notify(); return ok; });
    state.reconnecting = p;
    return p;
  }
  // A printer is selected and not known to be unplugged. A sleeping BLE printer still counts:
  // it is reconnected when the next job is sent.
  function connected() { return !!state.conn; }
  function deviceName() { return state.conn ? state.conn.name : ''; }
  // Forget the printer (no silent reconnect until connect() is used again). Never rejects.
  function disconnect() {
    var c = state.conn;
    state.conn = null;
    state.error = null;
    save(KEY_LAST, null);
    notify();
    return enqueue(function () { return c ? c.close() : null; }).catch(noop).then(function () { notify(); });
  }
  async function ensure(lang) {
    var c = state.conn;
    if (c) {
      if (c.isOpen()) return c;
      try { await c.reopen(); } catch (e) { throw friendly(e, c.kind, lang); }
      if (state.conn === c && c.isOpen()) { notify(); return c; }
    }
    if (await reconnect()) return state.conn;
    throw perr('NO_PRINTER', tr(lang, 'No printer connected.'));
  }
  function send(bytes, lang) {
    lang = normLang(lang || state.lang);
    return enqueue(async function () {
      var c = await ensure(lang);
      try {
        await c.write(bytes);
        state.error = null;
      } catch (e) {
        throw friendly(e, c.kind, lang);
      }
    }).catch(function (e) {
      state.error = e;
      notify();
      throw e;
    });
  }
  function printReceipt(receipt, shop, lang) {
    lang = normLang(lang || state.lang);
    state.lang = lang; // later openDrawer() errors use the till's language too
    var bytes;
    try {
      bytes = encodeReceipt(receipt, shop, { paper: settings().paper, lang: lang });
    } catch (e) {
      return Promise.reject(perr('ENCODE', tf(lang, 'Could not build the receipt: {}', (e && e.message) || e)));
    }
    return send(bytes, lang);
  }
  function openDrawer() { return send(new Encoder(58).drawer().bytes()); }
  function testPrint(shop, lang) {
    lang = normLang(lang || state.lang);
    state.lang = lang;
    var bytes;
    try { bytes = encodeTest(shop, { paper: settings().paper, lang: lang }); } catch (e) { return Promise.reject(perr('ENCODE', tf(lang, 'Could not build the receipt: {}', (e && e.message) || e))); }
    return send(bytes, lang);
  }

  // Plugging a remembered USB / serial printer back in reconnects it; unplugging clears the connection.
  (function watchPlug() {
    var n = nav();
    var on = function (target, type, fn) { if (target && typeof target.addEventListener === 'function') target.addEventListener(type, fn); };
    var plugged = function (kind) {
      return function () {
        var last = load(KEY_LAST);
        if (!state.conn && last && last.kind === kind) reconnect().catch(noop);
      };
    };
    on(n.usb, 'connect', plugged('usb'));
    on(n.serial, 'connect', plugged('serial'));
    on(n.usb, 'disconnect', function (e) {
      if (state.conn && state.conn.kind === 'usb' && e && state.conn.device === e.device) { state.conn = null; notify(); }
    });
    on(n.serial, 'disconnect', function (e) {
      var port = e && (e.port || e.target);
      if (state.conn && state.conn.kind === 'serial' && state.conn.port === port) { state.conn = null; notify(); }
    });
  })();

  // ---------------------------------------------------------------- setup panel
  function panel(lang, shop) {
    lang = normLang(lang);
    state.lang = lang;
    var doc = root.document;
    if (!doc || typeof doc.createElement !== 'function') throw new Error('SMPrint.panel needs a document');
    var L = function (s) { return tr(lang, s); };
    var h = function (tag, attrs) {
      var el = doc.createElement(tag);
      Object.keys(attrs || {}).forEach(function (k) {
        var v = attrs[k];
        if (v === null || v === undefined) return;
        if (k === 'text') el.textContent = v;
        else if (k === 'class') el.className = v;
        else if (k.slice(0, 2) === 'on') el.addEventListener(k.slice(2), v);
        else if (k === 'checked' || k === 'disabled' || k === 'value' || k === 'selected') el[k] = v;
        else el.setAttribute(k, v);
      });
      var add = function (c) {
        if (c === null || c === undefined || c === false) return;
        if (Array.isArray(c)) c.forEach(add);
        else el.appendChild(typeof c === 'string' ? doc.createTextNode(c) : c);
      };
      for (var i = 2; i < arguments.length; i++) add(arguments[i]);
      return el;
    };
    var option = function (value, text, sel) { return h('option', { value: String(value), text: text, selected: sel ? true : null }); };
    var sup = supported(), any = sup.bluetooth || sup.usb || sup.serial;
    var s = settings();
    var busy = false;
    var badge = h('span', { class: 'badge warn' });
    var note = h('p', { class: 'muted', role: 'status', 'aria-live': 'polite', style: 'margin:0' });
    var say = function (text, isError) { note.className = isError ? 'alert' : 'muted'; note.textContent = text || ''; };
    var run = function (label, fn, done) {
      if (busy) return;
      busy = true; say(label); refresh();
      var p;
      try { p = fn(); } catch (e) { p = Promise.reject(e); }
      Promise.resolve(p).then(function (r) { say(done(r)); }, function (e) { say((e && e.message) || String(e), !(e && e.code === 'CANCELLED')); })
        .then(function () { busy = false; refresh(); });
    };

    var connectBtns = ['bluetooth', 'usb', 'serial'].filter(function (k) { return sup[k]; }).map(function (k) {
      return h('button', { class: 'btn', type: 'button', text: tf(lang, 'Connect {}', L(KIND_LABEL[k])),
        onclick: function () { run(L('Connecting...'), function () { return connect(k); }, function (r) { return tf(lang, 'Connected: {}', r.name); }); } });
    });
    var paper = h('select', { onchange: function () { saveSettings({ paper: Number(paper.value) }); } },
      option(58, L('58 mm (32 characters)'), s.paper === 58), option(80, L('80 mm (48 characters)'), s.paper === 80));
    paper.value = String(s.paper);
    var auto = h('input', { type: 'checkbox', checked: s.autoPrint, onchange: function () { saveSettings({ autoPrint: !!auto.checked }); } });
    var drawer = h('input', { type: 'checkbox', checked: s.openDrawerOnCash, onchange: function () { saveSettings({ openDrawerOnCash: !!drawer.checked }); } });
    var bauds = BAUDS.indexOf(s.baud) < 0 ? BAUDS.concat([s.baud]) : BAUDS;
    var baud = h('select', { onchange: function () { saveSettings({ baud: Number(baud.value) }); } },
      bauds.map(function (b) { return option(b, String(b), b === s.baud); }));
    baud.value = String(s.baud);
    var testBtn = h('button', { class: 'btn primary', type: 'button', text: L('Test print'),
      onclick: function () { run(L('Printing...'), function () { return testPrint(shop, lang); }, function () { return L('Printed.'); }); } });
    var drawerBtn = h('button', { class: 'btn', type: 'button', text: L('Open drawer'),
      onclick: function () { run(L('Printing...'), openDrawer, function () { return L('Drawer opened.'); }); } });
    var discBtn = h('button', { class: 'btn', type: 'button', text: L('Disconnect'),
      onclick: function () { run('', disconnect, function () { return L('Disconnected.'); }); } });

    var el = h('div', { class: 'sm-print', style: 'display:grid;gap:12px' },
      h('div', { style: 'display:flex;gap:8px;align-items:center;flex-wrap:wrap' }, h('strong', { text: L('Receipt printer') }), badge),
      any ? null : h('p', { class: 'muted', style: 'margin:0', text: L('This browser can\'t talk to receipt printers directly (iPhone and iPad can\'t). Receipts open in the normal print dialog instead. For a thermal printer, use Chrome or Edge on a computer or an Android device.') }),
      any ? h('div', { class: 'form-actions' }, connectBtns) : null,
      sup.bluetooth ? h('p', { class: 'muted', style: 'margin:0;font-size:13px',
        text: L(sup.serial ? 'Bluetooth printer not in the list? Many are "classic" Bluetooth: pair it in the system settings, then use Serial port.'
                           : 'Bluetooth printer not in the list? It may be a "classic" Bluetooth printer, which this browser can\'t use. Use a BLE or USB printer.') }) : null,
      note,
      any ? h('label', { class: 'field' }, h('span', { text: L('Paper width') }), paper) : null,
      h('label', { class: 'check' }, auto, L('Print the receipt after each sale')),
      any ? h('label', { class: 'check' }, drawer, L('Open the cash drawer on cash sales')) : null,
      sup.serial ? h('label', { class: 'field' }, h('span', { text: L('Baud rate (serial printers)') }), baud) : null,
      any ? h('div', { class: 'form-actions' }, testBtn, drawerBtn, discBtn) : null);

    var seen = false;
    function refresh() {
      if (el.isConnected) seen = true;
      else if (seen) { listeners = listeners.filter(function (f) { return f !== refresh; }); return; }
      var c = state.conn;
      badge.className = 'badge ' + (c && c.isOpen() ? 'ok' : 'warn');
      badge.textContent = !c ? L('Not connected') : c.isOpen() ? tf(lang, 'Connected: {}', c.name) : tf(lang, '{} (reconnects when printing)', c.name);
      connectBtns.forEach(function (b) { b.disabled = busy; });
      testBtn.disabled = drawerBtn.disabled = discBtn.disabled = busy || !c;
      if (!busy && state.error && !note.textContent) say(state.error.message, true);
    }
    listeners.push(refresh);
    refresh();
    if (any && !state.conn && load(KEY_LAST)) {
      // background reconnect (a sleeping BLE printer can take a while): buttons stay usable
      var waiting = L('Connecting...');
      say(waiting);
      reconnect().then(function (ok) {
        if (note.textContent === waiting) say(ok ? tf(lang, 'Connected: {}', deviceName()) : '');
        refresh();
      });
    }
    return el;
  }

  // ---------------------------------------------------------------- translations
  var MS = {
    // printed
    'Receipt': 'Resit',
    'REFUND': 'BAYARAN BALIK',
    'CANCELLED': 'DIBATALKAN',
    'Tel': 'Tel',
    'Cashier': 'Juruwang',
    'Customer': 'Pelanggan',
    'Subtotal': 'Subjumlah',
    'Discounts': 'Diskaun',
    'Tax': 'Cukai',
    'incl.': 'termasuk',
    'TOTAL': 'JUMLAH',
    'TOTAL REFUND': 'JUMLAH BAYARAN BALIK',
    'Tip': 'Tip',
    'Rounding': 'Pembundaran',
    'Paid': 'Dibayar',
    'Refunded': 'Dibayar balik',
    'Ref': 'Ruj',
    'Change': 'Baki',
    'Points earned': 'Mata diperoleh',
    'Points used': 'Mata digunakan',
    'Request e-invoice': 'Mohon e-invois',
    'Printer test': 'Ujian pencetak',
    'Paper': 'Kertas',
    'A sample item with a long name, to show how names wrap': 'Contoh item dengan nama yang panjang, untuk menunjukkan lipatan baris',
    'If you can read this, the printer works.': 'Jika anda boleh membaca ini, pencetak berfungsi.',
    // panel
    'Receipt printer': 'Pencetak resit',
    'Bluetooth': 'Bluetooth',
    'USB': 'USB',
    'Serial port': 'Port bersiri',
    'Connect {}': 'Sambung {}',
    'Connected: {}': 'Disambungkan: {}',
    '{} (reconnects when printing)': '{} (disambung semula semasa mencetak)',
    'Not connected': 'Tidak disambungkan',
    'Connecting...': 'Menyambung...',
    'Printing...': 'Mencetak...',
    'Printed.': 'Sudah dicetak.',
    'Drawer opened.': 'Laci dibuka.',
    'Disconnected.': 'Sambungan diputuskan.',
    'Paper width': 'Lebar kertas',
    '58 mm (32 characters)': '58 mm (32 aksara)',
    '80 mm (48 characters)': '80 mm (48 aksara)',
    'Print the receipt after each sale': 'Cetak resit selepas setiap jualan',
    'Open the cash drawer on cash sales': 'Buka laci tunai bagi jualan tunai',
    'Baud rate (serial printers)': 'Kadar baud (pencetak bersiri)',
    'Test print': 'Cetakan ujian',
    'Open drawer': 'Buka laci',
    'Disconnect': 'Putuskan sambungan',
    'This browser can\'t talk to receipt printers directly (iPhone and iPad can\'t). Receipts open in the normal print dialog instead. For a thermal printer, use Chrome or Edge on a computer or an Android device.':
      'Pelayar ini tidak boleh berhubung terus dengan pencetak resit (iPhone dan iPad tidak boleh). Resit akan dibuka dalam dialog cetak biasa. Untuk pencetak terma, guna Chrome atau Edge pada komputer atau peranti Android.',
    'Bluetooth printer not in the list? Many are "classic" Bluetooth: pair it in the system settings, then use Serial port.':
      'Pencetak Bluetooth tiada dalam senarai? Banyak pencetak menggunakan Bluetooth "klasik": pasangkannya dalam tetapan sistem, kemudian guna Port bersiri.',
    'Bluetooth printer not in the list? It may be a "classic" Bluetooth printer, which this browser can\'t use. Use a BLE or USB printer.':
      'Pencetak Bluetooth tiada dalam senarai? Mungkin ia pencetak Bluetooth "klasik", yang tidak boleh digunakan oleh pelayar ini. Guna pencetak BLE atau USB.',
    'Bluetooth printer': 'Pencetak Bluetooth',
    'USB printer': 'Pencetak USB',
    'Serial printer': 'Pencetak bersiri',
    'Bluetooth serial printer': 'Pencetak bersiri Bluetooth',
    // errors
    'No printer connected.': 'Tiada pencetak disambungkan.',
    'No printer was chosen.': 'Tiada pencetak dipilih.',
    'Unknown printer type: {}': 'Jenis pencetak tidak dikenali: {}',
    'This browser does not support {} printers.': 'Pelayar ini tidak menyokong pencetak {}.',
    'The printer did not respond in time. Check it is on and in range, then try again.':
      'Pencetak tidak memberi respons dalam masa. Pastikan ia hidup dan berdekatan, kemudian cuba lagi.',
    'The printer did not accept the data ({}).': 'Pencetak tidak menerima data ({}).',
    'Bluetooth is off or not available on this device.': 'Bluetooth dimatikan atau tiada pada peranti ini.',
    'This Bluetooth device has no printing service this app knows. It may be a classic Bluetooth printer: pair it in the system settings and use Serial port.':
      'Peranti Bluetooth ini tiada perkhidmatan cetakan yang dikenali. Mungkin ia pencetak Bluetooth klasik: pasangkannya dalam tetapan sistem dan guna Port bersiri.',
    'Lost the Bluetooth connection. Turn the printer off and on, then try again.':
      'Sambungan Bluetooth terputus. Matikan dan hidupkan semula pencetak, kemudian cuba lagi.',
    'This USB device has no printer output. Choose the printer itself, or connect it as a Serial port.':
      'Peranti USB ini tiada output pencetak. Pilih pencetak itu sendiri, atau sambungkannya sebagai Port bersiri.',
    'Another driver or app is using this USB printer. On Windows, replace its driver with WinUSB (Zadig), or connect it as a Serial port instead.':
      'Pemacu atau aplikasi lain sedang menggunakan pencetak USB ini. Pada Windows, tukar pemacunya kepada WinUSB (Zadig), atau sambungkannya sebagai Port bersiri.',
    'The browser blocked access to the printer. Connect from a button on an https page.':
      'Pelayar menyekat akses kepada pencetak. Sambung melalui butang pada halaman https.',
    'The serial port could not be opened. Close other apps or tabs using it, check the baud rate, and try again.':
      'Port bersiri tidak dapat dibuka. Tutup aplikasi atau tab lain yang menggunakannya, semak kadar baud, dan cuba lagi.',
    'Printer error: {}': 'Ralat pencetak: {}',
    'Could not build the receipt: {}': 'Tidak dapat menyediakan resit: {}'
  };
  function tr(lang, s) { return lang === 'ms' && Object.prototype.hasOwnProperty.call(MS, s) ? MS[s] : s; }
  function tf(lang, s) {
    var a = Array.prototype.slice.call(arguments, 2), i = 0;
    return tr(lang, s).replace(/\{\}/g, function () { return String(a[i++]); });
  }

  var api = {
    supported: supported,
    settings: settings,
    saveSettings: saveSettings,
    connect: connect,
    reconnect: reconnect,
    connected: connected,
    deviceName: deviceName,
    disconnect: disconnect,
    printReceipt: printReceipt,
    openDrawer: openDrawer,
    testPrint: testPrint,
    panel: panel,
    encodeReceipt: encodeReceipt
  };
  return {
    api: api,
    internals: {
      Encoder: Encoder, safe: safe, wrap: wrap, columns: columns, chunk: chunk, money: money, qrSize: qrSize, qrData: qrData,
      encodeTest: encodeTest, findBulkOut: findBulkOut, withTimeout: withTimeout, friendly: friendly, MS: MS,
      BLE_SERVICES: BLE_SERVICES, BLE_CHUNK: BLE_CHUNK, state: state
    }
  };
});
