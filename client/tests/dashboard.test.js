// Smoke test: a real tracker-server with two uploaded characters, the dashboard in a headless browser.
// Fails on any uncaught page error or a page that does not render. Needs `cargo build -p tracker-server` first.
// Browser: Firefox by default; CI sets BROWSER=chrome and BROWSER_PATH.
import { afterAll, beforeAll, expect, test } from 'bun:test';
import { spawn } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import puppeteer from 'puppeteer-core';

const ROOT = join(import.meta.dir, '..');
const BIN = join(ROOT, 'target/debug', process.platform === 'win32' ? 'tracker-server.exe' : 'tracker-server');
const PORT = 18080 + Math.floor(Math.random() * 1000);
const URL = `http://127.0.0.1:${PORT}/`;
const NAMES = ['Ragnar', 'Åsa Lodbrok'];

let server, browser, page, state;
const errors = [];

beforeAll(async () => {
  state = mkdtempSync(join(tmpdir(), 'tracker-smoke-'));
  server = spawn(BIN, ['--host', '127.0.0.1', '--port', String(PORT), '--state', state],
    { env: { ...process.env, TRACKER_TOKEN: 't', WORLD_DIR: '' }, stdio: ['ignore', 'pipe', 'inherit'] });
  await new Promise((ok, fail) => {
    server.on('error', fail);
    server.on('exit', c => fail(new Error(`tracker-server exited ${c}`)));
    server.stdout.on('data', d => String(d).includes('listening') && ok());
  });
  const save = readFileSync(join(import.meta.dir, 'fixtures/viking.fch')); // made with FchBuilder (core/tests/support)
  for (const n of NAMES) {
    const r = await fetch(`${URL}upload?name=${encodeURIComponent(n)}`, { method: 'POST', headers: { 'X-Token': 't' }, body: save });
    expect(r.status).toBe(200);
  }
  browser = await puppeteer.launch({
    browser: process.env.BROWSER ?? 'firefox',
    executablePath: process.env.BROWSER_PATH ?? '/usr/bin/firefox',
    headless: true,
    args: process.env.BROWSER === 'chrome' ? ['--no-sandbox'] : [],
  });
  page = await browser.newPage();
  await page.setViewport({ width: 1280, height: 900 });
  page.on('pageerror', e => errors.push(String(e)));
  await page.goto(URL);
}, 60000);

afterAll(async () => {
  await browser?.close();
  server?.kill();
  if (state) rmSync(state, { recursive: true, force: true });
});

const text = sel => page.$eval(sel, e => e.textContent);
const visible = sel => page.$eval(sel, e => !e.hidden && e.offsetParent !== null);

test('hall lists both characters', async () => {
  await page.waitForFunction(n => n.every(x => document.getElementById('who').textContent.includes(x)), {}, NAMES);
  expect(await page.$eval('#warn', e => e.hidden)).toBe(true);
});

test('every tab renders', async () => {
  for (const [tab, panel, body] of [['saga', '#sagap', '#saga'], ['road', '#roadp', '#road'], ['ach', '#achp', '#view']]) {
    await page.click(`#tabs a[data-t="${tab}"]`);
    expect(await visible(panel)).toBe(true);
    expect(await page.$eval(body, e => e.children.length)).toBeGreaterThan(0);
  }
});

test('achievement dialog opens and closes', async () => {
  await page.click('#view .card');
  await page.waitForFunction(() => document.getElementById('dlg').open);
  expect((await text('#dlg')).length).toBeGreaterThan(0);
  await page.keyboard.press('Escape');
  await page.waitForFunction(() => !document.getElementById('dlg').open);
});

test('player page', async () => {
  await page.goto(`${URL}#player/${encodeURIComponent(NAMES[1])}`);
  await page.waitForFunction(n => document.title.startsWith(n), {}, NAMES[1]);
});

test('map page without a world says so', async () => {
  await page.goto(`${URL}#map`);
  await page.waitForFunction(() => document.getElementById('mstat').textContent.includes('No world'));
  expect(await visible('#mapp')).toBe(true);
});

test('no uncaught page errors', () => {
  expect(errors).toEqual([]);
});
