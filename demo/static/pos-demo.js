// In-browser stand-in for the Sini Mart server, so the POS demo works on a static site.
// It answers the same /pos/* requests as the real server, following the same sale rules
// (discounts spread by price, included and added taxes, 5-sen cash rounding, tips, points).
// Nothing leaves the browser; reloading the page starts over.
(function () {
  'use strict';
  var DEMO = window.SM_DEMO;
  var D = DEMO.data;
  var ms = D.business.language === 'ms';
  function M(en, my) { return ms ? my : en; }
  var receipts = DEMO.receipts.slice();
  var details = DEMO.details;
  var customers = DEMO.customers.slice();
  var tickets = [], ticketSeq = 1, nextId = 900000, nextNo = 5001;
  var clocked = {};
  var shift = { open: true, required: !!D.business.feat_shifts, id: 1, opened_at: stamp(new Date(Date.now() - 3 * 3600e3)), opened_by: D.employee.name,
                starting_cash: 20000, cash_payments: 0, cash_refunds: 0, paid_in: 0, paid_out: 0 };

  function stamp(d) {
    var mon = ms ? ['Jan', 'Feb', 'Mac', 'Apr', 'Mei', 'Jun', 'Jul', 'Ogo', 'Sep', 'Okt', 'Nov', 'Dis'] : ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
    var p = function (n) { return String(n).padStart(2, '0'); };
    return p(d.getDate()) + ' ' + mon[d.getMonth()] + ' ' + d.getFullYear() + ' ' + p(d.getHours()) + ':' + p(d.getMinutes());
  }
  function money(m) { var d = D.business.decimals, a = Math.abs(m) / Math.pow(10, d); return (m < 0 ? '-' : '') + D.business.currency_symbol + a.toFixed(d).replace(/\B(?=(\d{3})+(?!\d))/g, ','); }
  function json(status, obj) { return Promise.resolve(new Response(JSON.stringify(obj), { status: status, headers: { 'Content-Type': 'application/json' } })); }
  function fail(msg, status) { var e = new Error(msg); e.status = status || 400; throw e; }
  function variant(id) {
    for (var i = 0; i < D.items.length; i++) for (var j = 0; j < D.items[i].variants.length; j++)
      if (D.items[i].variants[j].id === id) return { it: D.items[i], v: D.items[i].variants[j] };
    return null;
  }
  function option(id) {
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
  function roundCash(a, s) { if (s <= 1) return a; var r = ((a % s) + s) % s; return r * 2 >= s ? a - r + s : a - r; }
  function actor(pin) {
    if (!pin) return { name: D.employee.name };
    var e = DEMO.employees.filter(function (x) { return x.pin === pin; })[0];
    if (!e) fail(M('Wrong PIN.', 'PIN salah.'), 403);
    return e;
  }

  function compute(sale) {
    if (!sale.lines || !sale.lines.length) fail(M('The ticket is empty.', 'Tiket kosong.'));
    var lines = sale.lines.map(function (li) {
      var f = variant(li.variant_id);
      if (!f) fail(M('An item on the ticket no longer exists.', 'Satu item pada tiket sudah tidak wujud.'));
      var unit = f.v.price !== null ? f.v.price : li.price;
      if (unit === null || unit === undefined) fail(M('Enter a price for ', 'Masukkan harga untuk ') + f.it.name + '.');
      var mods = (li.modifier_option_ids || []).map(option).filter(Boolean);
      var modUnit = mods.reduce(function (a, o) { return a + o.price; }, 0);
      var taxes = (DEMO.taxes[f.it.id] || []).filter(function (t) {
        return !DEMO.exempt.some(function (x) { return x[0] === t.id && x[1] === sale.dining_option_id; });
      });
      return { it: f.it, v: f.v, qty: li.quantity, unit: unit, gross: Math.round((unit + modUnit) * li.quantity), taxes: taxes, mods: mods, note: li.note || '' };
    });
    var gross = lines.reduce(function (a, l) { return a + l.gross; }, 0), remaining = gross, applied = [];
    (sale.discount_ids || []).forEach(function (id) {
      var d = D.discounts.filter(function (x) { return x.id === id; })[0];
      if (!d) return;
      var amt = d.kind === 'percent' ? Math.round(remaining * Math.min(100, d.value) / 100) : Math.min(Math.round(d.value), remaining);
      if (amt > 0) { remaining -= amt; applied.push({ name: d.name, amount: amt }); }
    });
    var redeemed = 0, cust = customers.filter(function (c) { return c.id === sale.customer_id; })[0];
    if (sale.redeem_points > 0) {
      if (!cust) fail(M('Pick a customer to redeem points.', 'Pilih pelanggan untuk menebus mata ganjaran.'));
      if (sale.redeem_points > cust.points) fail(M("The customer doesn't have that many points.", 'Pelanggan tidak mempunyai mata ganjaran sebanyak itu.'));
      redeemed = Math.min(sale.redeem_points, remaining); remaining -= redeemed;
    }
    var discount = gross - remaining, shares = spread(discount, lines.map(function (l) { return l.gross; }));
    var taxAdded = 0, taxIncl = 0, taxRows = {};
    lines.forEach(function (l, i) {
      l.discount = shares[i]; l.net = l.gross - l.discount; l.tax = 0;
      var inc = l.taxes.filter(function (t) { return t.included; }).reduce(function (a, t) { return a + t.rate / 100; }, 0);
      var base = l.net / (1 + inc);
      l.taxes.forEach(function (t) {
        var a = Math.round(base * t.rate / 100); l.tax += a;
        if (t.included) taxIncl += a; else taxAdded += a;
        var r = taxRows[t.id] || (taxRows[t.id] = { name: t.name, rate: t.rate, kind: t.included ? 'included' : 'added', amount: 0 });
        r.amount += a;
      });
    });
    var net = lines.reduce(function (a, l) { return a + l.net; }, 0), total = net + taxAdded;
    var points = cust ? Math.max(0, Math.round(total * D.business.loyalty_percent / 100)) : 0;
    return { lines: lines, gross: gross, discount: discount, net: net, tax_added: taxAdded, tax_included: taxIncl, total: total,
             points_earned: points, points_redeemed: redeemed, applied: applied, taxRows: taxRows, cust: cust };
  }

  function record(c, sale, kind, pays, extra) {
    var id = nextId++, no = '1-' + (nextNo++), now = stamp(new Date());
    var det = {
      id: id, number: no, kind: kind, at: now, gross: c.gross, discount: c.discount, tax_added: c.tax_added, tax_included: c.tax_included,
      total: c.total, tip: extra.tip || 0, rounding: extra.rounding || 0, collected: c.total + (extra.tip || 0) + (extra.rounding || 0),
      points_earned: c.points_earned, points_redeemed: c.points_redeemed, customer: c.cust ? c.cust.name : null, employee: extra.employee,
      cancelled: false, refund_of: extra.refund_of || null, refunds: [], taxes: c.taxRows || {},
      lines: c.lines.map(function (l, i) {
        return { id: id * 100 + i, name: l.it ? l.it.name : l.name, variant: l.v ? l.v.label : (l.variant || ''), quantity: l.qty, refunded: 0,
                 unit_price: l.unit, net: l.net, modifiers: (l.mods || []).map(function (m) { return typeof m === 'string' ? m : m.name; }), variant_id: l.v ? l.v.id : l.variant_id };
      }),
      payments: pays
    };
    details[id] = det;
    receipts.unshift({ id: id, number: no, kind: kind, at: now, total: det.collected, customer: det.customer, cancelled: false });
    return det;
  }

  var routes = {
    'GET /pos/data': function () { return D; },
    'POST /pos/pin': function (b) { var a = actor(b.pin); return { id: 0, name: a.name, can_refund: true, can_discount: true, can_shift: true }; },
    'POST /pos/quote': function (b) {
      if (!b.sale.lines.length) return {};
      var c = compute(b.sale);
      return { receipt_id: 0, number: '', gross: c.gross, discount: c.discount, net: c.net, tax_added: c.tax_added, tax_included: c.tax_included,
               total: c.total, tip: b.sale.tip || 0, rounding: 0, due: c.total + (b.sale.tip || 0), change: 0, points_earned: c.points_earned, points_redeemed: c.points_redeemed };
    },
    'POST /pos/sale': function (b) {
      var a = actor(b.pin), sale = b.sale, c = compute(sale), tip = Math.max(0, sale.tip || 0);
      if (D.business.feat_shifts && !shift.open) fail(M('Open a shift before taking sales.', 'Buka syif sebelum membuat jualan.'));
      var pays = (sale.payments || []).map(function (p) {
        var pt = D.payment_types.filter(function (x) { return x.id === p.payment_type_id; })[0];
        if (!pt) fail(M('Unknown payment type.', 'Jenis bayaran tidak dikenali.'));
        return { name: pt.name, method: pt.method, amount: p.amount, step: pt.method === 'cash' ? (pt.rounding || 0) : 0 };
      });
      var due = c.total + tip, rp = pays.filter(function (p) { return p.step > 0; })[0], rounding = 0;
      if (rp) { var others = pays.filter(function (p) { return !p.step; }).reduce(function (x, p) { return x + p.amount; }, 0); var left = Math.max(0, due - others); rounding = roundCash(left, rp.step) - left; }
      var collect = due + rounding, tendered = pays.reduce(function (x, p) { return x + p.amount; }, 0);
      if (tendered < collect) fail(M('Payment is short by ', 'Bayaran kurang sebanyak ') + money(collect - tendered) + '.');
      if (pays.filter(function (p) { return p.method !== 'cash'; }).reduce(function (x, p) { return x + p.amount; }, 0) > due)
        fail(M('Only cash payments can be more than the amount due.', 'Hanya bayaran tunai boleh melebihi jumlah perlu dibayar.'));
      var change = tendered - collect, left2 = change;
      for (var i = pays.length - 1; i >= 0 && left2 > 0; i--) if (pays[i].method === 'cash') { var take = Math.min(left2, pays[i].amount); pays[i].amount -= take; left2 -= take; }
      pays.forEach(function (p) { if (p.method === 'cash') shift.cash_payments += p.amount; });
      c.lines.forEach(function (l) { if (l.it.track_stock) l.v.in_stock = Math.round((l.v.in_stock - l.qty) * 1000) / 1000; });
      if (c.cust) { c.cust.points += c.points_earned - c.points_redeemed; c.cust.visits += 1; }
      var det = record(c, sale, 'sale', pays.filter(function (p) { return p.amount > 0; }).map(function (p) { return { name: p.name, amount: p.amount }; }),
                       { tip: tip, rounding: rounding, employee: a.name });
      if (b.ticket_id) tickets = tickets.filter(function (t) { return t.id !== b.ticket_id; });
      return { receipt_id: det.id, number: det.number, gross: c.gross, discount: c.discount, net: c.net, tax_added: c.tax_added, tax_included: c.tax_included,
               total: c.total, tip: tip, rounding: rounding, due: collect, change: change, points_earned: c.points_earned, points_redeemed: c.points_redeemed };
    },
    'GET /pos/receipts': function (b, u) {
      var q = (u.searchParams.get('q') || '').trim();
      return receipts.filter(function (r) { return !q || r.number.indexOf(q) >= 0; }).slice(0, 50);
    },
    'POST /pos/refund': function (b) {
      var a = actor(b.pin), o = details[b.receipt_id];
      if (!o || o.kind !== 'sale' || o.cancelled) fail(M('Only active sale receipts can be refunded.', 'Hanya resit jualan yang aktif boleh dibayar balik.'));
      var oNet = o.lines.reduce(function (x, l) { return x + l.net; }, 0), lines = [];
      b.lines.forEach(function (w) {
        var l = o.lines.filter(function (x) { return x.id === w.line_id; })[0];
        if (!l || w.quantity <= 0) return;
        if (w.quantity > l.quantity - l.refunded + 1e-9) fail(M("Can't refund more " + l.name + ' than was sold.', 'Tidak boleh pulangkan lebih banyak ' + l.name + ' daripada yang dijual.'));
        var ratio = w.quantity / l.quantity; l.refunded += w.quantity;
        var f = variant(l.variant_id); if (f && f.it.track_stock) f.v.in_stock = Math.round((f.v.in_stock + w.quantity) * 1000) / 1000;
        lines.push({ name: l.name, variant: l.variant, qty: w.quantity, unit: l.unit_price, net: Math.round(l.net * ratio), mods: l.modifiers, variant_id: l.variant_id });
      });
      if (!lines.length) fail(M('Pick at least one item to refund.', 'Pilih sekurang-kurangnya satu item untuk dibayar balik.'));
      var net = lines.reduce(function (x, l) { return x + l.net; }, 0), share = oNet ? net / oNet : 0;
      var c = { lines: lines, gross: net, discount: 0, net: net, tax_added: Math.round(o.tax_added * share), tax_included: Math.round(o.tax_included * share), points_earned: 0, points_redeemed: 0, cust: null };
      c.total = net + c.tax_added;
      var parts = spread(c.total, o.payments.map(function (p) { return p.amount; }));
      var pays = o.payments.map(function (p, i) { return { name: p.name, amount: parts[i] }; }).filter(function (p) { return p.amount > 0; });
      pays.forEach(function (p) { var pt = D.payment_types.filter(function (x) { return x.name === p.name; })[0]; if (pt && pt.method === 'cash') shift.cash_refunds += p.amount; });
      var det = record(c, null, 'refund', pays, { employee: a.name, refund_of: o.id });
      o.refunds.push({ id: det.id, number: det.number });
      return { receipt_id: det.id, number: det.number, total: c.total };
    },
    'GET /pos/tickets': function () { return tickets.map(function (t) { return { id: t.id, name: t.name, comment: t.comment, total: t.total, at: t.at, employee: t.employee }; }); },
    'POST /pos/tickets': function (b) {
      var a = actor(b.pin);
      if (!b.name || !b.name.trim()) fail(M('Give the held sale a name.', 'Beri nama jualan yang ditahan.'));
      var t = b.id ? tickets.filter(function (x) { return x.id === b.id; })[0] : null;
      if (!t) { t = { id: ticketSeq++ }; tickets.unshift(t); }
      t.name = b.name.trim(); t.comment = b.comment || ''; t.payload = b.payload; t.total = b.total || 0; t.at = stamp(new Date()); t.employee = a.name;
      return { id: t.id };
    },
    'GET /pos/shift': function () { return shiftInfo(); },
    'POST /pos/shift/open': function (b) { actor(b.pin); shift = { open: true, required: shift.required, id: shift.id + 1, opened_at: stamp(new Date()), opened_by: D.employee.name, starting_cash: b.amount || 0, cash_payments: 0, cash_refunds: 0, paid_in: 0, paid_out: 0 }; return shiftInfo(); },
    'POST /pos/shift/move': function (b) {
      actor(b.pin);
      if (!shift.open) fail(M('Open a shift first.', 'Buka syif dahulu.'));
      if (!(b.amount > 0)) fail(M('Enter an amount above zero.', 'Masukkan jumlah lebih daripada sifar.'));
      if (b.kind === 'pay_in') shift.paid_in += b.amount; else shift.paid_out += b.amount;
      return shiftInfo();
    },
    'POST /pos/shift/close': function (b) {
      actor(b.pin);
      var e = shiftInfo().expected_cash; shift.open = false;
      return { open: false, expected_cash: e, actual_cash: b.amount, difference: b.amount - e };
    },
    'POST /pos/clock': function (b) {
      var a = actor(b.pin), now = stamp(new Date());
      if (clocked[a.name]) { var since = clocked[a.name]; delete clocked[a.name]; var m = Math.round((Date.now() - since) / 60000); return { state: 'out', name: a.name, at: now, worked: Math.floor(m / 60) + ':' + String(m % 60).padStart(2, '0') }; }
      clocked[a.name] = Date.now(); return { state: 'in', name: a.name, at: now };
    },
    'GET /pos/customers': function (b, u) {
      var q = (u.searchParams.get('q') || '').toLowerCase();
      return customers.filter(function (c) { return !q || (c.name + ' ' + (c.phone || '') + ' ' + (c.email || '')).toLowerCase().indexOf(q) >= 0; }).slice(0, 20);
    },
    // offline sales made in the demo (with the device set to offline) "sync" here
    'POST /pos/sync': function (b) {
      return { results: (b.sales || []).map(function (x) {
        receipts.unshift({ id: nextId++, number: x.sale.number, kind: 'sale', at: stamp(new Date(x.sale.created_at * 1000)), total: 0, customer: null, cancelled: false });
        return { client_uuid: x.sale.client_uuid, ok: true, receipt_id: nextId - 1, number: x.sale.number };
      }) };
    },
    'POST /pos/customers': function (b) {
      if (!b.name || !b.name.trim()) fail(M("Enter the customer's name.", 'Masukkan nama pelanggan.'));
      var c = { id: nextId++, name: b.name.trim(), phone: b.phone || '', email: b.email || '', points: 0, visits: 0 };
      customers.unshift(c); return c;
    }
  };
  function shiftInfo() {
    if (!shift.open) return { open: false, required: shift.required };
    var s = Object.assign({}, shift);
    s.expected_cash = s.starting_cash + s.cash_payments - s.cash_refunds + s.paid_in - s.paid_out;
    return s;
  }

  var realFetch = window.fetch.bind(window);
  window.fetch = function (url, opts) {
    var u = new URL(url, location.origin), path = u.pathname;
    if (path.indexOf('/pos/') !== 0) return realFetch(url, opts);
    var method = (opts && opts.method) || 'GET', body = opts && opts.body ? JSON.parse(opts.body) : {};
    var m, key = method + ' ' + path;
    try {
      if ((m = path.match(/^\/pos\/receipts\/(\d+)$/))) {
        var d = details[+m[1]]; if (!d) fail(M('Receipt not found.', 'Resit tidak dijumpai.'), 404); return json(200, d);
      }
      if ((m = path.match(/^\/pos\/tickets\/(\d+)$/))) {
        var t = tickets.filter(function (x) { return x.id === +m[1]; })[0];
        if (!t) fail(M('That held sale was already closed.', 'Jualan yang ditahan itu sudah ditutup.'), 404);
        return json(200, { id: t.id, name: t.name, comment: t.comment, payload: t.payload });
      }
      if ((m = path.match(/^\/pos\/tickets\/(\d+)\/delete$/))) { tickets = tickets.filter(function (x) { return x.id !== +m[1]; }); return json(200, { deleted: +m[1] }); }
      var h = routes[key];
      if (!h) fail('Not available in the demo', 404);
      return json(200, h(body, u));
    } catch (e) {
      return json(e.status || 400, { error: e.message });
    }
  };

  // Printable receipts open in a new window, built here instead of on the server.
  var realOpen = window.open.bind(window);
  window.open = function (url, target) {
    var m = String(url).match(/\/pos\/receipts\/(\d+)\/print$/);
    if (!m) return realOpen(url, target);
    var r = details[+m[1]]; if (!r) return null;
    var w = realOpen('', '_blank'); if (!w) return null;
    var esc = function (s) { return String(s == null ? '' : s).replace(/[&<>"]/g, function (c) { return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]; }); };
    var row = function (a, b, cls) { return '<div class="r ' + (cls || '') + '"><span>' + esc(a) + '</span><span>' + esc(b) + '</span></div>'; };
    var st = DEMO.store || ['Sini Mart', '', ''];
    var html = '<!doctype html><html><head><meta charset="utf-8"><title>' + esc(r.number) + '</title><style>body{font:13px/1.4 ui-monospace,Menlo,monospace;max-width:300px;margin:12px auto;color:#000;background:#fff}.c{text-align:center}.r{display:flex;justify-content:space-between;gap:8px}hr{border:0;border-top:1px dashed #000}.b{font-weight:700}.m{color:#444;padding-left:10px}</style></head><body>' +
      '<p class="c"><strong>' + esc(st[0]) + '</strong><br>' + esc(st[1]) + '<br>' + esc(st[2]) + '</p>' +
      '<p class="c b">' + (r.kind === 'refund' ? M('REFUND', 'BAYARAN BALIK') + ' ' : '') + '#' + esc(r.number) + '</p><p>' + esc(r.at) + '<br>' + M('Cashier', 'Juruwang') + ': ' + esc(r.employee) + (r.customer ? '<br>' + M('Customer', 'Pelanggan') + ': ' + esc(r.customer) : '') + '</p><hr>';
    r.lines.forEach(function (l) { html += row(l.name + (l.variant ? ' (' + l.variant + ')' : ''), money(l.net)) + '<div class="m">' + esc(Math.round(l.quantity * 1000) / 1000) + ' × ' + esc(money(l.unit_price)) + '</div>'; });
    html += '<hr>' + row(M('Subtotal', 'Subjumlah'), money(r.gross));
    if (r.discount) html += row(M('Discounts', 'Diskaun'), '-' + money(r.discount));
    if (r.tax_added) html += row(M('Tax', 'Cukai'), money(r.tax_added));
    if (r.tax_included) html += row(M('Included tax', 'Cukai termasuk'), money(r.tax_included));
    html += row(M('TOTAL', 'JUMLAH'), money(r.total), 'b');
    if (r.tip) html += row(M('Tip', 'Tip'), money(r.tip));
    if (r.rounding) html += row(M('Rounding', 'Pembundaran'), money(r.rounding));
    r.payments.forEach(function (p) { html += row(p.name, money(p.amount)); });
    html += '<hr><p class="c">' + esc(DEMO.footer || '') + '</p><p class="c"><button onclick="window.print()">' + M('Print', 'Cetak') + '</button></p></body></html>';
    w.document.write(html); w.document.close();
    return w;
  };
})();
