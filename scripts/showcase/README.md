# Showcase site (GitHub Pages)

The public showcase at https://celechrom.github.io/kedai-pos/ lives on the `gh-pages` branch: a landing
page, the back office exported as static pages in English and Malay, and a POS demo that runs entirely in
the browser (`demo/static/pos-demo.js` answers the POS's requests with the same sale rules as the server).

To rebuild it after changing the app:

1. Run a server on a fresh database: `KEDAI_DB=sqlite:///tmp/sm-demo.db KEDAI_ADDR=127.0.0.1:3100 cargo run`
2. `python3 -I seed_demo.py http://127.0.0.1:3100 /tmp/sm-demo.db` (sample minimart and a week of sales)
3. `python3 -I restock_demo.py` (tops stock back up, leaving two items low)
4. With the `gh-pages` branch checked out in `../kedai-pages`, for each language:
   `python3 -I crawl_demo.py http://127.0.0.1:3100 /tmp/sm-demo.db ../kedai-pages en` (and `ms`)
5. Copy `static/` into `../kedai-pages/demo/static/` (keep `demo.css`, `demo.js`, `pos-demo.js` there), then
   commit and push `gh-pages`.
