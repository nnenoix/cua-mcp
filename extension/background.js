// cua-mcp MV3 bridge: connects to the local cua-mcp native host over chrome.runtime.connectNative
// and tunnels full CDP via chrome.debugger with zero Allow dialogs and zero open TCP ports.

const HOST = 'com.cua_mcp.bridge';
const NET_KEEP = 300;
const FALLBACK_GROUP_TITLE = 'Agent';
const SESSION_GROUP_COLORS = ['purple', 'blue', 'cyan', 'green', 'orange', 'pink', 'yellow', 'red'];

let port = null;
let reconnectTimer = null;
let openedCache = null;
let groupChain = Promise.resolve();
const netByTab = new Map();
let netSeq = 0;
const attachedTabs = new Map();
let attachSeq = 0;
const tabOpChain = new Map();
const childSessionToTab = new Map();
const activeTabByWindow = new Map();
const prevActiveTabByWindow = new Map();
const groupByTab = new Map();
const attachedGroupByTab = new Map();
let lastSessionGroup = '';
let groupStatePromise = null;

function assertAllowedNavUrl(raw) {
  const u = String(raw == null ? '' : raw).trim();
  if (!u) throw new Error('empty navigation URL');
  if (/[\x00-\x1f\x7f]/.test(u)) {
    throw new Error('blocked URL: contains control characters');
  }
  const low = u.toLowerCase();
  if (low === 'about:blank' || low.startsWith('http://') || low.startsWith('https://') || low.startsWith('data:')) {
    return u;
  }
  throw new Error('blocked URL scheme: only http://, https://, data:, and about:blank are allowed');
}

function serializeTabOp(tabId, fn) {
  const prev = tabOpChain.get(tabId) || Promise.resolve();
  const next = prev.then(fn, fn);
  const cleanup = () => {
    if (tabOpChain.get(tabId) === next) tabOpChain.delete(tabId);
  };
  next.then(cleanup, cleanup);
  return next;
}

function emitDetached(sessionId) {
  if (!port || !sessionId) return;
  try {
    port.postMessage({
      cdp_event: { method: 'Target.detachedFromTarget', params: { sessionId } },
    });
  } catch (e) {}
}

function parseTabSession(sid) {
  if (typeof sid !== 'string' || !sid.startsWith('tab:')) return null;
  const parts = sid.split(':');
  const tabId = Number(parts[1]);
  if (!Number.isFinite(tabId)) return null;
  return { tabId, sid };
}

function normalizeGroupTitle(groupTitle) {
  const raw = groupTitle == null ? '' : String(groupTitle);
  const cleaned = raw.replace(/[\x00-\x1f\x7f]+/g, ' ').replace(/\s+/g, ' ').trim();
  if (!cleaned) return FALLBACK_GROUP_TITLE;
  return cleaned.length > 36 ? cleaned.slice(0, 35).trimEnd() + '…' : cleaned;
}

function groupColorFor(title) {
  const s = normalizeGroupTitle(title).toLowerCase();
  let h = 2166136261;
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 16777619) >>> 0;
  }
  return SESSION_GROUP_COLORS[h % SESSION_GROUP_COLORS.length];
}

function loadGroupState() {
  if (groupStatePromise) return groupStatePromise;
  groupStatePromise = (async () => {
    try {
      const data = await chrome.storage.session.get('groupState');
      const st = data && data.groupState;
      if (st && typeof st === 'object') {
        if (Array.isArray(st.byTab)) {
          for (const pair of st.byTab) {
            if (Array.isArray(pair) && Number.isFinite(pair[0]) && typeof pair[1] === 'string' && !groupByTab.has(pair[0])) {
              groupByTab.set(pair[0], pair[1]);
            }
          }
        }
        if (Array.isArray(st.attached)) {
          for (const pair of st.attached) {
            if (Array.isArray(pair) && Number.isFinite(pair[0]) && typeof pair[1] === 'string' && !attachedGroupByTab.has(pair[0])) {
              attachedGroupByTab.set(pair[0], pair[1]);
            }
          }
        }
        if (!lastSessionGroup && typeof st.last === 'string' && st.last.trim()) {
          lastSessionGroup = st.last.trim();
        }
      }
    } catch (e) {}
  })();
  return groupStatePromise;
}

function persistGroupState() {
  try {
    chrome.storage.session
      .set({
        groupState: {
          byTab: Array.from(groupByTab.entries()),
          attached: Array.from(attachedGroupByTab.entries()),
          last: lastSessionGroup,
        },
      })
      .catch(() => {});
  } catch (e) {}
}

