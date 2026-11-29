"""Seed a demo minimart into a running Sini Mart server through its own forms and POS API.
Usage: python3 -I seed_demo.py http://127.0.0.1:3100 /tmp/sm-demo.db
"""
import http.cookiejar
import json
import random
import secrets
import sqlite3
import sys
import time
import urllib.parse
import urllib.request

B, DB = sys.argv[1], sys.argv[2]
random.seed(7)
cj = http.cookiejar.CookieJar()
op = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(cj))


def form(path, data):
    body = urllib.parse.urlencode(data, doseq=True).encode()
    r = op.open(urllib.request.Request(B + path, data=body, method="POST"))
    return r.status


def js(path, obj):
    req = urllib.request.Request(B + path, data=json.dumps(obj).encode(), headers={"Content-Type": "application/json"}, method="POST")
    try:
        return json.loads(op.open(req).read())
    except urllib.error.HTTPError as e:
        return json.loads(e.read() or b"{}")


def sql(q, *a):
    con = sqlite3.connect(DB)
    cur = con.execute(q, a)
    rows = cur.fetchall()
    con.commit()
    con.close()
    return rows


form("/register", dict(business="Sini Mart (Demo)", name="Pemilik Demo", email="demo@sinimart.test",
                       password=secrets.token_hex(12), currency="RM", utc_offset="8", language="en"))
sql("UPDATE businesses SET feat_shifts = 0, feat_open_tickets = 1, feat_weight_barcodes = 1, loyalty_percent = 1, "
    "receipt_footer = 'Terima kasih! Thank you for shopping at Sini Mart.'")
sql("UPDATE stores SET name = 'Sini Mart Bangsar', address = '12 Jalan Telawi', city = 'Kuala Lumpur', phone = '03-2201 1234'")

# taxes, categories, discounts, supplier
form("/settings/taxes/new", dict(name="Cukai Jualan 10%", rate="10", kind="included"))
cats = [("Minuman", "#1e88e5"), ("Makanan Kering", "#fb8c00"), ("Roti & Tenusu", "#fdd835"),
        ("Buah & Sayur", "#43a047"), ("Barangan Rumah", "#5e35b1")]
for name, color in cats:
    form("/items/categories/new", dict(name=name, color=color))
form("/items/discounts/new", dict(name="Ahli 5%", kind="percent", value="5"))
form("/items/discounts/new", dict(name="Rebat RM2", kind="amount", value="2.00"))
form("/inventory/suppliers", dict(name="Pengedar Borong KL Sdn Bhd", contact="Encik Lim", email="", phone="03-5555 0101",
                                  website="", address="Lot 5, Kawasan Perindustrian Shah Alam", note=""))

