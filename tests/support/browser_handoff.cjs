'use strict';

// Playwright runs in an offline namespace. Each page gets one socket to the
// existing test host. Issuing codes and revoking access stay outside the page.
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { createConnection } = require('node:net');
const { createInterface } = require('node:readline');
const { chromium } = require('/playwright');

async function open(browser, role) {
  const viewport = role === 'reader' ? { width: 880, height: 600 } : { width: 390, height: 760 };
  const page = await browser.newPage({ viewport, offline: true, serviceWorkers: 'block' });
  page.setDefaultTimeout(6000);
  const state = { page };
  let peer;
  await page.exposeBinding('exchange', async ({ frame }, value) => {
    assert.equal(frame, page.mainFrame());
    assert.equal(frame.url(), 'about:blank');
    if (!peer) {
      if (!value?.pair) return { error: 'unpaired' };
      const socket = createConnection('/handoff.sock');
      const replies = createInterface({ input: socket })[Symbol.asyncIterator]();
      peer = { socket, replies };
      socket.once('close', () => {
        peer = undefined;
        delete state.view;
        if (!page.isClosed()) page.evaluate(() => window.dispatchEvent(new Event('detached')));
      });
    }
    const current = peer;
    current.socket.write(JSON.stringify(value) + '\n');
    const line = await current.replies.next();
    if (line.done || current !== peer) return { error: 'unpaired' };
    const reply = JSON.parse(line.value);
    if (value === 'view') state.view = reply;
    return reply;
  });
  page.on('close', () => peer?.socket.destroy());
  await page.setContent(readFileSync('/ui.html', 'utf8'));
  return state;
}

async function step(browser, pages, { role, action, code, expect, capture }) {
  const client = pages[role] ??= await open(browser, role);
  const { page } = client;
  if (action === 'close') {
    await page.close();
    delete pages[role];
    return {};
  }
  if (['pair', 'reused', 'occupied'].includes(action)) {
    await page.fill('#code', code);
    await page.click('#pair');
    if (action !== 'pair') {
      const reason = action === 'occupied' ? 'This role is already in use.' : 'The code is invalid or expired.';
      await page.getByText(reason, { exact: false }).waitFor();
      assert.equal(await page.isVisible('#deny'), false);
      assert.equal(await page.locator('body').getAttribute('data-role'), null);
    }
    assert.equal(await page.inputValue('#code'), '');
  } else if (action === 'read_only') {
    const result = await page.evaluate(deny => window.exchange({ deny }), client.view.binding);
    assert.deepEqual(result, { error: 'read_only' });
  } else if (action === 'revoked' || action === 'interrupted') {
    await page.locator('body[data-state=disconnected]').waitFor();
    assert.equal(await page.locator('body').getAttribute('data-role'), null);
    assert.equal(await page.inputValue('#code'), '');
    assert.equal(await page.textContent('#content'), '');
    assert.equal(await page.textContent('#path'), '');
    if (action === 'interrupted') {
      assert.match(await page.textContent('#notice'), /check the decision.*Do not send it again/);
    }
    assert.equal(await page.isVisible('#deny'), false);
  } else {
    assert.ok(['refresh', 'deny'].includes(action));
    await page.click('#' + action);
  }
  if (expect) {
    await page.locator('body[data-role=' + role + '][data-state=' + expect + ']').waitFor();
    const view = client.view;
    assert.equal(await page.textContent('#revision'), 'Revision ' + view.revision);
    assert.equal(await page.isVisible('#deny'), expect === 'pending' && role === 'reviewer');
    if (expect === 'pending') {
      assert.equal(await page.innerText('#path'), 'summary.txt');
      assert.equal(await page.textContent('#content'), 'total=42\n');
    } else {
      assert.equal(await page.innerText('#decision'), 'Deny');
      assert.equal(view.state, expect);
      assert.ok(!view.binding);
    }
  }
  assert.ok(await page.evaluate(() => document.body.scrollWidth <= innerWidth));
  const response = { ...client.view };
  if (capture) response.image = (await page.screenshot()).toString('base64');
  return response;
}

async function main() {
  const browser = await chromium.launch({ headless: true, executablePath: process.argv[2] });
  const pages = {};
  try {
    for await (const line of createInterface({ input: process.stdin })) {
      console.log(JSON.stringify(await step(browser, pages, JSON.parse(line))));
    }
  } finally {
    await browser.close();
  }
}

main().catch(error => {
  console.error(error);
  process.stdin.destroy();
  process.exitCode = 1;
});
