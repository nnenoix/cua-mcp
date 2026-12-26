// cua-mcp MV3 bridge: connects to the local cua-mcp native host over chrome.runtime.connectNative
// and tunnels full CDP via chrome.debugger with zero Allow dialogs and zero open TCP ports.

const HOST = 'com.cua_mcp.bridge';
const NET_KEEP = 300;
const FALLBACK_GROUP_TITLE = 'Agent';
const SESSION_GROUP_COLORS = ['purple', 'blue', 'cyan', 'green', 'orange', 'pink', 'yellow', 'red'];

let port = null;
let masterGeneration = 0;
let masterConnected = false;
let currentMasterId = '';
let lastKnownMasterId = '';
let reconnectTimer = null;
let reconnectDelay = 250;
let heartbeatTimer = null;
let openedPromise = null;
let groupChain = Promise.resolve();
let runningGroup = null;
let cleanupRunning = null;
const netByTab = new Map();
let netSeq = 0;
const attachedTabs = new Map();
let attachSeq = 0;
const tabOpChain = new Map();
const openShots = new Map();
const captureChain = new Map();
const captureTimers = new Set();

const childSessionToTab = new Map();
const activeTabByWindow = new Map();
const prevActiveTabByWindow = new Map();
const groupByTab = new Map();
const groupEpochByTab = new Map();
let groupEpochs = 0;
const attachedGroupByTab = new Map();
const agentGroupIds = new Set();
const recentUngroupedTabs = new Map();
const tabMasterId = new Map();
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

