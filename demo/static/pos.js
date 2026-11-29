// Sini Mart POS. Talks to /pos/* JSON endpoints. Totals always come from the server (/pos/quote) so the
// screen and the saved receipt use the same rules. DOM is built with textContent only.
// Text goes through T(): the server sends the current language's translations with the menu data.
(function () {
  'use strict';
  var CFG = window.SM_POS || {};
  var D = null; // menu data from /pos/data
  var S = { lines: [], customer: null, dining: null, discounts: [], redeem: 0, pin: null, cashier: null, cat: 'all', search: '',
            quote: null, shift: null, ticket: null };
  var dlg = document.getElementById('dlg');

  // ---------- helpers ----------
  function $(id) { return document.getElementById(id); }
  function T(s) { return (D && D.t && D.t[s]) || s; }
  function TF(s) { var a = Array.prototype.slice.call(arguments, 1), i = 0; return T(s).replace(/\{\}/g, function () { return String(a[i++]); }); }
  function h(tag, attrs) {
    var el = document.createElement(tag);
    if (attrs) Object.keys(attrs).forEach(function (k) {
      var v = attrs[k];
      if (v === null || v === undefined || v === false) return;
      if (k === 'text') el.textContent = v;
      else if (k === 'class') el.className = v;
      else if (k === 'style') el.setAttribute('style', v);
      else if (k.slice(0, 2) === 'on') el.addEventListener(k.slice(2), v);
      else if (v === true) el.setAttribute(k, '');
      else el.setAttribute(k, v);
    });
    for (var i = 2; i < arguments.length; i++) {
      var c = arguments[i];
      if (c === null || c === undefined || c === false) continue;
      if (Array.isArray(c)) c.forEach(function (x) { if (x) el.appendChild(typeof x === 'string' ? document.createTextNode(x) : x); });
      else el.appendChild(typeof c === 'string' ? document.createTextNode(c) : c);
    }
    return el;
  }
  function dec() { return D ? D.business.decimals : 2; }
  function fmt(m) {
    m = m || 0;
    var neg = m < 0, a = Math.abs(m), d = dec(), div = Math.pow(10, d);
    var ip = Math.floor(a / div).toString().replace(/\B(?=(\d{3})+(?!\d))/g, ',');
    var s = d > 0 ? ip + '.' + String(a % div).padStart(d, '0') : ip;
    return (neg ? '-' : '') + (D ? D.business.currency_symbol : '') + s;
  }
  function plain(m) { var d = dec(); return (m / Math.pow(10, d)).toFixed(d); }
  function parseAmt(s) {
    s = String(s || '').replace(/[,\s]/g, '');
    if (!/^\d*(\.\d*)?$/.test(s) || s === '' || s === '.') return null;
    return Math.round(parseFloat(s) * Math.pow(10, dec()));
  }
  function roundCash(a, step) { if (step <= 1) return a; var r = ((a % step) + step) % step; return r * 2 >= step ? a - r + step : a - r; }
  function qtyText(q) { return String(Math.round(q * 1000) / 1000); }
  var online = true;
  function offlineError() { var e = new Error(T('No internet connection.')); e.offline = true; setOnline(false); return e; }
  function api(method, url, body) {
    if (navigator.onLine === false) return Promise.reject(offlineError());
    return fetch(url, {
      method: method, credentials: 'same-origin',
      headers: body ? { 'Content-Type': 'application/json' } : {},
      body: body ? JSON.stringify(body) : undefined
    }).then(function (r) {
      setOnline(true);
      if (r.redirected && r.url.indexOf('/login') >= 0) { location.href = '/login'; throw new Error(T('Signed out')); }
      return r.json().catch(function () { return {}; }).then(function (j) {
        if (!r.ok) throw new Error(j.error || TF('Request failed ({})', r.status));
        return j;
      });
    }, function () { throw offlineError(); });
  }
  function withPin(o) { if (S.pin) o.pin = S.pin; o.device_id = CFG.device; return o; }

  // ---------- offline: same sale rules as the server, a queue on this device, and sync ----------
  var QKEY = 'sm-queue-' + CFG.device, NKEY = 'sm-offline-no-' + CFG.device;
  function queue() { try { return JSON.parse(localStorage.getItem(QKEY) || '[]'); } catch (e) { return []; } }
  function saveQueue(q) { try { localStorage.setItem(QKEY, JSON.stringify(q)); } catch (e) { fail(new Error(T('This device is out of storage for offline sales.'))); } renderNet(); }
  function setOnline(v) { if (online !== v) { online = v; renderNet(); if (v) setTimeout(syncNow, 300); } }
  function renderNet() {
    var el = $('pos-net'); if (!el) return;
    var q = queue(), bad = q.filter(function (e) { return e.error; }).length, waiting = q.length - bad;
    var parts = [];
    if (!online) parts.push(T('Offline'));
    if (waiting) parts.push(TF('{} to send', waiting));
    if (bad) parts.push(TF('{} need attention', bad));
    el.textContent = parts.join(' · ');
    el.className = parts.length ? 'badge ' + (!online || bad ? 'danger' : 'warn') : '';
    el.style.cursor = q.length ? 'pointer' : '';
  }
  var syncing = false;
  function syncNow() {
    var q = queue().filter(function (e) { return !e.error; });
    if (syncing || !q.length || navigator.onLine === false) return Promise.resolve();
    syncing = true;
    var batch = q.slice(0, 20);
    return fetch('/pos/sync', {
      method: 'POST', credentials: 'same-origin', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ device_id: CFG.device, sales: batch.map(function (e) { return { pin: e.pin, ticket_id: e.ticket_id, sale: e.sale }; }) })
    }).then(function (r) {
      setOnline(true);
      if (r.redirected || r.status === 401 || r.status === 403) throw new Error(T('Sign in again to send offline sales.'));
      if (!r.ok) throw new Error(TF('Request failed ({})', r.status));
      return r.json();
    }, function () { setOnline(false); throw null; }).then(function (res) {
      var cur = queue(), sent = 0;
      (res.results || []).forEach(function (x) {
        cur.forEach(function (e) { if (e.sale.client_uuid === x.client_uuid) { if (x.ok) { e.done = true; sent++; } else e.error = x.error; } });
      });
      saveQueue(cur.filter(function (e) { return !e.done; }));
      if (sent) flash(TF('{} offline sales sent.', sent));
    }).catch(function (e) { if (e) flash(e.message); }).then(function () {
      syncing = false;
      if (online && queue().some(function (e) { return !e.error; })) setTimeout(syncNow, 1000);
    });
  }
  function variantOf(id) {
    for (var i = 0; i < D.items.length; i++) for (var j = 0; j < D.items[i].variants.length; j++)
      if (D.items[i].variants[j].id === id) return { it: D.items[i], v: D.items[i].variants[j] };
    return null;
  }
  function optionOf(id) {
    for (var i = 0; i < D.modifiers.length; i++) for (var j = 0; j < D.modifiers[i].options.length; j++)
      if (D.modifiers[i].options[j].id === id) return D.modifiers[i].options[j];
    return null;
  }
  function spread(total, w) {
    var sum = w.reduce(function (a, b) { return a + b; }, 0);
    if (sum <= 0 || !total) return w.map(function () { return 0; });
    var out = [], rem = [], used = 0;
    w.forEach(function (x, i) { var e = total * x / sum, f = Math.floor(e); out.push(f); used += f; rem.push([i, e - f]); });
    rem.sort(function (a, b) { return b[1] - a[1]; });
    for (var k = 0, left = total - used; k < rem.length && left > 0; k++, left--) out[rem[k][0]]++;
    return out;
  }
  // Mirrors src/sales.rs: discounts spread by price, included taxes carved out, added taxes on top.
  function localQuote(sale) {
    if (!sale.lines.length) throw new Error(T('The sale is empty.'));
    var lines = sale.lines.map(function (li) {
      var f = variantOf(li.variant_id);
      if (!f) throw new Error(T('An item on this sale is no longer on this till.'));
      var unit = f.v.price !== null ? f.v.price : li.price;
      if (unit === null || unit === undefined) throw new Error(TF('Enter a price for {}.', f.it.name));
      var mods = (li.modifier_option_ids || []).map(optionOf).filter(Boolean);
      var modUnit = mods.reduce(function (a, o) { return a + o.price; }, 0);
      var taxes = ((D.taxes || {})[String(f.it.id)] || []).filter(function (t) {
        return !(D.tax_exempt || []).some(function (x) { return x[0] === t.id && x[1] === sale.dining_option_id; });
      });
      return { it: f.it, v: f.v, qty: li.quantity, unit: unit, gross: Math.round((unit + modUnit) * li.quantity), taxes: taxes, mods: mods, note: li.note || '' };
    });
    var gross = lines.reduce(function (a, l) { return a + l.gross; }, 0), remaining = gross;
    (sale.discount_ids || []).forEach(function (id) {
      var d = D.discounts.filter(function (x) { return x.id === id; })[0]; if (!d) return;
      var amt = d.kind === 'percent' ? Math.round(remaining * Math.min(100, d.value) / 100) : Math.min(Math.round(d.value), remaining);
      if (amt > 0) remaining -= amt;
    });
    var redeemed = 0;
    if (sale.redeem_points > 0 && S.customer) { redeemed = Math.min(sale.redeem_points, S.customer.points, remaining); remaining -= redeemed; }
    var discount = gross - remaining, shares = spread(discount, lines.map(function (l) { return l.gross; }));
    var taxAdded = 0, taxIncl = 0;
    lines.forEach(function (l, i) {
      l.discount = shares[i]; l.net = l.gross - l.discount;
      var inc = l.taxes.filter(function (t) { return t.included; }).reduce(function (a, t) { return a + t.rate / 100; }, 0), base = l.net / (1 + inc);
      l.taxes.forEach(function (t) { var a = Math.round(base * t.rate / 100); if (t.included) taxIncl += a; else taxAdded += a; });
    });
    var net = lines.reduce(function (a, l) { return a + l.net; }, 0), total = net + taxAdded;
    return { gross: gross, discount: discount, net: net, tax_added: taxAdded, tax_included: taxIncl, total: total, tip: 0, due: total,
             points_earned: S.customer ? Math.max(0, Math.round(total * D.business.loyalty_percent / 100)) : 0, points_redeemed: redeemed, lines: lines, offline: true };
  }
  function stamp(d) {
    var p = function (n) { return String(n).padStart(2, '0'); };
    return p(d.getDate()) + '/' + p(d.getMonth() + 1) + '/' + d.getFullYear() + ' ' + p(d.getHours()) + ':' + p(d.getMinutes());
  }
  // Records a sale on this device. The money is taken now; the server records it when the till is back online.
  function offlineSale(payload, pays, tip) {
    var c = localQuote(payload.sale);
    var due = c.total + tip, rp = pays.filter(function (p) { return p.step > 0; })[0], rounding = 0;
    if (rp) { var others = pays.filter(function (p) { return !p.step; }).reduce(function (a, p) { return a + p.amount; }, 0); var left = Math.max(0, due - others); rounding = roundCash(left, rp.step) - left; }
    var collect = due + rounding, tendered = pays.reduce(function (a, p) { return a + p.amount; }, 0);
    if (tendered < collect) throw new Error(TF('Payment is short by {}.', fmt(collect - tendered)));
    var n = (parseInt(localStorage.getItem(NKEY) || '0', 10) || 0) + 1;
    try { localStorage.setItem(NKEY, String(n)); } catch (e) {}
    var number = CFG.device + '-OFF' + n;
    var uuid = (window.crypto && crypto.randomUUID) ? crypto.randomUUID() : (Date.now().toString(36) + Math.random().toString(36).slice(2));
    var sale = JSON.parse(JSON.stringify(payload.sale));
    sale.client_uuid = uuid; sale.created_at = Math.floor(Date.now() / 1000); sale.number = number;
    sale.lines.forEach(function (l, i) { l.price = c.lines[i].unit; }); // keep the price the customer paid
    var receipt = {
      number: number, kind: 'sale', at: stamp(new Date()), gross: c.gross, discount: c.discount, tax_added: c.tax_added, tax_included: c.tax_included,
      total: c.total, tip: tip, rounding: rounding, collected: collect, change: tendered - collect, points_earned: c.points_earned, points_redeemed: c.points_redeemed,
      customer: S.customer ? S.customer.name : null, employee: S.cashier ? S.cashier.name : '', cancelled: false, offline: true,
      lines: c.lines.map(function (l) { return { name: l.it.name, variant: l.v.label, quantity: l.qty, refunded: 0, unit_price: l.unit, net: l.net, modifiers: l.mods.map(function (m) { return m.name; }) }; }),
      payments: pays.map(function (p) { return { name: p.name, amount: p.amount, reference: p.reference || '' }; })
    };
    var q = queue(); q.push({ pin: S.pin, ticket_id: payload.ticket_id || null, sale: sale, receipt: receipt }); saveQueue(q);
    c.lines.forEach(function (l) { if (l.it.track_stock) l.v.in_stock = Math.round((l.v.in_stock - l.qty) * 1000) / 1000; });
    return { number: number, total: c.total, tip: tip, rounding: rounding, due: collect, change: tendered - collect, points_earned: c.points_earned, offline: true, receipt: receipt };
  }

  // ---------- printing: thermal printer when connected, otherwise the browser's print dialog ----------
  function shopInfo(einvoiceUrl) { var s = Object.assign({}, D.shop || {}); s.einvoice_url = einvoiceUrl || null; return s; }
  function printer() { return window.SMPrint && window.SMPrint.connected() ? window.SMPrint : null; }
  function printReceiptObj(rc, serverId) {
    var pr = printer();
    if (pr) return pr.printReceipt(rc, shopInfo(rc.einvoice_url), D.business.language).catch(fail);
    if (serverId && online) { window.open('/pos/receipts/' + serverId + '/print', '_blank'); return Promise.resolve(); }
    localPrintWindow(rc); return Promise.resolve();
  }
  function printSale(r) {
    if (r.offline) return printReceiptObj(r.receipt, null);
    return api('GET', '/pos/receipts/' + r.receipt_id).then(function (rc) { rc.change = r.change; return printReceiptObj(rc, r.receipt_id); }, fail);
  }
  function afterSale(r, pays) {
    var pr = printer(); if (!pr) return;
    var st = pr.settings(), cash = pays.some(function (p) { return p.method === 'cash'; });
    (st.autoPrint ? printSale(r) : Promise.resolve()).then(function () { if (cash && st.openDrawerOnCash) return pr.openDrawer(); }).catch(fail);
  }
  function localPrintWindow(r) {
    var w = window.open('', '_blank'); if (!w) return;
    var esc = function (x) { return String(x == null ? '' : x).replace(/[&<>"]/g, function (c) { return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]; }); };
    var line = function (a, b, bold) { return '<div style="display:flex;justify-content:space-between;gap:8px' + (bold ? ';font-weight:700' : '') + '"><span>' + esc(a) + '</span><span>' + esc(b) + '</span></div>'; };
    var sh = D.shop || {};
    var html = '<!doctype html><meta charset="utf-8"><title>' + esc(r.number) + '</title><body style="font:13px/1.4 ui-monospace,Menlo,monospace;max-width:300px;margin:12px auto;color:#000;background:#fff">' +
      (sh.header ? '<p style="text-align:center">' + esc(sh.header) + '</p>' : '') +
      '<p style="text-align:center"><b>' + esc(sh.name) + '</b><br>' + esc(sh.address) + '<br>' + esc(sh.phone) + '</p>' +
      '<p style="text-align:center;font-weight:700">#' + esc(r.number) + (r.offline ? ' (' + esc(T('offline')) + ')' : '') + '</p><p>' + esc(r.at) + '<br>' + esc(T('Cashier')) + ': ' + esc(r.employee) +
      (r.customer && sh.show_customer ? '<br>' + esc(T('Customer')) + ': ' + esc(r.customer) : '') + '</p><hr>';
    r.lines.forEach(function (l) { html += line(l.name + (l.variant ? ' (' + l.variant + ')' : ''), fmt(l.net)) + '<div style="color:#444;padding-left:10px">' + esc(qtyText(l.quantity)) + ' × ' + esc(fmt(l.unit_price)) + '</div>'; });
    html += '<hr>' + line(T('Subtotal'), fmt(r.gross));
    if (r.discount) html += line(T('Discounts'), '-' + fmt(r.discount));
    if (r.tax_added) html += line(T('Tax'), fmt(r.tax_added));
    if (r.tax_included) html += line(T('Included tax'), fmt(r.tax_included));
    html += line(T('Total'), fmt(r.total), true);
    if (r.tip) html += line(T('Tip'), fmt(r.tip));
    if (r.rounding) html += line(T('Rounding'), fmt(r.rounding));
    r.payments.forEach(function (p) { html += line(p.name + (p.reference ? ' (' + p.reference + ')' : ''), fmt(p.amount)); });
    if (r.change) html += line(T('Change'), fmt(r.change));
    html += (sh.footer ? '<hr><p style="text-align:center">' + esc(sh.footer) + '</p>' : '') + '<script>setTimeout(function(){print()},200)<\/script></body>';
    w.document.write(html); w.document.close();
  }
  function offlineDialog() {
    var q = queue();
    if (!q.length) return msg(T('Offline sales'), online ? T('All sales are sent.') : T('No internet connection.'));
    var nodes = [h('p', { class: 'muted', text: T('These sales were taken without internet. They are kept on this device until the server records them.') })];
    q.forEach(function (e, i) {
      nodes.push(h('div', { class: 'row', style: 'display:flex;justify-content:space-between;gap:8px;align-items:center' },
        h('span', { text: '#' + e.sale.number + ' · ' + e.receipt.at + ' · ' + fmt(e.receipt.collected) }),
        h('span', { class: 'badge ' + (e.error ? 'danger' : 'warn'), text: e.error ? e.error : T('Waiting to send') }),
        btn(T('Print'), 'small', function () { printReceiptObj(e.receipt, null); }),
        e.error ? btn(T('Retry'), 'small', function () { var cur = queue(); delete cur[i].error; saveQueue(cur); close(); syncNow(); }) : null));
    });
    open(T('Offline sales'), nodes, [btn(T('Send now'), 'primary', function () { close(); syncNow(); })]);
  }

  // ---------- dialog ----------
  function open(title, body, actions) {
    dlg.textContent = '';
    dlg.appendChild(h('h2', { text: title }));
    var box = h('div', { style: 'display:grid;gap:10px;max-height:65vh;overflow:auto' });
    (Array.isArray(body) ? body : [body]).forEach(function (b) { if (b) box.appendChild(b); });
    dlg.appendChild(box);
    var bar = h('div', { class: 'form-actions', style: 'margin-top:14px;justify-content:flex-end' });
    (actions || []).forEach(function (a) { bar.appendChild(a); });
    bar.appendChild(h('button', { class: 'btn', type: 'button', text: T('Close'), onclick: close }));
    dlg.appendChild(bar);
    if (!dlg.open) dlg.showModal();
    var f = dlg.querySelector('input,select');
    if (f) f.focus();
  }
  function close() { if (dlg.open) dlg.close(); }
  function msg(title, text) { open(title, h('p', { text: text })); }
  function fail(e) { msg(T('Problem'), e.message || String(e)); }
  function field(label, input) { return h('label', { class: 'field' }, h('span', { text: label }), input); }
  function btn(text, cls, fn) { return h('button', { class: 'btn ' + (cls || ''), type: 'button', text: text, onclick: fn }); }
  function row(label, value, cls) { return h('div', { class: 'row ' + (cls || '') }, h('span', { text: label }), h('span', { class: 'num', text: value })); }
  function flash(text) {
    var t = h('div', { class: 'notice', style: 'position:fixed;left:50%;bottom:20px;transform:translateX(-50%);z-index:50;box-shadow:0 4px 12px rgba(0,0,0,.2)', text: text });
    document.body.appendChild(t);
    setTimeout(function () { t.remove(); }, 2500);
  }

  // ---------- menu ----------
  function load() {
    return api('GET', '/pos/data?device=' + CFG.device).then(function (d) {
      D = d;
      $('pos-title').textContent = d.device.name + ' · ' + d.store.name;
      if (!S.cashier) S.cashier = d.employee;
      whoText();
      var sel = $('pos-dining');
      sel.textContent = '';
      if (d.business.feat_dining_options && d.dining_options.length) {
        d.dining_options.forEach(function (o) { sel.appendChild(h('option', { value: o.id, text: o.name })); });
        if (!S.dining || !d.dining_options.some(function (o) { return o.id === S.dining; })) S.dining = d.dining_options[0].id;
        sel.value = S.dining;
        sel.style.display = '';
      } else { sel.style.display = 'none'; S.dining = null; }
      $('btn-clock').style.display = d.business.feat_timeclock ? '' : 'none';
      $('btn-shift').style.display = d.business.feat_shifts ? '' : 'none';
      $('btn-tickets').style.display = d.business.feat_open_tickets ? '' : 'none';
      $('btn-save').style.display = d.business.feat_open_tickets ? '' : 'none';
      renderCats(); renderGrid(); renderTicket(); refreshShift();
    });
  }
  function whoText() { $('pos-who').textContent = T('Cashier') + ': ' + (S.cashier ? S.cashier.name : ''); }
  function renderCats() {
    var box = $('pos-cats'); box.textContent = '';
    var add = function (id, name) {
      box.appendChild(h('button', { class: 'btn small' + (S.cat === id ? ' on' : ''), type: 'button', text: name,
        onclick: function () { S.cat = id; renderCats(); renderGrid(); } }));
    };
    add('all', T('All items'));
    D.categories.forEach(function (c) { if (D.items.some(function (i) { return i.category_id === c.id; })) add(c.id, c.name); });
  }
  function priceText(it) {
    var ps = it.variants.map(function (v) { return v.price; });
    if (ps.some(function (p) { return p === null; })) return ps.every(function (p) { return p === null; }) ? T('Variable') : TF('From {}', fmt(Math.min.apply(null, ps.filter(function (p) { return p !== null; }))));
    var mn = Math.min.apply(null, ps), mx = Math.max.apply(null, ps);
    return mn === mx ? fmt(mn) : fmt(mn) + '+';
  }
  function safeColor(c) { return /^#[0-9a-fA-F]{6}$/.test(c) ? c : '#9e9e9e'; }
  function face(it) {
    if (it.image) return h('div', { class: 'face' }, h('img', { src: it.image, alt: '', loading: 'lazy' }));
    var shape = ['square', 'circle', 'hexagon', 'octagon'].indexOf(it.shape) >= 0 ? it.shape : 'square';
    return h('div', { class: 'face' }, h('span', { class: 'shape shape-' + shape, style: 'background:' + safeColor(it.color) }));
  }
  function renderGrid() {
    var g = $('pos-grid'); g.textContent = '';
    var q = S.search.toLowerCase();
    var items = D.items.filter(function (i) {
      if (S.cat !== 'all' && i.category_id !== S.cat) return false;
      if (!q) return true;
      return i.name.toLowerCase().indexOf(q) >= 0 || i.variants.some(function (v) { return (v.sku || '').toLowerCase() === q || (v.barcode || '') === S.search; });
    });
    if (!items.length) { g.appendChild(h('p', { class: 'muted', text: D.items.length ? T('No items match.') : T('No items yet. Add items in the back office.') })); return; }
    items.forEach(function (it) {
      g.appendChild(h('button', { class: 'tile', type: 'button', 'aria-label': it.name + ', ' + priceText(it), onclick: function () { pickItem(it); } },
        face(it), h('div', { class: 'cap' }, h('b', { text: it.name }), h('small', { text: priceText(it) }))));
    });
  }

  // ---------- adding items ----------
  function pickItem(it) {
    if (it.variants.length === 1) return withVariant(it, it.variants[0]);
    open(it.name, it.variants.map(function (v) {
      return btn((v.label || it.name) + ' · ' + (v.price === null ? T('Variable') : fmt(v.price)), '', function () { withVariant(it, v); });
    }));
  }
  function withVariant(it, v) {
    var mods = D.modifiers.filter(function (m) { return it.modifier_ids.indexOf(m.id) >= 0 && m.options.length; });
    var needPrice = v.price === null, needQty = it.sold_by === 'weight';
    if (!mods.length && !needPrice && !needQty) return addLine(it, v, 1, null, [], '');
    var nodes = [], checks = [];
    var priceIn = needPrice ? h('input', { inputmode: 'decimal', placeholder: '0.00' }) : null;
    var qtyIn = h('input', { inputmode: 'decimal', value: needQty ? '' : '1', placeholder: needQty ? '0.250' : '' });
    if (priceIn) nodes.push(field(T('Price'), priceIn));
    nodes.push(field(needQty ? T('Weight / quantity') : T('Quantity'), qtyIn));
    mods.forEach(function (m) {
      nodes.push(h('strong', { text: m.name }));
      m.options.forEach(function (o) {
        var c = h('input', { type: 'checkbox', value: o.id });
        checks.push({ el: c, opt: o });
        nodes.push(h('label', { class: 'check' }, c, o.name + (o.price ? ' (+' + fmt(o.price) + ')' : '')));
      });
    });
    open(it.name + (v.label ? ' (' + v.label + ')' : ''), nodes, [btn(T('Add'), 'primary', function () {
      var price = null;
      if (priceIn) { price = parseAmt(priceIn.value); if (price === null) { priceIn.focus(); return; } }
      var qty = parseFloat(qtyIn.value);
      if (!(qty > 0)) { qtyIn.focus(); return; }
      var sel = checks.filter(function (c) { return c.el.checked; }).map(function (c) { return c.opt; });
      close();
      addLine(it, v, qty, price, sel, '');
    })]);
  }
  function lineKey(l) { return [l.variant.id, l.price, l.opts.map(function (o) { return o.id; }).sort().join('.'), l.note].join('|'); }
  function addLine(it, v, qty, price, opts, note) {
    var nl = { item: it, variant: v, qty: qty, price: price, opts: opts, note: note };
    var key = lineKey(nl);
    var same = S.lines.filter(function (l) { return lineKey(l) === key; })[0];
    if (same) same.qty += qty; else S.lines.push(nl);
    if (D.business.feat_negative_stock_alerts && it.track_stock) {
      var inTicket = S.lines.filter(function (l) { return l.variant.id === v.id; }).reduce(function (a, l) { return a + l.qty; }, 0);
      if (inTicket > v.in_stock) flash(TF('Only {} of {} in stock.', qtyText(v.in_stock), it.name));
    }
    renderTicket();
  }

  // ---------- ticket ----------
  function unit(l) { return (l.price !== null ? l.price : l.variant.price) + l.opts.reduce(function (a, o) { return a + o.price; }, 0); }
  function renderTicket() {
    var tn = $('ticket-name'); tn.textContent = '';
    tn.appendChild(h('span', { text: S.ticket ? S.ticket.name : T('Current sale') }));
    if (S.ticket && S.ticket.comment) tn.appendChild(h('span', { class: 'muted', text: S.ticket.comment }));
    var box = $('pos-lines'); box.textContent = '';
    if (!S.lines.length) box.appendChild(h('p', { class: 'muted', style: 'padding:12px', text: T('Scan a barcode or tap items to add them.') }));
    S.lines.forEach(function (l, i) {
      var meta = [qtyText(l.qty) + ' × ' + fmt(unit(l))];
      if (l.opts.length) meta.push(l.opts.map(function (o) { return o.name; }).join(', '));
      if (l.note) meta.push('“' + l.note + '”');
      var step = function (d) { return function (e) { e.stopPropagation(); var q = Math.round((l.qty + d) * 1000) / 1000; if (q <= 0) S.lines.splice(i, 1); else l.qty = q; renderTicket(); }; };
      box.appendChild(h('div', { class: 'pos-line', onclick: function () { editLine(i); } },
        h('span', { text: l.item.name + (l.variant.label ? ' (' + l.variant.label + ')' : '') }),
        h('span', { class: 'num', text: fmt(Math.round(unit(l) * l.qty)) }),
        h('span', { class: 'meta', text: meta.join(' · ') }),
        l.item.sold_by === 'weight' ? h('span') : h('span', { class: 'qty-btns' },
          h('button', { class: 'btn small', type: 'button', text: '−', 'aria-label': T('Less'), onclick: step(-1) }),
          h('button', { class: 'btn small', type: 'button', text: '+', 'aria-label': T('More'), onclick: step(1) }))));
    });
    $('btn-customer').textContent = S.customer ? S.customer.name + ' · ' + fmt(S.customer.points) : T('+ Customer');
    $('btn-discount').textContent = S.discounts.length ? TF('Discounts ({})', S.discounts.length) : T('Discounts');
    $('btn-save').textContent = T('Hold');
    $('btn-clear').textContent = T('Clear');
    quote();
  }
  function editLine(i) {
    var l = S.lines[i];
    var q = h('input', { inputmode: 'decimal', value: qtyText(l.qty) });
    var n = h('input', { value: l.note, placeholder: T('e.g. no ice') });
    open(l.item.name, [field(T('Quantity'), q), field(T('Note'), n)], [
      btn(T('Remove'), 'danger', function () { S.lines.splice(i, 1); close(); renderTicket(); }),
      btn(T('Save'), 'primary', function () {
        var v = parseFloat(q.value);
        if (!(v > 0)) { q.focus(); return; }
        l.qty = v; l.note = n.value.trim();
        close(); renderTicket();
      })]);
  }
  function saleBody() {
    return {
      store_id: 0,
      customer_id: S.customer ? S.customer.id : null,
      dining_option_id: S.dining,
      discount_ids: S.discounts.slice(),
      redeem_points: S.redeem,
      lines: S.lines.map(function (l) {
        return { variant_id: l.variant.id, quantity: l.qty, price: l.price, note: l.note, modifier_option_ids: l.opts.map(function (o) { return o.id; }) };
      })
    };
  }
  var qTimer = null, qSeq = 0;
  function quote() {
    clearTimeout(qTimer);
    qTimer = setTimeout(function () {
      var seq = ++qSeq;
      if (!S.lines.length) { S.quote = null; renderTotals(); return; }
      api('POST', '/pos/quote', withPin({ sale: saleBody() })).then(function (r) {
        if (seq === qSeq) { S.quote = r; renderTotals(); }
      }).catch(function (e) {
        if (seq !== qSeq) return;
        if (e.offline) { try { S.quote = localQuote(saleBody()); renderTotals(); } catch (x) { S.quote = null; renderTotals(x.message); } return; }
        S.quote = null; renderTotals(e.message);
      });
    }, 150);
  }
  function renderTotals(error) {
    var t = $('pos-totals'); t.textContent = '';
    var q = S.quote;
    if (error) t.appendChild(h('p', { class: 'alert', text: error }));
    if (!q) { t.appendChild(row(T('Total'), fmt(0), 'grand')); $('btn-charge').textContent = T('Charge'); return; }
    t.appendChild(row(T('Subtotal'), fmt(q.gross)));
    if (q.discount) t.appendChild(row(T('Discounts'), '-' + fmt(q.discount)));
    if (q.tax_added) t.appendChild(row(T('Tax'), fmt(q.tax_added)));
    if (q.tax_included) t.appendChild(row(T('Included tax'), fmt(q.tax_included), 'muted'));
    t.appendChild(row(T('Total'), fmt(q.total), 'grand'));
    if (q.points_earned) t.appendChild(row(T('Points to earn'), fmt(q.points_earned), 'muted'));
    $('btn-charge').textContent = TF('Charge {}', fmt(q.total));
  }

  // ---------- open tickets ----------
  function ticketPayload() {
    return {
      lines: S.lines.map(function (l) {
        return { item_id: l.item.id, variant_id: l.variant.id, qty: l.qty, price: l.price, note: l.note, option_ids: l.opts.map(function (o) { return o.id; }) };
      }),
      customer: S.customer, dining: S.dining, discounts: S.discounts, redeem: S.redeem
    };
  }
  function restore(p) {
    var lines = [], missing = 0;
    (p.lines || []).forEach(function (x) {
      var it = D.items.filter(function (i) { return i.id === x.item_id; })[0];
      var v = it && it.variants.filter(function (vv) { return vv.id === x.variant_id; })[0];
      if (!v) { missing++; return; }
      var opts = [];
      D.modifiers.forEach(function (m) { m.options.forEach(function (o) { if ((x.option_ids || []).indexOf(o.id) >= 0) opts.push(o); }); });
      lines.push({ item: it, variant: v, qty: x.qty, price: x.price, opts: opts, note: x.note || '' });
    });
    S.lines = lines; S.customer = p.customer || null; S.discounts = p.discounts || []; S.redeem = p.redeem || 0;
    if (p.dining) { S.dining = p.dining; $('pos-dining').value = p.dining; }
    if (missing) flash(TF('{} items in this sale are no longer sold here.', missing));
  }
  function saveTicket(after) {
    if (!S.lines.length) return flash(T('The sale is empty.'));
    var send = function (name, comment) {
      api('POST', '/pos/tickets', withPin({ id: S.ticket ? S.ticket.id : null, name: name, comment: comment, payload: ticketPayload(), total: S.quote ? S.quote.total : 0 }))
        .then(function () { close(); flash(TF('Held “{}”.', name)); resetTicket(); if (after) after(); })
        .catch(fail);
    };
    if (S.ticket) return send(S.ticket.name, S.ticket.comment || '');
    var name = h('input', { value: S.customer ? S.customer.name : TF('Sale {}', new Date().toTimeString().slice(0, 5)) });
    name.addEventListener('keydown', function (e) { if (e.key === 'Enter' && name.value.trim()) send(name.value.trim(), comment.value.trim()); });
    var comment = h('input', { placeholder: T('Comment (optional)') });
    var chips = h('div', { class: 'chips' }, (D.predefined_tickets || []).map(function (p) {
      return btn(p, '', function () { name.value = p; Array.prototype.forEach.call(chips.children, function (c) { c.classList.toggle('on', c.textContent === p); }); });
    }));
    open(T('Hold sale'), [D.predefined_tickets && D.predefined_tickets.length ? chips : null, field(T('Name'), name), field(T('Comment'), comment)],
      [btn(T('Hold'), 'primary', function () { if (!name.value.trim()) { name.focus(); return; } send(name.value.trim(), comment.value.trim()); })]);
  }
  function ticketsDialog() {
    var go = function () {
      api('GET', '/pos/tickets?device=' + CFG.device).then(function (rows) {
        var list = rows.length ? rows.map(function (r) {
          return h('div', { style: 'display:flex;gap:8px;align-items:center' },
            btn(r.name + ' · ' + fmt(r.total) + (r.comment ? ' · ' + r.comment : ''), '', function () { openTicket(r.id); }),
            h('span', { class: 'muted', style: 'flex:1;font-size:12px', text: r.at + (r.employee ? ' · ' + r.employee : '') }),
            btn('✕', 'small danger', function () {
              if (!confirm(TF('Delete held sale “{}”?', r.name))) return;
              api('POST', '/pos/tickets/' + r.id + '/delete', {}).then(function () { if (S.ticket && S.ticket.id === r.id) S.ticket = null; ticketsDialog(); }).catch(fail);
            }));
        }) : [h('p', { class: 'muted', text: T('No held sales.') })];
        open(T('Held sales'), list);
      }).catch(fail);
    };
    if (S.lines.length && !S.ticket) {
      return open(T('Held sales'), [h('p', { text: T('Hold the current sale first?') })], [
        btn(T('Discard it'), 'danger', function () { resetTicket(); go(); }),
        btn(T('Hold'), 'primary', function () { saveTicket(go); })]);
    }
    go();
  }
  function openTicket(id) {
    api('GET', '/pos/tickets/' + id).then(function (r) {
      close(); restore(r.payload || {}); S.ticket = { id: r.id, name: r.name, comment: r.comment }; renderTicket();
    }).catch(fail);
  }

  // ---------- customer ----------
  function customerDialog() {
    var input = h('input', { type: 'search', placeholder: T('Name, phone, email or code') });
    var list = h('div', { style: 'display:grid;gap:6px' });
    var search = function () {
      var local = function () {
        var q = input.value.trim().toLowerCase();
        return (D.customers || []).filter(function (c) { return !q || (c.name + ' ' + (c.phone || '') + ' ' + (c.email || '')).toLowerCase().indexOf(q) >= 0; }).slice(0, 20);
      };
      api('GET', '/pos/customers?q=' + encodeURIComponent(input.value)).catch(function (e) { if (e.offline) return local(); throw e; }).then(function (rows) {
        list.textContent = '';
        if (!rows.length) list.appendChild(h('p', { class: 'muted', text: T('No customers found.') }));
        rows.forEach(function (c) {
          list.appendChild(btn(c.name + (c.phone ? ' · ' + c.phone : '') + ' · ' + fmt(c.points), '', function () {
            S.customer = c; S.redeem = 0; close(); renderTicket(); if (c.points > 0) redeemDialog();
          }));
        });
      }).catch(fail);
    };
    input.addEventListener('input', function () { clearTimeout(input._t); input._t = setTimeout(search, 200); });
    var actions = [btn(T('New customer'), '', newCustomer)];
    if (S.customer) actions.unshift(btn(T('Remove from sale'), 'danger', function () { S.customer = null; S.redeem = 0; close(); renderTicket(); }));
    if (S.customer && S.customer.points > 0) actions.unshift(btn(T('Use points'), '', redeemDialog));
    open(T('Customer'), [input, list], actions);
    search();
  }
  function newCustomer() {
    var n = h('input', { required: true }), p = h('input', { inputmode: 'tel' }), e = h('input', { type: 'email' });
    open(T('New customer'), [field(T('Name'), n), field(T('Phone'), p), field(T('Email'), e)], [btn(T('Save'), 'primary', function () {
      if (!n.value.trim()) { n.focus(); return; }
      api('POST', '/pos/customers', { name: n.value, phone: p.value, email: e.value }).then(function (c) {
        S.customer = c; S.redeem = 0; close(); renderTicket();
      }).catch(fail);
    })]);
  }
  function redeemDialog() {
    var due = S.quote ? S.quote.total + (S.redeem || 0) : 0;
    var max = Math.min(S.customer.points, due);
    var a = h('input', { inputmode: 'decimal', value: plain(max) });
    open(T('Use points'), [h('p', { text: TF('{} has {} in points.', S.customer.name, fmt(S.customer.points)) }), field(T('Points to use (as money)'), a)], [
      btn(T("Don't use"), '', function () { S.redeem = 0; close(); renderTicket(); }),
      btn(T('Use'), 'primary', function () {
        var v = parseAmt(a.value);
        if (v === null || v > S.customer.points) { a.focus(); return; }
        S.redeem = v; close(); renderTicket();
      })]);
  }

  // ---------- discounts ----------
  function discountDialog() {
    if (!D.discounts.length) return msg(T('Discounts'), T('No discounts yet. Add them in the back office under Items → Discounts.'));
    var checks = D.discounts.map(function (d) {
      var c = h('input', { type: 'checkbox', value: d.id, checked: S.discounts.indexOf(d.id) >= 0 });
      return { c: c, node: h('label', { class: 'check' }, c, d.name + ' (' + (d.kind === 'percent' ? d.value + '%' : fmt(Math.round(d.value))) + ')' + (d.restricted ? ' · ' + T('restricted') : '')) };
    });
    open(T('Discounts'), checks.map(function (x) { return x.node; }), [btn(T('Apply'), 'primary', function () {
      S.discounts = checks.filter(function (x) { return x.c.checked; }).map(function (x) { return +x.c.value; });
      close(); renderTicket();
    })]);
  }

  // ---------- payment ----------
  function charge() {
    if (!S.lines.length) return flash(T('The sale is empty.'));
    if (!S.quote) return quote();
    var total = S.quote.total, tip = 0, pays = [];
    var tipTypes = D.payment_types.filter(function (p) { return p.tips_enabled; });
    var presets = []; tipTypes.forEach(function (p) { p.tips.forEach(function (x) { if (presets.indexOf(x) < 0) presets.push(x); }); });
    var paid = function () { return pays.reduce(function (a, p) { return a + p.amount; }, 0); };
    var due = function () { return total + tip; };
    var rounding = function () {
      var rp = pays.filter(function (p) { return p.step > 0; })[0];
      if (!rp) return 0;
      var left = Math.max(0, due() - pays.filter(function (p) { return !p.step; }).reduce(function (a, p) { return a + p.amount; }, 0));
      return roundCash(left, rp.step) - left;
    };
    var amount = h('input', { inputmode: 'decimal' });
    var ref = h('input', { placeholder: T('Approval code or reference (optional)'), maxlength: '60' });
    var qrBox = h('div', { style: 'display:grid;gap:8px;justify-items:center' });
    var list = h('div', { style: 'display:grid;gap:4px' });
    var summary = h('div', { style: 'display:grid;gap:4px' });
    var status = h('p', { class: 'kpi', style: 'margin:0' });
    var done = btn(T('Complete sale'), 'primary', complete);
    var tipBox = null;
    if (presets.length) {
      var custom = h('input', { inputmode: 'decimal', placeholder: T('Custom tip'), style: 'width:110px' });
      var chips = h('div', { class: 'chips' });
      var setTip = function (v, el) { tip = v; Array.prototype.forEach.call(chips.querySelectorAll('.btn'), function (b) { b.classList.toggle('on', b === el); }); refresh(); };
      var none = btn(T('No tip'), 'on', function () { custom.value = ''; setTip(0, none); });
      chips.appendChild(none);
      presets.forEach(function (pct) { var b = btn(pct + '%', '', function () { custom.value = ''; setTip(Math.round(total * pct / 100), b); }); chips.appendChild(b); });
      custom.addEventListener('input', function () { var v = parseAmt(custom.value); setTip(v === null ? 0 : v, null); });
      chips.appendChild(custom);
      tipBox = h('div', { style: 'display:grid;gap:6px' }, h('strong', { text: T('Tip') }), chips);
    }
    var refresh = function () {
      list.textContent = '';
      pays.forEach(function (p, i) {
        list.appendChild(h('div', { class: 'row', style: 'display:flex;justify-content:space-between;align-items:center' },
          h('span', { text: p.name + (p.reference ? ' (' + p.reference + ')' : '') }), h('span', { class: 'num', text: fmt(p.amount) }),
          btn('✕', 'small danger', function () { pays.splice(i, 1); refresh(); })));
      });
      var r = rounding(), collect = due() + r, left = collect - paid();
      summary.textContent = '';
      summary.appendChild(row(T('Total'), fmt(total)));
      if (tip) summary.appendChild(row(T('Tip'), fmt(tip)));
      if (r) summary.appendChild(row(T('Rounding'), fmt(r)));
      summary.appendChild(row(T('To pay'), fmt(collect), 'grand'));
      status.textContent = left > 0 ? TF('Left to pay: {}', fmt(left)) : TF('Change: {}', fmt(-left));
      amount.value = left > 0 ? plain(left) : '';
      done.disabled = left > 0;
    };
    var payBtns = h('div', { class: 'chips' }, D.payment_types.map(function (pt) {
      return btn(pt.name, '', function () {
        var v = parseAmt(amount.value);
        if (v === null || v <= 0) { amount.focus(); return; }
        var step = pt.method === 'cash' ? (pt.rounding || 0) : 0;
        // exact remaining in cash with rounding: take the rounded amount
        if (step > 0) {
          var others = pays.filter(function (p) { return !p.step; }).reduce(function (a, p) { return a + p.amount; }, 0);
          var left = Math.max(0, due() - others - pays.filter(function (p) { return p.step; }).reduce(function (a, p) { return a + p.amount; }, 0));
          if (v === left) v = roundCash(left, step);
        }
        var add = function () {
          pays.push({ payment_type_id: pt.id, amount: v, name: pt.name, step: step, method: pt.method, reference: pt.method === 'cash' ? '' : ref.value.trim() });
          ref.value = ''; qrBox.textContent = ''; refresh();
        };
        if (pt.qr) {
          // show the shop's QR; the cashier confirms once the customer's payment shows up
          qrBox.textContent = '';
          qrBox.appendChild(h('img', { src: pt.qr, alt: pt.name, style: 'width:min(260px,70vw);height:auto;border-radius:10px;background:#fff;padding:8px' }));
          qrBox.appendChild(h('p', { style: 'margin:0;text-align:center', text: TF('Ask the customer to scan and pay {}.', fmt(v)) }));
          qrBox.appendChild(btn(T('Payment received'), 'primary', add));
          return;
        }
        add();
      });
    }));
    function complete() {
      done.disabled = true;
      var body = saleBody();
      body.tip = tip;
      body.payments = pays.map(function (p) { return { payment_type_id: p.payment_type_id, amount: p.amount, reference: p.reference || '' }; });
      var payload = { sale: body };
      if (S.ticket) payload.ticket_id = S.ticket.id;
      var finish = function (r) {
        resetTicket();
        if (!r.offline) load();
        open(T('Sale complete'), [
          h('div', { class: 'kpis' },
            h('div', { class: 'kpi' }, h('div', { class: 'label', text: T('Change') }), h('div', { class: 'value', text: fmt(r.change) })),
            h('div', { class: 'kpi' }, h('div', { class: 'label', text: T('Paid') }), h('div', { class: 'value', text: fmt(r.due) }))),
          h('p', { class: 'muted', text: TF('Receipt #{}', r.number) + (r.points_earned ? ' · ' + TF('earned {} in points', fmt(r.points_earned)) : '') }),
          r.offline ? h('p', { class: 'notice', text: T('Saved on this device without internet. It will be sent automatically when the connection is back.') }) : null
        ], [btn(T('Print receipt'), '', function () { printSale(r); }),
            btn(T('New sale'), 'primary', close)]);
        afterSale(r, pays);
      };
      api('POST', '/pos/sale', withPin(payload)).then(finish).catch(function (e) {
        if (e.offline) {
          try { finish(offlineSale(payload, pays, tip)); } catch (x) { done.disabled = false; status.textContent = x.message; }
          return;
        }
        done.disabled = false; status.textContent = e.message;
      });
    }
    open(TF('Charge {}', fmt(total)), [tipBox, summary, status, field(T('Amount'), amount), ref, payBtns, qrBox, list], [done]);
    refresh();
  }
  function resetTicket() { S.lines = []; S.customer = null; S.discounts = []; S.redeem = 0; S.quote = null; S.ticket = null; renderTicket(); }

  // ---------- receipts and refunds ----------
  function receiptsDialog() {
    var input = h('input', { type: 'search', placeholder: T('Receipt number') });
    var list = h('div', { style: 'display:grid;gap:6px' });
    var go = function () {
      var showQueued = function () {
        queue().slice().reverse().forEach(function (e) {
          list.appendChild(btn('#' + e.sale.number + ' · ' + e.receipt.at + ' · ' + fmt(e.receipt.collected) + ' · ' + (e.error ? T('Needs attention') : T('Waiting to send')), '', offlineDialog));
        });
      };
      api('GET', '/pos/receipts?device=' + CFG.device + '&q=' + encodeURIComponent(input.value)).catch(function (e) {
        if (e.offline) { list.textContent = ''; showQueued(); list.appendChild(h('p', { class: 'muted', text: T('Older receipts need an internet connection.') })); return null; }
        throw e;
      }).then(function (rows) {
        if (!rows) return;
        list.textContent = '';
        showQueued();
        if (!rows.length && !queue().length) list.appendChild(h('p', { class: 'muted', text: T('No receipts.') }));
        rows.forEach(function (r) {
          list.appendChild(btn('#' + r.number + ' · ' + r.at + ' · ' + (r.kind === 'refund' ? T('Refund') + ' ' : '') + fmt(r.total) + (r.cancelled ? ' · ' + T('cancelled') : ''), '', function () { showReceipt(r.id); }));
        });
      }).catch(fail);
    };
    input.addEventListener('input', function () { clearTimeout(input._t); input._t = setTimeout(go, 200); });
    open(T('Receipts'), [input, list]);
    go();
  }
  function showReceipt(id) {
    api('GET', '/pos/receipts/' + id).then(function (r) {
      var nodes = [h('p', { class: 'muted', text: r.at + ' · ' + r.employee + (r.customer ? ' · ' + r.customer : '') + (r.cancelled ? ' · ' + T('CANCELLED') : '') })];
      r.lines.forEach(function (l) {
        nodes.push(row(qtyText(l.quantity) + ' × ' + l.name + (l.variant ? ' (' + l.variant + ')' : '') + (l.refunded ? ' · ' + TF('refunded {}', qtyText(l.refunded)) : ''), fmt(l.net)));
      });
      nodes.push(row(T('Total'), fmt(r.total), 'grand'));
      if (r.tip) nodes.push(row(T('Tip'), fmt(r.tip)));
      if (r.rounding) nodes.push(row(T('Rounding'), fmt(r.rounding)));
      r.payments.forEach(function (p) { nodes.push(row(p.name + (p.reference ? ' (' + p.reference + ')' : ''), fmt(p.amount), 'muted')); });
      var actions = [btn(T('Print'), '', function () { printReceiptObj(r, r.id); })];
      if (r.kind === 'sale' && !r.cancelled && r.lines.some(function (l) { return l.quantity - l.refunded > 0; })) actions.push(btn(T('Refund'), 'danger', function () { refundDialog(r); }));
      open((r.kind === 'refund' ? T('Refund') : T('Receipt')) + ' #' + r.number, nodes, actions);
    }).catch(fail);
  }
  function refundDialog(r) {
    var inputs = [];
    var nodes = [h('p', { class: 'muted', text: T('Choose how many of each item to refund. Money goes back to the original payment types.') })];
    r.lines.forEach(function (l) {
      var left = l.quantity - l.refunded;
      if (left <= 0) return;
      var inp = h('input', { inputmode: 'decimal', value: qtyText(left) });
      inputs.push({ line: l, el: inp, max: left });
      nodes.push(field(l.name + (l.variant ? ' (' + l.variant + ')' : '') + ' · ' + TF('up to {}', qtyText(left)), inp));
    });
    open(T('Refund') + ' #' + r.number, nodes, [btn(T('Refund'), 'danger', function () {
      var lines = [];
      for (var i = 0; i < inputs.length; i++) {
        var q = parseFloat(inputs[i].el.value || '0');
        if (isNaN(q) || q < 0 || q > inputs[i].max + 1e-9) { inputs[i].el.focus(); return; }
        if (q > 0) lines.push({ line_id: inputs[i].line.id, quantity: q });
      }
      if (!lines.length) return;
      api('POST', '/pos/refund', withPin({ receipt_id: r.id, lines: lines })).then(function (res) {
        load();
        open(T('Refund done'), [h('p', { text: TF('Refunded {} on receipt #{}.', fmt(res.total), res.number) })],
          [btn(T('Print'), '', function () { window.open('/pos/receipts/' + res.receipt_id + '/print', '_blank'); })]);
      }).catch(fail);
    })]);
  }

  // ---------- shifts ----------
  function refreshShift() {
    if (!D.business.feat_shifts) { $('pos-shift').textContent = ''; return Promise.resolve(); }
    return api('GET', '/pos/shift?device=' + CFG.device).then(function (s) {
      S.shift = s;
      var el = $('pos-shift');
      el.textContent = s.open ? T('Shift open') : T('Shift closed');
      el.className = 'badge ' + (s.open ? 'ok' : 'warn');
    }).catch(function () {});
  }
  function shiftDialog() {
    refreshShift().then(function () {
      var s = S.shift || { open: false };
      if (!s.open) {
        var start = h('input', { inputmode: 'decimal', value: plain(0) });
        return open(T('Open shift'), [field(T('Cash in the drawer'), start)], [btn(T('Open shift'), 'primary', function () {
          var v = parseAmt(start.value); if (v === null) { start.focus(); return; }
          api('POST', '/pos/shift/open', withPin({ amount: v })).then(function () { close(); refreshShift(); flash(T('Shift opened.')); }).catch(fail);
        })]);
      }
      var amt = h('input', { inputmode: 'decimal' }), note = h('input', { placeholder: T('Comment') });
      var actual = h('input', { inputmode: 'decimal', value: plain(s.expected_cash) });
      var move = function (kind) {
        var v = parseAmt(amt.value); if (v === null || v <= 0) { amt.focus(); return; }
        api('POST', '/pos/shift/move', withPin({ kind: kind, amount: v, comment: note.value })).then(function () { close(); shiftDialog(); }).catch(fail);
      };
      open(T('Shift'), [
        h('p', { class: 'muted', text: TF('Opened {} by {}', s.opened_at, s.opened_by) }),
        row(T('Starting cash'), fmt(s.starting_cash)), row(T('Cash payments'), fmt(s.cash_payments)), row(T('Cash refunds'), '-' + fmt(s.cash_refunds)),
        row(T('Paid in'), fmt(s.paid_in)), row(T('Paid out'), '-' + fmt(s.paid_out)), row(T('Expected cash'), fmt(s.expected_cash), 'grand'),
        h('strong', { text: T('Pay in / pay out') }), field(T('Amount'), amt), note,
        h('div', { class: 'form-actions' }, btn(T('Pay in'), '', function () { move('pay_in'); }), btn(T('Pay out'), '', function () { move('pay_out'); })),
        h('strong', { text: T('Close shift') }), field(T('Actual cash in the drawer'), actual)
      ], [btn(T('Close shift'), 'danger', function () {
        var v = parseAmt(actual.value); if (v === null) { actual.focus(); return; }
        api('POST', '/pos/shift/close', withPin({ amount: v })).then(function (r) {
          refreshShift();
          msg(T('Shift closed'), TF('Expected {}, counted {}, difference {}.', fmt(r.expected_cash), fmt(r.actual_cash), fmt(r.difference)));
        }).catch(fail);
      })]);
    });
  }

  // ---------- PIN: switch cashier, clock in/out ----------
  function pinDialog(title, onPin) {
    var p = h('input', { type: 'password', inputmode: 'numeric', autocomplete: 'off', placeholder: 'PIN' });
    p.addEventListener('keydown', function (e) { if (e.key === 'Enter') go(); });
    function go() { if (p.value.trim()) onPin(p.value.trim()); }
    open(title, [p], [btn(T('OK'), 'primary', go)]);
  }
  function switchCashier() {
    pinDialog(T('Switch cashier'), function (pin) {
      api('POST', '/pos/pin', { device_id: CFG.device, pin: pin }).then(function (a) {
        S.pin = pin; S.cashier = a; whoText(); close(); quote(); flash(TF('Cashier: {}', a.name));
      }).catch(fail);
    });
  }
  function clock() {
    pinDialog(T('Clock in/out'), function (pin) {
      api('POST', '/pos/clock', { device_id: CFG.device, pin: pin }).then(function (r) {
        var text = r.state === 'in' ? TF('{} clocked in at {}.', r.name, r.at) : TF('{} clocked out at {} (worked {}).', r.name, r.at, r.worked);
        msg(r.state === 'in' ? T('Clocked in') : T('Clocked out'), text);
      }).catch(fail);
    });
  }

  // ---------- wiring ----------
  var search = $('pos-search');
  search.addEventListener('input', function () { S.search = search.value.trim(); renderGrid(); });
  search.addEventListener('keydown', function (e) {
    if (e.key !== 'Enter' || !S.search) return;
    e.preventDefault();
    var code = S.search;
    search.value = ''; S.search = ''; renderGrid();
    if (!scan(code)) flash(TF('No item with barcode or SKU {}.', code));
  });
  // A scanned code: exact barcode or SKU, or (when enabled) an EAN-13 scale label "2 SSSSS WWWWW C".
  function scan(code) {
    var hit = findCode(function (v) { return (v.barcode && v.barcode === code) || (v.sku && v.sku === code); });
    if (hit) { quickAdd(hit.it, hit.v, null); return true; }
    if (D.business.feat_weight_barcodes && /^2\d{12}$/.test(code) && ean13ok(code)) {
      var sku = String(parseInt(code.slice(1, 6), 10)), grams = parseInt(code.slice(6, 11), 10);
      var w = findCode(function (v) { return v.sku && (v.sku === code.slice(1, 6) || String(parseInt(v.sku, 10)) === sku); });
      if (w && grams > 0) { quickAdd(w.it, w.v, grams / 1000); return true; }
    }
    return false;
  }
  function findCode(test) {
    for (var i = 0; i < D.items.length; i++) for (var j = 0; j < D.items[i].variants.length; j++) {
      if (test(D.items[i].variants[j])) return { it: D.items[i], v: D.items[i].variants[j] };
    }
    return null;
  }
  function ean13ok(c) {
    var sum = 0;
    for (var i = 0; i < 12; i++) sum += parseInt(c[i], 10) * (i % 2 ? 3 : 1);
    return (10 - (sum % 10)) % 10 === parseInt(c[12], 10);
  }
  // Add without a dialog when nothing needs asking (fixed price, no modifiers, quantity known).
  function quickAdd(it, v, qty) {
    var hasMods = D.modifiers.some(function (m) { return it.modifier_ids.indexOf(m.id) >= 0 && m.options.length; });
    if (v.price === null || hasMods || (it.sold_by === 'weight' && qty === null)) return withVariant(it, v);
    addLine(it, v, qty === null ? 1 : qty, null, [], '');
  }
  // Keep the cursor in the search box so a barcode scanner works at any time (not on touch screens,
  // where focusing would keep opening the keyboard).
  var finePointer = window.matchMedia && window.matchMedia('(pointer: fine)').matches;
  function refocus() { if (finePointer && !dlg.open) search.focus(); }
  dlg.addEventListener('close', function () { setTimeout(refocus, 0); });
  document.addEventListener('click', function (e) { if (!e.target.closest('input,select,textarea,dialog')) setTimeout(refocus, 0); });
  $('pos-dining').addEventListener('change', function (e) { S.dining = +e.target.value || null; quote(); });
  $('btn-customer').addEventListener('click', customerDialog);
  $('btn-discount').addEventListener('click', discountDialog);
  $('btn-save').addEventListener('click', function () { saveTicket(null); });
  $('btn-tickets').addEventListener('click', ticketsDialog);
  $('btn-clear').addEventListener('click', function () { if (!S.lines.length || confirm(T('Clear this sale?'))) resetTicket(); });
  $('btn-charge').addEventListener('click', charge);
  $('btn-receipts').addEventListener('click', receiptsDialog);
  $('btn-shift').addEventListener('click', shiftDialog);
  $('btn-pin').addEventListener('click', switchCashier);
  $('btn-clock').addEventListener('click', clock);
  $('pos-net').addEventListener('click', offlineDialog);
  if (window.SMPrint) {
    var pb = btn(T('Printer'), 'small', function () { open(T('Printer'), [window.SMPrint.panel(D.business.language, shopInfo(null))]); });
    pb.id = 'btn-printer';
    $('btn-pin').parentNode.insertBefore(pb, $('btn-pin'));
    window.SMPrint.reconnect().catch(function () {});
  }
  window.addEventListener('online', function () { setOnline(true); syncNow(); });
  window.addEventListener('offline', function () { setOnline(false); });
  setInterval(function () { if (queue().length) syncNow(); }, 20000);
  if ('serviceWorker' in navigator) navigator.serviceWorker.register('/pos-sw.js', { scope: '/pos' }).catch(function () {});
  load().then(function () { renderNet(); syncNow(); refocus(); }).catch(fail);
})();