chrome.tabs.query({ active: true }).then((tabs) => {
  for (const t of tabs || []) {
    if (t.id != null && t.windowId != null) activeTabByWindow.set(t.windowId, t.id);
  }
}).catch(() => {});

chrome.tabs.onActivated.addListener(({ tabId, windowId }) => {
  const cur = activeTabByWindow.get(windowId);
  if (cur != null && cur !== tabId) {
    prevActiveTabByWindow.set(windowId, cur);
  }
  activeTabByWindow.set(windowId, tabId);
  if (!port) connect();
});

async function pickAgentWindow(groupTitle) {
  const wins = await chrome.windows.getAll({ populate: true, windowTypes: ['normal'] });
  if (!wins || wins.length === 0) return null;
  if (chrome.tabGroups) {
    const want = normalizeGroupTitle(groupTitle);
    try {
      const exact = await chrome.tabGroups.query({ title: want });
      if (exact && exact.length > 0) {
        const hit = wins.find((w) => w.id === exact[0].windowId);
        if (hit) return hit;
      }
    } catch (e) {}
  }
  try {
    const opened = await getOpenedSet();
    if (opened.size > 0) {
      const hit = wins.find((w) => Array.isArray(w.tabs) && w.tabs.some((t) => t.id != null && opened.has(t.id)));
      if (hit) return hit;
    }
  } catch (e) {}
  const focused = wins.find((w) => w.focused);
  if (focused) return focused;
  return wins.slice().sort((a, b) => (b.tabs ? b.tabs.length : 0) - (a.tabs ? a.tabs.length : 0))[0];
}

function groupAgentTab(tab, groupTitle) {
  if (!tab || tab.id == null || tab.windowId == null || !chrome.tabGroups || !chrome.tabs.group) {
    return Promise.resolve();
  }
  const title = normalizeGroupTitle(groupTitle);
  groupByTab.set(tab.id, title);
  if (title !== FALLBACK_GROUP_TITLE) lastSessionGroup = title;
  const run = async () => {
    try {
      await loadGroupState();
      groupByTab.set(tab.id, title);
      if (title !== FALLBACK_GROUP_TITLE) lastSessionGroup = title;
      persistGroupState();
      const fresh = await chrome.tabs.get(tab.id).catch(() => null);
      if (!fresh || fresh.id == null || fresh.windowId == null) return;
      const groups = await chrome.tabGroups.query({ windowId: fresh.windowId, title });
      if (groups && groups.length > 0) {
        if (fresh.groupId !== groups[0].id) {
          await chrome.tabs.group({ groupId: groups[0].id, tabIds: [fresh.id] });
        }
      } else {
        const groupId = await chrome.tabs.group({
          createProperties: { windowId: fresh.windowId },
          tabIds: [fresh.id],
        });
        await chrome.tabGroups.move(groupId, { index: -1 }).catch(() => {});
        await chrome.tabGroups.update(groupId, {
          title,
          color: groupColorFor(title),
          collapsed: !fresh.active,
        });
      }
    } catch (e) {
      console.warn('[cua] groupAgentTab failed:', e);
    }
  };
  groupChain = groupChain.then(run, run);
  return groupChain;
}

function dropChildSessionsFor(tabId) {
  for (const [sid, tid] of childSessionToTab.entries()) {
    if (tid === tabId) childSessionToTab.delete(sid);
  }
}

function clearOverlay(tabId) {
  chrome.scripting
    .executeScript({
      target: { tabId },
      func: () => {
        const el = document.documentElement && document.documentElement.querySelector('[data-cua-overlay]');
        if (el) el.remove();
      },
    })
    .catch(() => {});
}

function detachAllDebuggers() {
  const entries = Array.from(attachedTabs.entries());
  attachedTabs.clear();
  childSessionToTab.clear();
  for (const [tabId] of entries) {
    clearOverlay(tabId);
    chrome.debugger.detach({ tabId }).catch(() => {});
  }
}