# items: name, category#, price, cost, barcode, shape, sold_by, taxed, variants [(opt, price, cost, barcode)]
items = [
    ("Beras Wangi 5kg", 2, "26.90", "21.00", "9556010000017", "square", "each", False, None),
    ("Gula Pasir 1kg", 2, "2.85", "2.40", "9556010000024", "square", "each", False, None),
    ("Minyak Masak 2kg", 2, "12.90", "10.20", "9556010000031", "hexagon", "each", False, None),
    ("Mi Segera Kari (5 pek)", 2, "4.60", "3.40", "9556010000048", "circle", "each", False, None),
    ("Biskut Krim Kraker", 2, "4.20", "3.10", "9556010000055", "square", "each", False, None),
    ("Roti Putih", 3, "3.90", "2.90", "9556010000062", "square", "each", False, None),
    ("Susu Segar 1L", 3, "7.50", "5.90", "9556010000079", "circle", "each", False, None),
    ("Telur", 3, None, None, None, "circle", "each", False,
     [("Gred A (10 biji)", "5.20", "4.30", "9556010000086"), ("Gred B (10 biji)", "4.70", "3.90", "9556010000093")]),
    ("Air Mineral", 1, None, None, None, "octagon", "each", False,
     [("500ml", "1.20", "0.65", "9556010000109"), ("1.5L", "2.20", "1.30", "9556010000116")]),
    ("Kopi 3-dalam-1 (20 uncang)", 1, "16.90", "13.20", "9556010000123", "square", "each", False, None),
    ("Teh Bunga (25 uncang)", 1, "8.50", "6.40", "9556010000130", "square", "each", False, None),
    ("Minuman Coklat Malt 1kg", 1, "32.90", "26.50", "9556010000147", "hexagon", "each", False, None),
    ("Pisang Berangan (kg)", 4, "6.50", "4.20", "", "circle", "weight", False, None),
    ("Bawang Merah (kg)", 4, "8.90", "6.10", "", "circle", "weight", False, None),
    ("Serbuk Pencuci 2kg", 5, "18.90", "14.10", "9556010000154", "square", "each", True, None),
    ("Tisu Muka (3 kotak)", 5, "9.90", "7.20", "9556010000161", "square", "each", True, None),
    ("Ubat Gigi 150g", 5, "7.90", "5.60", "9556010000178", "octagon", "each", True, None),
    ("Sabun Mandi (3 ketul)", 5, "6.50", "4.70", "9556010000185", "square", "each", True, None),
]
for name, cat, price, cost, barcode, shape, sold_by, taxed, variants in items:
    f = dict(name=name, category_id=str(cat), supplier_id="1", description="", sold_by=sold_by, tile="color",
             color=dict(cats)[cats[cat - 1][0]], shape=shape, track_stock="on", option1="", option2="", option3="")
    if taxed:
        f["tax_ids"] = "1"
    if variants:
        f.update(has_variants="on", price="", cost="", sku="", barcode="", option1="Jenis" if name == "Telur" else "Saiz")
        f["variant_id"] = [""] * len(variants)
        f["opt1"] = [v[0] for v in variants]
        f["opt2"] = [""] * len(variants)
        f["opt3"] = [""] * len(variants)
        f["v_price"] = [v[1] for v in variants]
        f["v_cost"] = [v[2] for v in variants]
        f["v_sku"] = [""] * len(variants)
        f["v_barcode"] = [v[3] for v in variants]
    else:
        f.update(price=price, cost=cost, sku="", barcode=barcode or "")
    form("/items/new", f)

# scale items get 5-digit SKUs for weight barcodes
sql("UPDATE variants SET sku = '00042' WHERE item_id = (SELECT id FROM items WHERE name = 'Pisang Berangan (kg)')")
sql("UPDATE variants SET sku = '00043' WHERE item_id = (SELECT id FROM items WHERE name = 'Bawang Merah (kg)')")

# opening stock through the stores form (records stock edits in inventory history)
variants = sql("SELECT v.id, i.name, i.sold_by FROM variants v JOIN items i ON i.id = v.item_id ORDER BY v.id")
for vid, name, sold_by in variants:
    k = f"{vid}-1"
    stock = random.choice([18, 24, 36, 48, 60]) if sold_by == "each" else random.choice([25, 40])
    low, opt = (8, 48) if sold_by == "each" else (5, 40)
    if name.startswith("Minuman Coklat") or name.startswith("Ubat Gigi"):
        stock = 6  # a couple of low-stock items for the demo
    item_id = sql("SELECT item_id FROM variants WHERE id = ?", vid)[0][0]
    form(f"/items/{item_id}/stores", {"cell": k, f"avail-{k}": "on", f"price-{k}": "", f"stock-{k}": str(stock),
                                      f"low-{k}": str(low), f"opt-{k}": str(opt)})

# customers and a second cashier
custs = [("Nur Aisyah", "012-345 6789"), ("Tan Wei Ming", "016-222 8811"), ("Kumar Raj", "019-777 1200"),
         ("Siti Hajar", "013-908 4455"), ("Ahmad Firdaus", "017-650 3321")]
