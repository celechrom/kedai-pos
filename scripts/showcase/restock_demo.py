"""Restock the local demo shop through the app's stores form (so inventory history records it).
Two items stay low on purpose. Usage: python3 -I restock_demo.py
"""
import secrets
import sqlite3
import time
import urllib.parse
import urllib.request

DB = "/tmp/sm-demo.db"
B = "http://127.0.0.1:3100"
con = sqlite3.connect(DB)
sid = secrets.token_hex(32)
con.execute("INSERT INTO sessions (token, employee_id, business_id, created_at, expires_at) VALUES (?,1,1,?,?)",
            (sid, int(time.time()), int(time.time()) + 600))
con.commit()
rows = con.execute(
    "SELECT v.item_id, v.id, i.name, i.sold_by, vs.in_stock, vs.low_stock, vs.optimal_stock FROM variants v "
    "JOIN items i ON i.id = v.item_id JOIN variant_stores vs ON vs.variant_id = v.id AND vs.store_id = 1").fetchall()
n = 0
for item_id, vid, name, sold_by, stock, low, opt in rows:
    keep_low = name.startswith("Minuman Coklat") or name.startswith("Ubat Gigi")
    if keep_low:
        target = 4 if name.startswith("Minuman Coklat") else 6
    elif stock < (low or 0) + 6:
        target = max(stock, 0) + (36 if sold_by == "each" else 15)
    else:
        continue
    k = f"{vid}-1"
    data = urllib.parse.urlencode({"cell": k, f"avail-{k}": "on", f"price-{k}": "", f"stock-{k}": str(round(target, 3)),
                                   f"low-{k}": "" if low is None else str(low), f"opt-{k}": "" if opt is None else str(opt)}).encode()
    urllib.request.urlopen(urllib.request.Request(B + f"/items/{item_id}/stores", data=data, method="POST",
                                                  headers={"Cookie": f"kedai_session={sid}"}))
    n += 1
con.execute("DELETE FROM sessions WHERE token = ?", (sid,))
con.commit()
low = con.execute("SELECT COUNT(*) FROM variant_stores WHERE low_stock IS NOT NULL AND in_stock <= low_stock").fetchone()[0]
neg = con.execute("SELECT COUNT(*) FROM variant_stores WHERE in_stock < 0").fetchone()[0]
print("restocked", n, "variants; low now:", low, "negative:", neg)
