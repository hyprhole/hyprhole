// Crash recovery: open a window on the phone, SIGKILL the daemon, restart it,
// and verify the window is back where it was and the headless monitor is gone.
import puppeteer from 'puppeteer-core';
import { execSync, spawn } from 'node:child_process';
import fs from 'node:fs';

const SP = process.env.SP;
const sh = (c) => execSync(c, { encoding: 'utf8' }).trim();
const clients = () => JSON.parse(sh('hyprctl clients -j'));
const monitors = () => JSON.parse(sh('hyprctl monitors -j'));
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const MON = process.env.MON, WS = process.env.WS;
async function until(fn, ms) { const end = Date.now() + ms; while (Date.now() < end) { const v = await fn(); if (v) return v; await sleep(100); } return null; }
let fails = 0;
const check = (ok, m) => { console.log(ok ? 'PASS' : 'FAIL', m); if (!ok) fails++; };
const startDaemon = () => {
  const p = spawn(process.env.HYPRHOLED, ['--config', `${SP}/test.toml`],
    { stdio: ['ignore', fs.openSync(`${SP}/daemon.log`, 'a'), fs.openSync(`${SP}/daemon.log`, 'a')], detached: true });
  fs.writeFileSync(`${SP}/daemon.pid`, String(p.pid));
  p.unref();
  return p;
};

const preexisting = new Set(clients().map((c) => c.address)); // stale probes from earlier runs
sh(`hyprctl dispatch 'hl.dsp.exec_cmd("foot -T hyprhole-crash sleep 120", { workspace = "special:hyprholetest silent" })'`);
const probe = await until(() => clients().find((c) => c.title === 'hyprhole-crash' && !preexisting.has(c.address)), 5000);

const browser = await puppeteer.launch({ executablePath: '/usr/bin/chromium', headless: 'new', args: ['--no-sandbox'] });
const page = await browser.newPage();
await page.emulate({ viewport: { width: 390, height: 844, deviceScaleFactor: 3, isMobile: true, hasTouch: true }, userAgent: 'Mozilla/5.0 (Linux; Android 15) Mobile' });
await page.setCookie({ name: 'hyprhole_token', value: 'test-token-for-local-e2e-only', url: 'http://127.0.0.1:7979' });
await page.goto('http://127.0.0.1:7979');
await until(() => page.evaluate(() => S.connected), 10000);
await page.evaluate((a) => openWindow(a), probe.address);
const moved = await until(() => clients().find((c) => c.address === probe.address && c.workspace.name === WS), 5000);
check(!!moved, 'window moved to phone');

const pid = Number(fs.readFileSync(`${SP}/daemon.pid`, 'utf8'));
process.kill(pid, 'SIGKILL');
await sleep(500);
check(clients().find((c) => c.address === probe.address).workspace.name === WS, 'window still on phone after SIGKILL (state left behind)');
await browser.close();

startDaemon();
const back = await until(() => { const c = clients().find((c) => c.address === probe.address); return c && c.workspace.name === 'special:hyprholetest' && c.fullscreen === 0; }, 8000);
check(!!back, 'restarted daemon restored the window to its original workspace, unfullscreened');
check(!!(await until(() => !monitors().some((m) => m.name === MON), 3000)), 'stale headless monitor removed');
const ws = JSON.parse(sh('hyprctl workspaces -j')).map((w) => w.name);
check(!ws.includes(WS), 'no leftover hyprhole workspace');

sh(`hyprctl dispatch "hl.dsp.window.close({ window = 'address:${probe.address}' })"`);
console.log(fails ? `${fails} FAILURE(S)` : 'ALL PASSED');
process.exit(fails ? 1 : 0);
