"""End-to-end checks for offline sync, payment references, QR upload and health on a seeded server.
Usage: python3 -I test_offline_api.py http://127.0.0.1:3100 /tmp/sm-off.db
"""
import json
import secrets
import sqlite3
import sys
import time
import urllib.error
import urllib.request

B, DB = sys.argv[1], sys.argv[2]
con = sqlite3.connect(DB)
sid = secrets.token_hex(32)
con.execute("INSERT INTO sessions (token, employee_id, business_id, created_at, expires_at) VALUES (?,1,1,?,?)",
            (sid, int(time.time()), int(time.time()) + 600))
con.commit()
H = {"Cookie": f"kedai_session={sid}"}
ok = True


def call(path, body=None, ctype="application/json", raw=None):
    data = raw if raw is not None else (json.dumps(body).encode() if body is not None else None)
    req = urllib.request.Request(B + path, data=data, headers={**H, "Content-Type": ctype} if data else H, method="POST" if data else "GET")
    try:
        with urllib.request.urlopen(req) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


def check(name, cond, detail=""):
    global ok
    ok &= bool(cond)
    print(("PASS " if cond else "FAIL ") + name + (f"  [{detail}]" if detail else ""))


st, body = call("/health")
check("health", st == 200 and b'"ok"' in body, body.decode()[:60])

# an item whose price we change after the "offline" sale was taken
vid, price = con.execute("SELECT v.id, v.price FROM variants v JOIN items i ON i.id = v.item_id WHERE i.name = 'Gula Pasir 1kg'").fetchone()
stock_before = con.execute("SELECT in_stock FROM variant_stores WHERE variant_id = ? AND store_id = 1", (vid,)).fetchone()[0]
con.execute("UPDATE variants SET price = price + 100 WHERE id = ?", (vid,))  # price went up by RM1 after the sale
con.execute("UPDATE businesses SET feat_shifts = 1")
con.execute("UPDATE shifts SET closed_at = ? WHERE closed_at IS NULL", (int(time.time()),))  # no open shift
con.commit()

taken_at = int(time.time()) - 3600
uuid = "test-" + secrets.token_hex(8)
sale = {"store_id": 0, "client_uuid": uuid, "created_at": taken_at, "number": "1-OFF1",
        "lines": [{"variant_id": vid, "quantity": 2, "price": price}],
        "payments": [{"payment_type_id": 1, "amount": 1000}]}
st, body = call("/pos/sync", {"device_id": 1, "sales": [{"sale": sale}]})
res = json.loads(body)["results"][0]
check("offline sale recorded without an open shift", res.get("ok"), body.decode()[:160])
rid = res.get("receipt_id")
row = con.execute("SELECT number, created_at, total, rounding, offline, client_uuid FROM receipts WHERE id = ?", (rid,)).fetchone()
check("keeps the till's receipt number and time", row and row[0] == "1-OFF1" and row[1] == taken_at, str(row))
check("keeps the price the customer paid", row and row[2] == 2 * price, f"total {row[2] if row else None} vs {2 * price}")
check("marked as offline", row and row[4] == 1)
stock_after = con.execute("SELECT in_stock FROM variant_stores WHERE variant_id = ? AND store_id = 1", (vid,)).fetchone()[0]
check("stock moved once", abs(stock_before - 2 - stock_after) < 1e-9, f"{stock_before} -> {stock_after}")

st, body = call("/pos/sync", {"device_id": 1, "sales": [{"sale": sale}]})
res2 = json.loads(body)["results"][0]
n = con.execute("SELECT COUNT(*) FROM receipts WHERE client_uuid = ?", (uuid,)).fetchone()[0]
stock_again = con.execute("SELECT in_stock FROM variant_stores WHERE variant_id = ? AND store_id = 1", (vid,)).fetchone()[0]
check("retry returns the same receipt, no duplicate", res2.get("receipt_id") == rid and n == 1 and stock_again == stock_after,
      f"count {n}, receipt {res2.get('receipt_id')} vs {rid}")

bad = dict(sale, client_uuid="", number="x")
st, body = call("/pos/sync", {"device_id": 1, "sales": [{"sale": bad}]})
check("a sale without an id is refused, not recorded", json.loads(body)["results"][0].get("ok") is False, body.decode()[:120])

# payment reference on an online card sale (shift needed for online sales: open one)
call("/pos/shift/open", {"device_id": 1, "amount": 10000})
st, body = call("/pos/sale", {"device_id": 1, "sale": {"store_id": 0, "lines": [{"variant_id": vid, "quantity": 1}],
                                                        "payments": [{"payment_type_id": 2, "amount": price + 100, "reference": "APP123456"}]}})
r = json.loads(body)
refrow = con.execute("SELECT reference FROM receipt_payments WHERE receipt_id = ?", (r.get("receipt_id"),)).fetchone()
check("card approval code stored", refrow and refrow[0] == "APP123456", body.decode()[:120])
st, body = call(f"/pos/receipts/{r.get('receipt_id')}/print")
check("approval code on the printed receipt", b"APP123456" in body)

# QR payment type with an image
con.execute("INSERT INTO payment_types (business_id, name, method, sort) VALUES (1, 'DuitNow QR', 'qr', 5)")
con.commit()
qid = con.execute("SELECT id FROM payment_types WHERE name = 'DuitNow QR'").fetchone()[0]
png = bytes.fromhex("89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000d4944415478da63f8ffff3f0005fe02fea7d0a6c40000000049454e44ae426082")
bnd = "----smtest"
mp = (f"--{bnd}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"qr.png\"\r\nContent-Type: image/png\r\n\r\n").encode() + png + f"\r\n--{bnd}--\r\n".encode()
st, _ = call(f"/settings/payment-types/{qid}/qr", raw=mp, ctype=f"multipart/form-data; boundary={bnd}")
st2, img = call(f"/pos/qr/{qid}")
check("QR image uploaded and served to the till", st2 == 200 and img == png, f"upload {st}, get {st2}")
st, body = call("/pos/data?device=1")
d = json.loads(body)
qr = [p for p in d["payment_types"] if p["id"] == qid][0]
check("till gets the QR link and offline data", qr["qr"] and "taxes" in d and "customers" in d and "shop" in d, str(qr)[:100])
mp_bad = (f"--{bnd}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"x.txt\"\r\nContent-Type: text/plain\r\n\r\nhello\r\n--{bnd}--\r\n").encode()
st, body = call(f"/settings/payment-types/{qid}/qr", raw=mp_bad, ctype=f"multipart/form-data; boundary={bnd}")
check("non-image upload refused", st == 400)

con.execute("UPDATE variants SET price = ? WHERE id = ?", (price, vid))
con.execute("DELETE FROM sessions WHERE token = ?", (sid,))
con.commit()
print("ALL PASS" if ok else "SOME CHECKS FAILED")