if (chrome.debugger) {
  chrome.debugger.onEvent.addListener((source, method, params) => {
    if (!port) return;
    const tabSid = source.tabId != null ? attachedTabs.get(source.tabId) : null;
    if (source.tabId != null && !tabSid) return;
    const p = params || {};
    if (method === 'Target.attachedToTarget' && p.sessionId && source.tabId != null) {
      childSessionToTab.set(p.sessionId, source.tabId);
    } else if (method === 'Target.detachedFromTarget' && p.sessionId) {
      childSessionToTab.delete(p.sessionId);
    }
    const sessionId = source.sessionId ? source.sessionId : tabSid;
    if (!sessionId) return;
    try {
      port.postMessage({ cdp_event: { method, params: p, sessionId } });
    } catch (e) {}
  });

  chrome.debugger.onDetach.addListener((source) => {
    const tabId = source.tabId;
    if (tabId == null) return;
    const sid = attachedTabs.get(tabId);
    if (!sid) return;
    attachedTabs.delete(tabId);
    dropChildSessionsFor(tabId);
    clearOverlay(tabId);
    emitDetached(sid);
  });
}

async function getOpenedSet() {
  if (openedCache) return openedCache;
  openedCache = new Set();
  try {
    const data = await chrome.storage.session.get('openedByUs');
    if (Array.isArray(data.openedByUs)) {
      for (const id of data.openedByUs) openedCache.add(id);
    }
  } catch (e) {}
  return openedCache;
}

async function persistOpened(set) {
  try {
    await chrome.storage.session.set({ openedByUs: Array.from(set) });
  } catch (e) {}
}

async function markOpened(tabId) {
  const set = await getOpenedSet();
  set.add(tabId);
  await persistOpened(set);
}

async function unmarkOpened(tabId) {
  const set = await getOpenedSet();
  if (set.delete(tabId)) await persistOpened(set);
}

function tabNet(tabId) {
  let list = netByTab.get(tabId);
  if (!list) {
    list = [];
    netByTab.set(tabId, list);
  }
  return list;
}

// Only attach global webRequest listeners when chrome.debugger is unavailable (legacy BridgeDriver fallback).
if (!chrome.debugger && chrome.webRequest) {
  chrome.webRequest.onBeforeRequest.addListener(
    (d) => {
      if (d.tabId < 0) return;
      const list = tabNet(d.tabId);
      list.push({
        n: ++netSeq,
        requestId: d.requestId,
        method: d.method || 'GET',
        url: d.url || '',
        kind: d.type || 'other',
        status: 0,
        failed: null,
      });
      if (list.length > NET_KEEP) list.splice(0, list.length - NET_KEEP);
    },
    { urls: ['<all_urls>'] }
  );

  chrome.webRequest.onCompleted.addListener(
    (d) => {
      const list = netByTab.get(d.tabId);
      if (!list) return;
      const e = list.findLast((x) => x.requestId === d.requestId);
      if (e) e.status = d.statusCode || 200;
    },
    { urls: ['<all_urls>'] }
  );

  chrome.webRequest.onErrorOccurred.addListener(
    (d) => {
      const list = netByTab.get(d.tabId);
      if (!list) return;
      const e = list.findLast((x) => x.requestId === d.requestId);
      if (e) e.failed = d.error || 'failed';
    },
    { urls: ['<all_urls>'] }
  );
}

if (chrome.downloads) {
  chrome.downloads.onCreated.addListener((item) => {
    if (!port || !item || item.id == null) return;
    const filename = item.filename ? item.filename.split(/[\\/]/).pop() : '';
    try {
      port.postMessage({
        cdp_event: {
          method: 'Browser.downloadWillBegin',
          params: {
            guid: 'dl-' + item.id,
            url: item.finalUrl || item.url || '',
            suggestedFilename: filename || '',
          },
        },
      });
    } catch (e) {}
  });

  chrome.downloads.onChanged.addListener((delta) => {
    if (!port || !delta || delta.id == null) return;
    const guid = 'dl-' + delta.id;
    const emit = (item) => {
      if (!port) return;
      const rawState = (delta.state && delta.state.current) || (item && item.state) || 'in_progress';
      const state = rawState === 'complete' ? 'completed' : rawState === 'interrupted' ? 'canceled' : 'inProgress';
      const filePath = (delta.filename && delta.filename.current) || (item && item.filename) || '';
      const receivedBytes = (item && typeof item.bytesReceived === 'number') ? item.bytesReceived : 0;
      const totalBytes = (item && typeof item.totalBytes === 'number' && item.totalBytes > 0) ? item.totalBytes : 0;
      try {
        port.postMessage({
          cdp_event: {
            method: 'Browser.downloadProgress',
            params: { guid, state, receivedBytes, totalBytes, filePath },
          },
        });
      } catch (e) {}
    };
    if (delta.state || delta.filename) {
      chrome.downloads.search({ id: delta.id }).then((items) => emit(items && items[0])).catch(() => emit(null));
    }
  });
}

