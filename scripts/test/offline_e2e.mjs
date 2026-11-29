// Real-browser outage test for the Sini Mart till, driven through Chrome DevTools.
// Usage: node offline_e2e.mjs <server-binary> <db-file> <session-file>
import { spawn, execFileSync } from 'node:child_process';
import { readFileSync, mkdtempSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const [BIN, DB, SESS] = process.argv.slice(2);
const PORT = 3500, BASE = `http://127.0.0.1:${PORT}`;
const CHROME = '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const sid = readFileSync(SESS, 'utf8').trim();
let ok = true;
const check = (name, cond, detail = '') => { ok &&= !!cond; console.log(`${cond ? 'PASS' : 'FAIL'} ${name}${detail ? '  [' + detail + ']' : ''}`); };
const sql = (q) => execFileSync('sqlite3', [DB, q]).toString().trim();

let server;
async function startServer() {
  server = spawn(BIN, [], { env: { ...process.env, KEDAI_DB: `sqlite://${DB}`, KEDAI_ADDR: `127.0.0.1:${PORT}` }, stdio: 'ignore' });
  for (let i = 0; i < 50; i++) { try { await fetch(`${BASE}/health`); return; } catch { await sleep(200); } }
  throw new Error('server did not start');
}
async function stopServer() { server.kill('SIGTERM'); await sleep(500); }

const profile = mkdtempSync(join(tmpdir(), 'sm-chrome-'));
const chrome = spawn(CHROME, ['--headless=new', '--remote-debugging-port=9333', `--user-data-dir=${profile}`, '--no-first-run', 'about:blank'], { stdio: 'ignore' });
let wsUrl;
for (let i = 0; i < 50 && !wsUrl; i++) {
  try { const t = await (await fetch('http://127.0.0.1:9333/json/list')).json(); wsUrl = t.find((x) => x.type === 'page')?.webSocketDebuggerUrl; } catch { await sleep(200); }
}
const ws = new WebSocket(wsUrl);
await new Promise((r) => ws.addEventListener('open', r));
let seq = 0; const pending = new Map();
ws.addEventListener('message', (m) => { const d = JSON.parse(m.data); if (d.id && pending.has(d.id)) { pending.get(d.id)(d); pending.delete(d.id); } });
const cmd = (method, params = {}) => new Promise((r) => { const id = ++seq; pending.set(id, r); ws.send(JSON.stringify({ id, method, params })); });
const evalJs = async (expression) => { const r = await cmd('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true }); return r.result?.result?.value ?? r.result?.exceptionDetails?.exception?.description; };

try {
  await startServer();
  await cmd('Network.enable');
  await cmd('Network.setCookie', { name: 'kedai_session', value: sid, domain: '127.0.0.1', path: '/' });
  await cmd('Page.enable');
  await cmd('Page.navigate', { url: `${BASE}/pos?device=1` });
  await sleep(3000);
  const reg = await evalJs(`(async () => { const r = await Promise.race([navigator.serviceWorker.ready, new Promise(x => setTimeout(() => x(null), 4000))]); return r ? r.scope : null; })()`);
  check('offline helper installed for the till', reg && reg.endsWith('/pos'), reg);
  // load once more under the helper so the page and menu data are cached
  await cmd('Page.reload'); await sleep(2500);
  const controlled = await evalJs('!!navigator.serviceWorker.controller');
  check('till page is controlled by the helper', controlled);

  const vid = sql("SELECT v.id FROM variants v JOIN items i ON i.id = v.item_id WHERE i.name = 'Gula Pasir 1kg'");
  const stockBefore = Number(sql(`SELECT in_stock FROM variant_stores WHERE variant_id = ${vid} AND store_id = 1`));
  const offlineBefore = Number(sql('SELECT COUNT(*) FROM receipts WHERE offline = 1'));

  // ---- outage ----
  await stopServer();
  await cmd('Page.reload'); await sleep(2500);
  const tiles = await evalJs("document.querySelectorAll('.tile').length");
  check('till opens from cache with the server down', tiles === 18, `${tiles} tiles`);

  await evalJs(`(() => { const s = document.getElementById('pos-search'); s.value = '9556010000024'; s.dispatchEvent(new Event('input')); s.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter' })); })()`);
  await sleep(800);
  const charge = await evalJs("document.getElementById('btn-charge').innerText");
  check('scanning and totals work offline', /2\.85/.test(charge), charge);
  await evalJs("document.getElementById('btn-charge').click()"); await sleep(400);
  await evalJs(`(() => { const d = document.getElementById('dlg'); const a = d.querySelector('input[inputmode=decimal]'); a.value = '5'; const cash = [...d.querySelectorAll('button')].find(b => b.innerText.trim() === 'Cash'); cash.click(); })()`);
  await sleep(300);
  const toPay = await evalJs("document.getElementById('dlg').innerText");
  check('cash rounding applies offline (2.85 stays 2.85, change 2.15)', /Change: RM2\.15/.test(toPay), toPay.split('\n').filter(l => /pay|Change/i.test(l)).join(' | '));
  await evalJs(`[...document.getElementById('dlg').querySelectorAll('button')].find(b => b.innerText.trim() === 'Complete sale').click()`);
  await sleep(800);
  const done = await evalJs("document.getElementById('dlg').innerText");
  check('sale completes offline and says it will be sent', /Saved on this device/.test(done), done.split('\n').slice(0, 6).join(' | '));
  const queued = await evalJs("JSON.parse(localStorage.getItem('sm-queue-1') || '[]').length");
  const badge = await evalJs("document.getElementById('pos-net').innerText");
  check('sale is queued on the device', queued === 1 && /1 to send/.test(badge), `queue ${queued}, badge "${badge}"`);

  // ---- back online ----
  await startServer();
  await evalJs("window.dispatchEvent(new Event('online'))");
  await sleep(3000);
  const left = await evalJs("JSON.parse(localStorage.getItem('sm-queue-1') || '[]').length");
  const offlineAfter = Number(sql('SELECT COUNT(*) FROM receipts WHERE offline = 1'));
  const stockAfter = Number(sql(`SELECT in_stock FROM variant_stores WHERE variant_id = ${vid} AND store_id = 1`));
  const last = sql("SELECT number || ' total ' || total || ' rounding ' || rounding FROM receipts WHERE offline = 1 ORDER BY id DESC LIMIT 1");
  check('queue sent when the server is back', left === 0, `${left} left`);
  check('exactly one receipt recorded on the server', offlineAfter === offlineBefore + 1, last);
  check('stock reduced once on the server', Math.abs(stockBefore - 1 - stockAfter) < 1e-9, `${stockBefore} -> ${stockAfter}`);
  await evalJs("window.dispatchEvent(new Event('online'))"); await sleep(1500);
  check('no duplicate after another sync', Number(sql('SELECT COUNT(*) FROM receipts WHERE offline = 1')) === offlineBefore + 1);
} catch (e) {
  ok = false; console.log('ERROR', e.message);
} finally {
  try { server.kill('SIGTERM'); } catch {}
  ws.close(); chrome.kill('SIGTERM');
  console.log(ok ? 'ALL PASS' : 'SOME CHECKS FAILED');
  process.exit(ok ? 0 : 1);
}