cust_ids = [js("/pos/customers", {"name": n, "phone": p})["id"] for n, p in custs]
cashier_role = sql("SELECT id FROM roles WHERE name IN ('Cashier','Juruwang') LIMIT 1")[0][0]
sql("INSERT INTO employees (business_id, role_id, name, phone, pin, created_at) VALUES (1, ?, 'Aina', '011-2345 6789', '1111', ?)",
    cashier_role, int(time.time()))

# a week of sales: baskets through the real POS API, then spread over the past 6 days
vs = sql("SELECT v.id, i.sold_by FROM variants v JOIN items i ON i.id = v.item_id")
def basket():
    lines = []
    for vid, sold_by in random.sample(vs, random.randint(1, 5)):
        q = round(random.uniform(0.4, 1.8), 3) if sold_by == "weight" else random.choice([1, 1, 1, 2, 3])
        lines.append({"variant_id": vid, "quantity": q})
    return lines

def sell(pin=None, when=None):
    lines = basket()
    sale = {"store_id": 0, "lines": lines}
    if random.random() < 0.35:
        sale["customer_id"] = random.choice(cust_ids)
    if random.random() < 0.12:
        sale["discount_ids"] = [1]
    q = js("/pos/quote", {"device_id": 1, "sale": sale})
    total = q.get("total", 0)
    if random.random() < 0.6:
        cash = ((total + 499) // 500) * 500 + random.choice([0, 0, 500, 1000])  # notes, before rounding
        sale["payments"] = [{"payment_type_id": 1, "amount": max(cash, total + 5)}]
    else:
        sale["payments"] = [{"payment_type_id": 2, "amount": total}]
    body = {"device_id": 1, "sale": sale}
    if pin:
        body["pin"] = pin
    r = js("/pos/sale", body)
    if "receipt_id" in r and when:
        sql("UPDATE receipts SET created_at = ? WHERE id = ?", when, r["receipt_id"])
        sql("UPDATE stock_movements SET created_at = ? WHERE ref_kind = 'receipt' AND ref_id = ?", when, r["receipt_id"])
    return r

now = int(time.time())
day = 86400
made = 0
for d in range(6, 0, -1):
    base = now - d * day
    for n in range(random.randint(9, 16)):
        when = base - (base % day) + 9 * 3600 - 8 * 3600 + random.randint(0, 11 * 3600)  # 9am-8pm local
        r = sell(pin=random.choice([None, "1111"]), when=when)
        made += "receipt_id" in r
# today: open a shift and sell
sql("UPDATE businesses SET feat_shifts = 1")
js("/pos/shift/open", {"device_id": 1, "amount": 20000})
for n in range(8):
    made += "receipt_id" in sell(pin=random.choice([None, "1111"]))
# one refund
rid = sql("SELECT id FROM receipts WHERE kind = 'sale' ORDER BY id DESC LIMIT 1 OFFSET 3")[0][0]
line = sql("SELECT id, quantity FROM receipt_lines WHERE receipt_id = ? LIMIT 1", rid)[0]
js("/pos/refund", {"device_id": 1, "receipt_id": rid, "lines": [{"line_id": line[0], "quantity": min(1, line[1])}]})

# a pending purchase order for the low-stock items
low = sql("SELECT v.id, v.cost FROM variants v JOIN variant_stores vs ON vs.variant_id = v.id WHERE vs.low_stock IS NOT NULL AND vs.in_stock <= vs.low_stock")
if low:
    form("/inventory/purchase-orders", dict(supplier_id="1", store_id="1", expected_on="", notes="Pesanan mingguan",
                                            variant_id=[str(v) for v, _ in low], qty=["24"] * len(low),
                                            cost=[f"{c/100:.2f}" for _, c in low], action="create"))
print("receipts:", sql("SELECT COUNT(*) FROM receipts")[0][0], "made:", made,
      "items:", sql("SELECT COUNT(*) FROM items")[0][0], "low:", len(low),
      "POs:", sql("SELECT COUNT(*) FROM purchase_orders")[0][0])