function withTimeout(promise, ms, label) {
  let timer;
  const late = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${label}: timed out after ${ms}ms`)), ms);
  });
  return Promise.race([promise, late]).finally(() => clearTimeout(timer));
}

const SETUP_METHOD = /^(\w+\.(enable|disable)|Page\.(getFrameTree|createIsolatedWorld|setInterceptFileChooserDialog|setWebLifecycleState)|Target\.setAutoAttach|Emulation\..+)$/;
const LONG_METHOD = /^(Page\.(navigate|navigateToHistoryEntry|reload)|Runtime\.(evaluate|callFunctionOn))$/;

// `waitMs` is how long the caller waits. The reply has to leave a little earlier to reach it.
// Must reach chrome.debugger.sendCommand without awaiting: callers rely on the order of commands.
function sendCommand(target, method, params, waitMs) {
  let ms = SETUP_METHOD.test(method) ? 4000 : LONG_METHOD.test(method) ? 65000 : 10000;
  if (waitMs > 0) ms = SETUP_METHOD.test(method) ? Math.min(ms, waitMs) : waitMs;
  if (method === 'Page.captureScreenshot') return captureTab(target, params, Math.max((waitMs > 0 ? waitMs : 4000) - 50, 50));
  return withTimeout(chrome.debugger.sendCommand(target, method, params), Math.max(ms - 50, 50), method);
}

function shoot(target, params) {
  const shot = chrome.debugger.sendCommand(target, 'Page.captureScreenshot', params);
  const open = openShots.get(target.tabId) || new Set();
  openShots.set(target.tabId, open.add(shot));
  const done = () => {
    open.delete(shot);
    if (open.size === 0 && openShots.get(target.tabId) === open) openShots.delete(target.tabId);
  };
  shot.then(done, done);
  return shot;
}

function shotsSettled(tabId, ms) {
  return withTimeout(Promise.allSettled(openShots.get(tabId) || []), ms, 'capture');
}

// Chrome resizes the page for each capture, so captures with other params must not overlap.
function captureTab(target, params, ms) {
  const until = Date.now() + ms;
  const generation = masterGeneration;
  const session = attachedTabs.get(target.tabId);
  const live = () => generation === masterGeneration
    && !!session
    && attachedTabs.get(target.tabId) === session
    && (!target.sessionId || childSessionToTab.get(target.sessionId) === target.tabId);
  const run = (captureChain.get(target.tabId) || Promise.resolve()).then(() => captureNext(target, params, until, live));
  const done = run.then(() => {}, () => {});
  captureChain.set(target.tabId, done);
  done.then(() => {
    if (captureChain.get(target.tabId) === done) captureChain.delete(target.tabId);
  });
  return run;
}

// An inactive tab can miss the one frame a capture waits for; asking again makes Chrome draw another.
async function captureNext(target, params, until, live) {
  if (!live()) throw new Error('the tab was closed');
  if (openShots.has(target.tabId)) {
    await shotsSettled(target.tabId, Math.min(1000, Math.max(until - Date.now(), 50))).catch(() => {
      throw new Error('BACKGROUND_TAB: Chrome has not drawn this tab since an earlier capture');
    });
    if (!live()) throw new Error('the tab was closed');
  }
  if (Date.now() >= until) throw new Error('Page.captureScreenshot: timed out behind an earlier capture');
  let timer = null, pending = 0, settled = false;
  const stopTimer = () => {
    if (timer != null) {
      clearTimeout(timer);
      captureTimers.delete(timer);
      timer = null;
    }
  };
  const drawn = new Promise((resolve, reject) => {
    const ask = () => {
      stopTimer();
      if (settled) return;
      if (!live()) {
        if (pending === 0) reject(new Error('the tab was closed'));
        return;
      }
      pending++;
      shoot(target, params).then(
        (res) => {
          settled = true;
          stopTimer();
          resolve(res);
        },
        (e) => {
          if (--pending === 0 && !settled) {
            stopTimer();
            reject(e);
          }
        },
      );
      if (!settled && live()) {
        timer = setTimeout(ask, 350);
        captureTimers.add(timer);
      }
    };
    ask();
  });
  try {
    // Shots still open after the first answer are left to the next capture, which waits for them.
    return await withTimeout(drawn, Math.max(until - Date.now(), 50), 'Page.captureScreenshot');
  } finally {
    settled = true;
    stopTimer();
  }
}

function serializeTabOp(tabId, fn) {
  const prev = tabOpChain.get(tabId) || Promise.resolve();
  const next = prev.then(fn, fn);
  tabOpChain.set(tabId, next);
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
  if (cleaned.length <= 36) return cleaned;
  const chars = Array.from(cleaned);
  return chars.length > 36 ? chars.slice(0, 35).join('').trimEnd() + '…' : cleaned;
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

let reloadCarryPromise = null;
function restoreReloadCarryover() {
  return reloadCarryPromise ??= (async () => {
    try {
      const existing = await chrome.storage.session.get(['openedByUs', 'groupState', 'lastMasterId']);
      const hasSession = existing && (Array.isArray(existing.openedByUs) || existing.groupState || existing.lastMasterId);
      if (hasSession) {
        if (chrome.storage.local && typeof chrome.storage.local.remove === 'function') {
          await chrome.storage.local.remove('reloadCarryover').catch(() => {});
        }
        return;
      }
      if (!chrome.storage.local || typeof chrome.storage.local.get !== 'function') return;
      const got = await chrome.storage.local.get('reloadCarryover');
      const snap = got && got.reloadCarryover;
      if (!snap) return;
      if (typeof chrome.storage.local.remove === 'function') {
        await chrome.storage.local.remove('reloadCarryover').catch(() => {});
      }
      if (typeof snap.at !== 'number' || Date.now() - snap.at > 30000) return;
      const rawOpened = Array.isArray(snap.openedByUs) ? snap.openedByUs : null;
      let opened = rawOpened;
      let byId = null;
      if (chrome.tabs && typeof chrome.tabs.query === 'function') {
        const live = await chrome.tabs.query({}).catch(() => null);
        if (Array.isArray(live)) {
          byId = new Map(live.filter((t) => t && t.id != null).map((t) => [t.id, t.pendingUrl || t.url || '']));
        }
      }
      const urls = snap.urls && typeof snap.urls === 'object' ? snap.urls : null;
      const keepTab = (id) => !byId || (byId.has(id) && (!urls || urls[id] === undefined || byId.get(id) === urls[id]));
      if (opened) opened = opened.filter(keepTab);
      const keepOpened = opened ? new Set(opened) : null;
      const wasOpened = rawOpened ? new Set(rawOpened) : null;
      const patch = {};
      if (opened) patch.openedByUs = opened;
      if (snap.groupState && typeof snap.groupState === 'object') {
        const st = snap.groupState;
        const keepPair = (pair) => Array.isArray(pair) && (!keepOpened || keepOpened.has(pair[0]));
        const keepAttached = (pair) => Array.isArray(pair)
          && (wasOpened && wasOpened.has(pair[0]) ? (!keepOpened || keepOpened.has(pair[0])) : keepTab(pair[0]));
        patch.groupState = {
          byTab: Array.isArray(st.byTab) ? st.byTab.filter(keepPair) : [],
          attached: Array.isArray(st.attached) ? st.attached.filter(keepAttached) : [],
          masters: Array.isArray(st.masters) ? st.masters.filter(keepPair) : [],
          groupIds: Array.isArray(st.groupIds) ? st.groupIds : [],
          last: typeof st.last === 'string' ? st.last : '',
        };
      }
      if (typeof snap.lastMasterId === 'string' && snap.lastMasterId) patch.lastMasterId = snap.lastMasterId;
      if (Object.keys(patch).length > 0) await chrome.storage.session.set(patch);
    } catch (e) {}
  })();
}

async function scheduleExtensionReload() {
  try {
    const opened = await getOpenedSet();
    await loadGroupState();
    let prevId = lastKnownMasterId || currentMasterId;
    if (!prevId) {
      const data = await chrome.storage.session.get('lastMasterId').catch(() => null);
      if (data && typeof data.lastMasterId === 'string') prevId = data.lastMasterId;
    }
    let urls = null;
    if ((opened.size > 0 || attachedGroupByTab.size > 0) && chrome.tabs && typeof chrome.tabs.query === 'function') {
      const live = await chrome.tabs.query({}).catch(() => null);
      if (Array.isArray(live)) {
        urls = {};
        for (const t of live) {
          if (t && t.id != null && (opened.has(t.id) || attachedGroupByTab.has(t.id))) {
            urls[t.id] = t.pendingUrl || t.url || '';
          }
        }
      }
    }
    if (chrome.storage.local && typeof chrome.storage.local.set === 'function') {
      await chrome.storage.local.set({
        reloadCarryover: {
          at: Date.now(),
          openedByUs: Array.from(opened),
          urls,
          lastMasterId: prevId || '',
          groupState: {
            byTab: Array.from(groupByTab.entries()),
            attached: Array.from(attachedGroupByTab.entries()),
            masters: Array.from(tabMasterId.entries()),
            groupIds: Array.from(agentGroupIds),
            last: lastSessionGroup,
          },
        },
      });
    }
  } catch (e) {}
  setTimeout(() => chrome.runtime.reload(), 50);
}

function loadGroupState() {
  if (groupStatePromise) return groupStatePromise;
  groupStatePromise = (async () => {
    try {
      await restoreReloadCarryover();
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
        if (Array.isArray(st.masters)) {
          for (const pair of st.masters) {
            if (Array.isArray(pair) && Number.isFinite(pair[0]) && typeof pair[1] === 'string' && !tabMasterId.has(pair[0])) {
              tabMasterId.set(pair[0], pair[1]);
            }
          }
        }
        if (Array.isArray(st.groupIds)) {
          for (const gid of st.groupIds) {
            if (Number.isFinite(gid) && gid !== -1) agentGroupIds.add(gid);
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
          masters: Array.from(tabMasterId.entries()),
          groupIds: Array.from(agentGroupIds),
          last: lastSessionGroup,
        },
      })
      .catch(() => {});
  } catch (e) {}
}

let closedDuringStartup = new Set();
chrome.windows.onRemoved.addListener(windowId => {
  activeTabByWindow.delete(windowId);
  prevActiveTabByWindow.delete(windowId);
  closedDuringStartup?.add(windowId);
});

chrome.tabs.query({ active: true }).then((tabs) => {
  for (const t of tabs || []) {
    if (t.id == null || t.windowId == null || closedDuringStartup.has(t.windowId)) continue;
    if (!activeTabByWindow.has(t.windowId)) activeTabByWindow.set(t.windowId, t.id);
  }
}).catch(() => {}).finally(() => { closedDuringStartup = null; });

chrome.tabs.onActivated.addListener(({ tabId, windowId }) => {
  const cur = activeTabByWindow.get(windowId);
  if (cur != null && cur !== tabId) {
    prevActiveTabByWindow.set(windowId, cur);
  }
  activeTabByWindow.set(windowId, tabId);
  if (!port) connect();
});

// chrome.tabGroups.query reads a title as a pattern, and a title taken from a page may hold * or ?.
async function groupsTitled(title, where = {}) {
  const groups = await chrome.tabGroups.query(where);
  return (groups || []).filter((g) => g && g.title === title);
}

async function pickAgentWindow(groupTitle) {
  const wins = await chrome.windows.getAll({ populate: true, windowTypes: ['normal'] });
  if (!wins || wins.length === 0) return null;
  if (chrome.tabGroups) {
    const want = normalizeGroupTitle(groupTitle);
    try {
      const exact = await groupsTitled(want);
      if (exact.length > 0) {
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
  const epoch = groupEpoch(tab.id);
  // A removal or a newer grouping request may have superseded this queued operation.
  const current = () => groupByTab.get(tab.id) === title && groupEpoch(tab.id) === epoch;
  const run = async (deadline) => {
    try {
      await loadGroupState();
      if (!current()) return;
      persistGroupState();
      const fresh = await chrome.tabs.get(tab.id).catch(() => null);
      if (!fresh || fresh.id == null || fresh.windowId == null) return;
      if (chrome.windows && typeof chrome.windows.get === 'function') {
        const win = await chrome.windows.get(fresh.windowId).catch(() => null);
        if (win && win.type && win.type !== 'normal') {
          if (current()) {
            groupByTab.delete(tab.id);
            persistGroupState();
          }
          return;
        }
      }
      const groups = await groupsTitled(title, { windowId: fresh.windowId });
      if (!current() || Date.now() > deadline) return;
      if (groups.length > 0) {
        const primary = groups[0];
        if (primary && Number.isFinite(primary.id) && primary.id !== -1) {
          agentGroupIds.add(primary.id);
          persistGroupState();
        }
        if (fresh.groupId !== primary.id) {
          await groupTabs({ groupId: primary.id, tabIds: [fresh.id] });
          if (!current()) return;
        }
        // Consolidate duplicate open groups with the same title so emptied duplicates auto-delete.
        if (groups.length > 1 && typeof chrome.tabs.query === 'function') {
          const opened = await getOpenedSet();
          for (let i = 1; i < groups.length; i++) {
            const asked = groupEpochs;
            const dupTabs = await chrome.tabs.query({ windowId: fresh.windowId, groupId: groups[i].id }).catch(() => []);
            const wantGroup = (id) => (groupByTab.has(id) ? groupByTab.get(id) === title : groupEpoch(id) === 0);
            const movable = (dupTabs || []).filter((t) => t && t.id != null && opened.has(t.id) && wantGroup(t.id) && groupEpoch(t.id) <= asked).map((t) => t.id);
            if (movable.length > 0) {
              await groupTabs({ groupId: primary.id, tabIds: movable }).catch(() => {});
            }
          }
        }
      } else {
        const groupId = await groupTabs({
          createProperties: { windowId: fresh.windowId },
          tabIds: [fresh.id],
        });
        if (!current()) return;
        if (Number.isFinite(groupId) && groupId !== -1) {
          agentGroupIds.add(groupId);
          persistGroupState();
        }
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
  const step = async () => {
    const op = { tabId: tab.id, done: run(Date.now() + GROUP_STEP_MS) };
    runningGroup = op;
    // One tab Chrome does not answer for must not hold up the groups of all others.
    await withTimeout(op.done, GROUP_STEP_MS, 'tab group').catch(() => {});
    if (runningGroup === op) runningGroup = null;
  };
  groupChain = groupChain.then(step, step);
  return groupChain;
}

const GROUP_STEP_MS = 3000;

function groupsSettled(ms = GROUP_STEP_MS) {
  return withTimeout(groupChain, ms, 'tab groups').catch(() => {});
}

// The last ungroupTab of a tab, on one counter for all tabs; 0 when it was never ungrouped.
function groupEpoch(tabId) {
  return groupEpochByTab.get(tabId) || 0;
}

// Chrome may finish a move long after ungroupTab stopped waiting for it: put such a tab back out,
// unless a newer request has given it a group again.
async function groupTabs(options) {
  const before = options.tabIds.map(groupEpoch);
  const groupId = await chrome.tabs.group(options);
  for (const [i, id] of options.tabIds.entries()) {
    if (groupEpoch(id) !== before[i] && !groupByTab.has(id)) await chrome.tabs.ungroup(id).catch(() => {});
  }
  return groupId;
}

async function ungroupTab(tabId) {
  groupByTab.delete(tabId);
  groupEpochByTab.set(tabId, ++groupEpochs);
  // Only an operation on this very tab could put it back into a group.
  if (runningGroup && runningGroup.tabId === tabId) await withTimeout(runningGroup.done, 1000, 'tab group').catch(() => {});
  if (typeof chrome.tabs.ungroup === 'function') {
    await withTimeout(chrome.tabs.ungroup(tabId), 1000, 'ungroup').catch(() => {});
  }
}

// An "unsaved changes" question would bring this tab to the front and wait for the user.
async function disarmUnload(tabId) {
  if (!chrome.scripting || typeof chrome.scripting.executeScript !== 'function') return;
  await withTimeout(chrome.scripting.executeScript({
    target: { tabId, allFrames: true },
    injectImmediately: true,
    func: () => window.addEventListener('beforeunload', (e) => e.stopImmediatePropagation(), true),
  }), 500, 'disarm unload').catch(() => {});
}

async function removeTab(tabId, keep) {
  const removal = chrome.tabs.remove(tabId);
  try {
    await withTimeout(removal, 1500, 'close tab');
  } catch (e) {
    if (!/timed out/.test(String(e && e.message))) throw e;
    if (attachedTabs.has(tabId)) await sendCommand({ tabId }, 'Page.handleJavaScriptDialog', { accept: !keep() }, 1000).catch(() => {});
    await withTimeout(removal, 4000, 'close tab');
  }
}

function dropChildSessionsFor(tabId) {
  for (const [sid, tid] of childSessionToTab.entries()) {
    if (tid === tabId) childSessionToTab.delete(sid);
  }
}

function clearOverlay(tabId) {
  if (!chrome.scripting || typeof chrome.scripting.executeScript !== 'function') return;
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

const pendingNavigations = new Set();

function clearOrphanCleanupAlarm() {
  try {
    if (chrome.alarms && typeof chrome.alarms.clear === 'function') {
      const res = chrome.alarms.clear('cua-orphan-cleanup');
      if (res && typeof res.catch === 'function') res.catch(() => {});
    }
  } catch (e) {}
}

function scheduleOrphanCleanupAlarm() {
  try {
    if (chrome.alarms && typeof chrome.alarms.create === 'function') {
      chrome.alarms.create('cua-orphan-cleanup', { delayInMinutes: 0.5 });
    }
  } catch (e) {}
}

function disconnectMaster() {
  masterConnected = false;
  masterGeneration++;
  for (const cancel of pendingNavigations) cancel();
  for (const timer of captureTimers) clearTimeout(timer);
  captureTimers.clear();
  openShots.clear();
  captureChain.clear();
  const entries = Array.from(attachedTabs.entries());
  attachedTabs.clear();
  childSessionToTab.clear();
  for (const [tabId] of entries) {
    clearOverlay(tabId);
    // A reconnect must not attach while the previous master is still detaching this tab.
    serializeTabOp(tabId, () => withTimeout(chrome.debugger.detach({ tabId }), 2000, 'detach debugger')).catch(() => {});
  }
  scheduleOrphanCleanupAlarm();
}

async function forgetClosedTab(tabId) {
  const sid = attachedTabs.get(tabId);
  attachedTabs.delete(tabId);
  openShots.delete(tabId);
  captureChain.delete(tabId);
  dropChildSessionsFor(tabId);
  await unmarkOpened(tabId);
  const changed = groupByTab.delete(tabId) | attachedGroupByTab.delete(tabId);
  if (changed) persistGroupState();
  if (sid) emitDetached(sid);
}

// Undo an ungroupTab, unless the tab has been given a group since.
async function regroup(tabId, title) {
  if (title === undefined || groupByTab.has(tabId)) return;
  const tab = await chrome.tabs.get(tabId).catch(() => null);
  if (tab && !groupByTab.has(tabId)) groupAgentTab(tab, title);
}

// `keep` says whether the reason to close the tab has gone away meanwhile.
async function closeAgentTab(tabId, { preserveActive = false, ignoreMissing = false, keep = () => false } = {}) {
  const set = await getOpenedSet();
  if (!set.has(tabId)) {
    if (ignoreMissing) return false;
    throw new Error('this is one of your own tabs; cua-mcp closes only the tabs it opened');
  }
  await loadGroupState();
  if (preserveActive) {
    const tab = await chrome.tabs.get(tabId).catch(() => null);
    if (!tab) {
      await forgetClosedTab(tabId);
      return false;
    }
    if (tab.active) {
      const win = tab.windowId != null && chrome.windows && typeof chrome.windows.get === 'function'
        ? await chrome.windows.get(tab.windowId).catch(() => null)
        : null;
      if (!win || win.state !== 'minimized') {
        // Keep a tab the user is looking at, but ungroup it so Chrome deletes the Saved Tab Group.
        if (keep()) return false;
        pendingPopups.delete(tabId);
        const title = groupByTab.get(tabId);
        const changed = groupByTab.delete(tabId) | attachedGroupByTab.delete(tabId);
        if (changed) persistGroupState();
        await ungroupTab(tabId);
        if (keep()) await regroup(tabId, title);
        return false;
      }
    }
  }
  if (keep()) return false;
  pendingPopups.delete(tabId);
  const prevGroup = groupByTab.get(tabId);
  // Ungroup before remove so closing the last tab in a window deletes the Saved Tab Group via
  // RemovedLocally instead of triggering WillCloseAllTabs and leaking it as "Closed".
  await Promise.all([ungroupTab(tabId), disarmUnload(tabId)]);
  if (keep()) {
    await regroup(tabId, prevGroup);
    return false;
  }
  try {
    // Let Chrome detach on close. A rejected removal must leave the session usable for retry.
    await removeTab(tabId, keep);
  } catch (e) {
    if (ignoreMissing) {
      const stillThere = await chrome.tabs.get(tabId).catch(() => null);
      if (!stillThere) {
        await forgetClosedTab(tabId);
        return false;
      }
    }
    await regroup(tabId, prevGroup);
    if (ignoreMissing) return false;
    throw e;
  }
  await forgetClosedTab(tabId);
  return true;
}

async function closeAgentGroup(groupTitle) {
  await loadGroupState();
  await groupsSettled();
  const title = normalizeGroupTitle(groupTitle);
  const low = title.toLowerCase();
  const opened = await getOpenedSet();
  const targets = new Set();
  for (const [tid, g] of groupByTab.entries()) {
    if (g.toLowerCase() === low && opened.has(tid)) targets.add(tid);
  }
  for (const [tid, g] of attachedGroupByTab.entries()) {
    if (g.toLowerCase() === low && opened.has(tid)) targets.add(tid);
  }
  if (chrome.tabGroups && typeof chrome.tabGroups.query === 'function') {
    const groups = await groupsTitled(title).catch(() => []);
    for (const g of groups) {
      const tabs = await chrome.tabs.query({ groupId: g.id }).catch(() => []);
      for (const t of tabs || []) {
        if (t && t.id != null && opened.has(t.id)) targets.add(t.id);
      }
    }
  }
  let closed = 0;
  for (const tid of targets) {
    if (await closeAgentTab(tid, { preserveActive: true, ignoreMissing: true })) {
      closed++;
    }
  }
  let stateChanged = false;
  for (const [tid, g] of Array.from(attachedGroupByTab.entries())) {
    if (g.toLowerCase() === low) {
      attachedGroupByTab.delete(tid);
      stateChanged = true;
    }
  }
  if (lastSessionGroup && lastSessionGroup.toLowerCase() === low) {
    lastSessionGroup = '';
    stateChanged = true;
  }
  if (stateChanged) persistGroupState();
  return { closed };
}

async function cleanupOrphanedAgentTabs(excludeMasterId = null, closeUnowned = true, expectedGeneration = masterGeneration) {
  const caller = excludeMasterId ?? currentMasterId;
  // The alarm cleans up because no master is there; one that comes back decides about its tabs itself.
  const unattended = excludeMasterId == null && !masterConnected;
  const generation = expectedGeneration;
  const reclaimed = () => unattended
    ? (masterConnected || generation !== masterGeneration)
    : (generation !== masterGeneration || (excludeMasterId != null && currentMasterId !== excludeMasterId));
  if (reclaimed()) return { closed: 0 };
  if (cleanupRunning) {
    await cleanupRunning.catch(() => {});
  }
  if (reclaimed()) return { closed: 0 };
  const run = (async () => {
    await loadGroupState();
    const opened = await getOpenedSet();
    if (reclaimed()) return { closed: 0 };
    const targets = Array.from(opened).filter((tid) => {
      const owner = tabMasterId.get(tid);
      // Another master may have connected, and opened tabs, while this one waited.
      if (currentMasterId !== caller && owner === currentMasterId) return false;
      return excludeMasterId == null || (owner ? owner !== excludeMasterId : closeUnowned);
    });
    if (targets.length > 0) await groupsSettled();
    let closed = 0;
    for (const tid of targets) {
      if (reclaimed()) return { closed };
      if (await closeAgentTab(tid, { preserveActive: true, ignoreMissing: true, keep: reclaimed })) {
        closed++;
      } else if (excludeMasterId != null && opened.has(tid) && (await chrome.tabs.get(tid).catch(() => null))?.active) {
        // Left open for the user who is looking at it: the next hello must not close it behind them.
        tabMasterId.set(tid, excludeMasterId);
        persistGroupState();
      }
    }
    if (excludeMasterId == null && generation === masterGeneration && !reclaimed()) {
      let stateChanged = attachedGroupByTab.size > 0 || !!lastSessionGroup;
      attachedGroupByTab.clear();
      lastSessionGroup = '';
      if (stateChanged) persistGroupState();
    }
    return { closed };
  })();
  cleanupRunning = run;
  try {
    return await run;
  } finally {
    if (cleanupRunning === run) cleanupRunning = null;
  }
}

// Set while the state of the previous master is being dropped: what the new one sends next must come after that.
let masterReady = null;

async function handleMasterHello(masterId) {
  const nextId = typeof masterId === 'string' ? masterId.trim() : '';
  const generation = masterGeneration;
  masterConnected = true;
  clearOrphanCleanupAlarm();
  if (!nextId) return;
  currentMasterId = nextId;
  const adopting = adoptMaster(nextId, generation);
  const ready = masterReady = adopting.then(() => {}, () => {}).then(() => {
    if (masterReady === ready) masterReady = null;
  });
  const changed = await adopting;
  if (generation !== masterGeneration || currentMasterId !== nextId) return;
  // Every hello: a worker that died during a cleanup leaves tabs of an earlier master behind.
  await cleanupOrphanedAgentTabs(nextId, changed, generation);
}

// True when another master was here before; its tab groups are forgotten then.
async function adoptMaster(nextId, generation) {
  await restoreReloadCarryover();
  if (generation !== masterGeneration || currentMasterId !== nextId) return false;
  let prevId = lastKnownMasterId;
  if (!prevId) {
    try {
      const data = await chrome.storage.session.get('lastMasterId');
      if (data && typeof data.lastMasterId === 'string') prevId = data.lastMasterId;
    } catch (e) {}
  }
  if (generation !== masterGeneration || currentMasterId !== nextId) return false;
  lastKnownMasterId = nextId;
  try {
    await chrome.storage.session.set({ lastMasterId: nextId });
  } catch (e) {}
  await loadGroupState();
  if (generation !== masterGeneration || currentMasterId !== nextId) return false;
  const changed = !!prevId && prevId !== nextId;
  if (changed && (attachedGroupByTab.size > 0 || lastSessionGroup)) {
    attachedGroupByTab.clear();
    lastSessionGroup = '';
    persistGroupState();
  }
  return changed;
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
    openShots.delete(tabId);
    captureChain.delete(tabId);
    dropChildSessionsFor(tabId);
    clearOverlay(tabId);
    emitDetached(sid);
  });
}

function getOpenedSet() {
  // A concurrent tab event must not persist a partial set during worker startup.
  return openedPromise ??= (async () => {
    try {
      await restoreReloadCarryover();
      const { openedByUs } = await chrome.storage.session.get('openedByUs');
      if (Array.isArray(openedByUs)) return new Set(openedByUs);
    } catch (e) {}
    return new Set();
  })();
}

async function persistOpened(set) {
  try {
    await chrome.storage.session.set({ openedByUs: Array.from(set) });
  } catch (e) {}
}

async function markOpened(tabId, owner = currentMasterId) {
  if (owner) tabMasterId.set(tabId, owner);
  const set = await getOpenedSet();
  set.add(tabId);
  await persistOpened(set);
  heartbeat();
  await loadGroupState();
  if (tabMasterId.has(tabId)) persistGroupState();
}

// Claim the tab that `create` opens. When the master that asked for it left meanwhile, nobody learns of the
// tab, so it is closed again.
async function openOwned(create) {
  const generation = masterGeneration, owner = currentMasterId;
  const tab = await create();
  if (!tab || tab.id == null) throw new Error('the browser opened no tab');
  await markOpened(tab.id, owner);
  if (generation !== masterGeneration) {
    await closeAgentTab(tab.id, { ignoreMissing: true }).catch(() => {});
    throw new Error('master disconnected');
  }
  return tab;
}

async function unmarkOpened(tabId) {
  await loadGroupState();
  if (tabMasterId.delete(tabId)) persistGroupState();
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
    const generation = masterGeneration;
    const emit = (item) => {
      if (!port || generation !== masterGeneration) return;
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

function isNewTabUrl(raw) {
  const low = String(raw || '').trim().toLowerCase();
  return low === 'chrome://newtab/' || low === 'edge://newtab/' || low === 'about:newtab';
}

let pendingGroupUpdateListening = false;

function stopPendingGroupWatchIfIdle() {
  if (pendingGroupUpdateListening && recentUngroupedTabs.size === 0) {
    pendingGroupUpdateListening = false;
    try {
      chrome.tabs.onUpdated.removeListener(onPendingGroupUpdated);
    } catch (e) {}
  }
}

function unwatchPendingGroupTab(tabId) {
  const entry = recentUngroupedTabs.get(tabId);
  if (!entry) return;
  clearTimeout(entry.timer);
  recentUngroupedTabs.delete(tabId);
  stopPendingGroupWatchIfIdle();
}

function onPendingGroupUpdated(tabId, changeInfo, tab) {
  if (!changeInfo || changeInfo.groupId == null || changeInfo.groupId === -1) return;
  const entry = recentUngroupedTabs.get(tabId);
  if (!entry) return;
  unwatchPendingGroupTab(tabId);
  claimAgentGroupPopup(tab || { id: tabId, url: entry.url }, changeInfo.groupId).catch(() => {});
}

function watchPendingGroupTab(tab) {
  if (!tab || tab.id == null || agentGroupIds.size === 0) return;
  const url = tab.pendingUrl || tab.url || '';
  if (isNewTabUrl(url)) return;
  unwatchPendingGroupTab(tab.id);
  const timer = setTimeout(() => unwatchPendingGroupTab(tab.id), 3000);
  recentUngroupedTabs.set(tab.id, { url, timer });
  if (!pendingGroupUpdateListening) {
    pendingGroupUpdateListening = true;
    chrome.tabs.onUpdated.addListener(onPendingGroupUpdated);
  }
}

async function claimAgentGroupPopup(tab, groupId) {
  if (!tab || tab.id == null || !Number.isFinite(groupId) || groupId === -1) return;
  const tabId = tab.id;
  const seenActiveAtStart = tab.windowId != null ? activeTabByWindow.get(tab.windowId) : undefined;
  unwatchPendingGroupTab(tabId);
  const initialUrl = tab.pendingUrl || tab.url || '';
  if (isNewTabUrl(initialUrl)) return;
  pendingPopups.add(tabId);
  try {
    await loadGroupState();
    const opened = await getOpenedSet();
    if (opened.has(tabId)) return;
    let isAgentGroup = agentGroupIds.has(groupId);
    if (!isAgentGroup && typeof chrome.tabs.query === 'function') {
      const peers = await chrome.tabs.query({ groupId }).catch(() => []);
      const otherPeers = (peers || []).filter((t) => t && t.id != null && t.id !== tabId);
      if (otherPeers.length > 0 && otherPeers.every((t) => opened.has(t.id))) {
        isAgentGroup = true;
        agentGroupIds.add(groupId);
      }
    }
    if (!isAgentGroup) return;
    const fresh = await chrome.tabs.get(tabId).catch(() => null);
    if (!fresh || !pendingPopups.has(tabId)) return;
    if (isNewTabUrl(fresh.pendingUrl || fresh.url || '')) return;
    if (fresh.groupId != null && fresh.groupId !== -1 && fresh.groupId !== groupId) return;
    // The user may keep a tab of their own in this group: what it opens is theirs too.
    const openerId = fresh.openerTabId;
    if (openerId != null && !opened.has(openerId) && !attachedTabs.has(openerId)) {
      const opener = await chrome.tabs.get(openerId).catch(() => null);
      if (!pendingPopups.has(tabId) || (opener && opener.groupId === groupId)) return;
    }
    await markOpened(tabId);
    if (!pendingPopups.has(tabId)) return;
    if (fresh.active && fresh.windowId != null) {
      const cur = activeTabByWindow.get(fresh.windowId);
      const restore = cur === tabId
        ? prevActiveTabByWindow.get(fresh.windowId)
        : (cur != null && cur === seenActiveAtStart ? cur : null);
      if (restore != null && restore !== tabId) {
        await chrome.tabs.update(restore, { active: true }).catch(() => {});
      }
    }
    let title = '';
    if (chrome.tabGroups && typeof chrome.tabGroups.get === 'function') {
      const g = await chrome.tabGroups.get(groupId).catch(() => null);
      if (g && g.title && g.title.trim()) title = normalizeGroupTitle(g.title);
    }
    if (!title && typeof chrome.tabs.query === 'function') {
      const peers = await chrome.tabs.query({ groupId }).catch(() => []);
      for (const p of peers || []) {
        const gt = p && p.id != null ? groupByTab.get(p.id) : '';
        if (gt) { title = gt; break; }
      }
    }
    if (title && pendingPopups.has(tabId)) {
      groupByTab.set(tabId, title);
      persistGroupState();
    }
  } catch (e) {
  } finally {
    pendingPopups.delete(tabId);
  }
}

if (chrome.tabGroups && chrome.tabGroups.onRemoved && typeof chrome.tabGroups.onRemoved.addListener === 'function') {
  chrome.tabGroups.onRemoved.addListener((group) => {
    if (group && Number.isFinite(group.id) && agentGroupIds.delete(group.id)) {
      persistGroupState();
    }
  });
}

const pendingPopups = new Set();
async function handleNonAgentOpenerTab(tab) {
  // Background target="_blank" popups from an agent tab may arrive with openerTabId omitted
  // (rel="noopener") or pointing to Chrome's active tab, while still inheriting the agent groupId.
  if (tab.groupId != null && tab.groupId !== -1) {
    await claimAgentGroupPopup(tab, tab.groupId);
  } else if (!isNewTabUrl(tab.pendingUrl || tab.url || '')) {
    if (agentGroupIds.size > 0) watchPendingGroupTab(tab);
    await loadGroupState();
    if (agentGroupIds.size === 0) {
      unwatchPendingGroupTab(tab.id);
      return;
    }
    if (!recentUngroupedTabs.has(tab.id)) watchPendingGroupTab(tab);
    const fresh = await chrome.tabs.get(tab.id).catch(() => null);
    if (fresh && fresh.groupId != null && fresh.groupId !== -1) {
      await claimAgentGroupPopup(fresh, fresh.groupId);
    }
  }
}

chrome.tabs.onCreated.addListener(async (tab) => {
  if (!tab || tab.id == null) return;
  // Ctrl+T over an agent tab names that tab as the opener, but no page can open this address: it is the user's.
  if (isNewTabUrl(tab.pendingUrl || tab.url || '')) return;
  if (tab.openerTabId == null) {
    await handleNonAgentOpenerTab(tab);
    return;
  }
  pendingPopups.add(tab.id);
  try {
    const opened = await getOpenedSet();
    const fromAgentTab = opened.has(tab.openerTabId);
    const fromAttached = attachedTabs.has(tab.openerTabId);
    if (!fromAgentTab && !fromAttached) {
      pendingPopups.delete(tab.id);
      await handleNonAgentOpenerTab(tab);
      return;
    }
    const opener = await chrome.tabs.get(tab.openerTabId).catch(() => null);
    if (!fromAgentTab && opener && opener.active) {
      const win = await chrome.windows.get(opener.windowId).catch(() => null);
      if (win && win.focused) return;
    }
    // onRemoved may have already finished cleanup while we looked up the opener.
    if (!pendingPopups.has(tab.id)) return;
    await markOpened(tab.id);
    if (!pendingPopups.has(tab.id)) return;
    // The creation event may predate a user selection made while the opener was loading.
    if (tab.active && activeTabByWindow.get(tab.windowId) === tab.id && (!opener || !opener.active)) {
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
    if (!groupTitle && fromAgentTab && opener && opener.groupId === -1) {
      return;
    }
    if (!groupTitle) {
      groupTitle = lastSessionGroup || FALLBACK_GROUP_TITLE;
    }
    if (pendingPopups.has(tab.id)) await groupAgentTab(tab, groupTitle);
  } catch (e) {
  } finally {
    pendingPopups.delete(tab.id);
  }
});

chrome.tabs.onRemoved.addListener((tabId) => {
  pendingPopups.delete(tabId);
  unwatchPendingGroupTab(tabId);
  openShots.delete(tabId);
  groupEpochByTab.delete(tabId);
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

const profileKey = chrome.storage.local.get("profileKey").then(async ({profileKey}) => {
  if (profileKey) return profileKey;
  const id = crypto.randomUUID();
  await chrome.storage.local.set({profileKey: id});
  return id;
}).catch(() => '');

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
    disconnectMaster();
    scheduleReconnect();
  });
  const connected = port;
  profileKey.then(key => {
    if (connected === port) connected.postMessage({
      hello: { version: '0.4.1', browser: navigator.userAgent, cdp: !!chrome.debugger, profileKey: key },
    });
    getOpenedSet().then((set) => { if (set.size > 0) heartbeat(); });
  });
}

function scheduleReconnect() {
  if (reconnectTimer) return;
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    connect();
  }, reconnectDelay);
  reconnectDelay = 2000;
}

// Port traffic keeps Chrome from suspending this worker while the agent has tabs here.
function heartbeat() {
  if (heartbeatTimer) return;
  heartbeatTimer = setTimeout(async () => {
    heartbeatTimer = null;
    if (!port || (attachedTabs.size === 0 && (await getOpenedSet()).size === 0)) return;
    try {
      port?.postMessage({ type: 'ping' });
    } catch (e) {}
    heartbeat();
  }, 20000);
}

chrome.alarms.create('cua-keepalive', { periodInMinutes: 0.5 });
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === 'cua-keepalive' && !port) connect();
  if (alarm.name === 'cua-orphan-cleanup' && !masterConnected) {
    // The alarm that a starting worker sets would otherwise wake it every time for a tab the user keeps open.
    cleanupOrphanedAgentTabs(null).catch(() => {}).then(() => { if (!masterConnected) clearOrphanCleanupAlarm(); });
  }
});
chrome.runtime.onStartup.addListener(() => {
  if (chrome.storage.local && typeof chrome.storage.local.remove === 'function') {
    chrome.storage.local.remove('reloadCarryover').catch(() => {});
  }
  if (!port) connect();
});
chrome.runtime.onInstalled.addListener(() => { if (!port) connect(); });
chrome.windows.onFocusChanged.addListener(() => { if (!port) connect(); });

async function attachDebugger(tabId) {
  const attach = chrome.debugger.attach({ tabId }, '1.3');
  try {
    await withTimeout(attach, 4000, 'attach debugger');
  } catch (e) {
    // A late success would leave a debugger on the tab that nobody tracks. The tab's queue tells
    // whether a newer attach has meanwhile made the debugger its own.
    Promise.resolve(attach).then(() => serializeTabOp(tabId, async () => {
      if (!attachedTabs.has(tabId)) await withTimeout(chrome.debugger.detach({ tabId }), 2000, 'detach debugger');
    })).catch(() => {});
    throw e;
  }
}

async function handleCdp(method, params, sessionId, waitMs) {
  if (sessionId) {
    let target;
    if (sessionId.startsWith('tab:')) {
      const parsed = parseTabSession(sessionId);
      if (!parsed || attachedTabs.get(parsed.tabId) !== parsed.sid) throw new Error('the tab was closed');
      target = { tabId: parsed.tabId };
    } else {
      const tabId = childSessionToTab.get(sessionId);
      if (tabId == null || !attachedTabs.has(tabId)) throw new Error('the tab was closed');
      target = { tabId, sessionId };
    }
    if (method === 'Page.navigate') {
      const url = assertAllowedNavUrl(params.url);
      if (!target.sessionId && /^data:/i.test(url)) {
        // Chrome aborts it from chrome.debugger and drops it from chrome.tabs.update.
        throw new Error('Chrome does not let an extension load a data: URL in an existing tab; open it as a new one with target open_url');
      }
    }
    if (method === 'Cua.mouseBatch') {
      const originalSession = attachedTabs.get(target.tabId);
      const events = Array.isArray(params && params.events) ? params.events : [];
      const live = () => attachedTabs.get(target.tabId) === originalSession
        && (!target.sessionId || childSessionToTab.get(target.sessionId) === target.tabId);
      const dispatch = (ev) => {
        const { type, x, y, button, buttons, clickCount } = ev;
        const cmd = { type, x, y, button, buttons, clickCount };
        if (typeof ev.modifiers === 'number' && ev.modifiers !== 0) cmd.modifiers = ev.modifiers;
        return sendCommand(target, 'Input.dispatchMouseEvent', cmd);
      };
      let pressed = null;

      for (let i = 0; i < events.length; i++) {
        const ev = events[i];
        if (!live()) throw new Error('the tab was closed');
        const delayMs = typeof ev.delayMs === 'number' ? ev.delayMs : 0;
        if (ev.type === 'mousePressed') pressed = ev;
        if (ev.type === 'mouseReleased') pressed = null;
        // On inactive background tabs, Chrome aligns mouseMoved ACKs to the 1 Hz BeginMainFrame
        // throttle (1000ms per awaited move). Pipeline mouseMoved ahead of the last event, which
        // flushes the move queue, without 5-9s stalls. A busy page merges pipelined moves, so those
        // it must see one by one are marked `sync`.
        const sent = dispatch(ev);
        if (ev.type === 'mouseMoved' && !ev.sync && i + 1 < events.length) {
          sent.catch(() => {});
        } else {
          try {
            await sent;
          } catch (e) {
            // Chrome may still deliver a press that got no answer in time; never leave the button held.
            if (pressed && live()) {
              const release = events.slice(i + 1).find((x) => x.type === 'mouseReleased')
                || { ...pressed, type: 'mouseReleased', x: ev.x, y: ev.y, buttons: 0 };
              dispatch(release).catch(() => {});
            }
            throw e;
          }
        }
        if (delayMs > 0) {
          await new Promise((r) => setTimeout(r, Math.min(delayMs, 250)));
        }
      }
      return {};
    }
    const res = await sendCommand(target, method, params, waitMs);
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
      let createdNewWindow = false;
      const tab = await openOwned(async () => {
        const targetWin = params.newWindow ? null : await pickAgentWindow(groupTitle);
        if (targetWin && targetWin.id != null) {
          return await chrome.tabs.create({ url, active: !params.background, windowId: targetWin.id });
        }
        createdNewWindow = true;
        const opts = params.background ? { url, state: 'minimized' } : { url, focused: true };
        const win = await chrome.windows.create(opts);
        return win && win.tabs && win.tabs[0];
      });
      if (!createdNewWindow && params.background) {
        await withTimeout(groupAgentTab(tab, groupTitle), 2000, 'tab group').catch(() => {});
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

    case 'Cua.closeGroup': {
      return await closeAgentGroup(params.group);
    }

    case 'Cua.cleanupAgentTabs': {
      return await cleanupOrphanedAgentTabs(null);
    }

    case 'Cua.reloadExtension': {
      await scheduleExtensionReload();
      return { ok: true };
    }

    case 'Target.closeTarget': {
      const tabId = Number(params.targetId);
      await closeAgentTab(tabId);
      return { success: true };
    }

    case 'Target.attachToTarget': {
      const generation = masterGeneration;
      const tabId = Number(params.targetId);
      if (!Number.isFinite(tabId)) throw new Error('No target with given id');
      return await serializeTabOp(tabId, async () => {
        try {
          await chrome.tabs.get(tabId);
        } catch (e) {
          throw new Error('No target with given id');
        }
        if (generation !== masterGeneration) throw new Error('master disconnected');
        let sid = attachedTabs.get(tabId);
        if (!sid) {
          const taken = (e) => /already attached/i.test(String(e && e.message ? e.message : e));
          try {
            await attachDebugger(tabId);
          } catch (e) {
            if (!taken(e)) throw e;
            // Chrome says this about our own debugger, left from before a worker restart. Its child
            // sessions and paused requests are unknown now, so start it clean.
            await withTimeout(chrome.debugger.detach({ tabId }), 2000, 'detach debugger').catch(() => {});
            await attachDebugger(tabId).catch((again) => {
              throw taken(again) ? new Error('DevTools or another debugger is open on this tab') : again;
            });
          }
          // Disconnect cleanup only sees tabs already in attachedTabs. Finish cleanup
          // here while the next master’s attach is still queued behind this operation.
          if (generation !== masterGeneration) {
            await withTimeout(chrome.debugger.detach({ tabId }), 2000, 'detach debugger').catch(() => {});
            throw new Error('master disconnected');
          }
          sid = 'tab:' + tabId + ':' + (++attachSeq);
          attachedTabs.set(tabId, sid);
          openShots.delete(tabId);
          heartbeat();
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
            openShots.delete(parsed.tabId);
            captureChain.delete(parsed.tabId);
            dropChildSessionsFor(parsed.tabId);
            clearOverlay(parsed.tabId);
            await withTimeout(chrome.debugger.detach({ tabId: parsed.tabId }), 2000, 'detach debugger').catch(() => {});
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
  if (!msg || msg.type === 'pong') return;
  reconnectDelay = 250;
  if (msg.m === 'master_disconnected') {
    disconnectMaster();
    return;
  }
  if (msg.m === 'master_hello') {
    await handleMasterHello(msg.masterId);
    return;
  }
  masterConnected = true;
  clearOrphanCleanupAlarm();
  // The native host can reconnect to a new master on the same port, reusing request IDs.
  const generation = masterGeneration;
  if (masterReady) {
    await masterReady;
    if (generation !== masterGeneration) return;
  }
  if (msg.cdp) {
    const c = msg.cdp;
    const sendReply = (body) => {
      if (!port || generation !== masterGeneration) return;
      try {
        port.postMessage({ cdp_reply: Object.assign({ id: c.id }, body) });
      } catch (e) {}
    };
    try {
      const result = await handleCdp(c.method, c.params || {}, c.sessionId || null, msg.timeoutMs);
      sendReply({ result });
    } catch (e) {
      sendReply({ error: { message: String(e && e.message ? e.message : e) } });
    }
    return;
  }
  if (typeof msg.id === 'undefined' || !msg.m) return;
  const reply = (body) => {
    if (!port || generation !== masterGeneration) return;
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

async function waitTabComplete(tabId, timeoutMs, navigate) {
  return new Promise((resolve, reject) => {
    let done = false;
    let sawLoading = !navigate;
    let accepted = !navigate;
    let loaded = false;
    const finish = (error) => {
      if (done) return;
      done = true;
      pendingNavigations.delete(cancel);
      chrome.tabs.onUpdated.removeListener(onUpd);
      chrome.tabs.onRemoved.removeListener(onRemoved);
      clearTimeout(timer);
      clearTimeout(grace);
      if (error) reject(error);
      else resolve();
    };
    const cancel = () => finish(new Error('master disconnected'));
    const fail = err => finish(err || new Error('navigation failed'));
    const complete = () => {
      loaded = true;
      if (accepted) finish();
    };
    const onUpd = (id, info) => {
      if (id !== tabId) return;
      if (info.status === 'loading') sawLoading = true;
      if (info.status === 'complete' && sawLoading) complete();
    };
    const onRemoved = id => {
      if (id === tabId) finish(new Error('the tab was closed'));
    };
    chrome.tabs.onUpdated.addListener(onUpd);
    chrome.tabs.onRemoved.addListener(onRemoved);
    const timer = setTimeout(() => finish(accepted ? null : new Error('navigation timed out')), timeoutMs);
    // Same-document hash/no-op navigation may never fire 'loading'; settle quickly if so.
    const grace = navigate ? setTimeout(() => { if (!sawLoading) complete(); }, 600) : null;
    pendingNavigations.add(cancel);
    try {
      if (navigate) {
        // A load event may precede Chrome accepting or rejecting the navigation.
        Promise.resolve(navigate()).then(() => {
          accepted = true;
          if (loaded) finish();
        }, fail);
      } else {
        chrome.tabs.get(tabId).then((t) => {
          if (t && t.status === 'complete' && t.url && t.url !== 'about:blank') finish();
        }).catch(() => finish());
      }
    } catch (e) {
      fail(e);
    }
  });
}

async function ensureAgent(tabId, target = { tabId }) {
  await chrome.scripting.executeScript({
    target,
    files: ['agent.js'],
    world: 'ISOLATED',
  });
}

async function callAgent(tabId, fn, args, frame) {
  const target = fn === 'parse' ? { tabId, allFrames: true }
    : frame == null ? { tabId } : { tabId, frameIds: [Number(frame)] };
  await ensureAgent(tabId, target);
  const res = await chrome.scripting.executeScript({
    target,
    world: 'ISOLATED',
    func: async (name, callArgs) => {
      try {
        // roots() in the parent already includes directly accessible frames.
        if (name === 'parse' && window.parent && window.parent !== window) {
          try { if (window.parent.document) return null; } catch {}
        }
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
  if (fn === 'parse') {
    const sorted = [...res].sort((a, b) => (a.frameId ?? 0) - (b.frameId ?? 0));
    const top = sorted.find(r => (r.frameId ?? 0) === 0) || sorted[0];
    if (top?.result && typeof top.result === 'object' && top.result.__cua_err) {
      throw new Error(top.result.__cua_err);
    }
    return sorted.filter(r => r.result && !r.result.__cua_err);
  }
  const val = res[0].result;
  if (val && typeof val === 'object' && val.__cua_err) throw new Error(val.__cua_err);
  return val;
}

async function dispatch(m, p) {
  switch (m) {
    case 'ping':
      return 'pong';

    case 'reload_extension': {
      await scheduleExtensionReload();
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
      let createdNewWindow = false;
      const tab = await openOwned(async () => {
        const targetWin = await pickAgentWindow(groupTitle);
        if (targetWin && targetWin.id != null) {
          return await chrome.tabs.create({ url, active: false, windowId: targetWin.id });
        }
        createdNewWindow = true;
        const win = await chrome.windows.create({ url, state: 'minimized' });
        return win && win.tabs && win.tabs[0];
      });
      if (!createdNewWindow) {
        await withTimeout(groupAgentTab(tab, groupTitle), 2000, 'tab group').catch(() => {});
      }
      await waitTabComplete(tab.id, 15000);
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

    case 'close_group': {
      return await closeAgentGroup(p.group);
    }

    case 'cleanup_agent_tabs': {
      return await cleanupOrphanedAgentTabs(null);
    }

    case 'close': {
      const tabId = Number(p.h);
      await closeAgentTab(tabId);
      return true;
    }

    case 'navigate': {
      const tabId = Number(p.h);
      const raw = String(p.url || '').trim();
      const cmd = raw.toLowerCase();
      const targetUrl = cmd === 'back' || cmd === 'forward' || cmd === 'reload' ? null : assertAllowedNavUrl(raw);
      await waitTabComplete(tabId, 15000, () => {
        if (cmd === 'back') return chrome.tabs.goBack(tabId);
        if (cmd === 'forward') return chrome.tabs.goForward(tabId);
        if (cmd === 'reload') return chrome.tabs.reload(tabId);
        return chrome.tabs.update(tabId, { url: targetUrl });
      });
      return true;
    }

    case 'parse':
      return callAgent(Number(p.h), 'parse', [p.query, true]);

    case 'call': {
      const tabId = Number(p.h);
      return await callAgent(tabId, p.fn, p.args, p.frame);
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
      // captureVisibleTab targets a window. Even a switch away and back invalidates its pixels.
      let switched = false;
      const onActivated = info => {
        if (info.windowId === tab.windowId && info.tabId !== tabId) switched = true;
      };
      const checkTab = async () => {
        const current = await chrome.tabs.get(tabId);
        if (switched || !current.active || current.windowId !== tab.windowId) throw new Error('active tab changed');
      };
      chrome.tabs.onActivated.addListener(onActivated);
      try {
        await checkTab();
        const dataUrl = await chrome.tabs.captureVisibleTab(tab.windowId, { format: 'png' });
        await checkTab();
        const idx = dataUrl.indexOf(',');
        return { png: idx >= 0 ? dataUrl.slice(idx + 1) : dataUrl };
      } catch (e) {
        throw new Error('BACKGROUND_TAB: captureVisibleTab unavailable (' + String(e && e.message ? e.message : e) + ')');
      } finally {
        chrome.tabs.onActivated.removeListener(onActivated);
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
            return { status: r.status, url: r.url, type: r.headers.get('content-type') || '', body: t.slice(0, t.codePointAt(19999) > 0xffff ? 19999 : 20000), len: t.length };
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
      // A navigation can finish between the tab lookup and the isolated-world read.
      const origin = new URL(tab.url).origin;
      if ((!storage.origin && !storage.url) || (storage.origin && storage.origin !== origin)
          || (storage.url && new URL(storage.url).origin !== origin)) {
        throw new Error('tab origin changed during session sync');
      }
      return {
        url: tab.url,
        origin,
        ua: storage.ua || navigator.userAgent,
        vw: storage.vw || 0,
        vh: storage.vh || 0,
        dpr: storage.dpr || 1,
        sx: storage.sx || 0,
        sy: storage.sy || 0,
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
// A worker that died without a disconnect event may have left tabs of a master that is gone too.
getOpenedSet().then((set) => { if (set.size > 0 && !masterConnected) scheduleOrphanCleanupAlarm(); });