chrome.tabs.onCreated.addListener(async (tab) => {
  if (!tab || tab.id == null || tab.openerTabId == null) return;
  try {
    const opened = await getOpenedSet();
    const fromAgentTab = opened.has(tab.openerTabId);
    const fromAttached = attachedTabs.has(tab.openerTabId);
    if (!fromAgentTab && !fromAttached) return;
    const opener = await chrome.tabs.get(tab.openerTabId).catch(() => null);
    if (!fromAgentTab && opener && opener.active) {
      const win = await chrome.windows.get(opener.windowId).catch(() => null);
      if (win && win.focused) return;
    }
    await markOpened(tab.id);
    if (tab.active && (!opener || !opener.active)) {
      const prev = prevActiveTabByWindow.get(tab.windowId);
      if (prev != null && prev !== tab.id) {
        await chrome.tabs.update(prev, { active: true }).catch(() => {});
      }
    }
    await loadGroupState();
    let groupTitle =
      attachedGroupByTab.get(tab.openerTabId) ||
      groupByTab.get(tab.openerTabId) ||
      '';
    if (!groupTitle && fromAgentTab && opener && opener.groupId != null && opener.groupId !== -1 && chrome.tabGroups) {
      const g = await chrome.tabGroups.get(opener.groupId).catch(() => null);
      if (g && g.title && g.title.trim()) groupTitle = g.title.trim();
    }
    if (!groupTitle) {
      groupTitle = lastSessionGroup || FALLBACK_GROUP_TITLE;
    }
    await groupAgentTab(tab, groupTitle);
  } catch (e) {}
});

chrome.tabs.onRemoved.addListener((tabId) => {
  const sid = attachedTabs.get(tabId);
  attachedTabs.delete(tabId);
  dropChildSessionsFor(tabId);
  unmarkOpened(tabId);
  netByTab.delete(tabId);
  loadGroupState()
    .then(() => {
      const changed = groupByTab.delete(tabId) | attachedGroupByTab.delete(tabId);
      if (changed) persistGroupState();
    })
    .catch(() => {});
  if (sid) emitDetached(sid);
});

function connect() {
  if (port) return;
  try {
    port = chrome.runtime.connectNative(HOST);
  } catch (e) {
    scheduleReconnect();
    return;
  }
  port.onMessage.addListener((msg) => {
    handleMessage(msg);
  });
  port.onDisconnect.addListener(() => {
    port = null;
    detachAllDebuggers();
    scheduleReconnect();
  });
  try {
    port.postMessage({
      hello: { version: '0.3.8', browser: navigator.userAgent, cdp: !!chrome.debugger },
    });
  } catch (e) {}
}

function scheduleReconnect() {
  if (reconnectTimer) return;
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    connect();
  }, 2000);
}

chrome.alarms.create('cua-keepalive', { periodInMinutes: 0.5 });
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === 'cua-keepalive' && !port) connect();
});
chrome.runtime.onStartup.addListener(() => { if (!port) connect(); });
chrome.runtime.onInstalled.addListener(() => { if (!port) connect(); });
chrome.windows.onFocusChanged.addListener(() => { if (!port) connect(); });

