"""Create a one-hour sign-in for the local test shop and write the cookie value to a file.
Usage: python3 -I make_session.py /tmp/sm-off.db <out-file>
"""
import secrets
import sqlite3
import sys
import time

con = sqlite3.connect(sys.argv[1])
sid = secrets.token_hex(32)
con.execute("INSERT INTO sessions (token, employee_id, business_id, created_at, expires_at) VALUES (?,1,1,?,?)",
            (sid, int(time.time()), int(time.time()) + 3600))
con.commit()
open(sys.argv[2], "w").write(sid)
print("ok")
