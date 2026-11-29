# End-to-end checks

Run against a server seeded with `scripts/showcase/seed_demo.py`.

- `python3 -I test_offline_api.py http://127.0.0.1:3100 /tmp/sm-off.db`: health check, offline sync
  (original time, price and number kept; retries never duplicate; works with no open shift), card approval
  codes, DuitNow QR upload.
- `node offline_e2e.mjs <server-binary> <db-file> <session-file>`: drives headless Chrome through a real
  outage. It installs the till's offline helper, stops the server, sells from the cached till, restarts the
  server and checks the sale is recorded exactly once. `make_session.py` writes a one-hour sign-in for it.
- `node ../../static/escpos.test.mjs`: receipt printer encoding.
