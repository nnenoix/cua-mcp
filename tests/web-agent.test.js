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
  const context = {
    document: doc, window: {}, devicePixelRatio: 2, getComputedStyle: () => style,
    MutationObserver: class { observe() {} },
  };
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
  const context = { chrome, navigator: { userAgent: 'test' }, sent, setTimeout, clearTimeout };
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
  worker.chrome.tabGroups = { query: async ({ title }) => { queries.push(title); return [{ id: 2 }]; } };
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
  worker.chrome.tabGroups = { query: async ({ title }) => title === 'Claude refund' ? [{ id: 70 }] : [] };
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
    query: async () => [{ id: 101 }, { id: 102 }],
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
    query: async ({ title }) => title === 'Claude refund' ? [{ id: 88 }] : [],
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
