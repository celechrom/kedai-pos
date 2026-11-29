"""Export a running Sini Mart back office as static demo pages.
Usage: python3 -I crawl_demo.py http://127.0.0.1:3100 /tmp/sm-demo.db <site-dir> <lang: en|ms>
Writes <site>/demo/<lang>/... (one index.html per page) and <site>/demo/<lang>/pos/ (POS shell + demo data).
"""
import html
import json
import os
import re
import secrets
import sqlite3
import sys
import time
import urllib.error
import urllib.request

BASE, DB, SITE, LANG = sys.argv[1:5]
OUT = os.path.join(SITE, "demo", LANG)
OTHER = "ms" if LANG == "en" else "en"

con = sqlite3.connect(DB)
con.execute("UPDATE businesses SET language = ?", (LANG,))
token = secrets.token_hex(32)
con.execute("INSERT INTO sessions (token, employee_id, business_id, created_at, expires_at) VALUES (?, 1, 1, ?, ?)",
            (token, int(time.time()), int(time.time()) + 3600))
con.commit()

def get(path):
    req = urllib.request.Request(BASE + path, headers={"Cookie": f"kedai_session={token}"})
    try:
        with urllib.request.urlopen(req) as r:
            return r.status, r.headers.get("Content-Type", ""), r.read()
    except urllib.error.HTTPError as e:
        return e.code, "", b""

SKIP = re.compile(r"^/(logout|api/|static/|pos)|\.csv$|/image$|/print$|/labels/print$")
# nav entries come from the first page's sidebar; detail pages are discovered by following links
queue, seen, pages = ["/reports/sales"], set(), {}
MAX = 450
while queue and len(pages) < MAX:
    p = queue.pop(0)
    if p in seen:
        continue
    seen.add(p)
    st, ctype, body = get(p)
    if st != 200 or "text/html" not in ctype:
        continue
    text = body.decode("utf-8", "replace")
    pages[p] = text
    for href in re.findall(r'href="(/[^"#?]*)', text):
        href = href.rstrip("/") or "/"
        if href not in seen and not SKIP.search(href) and href != "/":
            # don't walk every receipt and history row: keep a sample
            if re.match(r"^/reports/receipts/\d+$", href) and len([x for x in seen if x.startswith("/reports/receipts/")]) > 25:
                continue
            queue.append(href)

def rel(page):
    depth = len([s for s in page.strip("/").split("/") if s])
    return "../" * depth

def rewrite(page, text):
    up = rel(page)
    def fix(m):
        attr, url = m.group(1), m.group(2)
        path = url.split("?")[0].split("#")[0]
        if path.startswith("/static/"):
            return f'{attr}="{up}../{path[1:]}"'
        if path in ("/pos",) or path.startswith("/pos"):
            return f'{attr}="{up}pos/"'
        target = (path.rstrip("/") or "/reports/sales")
        if target in pages:
            return f'{attr}="{up}{target.strip("/")}/"'
        if target == "/":
            return f'{attr}="{up}reports/sales/"'
        return f'{attr}="#" data-demo-off="1"'
    text = re.sub(r'(href|src|action)="(/[^"]*)"', fix, text)
    other = f'{up}../{OTHER}/{page.strip("/")}/'
    banner = (
        f'<div class="demo-bar">'
        f'<span>{"Demo · sample data · changes are not saved" if LANG == "en" else "Demo · data contoh · perubahan tidak disimpan"}</span>'
        f'<a href="{up}../../">{"About Sini Mart" if LANG == "en" else "Tentang Sini Mart"}</a>'
        f'<a href="{other}">{"Bahasa Melayu" if LANG == "en" else "English"}</a></div>'
    )
    text = text.replace("<body>", "<body>" + banner, 1).replace('<body class="auth">', '<body class="auth">' + banner, 1)
    text = text.replace("</head>", f'<link rel="stylesheet" href="{up}../static/demo.css"><script src="{up}../static/demo.js" defer></script></head>', 1)
    return text

for page, text in pages.items():
    d = os.path.join(OUT, page.strip("/"))
    os.makedirs(d, exist_ok=True)
    with open(os.path.join(d, "index.html"), "w") as f:
        f.write(rewrite(page, text))
# language root → sales summary
os.makedirs(OUT, exist_ok=True)
with open(os.path.join(OUT, "index.html"), "w") as f:
    f.write('<!doctype html><meta charset="utf-8"><meta http-equiv="refresh" content="0; url=reports/sales/"><a href="reports/sales/">Sini Mart demo</a>')

# ---- POS: page shell + everything the in-browser mock needs ----
st, _, posbody = get("/pos?device=1")
pos = posbody.decode()
pos = re.sub(r'(href|src)="/static/([^"]*)"', r'\1="../../static/\2"', pos)
pos = pos.replace('href="/"', 'href="../reports/sales/"')
pos = pos.replace('<script src="../../static/pos.js"></script>',
                  '<script src="data.js"></script><script src="../../static/pos-demo.js"></script><script src="../../static/pos.js"></script>')
pos = pos.replace("</head>", '<link rel="stylesheet" href="../../static/demo.css"><script src="../../static/demo.js" defer></script></head>', 1)
pos = pos.replace('<body class="pos">', '<body class="pos"><div class="demo-bar"><span>'
                  + ("Demo POS · runs in your browser · nothing is saved" if LANG == "en" else "Demo POS · berjalan dalam pelayar anda · tiada apa disimpan")
                  + '</span><a href="../../../">' + ("About Sini Mart" if LANG == "en" else "Tentang Sini Mart") + '</a>'
                  + f'<a href="../../{OTHER}/pos/">' + ("Bahasa Melayu" if LANG == "en" else "English") + '</a></div>', 1)
os.makedirs(os.path.join(OUT, "pos"), exist_ok=True)
with open(os.path.join(OUT, "pos", "index.html"), "w") as f:
    f.write(pos)

data = json.loads(get("/pos/data?device=1")[2])
receipts = json.loads(get("/pos/receipts?device=1")[2])[:30]
details = {r["id"]: json.loads(get(f"/pos/receipts/{r['id']}")[2]) for r in receipts}
customers = json.loads(get("/pos/customers?q=")[2])
taxes = {}
for item_id, tid, name, rate, kind in con.execute(
        "SELECT it.item_id, t.id, t.name, t.rate, t.kind FROM item_taxes it JOIN taxes t ON t.id = it.tax_id"):
    taxes.setdefault(item_id, []).append({"id": tid, "name": name, "rate": rate, "included": kind == "included"})
exempt = [list(r) for r in con.execute("SELECT tax_id, dining_option_id FROM tax_dining_exempt")]
employees = [{"pin": pin, "name": n, "can_refund": True, "can_discount": True, "can_shift": True}
             for n, pin in con.execute("SELECT name, pin FROM employees WHERE active = 1 AND pin <> ''")]
store = con.execute("SELECT name, address, phone FROM stores LIMIT 1").fetchone()
footer = con.execute("SELECT receipt_footer FROM businesses").fetchone()[0]
demo = {"data": data, "receipts": receipts, "details": details, "customers": customers, "taxes": taxes,
        "exempt": exempt, "employees": employees, "store": store, "footer": footer}
with open(os.path.join(OUT, "pos", "data.js"), "w") as f:
    f.write("window.SM_DEMO=" + json.dumps(demo, ensure_ascii=False) + ";")

con.execute("DELETE FROM sessions WHERE token = ?", (token,))
con.commit()
print(LANG, "pages:", len(pages), "receipts in POS demo:", len(receipts))