async function handleCdp(method, params, sessionId) {
  if (sessionId) {
    let target;
    let tabIdForCheck = null;
    if (sessionId.startsWith('tab:')) {
      const parsed = parseTabSession(sessionId);
      if (!parsed || attachedTabs.get(parsed.tabId) !== parsed.sid) throw new Error('the tab was closed');
      target = { tabId: parsed.tabId };
      tabIdForCheck = parsed.tabId;
    } else {
      const tabId = childSessionToTab.get(sessionId);
      if (tabId == null || !attachedTabs.has(tabId)) throw new Error('the tab was closed');
      target = { tabId, sessionId };
      tabIdForCheck = tabId;
    }
    if (method === 'Cua.mouseBatch') {
      const events = Array.isArray(params && params.events) ? params.events : [];
      const hasDiscreteAfter = new Array(events.length).fill(false);
      let seenDiscrete = false;
      for (let i = events.length - 1; i >= 0; i--) {
        hasDiscreteAfter[i] = seenDiscrete;
        if (events[i] && events[i].type !== 'mouseMoved') seenDiscrete = true;
      }
      const pending = [];
      for (let i = 0; i < events.length; i++) {
        const ev = events[i];
        if (tabIdForCheck != null && !attachedTabs.has(tabIdForCheck)) {
          throw new Error('the tab was closed');
        }
        const delayMs = typeof ev.delayMs === 'number' ? ev.delayMs : 0;
        const cmd = {
          type: ev.type,
          x: ev.x,
          y: ev.y,
          button: ev.button,
          buttons: ev.buttons,
          clickCount: ev.clickCount,
        };
        if (typeof ev.modifiers === 'number' && ev.modifiers !== 0) {
          cmd.modifiers = ev.modifiers;
        }
        // On inactive background tabs, Chrome aligns mouseMoved ACKs to the 1 Hz BeginMainFrame
        // throttle (1000ms per awaited move). Pipeline mouseMoved ahead of discrete mousePressed /
        // mouseReleased so Blink flushes the move queue immediately without 5-9s stalls.
        if (ev.type === 'mouseMoved' && hasDiscreteAfter[i]) {
          const p = chrome.debugger.sendCommand(target, 'Input.dispatchMouseEvent', cmd);
          p.catch(() => {});
          pending.push(p);
        } else {
          await chrome.debugger.sendCommand(target, 'Input.dispatchMouseEvent', cmd);
        }
        if (delayMs > 0) {
          await new Promise((r) => setTimeout(r, Math.min(delayMs, 250)));
        }
      }
      return {};
    }
    const res = await chrome.debugger.sendCommand(target, method, params);
    return res ?? {};
  }

  switch (method) {
    case 'Target.getTargets': {
      const tabs = await chrome.tabs.query({});
      return {
        targetInfos: tabs
          .filter((t) => t.id != null)
          .map((t) => ({
            targetId: String(t.id),
            type: 'page',
            title: t.title || '',
            url: t.url || '',
            attached: attachedTabs.has(t.id),
          })),
      };
    }

    case 'Target.getTargetInfo': {
      const tabId = Number(params.targetId);
      if (!Number.isFinite(tabId)) throw new Error('No target with given id');
      let t;
      try {
        t = await chrome.tabs.get(tabId);
      } catch (e) {
        throw new Error('No target with given id');
      }
      return {
        targetInfo: {
          targetId: String(t.id),
          type: 'page',
          title: t.title || '',
          url: t.url || '',
          attached: attachedTabs.has(t.id),
        },
      };
    }

    case 'Target.createTarget': {
      const url = assertAllowedNavUrl(params.url || 'about:blank');
      const groupTitle = normalizeGroupTitle(params.cuaGroup);
      let tab = null;
      if (params.newWindow) {
        const opts = params.background ? { url, state: 'minimized' } : { url, focused: true };
        const win = await chrome.windows.create(opts);
        tab = win && win.tabs && win.tabs[0];
      } else {
        const targetWin = await pickAgentWindow(groupTitle);
        if (targetWin && targetWin.id != null) {
          tab = await chrome.tabs.create({ url, active: !params.background, windowId: targetWin.id });
        } else {
          const opts = params.background ? { url, state: 'minimized' } : { url, focused: true };
          const win = await chrome.windows.create(opts);
          tab = win && win.tabs && win.tabs[0];
        }
      }
      if (!tab || tab.id == null) throw new Error('createTarget returned no tab');
      await markOpened(tab.id);
      if (!params.newWindow && params.background) {
        await groupAgentTab(tab, groupTitle);
      }
      return { targetId: String(tab.id) };
    }

    case 'Cua.setTabGroup': {
      const tabId = Number(params.targetId);
      if (!Number.isFinite(tabId)) return { ok: false };
      await loadGroupState();
      const title = normalizeGroupTitle(params.group);
      attachedGroupByTab.set(tabId, title);
      if (title !== FALLBACK_GROUP_TITLE) lastSessionGroup = title;
      persistGroupState();
      if (params.move) {
        const set = await getOpenedSet();
        if (set.has(tabId)) {
          const tab = await chrome.tabs.get(tabId).catch(() => null);
          if (tab) await groupAgentTab(tab, title);
        }
      }
      return { ok: true };
    }

    case 'Cua.reloadExtension': {
      setTimeout(() => chrome.runtime.reload(), 50);
      return { ok: true };
    }

    case 'Target.closeTarget': {
      const tabId = Number(params.targetId);
      const set = await getOpenedSet();
      if (!set.has(tabId)) {
        throw new Error('this is one of your own tabs; cua-mcp closes only the tabs it opened');
      }
      const sid = attachedTabs.get(tabId);
      attachedTabs.delete(tabId);
      dropChildSessionsFor(tabId);
      // Remove the tab directly instead of blocking on chrome.debugger.detach against a busy SPA
      // renderer; Chrome automatically detaches the debugger when the tab closes.
      await chrome.tabs.remove(tabId).catch(() => {});
      await unmarkOpened(tabId);
      if (sid) emitDetached(sid);
      return { success: true };
    }

    case 'Target.attachToTarget': {
      const tabId = Number(params.targetId);
      if (!Number.isFinite(tabId)) throw new Error('No target with given id');
      return await serializeTabOp(tabId, async () => {
        try {
          await chrome.tabs.get(tabId);
        } catch (e) {
          throw new Error('No target with given id');
        }
        let sid = attachedTabs.get(tabId);
        if (!sid) {
          try {
            await chrome.debugger.attach({ tabId }, '1.3');
          } catch (e) {
            const msg = String(e && e.message ? e.message : e);
            if (!msg.includes('Another debugger is already attached')) throw e;
          }
          sid = 'tab:' + tabId + ':' + (++attachSeq);
          attachedTabs.set(tabId, sid);
        }
        return { sessionId: sid };
      });
    }

    case 'Target.detachFromTarget': {
      const parsed = parseTabSession(String(params.sessionId || ''));
      if (parsed) {
        return await serializeTabOp(parsed.tabId, async () => {
          if (attachedTabs.get(parsed.tabId) === parsed.sid) {
            attachedTabs.delete(parsed.tabId);
            dropChildSessionsFor(parsed.tabId);
            clearOverlay(parsed.tabId);
            await chrome.debugger.detach({ tabId: parsed.tabId }).catch(() => {});
          }
          emitDetached(parsed.sid);
          return {};
        });
      }
      return {};
    }

    case 'Browser.getWindowForTarget': {
      const tabId = Number(params.targetId);
      const tab = await chrome.tabs.get(tabId);
      const win = await chrome.windows.get(tab.windowId);
      return {
        windowId: win.id,
        bounds: {
          left: win.left ?? 0,
          top: win.top ?? 0,
          width: win.width ?? 1280,
          height: win.height ?? 900,
          windowState: win.state || 'normal',
        },
      };
    }

    case 'Browser.setDownloadBehavior': {
      return {};
    }

    case 'Browser.setWindowBounds': {
      const b = params.bounds || {};
      const upd = {};
      if (b.windowState) {
        upd.state = b.windowState;
      } else {
        if (typeof b.left === 'number') upd.left = Math.round(b.left);
        if (typeof b.top === 'number') upd.top = Math.round(b.top);
        if (typeof b.width === 'number') upd.width = Math.round(b.width);
        if (typeof b.height === 'number') upd.height = Math.round(b.height);
      }
      await chrome.windows.update(params.windowId, upd);
      return {};
    }

    default:
      throw new Error('unsupported browser CDP method: ' + method);
  }
}

