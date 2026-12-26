const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

function page(setup) {
  const button = {
    localName: 'button', tagName: 'BUTTON', id: 'buy', innerText: 'Купить', isConnected: true,
    getAttribute: () => null, hasAttribute: () => false,
    getBoundingClientRect: () => ({ x: 10, y: 20, width: 80, height: 24 }),
  };
  const host = { isConnected: true };
  host.shadowRoot = { host, mode: 'open', querySelectorAll: q => q === '.shadow' ? [button] : [] };
  const style = new Proxy({
    fontFamily: 'Test Sans', fontSize: '14px', display: 'block', opacity: '1',
    getPropertyValue: () => '#fed',
  }, { get: (obj, k) => obj[k] || '' });
  const doc = {
    addEventListener() {},
    documentElement: { ...button, localName: 'html' },
    body: { ...button, localName: 'body' },
    querySelectorAll(q) {
      if (q === '*') return [host];
      if (q === '[') throw new Error('Bad selector');
      return q.includes('button') ? [button] : [];
    },
    elementFromPoint: (x, y) => x === 10 && y === 20 ? button : null,
    styleSheets: [
      { get cssRules() { throw new Error('Cross origin'); } },
      { cssRules: [{ selectorText: ':root', style: ['color', '--accent'] }] },
    ],
    fonts: [{ status: 'loaded', family: 'Sans' }, { status: 'loaded', family: 'Sans' }, { status: 'loading', family: 'Wait' }],
  };
  // An element without child nodes stands for one text node with its text.
  const textNodes = (el) => el.childNodes && el.childNodes.length
    ? el.childNodes.flatMap(n => n.nodeType === 3 ? [{ ...n, parentElement: el.host ? null : el }] : n.nodeType === 8 ? [] : textNodes(n))
    : [{ nodeValue: el.innerText || '', parentElement: el }];
  doc.createTreeWalker = root => { const left = textNodes(root); return { nextNode: () => left.shift() || null }; };
  const context = {
    document: doc, window: {}, devicePixelRatio: 2, getComputedStyle: () => style, NodeFilter: { SHOW_TEXT: 4 },
    MutationObserver: class { observe() {} },
  };
  context.window.top = context.window;
  if (setup) setup({ button, host, doc, context });
  doc.defaultView = context;
  for (const el of [button, host, doc.documentElement, doc.body]) el.ownerDocument = doc;
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, '../src/web/agent.js'), 'utf8'), context);
  return context.window.__cua;
}

