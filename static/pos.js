// Kedai POS. Talks to /pos/* JSON endpoints. Totals always come from the server (/pos/quote) so the
// screen and the saved receipt use the same rules. DOM is built with textContent only.
(function () {
  'use strict';
  var CFG = window.KEDAI_POS || {};
  var D = null; // menu data from /pos/data
  var S = { lines: [], customer: null, dining: null, discounts: [], redeem: 0, pin: null, cashier: null, cat: 'all', search: '', quote: null, shift: null };
  var dlg = document.getElementById('dlg');

  // ---------- helpers ----------
  function $(id) { return document.getElementById(id); }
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
  function qtyText(q) { return String(Math.round(q * 1000) / 1000); }
  function api(method, url, body) {
    return fetch(url, {
      method: method, credentials: 'same-origin',
      headers: body ? { 'Content-Type': 'application/json' } : {},
      body: body ? JSON.stringify(body) : undefined
    }).then(function (r) {
      if (r.redirected && r.url.indexOf('/login') >= 0) { location.href = '/login'; throw new Error('Signed out'); }
      return r.json().catch(function () { return {}; }).then(function (j) {
        if (!r.ok) throw new Error(j.error || ('Request failed (' + r.status + ')'));
        return j;
      });
    });
  }
  function withPin(o) { if (S.pin) o.pin = S.pin; o.device_id = CFG.device; return o; }

  // ---------- dialog ----------
  function open(title, body, actions) {
    dlg.textContent = '';
    dlg.appendChild(h('h2', { text: title }));
    var box = h('div', { style: 'display:grid;gap:10px;max-height:65vh;overflow:auto' });
    (Array.isArray(body) ? body : [body]).forEach(function (b) { if (b) box.appendChild(b); });
    dlg.appendChild(box);
    var bar = h('div', { class: 'form-actions', style: 'margin-top:14px;justify-content:flex-end' });
    (actions || []).forEach(function (a) { bar.appendChild(a); });
    bar.appendChild(h('button', { class: 'btn', type: 'button', text: 'Close', onclick: close }));
    dlg.appendChild(bar);
    if (!dlg.open) dlg.showModal();
    var f = dlg.querySelector('input,select');
    if (f) f.focus();
  }
  function close() { if (dlg.open) dlg.close(); }
  function msg(title, text) { open(title, h('p', { text: text })); }
  function fail(e) { msg('Problem', e.message || String(e)); }
  function field(label, input) { return h('label', { class: 'field' }, h('span', { text: label }), input); }
  function btn(text, cls, fn) { return h('button', { class: 'btn ' + (cls || ''), type: 'button', text: text, onclick: fn }); }

  // ---------- menu ----------
  function load() {
    return api('GET', '/pos/data?device=' + CFG.device).then(function (d) {
      D = d;
      $('pos-title').textContent = d.device.name + ' · ' + d.store.name;
      S.cashier = d.employee;
      whoText();
      var sel = $('pos-dining');
      sel.textContent = '';
      if (d.business.feat_dining_options && d.dining_options.length) {
        d.dining_options.forEach(function (o) { sel.appendChild(h('option', { value: o.id, text: o.name })); });
        S.dining = d.dining_options[0].id;
        sel.style.display = '';
      } else { sel.style.display = 'none'; S.dining = null; }
      $('btn-clock').style.display = d.business.feat_timeclock ? '' : 'none';
      $('btn-shift').style.display = d.business.feat_shifts ? '' : 'none';
      renderCats(); renderGrid(); renderTicket(); refreshShift();
    });
  }
  function whoText() { $('pos-who').textContent = 'Cashier: ' + (S.cashier ? S.cashier.name : ''); }
  function renderCats() {
    var box = $('pos-cats'); box.textContent = '';
    var add = function (id, name) {
      box.appendChild(h('button', { class: 'btn small' + (S.cat === id ? ' on' : ''), type: 'button', text: name,
        onclick: function () { S.cat = id; renderCats(); renderGrid(); } }));
    };
    add('all', 'All items');
    D.categories.forEach(function (c) { if (D.items.some(function (i) { return i.category_id === c.id; })) add(c.id, c.name); });
  }
  function priceText(it) {
    var ps = it.variants.map(function (v) { return v.price; });
    if (ps.some(function (p) { return p === null; })) return ps.every(function (p) { return p === null; }) ? 'Variable' : 'From ' + fmt(Math.min.apply(null, ps.filter(function (p) { return p !== null; })));
    var mn = Math.min.apply(null, ps), mx = Math.max.apply(null, ps);
    return mn === mx ? fmt(mn) : fmt(mn) + '+';
  }
  function renderGrid() {
    var g = $('pos-grid'); g.textContent = '';
    var q = S.search.toLowerCase();
    var items = D.items.filter(function (i) {
      if (S.cat !== 'all' && i.category_id !== S.cat) return false;
      if (!q) return true;
      return i.name.toLowerCase().indexOf(q) >= 0 || i.variants.some(function (v) { return (v.sku || '').toLowerCase() === q || (v.barcode || '') === S.search; });
    });
    if (!items.length) { g.appendChild(h('p', { class: 'muted', text: D.items.length ? 'No items match.' : 'No items yet. Add items in the back office.' })); return; }
    items.forEach(function (it) {
      g.appendChild(h('button', { class: 'tile', type: 'button', style: 'background:' + (/^#[0-9a-fA-F]{6}$/.test(it.color) ? it.color : '#9e9e9e'),
        onclick: function () { pickItem(it); } }, h('span', { text: it.name }), h('small', { text: priceText(it) })));
    });
  }

  // ---------- adding items ----------
  function pickItem(it) {
    if (it.variants.length === 1) return withVariant(it, it.variants[0]);
    open(it.name, it.variants.map(function (v) {
      return btn((v.label || it.name) + ' · ' + (v.price === null ? 'Variable' : fmt(v.price)), '', function () { withVariant(it, v); });
    }));
  }
  function withVariant(it, v) {
    var mods = D.modifiers.filter(function (m) { return it.modifier_ids.indexOf(m.id) >= 0 && m.options.length; });
    var needPrice = v.price === null, needQty = it.sold_by === 'weight';
    if (!mods.length && !needPrice && !needQty) return addLine(it, v, 1, null, [], '');
    var nodes = [], checks = [];
    var priceIn = needPrice ? h('input', { inputmode: 'decimal', placeholder: '0.00' }) : null;
    var qtyIn = h('input', { inputmode: 'decimal', value: needQty ? '' : '1', placeholder: needQty ? 'e.g. 0.250' : '' });
    if (priceIn) nodes.push(field('Price', priceIn));
    nodes.push(field(needQty ? 'Weight / quantity' : 'Quantity', qtyIn));
    mods.forEach(function (m) {
      nodes.push(h('strong', { text: m.name }));
      m.options.forEach(function (o) {
        var c = h('input', { type: 'checkbox', value: o.id });
        checks.push({ el: c, opt: o });
        nodes.push(h('label', { class: 'check' }, c, o.name + (o.price ? ' (+' + fmt(o.price) + ')' : '')));
      });
    });
    open(it.name + (v.label ? ' (' + v.label + ')' : ''), nodes, [btn('Add to ticket', 'primary', function () {
      var price = null;
      if (priceIn) { price = parseAmt(priceIn.value); if (price === null) { priceIn.focus(); return; } }
      var qty = parseFloat(qtyIn.value);
      if (!(qty > 0)) { qtyIn.focus(); return; }
      var sel = checks.filter(function (c) { return c.el.checked; }).map(function (c) { return c.opt; });
      close();
      addLine(it, v, qty, price, sel, '');
    })]);
  }
  function addLine(it, v, qty, price, opts, note) {
    var key = [v.id, price, opts.map(function (o) { return o.id; }).sort().join('.'), note].join('|');
    var same = S.lines.filter(function (l) { return l.key === key; })[0];
    if (same) same.qty += qty;
    else S.lines.push({ key: key, item: it, variant: v, qty: qty, price: price, opts: opts, note: note });
    if (D.business.feat_negative_stock_alerts && it.track_stock) {
      var inTicket = S.lines.filter(function (l) { return l.variant.id === v.id; }).reduce(function (a, l) { return a + l.qty; }, 0);
      if (inTicket > v.in_stock) flash('Only ' + qtyText(v.in_stock) + ' of ' + it.name + ' in stock.');
    }
    renderTicket();
  }
  function flash(text) {
    var t = h('div', { class: 'notice', style: 'position:fixed;left:50%;bottom:20px;transform:translateX(-50%);z-index:50;box-shadow:0 4px 12px rgba(0,0,0,.2)', text: text });
    document.body.appendChild(t);
    setTimeout(function () { t.remove(); }, 2500);
  }

  // ---------- ticket ----------
  function unit(l) { return (l.price !== null ? l.price : l.variant.price) + l.opts.reduce(function (a, o) { return a + o.price; }, 0); }
  function renderTicket() {
    var box = $('pos-lines'); box.textContent = '';
    if (!S.lines.length) box.appendChild(h('p', { class: 'muted', style: 'padding:12px', text: 'Tap items to add them to the ticket.' }));
    S.lines.forEach(function (l, i) {
      var meta = [qtyText(l.qty) + ' × ' + fmt(unit(l))];
      if (l.opts.length) meta.push(l.opts.map(function (o) { return o.name; }).join(', '));
      if (l.note) meta.push('“' + l.note + '”');
      box.appendChild(h('div', { class: 'pos-line', onclick: function () { editLine(i); } },
        h('span', { text: l.item.name + (l.variant.label ? ' (' + l.variant.label + ')' : '') }),
        h('span', { class: 'num', text: fmt(Math.round(unit(l) * l.qty)) }),
        h('span', { class: 'meta', text: meta.join(' · ') })));
    });
    var cb = $('btn-customer');
    cb.textContent = S.customer ? S.customer.name + ' · ' + fmt(S.customer.points) + ' pts' : '+ Customer';
    var db = $('btn-discount');
    db.textContent = S.discounts.length ? 'Discounts (' + S.discounts.length + ')' : 'Discounts';
    quote();
  }
  function editLine(i) {
    var l = S.lines[i];
    var q = h('input', { inputmode: 'decimal', value: qtyText(l.qty) });
    var n = h('input', { value: l.note, placeholder: 'e.g. no ice' });
    open(l.item.name, [field('Quantity', q), field('Note', n)], [
      btn('Remove', 'danger', function () { S.lines.splice(i, 1); close(); renderTicket(); }),
      btn('Save', 'primary', function () {
        var v = parseFloat(q.value);
        if (!(v > 0)) { q.focus(); return; }
        l.qty = v; l.note = n.value.trim(); l.key = l.key + '#' + Date.now();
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
      }).catch(function (e) { if (seq === qSeq) { S.quote = null; renderTotals(e.message); } });
    }, 150);
  }
  function row(label, value, cls) { return h('div', { class: 'row ' + (cls || '') }, h('span', { text: label }), h('span', { class: 'num', text: value })); }
  function renderTotals(error) {
    var t = $('pos-totals'); t.textContent = '';
    var q = S.quote;
    if (error) t.appendChild(h('p', { class: 'alert', text: error }));
    if (!q) { t.appendChild(row('Total', fmt(0), 'grand')); $('btn-charge').textContent = 'Charge'; return; }
    t.appendChild(row('Subtotal', fmt(q.gross)));
    if (q.discount) t.appendChild(row('Discounts', '-' + fmt(q.discount)));
    if (q.tax_added) t.appendChild(row('Tax', fmt(q.tax_added)));
    if (q.tax_included) t.appendChild(row('Included tax', fmt(q.tax_included), 'muted'));
    t.appendChild(row('Total', fmt(q.total), 'grand'));
    if (q.points_earned) t.appendChild(row('Points to earn', fmt(q.points_earned), 'muted'));
    $('btn-charge').textContent = 'Charge ' + fmt(q.total);
  }

  // ---------- customer ----------
  function customerDialog() {
    var input = h('input', { type: 'search', placeholder: 'Name, phone, email or code' });
    var list = h('div', { style: 'display:grid;gap:6px' });
    var search = function () {
      api('GET', '/pos/customers?q=' + encodeURIComponent(input.value)).then(function (rows) {
        list.textContent = '';
        if (!rows.length) list.appendChild(h('p', { class: 'muted', text: 'No customers found.' }));
        rows.forEach(function (c) {
          list.appendChild(btn(c.name + (c.phone ? ' · ' + c.phone : '') + ' · ' + fmt(c.points) + ' pts', '', function () {
            S.customer = c; S.redeem = 0; close(); renderTicket(); if (c.points > 0) redeemDialog();
          }));
        });
      }).catch(fail);
    };
    input.addEventListener('input', function () { clearTimeout(input._t); input._t = setTimeout(search, 200); });
    var actions = [btn('New customer', '', newCustomer)];
    if (S.customer) actions.unshift(btn('Remove from ticket', 'danger', function () { S.customer = null; S.redeem = 0; close(); renderTicket(); }));
    if (S.customer && S.customer.points > 0) actions.unshift(btn('Use points', '', redeemDialog));
    open('Customer', [input, list], actions);
    search();
  }
  function newCustomer() {
    var n = h('input', { required: true }), p = h('input', { inputmode: 'tel' }), e = h('input', { type: 'email' });
    open('New customer', [field('Name', n), field('Phone', p), field('Email', e)], [btn('Save', 'primary', function () {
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
    open('Use points', [h('p', { text: S.customer.name + ' has ' + fmt(S.customer.points) + ' in points.' }), field('Points to use (as money)', a)], [
      btn('Don\'t use', '', function () { S.redeem = 0; close(); renderTicket(); }),
      btn('Use', 'primary', function () {
        var v = parseAmt(a.value);
        if (v === null || v > S.customer.points) { a.focus(); return; }
        S.redeem = v; close(); renderTicket();
      })]);
  }

  // ---------- discounts ----------
  function discountDialog() {
    if (!D.discounts.length) return msg('Discounts', 'No discounts yet. Add them in the back office under Items → Discounts.');
    var checks = D.discounts.map(function (d) {
      var c = h('input', { type: 'checkbox', value: d.id, checked: S.discounts.indexOf(d.id) >= 0 });
      return { c: c, node: h('label', { class: 'check' }, c, d.name + ' (' + (d.kind === 'percent' ? d.value + '%' : fmt(Math.round(d.value))) + ')' + (d.restricted ? ' · restricted' : '')) };
    });
    open('Discounts', checks.map(function (x) { return x.node; }), [btn('Apply', 'primary', function () {
      S.discounts = checks.filter(function (x) { return x.c.checked; }).map(function (x) { return +x.c.value; });
      close(); renderTicket();
    })]);
  }

  // ---------- payment ----------
  function charge() {
    if (!S.lines.length) return flash('The ticket is empty.');
    if (!S.quote) return quote();
    var due = S.quote.total, pays = [];
    var paid = function () { return pays.reduce(function (a, p) { return a + p.amount; }, 0); };
    var amount = h('input', { inputmode: 'decimal' });
    var list = h('div', { style: 'display:grid;gap:4px' });
    var status = h('p', { class: 'kpi' });
    var done = btn('Complete sale', 'primary', complete);
    var refresh = function () {
      list.textContent = '';
      pays.forEach(function (p, i) {
        list.appendChild(h('div', { class: 'row', style: 'display:flex;justify-content:space-between;align-items:center' },
          h('span', { text: p.name }), h('span', { class: 'num', text: fmt(p.amount) }),
          btn('✕', 'small danger', function () { pays.splice(i, 1); refresh(); })));
      });
      var left = due - paid();
      status.textContent = left > 0 ? 'Left to pay: ' + fmt(left) : 'Change: ' + fmt(-left);
      amount.value = left > 0 ? plain(left) : '';
      done.disabled = left > 0;
    };
    var payBtns = h('div', { style: 'display:flex;flex-wrap:wrap;gap:8px' }, D.payment_types.map(function (pt) {
      return btn(pt.name, '', function () {
        var v = parseAmt(amount.value);
        if (v === null || v <= 0) { amount.focus(); return; }
        pays.push({ payment_type_id: pt.id, amount: v, name: pt.name });
        refresh();
      });
    }));
    function complete() {
      done.disabled = true;
      var body = saleBody();
      body.payments = pays.map(function (p) { return { payment_type_id: p.payment_type_id, amount: p.amount }; });
      api('POST', '/pos/sale', withPin({ sale: body })).then(function (r) {
        resetTicket();
        load();
        open('Sale complete', [
          h('div', { class: 'kpis' },
            h('div', { class: 'kpi' }, h('div', { class: 'label', text: 'Change' }), h('div', { class: 'value', text: fmt(r.change) })),
            h('div', { class: 'kpi' }, h('div', { class: 'label', text: 'Total' }), h('div', { class: 'value', text: fmt(r.total) }))),
          h('p', { class: 'muted', text: 'Receipt #' + r.number + (r.points_earned ? ' · earned ' + fmt(r.points_earned) + ' in points' : '') })
        ], [btn('Print receipt', '', function () { window.open('/pos/receipts/' + r.receipt_id + '/print', '_blank'); }),
            btn('New sale', 'primary', close)]);
      }).catch(function (e) { done.disabled = false; status.textContent = e.message; });
    }
    open('Charge ' + fmt(due), [status, field('Amount', amount), payBtns, list], [done]);
    refresh();
  }
  function resetTicket() { S.lines = []; S.customer = null; S.discounts = []; S.redeem = 0; S.quote = null; renderTicket(); }

  // ---------- receipts and refunds ----------
  function receiptsDialog() {
    var input = h('input', { type: 'search', placeholder: 'Receipt number' });
    var list = h('div', { style: 'display:grid;gap:6px' });
    var load = function () {
      api('GET', '/pos/receipts?device=' + CFG.device + '&q=' + encodeURIComponent(input.value)).then(function (rows) {
        list.textContent = '';
        if (!rows.length) list.appendChild(h('p', { class: 'muted', text: 'No receipts.' }));
        rows.forEach(function (r) {
          list.appendChild(btn('#' + r.number + ' · ' + r.at + ' · ' + (r.kind === 'refund' ? 'Refund ' : '') + fmt(r.total) + (r.cancelled ? ' · cancelled' : ''), '', function () { showReceipt(r.id); }));
        });
      }).catch(fail);
    };
    input.addEventListener('input', function () { clearTimeout(input._t); input._t = setTimeout(load, 200); });
    open('Receipts', [input, list]);
    load();
  }
  function showReceipt(id) {
    api('GET', '/pos/receipts/' + id).then(function (r) {
      var nodes = [h('p', { class: 'muted', text: r.at + ' · ' + r.employee + (r.customer ? ' · ' + r.customer : '') + (r.cancelled ? ' · CANCELLED' : '') })];
      r.lines.forEach(function (l) {
        nodes.push(row(qtyText(l.quantity) + ' × ' + l.name + (l.variant ? ' (' + l.variant + ')' : '') + (l.refunded ? ' · refunded ' + qtyText(l.refunded) : ''), fmt(l.net)));
      });
      nodes.push(row('Total', fmt(r.total), 'grand'));
      r.payments.forEach(function (p) { nodes.push(row(p.name, fmt(p.amount), 'muted')); });
      var actions = [btn('Print', '', function () { window.open('/pos/receipts/' + r.id + '/print', '_blank'); })];
      if (r.kind === 'sale' && !r.cancelled && r.lines.some(function (l) { return l.quantity - l.refunded > 0; })) actions.push(btn('Refund', 'danger', function () { refundDialog(r); }));
      open((r.kind === 'refund' ? 'Refund #' : 'Receipt #') + r.number, nodes, actions);
    }).catch(fail);
  }
  function refundDialog(r) {
    var inputs = [];
    var nodes = [h('p', { class: 'muted', text: 'Choose how many of each item to refund. Money goes back to the original payment types.' })];
    r.lines.forEach(function (l) {
      var left = l.quantity - l.refunded;
      if (left <= 0) return;
      var inp = h('input', { inputmode: 'decimal', value: qtyText(left) });
      inputs.push({ line: l, el: inp, max: left });
      nodes.push(field(l.name + (l.variant ? ' (' + l.variant + ')' : '') + ' · up to ' + qtyText(left), inp));
    });
    open('Refund #' + r.number, nodes, [btn('Refund', 'danger', function () {
      var lines = [];
      for (var i = 0; i < inputs.length; i++) {
        var q = parseFloat(inputs[i].el.value || '0');
        if (isNaN(q) || q < 0 || q > inputs[i].max + 1e-9) { inputs[i].el.focus(); return; }
        if (q > 0) lines.push({ line_id: inputs[i].line.id, quantity: q });
      }
      if (!lines.length) return;
      api('POST', '/pos/refund', withPin({ receipt_id: r.id, lines: lines })).then(function (res) {
        load();
        open('Refund done', [h('p', { text: 'Refunded ' + fmt(res.total) + ' on receipt #' + res.number + '.' })],
          [btn('Print', '', function () { window.open('/pos/receipts/' + res.receipt_id + '/print', '_blank'); })]);
      }).catch(fail);
    })]);
  }

  // ---------- shifts ----------
  function refreshShift() {
    if (!D.business.feat_shifts) { $('pos-shift').textContent = ''; return Promise.resolve(); }
    return api('GET', '/pos/shift?device=' + CFG.device).then(function (s) {
      S.shift = s;
      var el = $('pos-shift');
      el.textContent = s.open ? 'Shift open' : 'Shift closed';
      el.className = 'badge ' + (s.open ? 'ok' : 'warn');
    }).catch(function () {});
  }
  function shiftDialog() {
    refreshShift().then(function () {
      var s = S.shift || { open: false };
      if (!s.open) {
        var start = h('input', { inputmode: 'decimal', value: plain(0) });
        return open('Open shift', [field('Cash in the drawer', start)], [btn('Open shift', 'primary', function () {
          var v = parseAmt(start.value); if (v === null) { start.focus(); return; }
          api('POST', '/pos/shift/open', withPin({ amount: v })).then(function () { close(); refreshShift(); flash('Shift opened.'); }).catch(fail);
        })]);
      }
      var amt = h('input', { inputmode: 'decimal' }), note = h('input', { placeholder: 'Comment' });
      var actual = h('input', { inputmode: 'decimal', value: plain(s.expected_cash) });
      var move = function (kind) {
        var v = parseAmt(amt.value); if (v === null || v <= 0) { amt.focus(); return; }
        api('POST', '/pos/shift/move', withPin({ kind: kind, amount: v, comment: note.value })).then(function () { close(); shiftDialog(); }).catch(fail);
      };
      open('Shift', [
        h('p', { class: 'muted', text: 'Opened ' + s.opened_at + ' by ' + s.opened_by }),
        row('Starting cash', fmt(s.starting_cash)), row('Cash payments', fmt(s.cash_payments)), row('Cash refunds', '-' + fmt(s.cash_refunds)),
        row('Paid in', fmt(s.paid_in)), row('Paid out', '-' + fmt(s.paid_out)), row('Expected cash', fmt(s.expected_cash), 'grand'),
        h('strong', { text: 'Pay in / pay out' }), field('Amount', amt), note,
        h('div', { class: 'form-actions' }, btn('Pay in', '', function () { move('pay_in'); }), btn('Pay out', '', function () { move('pay_out'); })),
        h('strong', { text: 'Close shift' }), field('Actual cash in the drawer', actual)
      ], [btn('Close shift', 'danger', function () {
        var v = parseAmt(actual.value); if (v === null) { actual.focus(); return; }
        api('POST', '/pos/shift/close', withPin({ amount: v })).then(function (r) {
          refreshShift();
          msg('Shift closed', 'Expected ' + fmt(r.expected_cash) + ', counted ' + fmt(r.actual_cash) + ', difference ' + fmt(r.difference) + '.');
        }).catch(fail);
      })]);
    });
  }

  // ---------- PIN: switch cashier, clock in/out ----------
  function pinDialog(title, onPin) {
    var p = h('input', { type: 'password', inputmode: 'numeric', autocomplete: 'off', placeholder: 'PIN' });
    p.addEventListener('keydown', function (e) { if (e.key === 'Enter') go(); });
    function go() { if (p.value.trim()) onPin(p.value.trim()); }
    open(title, [p], [btn('OK', 'primary', go)]);
  }
  function switchCashier() {
    pinDialog('Switch cashier', function (pin) {
      api('POST', '/pos/pin', { device_id: CFG.device, pin: pin }).then(function (a) {
        S.pin = pin; S.cashier = a; whoText(); close(); quote(); flash('Cashier: ' + a.name);
      }).catch(fail);
    });
  }
  function clock() {
    pinDialog('Clock in / out', function (pin) {
      api('POST', '/pos/clock', { device_id: CFG.device, pin: pin }).then(function (r) {
        msg(r.state === 'in' ? 'Clocked in' : 'Clocked out', r.name + (r.state === 'in' ? ' clocked in at ' : ' clocked out at ') + r.at + (r.worked ? ' (worked ' + r.worked + ')' : '') + '.');
      }).catch(fail);
    });
  }

  // ---------- wiring ----------
  var search = $('pos-search');
  search.addEventListener('input', function () { S.search = search.value.trim(); renderGrid(); });
  search.addEventListener('keydown', function (e) {
    if (e.key !== 'Enter' || !S.search) return;
    for (var i = 0; i < D.items.length; i++) {
      var it = D.items[i];
      for (var j = 0; j < it.variants.length; j++) {
        var v = it.variants[j];
        if ((v.barcode && v.barcode === S.search) || (v.sku && v.sku === S.search)) {
          withVariant(it, v); search.value = ''; S.search = ''; renderGrid(); return;
        }
      }
    }
  });
  $('pos-dining').addEventListener('change', function (e) { S.dining = +e.target.value || null; quote(); });
  $('btn-customer').addEventListener('click', customerDialog);
  $('btn-discount').addEventListener('click', discountDialog);
  $('btn-clear').addEventListener('click', function () { if (!S.lines.length || confirm('Clear the ticket?')) resetTicket(); });
  $('btn-charge').addEventListener('click', charge);
  $('btn-receipts').addEventListener('click', receiptsDialog);
  $('btn-shift').addEventListener('click', shiftDialog);
  $('btn-pin').addEventListener('click', switchCashier);
  $('btn-clock').addEventListener('click', clock);
  load().catch(fail);
})();