async function handleMessage(msg) {
  if (!msg) return;
  if (msg.m === 'master_disconnected') {
    detachAllDebuggers();
    return;
  }
  if (msg.cdp) {
    const c = msg.cdp;
    const sendReply = (body) => {
      if (!port) return;
      try {
        port.postMessage({ cdp_reply: Object.assign({ id: c.id }, body) });
      } catch (e) {}
    };
    try {
      const result = await handleCdp(c.method, c.params || {}, c.sessionId || null);
      sendReply({ result });
    } catch (e) {
      sendReply({ error: { message: String(e && e.message ? e.message : e) } });
    }
    return;
  }
  if (typeof msg.id === 'undefined' || !msg.m) return;
  const reply = (body) => {
    if (!port) return;
    try {
      port.postMessage(Object.assign({ id: msg.id }, body));
    } catch (e) {}
  };
  try {
    const ok = await dispatch(msg.m, msg.p || {});
    reply({ ok });
  } catch (e) {
    reply({ err: String(e && e.message ? e.message : e) });
  }
}

function waitTabComplete(tabId, timeoutMs, expectTransition) {
  return new Promise((resolve) => {
    let done = false;
    let sawLoading = !expectTransition;
    const finish = () => {
      if (done) return;
      done = true;
      chrome.tabs.onUpdated.removeListener(onUpd);
      clearTimeout(timer);
      clearTimeout(grace);
      resolve();
    };
    const onUpd = (id, info) => {
      if (id !== tabId) return;
      if (info.status === 'loading') sawLoading = true;
      if (info.status === 'complete' && sawLoading) finish();
    };
    chrome.tabs.onUpdated.addListener(onUpd);
    const timer = setTimeout(finish, timeoutMs);
    // Same-document hash/no-op navigation may never fire 'loading'; settle quickly if so.
    const grace = expectTransition ? setTimeout(() => { if (!sawLoading) finish(); }, 600) : null;
    if (!expectTransition) {
      chrome.tabs.get(tabId).then((t) => {
        if (t && t.status === 'complete' && t.url && t.url !== 'about:blank') finish();
      }).catch(finish);
    }
  });
}