test('styles reads landmarks, computed values, CSS variables and loaded families', () => {
  const text = page().styles(null);
  assert.match(text, /html#/);
  assert.match(text, /fontFamily=Test Sans fontSize=14px/);
  assert.match(text, /:root --accent=#fed/);
  assert.match(text, /loaded fonts: Sans$/);
  assert.ok(text.length <= 4000);
});

test('styles resolves selectors, shadow roots, localized labels and device pixels', () => {
  for (const query of ['css=button', 'css=.shadow', 'купить', '20,40']) {
    assert.match(page().styles(query), /button#buy \[10,20,80,24\]/);
  }
  assert.match(page().styles('css=['), /Invalid CSS/);
  assert.match(page().styles('css=missing'), /no matching/);
});

test('aria-labelledby resolves IDs in the control’s own shadow tree', () => {
  const agent = page(({ button, host, doc }) => {
    button.getAttribute = k => k === 'aria-labelledby' ? 'action missing item' : null;
    button.getRootNode = () => host.shadowRoot;
    doc.getElementById = () => ({ innerText: 'Чужая метка' });
    host.shadowRoot.getElementById = id => ({ action: { innerText: 'Купить' }, item: { innerText: 'билет' } })[id];
    host.shadowRoot.querySelectorAll = q => q.includes('button') ? [button] : [];
    doc.querySelectorAll = q => q === '*' ? [host] : [];
  });
  assert.match(agent.styles('купить билет'), /button#buy/);
  assert.match(agent.styles('чужая метка'), /no matching/);
});

function bridge(tabs = {}, session = {}, windows = {}, downloads, alarms = {}) {
  const event = { addListener() {}, removeListener() {} };
  const sent = [];
  const port = { onMessage: event, onDisconnect: event, postMessage: m => { if (!m.hello) sent.push(m); } };
  const chrome = {
    runtime: { connectNative: () => port, onStartup: event, onInstalled: event },
    downloads,
    storage: { local: { get: async () => ({ profileKey: 'test' }) }, session },
    tabs: { query: async () => [], onActivated: event, onCreated: event, onRemoved: event, onUpdated: event, ...tabs },
    windows: { onFocusChanged: event, onRemoved: event, ...windows },
    alarms: { create() {}, clear: async () => true, onAlarm: event, ...alarms },
  };
  // Deadlines and the heartbeat must not keep the test process running.
  const later = (fn, ms) => { const t = setTimeout(fn, ms); if (ms >= 4000) t.unref(); return t; };
  const context = { chrome, navigator: { userAgent: 'test' }, sent, setTimeout: later, clearTimeout };
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, '../extension/background.js'), 'utf8'), context);
  return context;
}

test('reconnecting the master discards late bridge and CDP replies even when IDs repeat', async () => {
  let finish;
  const tab = new Promise(resolve => { finish = resolve; });
  const { handleMessage, sent } = bridge({ get: () => tab });
  const old = [
    handleMessage({ id: 1, m: 'page_url', p: { h: 7 } }),
    handleMessage({ cdp: { id: 2, method: 'Target.getTargetInfo', params: { targetId: '7' } } }),
  ];
  await handleMessage({ m: 'master_disconnected' });
  await handleMessage({ id: 1, m: 'ping' });
  await handleMessage({ cdp: { id: 2, method: 'Target.getTargets' } });
  finish({ id: 7, url: 'https://old.example/' });
  await Promise.all(old);
  assert.equal(sent.length, 2);
  assert.equal(sent[0].ok, 'pong');
  assert.equal(sent[1].cdp_reply.result.targetInfos.length, 0);
});

test('delayed download lookups cannot publish file paths to a reconnected master', async () => {
  let changed, finish;
  const delayed = new Promise(resolve => { finish = resolve; });
  const worker = bridge({}, {}, {}, {
    onCreated: { addListener() {} },
    onChanged: { addListener: fn => { changed = fn; } },
    search: ({ id }) => id === 1 ? delayed : Promise.resolve([{ filename: 'current.txt', bytesReceived: 7 }]),
  });
  const complete = id => changed({ id, state: { current: 'complete' } });
  complete(1);
  await worker.handleMessage({ m: 'master_disconnected' });
  complete(2);
  finish([{ filename: 'old.txt' }]);
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(worker.sent.map(m => m.cdp_event.params.filePath), ['current.txt']);
  assert.equal(worker.sent[0].cdp_event.params.state, 'completed');
});

test('session snapshots reject a changed origin during the storage lookup', async () => {
  const url = 'https://example.test:8443/a';
  const worker = bridge({ get: async () => ({ url }) });
  worker.URL = URL;
  worker.chrome.cookies = { getAll: async () => [] };
  let storage;
  worker.chrome.scripting = {
    executeScript: async ({ func }) => func ? [{ result: storage }] : [],
  };
  const snapshot = () => worker.dispatch('export_session', { h: 7 });
  const origin = new URL(url).origin;
  storage = { url: origin + '/b', origin };
  assert.equal((await snapshot()).origin, origin);
  for (const other of ['https://example.test', 'http://example.test:8443', 'https://other.test']) {
    storage = { url: other + '/b', origin: other };
    await assert.rejects(snapshot(), /origin changed/);
    storage = { url: other + '/b', origin };
    await assert.rejects(snapshot(), /origin changed/);
  }
});

test('concurrent tab changes wait for the stored ownership set before writing', async () => {
  let load;
  const stored = new Promise(resolve => { load = resolve; });
  const writes = [];
  const worker = bridge({}, {
    get: () => stored,
    set: async data => writes.push([...data.openedByUs]),
  });
  const reading = worker.getOpenedSet();
  const added = worker.markOpened(9);
  const removed = worker.unmarkOpened(7);
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(writes, []);
  load({ openedByUs: [7, 8] });
  await Promise.all([reading, added, removed]);
  assert.deepEqual(writes.at(-1), [8, 9]);
  assert.deepEqual([...await worker.getOpenedSet()], [8, 9]);
});

test('failed navigation and tab removal release update listeners and both timers', async () => {
  function event() {
    const listeners = new Set();
    return {
      listeners,
      addListener: fn => listeners.add(fn),
      removeListener: fn => listeners.delete(fn),
      emit: (...args) => { for (const fn of listeners) fn(...args); },
    };
  }
  const onUpdated = event(), onRemoved = event();
  const timers = new Set();
  const worker = bridge({ onUpdated, onRemoved, reload: async () => {
    onUpdated.emit(7, { status: 'loading' });
    throw new Error('reload failed');
  } });
  worker.setTimeout = fn => { timers.add(fn); return fn; };
  worker.clearTimeout = fn => timers.delete(fn);
  const baseline = onRemoved.listeners.size;
  const checkClean = () => {
    assert.equal(onUpdated.listeners.size, 0);
    assert.equal(onRemoved.listeners.size, baseline);
    assert.equal(timers.size, 0);
  };
  await assert.rejects(worker.dispatch('navigate', { h: 7, url: 'reload' }), /reload failed/);
  checkClean();

  worker.chrome.tabs.reload = async () => {};
  const navigation = worker.dispatch('navigate', { h: 7, url: 'reload' });
  onUpdated.emit(7, { status: 'loading' });
  // Only trigger the temporary navigation listener, not global storage cleanup.
  const removed = [...onRemoved.listeners].at(-1);
  removed(8);
  assert.equal(onUpdated.listeners.size, 1);
  removed(7);
  checkClean();
  await assert.rejects(navigation, /tab was closed/);

  worker.chrome.tabs.reload = async () => {
    onUpdated.emit(7, { status: 'loading' });
    onUpdated.emit(7, { status: 'complete' });
  };
  assert.equal(await worker.dispatch('navigate', { h: 7, url: 'reload' }), true);
  checkClean();
});

test('master disconnect cancels navigation listeners even with a stalled reload', async () => {
  const event = () => {
    const listeners = new Set();
    return { listeners, addListener: fn => listeners.add(fn), removeListener: fn => listeners.delete(fn) };
  };
  const onUpdated = event(), onRemoved = event();
  const worker = bridge({ onUpdated, onRemoved, reload: () => new Promise(() => {}) });
  const timers = new Set();
  worker.setTimeout = fn => { timers.add(fn); return fn; };
  worker.clearTimeout = fn => timers.delete(fn);
  const baseline = onRemoved.listeners.size;
  const old = [1, 2].map(id => worker.handleMessage({ id, m: 'navigate', p: { h: id, url: 'reload' } }));
  assert.equal(onUpdated.listeners.size, 2);
  assert.equal(timers.size, 4);
  await worker.handleMessage({ m: 'master_disconnected' });
  assert.equal(onUpdated.listeners.size, 0);
  assert.equal(onRemoved.listeners.size, baseline);
  assert.equal(timers.size, 0);
  await Promise.all(old);
  assert.deepEqual(worker.sent, []);

  const expired = worker.dispatch('navigate', { h: 1, url: 'reload' });
  const [deadline, grace] = timers;
  grace();
  deadline();
  await assert.rejects(expired, /timed out/);
  assert.equal(timers.size, 0);
  assert.equal(onUpdated.listeners.size, 0);
  assert.equal(onRemoved.listeners.size, baseline);
  worker.chrome.tabs.reload = async id => {
    for (const fn of onUpdated.listeners) {
      fn(id, { status: 'loading' });
      fn(id, { status: 'complete' });
    }
  };
  const load = worker.chrome.tabs.reload;
  worker.chrome.tabs.reload = async id => { await load(id); throw new Error('late rejection'); };
  await assert.rejects(worker.dispatch('navigate', { h: 1, url: 'reload' }), /late rejection/);
  worker.chrome.tabs.reload = load;
  await worker.handleMessage({ id: 1, m: 'navigate', p: { h: 1, url: 'reload' } });
  assert.equal(worker.sent.length, 1);
  assert.equal(worker.sent[0].ok, true);
  assert.equal(timers.size, 0);
});

test('page text, locators and styles never split emoji at UTF-16 limits', () => {
  const agent = page(({ doc, button }) => {
    doc.body.innerText = 'я'.repeat(59999) + '🚀';
    button.id = 'и'.repeat(59) + '🚀';
    button.innerText = 'б'.repeat(59) + '🚀';
  });
  const body = agent.text();
  assert.equal(body.length, 59999);
  assert.equal(agent.textIn(null), body);
  assert.ok(agent.styles('css=button').startsWith('button#' + 'и'.repeat(59) + ' ['));
  const locator = 'role=btn name="' + 'б'.repeat(59) + '"';
  const key = agent.findLoc(locator);
  assert.ok(key);
  assert.equal(agent.loc(key), locator);
  const exact = page(({ doc }) => { doc.body.innerText = 'я'.repeat(59998) + '🚀!'; });
  assert.equal(exact.text().slice(-2), '🚀');
});

test('bridge fetch clips only at complete Unicode characters and reports the original length', async () => {
  const worker = bridge();
  let text;
  worker.fetch = async url => ({ status: 200, url, headers: { get: () => 'text/plain' }, text: async () => text });
  worker.chrome.scripting = {
    executeScript: async ({ func, args }) => func ? [{ result: await func(...args) }] : [],
  };
  const fetchBody = () => worker.dispatch('net_fetch', { h: 1, url: 'https://example.test/' });
  text = 'я'.repeat(19999) + '🚀';
  const reply = await fetchBody();
  assert.equal(reply.len, 20001);
  assert.equal(reply.body.length, 19999);
  text = 'я'.repeat(19998) + '🚀!';
  assert.equal((await fetchBody()).body.slice(-2), '🚀');
});

test('a recycled DOM node regains a usable key after pruning', () => {
  let target, current;
  const agent = page(({ button, doc, context }) => {
    target = current = button;
    doc.querySelector = q => q === '.current' ? current : null;
    doc.querySelectorAll = () => [];
    doc.createTreeWalker = () => ({ nextNode: () => null });
    Object.assign(context, { innerWidth: 800, innerHeight: 600, NodeFilter: {}, location: { href: '' } });
  });
  const locate = () => agent.findLoc('css=.current role=btn name="Купить"');
  const id = locate();
  assert.equal(agent.el(id), target);
  target.isConnected = false;
  for (let i = 0; i < 4000; i++) {
    current = { ...target, isConnected: true };
    locate();
  }
  agent.snap(false);
  assert.equal(agent.el(id), null);
  current = target;
  target.isConnected = true;
  assert.equal(locate(), id);
  assert.equal(agent.el(id), target);
});

test('cached shadow roots keep document order when multiple buttons have the same name', () => {
  let first, hosts;
  const agent = page(({ doc, button }) => {
    hosts = ['first', 'second'].map(id => {
      const host = { isConnected: true, ownerDocument: doc };
      const child = { ...button, id, ownerDocument: doc };
      if (!first) first = child;
      host.shadowRoot = { host, mode: 'open', querySelectorAll: q => q.includes('button') ? [child] : [] };
      return host;
    });
    doc.querySelectorAll = q => q === '*' ? hosts : [];
  });
  const locate = () => agent.el(agent.findLoc('role=btn name="Купить"'));
  assert.equal(locate(), first);
  assert.equal(locate().id, 'first');
  hosts[0].isConnected = false;
  assert.equal(locate().id, 'second');
});

test('mutations inside an observed shadow root invalidate fingerprints and nested host discovery', () => {
  const observed = new Map();
  let shadow, nested;
  const agent = page(({ host, button, doc, context }) => {
    context.location = { href: 'https://example.test/' };
    context.performance = { now: () => 1 };
    context.MutationObserver = class {
      constructor(callback) { this.callback = callback; }
      observe(root) { observed.set(root, this.callback); }
    };
    shadow = host.shadowRoot;
    nested = { isConnected: true, ownerDocument: doc, nodeType: 1 };
    nested.shadowRoot = { host: nested, mode: 'open', querySelectorAll: q => q === '.nested' ? [button] : [] };
  });
  assert.match(agent.styles('css=.nested'), /no matching/);
  const before = agent.fp();
  shadow.querySelectorAll = q => q === '*' ? [nested] : [];
  observed.get(shadow)?.([{ type: 'childList', target: shadow, addedNodes: [nested], removedNodes: [] }]);
  assert.notEqual(agent.fp(), before);
  assert.match(agent.styles('css=.nested'), /button#buy/);
  assert.ok(observed.has(nested.shadowRoot));
});

test('late registration of a closed root discovers nested open roots exactly once', () => {
  let closed;
  const agent = page(({ host, doc, button, context }) => {
    context.location = { href: 'https://example.test/' };
    const inner = { ownerDocument: doc, isConnected: true };
    inner.shadowRoot = { host: inner, mode: 'open', querySelectorAll: q => q === '.late' ? [button] : [] };
    closed = { host, mode: 'closed', querySelectorAll: q => q === '*' ? [inner] : [] };
    host.shadowRoot = null;
  });
  assert.match(agent.styles('css=.late'), /no matching/);
  const before = agent.fp();
  assert.ok(agent.addShadowRoot(closed));
  assert.match(agent.styles('css=.late'), /button#buy/);
  const after = agent.fp();
  assert.notEqual(after, before);
  assert.ok(agent.addShadowRoot(closed));
  assert.equal(agent.fp(), after);
  assert.match(agent.styles('css=.late'), /button#buy/);
});

test('an attach finishing after disconnect releases the debugger before the next master attaches', async () => {
  const worker = bridge({ get: async id => ({ id }) });
  let started, finish;
  const attaching = new Promise(resolve => { started = resolve; });
  const slow = new Promise(resolve => { finish = resolve; });
  const calls = [];
  worker.chrome.debugger = {
    attach: async () => { calls.push('attach'); started(); await slow; },
    detach: async () => { calls.push('detach'); },
  };
  const attach = () => worker.handleCdp('Target.attachToTarget', { targetId: '7' });
  const old = attach();
  await attaching;
  await worker.handleMessage({ m: 'master_disconnected' });
  const current = attach();
  finish();
  await assert.rejects(old, /disconnected/);
  assert.match((await current).sessionId, /^tab:7:/);
  assert.deepEqual(calls, ['attach', 'detach', 'attach']);
});

test('failed close preserves tab ownership and attachment for retry', async () => {
  let attempts = 0;
  const worker = bridge({
    get: async id => ({ id }),
    remove: async () => { if (!attempts++) throw new Error('tab busy'); },
  }, { get: async () => ({ openedByUs: [7] }), set: async () => {} });
  worker.chrome.debugger = { attach: async () => {} };
  const attached = await worker.handleCdp('Target.attachToTarget', { targetId: '7' });
  const close = () => worker.handleCdp('Target.closeTarget', { targetId: '7' });
  await assert.rejects(close(), /tab busy/);
  assert.equal(worker.sent.length, 0);
  assert.ok((await worker.getOpenedSet()).has(7));
  const info = await worker.handleCdp('Target.getTargetInfo', { targetId: '7' });
  assert.equal(info.targetInfo.attached, true);
  assert.equal((await close()).success, true);
  assert.equal(worker.sent.length, 1);
  assert.equal(worker.sent[0].cdp_event.params.sessionId, attached.sessionId);
  assert.equal((await worker.getOpenedSet()).has(7), false);
  await assert.rejects(close(), /only the tabs it opened/);
  assert.equal(attempts, 2);
});

test('an old mouse batch cannot resume on a reattached tab with the same ID', async () => {
  const worker = bridge({ get: async id => ({ id }) });
  worker.chrome.scripting = { executeScript: async () => {} };
  let resume;
  const paused = new Promise(resolve => { resume = resolve; });
  const commands = [];
  worker.chrome.debugger = {
    attach: async () => {},
    detach: async () => {},
    sendCommand: async (_target, _method, event) => { commands.push(event.type); await paused; },
  };
  const attach = () => worker.handleCdp('Target.attachToTarget', { targetId: '7' });
  const first = await attach();
  const events = [{ type: 'mouseWheel' }, { type: 'mousePressed' }];
  const batch = worker.handleCdp('Cua.mouseBatch', { events }, first.sessionId);
  await worker.handleCdp('Target.detachFromTarget', first);
  const next = await attach();
  assert.notEqual(next.sessionId, first.sessionId);
  resume();
  await assert.rejects(batch, /tab was closed/);
  assert.deepEqual(commands, ['mouseWheel']);
});

test('reconnect waits for disconnect cleanup on the same tab only', async () => {
  const worker = bridge({ get: async id => ({ id }) });
  worker.chrome.scripting = { executeScript: async () => {} };
  let release;
  const detaching = new Promise(resolve => { release = resolve; });
  const calls = [];
  worker.chrome.debugger = {
    attach: async ({ tabId }) => { calls.push(tabId); },
    detach: () => detaching,
  };
  const attach = targetId => worker.handleCdp('Target.attachToTarget', { targetId });
  await attach(7);
  await worker.handleMessage({ m: 'master_disconnected' });
  const retry = attach(7);
  await attach(8);
  assert.deepEqual(calls, [7, 8]);
  release();
  await retry;
  assert.deepEqual(calls, [7, 8, 7]);
});

test('concurrent attachments share one session and release the tab queue after failure', async () => {
  const worker = bridge({ get: async id => ({ id }) });
  let calls = 0;
  worker.chrome.debugger = { attach: async () => {
    if (++calls === 1) throw new Error('attach failed');
  } };
  const attach = () => worker.handleCdp('Target.attachToTarget', { targetId: '7' });
  const [failed, a, b] = await Promise.allSettled([attach(), attach(), attach()]);
  assert.match(failed.reason.message, /attach failed/);
  assert.equal(a.value.sessionId, b.value.sessionId);
  assert.equal(calls, 2);
  assert.equal(vm.runInContext('tabOpChain.size', worker), 0);
});

test('a delayed popup handler does not override newer user tab selections', async () => {
  let activate, created, finish;
  const lookup = new Promise(resolve => { finish = resolve; });
  const updates = [];
  bridge({
    onActivated: { addListener: fn => { activate = fn; } },
    onCreated: { addListener: fn => { created = fn; } },
    get: () => lookup,
    update: async id => { updates.push(id); },
  }, { get: async () => ({ openedByUs: [1] }), set: async () => {} });
  const select = tabId => activate({ tabId, windowId: 5 });
  select(2);
  select(3);
  const popup = created({ id: 3, openerTabId: 1, active: true, windowId: 5 });
  select(4);
  select(5);
  finish({ id: 1, active: false });
  await popup;
  assert.deepEqual(updates, []);
  select(6);
  await created({ id: 6, openerTabId: 1, active: true, windowId: 5 });
  assert.deepEqual(updates, [5]);
});

test('popup removal during opener lookup cannot restore ownership or grouping', async () => {
  let created, remove, finish;
  const opener = new Promise(resolve => { finish = resolve; });
  const writes = [];
  const worker = bridge({
    onCreated: { addListener: fn => { created = fn; } },
    onRemoved: { addListener: fn => { remove = fn; } },
    get: id => id === 1 ? opener : Promise.resolve(null),
    group: async () => {},
  }, {
    get: async () => ({ openedByUs: [1] }),
    set: async state => writes.push(state),
  });
  worker.chrome.tabGroups = {};
  const popup = created({ id: 2, openerTabId: 1, windowId: 5 });
  await new Promise(resolve => setImmediate(resolve));
  remove(2);
  await new Promise(resolve => setImmediate(resolve));
  finish({ id: 1, active: false });
  await popup;
  assert.deepEqual([...await worker.getOpenedSet()], [1]);
  assert.equal(vm.runInContext('groupByTab.has(2)', worker), false);
  assert.deepEqual(writes, []);
});

test('startup tab query cannot overwrite activation events or revive closed windows', async () => {
  let load, activate, remove;
  const snapshot = new Promise(resolve => { load = resolve; });
  const worker = bridge({
    query: () => snapshot,
    onActivated: { addListener: fn => { activate = fn; } },
  }, {}, { onRemoved: { addListener: fn => { remove = fn; } } });
  activate({ tabId: 2, windowId: 1 });
  activate({ tabId: 3, windowId: 1 });
  remove(2);
  load([{ id: 1, windowId: 1 }, { id: 4, windowId: 2 }, { id: 5, windowId: 3 }]);
  await new Promise(resolve => setImmediate(resolve));
  const active = vm.runInContext('activeTabByWindow', worker);
  const previous = vm.runInContext('prevActiveTabByWindow', worker);
  assert.equal(active.get(1), 3);
  assert.equal(active.has(2), false);
  assert.equal(active.get(3), 5);
  assert.equal(previous.get(1), 2);
  remove(1);
  assert.equal(active.has(1), false);
  assert.equal(previous.has(1), false);
});

test('queued grouping does not republish a closed tab or an obsolete title', async () => {
  let remove;
  const persisted = [], queries = [];
  const worker = bridge({
    onRemoved: { addListener: fn => { remove = fn; } },
    get: async id => ({ id, windowId: 1, groupId: 2 }),
    group: async () => {},
  }, {
    get: async () => ({}),
    set: async ({ groupState }) => { if (groupState) persisted.push(new Map(groupState.byTab)); },
  });
  worker.chrome.tabGroups = { query: async () => { queries.push(vm.runInContext('groupByTab.get(2)', worker)); return [{ id: 2, title: 'current' }]; } };
  await worker.loadGroupState();
  const group = (id, title) => worker.groupAgentTab({ id, windowId: 1 }, title);
  const queued = [group(1, 'closed'), group(2, 'old'), group(2, 'current')];
  remove(1);
  await Promise.all(queued);
  assert.equal(persisted.at(-1).has(1), false);
  assert.equal(persisted.at(-1).get(2), 'current');
  assert.deepEqual(queries, ['current']);
});

test('group title limits count Unicode characters so distinct session suffixes survive', () => {
  const { normalizeGroupTitle } = bridge();
  const base = '🚀'.repeat(31) + '…';
  for (const suffix of [' (2)', ' (3)']) assert.equal(normalizeGroupTitle(base + suffix), base + suffix);
  assert.equal(normalizeGroupTitle('я'.repeat(34) + '🚀ab'), 'я'.repeat(34) + '🚀…');
  assert.equal(normalizeGroupTitle('x'.repeat(37)), 'x'.repeat(35) + '…');
});

test('visible-tab capture discards a switched tab even after it becomes active again', async () => {
  const listeners = new Set();
  const onActivated = { addListener: fn => listeners.add(fn), removeListener: fn => listeners.delete(fn) };
  const select = (windowId, tabId) => { for (const fn of listeners) fn({ windowId, tabId }); };
  let during = () => select(2, 8);
  const tab = { id: 7, active: true, windowId: 1 };
  const worker = bridge({
    onActivated, get: async () => ({ ...tab }),
    captureVisibleTab: async () => { during(); return 'data:image/png;base64,abc'; },
  }, {}, { get: async () => ({ state: 'normal' }) });
  const capture = () => worker.dispatch('capture', { h: 7 });
  const baseline = listeners.size;
  assert.equal((await capture()).png, 'abc');
  during = () => { select(1, 8); select(1, 7); };
  await assert.rejects(capture(), /BACKGROUND_TAB/);
  during = () => { tab.windowId = 3; };
  await assert.rejects(capture(), /BACKGROUND_TAB/);
  assert.equal(listeners.size, baseline);
});

// The page agent runs in its own realm. Compare only what survives the JSON transport.
const wire = x => JSON.parse(JSON.stringify(x));
function node(tag, label = '', attrs = {}, children = {}) {
  return {
    nodeType: 1, localName: tag, tagName: tag.toUpperCase(), isConnected: true,
    innerText: label, textContent: label, id: attrs.id, type: attrs.type,
    getAttribute: name => attrs[name] ?? null,
    hasAttribute: name => name in attrs,
    querySelector: q => children[q]?.[0] || null,
    querySelectorAll: q => children[q] || [],
    matches: q => q === '#' + attrs.id || q === tag || q === 'a[href]' && tag === 'a',
  };
}

test('parse projects shadow rows, resolves and filters unique links, and clips complete Unicode', () => {
  let closed;
  const agent = page(({ host, doc, context }) => {
    context.URL = URL;
    doc.baseURI = 'https://shop.test/products/';
    const a = node('a', '  Книга  🚀 ', { href: '../books', title: 'Sale' });
    const extra = node('a', 'Guide', { href: '/guide' });
    const input = Object.assign(node('input'), { value: 'выбор' });
    const row = node('article', 'я'.repeat(4095) + '🚀!', { 'data-mid': '1', 'data-id': '2' }, {
      'a[href]': [a], 'a': [a], '.choice': [input], 'time': [node('time', 'yesterday', { datetime: '2026-01-01' })],
      'img,video,audio,source': [node('img', '', { src: '1.png' })],
    });
    row.innerHTML = '<i>тест</i>';
    const sels = { '.row': [row], 'a[href],area[href]': [a, a] };
    host.shadowRoot.querySelectorAll = q => sels[q] || [];
    const hidden = { isConnected: true, ownerDocument: doc };
    closed = { host: hidden, mode: 'closed', querySelectorAll: q => q === 'a[href],area[href]' ? [extra] : [] };
  });
  agent.addShadowRoot(closed);
  const links = wire(agent.parse('links'));
  assert.deepEqual(links, [{ text: 'Книга 🚀', href: 'https://shop.test/books', title: 'Sale' }, { text: 'Guide', href: 'https://shop.test/guide' }]);
  assert.deepEqual(wire(agent.parse('links:КНИ')), links.slice(0, 1));
  assert.deepEqual(wire(agent.parse('links:/GUIDE')), links.slice(1));
  assert.deepEqual(wire(agent.parse('css=.row')), [{
    text: 'я'.repeat(4095), id: '1', href: links[0].href, src: 'https://shop.test/products/1.png', time: '2026-01-01',
  }]);
  assert.deepEqual(wire(agent.parse('.row | key=@data-id, name=a, url=a@href, val=.choice@value, html=@html, missing=.none')), [{
    key: '2', name: 'Книга 🚀', url: links[0].href, val: 'выбор', html: '<i>тест</i>', missing: '',
  }]);
  assert.throws(() => agent.parse('css=['), /Invalid CSS/);
  assert.throws(() => agent.parse('.row | bad'), /field=/);
});

test('parse expands HTML spans and ARIA grid spans and filters tables by selector or text', () => {
  const agent = page(({ doc }) => {
    const table = node('table', 'Team Scores', { id: 'team' });
    table.rows = [
      { cells: [node('th', 'Name'), node('th', 'Score', { colspan: '2' })] },
      { cells: [node('td', 'Анна', { rowspan: '2' }), node('td', '1'), node('td', '2')] },
      { cells: [node('td', '3', { colspan: '2' })] },
    ];
    const grid = node('div', 'Other', { role: 'grid' });
    grid.querySelectorAll = () => [
      [node('div', 'City', { role: 'columnheader' }), node('div', 'Count', { role: 'columnheader' })],
      [node('div', 'Томск', { 'aria-colspan': '2' })],
    ].map(cells => ({ querySelectorAll: () => cells }));
    doc.querySelectorAll = q => q.startsWith('table,') ? [table, grid] : [];
  });
  const result = wire(agent.parse('tables'));
  assert.deepEqual(result, [
    { headers: ['Name', 'Score', 'Score'], rows: [['Анна', '1', '2'], ['Анна', '3', '3']] },
    { headers: ['City', 'Count'], rows: [['Томск', 'Томск']] },
  ]);
  assert.deepEqual(wire(agent.parse('tables:#team')), result.slice(0, 1));
  assert.deepEqual(wire(agent.parse('tables:OTHER')), result.slice(1));
});

test('parse auto collects metadata, inline JSON, microdata and media without executing scripts', () => {
  const agent = page(({ doc, context }) => {
    context.URL = URL;
    doc.URL = doc.baseURI = 'https://shop.test/';
    doc.title = 'Каталог';
    const item = node('section', '', { itemtype: 'Product' });
    const prop = node('span', 'Книга', { itemprop: 'name' });
    prop.parentElement = { closest: () => item };
    item.querySelectorAll = () => [prop];
    const data = {
      'meta,link[rel~="canonical"]': [
        node('link', '', { href: '/home' }), node('meta', '', { property: 'og:title', content: 'OG' }),
        node('meta', '', { name: 'description', content: 'Описание' }), node('meta', '', { name: 'twitter:card', content: 'summary' }),
      ],
      'script[type],script#__NEXT_DATA__': [
        node('script', '{"name":"🚀"}', { type: 'application/ld+json' }),
        node('script', '{"props":1}', { id: '__NEXT_DATA__' }),
        node('script', '[1,2]', { type: 'application/json' }),
        node('script', 'throw Error()', { type: 'application/json' }),
      ],
      '[itemscope]': [item],
      'img,video,audio': [Object.assign(node('img', '', { src: 'book.jpg', alt: 'Книга' }), { naturalWidth: 42, naturalHeight: 40 })],
    };
    doc.querySelectorAll = q => data[q] || [];
  });
  const meta = wire(agent.parse('meta'));
  assert.deepEqual(meta, {
    url: 'https://shop.test/', title: 'Каталог', meta: { canonical: 'https://shop.test/home', description: 'Описание', 'og:title': 'OG', 'twitter:card': 'summary' },
    json_ld: [{ name: '🚀' }], json: [{ props: 1 }, [1, 2]], microdata: [{ type: 'Product', properties: { name: 'Книга' } }],
  });
  assert.deepEqual(wire(agent.parse('json')), meta);
  for (const q of [undefined, '', 'auto']) assert.deepEqual(wire(agent.parse(q)), { ...meta, items: [], tables: [], links: [] });
  assert.deepEqual(wire(agent.parse('media:КНИ')), [{ src: 'https://shop.test/book.jpg', alt: 'Книга', tag: 'img', width: 42, height: 40 }]);
  assert.deepEqual(wire(agent.parse('media:video')), []);
});

test('parse reads before scrolling, selects the feed, and preserves hidden identities across unmounts', () => {
  let feed;
  const agent = page(({ doc, context }) => {
    context.getComputedStyle = () => ({ overflowY: 'auto' });
    feed = Object.assign(node('div'), { clientHeight: 100, scrollHeight: 180, ownerDocument: doc });
    let offset = 0;
    Object.defineProperty(feed, 'scrollTop', { get: () => offset, set: v => { offset = Math.max(0, Math.min(80, v)); } });
    doc.querySelectorAll = q => q.startsWith('article,') || q === '.msg' ? (offset ? [2, 3] : [1, 2]).map(id =>
      Object.assign(node('article', 'ок', { 'data-mid': String(id) }), { parentElement: feed, ownerDocument: doc })) : [];
  });
  const query = '.msg | body=@text';
  const first = agent.parse(query, true);
  assert.equal(feed.scrollTop, 0);
  assert.equal(agent.el(first.scroller), feed);
  assert.deepEqual(wire(agent.parse('items')), [{ id: '1', text: 'ок' }, { id: '2', text: 'ок' }]);
  assert.equal(agent.parseScroll(first.scroller, null, null, false), true);
  const second = agent.parse(query, true);
  assert.deepEqual(wire(second.data), wire(first.data));
  assert.equal(new Set([...first.keys, ...second.keys]).size, 3);
  assert.equal(agent.parseScroll(second.scroller, null, null, false), false);
  assert.equal(agent.parseScroll(second.scroller, null, null, true), true);
  assert.equal(feed.scrollTop, 0);
});

test('MV3 parse uses isolated frame scripts and passes selector text as an argument', async () => {
  const worker = bridge();
  const calls = [];
  worker.window = { __cua: page() };
  worker.chrome.scripting = { executeScript: async opts => {
    calls.push(opts);
    return opts.func ? [{ frameId: 0, result: await opts.func(...opts.args) }] : [];
  } };
  const views = await worker.dispatch('parse', { h: 5, query: 'css=button' });
  assert.equal(views[0].result.data[0].text, 'Купить');
  assert.equal(calls.length, 2);
  assert.ok(calls.every(c => c.world === 'ISOLATED' && c.target.allFrames && c.target.tabId === 5));
  assert.deepEqual(wire(calls[1].args), ['parse', ['css=button', true]]);

  worker.chrome.scripting = { executeScript: async opts => opts.func ? [
    { frameId: 9, result: { __cua_err: 'sandboxed child frame' } },
    { frameId: 4, result: { data: [{ text: 'child' }], keys: ['id:2'], score: 1, scroller: null } },
    { frameId: 0, result: { data: [{ text: 'main' }], keys: ['id:1'], score: 2, scroller: 'e1' } },
  ] : [] };
  const ordered = await worker.dispatch('parse', { h: 5, query: 'items' });
  assert.deepEqual(wire(ordered.map(f => f.frameId)), [0, 4]);

  worker.chrome.scripting = { executeScript: async opts => opts.func ? [
    { frameId: 3, result: null },
    { frameId: 0, result: { __cua_err: 'Invalid CSS selector: [' } },
  ] : [] };
  await assert.rejects(worker.dispatch('parse', { h: 5, query: 'css=[' }), /Invalid CSS selector/);
});

test('parse includes same-origin frames and shadow roots under those frames', () => {
  const agent = page(({ doc, context }) => {
    context.URL = URL;
    const frame = Object.assign(node('iframe'), {
      clientLeft: 0, clientTop: 0, getBoundingClientRect: () => ({ left: 0, top: 0 }),
    });
    const child = frame.contentDocument = { baseURI: 'https://shop.test/child/', documentElement: {}, defaultView: { frameElement: frame } };
    const host = { ownerDocument: child, isConnected: true };
    const link = Object.assign(node('a', 'Далее', { href: 'next' }), { ownerDocument: child });
    host.shadowRoot = { host, querySelectorAll: q => q === 'a[href],area[href]' ? [link] : [] };
    child.querySelectorAll = q => q === '*' ? [host] : [];
    doc.querySelectorAll = q => q === '*' || q === 'iframe, frame' ? [frame] : [];
  });
  for (let i = 0; i < 2; i++) {
    assert.deepEqual(wire(agent.parse('links')), [{ text: 'Далее', href: 'https://shop.test/child/next' }]);
  }
});

// `sees` also proves that notext is the exact complement of text (the title aside).
const sees = (agent, v) => {
  const text = agent.check({ k: 'text', v });
  assert.equal(agent.check({ k: 'notext', v }), !text, `notext must be the complement for ${v}`);
  return text;
};
const boxed = (el, style = {}) => Object.assign(el, {
  style, childNodes: [], getBoundingClientRect: () => ({ left: 0, top: 0, width: style.width ?? 80, height: 24 }),
});
const words = nodeValue => ({ nodeType: 3, nodeValue });
function form(controls, setup) {
  return page(env => {
    env.context.getComputedStyle = el => ({ display: 'block', visibility: 'visible', opacity: '1', ...el.style });
    env.doc.title = 'Почта';
    env.doc.body.innerText = 'Входящие';
    env.doc.querySelectorAll = q => q === '*' ? [env.host] : q.includes('textarea') ? controls : [];
    if (setup) setup(env);
  });
}

test('text conditions see what controls show: placeholder, aria-label, title, live value and selected option', () => {
  const draft = boxed(Object.assign(node('textarea'), { value: 'Черновик' }));
  const city = Object.assign(boxed(node('select')), { value: 'msk', selectedOptions: [node('option', 'Москва')] });
  const agent = form([
    boxed(node('input', '', { placeholder: 'Поиск по письмам', type: 'text' })),
    boxed(node('div', '', { 'aria-label': 'Текст письма' })),
    boxed(node('button', '', { title: 'Отправить позже' })),
    boxed(Object.assign(node('input', '', { type: 'submit' }), { value: 'Войти' })),
    draft, city,
  ]);
  assert.ok(agent.check({ k: 'text', v: 'почта' }));
  assert.ok(agent.check({ k: 'notext', v: 'почта' }), 'words only in the title are not on the page');
  for (const v of ['Входящие', 'поиск по письмам', 'Текст письма', 'отправить позже', 'Войти', 'Черновик', 'москва']) assert.ok(sees(agent, v), v);
  assert.ok(!sees(agent, 'msk'), 'the value attribute of an option is not shown');
  assert.ok(!sees(agent, 'Готово'));
  draft.value = 'Готово';
  assert.ok(sees(agent, 'Готово'));
  assert.ok(!sees(agent, 'Черновик'));
  assert.equal(agent.text(), 'Входящие', 'control strings stay out of the page text');
});

test('text conditions ignore the title of a frame, which nobody sees', () => {
  assert.ok(form([]).check({ k: 'text', v: 'Почта' }));
  assert.ok(!sees(form([], ({ context }) => { context.window.top = {}; }), 'Почта'));
});

test('text conditions never read passwords, hidden inputs or controls nobody can see', () => {
  const input = (type, value, style) => boxed(Object.assign(node('input', '', { type }), { value }), style);
  const agent = form([
    boxed(Object.assign(node('input', '', { type: 'password', placeholder: 'Ваш пароль' }), { value: 'hunter2' })), input('PASSWORD', 'swordfish'),
    input('checkbox', 'on-value'), input('range', '73'), input('file', 'C:\\fakepath\\a.txt'),
    input('hidden', 'csrf', { width: 0 }), input('text', 'collapsed', { width: 0 }),
    input('text', 'invisible', { visibility: 'hidden' }), input('text', 'transparent', { opacity: '0' }),
    boxed(Object.assign(node('button', '', { 'aria-label': 'Подсветка агента' }), { hasAttribute: a => a === 'data-cua-overlay' })),
  ]);
  assert.ok(sees(agent, 'Ваш пароль'), 'the hint of a password field is on screen');
  for (const v of ['hunter2', 'swordfish', 'on-value', '73', 'fakepath', 'csrf', 'collapsed', 'invisible', 'transparent', 'Подсветка']) assert.ok(!sees(agent, v), v);
});

test('text conditions match across line breaks, no-break spaces and regex characters', () => {
  const agent = form([boxed(node('button', '', { 'aria-label': 'Add\n  to cart (2)' }))], ({ doc }) => { doc.body.innerText = 'Итого:\u00a01\u00a0290\u00a0₽\nОплатить\n\nзаказ'; });
  for (const v of ['итого: 1 290 ₽', 'Оплатить заказ', ' заказ ', 'add to cart (2)']) assert.ok(sees(agent, v), v);
  for (const v of ['1290', 'Оплатитьзаказ', 'add to cart .2.', 'заказ Итого']) assert.ok(!sees(agent, v), v);
});

test('shadow text leaves out styles, scripts, hidden children and hidden hosts', () => {
  let host;
  const kid = (tag, label, style) => boxed(node(tag, label), style);
  const labels = [{ textContent: 'Total 42', childNodes: [words('Total 42')] }, { textContent: 'unseen', childNodes: [words('unseen')], checkVisibility: () => false }];
  const agent = form([], env => {
    host = env.host;
    host.shadowRoot.childNodes = [
      kid('style', '.price{color:red}', { display: 'none' }), kid('script', 'track()'), kid('noscript', 'Enable JS'), kid('template', 'draft'),
      Object.assign(kid('style', '.icon{}'), { tagName: 'style' }), Object.assign(kid('svg', 'glyph'), { tagName: 'svg' }), { nodeType: 8, nodeValue: 'comment' },
      Object.assign(kid('svg'), { innerText: undefined, querySelectorAll: () => labels, childNodes: labels }),
      Object.assign(kid('div', 'cursor'), { hasAttribute: a => a === 'data-cua-overlay' }),
      kid('div', 'secret', { display: 'none' }),
      kid('h2', 'Заказ'), words('\n  Hel'), kid('b', 'lo', { display: 'inline' }), words(' world '), kid('div', 'Оплачен'),
    ];
  });
  assert.equal(agent.text(), 'Входящие\nTotal 42\nЗаказ\nHello world \nОплачен');
  for (const v of ['total 42', 'hello world', 'заказ', 'Заказ Hello']) assert.ok(sees(agent, v), v);
  for (const v of ['color:red', 'track()', 'Enable JS', 'draft', '.icon', 'glyph', 'comment', 'cursor', 'secret', 'unseen']) assert.ok(!sees(agent, v), v);

  host.checkVisibility = () => false;
  assert.ok(!sees(agent, 'Оплачен'), 'the host is not rendered');
  host.style = { display: 'contents' };
  assert.ok(sees(agent, 'Оплачен'), 'display:contents has no box but shows its children');
  host.parentElement = { checkVisibility: () => false };
  assert.ok(!sees(agent, 'Оплачен'), 'an ancestor of the display:contents host is not rendered');
});

test('nothing inside a transparent or hidden container is on the page', () => {
  let box, frame, host;
  const agent = form([], ({ doc, host: h }) => {
    host = h;
    box = boxed(node('div'));
    const button = Object.assign(boxed(node('button', '', { 'aria-label': 'Удалить всё' })), { parentElement: box, checkVisibility: () => true });
    frame = Object.assign(boxed(node('iframe')), { clientLeft: 0, clientTop: 0, checkVisibility: () => true });
    const field = boxed(node('input', '', { placeholder: 'Поле рамки' }));
    frame.contentDocument = {
      documentElement: {}, body: { innerText: 'В рамке' }, defaultView: { frameElement: frame }, querySelectorAll: q => q.includes('textarea') ? [field] : [],
    };
    field.ownerDocument = frame.contentDocument;
    host.shadowRoot.childNodes = [boxed(node('p', 'В тени'))];
    host.shadowRoot.querySelectorAll = q => q.includes('textarea') ? [Object.assign(boxed(node('input', '', { placeholder: 'Поле тени' })), { getRootNode: () => host.shadowRoot })] : [];
    host.getRootNode = () => ({ host: outer });
    const outer = boxed(node('div'));
    host.outer = outer;
    doc.querySelectorAll = q => q === '*' ? [host, frame] : q === 'iframe, frame' ? [frame] : q.includes('textarea') ? [button] : [];
  });
  const all = { box: ['Удалить всё'], frame: ['В рамке', 'Поле рамки'], shadow: ['В тени', 'Поле тени'] };
  const shown = () => Object.entries(all).filter(([, words]) => { const s = words.map(w => sees(agent, w)); assert.equal(new Set(s).size, 1); return s[0]; }).map(([k]) => k);
  assert.deepEqual(shown(), ['box', 'frame', 'shadow']);
  box.style = { opacity: '0' };
  assert.deepEqual(shown(), ['frame', 'shadow'], 'opacity of an ancestor');
  box.style = { opacity: '0', display: 'contents' };
  assert.deepEqual(shown(), ['box', 'frame', 'shadow'], 'opacity needs a box');
  for (const style of [{ opacity: '0' }, { visibility: 'hidden' }, { display: 'none' }]) {
    frame.style = style;
    assert.deepEqual(shown(), ['box', 'shadow'], JSON.stringify(style));
  }
  frame.style = {};
  host.outer.style = { opacity: '0' };
  assert.deepEqual(shown(), ['box', 'frame'], 'a host inside another shadow tree');
  host.outer.style = { visibility: 'hidden' };
  assert.deepEqual(shown(), ['box', 'frame', 'shadow'], 'visibility is inherited, so the field itself tells');
});

test('an open popover is seen through the opacity of its ancestors, a faded page is not', () => {
  let doc, popover;
  const agent = form([], ({ doc: d, host }) => {
    doc = d;
    const faded = boxed(node('div'), { opacity: '0' });
    popover = Object.assign(boxed(node('div')), { parentElement: faded });
    popover.matches = q => popover.open && q.includes(':popover-open');
    const field = Object.assign(boxed(node('input', '', { placeholder: 'Поле меню' })), { parentElement: popover });
    host.shadowRoot.childNodes = [];
    doc.querySelectorAll = q => q.includes('textarea') ? [field] : [];
  });
  assert.ok(!sees(agent, 'Поле меню'));
  popover.open = true;
  assert.ok(sees(agent, 'Поле меню') && sees(agent, 'Входящие'));
  doc.body.style = { opacity: '0' };
  assert.ok(!sees(agent, 'Входящие'));
});

test('page text that opacity hides is not on the page, however it is split', () => {
  const kid = (label, style, kids) => Object.assign(boxed(node('div', label), style), kids && { childNodes: kids });
  let toast, price;
  const agent = form([], ({ doc }) => {
    toast = kid('Сохранено', {}, [words('Сохра'), kid('нено')]);
    price = kid('Итого 5', {}, [words('Ито'), kid('невидимо', { display: 'none' }), kid('го'), words(' 5')]);
    const city = boxed(node('select'));
    const option = Object.assign(boxed(node('option', 'Straße')), { tagName: 'OPTION', closest: () => city, checkVisibility: () => false });
    doc.body = Object.assign(boxed(node('body', 'Сохранено\nИтого 5\nSTRASSE')), { childNodes: [toast, price, option] });
    for (const el of [toast, price]) el.parentElement = doc.body;
    for (const el of toast.childNodes) if (el.nodeType !== 3) el.parentElement = toast;
    doc.querySelectorAll = () => [];
  });
  for (const v of ['Сохранено', 'итого 5', 'strasse']) assert.ok(sees(agent, v), v);
  toast.style = { opacity: '0' };
  assert.ok(!sees(agent, 'Сохранено') && sees(agent, 'Итого 5'));
  toast.style = {};
  toast.parentElement = boxed(node('div'), { opacity: '0' });
  assert.ok(!sees(agent, 'Сохранено'));
  toast.matches = q => q.includes(':popover-open');
  assert.ok(sees(agent, 'Сохранено'), 'an open popover is above the page');
  price.childNodes[2].style = { opacity: '0' };
  assert.ok(!sees(agent, 'Итого 5'), 'a part of the match is hidden');
});

test('focus and typing reach a field in a frame of the same origin', () => {
  let field, frame, wrap, doc;
  const agent = form([], ({ doc: d, context }) => {
    doc = d;
    context.innerHeight = 600;
    frame = boxed(node('iframe'));
    const child = frame.contentDocument = { documentElement: {}, defaultView: { frameElement: frame }, querySelectorAll: () => [] };
    field = Object.assign(boxed(node('input', '', { type: 'text', name: 'login' })), {
      ownerDocument: child, isConnected: true, focus: () => { doc.activeElement = frame; child.activeElement = field; }, contains: el => el === field,
    });
    child.body = Object.assign(boxed(node('body')), { ownerDocument: child });
    child.activeElement = child.body;
    wrap = Object.assign(boxed(node('div')), { ownerDocument: child, isConnected: true, focus() {}, contains: el => el === wrap });
    Object.assign(frame, { ownerDocument: doc, isConnected: true, focus: () => { doc.activeElement = frame; }, contains: el => el === frame });
    child.querySelector = q => ({ '.field': field, '.wrap': wrap })[q];
    doc.querySelector = q => q === '.frame' ? frame : null;
    doc.querySelectorAll = q => q === '*' || q === 'iframe, frame' ? [frame] : [];
  });
  const key = css => agent.findLoc(`css=${css} role=x`);
  assert.equal(agent.focus(key('.wrap')), 'not focusable');
  assert.equal(agent.focus(key('.field')), 'ok');
  assert.equal(agent.deepActive(), field);
  assert.equal(agent.focus(key('.wrap')), 'not focusable', 'the field beside it has the focus');
  assert.equal(agent.focus(key('.frame')), 'ok');
});

test('shadow text reads display:contents children one by one', () => {
  const kid = (tag, label, style, kids) => Object.assign(boxed(node(tag, label), style), kids && { childNodes: kids });
  const agent = form([], ({ host }) => {
    host.shadowRoot.childNodes = [
      kid('div', '.leak{} track() Итого 5 скрыто', { display: 'contents' }, [
        kid('style', '.leak{}', { display: 'none' }), kid('script', 'track()'), words('Итого '), kid('b', '5', { display: 'inline' }), kid('i', 'скрыто', { display: 'none' }),
      ]),
      kid('div', 'чужой', { display: 'contents', visibility: 'hidden' }, [words('невидимо'), kid('p', 'открыто')]),
      kid('div', 'прозрачно', { opacity: '0' }),
      Object.assign(kid('x-tip', 'по слоту', { display: 'contents' }, [words('без слота')]), { shadowRoot: {} }),
      Object.assign(kid('slot', 'запасной', { display: 'contents' }, [words('запасной')]), { assignedNodes: () => [{}] }),
      Object.assign(kid('slot', 'пусто', { display: 'contents' }, [words('пусто')]), { assignedNodes: () => [] }),
    ];
  });
  assert.equal(agent.text(), 'Входящие\nИтого 5\nоткрыто\nпо слоту\nпусто');
});

test('text conditions read closed shadow roots once they are registered', () => {
  let closed;
  const agent = form([], ({ doc }) => {
    const host = { isConnected: true, ownerDocument: doc };
    const field = boxed(node('input', '', { placeholder: 'Код из SMS' }));
    const childNodes = [boxed(node('style', '.a{}')), boxed(node('p', 'Подтвердите вход'))];
    closed = { host, mode: 'closed', childNodes, querySelectorAll: q => q.includes('textarea') ? [field] : [] };
  });
  assert.ok(!sees(agent, 'Подтвердите вход'));
  assert.ok(agent.addShadowRoot(closed));
  for (const v of ['Подтвердите вход', 'Код из SMS']) assert.ok(sees(agent, v), v);
  assert.ok(!sees(agent, '.a{}'));
});

test('text of a frame that is not rendered is left out', () => {
  let shown = true;
  const agent = form([], ({ doc }) => {
    const frame = Object.assign(boxed(node('iframe')), { clientLeft: 0, clientTop: 0, checkVisibility: () => shown });
    frame.contentDocument = { documentElement: {}, body: { innerText: 'В рамке' }, defaultView: { frameElement: frame }, querySelectorAll: () => [] };
    doc.querySelectorAll = q => q === '*' || q === 'iframe, frame' ? [frame] : [];
  });
  assert.ok(sees(agent, 'В рамке'));
  shown = false;
  assert.ok(!sees(agent, 'В рамке'));
});

test('exported storage carries the scroll position beside the viewport', () => {
  const agent = page(({ context }) => {
    const store = { length: 1, key: () => 'k', getItem: () => 'v' };
    Object.assign(context, {
      location: { origin: 'https://shop.test', href: 'https://shop.test/a' }, navigator: { userAgent: 'UA' },
      innerWidth: 1280, innerHeight: 720.4, localStorage: store, sessionStorage: { length: 0 },
    });
    Object.assign(context.window, { scrollX: 0, scrollY: 1450.5 });
  });
  assert.deepEqual(wire(agent.exportStorage()), {
    origin: 'https://shop.test', url: 'https://shop.test/a', ua: 'UA', vw: 1280, vh: 720, sx: 0, sy: 1450.5, dpr: 2, local: [['k', 'v']], session: [],
  });
});

test('closeTarget and dispatch close await groupChain and ungroup before remove', async () => {
  const ops = [];
  let releaseQuery;
  const queryGate = new Promise(resolve => { releaseQuery = resolve; });
  const worker = bridge({
    get: async id => ({ id, windowId: 1, groupId: -1 }),
    group: async ({ tabIds }) => { ops.push(['group', ...tabIds]); return 50; },
    ungroup: async id => { ops.push(['ungroup', id]); },
    remove: async id => { ops.push(['remove', id]); },
  }, { get: async () => ({ openedByUs: [7, 8] }), set: async () => {} });
  worker.chrome.tabGroups = {
    query: async () => { await queryGate; return [{ id: 50 }]; },
    move: async () => {},
    update: async () => {},
  };
  const grouping = worker.groupAgentTab({ id: 7, windowId: 1 }, 'dns product');
  const closing = worker.handleCdp('Target.closeTarget', { targetId: '7' });
  releaseQuery();
  await Promise.all([grouping, closing]);
  // Queued grouping saw groupByTab deleted and aborted; close still ungrouped before remove.
  assert.deepEqual(ops, [['ungroup', 7], ['remove', 7]]);

  ops.length = 0;
  await worker.dispatch('close', { h: '8' });
  assert.deepEqual(ops, [['ungroup', 8], ['remove', 8]]);
});

test('fallback windows.create skips tab grouping when no normal window exists', async () => {
  let grouped = 0;
  const worker = bridge({
    get: async id => ({ id, windowId: 9, status: 'complete', url: 'https://example.test/' }),
    group: async () => { grouped++; return 1; },
  }, { get: async () => ({ openedByUs: [] }), set: async () => {} }, {
    getAll: async () => [],
    create: async ({ url }) => ({ id: 9, tabs: [{ id: 11, windowId: 9, url }] }),
  });
  worker.chrome.tabGroups = { query: async () => [], move: async () => {}, update: async () => {} };
  const created = await worker.handleCdp('Target.createTarget', {
    url: 'https://example.test/',
    background: true,
    cuaGroup: 'dns product',
  });
  assert.equal(created.targetId, '11');
  assert.equal(grouped, 0);

  worker.chrome.windows.create = async ({ url }) => ({ id: 10, tabs: [{ id: 12, windowId: 10, url }] });
  const opened = await worker.dispatch('open_url', { url: 'https://example.test/', group: 'dns product' });
  assert.equal(opened.handle, '12');
  assert.equal(grouped, 0);
});

test('Cua.closeGroup closes untracked agent popups, ungroups active agent tab, and ignores user tabs', async () => {
  const ungrouped = [], removed = [];
  const tabsById = new Map([
    [10, { id: 10, windowId: 1, active: false, groupId: 70 }],
    [11, { id: 11, windowId: 1, active: true, groupId: 70 }],
    [99, { id: 99, windowId: 1, active: false, groupId: 70 }],
  ]);
  const worker = bridge({
    get: async id => {
      if (!tabsById.has(id)) throw new Error('No tab');
      return tabsById.get(id);
    },
    query: async q => q && q.groupId === 70 ? Array.from(tabsById.values()) : [],
    ungroup: async id => { ungrouped.push(id); },
    remove: async id => { removed.push(id); tabsById.delete(id); },
  }, { get: async () => ({ openedByUs: [10, 11] }), set: async () => {} }, {
    get: async id => ({ id, state: 'normal', type: 'normal' }),
  });
  worker.chrome.tabGroups = { query: async () => [{ id: 70, title: 'Claude refund' }] };
  const res = await worker.handleCdp('Cua.closeGroup', { group: 'Claude refund' });
  assert.equal(res.closed, 1);
  assert.deepEqual(ungrouped.sort((a, b) => a - b), [10, 11]);
  assert.deepEqual(removed, [10]);
  assert.ok(tabsById.has(11), 'active agent tab must stay open (only ungrouped)');
  assert.ok(tabsById.has(99), 'user tab must never be touched');
  assert.deepEqual([...await worker.getOpenedSet()], [11]);
});

test('master restart and disconnect alarm clean up orphaned agent tabs without touching new master tabs', async () => {
  const ungrouped = [], removed = [], alarmsCreated = [];
  let alarmListener = null;
  const sessionStore = { openedByUs: [20, 21], lastMasterId: 'master-old' };
  const tabsById = new Map([
    [20, { id: 20, windowId: 1, active: false }],
    [21, { id: 21, windowId: 1, active: false }],
    [22, { id: 22, windowId: 1, active: false }],
  ]);
  const worker = bridge({
    get: async id => {
      if (!tabsById.has(id)) throw new Error('No tab');
      return tabsById.get(id);
    },
    ungroup: async id => { ungrouped.push(id); },
    remove: async id => { removed.push(id); tabsById.delete(id); },
  }, {
    get: async key => typeof key === 'string' ? { [key]: sessionStore[key] } : { ...sessionStore },
    set: async obj => { Object.assign(sessionStore, obj); },
  }, {
    get: async id => ({ id, state: 'normal', type: 'normal' }),
  }, undefined, {
    create: (name, opts) => { alarmsCreated.push({ name, opts }); },
    clear: async () => true,
    onAlarm: { addListener: fn => { alarmListener = fn; } },
  });
  // Same master reconnects (SW wake-up): must preserve tabs.
  await worker.handleMessage({ m: 'master_hello', masterId: 'master-old' });
  assert.deepEqual(removed, []);

  // Different master connects: cleans up old tabs while keeping any tab opened by the new master.
  const helloDone = worker.handleMessage({ m: 'master_hello', masterId: 'master-new' });
  await worker.markOpened(22);
  await helloDone;
  assert.deepEqual(removed.sort((a, b) => a - b), [20, 21]);
  assert.deepEqual(ungrouped.sort((a, b) => a - b), [20, 21]);
  assert.ok(tabsById.has(22), 'new master tab must survive orphan cleanup');

  // Master disconnects and real orphan alarm listener fires before any reconnect: cleans up tab 22.
  await worker.handleMessage({ m: 'master_disconnected' });
  assert.ok(alarmsCreated.some(a => a.name === 'cua-orphan-cleanup'));
  assert.equal(typeof alarmListener, 'function');
  alarmListener({ name: 'cua-orphan-cleanup' });
  await new Promise(resolve => setImmediate(resolve));
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(removed.sort((a, b) => a - b), [20, 21, 22]);
});

test('groupAgentTab merges duplicate open groups with the same title', async () => {
  const moves = [];
  const worker = bridge({
    get: async id => ({ id, windowId: 1, groupId: -1 }),
    query: async q => q && q.groupId === 102 ? [{ id: 31 }, { id: 99 }] : [],
    group: async opts => { moves.push(opts); return opts.groupId; },
  }, { get: async () => ({ openedByUs: [30, 31] }), set: async () => {} }, {
    get: async id => ({ id, type: 'normal' }),
  });
  worker.chrome.tabGroups = {
    query: async () => [{ id: 101, title: 'Antigravity · ippure.com' }, { id: 102, title: 'Antigravity · ippure.com' }],
    move: async () => {},
    update: async () => {},
  };
  await worker.groupAgentTab({ id: 30, windowId: 1 }, 'Antigravity · ippure.com');
  assert.deepEqual(wire(moves), [
    { groupId: 101, tabIds: [30] },
    { groupId: 101, tabIds: [31] },
  ]);
});

test('noopener target=_blank popups in agent groups are claimed and closed on Cua.closeGroup while user new tabs are ignored', async () => {
  let onCreated, onActivated;
  const ungrouped = [], removed = [], activated = [];
  const tabsById = new Map([
    [1, { id: 1, windowId: 5, active: false, groupId: 88, url: 'https://claude.ai/' }],
    [2, { id: 2, windowId: 5, active: true, groupId: 88, pendingUrl: 'https://accounts.google.com/o/oauth2' }],
    [3, { id: 3, windowId: 5, active: false, groupId: 88, url: 'https://accounts.google.com/next' }],
    [4, { id: 4, windowId: 5, active: true, groupId: 88, pendingUrl: 'chrome://newtab/' }],
    [5, { id: 5, windowId: 5, active: false, groupId: 99, pendingUrl: 'https://user-group.example/' }],
    [6, { id: 6, windowId: 5, active: false, groupId: 88, url: '' }],
  ]);
  const sessionStore = { openedByUs: [1], groupState: { byTab: [[1, 'Claude refund']], attached: [], groupIds: [88], last: 'Claude refund' } };
  const updatedListeners = new Set();
  const worker = bridge({
    onCreated: { addListener: fn => { onCreated = fn; } },
    onUpdated: { addListener: fn => updatedListeners.add(fn), removeListener: fn => updatedListeners.delete(fn) },
    onActivated: { addListener: fn => { onActivated = fn; } },
    get: async id => {
      if (!tabsById.has(id)) throw new Error('No tab');
      return tabsById.get(id);
    },
    query: async q => q && q.groupId != null ? Array.from(tabsById.values()).filter(t => t.groupId === q.groupId) : [],
    update: async (id, opts) => {
      activated.push(id);
      if (opts.active && tabsById.has(2)) tabsById.get(2).active = false;
    },
    ungroup: async id => { ungrouped.push(id); },
    remove: async id => { removed.push(id); tabsById.delete(id); },
  }, {
    get: async key => typeof key === 'string' ? { [key]: sessionStore[key] } : { ...sessionStore },
    set: async obj => { Object.assign(sessionStore, obj); },
  }, {
    get: async id => ({ id, state: 'normal', type: 'normal' }),
  });
  worker.chrome.tabGroups = {
    get: async id => id === 88 ? { id: 88, title: 'Claude refund' } : { id, title: 'User group' },
    query: async () => [{ id: 88, title: 'Claude refund' }, { id: 99, title: 'User group' }],
  };
  // User was viewing tab 50 before popup 2 appeared.
  onActivated({ tabId: 50, windowId: 5 });
  onActivated({ tabId: 2, windowId: 5 });
  // Popup 2 has no openerTabId (implicit rel=noopener) and arrives already in agent group 88.
  await onCreated({ id: 2, windowId: 5, active: true, groupId: 88, pendingUrl: 'https://accounts.google.com/o/oauth2' });
  // Popup 3 arrives ungrouped first; Chrome assigns groupId 88 before/during onUpdated.
  const tab3 = tabsById.get(3);
  tab3.groupId = -1;
  await onCreated({ id: 3, windowId: 5, active: false, groupId: -1, pendingUrl: 'https://accounts.google.com/next' });
  assert.equal(updatedListeners.size, 1);
  tab3.groupId = 88;
  for (const fn of [...updatedListeners]) fn(3, { groupId: 88 }, tab3);
  assert.equal(updatedListeners.size, 0, 'temporary onUpdated watcher must detach once queue empties');
  await new Promise(resolve => setImmediate(resolve));
  await new Promise(resolve => setImmediate(resolve));
  // User manually opening chrome://newtab/ in agent group 88 must NOT be claimed.
  await onCreated({ id: 4, windowId: 5, active: true, groupId: 88, pendingUrl: 'chrome://newtab/' });
  // Tab 6 mimics Chrome 159 setting openerTabId to an unrelated active user tab (50) while placing the popup in agent group 88.
  await onCreated({ id: 6, openerTabId: 50, windowId: 5, active: false, groupId: 88, url: '' });
  // Tab in a non-agent group 99 must NOT be claimed.
  await onCreated({ id: 5, windowId: 5, active: false, groupId: 99, pendingUrl: 'https://user-group.example/' });

  assert.deepEqual(activated, [50], 'focus must return to user tab when noopener popup steals it');
  const opened = await worker.getOpenedSet();
  assert.deepEqual([...opened].sort((a, b) => a - b), [1, 2, 3, 6]);

  const closed = await worker.handleCdp('Cua.closeGroup', { group: 'Claude refund' });
  assert.equal(closed.closed, 4);
  assert.deepEqual(removed.sort((a, b) => a - b), [1, 2, 3, 6]);
  assert.deepEqual(ungrouped.sort((a, b) => a - b), [1, 2, 3, 6]);
  assert.ok(tabsById.has(4), 'user new tab in group must remain untouched');
  assert.ok(tabsById.has(5), 'user group tab must remain untouched');
});

// A worker with a recording chrome.debugger and a session store that survives a "restart".
function attached({ store = {}, tabs = {}, command = async () => ({}), windows, attach = async () => {}, timers } = {}) {
  const log = [];
  const worker = bridge({ get: async id => ({ id, windowId: 1, active: false }), ungroup: async () => {}, ...tabs }, {
    get: async key => typeof key === 'string' ? { [key]: store[key] } : { ...store },
    set: async obj => { Object.assign(store, JSON.parse(JSON.stringify(obj))); },
  }, { get: async id => ({ id, state: 'normal', type: 'normal' }), ...windows });
  if (timers) {
    worker.setTimeout = (fn, ms) => { const t = { fn, ms }; timers.add(t); return t; };
    worker.clearTimeout = t => timers.delete(t);
  }
  worker.chrome.scripting = { executeScript: async () => [] };
  worker.chrome.debugger = {
    attach: async ({ tabId }) => { log.push(['attach', tabId]); return attach(tabId); },
    detach: async ({ tabId }) => { log.push(['detach', tabId]); },
    sendCommand: (target, method, params) => { log.push([method, params]); return command(method, params, target); },
  };
  const attachTo = async id => (await worker.handleCdp('Target.attachToTarget', { targetId: String(id) })).sessionId;
  return { worker, log, store, attachTo };
}

test('tab owners survive a worker restart and an interrupted cleanup resumes on the next hello', async () => {
  const store = {};
  const first = attached({ store });
  await first.worker.handleMessage({ m: 'master_hello', masterId: 'A' });
  await first.worker.markOpened(1);
  await first.worker.handleMessage({ m: 'master_hello', masterId: 'B' });
  await first.worker.markOpened(2);
  // As if the worker died before it closed tab 1 and tab 3, which the user is looking at.
  store.openedByUs = [1, 2, 3];
  store.groupState.masters = [[1, 'A'], [2, 'B'], [3, 'A']];

  const removed = [];
  const again = attached({ store, tabs: {
    get: async id => ({ id, windowId: 1, active: id === 3 }),
    remove: async id => { removed.push(id); },
  } });
  await again.worker.handleMessage({ m: 'master_hello', masterId: 'B' });
  assert.deepEqual(removed, [1]);
  assert.deepEqual(store.openedByUs, [2, 3]);
  assert.deepEqual(new Map(store.groupState.masters), new Map([[2, 'B'], [3, 'B']]));

  const later = attached({ store, tabs: { remove: async id => { removed.push(id); } } });
  await later.worker.handleMessage({ m: 'master_hello', masterId: 'B' });
  assert.deepEqual(removed, [1], 'a tab left to the user must not close once they switch away');
});

test('a hung debugger command answers in time and does not delay or reorder the others', async () => {
  const { worker, log, attachTo } = attached({ command: method => method === 'DOM.getDocument' ? new Promise(() => {}) : Promise.resolve({}) });
  const sessionId = await attachTo(7);
  log.length = 0;
  const hung = worker.handleMessage({ cdp: { id: 1, method: 'DOM.getDocument', sessionId }, timeoutMs: 120 });
  const next = worker.handleMessage({ cdp: { id: 2, method: 'DOM.focus', sessionId }, timeoutMs: 120 });
  assert.deepEqual(log.map(l => l[0]), ['DOM.getDocument', 'DOM.focus'], 'commands leave in call order, before any await');
  await next;
  assert.deepEqual(worker.sent.map(m => m.cdp_reply.id), [2]);
  await hung;
  assert.match(worker.sent[1].cdp_reply.error.message, /^DOM\.getDocument: timed out after 70ms$/);
});

test('command deadlines follow the caller and stay short for setup', async () => {
  const timers = new Set();
  const { worker, attachTo } = attached({ timers, command: () => new Promise(() => {}) });
  const sessionId = await attachTo(7);
  const deadline = (method, timeoutMs) => {
    timers.clear();
    worker.handleCdp(method, { expression: '1' }, sessionId, timeoutMs).catch(() => {});
    return [...timers][0].ms;
  };
  assert.equal(deadline('Page.enable', 15000), 3950);
  assert.equal(deadline('Page.createIsolatedWorld', 1000), 950);
  assert.equal(deadline('Runtime.evaluate', 62000), 61950);
  assert.equal(deadline('Runtime.evaluate'), 64950);
  assert.equal(deadline('DOM.getDocument'), 9950);

});

test('closing a tab does not wait for another tab whose grouping hangs', async () => {
  const ops = [];
  const { worker } = attached({ store: { openedByUs: [7, 8] }, tabs: {
    group: async () => new Promise(() => {}),
    ungroup: async id => { ops.push(['ungroup', id]); },
    remove: async id => { ops.push(['remove', id]); },
  } });
  worker.chrome.tabGroups = { query: async () => [], move: async () => {}, update: async () => {} };
  worker.groupAgentTab({ id: 7, windowId: 1 }, 'stuck');
  await new Promise(resolve => setTimeout(resolve, 20));
  const started = Date.now();
  await worker.handleCdp('Target.closeTarget', { targetId: '8' });
  assert.ok(Date.now() - started < 500);
  assert.deepEqual(ops, [['ungroup', 8], ['remove', 8]]);
});

test('closing a tab silences its unload question and answers one that is already open', async () => {
  let finish;
  const listeners = [];
  const { worker, log, attachTo } = attached({
    store: { openedByUs: [7] },
    tabs: { remove: () => new Promise(resolve => { finish = resolve; }) },
    command: async method => { if (method === 'Page.handleJavaScriptDialog') finish(); return {}; },
  });
  worker.window = { addEventListener: (...args) => listeners.push(args) };
  worker.chrome.scripting = { executeScript: async opts => { assert.equal(opts.target.allFrames, true); opts.func(); return []; } };
  await attachTo(7);
  assert.equal((await worker.handleCdp('Target.closeTarget', { targetId: '7' })).success, true);
  assert.equal(listeners[0][0], 'beforeunload');
  assert.equal(listeners[0][2], true);
  assert.deepEqual(wire(log.at(-1)), ['Page.handleJavaScriptDialog', { accept: true }]);
  assert.equal((await worker.getOpenedSet()).size, 0);
});

test('a slow close of a tab without a debugger is waited for', async () => {
  const { worker } = attached({
    store: { openedByUs: [7] },
    tabs: { remove: () => new Promise(resolve => { setTimeout(resolve, 1700); }) },
  });
  assert.equal((await worker.handleCdp('Target.closeTarget', { targetId: '7' })).success, true);
});

test('a debugger left from before a worker restart is started clean, a foreign one is reported', async () => {
  const taken = 'Another debugger is already attached to the tab with id: 7.';
  let owned = true;
  const { log, attachTo } = attached({ attach: async () => { if (owned) { owned = false; throw new Error(taken); } } });
  assert.match(await attachTo(7), /^tab:7:/);
  assert.deepEqual(log, [['attach', 7], ['detach', 7], ['attach', 7]]);
  const foreign = attached({ attach: async () => { throw new Error(taken); } });
  await assert.rejects(foreign.attachTo(7), /DevTools or another debugger is open/);
  const other = attached({ attach: async () => { throw new Error('Cannot access a chrome:// URL'); } });
  await assert.rejects(other.attachTo(7), /chrome:\/\//);
  assert.deepEqual(other.log, [['attach', 7]]);
});

test('a data: URL opens with a new tab and is refused at once in an existing one', async () => {
  const { worker, log, attachTo } = attached();
  const sessionId = await attachTo(7);
  log.length = 0;
  await assert.rejects(worker.handleCdp('Page.navigate', { url: 'data:text/html,<h1>x</h1>' }, sessionId), /open it as a new one/);
  assert.deepEqual(log, []);
  await worker.handleCdp('Page.navigate', { url: 'https://a.test/' }, sessionId);
  assert.deepEqual(log.map(l => l[0]), ['Page.navigate']);
  await assert.rejects(worker.handleCdp('Page.navigate', { url: 'javascript:alert(1)' }, sessionId), /blocked URL/);
});

test('a capture that missed its frame is asked for again and never overlaps the next one', async () => {
  const timers = new Set(), shots = [];
  const { worker, attachTo } = attached({ timers, command: (method, params) =>
    method === 'Page.captureScreenshot' ? new Promise(resolve => shots.push({ at: params.at, resolve })) : {} });
  const sessionId = await attachTo(7);
  timers.clear();
  const turn = () => new Promise(resolve => setImmediate(resolve));
  const shoot = at => worker.handleCdp('Page.captureScreenshot', { at }, sessionId, 4000);
  const fire = ms => { const t = [...timers].find(t => t.ms === ms); timers.delete(t); t?.fn(); return !!t; };
  const first = shoot(1);
  await turn();
  assert.ok(fire(350) && fire(350));
  // Any of the shots answers at once, whatever the others still wait for.
  shots[1].resolve({ data: 'one' });
  assert.equal((await first).data, 'one');
  assert.equal(fire(350), false, 'no more shots once there is an answer');
  const second = shoot(2);
  await turn();
  assert.deepEqual(shots.map(s => s.at), [1, 1, 1], 'the next capture waits for the shots Chrome still holds');
  shots[0].resolve({ data: 'late' });
  shots[2].resolve({ data: 'extra' });
  await turn();
  assert.deepEqual(shots.map(s => s.at), [1, 1, 1, 2]);

  // The second gives up while Chrome still holds its shot: nobody shoots over it until it settles.
  assert.ok([...timers].some(t => t.ms > 3000 && fire(t.ms)));
  await assert.rejects(second, /timed out/);
  for (const at of [3, 4]) {
    const refused = shoot(at);
    await turn();
    assert.ok(fire(1000));
    await assert.rejects(refused, /BACKGROUND_TAB/);
  }
  assert.equal(shots.length, 4);
  shots[3].resolve({ data: 'two' });
  await turn();
  const fifth = shoot(5);
  await turn();
  shots.at(-1).resolve({ data: 'five' });
  assert.equal((await fifth).data, 'five');
});

test('a capture fails only when all its shots have, and its deadline is never negative', async () => {
  const timers = new Set(), shots = [];
  const { worker, attachTo } = attached({ timers, command: () => new Promise((resolve, reject) => shots.push({ resolve, reject })) });
  const sessionId = await attachTo(7);
  const turn = () => new Promise(resolve => setImmediate(resolve));
  const fire = ms => { const t = [...timers].find(t => t.ms === ms); timers.delete(t); t.fn(); };
  timers.clear();
  const capture = worker.handleCdp('Page.captureScreenshot', {}, sessionId, 4000);
  await turn();
  fire(350);
  shots[0].reject(new Error('no frame'));
  await turn();
  shots[1].resolve({ data: 'retry' });
  assert.equal((await capture).data, 'retry');

  const refused = worker.handleCdp('Page.captureScreenshot', {}, sessionId, 4000);
  await turn();
  shots[2].reject(new Error('Unable to capture screenshot'));
  await assert.rejects(refused, /Unable to capture/);

  timers.clear();
  const hasty = worker.handleCdp('Page.captureScreenshot', {}, sessionId, 30);
  await turn();
  assert.deepEqual([...timers].map(t => t.ms).sort((x, y) => x - y), [50, 350]);
  shots[3].resolve({ data: 'fast' });
  assert.equal((await hasty).data, 'fast');
});

test('the heartbeat runs only while the agent has tabs', async () => {
  const timers = new Set();
  const { worker, attachTo } = attached({ timers });
  const beats = () => [...timers].filter(t => t.ms === 20000);
  const tick = async () => {
    const [t] = beats();
    timers.delete(t);
    await t.fn();
  };
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(beats().length, 0);
  const sessionId = await attachTo(7);
  await attachTo(8);
  assert.equal(beats().length, 1);
  await tick();
  assert.deepEqual(wire(worker.sent), [{ type: 'ping' }]);
  await worker.handleMessage({ type: 'pong' });
  assert.equal(worker.sent.length, 1);
  assert.equal(beats().length, 1);
  await worker.handleCdp('Target.detachFromTarget', { sessionId });
  await worker.handleCdp('Target.detachFromTarget', { sessionId: await attachTo(8) });
  worker.sent.length = 0;
  await tick();
  assert.deepEqual(worker.sent, []);
  assert.equal(beats().length, 0);
});

test('a hover glide waits only for its last move', async () => {
  const waiting = [];
  const { worker, attachTo } = attached({ command: () => new Promise(resolve => waiting.push(resolve)) });
  const sessionId = await attachTo(7);
  const done = worker.handleCdp('Cua.mouseBatch', { events: [1, 2, 3].map(x => ({ type: 'mouseMoved', x, y: 1 })) }, sessionId);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(waiting.length, 3);
  waiting[2]({});
  await done;
});

test('a batch waits for the moves marked sync, so a busy page cannot merge them', async () => {
  const waiting = [];
  const { worker, log, attachTo } = attached({ command: () => new Promise(resolve => waiting.push(resolve)) });
  const sessionId = await attachTo(7);
  log.length = 0;
  const move = (x, sync) => ({ type: 'mouseMoved', x, y: 1, ...(sync && { sync }) });
  const batch = worker.handleCdp('Cua.mouseBatch', { events: [move(1), move(2, true), move(3), move(4, true), move(5), move(6)] }, sessionId);
  const turn = () => new Promise(resolve => setImmediate(resolve));
  const steps = [];
  for (let i = 0; i < 3; i++) {
    await turn();
    steps.push(waiting.length);
    waiting.at(-1)({});
  }
  await batch;
  assert.deepEqual(steps, [2, 4, 6]);
  assert.ok(log.every(([, cmd]) => !('sync' in cmd)), 'the mark is not a CDP field');
});

test('a drag that fails halfway releases the button with its modifiers, but not in a frame that is gone', async () => {
  for (const [child, gone] of [[false, false], [true, false], [true, true]]) {
    const { worker, log, attachTo } = attached({ command: async (method, params) => {
      if (params?.type !== 'mouseMoved' || !params.x) return {};
      if (gone) children.delete('frame');
      throw new Error('Cannot find context');
    } });
    let sessionId = await attachTo(7);
    const children = vm.runInContext('childSessionToTab', worker);
    if (child) { children.set('frame', 7); sessionId = 'frame'; }
    log.length = 0;
    await assert.rejects(worker.handleCdp('Cua.mouseBatch', { events: [
      { type: 'mousePressed', x: 1, y: 1, button: 'left', buttons: 1, clickCount: 1, modifiers: 8 },
      { type: 'mouseMoved', x: 5, y: 1, button: 'left', buttons: 1, clickCount: 0, modifiers: 8, sync: true },
      { type: 'mouseReleased', x: 9, y: 1, button: 'left', buttons: 0, clickCount: 1, modifiers: 8 },
    ] }, sessionId), /Cannot find context/);
    const released = log.map(l => l[1]).filter(c => c.type === 'mouseReleased');
    assert.deepEqual(wire(released), gone ? [] : [{ type: 'mouseReleased', x: 9, y: 1, button: 'left', buttons: 0, clickCount: 1, modifiers: 8 }]);
  }
});

test('a late success of a timed-out attach does not take the debugger from the session after it', async () => {
  for (const next of ['attached', 'timed out']) {
    const timers = new Set(), pending = [];
    const { worker, log, attachTo } = attached({ timers, attach: () => new Promise(resolve => pending.push(resolve)) });
    const turn = () => new Promise(resolve => setImmediate(resolve));
    const expire = () => { for (const t of [...timers]) if (t.ms === 4000) { timers.delete(t); t.fn(); } };
    const one = attachTo(7);
    const two = attachTo(7);
    await turn();
    expire();
    await assert.rejects(one, /timed out/);
    await turn();
    assert.equal(pending.length, 2);
    // Both land in the same turn, before the second attach is on record.
    if (next === 'attached') {
      pending[1]();
      pending[0]();
      assert.match(await two, /^tab:7:/);
      await turn();
      assert.deepEqual(log.map(l => l[0]), ['attach', 'attach']);
      await worker.handleCdp('DOM.focus', {}, await two);
    } else {
      expire();
      await assert.rejects(two, /timed out/);
      pending[0]();
      await turn();
      assert.deepEqual(log.map(l => l[0]), ['attach', 'attach', 'detach'], 'nobody uses that debugger');
    }
  }
});

test('a tab ungrouped while Chrome is still grouping it does not stay in the group', async () => {
  for (const existing of [[], [{ id: 50, title: 'slow' }]]) {
    const ops = [];
    let finish;
    const { worker } = attached({ store: { openedByUs: [7] }, tabs: {
      group: ({ tabIds }) => new Promise(resolve => { finish = () => { ops.push(['group', ...tabIds]); resolve(50); }; }),
      ungroup: async id => { ops.push(['ungroup', id]); },
    } });
    worker.chrome.tabGroups = {
      query: async () => existing, move: async () => { ops.push(['move']); }, update: async () => { ops.push(['update']); },
    };
    const grouping = worker.groupAgentTab({ id: 7, windowId: 1 }, 'slow');
    while (!finish) await new Promise(resolve => setImmediate(resolve));
    await worker.ungroupTab(7);
    finish();
    await grouping;
    assert.deepEqual(ops, [['ungroup', 7], ['group', 7], ['ungroup', 7]]);
    // The same title asked for anew is a new request.
    ops.length = 0;
    finish = null;
    const again = worker.groupAgentTab({ id: 7, windowId: 1 }, 'slow');
    while (!finish) await new Promise(resolve => setImmediate(resolve));
    finish();
    await again;
    assert.deepEqual(ops, existing.length ? [['group', 7]] : [['group', 7], ['move'], ['update']]);
  }
});

test('a request for a group made while an older move hangs is not undone by it', async () => {
  const ops = [], timers = new Set(), moves = [];
  const { worker } = attached({ timers, store: { openedByUs: [7] }, tabs: {
    group: ({ tabIds }) => new Promise(resolve => moves.push(() => { ops.push(['group', ...tabIds]); resolve(50); })),
    ungroup: async id => { ops.push(['ungroup', id]); },
  } });
  worker.chrome.tabGroups = { query: async () => [{ id: 50, title: 'work' }], move: async () => {}, update: async () => {} };
  const turn = () => new Promise(resolve => setImmediate(resolve));
  const expire = ms => { for (const t of [...timers]) if (t.ms === ms) { timers.delete(t); t.fn(); } };
  worker.groupAgentTab({ id: 7, windowId: 1 }, 'work');
  while (!moves.length) await turn();
  const out = worker.ungroupTab(7);
  expire(1000);
  await turn();
  await out;
  expire(3000);
  await turn();
  const again = worker.groupAgentTab({ id: 7, windowId: 1 }, 'work');
  while (moves.length < 2) await turn();
  moves[0]();
  await turn();
  moves[1]();
  await again;
  await turn();
  assert.deepEqual(ops, [['ungroup', 7], ['group', 7], ['group', 7]]);
});

test('a returning master finds its tabs open, grouped as it asked last', async () => {
  const turn = () => new Promise(resolve => setImmediate(resolve));
  const setup = (tabs, command) => attached({
    store: { openedByUs: [1], groupState: { byTab: [[1, 'work']], attached: [], masters: [[1, 'A']], last: 'mine' } }, tabs, command,
  });
  for (const [active, newer] of [[true, false], [false, true]]) {
    let finish;
    const grouped = [], titles = { 5: 'work', 6: 'new' };
    const { worker } = setup({
      get: async id => ({ id, windowId: 1, active }),
      ungroup: () => finish ? Promise.resolve() : new Promise(resolve => { finish = resolve; }),
      remove: async () => assert.fail('closed'),
    });
    worker.chrome.tabGroups = { query: async () => Object.entries(titles).map(([id, title]) => ({ id: Number(id), title })), move: async () => {}, update: async () => {} };
    worker.chrome.tabs.group = async ({ groupId }) => { grouped.push(titles[groupId]); return groupId; };
    const cleanup = worker.cleanupOrphanedAgentTabs(null);
    while (!finish) await turn();
    const hello = worker.handleMessage({ m: 'master_hello', masterId: 'A' });
    await turn();
    if (newer) await worker.groupAgentTab({ id: 1, windowId: 1 }, 'new');
    finish();
    await Promise.all([cleanup, hello]);
    await turn();
    assert.equal(grouped.at(-1), newer ? 'new' : 'work');
  }

  // The page asks about unsaved changes when the master comes back.
  const timers = new Set(), answers = [];
  let ask;
  const { worker } = attached({ timers, store: { openedByUs: [1], groupState: { byTab: [], attached: [], masters: [[1, 'A']], last: 'mine' } },
    tabs: { remove: () => new Promise((_, reject) => { ask = reject; }) },
    command: async (method, params) => {
      if (method === 'Page.handleJavaScriptDialog') { answers.push(params.accept); if (!params.accept) ask(new Error('the tab stays')); }
      return {};
    } });
  const cleanup = worker.cleanupOrphanedAgentTabs(null);
  while (!ask) await turn();
  const hello = worker.handleMessage({ m: 'master_hello', masterId: 'A' });
  await turn();
  await worker.handleCdp('Target.attachToTarget', { targetId: '1' });
  for (const t of [...timers]) if (t.ms === 1500) { timers.delete(t); t.fn(); }
  assert.equal((await cleanup).closed, 0);
  await hello;
  assert.deepEqual(answers, [false]);
  assert.deepEqual([...await worker.getOpenedSet()], [1]);
});

test('the orphan alarm stops as soon as a master is back', async () => {
  const turn = () => new Promise(resolve => setImmediate(resolve));
  for (const [at, how] of [['groups', 'hello'], ['ungroup', 'hello'], ['ungroup', 'in and out']]) {
    const removed = [], ungrouped = [];
    let finish;
    const { worker, store } = attached({
      store: { openedByUs: [1, 2, 3], groupState: { byTab: [[1, 'work']], attached: [[9, 'mine']], masters: [[1, 'A'], [2, 'A'], [3, 'A']], last: 'mine' } },
      tabs: {
        ungroup: id => { ungrouped.push(id); return at === 'ungroup' && !finish ? new Promise(resolve => { finish = resolve; }) : Promise.resolve(); },
        remove: async id => { removed.push(id); },
      },
    });
    worker.chrome.tabGroups = { query: () => at === 'groups' ? new Promise(resolve => { finish = () => resolve([]); }) : Promise.resolve([{ id: 5, title: 'work' }]), move: async () => {}, update: async () => {} };
    const regrouped = [];
    worker.chrome.tabs.group = async ({ tabIds }) => { regrouped.push(...tabIds); return 5; };
    if (at === 'groups') worker.groupAgentTab({ id: 8, windowId: 1 }, 'other');
    const cleanup = worker.cleanupOrphanedAgentTabs(null);
    while (!finish) await turn();
    const hello = worker.handleMessage({ m: 'master_hello', masterId: 'A' });
    if (how === 'in and out') { await turn(); await worker.handleMessage({ m: 'master_disconnected' }); }
    finish();
    assert.equal((await cleanup).closed, 0);
    await hello;
    await turn();
    assert.deepEqual(removed, [], `${at}, ${how}`);
    assert.deepEqual([...await worker.getOpenedSet()], [1, 2, 3]);
    if (at === 'ungroup') {
      assert.deepEqual(ungrouped, [1]);
      assert.deepEqual(regrouped, [1], 'the tab it was about to close goes back to its group');
    }
    assert.deepEqual(wire(store.groupState.attached), [[9, 'mine']]);
  }
});

test('a press without an answer still gets its release', async () => {
  const timers = new Set();
  const { worker, log, attachTo } = attached({ timers, command: (method, params) =>
    params?.type === 'mousePressed' ? new Promise(() => {}) : {} });
  const sessionId = await attachTo(7);
  timers.clear();
  log.length = 0;
  const batch = worker.handleCdp('Cua.mouseBatch', { events: [
    { type: 'mousePressed', x: 5, y: 6, button: 'left', buttons: 1, clickCount: 1 },
    { type: 'mouseReleased', x: 5, y: 6, button: 'left', buttons: 0, clickCount: 1 },
  ] }, sessionId, 15000);
  await new Promise(resolve => setImmediate(resolve));
  for (const t of [...timers]) t.fn();
  await assert.rejects(batch, /timed out/);
  assert.deepEqual(log.map(l => l[1].type), ['mousePressed', 'mouseReleased']);
});

test('a press that failed alone gets a release made for it', async () => {
  const { worker, log, attachTo } = attached({ command: async (_, params) => {
    if (params?.type === 'mousePressed') throw new Error('command timed out');
    return {};
  } });
  const sessionId = await attachTo(7);
  log.length = 0;
  const press = { type: 'mousePressed', x: 5, y: 6, button: 'right', buttons: 2, clickCount: 1, modifiers: 8 };
  await assert.rejects(worker.handleCdp('Cua.mouseBatch', { events: [press] }, sessionId), /timed out/);
  assert.deepEqual(wire(log.map(l => l[1])), [press, { ...press, type: 'mouseReleased', buttons: 0 }]);
});

test('a tab the user opens over an agent tab, or from a tab of theirs in its group, stays theirs', async () => {
  let created;
  const infos = {
    1: { groupId: 88 }, 2: { openerTabId: 1, pendingUrl: 'chrome://newtab/' }, 3: { openerTabId: 1, pendingUrl: 'https://a.test/' },
    50: { groupId: 88 }, 51: { openerTabId: 50, groupId: 88, url: 'https://b.test/' }, 60: { groupId: -1 }, 61: { openerTabId: 60, groupId: 88, url: 'https://c.test/' },
  };
  const info = id => ({ id, windowId: 5, active: false, groupId: -1, ...infos[id] });
  const { worker } = attached({
    store: { openedByUs: [1], groupState: { byTab: [[1, 'work']], attached: [], groupIds: [88] } },
    tabs: { onCreated: { addListener: fn => { created = fn; } }, get: async id => info(id), group: async () => 88 },
  });
  worker.chrome.tabGroups = { get: async id => ({ id, title: 'work' }), query: async () => [{ id: 88, title: 'work' }], move: async () => {}, update: async () => {} };
  for (const id of [2, 3, 51, 61]) await created(info(id));
  assert.deepEqual([...await worker.getOpenedSet()], [1, 3, 61]);
});

test('a page title with * or ? does not pick the group of someone else', async () => {
  const groups = [{ id: 1, windowId: 1, title: 'work notes' }, { id: 2, windowId: 1, title: 'work*' }];
  const joined = [], removed = [];
  // As Chrome does: the title is a pattern.
  const like = p => new RegExp('^' + p.replace(/[.+^${}()|[\]\\]/g, '\\$&').replace(/\*/g, '.*').replace(/\?/g, '.?') + '$');
  const { worker } = attached({ store: { openedByUs: [7, 8] }, tabs: {
    group: async ({ groupId }) => { joined.push(groupId); return groupId; },
    query: async q => q.groupId === 1 ? [{ id: 8 }] : [],
    remove: async id => { removed.push(id); },
  } });
  worker.chrome.tabGroups = { query: async ({ title }) => groups.filter(g => title === undefined || like(title).test(g.title)), move: async () => {}, update: async () => {} };
  await worker.groupAgentTab({ id: 7, windowId: 1 }, 'work*');
  assert.deepEqual(joined, [2]);
  await worker.handleCdp('Cua.closeGroup', { group: 'work*' });
  assert.deepEqual(removed, [7]);
});

test('a tab that would not close returns to its group', async () => {
  const joined = [];
  const { worker } = attached({ store: { openedByUs: [7], groupState: { byTab: [[7, 'work']], attached: [] } }, tabs: {
    group: async ({ groupId, tabIds }) => { joined.push([groupId, ...tabIds]); return groupId; },
    remove: async () => { throw new Error('the tab stays'); },
  } });
  worker.chrome.tabGroups = { query: async () => [{ id: 5, title: 'work' }], move: async () => {}, update: async () => {} };
  await assert.rejects(worker.handleCdp('Target.closeTarget', { targetId: '7' }), /the tab stays/);
  await worker.groupsSettled();
  assert.deepEqual(joined, [[5, 7]]);
});

test('a command sent right after the hello keeps the group it sets', async () => {
  let release;
  const { worker, store } = attached({ store: { lastMasterId: 'old', openedByUs: [], groupState: { byTab: [], attached: [[3, 'before']], last: 'before' } } });
  const read = worker.chrome.storage.session.get;
  worker.chrome.storage.session.get = async key => {
    if (key === 'lastMasterId') await new Promise(resolve => { release = resolve; });
    return read(key);
  };
  const hello = worker.handleMessage({ m: 'master_hello', masterId: 'new' });
  const set = worker.handleMessage({ cdp: { id: 1, method: 'Cua.setTabGroup', params: { targetId: '4', group: 'mine' } } });
  while (!release) await new Promise(resolve => setImmediate(resolve));
  release();
  await Promise.all([hello, set]);
  assert.deepEqual(wire(worker.sent), [{ cdp_reply: { id: 1, result: { ok: true } } }]);
  assert.deepEqual(wire(store.groupState.attached), [[4, 'mine']]);
  assert.equal(store.groupState.last, 'mine');
});

test('a full cleanup that outlives its master keeps the groups of the next one', async () => {
  let finish;
  const { worker, store } = attached({ store: { openedByUs: [1], lastMasterId: 'A', groupState: { byTab: [], attached: [], masters: [[1, 'A']], last: '' } }, tabs: {
    remove: () => new Promise(resolve => { finish = resolve; }),
  } });
  const turn = () => new Promise(resolve => setImmediate(resolve));
  await worker.handleMessage({ m: 'master_hello', masterId: 'A' });
  const cleanup = worker.handleMessage({ cdp: { id: 1, method: 'Cua.cleanupAgentTabs' } });
  while (!finish) await turn();
  await worker.handleMessage({ m: 'master_disconnected' });
  const hello = worker.handleMessage({ m: 'master_hello', masterId: 'B' });
  await turn();
  await worker.handleMessage({ cdp: { id: 1, method: 'Cua.setTabGroup', params: { targetId: '4', group: 'mine' } } });
  finish();
  await Promise.all([cleanup, hello]);
  assert.deepEqual(wire(store.groupState.attached), [[4, 'mine']]);
  assert.equal(store.groupState.last, 'mine');
});

test('a tab that opens after its master left is closed again', async () => {
  for (const ask of [
    worker => worker.handleCdp('Target.createTarget', { url: 'https://a.test/', background: true }),
    worker => worker.dispatch('open_url', { url: 'https://a.test/' }),
  ]) {
    let finish;
    const removed = [];
    const { worker } = attached({ store: { openedByUs: [] }, tabs: {
      create: () => new Promise(resolve => { finish = () => resolve({ id: 7, windowId: 1 }); }), remove: async id => { removed.push(id); },
    }, windows: { getAll: async () => [{ id: 1, focused: true, tabs: [] }] } });
    await worker.handleMessage({ m: 'master_hello', masterId: 'A' });
    const opening = ask(worker);
    while (!finish) await new Promise(resolve => setImmediate(resolve));
    await worker.handleMessage({ m: 'master_disconnected' });
    await worker.handleMessage({ m: 'master_hello', masterId: 'B' });
    finish();
    await assert.rejects(opening, /master disconnected/);
    assert.deepEqual(removed, [7]);
    assert.deepEqual([...await worker.getOpenedSet()], []);
  }
});

test('a worker that starts without a master schedules one cleanup of the tabs left behind', async () => {
  const turn = () => new Promise(resolve => setImmediate(resolve));
  for (const [opened, expected] of [[[], ['cua-keepalive']], [[1], ['cua-keepalive', 'cua-orphan-cleanup']]]) {
    const created = [], cleared = [], removed = [];
    let ring;
    bridge({ get: async id => ({ id, windowId: 1, active: true }), ungroup: async () => {}, remove: async id => { removed.push(id); } },
      { get: async key => typeof key === 'string' ? { [key]: { openedByUs: opened }[key] } : {}, set: async () => {} },
      { get: async id => ({ id, state: 'normal', type: 'normal' }) }, undefined,
      { create: name => { created.push(name); }, clear: async name => { cleared.push(name); }, onAlarm: { addListener: fn => { ring = fn; } } });
    await turn();
    assert.deepEqual(created, expected);
    if (!opened.length) continue;
    ring({ name: 'cua-orphan-cleanup' });
    for (let i = 0; i < 20 && !cleared.length; i++) await turn();
    assert.deepEqual([removed, cleared], [[], ['cua-orphan-cleanup']], 'the tab the user looks at stays, and nothing rings again');
  }
});

test('a cleanup asked for by a master that left spares the tabs of the next one', async () => {
  const removed = [];
  let finish;
  const { worker } = attached({ store: { openedByUs: [1], lastMasterId: 'old' }, tabs: {
    remove: id => { removed.push(id); return id === 1 ? new Promise(resolve => { finish = resolve; }) : Promise.resolve(); },
  } });
  const turn = () => new Promise(resolve => setImmediate(resolve));
  const a = worker.handleMasterHello('A');
  for (let i = 0; i < 50 && !finish; i++) await turn();
  const leaving = worker.cleanupOrphanedAgentTabs(null);
  const b = worker.handleMasterHello('B');
  await turn();
  await worker.markOpened(50);
  finish();
  await Promise.all([a, leaving, b]);
  assert.deepEqual(removed, [1]);
});

test('extension reload preserves agent tab ownership without claiming mismatched or user tabs', async () => {
  const localData = { profileKey: 'test' };
  const makeStorage = (sessionData) => ({
    local: {
      get: async (k) => (typeof k === 'string' ? { [k]: localData[k] } : { ...localData }),
      set: async (obj) => { Object.assign(localData, obj); },
      remove: async (k) => { delete localData[k]; },
    },
    session: {
      get: async (keys) => {
        if (Array.isArray(keys)) return Object.fromEntries(keys.filter((k) => k in sessionData).map((k) => [k, sessionData[k]]));
        if (typeof keys === 'string') return keys in sessionData ? { [keys]: sessionData[keys] } : {};
        return { ...sessionData };
      },
      set: async (obj) => { Object.assign(sessionData, obj); },
    },
  });
  const liveTabs = [
    { id: 10, windowId: 1, url: 'https://example.com/' },
    { id: 11, windowId: 1, url: 'https://changed.example/' },
    { id: 99, windowId: 1, url: 'https://user.example/' },
  ];
  const s1 = {
    openedByUs: [10, 11],
    lastMasterId: 'M1',
    groupState: {
      byTab: [[10, 'cua-verify'], [11, 'stale-group']],
      attached: [[10, 'cua-verify'], [11, 'stale-group']],
      masters: [[10, 'M1'], [11, 'M1']],
      groupIds: [5],
      last: 'cua-verify',
    },
  };
  const store1 = makeStorage(s1);
  const w1 = bridge({
    query: async () => [
      { id: 10, windowId: 1, url: 'https://example.com/' },
      { id: 11, windowId: 1, url: 'https://original.example/' },
      { id: 99, windowId: 1, url: 'https://user.example/' },
    ],
  }, store1.session);
  w1.chrome.storage.local = store1.local;
  w1.chrome.runtime.reload = () => {};
  await w1.handleMessage({ m: 'master_hello', masterId: 'M1' });
  await w1.handleCdp('Cua.reloadExtension', {});
  assert.ok(localData.reloadCarryover, 'carryover snapshot saved before reload');
  assert.deepEqual(wire(localData.reloadCarryover.openedByUs), [10, 11]);

  // Simulate Chrome wiping storage.session across runtime.reload() while keeping storage.local.
  const removed = [];
  const freshSession = {};
  const store2 = makeStorage(freshSession);
  const restored = bridge({
    get: async (id) => liveTabs.find((t) => t.id === id),
    query: async () => liveTabs,
    ungroup: async () => {},
    remove: async (id) => { removed.push(id); },
  }, store2.session);
  restored.chrome.storage.local = store2.local;
  await restored.getOpenedSet();
  assert.equal(localData.reloadCarryover, undefined, 'carryover deleted after one restore');
  assert.deepEqual(wire(freshSession.groupState.byTab), [[10, 'cua-verify']]);
  assert.deepEqual(wire(freshSession.groupState.attached), [[10, 'cua-verify']]);
  assert.deepEqual(wire(freshSession.groupState.masters), [[10, 'M1']]);
  await restored.handleCdp('Target.closeTarget', { targetId: '10' });
  assert.deepEqual(removed, [10]);
  await assert.rejects(restored.handleCdp('Target.closeTarget', { targetId: '11' }), /your own tabs/);
  await assert.rejects(restored.handleCdp('Target.closeTarget', { targetId: '99' }), /your own tabs/);
});

test('stale master_hello after disconnect neither clobbers lastMasterId nor closes the new master tabs', async () => {
  let unblockGet = null;
  const sessionData = { openedByUs: [100] };
  const removed = [];
  const w = bridge({
    get: async (id) => ({ id, windowId: 1, active: false }),
    ungroup: async () => {},
    remove: async (id) => {
      removed.push(id);
      sessionData.openedByUs = (sessionData.openedByUs || []).filter((x) => x !== id);
    },
  });
  let interceptFirstLastMasterGet = true;
  w.chrome.storage.session = {
    get: async (k) => {
      if (k === 'lastMasterId' && interceptFirstLastMasterGet) {
        interceptFirstLastMasterGet = false;
        await new Promise((r) => { unblockGet = r; });
        return { lastMasterId: 'OLD' };
      }
      if (Array.isArray(k)) {
        const out = {};
        for (const key of k) if (sessionData[key] !== undefined) out[key] = structuredClone(sessionData[key]);
        return out;
      }
      return sessionData[k] !== undefined ? { [k]: structuredClone(sessionData[k]) } : {};
    },
    set: async (obj) => {
      for (const [k, v] of Object.entries(obj)) sessionData[k] = structuredClone(v);
    },
  };

  const helloA = w.handleMessage({ m: 'master_hello', masterId: 'A' });
  await new Promise((r) => setTimeout(r, 10));
  await w.handleMessage({ m: 'master_disconnected' });
  await w.handleMessage({ m: 'master_hello', masterId: 'B' });
  await w.markOpened(200, 'B');
  unblockGet();
  await helloA;

  assert.equal(sessionData.lastMasterId, 'B');
  assert.ok(!removed.includes(200), 'new master tab 200 must stay open');
});

test('captureTab cancels pending retries and queued captures across master disconnect', async () => {
  const shots = [];
  let attachCount = 0;
  const event = { addListener() {}, removeListener() {} };
  const w = bridge(
    { get: async (id) => ({ id, windowId: 1, active: true }) },
    { get: async () => ({}), set: async () => {} },
  );
  w.chrome.debugger = {
    onEvent: event,
    onDetach: event,
    attach: async () => { attachCount++; },
    detach: async () => {},
    sendCommand: (target, method, params) => {
      if (method === 'Page.captureScreenshot') {
        shots.push({ attachCount, params });
        if (attachCount === 1) return new Promise(() => {});
        return Promise.resolve({ data: 'ok2' });
      }
      return Promise.resolve({});
    },
  };
  const { sessionId: sid1 } = await w.handleCdp('Target.attachToTarget', { targetId: '7' });
  const oldCap = w.handleCdp('Page.captureScreenshot', { clip: { x: 1, y: 1, width: 5, height: 5 } }, sid1, 1500);
  oldCap.catch(() => {});
  await new Promise((r) => setTimeout(r, 20));
  await w.handleMessage({ m: 'master_disconnected' });
  const { sessionId: sid2 } = await w.handleCdp('Target.attachToTarget', { targetId: '7' });
  await new Promise((r) => setTimeout(r, 380));
  const res2 = await w.handleCdp('Page.captureScreenshot', { format: 'png' }, sid2, 1500);
  assert.equal(res2.data, 'ok2');
  assert.equal(shots.filter((s) => s.attachCount === 2).length, 1);
  assert.deepEqual(wire(shots.find((s) => s.attachCount === 2).params), { format: 'png' });
});

test('duplicate group consolidation does not pull back an ungrouped tab', async () => {
  const groupCalls = [];
  const w = bridge(
    {
      get: async (id) => ({ id, windowId: 1, active: id === 5, groupId: id === 5 ? 11 : -1 }),
      query: async (q) => (q && q.groupId === 11 ? [{ id: 5, windowId: 1, groupId: 11 }] : []),
      group: async (opts) => { groupCalls.push(opts); return opts.groupId || 10; },
      ungroup: async () => { throw new Error('transient ungroup error'); },
    },
    { get: async () => ({ openedByUs: [5, 7] }), set: async () => {} },
    { get: async (id) => ({ id, type: 'normal' }) },
  );
  w.chrome.tabGroups = {
    query: async () => [
      { id: 10, windowId: 1, title: 'work' },
      { id: 11, windowId: 1, title: 'work' },
    ],
    move: async () => {},
    update: async () => {},
  };
  await w.groupAgentTab({ id: 5, windowId: 1, active: true, groupId: 11 }, 'work');
  groupCalls.length = 0;
  await w.closeAgentTab(5, { preserveActive: true });
  await w.groupAgentTab({ id: 7, windowId: 1, active: false, groupId: -1 }, 'work');
  assert.deepEqual(wire(groupCalls), [{ groupId: 10, tabIds: [7] }]);
});