async function ensureAgent(tabId) {
  await chrome.scripting.executeScript({
    target: { tabId },
    files: ['agent.js'],
    world: 'ISOLATED',
  });
}

async function callAgent(tabId, fn, args) {
  await ensureAgent(tabId);
  const res = await chrome.scripting.executeScript({
    target: { tabId },
    world: 'ISOLATED',
    func: async (name, callArgs) => {
      try {
        if (!window.__cua || typeof window.__cua[name] !== 'function') {
          return { __cua_err: 'page agent missing ' + name };
        }
        return await window.__cua[name](...callArgs);
      } catch (e) {
        return { __cua_err: String(e && e.message ? e.message : e) };
      }
    },
    args: [fn, args || []],
  });
  if (!res || !res.length) throw new Error('script returned no result');
  const val = res[0].result;
  if (val && typeof val === 'object' && val.__cua_err) throw new Error(val.__cua_err);
  return val;
}

async function dispatch(m, p) {
  switch (m) {
    case 'ping':
      return 'pong';

    case 'reload_extension': {
      setTimeout(() => chrome.runtime.reload(), 50);
      return true;
    }

    case 'list': {
      const tabs = await chrome.tabs.query({});
      const f = p.filter ? String(p.filter).toLowerCase() : null;
      return tabs
        .filter((t) => t.id != null && t.url && !t.url.startsWith('devtools://'))
        .map((t) => ({ handle: String(t.id), title: t.title || '', app: t.url || '' }))
        .filter((t) => !f || t.title.toLowerCase().includes(f) || t.app.toLowerCase().includes(f));
    }

    case 'alive': {
      const tabId = Number(p.h);
      if (!Number.isFinite(tabId)) return false;
      try {
        await chrome.tabs.get(tabId);
        return true;
      } catch (e) {
        return false;
      }
    }

    case 'open_url': {
      const url = assertAllowedNavUrl(p.url);
      const groupTitle = normalizeGroupTitle(p.group);
      const targetWin = await pickAgentWindow(groupTitle);
      const createOpts = targetWin && targetWin.id != null ? { url, active: false, windowId: targetWin.id } : { url, active: false };
      const tab = await chrome.tabs.create(createOpts);
      await markOpened(tab.id);
      await groupAgentTab(tab, groupTitle);
      await waitTabComplete(tab.id, 15000, false);
      const cur = await chrome.tabs.get(tab.id);
      return { handle: String(cur.id), title: cur.title || '', app: cur.url || url };
    }

    case 'set_tab_group': {
      const tabId = Number(p.h);
      if (!Number.isFinite(tabId)) return false;
      await loadGroupState();
      const title = normalizeGroupTitle(p.group);
      attachedGroupByTab.set(tabId, title);
      if (title !== FALLBACK_GROUP_TITLE) lastSessionGroup = title;
      persistGroupState();
      if (p.move) {
        const set = await getOpenedSet();
        if (set.has(tabId)) {
          const tab = await chrome.tabs.get(tabId).catch(() => null);
          if (tab) await groupAgentTab(tab, title);
        }
      }
      return true;
    }

    case 'close': {
      const tabId = Number(p.h);
      const set = await getOpenedSet();
      if (!set.has(tabId)) {
        throw new Error('this is one of your own tabs; cua-mcp closes only the tabs it opened');
      }
      await chrome.tabs.remove(tabId);
      await unmarkOpened(tabId);
      return true;
    }

    case 'navigate': {
      const tabId = Number(p.h);
      const raw = String(p.url || '').trim();
      const cmd = raw.toLowerCase();
      const targetUrl = cmd === 'back' || cmd === 'forward' || cmd === 'reload' ? null : assertAllowedNavUrl(raw);
      const waiter = waitTabComplete(tabId, 15000, true);
      if (cmd === 'back') await chrome.tabs.goBack(tabId);
      else if (cmd === 'forward') await chrome.tabs.goForward(tabId);
      else if (cmd === 'reload') await chrome.tabs.reload(tabId);
      else await chrome.tabs.update(tabId, { url: targetUrl });
      await waiter;
      return true;
    }

    case 'call': {
      const tabId = Number(p.h);
      return await callAgent(tabId, p.fn, p.args);
    }

    case 'capture': {
      const tabId = Number(p.h);
      const tab = await chrome.tabs.get(tabId);
      if (!tab.active) {
        throw new Error(
          'BACKGROUND_TAB: this tab of your browser is in the background, and the browser does not draw background tabs'
        );
      }
      const win = await chrome.windows.get(tab.windowId).catch(() => null);
      if (win && win.state === 'minimized') {
        throw new Error('BACKGROUND_TAB: the browser window is minimized');
      }
      try {
        const dataUrl = await chrome.tabs.captureVisibleTab(tab.windowId, { format: 'png' });
        const idx = dataUrl.indexOf(',');
        return { png: idx >= 0 ? dataUrl.slice(idx + 1) : dataUrl };
      } catch (e) {
        throw new Error('BACKGROUND_TAB: captureVisibleTab unavailable (' + String(e && e.message ? e.message : e) + ')');
      }
    }

    case 'net_list': {
      const tabId = Number(p.h);
      const f = p.filter ? String(p.filter).toLowerCase() : null;
      const rows = (netByTab.get(tabId) || []).filter(
        (e) => !f || e.url.toLowerCase().includes(f) || e.kind.toLowerCase().includes(f)
      );
      return rows.slice(-40);
    }

    case 'net_fetch': {
      const tabId = Number(p.h);
      if (p.headers != null && (typeof p.headers !== 'object' || Array.isArray(p.headers))) {
        throw new Error('headers must be a JSON object');
      }
      await ensureAgent(tabId);
      const res = await chrome.scripting.executeScript({
        target: { tabId },
        world: 'ISOLATED',
        func: async (url, method, headers, body) => {
          try {
            const init = { method, headers: headers || {}, credentials: 'include', redirect: 'manual' };
            if (body && method !== 'GET' && method !== 'HEAD') init.body = body;
            const r = await fetch(url, init);
            if (r.type === 'opaqueredirect' || (r.status >= 300 && r.status < 400)) {
              const loc = r.headers.get('location') || '';
              return { __cua_err: 'fetch redirected' + (loc ? ' to ' + loc : '') + ' (redirect following is disabled to enforce net_allowlist)' };
            }
            if (r.type === 'opaque' || !r.url) {
              return { __cua_err: 'fetch returned an opaque or URL-less response' };
            }
            const t = await r.text();
            return { status: r.status, url: r.url, type: r.headers.get('content-type') || '', body: t.slice(0, 20000), len: t.length };
          } catch (e) {
            return { __cua_err: String(e && e.message ? e.message : e) };
          }
        },
        args: [p.url, p.method || 'GET', p.headers || {}, p.body || ''],
      });
      if (!res || !res.length) throw new Error('fetch returned no result');
      const val = res[0].result;
      if (val && typeof val === 'object' && val.__cua_err) throw new Error(val.__cua_err);
      return val;
    }

    case 'export_session': {
      const tabId = Number(p.h);
      const tab = await chrome.tabs.get(tabId);
      if (!tab.url || (!tab.url.startsWith('http://') && !tab.url.startsWith('https://'))) {
        throw new Error('tab has no http(s) url to sync');
      }
      const cookies = await chrome.cookies.getAll({ url: tab.url });
      const storage = await callAgent(tabId, 'exportStorage', []);
      return {
        url: tab.url,
        origin: storage.origin || new URL(tab.url).origin,
        ua: storage.ua || navigator.userAgent,
        vw: storage.vw || 0,
        vh: storage.vh || 0,
        dpr: storage.dpr || 1,
        local: storage.local || [],
        session: storage.session || [],
        cookies: cookies.map((c) => ({
          name: c.name,
          value: c.value,
          domain: c.hostOnly ? '' : c.domain,
          path: c.path,
          secure: !!c.secure,
          httpOnly: !!c.httpOnly,
          sameSite: c.sameSite || 'unspecified',
          expirationDate: typeof c.expirationDate === 'number' ? c.expirationDate : null,
        })),
      };
    }

    case 'page_url': {
      const tabId = Number(p.h);
      const tab = await chrome.tabs.get(tabId);
      return tab.url || '';
    }

    default:
      throw new Error('unknown bridge method ' + m);
  }
}

connect();
