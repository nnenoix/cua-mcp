// cua-mcp page agent. Runs in an isolated world: shares the DOM with the page, not its globals.
(() => {
  if (window.__cua) return 'present';
  const tok = Math.random().toString(36).slice(2, 8);
  let seq = 0;
  let muts = 0;
  let structMuts = 0;
  let quietMuts = 0;
  const QUIET_ATTRS = new Set([
    'disabled', 'hidden', 'open', 'value', 'checked', 'selected', 'role', 'href', 'src', 'placeholder', 'readonly', 'required',
    'aria-expanded', 'aria-selected', 'aria-checked', 'aria-disabled', 'aria-hidden', 'aria-busy', 'aria-label', 'aria-pressed', 'aria-current', 'aria-valuenow',
  ]);
  const keyOf = new WeakMap();
  const byKey = new Map();
  const isOverlayNode = (n) => {
    let cur = n;
    while (cur) {
      if (cur.nodeType === 1 && cur.hasAttribute && cur.hasAttribute('data-cua-overlay')) return true;
      cur = cur.parentNode;
    }
    return false;
  };
  const isOverlayRec = (r) => {
    if (isOverlayNode(r.target)) return true;
    if (r.type === 'childList') {
      const nodes = [];
      for (const n of r.addedNodes) nodes.push(n);
      for (const n of r.removedNodes) nodes.push(n);
      if (nodes.length > 0 && nodes.every(isOverlayNode)) return true;
    }
    return false;
  };
  const SEL = 'a[href],button,input,select,textarea,summary,[role],[tabindex],[contenteditable=""],[contenteditable="true"],[onclick],.rc-imageselect-tile,.task-image';
  const hotRate = new WeakMap();
  const isAmbientHot = (r) => {
    const t = r.target;
    if (!t) return false;
    const host = t.nodeType === 3 ? (t.parentNode || t) : t;
    const now = performance.now();
    let st = hotRate.get(host);
    if (!st || now - st.t0 > 500) {
      st = { t0: now, n: 1, hotUntil: st && st.hotUntil > now ? st.hotUntil : 0 };
      hotRate.set(host, st);
    } else {
      st.n++;
      if (st.n >= 6) st.hotUntil = now + 900;
    }
    if (st.hotUntil <= now) return false;
    if (r.type === 'childList') {
      for (const n of r.addedNodes) {
        if (n.nodeType === 1 && n.matches && (n.matches(SEL) || n.querySelector(SEL))) return false;
      }
      for (const n of r.removedNodes) {
        if (n.nodeType === 1 && n.matches && (n.matches(SEL) || n.querySelector(SEL))) return false;
      }
    }
    return true;
  };
  const mo = new MutationObserver((recs) => {
    for (const r of recs) {
      if (isOverlayRec(r)) continue;
      muts++;
      const hot = isAmbientHot(r);
      if (r.type === 'childList') {
        if (!hot) {
          structMuts++;
          quietMuts++;
        }
      } else if (r.type === 'characterData') {
        if (!hot) quietMuts++;
      } else if (r.type === 'attributes' && QUIET_ATTRS.has(r.attributeName)) {
        if (!hot) quietMuts++;
      }
    }
  });
  // A document observer cannot see mutations underneath a shadow boundary.
  const observedRoots = new WeakSet();
  const observeRoot = root => {
    if (observedRoots.has(root)) return;
    try {
      mo.observe(root, { subtree: true, childList: true, attributes: true, characterData: true });
      observedRoots.add(root);
    } catch (e) {}
  };
  observeRoot(document);
  for (const ev of ['input', 'change', 'scroll']) document.addEventListener(ev, () => { muts++; quietMuts++; }, true);

  const key = (el) => {
    let k = keyOf.get(el);
    if (!k) {
      k = tok + ':' + (++seq);
      keyOf.set(el, k);
    }
    // A virtualized list can reinsert the same node after prune removed its reverse mapping.
    if (!byKey.has(k)) byKey.set(k, new WeakRef(el));
    return k;
  };
  const find = (k) => {
    const r = byKey.get(k);
    const el = r && r.deref();
    return el && el.isConnected ? el : null;
  };
  const prune = () => {
    if (byKey.size < 4000) return;
    for (const [k, r] of byKey) { const el = r.deref(); if (!el || !el.isConnected) byKey.delete(k); }
  };

  // A lone surrogate in a clipped CDP string makes the entire JSON reply unreadable by serde_json.
  const clipText = (s, limit) => s.length <= limit ? s : s.slice(0, s.codePointAt(limit - 1) > 0xffff ? limit - 1 : limit);
  const clean = (s) => (s || '').replace(/\s+/g, ' ').trim();
  const text = (el) => clean(el.innerText !== undefined ? el.innerText : el.textContent);

  const ROLE = {
    button: 'btn', link: 'link', checkbox: 'check', switch: 'switch', radio: 'radio', combobox: 'combo', listbox: 'combo',
    option: 'opt', tab: 'tab', menuitem: 'menu', menuitemcheckbox: 'menu', menuitemradio: 'menu', treeitem: 'item',
    textbox: 'input', searchbox: 'input', slider: 'slider', spinbutton: 'slider', gridcell: 'item', row: null,
  };
  const roleOf = (el) => {
    const r = clean(el.getAttribute('role')).split(' ')[0];
    if (r && r in ROLE) return ROLE[r];
    if (el.classList && (el.classList.contains('rc-imageselect-tile') || el.classList.contains('task-image'))) return 'btn';
    const tag = el.tagName;
    if (tag === 'A') return el.hasAttribute('href') ? 'link' : null;
    if (tag === 'BUTTON' || tag === 'SUMMARY') return 'btn';
    if (tag === 'SELECT') return 'combo';
    if (tag === 'TEXTAREA') return 'input';
    if (tag === 'INPUT') {
      const t = (el.getAttribute('type') || '').toLowerCase();
      if (t === 'hidden') return null;
      if (t === 'checkbox') return 'check';
      if (t === 'radio') return 'radio';
      if (t === 'range') return 'slider';
      if (['button', 'submit', 'reset', 'image', 'file', 'color'].includes(t)) return 'btn';
      return 'input';
    }
    if (el.isContentEditable) return 'input';
    if (el.hasAttribute('onclick') || (el.hasAttribute('tabindex') && el.tabIndex >= 0)) return 'click';
    return null;
  };
  const nameOf = (el, role) => {
    if (el.classList && el.classList.contains('rc-imageselect-tile')) {
      const tr = el.closest && el.closest('tr');
      const tbl = el.closest && el.closest('table');
      if (tr && tbl) {
        const ri = Array.from(tbl.querySelectorAll('tr')).indexOf(tr);
        const ci = Array.from(tr.children).indexOf(el);
        if (ri >= 0 && ci >= 0) return 'tile r' + (ri + 1) + 'c' + (ci + 1);
      }
      return 'tile';
    }
    if (el.classList && el.classList.contains('task-image')) {
      const root = el.getRootNode && el.getRootNode();
      const all = root && root.querySelectorAll ? Array.from(root.querySelectorAll('.task-image')) : [];
      const idx = all.indexOf(el);
      return idx >= 0 ? 'tile ' + (idx + 1) : 'tile';
    }
    const al = el.getAttribute('aria-label');
    if (al && al.trim()) return clean(al);
    const lb = el.getAttribute('aria-labelledby');
    if (lb) {
      const root = el.getRootNode();
      const t = clean(lb.split(/\s+/).map((id) => { const e = root.getElementById(id); return e ? text(e) : ''; }).join(' '));
      if (t) return t;
    }
    const tag = el.tagName;
    if (tag === 'INPUT') {
      const t = el.type;
      if (['button', 'submit', 'reset'].includes(t)) return clean(el.value) || t;
      if (t === 'image') return el.alt || el.title || 'image';
    }
    if (el.labels && el.labels.length) {
      const t = clean(Array.from(el.labels).map(text).join(' '));
      if (t) return t;
    }
    if (role !== 'input' && role !== 'combo') {
      const t = text(el);
      if (t) return clipText(t, 200);
    }
    const ph = el.getAttribute('placeholder');
    if (ph) return clean(ph);
    const ti = el.getAttribute('title');
    if (ti) return clean(ti);
    const img = el.querySelector && el.querySelector('img[alt]');
    if (img && img.alt) return clean(img.alt);
    const st = el.querySelector && el.querySelector('svg title');
    if (st) return clean(st.textContent);
    if (el.getAttribute('name')) return el.getAttribute('name');
    return '';
  };
  const valueOf = (el, role) => {
    const tag = el.tagName;
    if (tag === 'INPUT') {
      const t = el.type;
      if (t === 'password') return el.value ? '•••' : '';
      if (t === 'file') return el.files && el.files.length ? el.files[0].name : '';
      if (['checkbox', 'radio', 'button', 'submit', 'reset', 'image', 'color'].includes(t)) return null;
      return el.value;
    }
    if (tag === 'TEXTAREA') return el.value;
    if (tag === 'SELECT') { const o = el.selectedOptions && el.selectedOptions[0]; return o ? clean(o.textContent) : ''; }
    if (role === 'input' && el.isContentEditable) return clipText(text(el), 120);
    const vn = el.getAttribute('aria-valuenow');
    if (vn !== null) return el.getAttribute('aria-valuetext') || vn;
    return null;
  };
  const flagsOf = (el) => {
    const f = [];
    if (el.disabled || el.getAttribute('aria-disabled') === 'true' || (el.closest && el.closest('fieldset[disabled]'))) f.push('disabled');
    const ch = el.getAttribute('aria-checked');
    if (el.checked === true || ch === 'true') f.push('checked');
    else if (el.indeterminate === true || ch === 'mixed') f.push('mixed');
    if (
      el.getAttribute('aria-selected') === 'true' ||
      el.getAttribute('aria-current') === 'page' ||
      el.getAttribute('aria-pressed') === 'true' ||
      (el.classList && (el.classList.contains('rc-imageselect-tileselected') || el.classList.contains('selected')))
    ) f.push('selected');
    let ex = el.getAttribute('aria-expanded');
    if (ex === null && el.tagName === 'SUMMARY' && el.parentElement && el.parentElement.tagName === 'DETAILS') ex = String(el.parentElement.open);
    if (ex === 'true') f.push('expanded'); else if (ex === 'false') f.push('collapsed');
    if (el === deepActive()) f.push('focused');
    if (el.readOnly === true || el.getAttribute('aria-readonly') === 'true') f.push('readonly');
    if (el.required === true || el.getAttribute('aria-required') === 'true') f.push('required');
    return f;
  };
  // Closed shadow roots discovered via CDP DOM.getDocument(pierce: true) + DOM.resolveNode.
  const closedByHost = new WeakMap();
  const extraRoots = [];
  // The element that takes the keys, inside shadow roots and frames of the same origin too.
  const deepActive = (start) => {
    let a = start !== undefined ? start : document.activeElement;
    while (a) {
      const inner = a.shadowRoot || closedByHost.get(a) || a.contentDocument;
      if (!inner || !inner.activeElement || inner.activeElement === a) break;
      a = inner.activeElement;
    }
    return a;
  };

  const addShadowRoot = (sr) => {
    if (!sr || typeof sr.querySelectorAll !== 'function') return false;
    if (sr.host && sr.host.hasAttribute && sr.host.hasAttribute('data-cua-overlay')) return false;
    if (sr.host) closedByHost.set(sr.host, sr);
    for (let i = extraRoots.length - 1; i >= 0; i--) {
      const r = extraRoots[i].deref();
      if (!r || (r.host && !r.host.isConnected)) {
        extraRoots.splice(i, 1);
      } else if (r === sr) {
        return true;
      }
    }
    extraRoots.push(new WeakRef(sr));
    // CDP registration changes the searchable tree without a document mutation.
    structMuts++;
    muts++;
    return true;
  };

  // Roots to search: the document, open shadow roots, CDP-pierced closed shadow roots, same-origin iframes.
  // Cache discovered open shadow hosts across attribute/text mutations so large SPAs skip querySelectorAll('*').
  let cachedStructMuts = -1;
  let cachedShadowHosts = [];
  const roots = () => {
    const out = [];
    const seenRoots = new Set();
    const rescan = cachedStructMuts !== structMuts;
    if (rescan) {
      cachedShadowHosts = [];
      cachedStructMuts = structMuts;
    }
    const visit = (root, ox, oy, depth, scanOpen) => {
      if (!root || seenRoots.has(root)) return;
      seenRoots.add(root);
      if (root !== document) observeRoot(root);
      out.push({ root, ox, oy });
      if (depth > 4) return;
      if (scanOpen) {
        const all = root.querySelectorAll('*');
        for (const e of all) {
          if (e.hasAttribute && e.hasAttribute('data-cua-overlay')) continue;
          if (e.shadowRoot) {
            cachedShadowHosts.push(new WeakRef(e));
            visit(e.shadowRoot, ox, oy, depth + 1, true);
          }
          if (e.tagName === 'IFRAME' || e.tagName === 'FRAME') {
            let d = null;
            try { d = e.contentDocument; } catch (x) {}
            if (d && d.documentElement) {
              const r = e.getBoundingClientRect();
              visit(d, ox + r.left + e.clientLeft, oy + r.top + e.clientTop, depth + 1, true);
            }
          }
        }
      } else {
        const frames = root.querySelectorAll('iframe, frame');
        for (const e of frames) {
          let d = null;
          try { d = e.contentDocument; } catch (x) {}
          if (d && d.documentElement) {
            const r = e.getBoundingClientRect();
            visit(d, ox + r.left + e.clientLeft, oy + r.top + e.clientTop, depth + 1, false);
          }
        }
      }
    };
    visit(document, 0, 0, 0, rescan);
    if (!rescan) {
      // Keep the discovery order so a repeated locator still picks the same first match.
      let live = 0;
      for (const ref of cachedShadowHosts) {
        const host = ref.deref();
        if (!host || !host.isConnected || !host.shadowRoot) continue;
        cachedShadowHosts[live++] = ref;
        const { ox, oy } = frameOffset(host);
        visit(host.shadowRoot, ox, oy, 1, false);
      }
      cachedShadowHosts.length = live;
    }
    for (let i = extraRoots.length - 1; i >= 0; i--) {
      const sr = extraRoots[i].deref();
      if (!sr || (sr.host && !sr.host.isConnected)) {
        extraRoots.splice(i, 1);
        continue;
      }
      const { ox, oy } = sr.host ? frameOffset(sr.host) : { ox: 0, oy: 0 };
      visit(sr, ox, oy, 1, rescan);
    }
    return out;
  };

  const visibleBox = (el, cs) => {
    const r = el.getBoundingClientRect();
    if (r.width < 1 || r.height < 1) return null;
    if (!cs) cs = getComputedStyle(el);
    if (cs.visibility === 'hidden' || cs.visibility === 'collapse' || cs.display === 'none' || parseFloat(cs.opacity) < 0.05) return null;
    return r;
  };

  const covered = (el, r, ox, oy, vw, vh) => {
    const x = r.left + r.width / 2, y = r.top + r.height / 2;
    if (x + ox < 0 || y + oy < 0 || x + ox >= vw || y + oy >= vh) return false;
    const root = el.getRootNode();
    const h = (root.elementFromPoint ? root : el.ownerDocument).elementFromPoint(x, y);
    if (!h || h === el || el.contains(h) || h.contains(el)) return false;
    // Small fixed headers do not hide what is under them for long: clicks scroll first.
    let c = h;
    while (c && c !== document.body) {
      const cs = getComputedStyle(c);
      if (cs.position === 'fixed' || cs.position === 'sticky') {
        const cr = c.getBoundingClientRect();
        return cr.height > vh * 0.3 && cr.width > vw * 0.3;
      }
      c = c.parentElement;
    }
    return false;
  };

  let fltWoken = false;
  // Device px per CSS px now (browser zoom and monitor moves change it) and the viewport in CSS px.
  const view = () => ({ dpr: devicePixelRatio, vw: innerWidth, vh: innerHeight });

  const snap = (all) => {
    if (!fltWoken) {
      const flt = document.querySelector('flt-semantics-placeholder');
      if (flt) {
        fltWoken = true;
        try {
          flt.click();
          flt.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }));
        } catch (e) {}
      }
    }
    prune();
    const vw = innerWidth, vh = innerHeight;
    const els = [];
    let off = 0;
    const seen = new Set();
    const limit = all ? 1500 : 400;
    for (const { root, ox, oy } of roots()) {
      for (const el of root.querySelectorAll(SEL)) {
        if (seen.has(el)) continue;
        seen.add(el);
        const role = roleOf(el);
        if (!role) continue;
        if (role === 'click' && el.closest && el.parentElement && el.parentElement.closest(SEL) && roleOf(el.parentElement.closest(SEL))) continue;
        const cs = getComputedStyle(el);
        const r = visibleBox(el, cs);
        if (!r) continue;
        const inView = r.right + ox > 0 && r.bottom + oy > 0 && r.left + ox < vw && r.top + oy < vh;
        if (!inView && !all) { off++; continue; }
        if (inView && covered(el, r, ox, oy, vw, vh)) continue;
        if (els.length >= limit) { off++; continue; }
        const name = nameOf(el, role);
        els.push([key(el), role, name, valueOf(el, role), flagsOf(el), r.left + ox, r.top + oy, r.width, r.height]);
      }
    }
    // Clickable elements that only show a pointer cursor (common in SPAs, including shadow roots).
    const SKIP_TAGS = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'META', 'LINK', 'BR', 'HR', 'SVG', 'PATH', 'G', 'DEFS', 'OPTION', 'HEAD', 'TITLE', 'RECT', 'CIRCLE', 'LINE', 'POLYGON']);
    if (els.length < limit) {
      let visited = 0;
      const cursorCache = new WeakMap();
      const cursorOf = (el) => {
        let c = cursorCache.get(el);
        if (c === undefined) {
          c = getComputedStyle(el).cursor;
          cursorCache.set(el, c);
        }
        return c;
      };
      for (const { root, ox, oy } of roots()) {
        const startNode = root === document ? document.body : root;
        if (!startNode || visited >= 4000 || els.length >= limit) break;
        const walker = document.createTreeWalker(startNode, NodeFilter.SHOW_ELEMENT, {
          acceptNode: (e) => {
            if (SKIP_TAGS.has(e.tagName)) return NodeFilter.FILTER_REJECT;
            if (e.hasAttribute && e.hasAttribute('data-cua-overlay')) return NodeFilter.FILTER_REJECT;
            if (seen.has(e) && roleOf(e)) return NodeFilter.FILTER_REJECT;
            return NodeFilter.FILTER_ACCEPT;
          },
        });
        for (let e = walker.nextNode(); e && visited < 4000 && els.length < limit; e = walker.nextNode()) {
          visited++;
          if (seen.has(e)) continue;
          const r = e.getBoundingClientRect();
          if (r.width < 4 || r.height < 4 || r.width > vw * 0.9) continue;
          const inView = r.right + ox > 0 && r.bottom + oy > 0 && r.left + ox < vw && r.top + oy < vh;
          if (!inView && !all) continue;
          if (cursorOf(e) !== 'pointer') continue;
          const p = e.parentElement;
          if (p && cursorOf(p) === 'pointer') continue;
          const cs = getComputedStyle(e);
          if (cs.visibility === 'hidden' || parseFloat(cs.opacity) < 0.05) continue;
          const name = clean(e.getAttribute('aria-label')) || clipText(text(e), 200) || clean(e.getAttribute('title'));
          if (!name) continue;
          if (inView && covered(e, r, ox, oy, vw, vh)) continue;
          seen.add(e);
          els.push([key(e), 'click', name, null, [], r.left + ox, r.top + oy, r.width, r.height]);
        }
      }
    }
    return Object.assign(view(), { t: document.title, u: location.href, els, off });
  };

  const describe = (h) => {
    if (!h) return '';
    let c = h;
    while (c) { if (keyOf.has(c)) return { key: key(c), text: '' }; c = c.parentElement; }
    return { key: null, text: (h.tagName || '').toLowerCase() + (h.id ? '#' + h.id : '') + ' ' + clipText(text(h), 40) };
  };

  const hitPoint = (el, r, ox, oy, vw, vh) => {
    const pts = [[0.5, 0.5], [0.25, 0.5], [0.75, 0.5], [0.5, 0.25], [0.5, 0.75], [0.15, 0.85], [0.85, 0.85]];
    const root = el.getRootNode();
    const doc = root.elementFromPoint ? root : el.ownerDocument;
    for (const [fx, fy] of pts) {
      const x = r.left + r.width * fx, y = r.top + r.height * fy;
      if (x + ox < 0 || y + oy < 0 || x + ox >= vw || y + oy >= vh) continue;
      const h = doc.elementFromPoint(x, y);
      if (h && (h === el || el.contains(h) || h.contains(el))) {
        return { x: x + ox, y: y + oy, rx: r.left + ox, ry: r.top + oy, rw: r.width, rh: r.height };
      }
    }
    return null;
  };

  const isScrollable = (p, axis = 'any') => {
    if (!p || p.nodeType !== 1) return false;
    const win = (p.ownerDocument && p.ownerDocument.defaultView) || window;
    const cs = win.getComputedStyle(p);
    const oy = cs.overflowY, ox = cs.overflowX;
    const canY = (oy === 'auto' || oy === 'scroll' || oy === 'overlay') && p.scrollHeight > p.clientHeight + 4;
    const canX = (ox === 'auto' || ox === 'scroll' || ox === 'overlay') && p.scrollWidth > p.clientWidth + 4;
    if (axis === 'y') return canY;
    if (axis === 'x') return canX;
    return canY || canX;
  };

  const findScroller = (el, axis = 'y') => {
    const doc = (el && el.ownerDocument) || document;
    let p = el.parentElement;
    while (p && p !== doc.body && p !== doc.documentElement) {
      if (isScrollable(p, axis)) return p;
      p = p.parentElement;
    }
    return null;
  };

  const findScrollerOrSelf = (el, axis = 'any', minHeight = 0) => {
    const doc = (el && el.ownerDocument) || document;
    let p = el;
    while (p && p !== doc.body && p !== doc.documentElement) {
      if (isScrollable(p, axis) && (minHeight <= 0 || p.clientHeight >= minHeight)) return p;
      p = p.parentElement || (p.getRootNode && p.getRootNode().host) || null;
    }
    return null;
  };

  const scrollTargetAt = (x, y, axis = 'y') => {
    const cx = typeof x === 'number' && Number.isFinite(x) ? x : innerWidth / 2;
    const cy = typeof y === 'number' && Number.isFinite(y) ? y : innerHeight / 2;
    const hit = deepElementFromPoint(cx, cy);
    const el = hit ? hit.el : null;
    const doc = (el && el.ownerDocument) || document;
    const inner = el ? (findScrollerOrSelf(el, axis) || (axis !== 'any' ? findScrollerOrSelf(el, 'any') : null)) : null;
    const sc = inner || doc.scrollingElement || doc.documentElement;
    return { sc, inner: !!inner };
  };

  const scrollInfo = (x, y, axis = 'y') => {
    const { sc, inner } = scrollTargetAt(x, y, axis);
    if (!sc) return { top: 0, max: 0, left: 0, maxX: 0, ch: Math.round(innerHeight), sh: Math.round(innerHeight), found: false };
    const top = Math.round(sc.scrollTop || 0);
    const max = Math.max(0, Math.round((sc.scrollHeight || 0) - (sc.clientHeight || 0)));
    const left = Math.round(sc.scrollLeft || 0);
    const maxX = Math.max(0, Math.round((sc.scrollWidth || 0) - (sc.clientWidth || 0)));
    const hasAxis = axis === 'x' ? maxX > 0 : max > 0;
    return {
      top,
      max,
      left,
      maxX,
      ch: Math.round(sc.clientHeight || 0),
      sh: Math.round(sc.scrollHeight || 0),
      found: inner ? hasAxis : (max > 0 || maxX > 0),
    };
  };

  // Synchronous scrollTop/scrollLeft nudge to wake edge-pinned virtual scrollers without smooth-wheel momentum.
  const scrollNudge = (x, y, dy, dx = 0) => {
    const axis = Math.abs(dy) >= Math.abs(dx) ? 'y' : 'x';
    const { sc } = scrollTargetAt(x, y, axis);
    if (!sc) return false;
    if (dy) {
      const max = Math.max(0, (sc.scrollHeight || 0) - (sc.clientHeight || 0));
      sc.scrollTop = Math.max(0, Math.min(max, (sc.scrollTop || 0) + dy));
    }
    if (dx) {
      const maxX = Math.max(0, (sc.scrollWidth || 0) - (sc.clientWidth || 0));
      sc.scrollLeft = Math.max(0, Math.min(maxX, (sc.scrollLeft || 0) + dx));
    }
    return true;
  };

  const point = (k) => {
    const el = find(k);
    if (!el) return { err: 'element is gone' };
    let { ox, oy } = frameOffset(el);
    const vw = innerWidth, vh = innerHeight;
    let r = el.getBoundingClientRect();
    let scrolled = false;
    if (r.top + oy < 0 || r.left + ox < 0 || r.bottom + oy > vh || r.right + ox > vw) {
      el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
      scrolled = true;
      ({ ox, oy } = frameOffset(el));
      r = el.getBoundingClientRect();
    }
    if (r.width < 1 || r.height < 1) return { err: 'element is not visible' };
    let ok = hitPoint(el, r, ox, oy, vw, vh);
    if (ok) return ok;
    // Element is inside the viewport but may be tucked behind a sticky header/search box inside its scroll container.
    if (!scrolled) {
      el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
      ({ ox, oy } = frameOffset(el));
      r = el.getBoundingClientRect();
      ok = hitPoint(el, r, ox, oy, vw, vh);
      if (ok) return ok;
    }
    const root = el.getRootNode();
    const doc = root.elementFromPoint ? root : el.ownerDocument;
    let h = doc.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
    const scroller = h ? findScroller(el) : null;
    if (h && scroller) {
      const hr = h.getBoundingClientRect();
      if (hr.height < vh * 0.5) {
        if (hr.bottom > r.top && hr.top <= r.top) {
          scroller.scrollTop -= Math.ceil(hr.bottom - r.top + 12);
        } else if (hr.top < r.bottom && hr.bottom >= r.bottom) {
          scroller.scrollTop += Math.ceil(r.bottom - hr.top + 12);
        }
        ({ ox, oy } = frameOffset(el));
        r = el.getBoundingClientRect();
        ok = hitPoint(el, r, ox, oy, vw, vh);
        if (ok) return ok;
        h = doc.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
      }
    }
    const d = describe(h);
    return { err: 'covered', by: d.key, byText: d.text, x: r.left + r.width / 2 + ox, y: r.top + r.height / 2 + oy };
  };

  const frameOffset = (el) => {
    let ox = 0, oy = 0;
    let w = el.ownerDocument.defaultView;
    while (w && w !== window && w.frameElement) {
      const fr = w.frameElement.getBoundingClientRect();
      ox += fr.left + w.frameElement.clientLeft;
      oy += fr.top + w.frameElement.clientTop;
      w = w.parent;
    }
    return { ox, oy };
  };

  const focus = (k, selectAll) => {
    const el = find(k);
    if (!el) return 'element is gone';
    // A drop-down takes typed text as the option to pick (see select); file inputs take file paths via CDP.
    if (el.tagName === 'SELECT') return 'select';
    if (el.tagName === 'INPUT' && (el.type || '').toLowerCase() === 'file') return 'file';
    const r = el.getBoundingClientRect();
    if (r.bottom < 0 || r.top > innerHeight) el.scrollIntoView({ block: 'center', behavior: 'instant' });
    el.focus({ preventScroll: true });
    if (selectAll) {
      try {
        if (typeof el.select === 'function') el.select();
        else if (el.isContentEditable) {
          const range = el.ownerDocument.createRange();
          range.selectNodeContents(el);
          const s = el.ownerDocument.getSelection();
          s.removeAllRanges();
          s.addRange(range);
        }
      } catch (e) {}
    }
    const a = deepActive();
    // A focused frame or shadow host answers for what is focused inside it.
    return a === el || el.contains(a) || el === el.ownerDocument.activeElement ? 'ok' : 'not focusable';
  };

  // Fallback for inputs that ignore inserted text (date, time, color...).
  const setValue = (k, v) => {
    const el = find(k);
    if (!el) return 'element is gone';
    if (!('value' in el)) return 'no value';
    if (el.value === v) return 'ok';
    const proto = Object.getPrototypeOf(el);
    const d = Object.getOwnPropertyDescriptor(proto, 'value');
    if (d && d.set) d.set.call(el, v); else el.value = v;
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
    return el.value === v ? 'ok' : 'rejected';
  };

  const valueNow = (k) => {
    const el = find(k);
    if (!el) return null;
    if ('value' in el && el.tagName !== 'BUTTON') return el.value;
    return text(el);
  };

  // A radio group, fieldset or listbox: the key of its choice labelled like the option (its visible label for a hidden radio).
  const choiceIn = (el, label) => {
    const want = clean(label).toLowerCase();
    if (!want) return null;
    const cands = Array.from(el.querySelectorAll('input[type=radio],[role=radio],[role=option]'));
    const name = (c) => nameOf(c, roleOf(c) || 'radio').toLowerCase();
    const c = cands.find((x) => name(x) === want) || cands.find((x) => String(x.value || '').toLowerCase() === want) || cands.find((x) => name(x).includes(want));
    if (!c) return null;
    return key(visibleBox(c) ? c : Array.from(c.labels || []).find((l) => visibleBox(l)) || c);
  };

  const select = (k, label) => {
    const el = find(k);
    if (!el) return 'element is gone';
    if (el.tagName !== 'SELECT') { const c = choiceIn(el, label); return c ? 'pick:' + c : 'custom'; }
    const want = clean(label).toLowerCase();
    const opts = Array.from(el.options);
    const o = opts.find((o) => clean(o.textContent).toLowerCase() === want)
      || opts.find((o) => o.value.toLowerCase() === want)
      || opts.find((o) => clean(o.textContent).toLowerCase().includes(want));
    if (!o) return 'no option "' + label + '"; options: ' + opts.slice(0, 25).map((o) => clean(o.textContent)).join(' | ');
    el.focus({ preventScroll: true });
    const d = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value');
    if (d && d.set) d.set.call(el, o.value); else el.value = o.value;
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
    return 'ok';
  };

  // Visible option-like element for custom dropdowns.
  const findOption = (label) => {
    const want = clean(label).toLowerCase();
    const cands = document.querySelectorAll('[role=option],[role=menuitem],[role=menuitemradio],[role=treeitem],li,[role=gridcell]');
    let best = null;
    for (const e of cands) {
      const r = visibleBox(e);
      if (!r || r.bottom < 0 || r.top > innerHeight) continue;
      const t = (clean(e.getAttribute('aria-label')) || text(e)).toLowerCase();
      if (t === want) return key(e);
      if (!best && t.includes(want)) best = key(e);
    }
    return best;
  };

  const SKIP_TEXT_TAGS = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'HEAD', 'META', 'LINK', 'SVG', 'AUDIO']);
  const BLOCK_TEXT_TAGS = new Set([
    'DIV', 'P', 'LI', 'TR', 'H1', 'H2', 'H3', 'H4', 'H5', 'H6',
    'ARTICLE', 'SECTION', 'MAIN', 'HEADER', 'FOOTER', 'ASIDE', 'NAV',
    'BLOCKQUOTE', 'PRE', 'DD', 'DT', 'FIGCAPTION', 'TABLE', 'UL', 'OL', 'HR',
  ]);

  const visibleTextOf = (root) => {
    if (!root) return '';
    const doc = root.ownerDocument || document;
    const win = doc.defaultView || window;
    const vw = win.innerWidth || innerWidth;
    const vh = win.innerHeight || innerHeight;
    const rr = root.getBoundingClientRect ? root.getBoundingClientRect() : null;
    const clip = rr && (rr.width > 0 || rr.height > 0)
      ? {
          left: Math.max(0, rr.left),
          top: Math.max(0, rr.top),
          right: Math.min(vw, rr.right),
          bottom: Math.min(vh, rr.bottom),
        }
      : { left: 0, top: 0, right: vw, bottom: vh };
    if (clip.right <= clip.left || clip.bottom <= clip.top) {
      return clipText(root.innerText || '', 60000);
    }
    const out = [];
    const range = doc.createRange();
    let chars = 0;
    const LIMIT = 60000;
    const stripPua = (s) => s.replace(/[\uE000-\uF8FF]/g, '');
    const pushNewline = () => {
      if (out.length > 0 && out[out.length - 1] !== '\n') out.push('\n');
    };
    const pushStr = (s) => {
      s = stripPua(s).replace(/\s+/g, ' ').trim();
      if (!s) return;
      if (out.length > 0 && out[out.length - 1] !== '\n' && !/\s$/.test(out[out.length - 1]) && !/^[,.;:!?)\]]/.test(s)) {
        out.push(' ');
      }
      out.push(s);
      chars += s.length;
    };
    const walk = (node, insideClip) => {
      if (!node || chars >= LIMIT) return;
      const nt = node.nodeType;
      if (nt === 3) {
        const raw = node.nodeValue;
        if (!raw || !/\S/.test(raw)) return;
        if (!insideClip) {
          try {
            range.selectNodeContents(node);
            const tr = range.getBoundingClientRect();
            if ((tr.width === 0 && tr.height === 0) || tr.bottom < clip.top - 2 || tr.top > clip.bottom + 2 || tr.right < clip.left - 2 || tr.left > clip.right + 2) {
              return;
            }
          } catch {}
        }
        pushStr(raw);
        return;
      }
      if (nt !== 1 && nt !== 11) return;
      if (nt === 1) {
        if (node.hasAttribute && node.hasAttribute('data-cua-overlay')) return;
        const tag = node.tagName.toUpperCase(); // SVG keeps tag names in lower case
        if (SKIP_TEXT_TAGS.has(tag)) return;
        const cs = win.getComputedStyle(node);
        if (cs.display === 'none' || cs.visibility === 'hidden' || cs.visibility === 'collapse' || parseFloat(cs.opacity || '1') === 0) return;
        if (tag === 'BR') { pushNewline(); return; }
        const r = node.getBoundingClientRect();
        const clipsOverflow = cs.overflow === 'hidden' || cs.overflow === 'clip' || cs.overflowY === 'hidden' || cs.overflowY === 'clip' || cs.overflowX === 'hidden' || cs.overflowX === 'clip';
        // Prune collapsed accordions (height:0 / width:0 with overflow hidden) and .sr-only 1x1 clipped nodes.
        if (clipsOverflow && (r.width <= 0 || r.height <= 0)) return;
        if (r.width <= 1 && r.height <= 1 && (clipsOverflow || (cs.clip && cs.clip !== 'auto') || (cs.clipPath && cs.clipPath !== 'none'))) return;
        let nextInside = insideClip;
        if (r.width > 0 && r.height > 0) {
          if (r.bottom < clip.top - 2 || r.top > clip.bottom + 2 || r.right < clip.left - 2 || r.left > clip.right + 2) {
            return;
          }
          nextInside = r.top >= clip.top - 1 && r.bottom <= clip.bottom + 1 && r.left >= clip.left - 1 && r.right <= clip.right + 1;
        }
        if (tag === 'IMG') {
          if (r.width >= 48 && r.height >= 48) {
            const alt = clean(node.getAttribute('alt'));
            pushStr(alt ? '[img: ' + clipText(alt, 60) + ']' : '[img]');
          }
          return;
        }
        if (tag === 'VIDEO') {
          if (r.width >= 48 && r.height >= 48) pushStr('[video]');
          return;
        }
        const isBlock = BLOCK_TEXT_TAGS.has(tag) || cs.display === 'block' || cs.display === 'flex' || cs.display === 'grid' || cs.display === 'list-item' || cs.display === 'table-row';
        if (isBlock) pushNewline();
        const sr = node.shadowRoot || closedByHost.get(node);
        if (sr) walk(sr, nextInside);
        for (let c = node.firstChild; c && chars < LIMIT; c = c.nextSibling) {
          walk(c, nextInside);
        }
        if (isBlock) pushNewline();
        return;
      }
      for (let c = node.firstChild; c && chars < LIMIT; c = c.nextSibling) {
        walk(c, insideClip);
      }
    };
    walk(root, false);
    const joined = out.join('').replace(/[ \t]+\n/g, '\n').replace(/\n{3,}/g, '\n\n').trim();
    return joined || clipText(stripPua(root.innerText || ''), 60000);
  };

  const textIn = (k, x, y) => {
    let el = null;
    if (k != null) {
      el = find(k);
    } else if (typeof x === 'number' && typeof y === 'number' && Number.isFinite(x) && Number.isFinite(y)) {
      const hit = deepElementFromPoint(x, y);
      el = hit ? hit.el : null;
    }
    if (!el) return clipText(bodyText(), 60000);
    const doc = el.ownerDocument || document;
    // Prefer a real vertical scroll container (min 100px tall) so horizontally scrollable <pre>/tables
    // or tiny widgets inside a chat/article never hijack container-scoped reading.
    let root = findScrollerOrSelf(el, 'y', 100) || (k != null ? findScrollerOrSelf(el, 'any') : null);
    if (!root) {
      let p = el.parentElement;
      while (p && p !== doc.body && p !== doc.documentElement) {
        const role = (p.getAttribute('role') || '').toLowerCase();
        if (['MAIN', 'ARTICLE', 'SECTION', 'DIALOG'].includes(p.tagName) || ['main', 'feed', 'log', 'dialog'].includes(role)) {
          root = p;
          break;
        }
        p = p.parentElement;
      }
      if (!root && k != null && (el.innerText || '').trim().length >= 80) {
        root = el;
      }
    }
    return clipText(visibleTextOf(root || doc.body || document.body), 60000);
  };

  const isHidden = (el) => ['hidden', 'collapse'].includes(getComputedStyle(el).visibility);
  const frameOf = (doc) => (doc && doc.defaultView && doc.defaultView.frameElement) || null;

  // Whether something inside `el` can be on screen. display:none, opacity:0 and a hidden frame rule that out for
  // all descendants, across shadow hosts and frames; plain visibility does not, as a child may turn it back on.
  // `seen` keeps the answers of one scan. A display:contents element has no box: its opacity does nothing.
  // An open dialog or popover is drawn above the page, whatever the opacity of its ancestors.
  const TOP_LAYER = ':is(:modal, :popover-open, :fullscreen)';
  const isPainted = (el, seen = new Map()) => {
    const path = [];
    let ok = true, asked = false;
    for (let cur = el; cur;) {
      if (seen.has(cur)) { ok = seen.get(cur); break; }
      path.push(cur);
      const cs = getComputedStyle(cur), boxed = cs.display !== 'contents';
      ok = cs.display !== 'none' && !(boxed && parseFloat(cs.opacity) === 0);
      if (ok && boxed && !asked && cur.checkVisibility) { asked = true; ok = cur.checkVisibility(); }
      if (!ok) break;
      let next = cur.matches && cur.matches(TOP_LAYER) ? null
        : cur.assignedSlot || cur.parentElement || (cur.getRootNode && cur.getRootNode().host);
      if (!next) {
        next = frameOf(cur.ownerDocument);
        asked = false;
        if (next && isHidden(next)) { ok = false; break; }
      }
      cur = next;
    }
    for (const n of path) seen.set(n, ok);
    return ok;
  };
  const isRendered = (el, seen) => !isHidden(el) && isPainted(el, seen);
  const rootShown = (root, seen) => {
    if (root.host) return isPainted(root.host, seen);
    const frame = frameOf(root);
    return (!frame || isRendered(frame, seen)) && (!root.body || isPainted(root.body, seen));
  };

  // An SVG has no innerText; its <text> elements are the words on screen.
  const svgText = (svg) => Array.from(svg.querySelectorAll('text')).filter((t) => isRendered(t)).map((t) => t.textContent).join(' ');

  // innerText of a node without a box falls back to textContent (styles, scripts): such children are skipped,
  // and a display:contents one is read child by child. innerText itself leaves out what visibility hides.
  const flowText = (root) => {
    const own = getComputedStyle(root.host || root).visibility;
    let out = '';
    for (const n of root.childNodes || []) {
      if (n.nodeType === 3) {
        if (own !== 'hidden' && own !== 'collapse') out += n.nodeValue.replace(/\s+/g, ' ');
        continue;
      }
      if (n.nodeType !== 1 || n.hasAttribute('data-cua-overlay')) continue;
      const svg = n.tagName.toLowerCase() === 'svg';
      if (!svg && (typeof n.innerText !== 'string' || SKIP_TEXT_TAGS.has(n.tagName.toUpperCase()))) continue;
      const { display, opacity } = getComputedStyle(n);
      // The fallback content of a slot that got nodes has no style at all.
      if (!display || display === 'none' || (n.assignedNodes && n.assignedNodes().length > 0)) continue;
      // The children of a shadow host show only where its slots put them, which innerText knows.
      const hosts = n.shadowRoot || closedByHost.has(n);
      if (display === 'contents' && !hosts) { out += flowText(n); continue; }
      if (display !== 'contents' && parseFloat(opacity) === 0) continue;
      const text = svg ? svgText(n) : n.innerText;
      out += n.tagName === 'BR' ? '\n' : display.startsWith('inline') ? text : '\n' + text + '\n';
    }
    return out;
  };
  const shadowText = (root) => flowText(root).replace(/\n\s*/g, '\n').trim();

  // As [text, the document or shadow root it is from].
  const textParts = function* (seen = new Map()) {
    if (document.body && document.body.innerText && rootShown(document, seen)) yield [document.body.innerText, document];
    for (const { root } of roots()) {
      if (root === document || !rootShown(root, seen)) continue;
      const t = root.body ? root.body.innerText : shadowText(root);
      if (t) yield [t, root];
    }
  };
  const bodyText = () => Array.from(textParts(), ([t]) => t).join('\n');

  // innerText keeps what opacity:0 hides, so a match in it is looked for again in the text nodes on screen.
  // Spaces do not count: innerText takes them from the layout. Upper case is what text-transform may have made.
  const bare = (s) => s.replace(/\s+/g, '').toUpperCase();
  const onScreen = (root, want, seen) => {
    const w = bare(want);
    const walker = document.createTreeWalker(root.body || root, NodeFilter.SHOW_TEXT);
    let tail = ''; // The end of the text so far, as much of it as may begin a match.
    for (let n = walker.nextNode(); n; n = walker.nextNode()) {
      const own = bare(n.nodeValue);
      if (!own) continue;
      const s = tail + own, hit = s.includes(w);
      let k = hit ? 0 : Math.min(w.length - 1, s.length);
      while (k > 0 && !s.endsWith(w.slice(0, k))) k--;
      if (!hit && !tail && !k) continue;
      const el = n.assignedSlot || n.parentElement || root.host;
      // The options of a closed drop-down have no box of their own.
      if (!isRendered((el.tagName === 'OPTION' && el.closest('select')) || el, seen)) continue;
      if (hit) return true;
      tail = w.slice(0, k);
    }
    return false;
  };

  const NO_TEXT_VALUE = new Set(['password', 'hidden', 'checkbox', 'radio', 'file', 'image', 'color', 'range']);
  const controlStrings = (el) => {
    const out = [el.getAttribute('aria-label'), el.getAttribute('placeholder'), el.getAttribute('title')];
    if (el.tagName === 'TEXTAREA' || (el.tagName === 'INPUT' && !NO_TEXT_VALUE.has((el.type || '').toLowerCase()))) out.push(el.value);
    if (el.tagName === 'SELECT') for (const o of el.selectedOptions || []) out.push(o.textContent);
    return out;
  };

  // Everything a person can read, cheapest first, as [string, its root, its control]; a match ends the scan early.
  const searchableText = function* (seen) {
    yield* textParts(seen);
    for (const { root } of roots()) {
      if (!rootShown(root, seen)) continue;
      for (const el of root.querySelectorAll(SEL)) for (const s of controlStrings(el)) yield [s, root, el];
    }
  };

  const hasText = (want) => {
    const low = want.toLowerCase(), words = clean(want);
    const loose = words && /\s/.test(want) && new RegExp(words.replace(/[.*+?^${}()|[\]\\]/g, '\\$&').replace(/ /g, '\\s+'), 'i');
    const seen = new Map();
    for (const [s, root, el] of searchableText(seen)) {
      if (!s || !(s.toLowerCase().includes(low) || (loose && loose.test(s)))) continue;
      if (el ? visibleBox(el) && isRendered(el, seen) && !isOverlayNode(el) : onScreen(root, want, seen)) return true;
    }
    return false;
  };

  const check = (c) => {
    switch (c.k) {
      // The title only confirms a text: it often keeps the words that have left the page. Nobody sees a frame's title.
      case 'text': return (window.top === window && document.title.toLowerCase().includes(c.v.toLowerCase())) || hasText(c.v);
      case 'notext': return !hasText(c.v);
      case 'url': return location.href.includes(c.v);
      case 'title': return document.title.toLowerCase().includes(c.v.toLowerCase());
      case 'exists': { const el = find(c.key); return !!(el && visibleBox(el)); }
      case 'gone': { const el = find(c.key); return !(el && visibleBox(el)); }
      case 'value': { const v = valueNow(c.key); return v !== null && clean(v) === clean(c.v); }
      case 'changed': return (location.href + '#' + muts) !== c.v;
    }
    return false;
  };

  const wait = (c, ms) => new Promise((res) => {
    if (check(c)) { res(true); return; }
    let done = false, queued = false;
    const fin = (v) => { if (done) return; done = true; obs.disconnect(); clearTimeout(t); clearInterval(iv); res(v); };
    const probe = () => { queued = false; if (!done && check(c)) fin(true); };
    const obs = new MutationObserver(() => { if (!queued) { queued = true; queueMicrotask(probe); } });
    obs.observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
    // Inputs change .value without mutations; a slow probe covers them.
    const iv = setInterval(probe, 100);
    const t = setTimeout(() => fin(check(c)), ms);
  });

  const settle = (quiet, max) => new Promise((res) => {
    const t0 = performance.now();
    let last = muts, lastChange = t0;
    const tick = () => {
      const now = performance.now();
      if (muts !== last) { last = muts; lastChange = now; }
      if ((now - lastChange >= quiet && document.readyState !== 'loading') || now - t0 >= max) { res(Math.round(now - t0)); return; }
      setTimeout(tick, 20);
    };
    setTimeout(tick, 20);
  });

  // Resolves once semantic DOM state has not changed for `quiet` ms (`first` ms if it never changed) or at `max` ms.
  // Ignores pure animation style/class churn (`quietMuts`) so spinners on SPAs never stall every click.
  // `throttled`: a hidden tab's timers fire once a second, so idle-priority tasks wake it instead.
  const waitQuiet = (quiet, max, first = quiet, throttled = false) => new Promise((res) => {
    const t0 = performance.now(), m0 = quietMuts;
    let last = quietMuts, lastChange = t0, done = false, queued = false, ticking = false, timer = 0, armed = false, ch = null;
    const spin = throttled && document.hidden;
    const onTick = () => { ticking = false; probe(); };
    const tick = () => {
      if (window.scheduler && scheduler.postTask) { scheduler.postTask(onTick, { priority: 'background' }); return; }
      if (!ch) { ch = new MessageChannel(); ch.port1.onmessage = onTick; }
      ch.port2.postMessage(0);
    };
    const fin = (now) => {
      done = true;
      obs.disconnect();
      clearTimeout(timer);
      if (ch) { ch.port1.onmessage = null; ch.port1.close(); ch.port2.close(); }
      res({ ms: Math.round(now - t0), changed: last !== m0 });
    };
    const probe = () => {
      queued = false;
      if (done) return;
      const now = performance.now();
      if (quietMuts !== last) { last = quietMuts; lastChange = now; }
      const quietAt = lastChange + (last === m0 ? first : quiet);
      if ((now >= quietAt && document.readyState !== 'loading') || now >= t0 + max) { fin(now); return; }
      if (spin) {
        if (!ticking) { ticking = true; tick(); }
      } else if (!armed) {
        // Quiet but still loading: look again shortly (readyState changes are not mutations).
        const at = Math.min(now >= quietAt ? now + 50 : quietAt, t0 + max);
        armed = true;
        // Timers truncate to whole ms and may fire early; the probe then arms the next one.
        timer = setTimeout(() => { armed = false; probe(); }, Math.max(1, Math.ceil(at - now)));
      }
    };
    const obs = new MutationObserver(() => { if (!queued) { queued = true; queueMicrotask(probe); } });
    obs.observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
    probe();
  });

  const cssPath = (el) => {
    const id = el.id;
    if (id && !/\d{4,}|^\d|[:\s]/.test(id)) {
      try { if (document.querySelectorAll('#' + CSS.escape(id)).length === 1) return '#' + CSS.escape(id); } catch (e) {}
    }
    const tag = el.tagName.toLowerCase();
    for (const a of ['data-testid', 'data-test', 'data-qa', 'data-cy', 'name', 'aria-label', 'placeholder', 'href', 'title']) {
      const v = el.getAttribute(a);
      if (v && v.length < 100) {
        const sel = tag + '[' + a + '=' + JSON.stringify(v) + ']';
        try { if (document.querySelectorAll(sel).length === 1) return sel; } catch (e) {}
      }
    }
    return '';
  };

  const loc = (k) => {
    const el = find(k);
    if (!el) return null;
    const role = roleOf(el) || 'click';
    const name = clipText((nameOf(el, role) || '').replace(/"/g, "'"), 60);
    const css = cssPath(el);
    return (css ? 'css=' + css + ' ' : '') + 'role=' + role + ' name="' + name + '"';
  };

  const findLoc = (l) => {
    const m = /^css=(.+?) role=/.exec(l);
    if (m) {
      for (const { root } of roots()) {
        try { const el = root.querySelector(m[1]); if (el && visibleBox(el)) return key(el); } catch (e) {}
      }
    }
    const rm = /role=(\S+) name="(.*)"$/.exec(l);
    if (!rm) return null;
    const [, role, name] = rm;
    let partial = null;
    for (const { root } of roots()) {
      for (const el of root.querySelectorAll(SEL)) {
        if ((roleOf(el) || 'click') !== role || !visibleBox(el)) continue;
        const n = clipText((nameOf(el, role) || '').replace(/"/g, "'"), 60);
        if (n === name) return key(el);
        if (!partial && name && n.startsWith(name.slice(0, 20))) partial = key(el);
      }
    }
    return partial;
  };

  // Where an element is now (CSS px of the viewport), without scrolling: for the HUD.
  const box = (k) => {
    const el = k ? find(k) : null;
    const v = Object.assign(view(), { vis: document.visibilityState, title: document.title });
    if (!el) return v;
    const { ox, oy } = frameOffset(el);
    const r = el.getBoundingClientRect();
    return Object.assign(v, { x: r.left + ox, y: r.top + oy, w: r.width, h: r.height });
  };

  // Non-CDP DOM actions for the silent MV3 extension bridge (no chrome.debugger banner).
  const deepElementFromPoint = (cx, cy) => {
    let doc = document, x = cx, y = cy, el = null;
    for (let depth = 0; depth < 8; depth++) {
      let cur = doc.elementFromPoint(x, y);
      if (!cur) return el ? { el, x, y } : null;
      while (cur) {
        const sr = cur.shadowRoot || closedByHost.get(cur);
        if (!sr || !sr.elementFromPoint) break;
        const inner = sr.elementFromPoint(x, y);
        if (!inner || inner === cur) break;
        cur = inner;
      }
      el = cur;
      if (cur.tagName === 'IFRAME') {
        try {
          if (cur.contentDocument) {
            const fr = cur.getBoundingClientRect();
            x -= fr.left;
            y -= fr.top;
            doc = cur.contentDocument;
            continue;
          }
        } catch (e) {}
      }
      return { el, x, y };
    }
    return el ? { el, x, y } : null;
  };

  const targetAt = (k, x, y) => {
    if (k) {
      const pt = point(k);
      if (pt.err) return pt;
      const el = find(k);
      if (el) {
        const { ox, oy } = frameOffset(el);
        return { el, x: pt.x - ox, y: pt.y - oy };
      }
      const hit = deepElementFromPoint(pt.x, pt.y);
      return hit || { err: 'element is gone' };
    }
    const cx = x / (devicePixelRatio || 1), cy = y / (devicePixelRatio || 1);
    const hit = deepElementFromPoint(cx, cy);
    if (!hit) return { err: 'no element at pixel point' };
    return hit;
  };

  const fireMouse = (el, type, x, y, button, detail, mods, buttonsOverride) => {
    const view = el.ownerDocument && el.ownerDocument.defaultView ? el.ownerDocument.defaultView : window;
    const m = mods || {};
    const bmask = button === 2 ? 2 : button === 1 ? 4 : 1;
    const buttons = buttonsOverride != null ? buttonsOverride : (type.endsWith('down') ? bmask : 0);
    const opts = {
      view, bubbles: true, cancelable: true, composed: true, clientX: x, clientY: y, button, buttons,
      detail: detail == null ? 0 : detail,
      ctrlKey: !!m.ctrl, altKey: !!m.alt, shiftKey: !!m.shift, metaKey: !!m.meta,
    };
    const PE = view.PointerEvent || window.PointerEvent;
    const ME = view.MouseEvent || window.MouseEvent;
    if (type.startsWith('pointer') && typeof PE === 'function') {
      el.dispatchEvent(new PE(type, Object.assign({ pointerId: 1, pointerType: 'mouse' }, opts)));
    } else {
      el.dispatchEvent(new ME(type, opts));
    }
  };

  const btnCode = (button) => (button === 'right' ? 2 : button === 'middle' ? 1 : 0);

  const actClick = (k, x, y, button, count, mods) => {
    const t = targetAt(k, x, y);
    if (t.err) return t;
    const { el } = t;
    const btn = btnCode(button);
    const n = Math.max(1, count || 1);
    fireMouse(el, 'pointerover', t.x, t.y, btn, 0, mods, 0);
    fireMouse(el, 'mouseover', t.x, t.y, btn, 0, mods, 0);
    if (btn === 2) {
      fireMouse(el, 'pointerdown', t.x, t.y, 2, 1, mods);
      fireMouse(el, 'mousedown', t.x, t.y, 2, 1, mods);
      fireMouse(el, 'pointerup', t.x, t.y, 2, 1, mods, 0);
      fireMouse(el, 'mouseup', t.x, t.y, 2, 1, mods, 0);
      fireMouse(el, 'contextmenu', t.x, t.y, 2, 1, mods, 0);
      return { ok: true };
    }
    if (btn === 1) {
      fireMouse(el, 'pointerdown', t.x, t.y, 1, 1, mods);
      fireMouse(el, 'mousedown', t.x, t.y, 1, 1, mods);
      fireMouse(el, 'pointerup', t.x, t.y, 1, 1, mods, 0);
      fireMouse(el, 'mouseup', t.x, t.y, 1, 1, mods, 0);
      fireMouse(el, 'auxclick', t.x, t.y, 1, 1, mods, 0);
      return { ok: true };
    }
    const hasMods = !!(mods && (mods.ctrl || mods.alt || mods.shift || mods.meta));
    for (let i = 1; i <= n; i++) {
      fireMouse(el, 'pointerdown', t.x, t.y, 0, i, mods);
      fireMouse(el, 'mousedown', t.x, t.y, 0, i, mods);
      if (i === 1 && typeof el.focus === 'function') {
        try { el.focus({ preventScroll: true }); } catch (e) {}
      }
      fireMouse(el, 'pointerup', t.x, t.y, 0, i, mods, 0);
      fireMouse(el, 'mouseup', t.x, t.y, 0, i, mods, 0);
      if (i === 1 && !hasMods && typeof el.click === 'function') el.click();
      else fireMouse(el, 'click', t.x, t.y, 0, i, mods, 0);
    }
    if (n >= 2) fireMouse(el, 'dblclick', t.x, t.y, 0, 2, mods, 0);
    return { ok: true };
  };

  const actMouse = (k, x, y, button, isDown, mods) => {
    const t = targetAt(k, x, y);
    if (t.err) return t;
    const btn = btnCode(button);
    const bmask = btn === 2 ? 2 : btn === 1 ? 4 : 1;
    fireMouse(t.el, 'pointermove', t.x, t.y, btn, 0, mods, isDown ? 0 : bmask);
    fireMouse(t.el, 'mousemove', t.x, t.y, btn, 0, mods, isDown ? 0 : bmask);
    if (isDown) {
      fireMouse(t.el, 'pointerdown', t.x, t.y, btn, 1, mods, bmask);
      fireMouse(t.el, 'mousedown', t.x, t.y, btn, 1, mods, bmask);
    } else {
      fireMouse(t.el, 'pointerup', t.x, t.y, btn, 1, mods, 0);
      fireMouse(t.el, 'mouseup', t.x, t.y, btn, 1, mods, 0);
    }
    return { ok: true };
  };

  const actDrag = (fk, fx, fy, tk, tx, ty, button, mods) => {
    const src = targetAt(fk, fx, fy);
    if (src.err) return src;
    const dst = targetAt(tk, tx, ty);
    if (dst.err) return dst;
    const btn = btnCode(button);
    const bmask = btn === 2 ? 2 : btn === 1 ? 4 : 1;
    fireMouse(src.el, 'pointerdown', src.x, src.y, btn, 1, mods, bmask);
    fireMouse(src.el, 'mousedown', src.x, src.y, btn, 1, mods, bmask);
    for (let i = 1; i <= 6; i++) {
      const ix = src.x + (dst.x - src.x) * (i / 6);
      const iy = src.y + (dst.y - src.y) * (i / 6);
      const hit = deepElementFromPoint(ix, iy);
      const el = (hit && hit.el) || dst.el;
      fireMouse(el, 'pointermove', ix, iy, btn, 0, mods, bmask);
      fireMouse(el, 'mousemove', ix, iy, btn, 0, mods, bmask);
    }
    fireMouse(dst.el, 'pointerup', dst.x, dst.y, btn, 1, mods, 0);
    fireMouse(dst.el, 'mouseup', dst.x, dst.y, btn, 1, mods, 0);
    return { ok: true };
  };

  const actHover = (k, x, y) => {
    const t = targetAt(k, x, y);
    if (t.err) return t;
    fireMouse(t.el, 'pointerover', t.x, t.y, 0, 0);
    fireMouse(t.el, 'mouseover', t.x, t.y, 0, 0);
    fireMouse(t.el, 'pointermove', t.x, t.y, 0, 0);
    fireMouse(t.el, 'mousemove', t.x, t.y, 0, 0);
    return { ok: true };
  };

  const NON_TEXT_INPUT = new Set(['checkbox', 'radio', 'button', 'submit', 'reset', 'file', 'image', 'range', 'color', 'hidden']);
  const isTextInput = (el) => el.tagName === 'TEXTAREA' || (el.tagName === 'INPUT' && !NON_TEXT_INPUT.has((el.type || 'text').toLowerCase()));

  const actType = (k, val) => {
    let el = null;
    if (k) {
      const f = focus(k, true);
      if (f === 'select') return { select: true };
      if (f === 'file') return { err: 'file upload requires Chrome remote debugging (CDP); the MV3 bridge cannot set local files' };
      el = find(k);
      if (!el) return { err: 'element is gone' };
      if (f !== 'ok') {
        const cr = actClick(k, 0, 0, 'left', 1);
        if (cr && cr.err) return cr;
        const f2 = focus(k, true);
        if (f2 === 'file') return { err: 'file upload requires Chrome remote debugging (CDP); the MV3 bridge cannot set local files' };
        if (f2 !== 'ok') return { err: 'this element does not take typed text (' + f2 + ')' };
      }
      const act = deepActive();
      if (act && el !== act && el.contains(act)) el = act;
    } else {
      el = deepActive();
      if (!el) return { err: 'no focused element to type into' };
    }
    if (el.isContentEditable) {
      if (k) el.textContent = val;
      else el.textContent = (el.textContent || '') + val;
      el.dispatchEvent(new Event('input', { bubbles: true }));
      return { ok: true };
    }
    if (isTextInput(el)) {
      const next = k ? val : (el.value || '') + val;
      const proto = Object.getPrototypeOf(el);
      const d = Object.getOwnPropertyDescriptor(proto, 'value');
      if (d && d.set) d.set.call(el, next); else el.value = next;
      try {
        el.dispatchEvent(new InputEvent('input', { bubbles: true, composed: true, inputType: val ? 'insertText' : 'deleteContentBackward', data: val || null }));
      } catch (e) {
        el.dispatchEvent(new Event('input', { bubbles: true }));
      }
      el.dispatchEvent(new Event('change', { bubbles: true }));
      return { ok: true };
    }
    return { err: 'this element does not take typed text' };
  };

  const actKey = (keyName, code, mods, vk) => {
    const el = deepActive() || document.body || document.documentElement;
    if (!el) return { err: 'no document' };
    const m = mods || {};
    const kc = vk || 0;
    const opts = { key: keyName, code: code || keyName, keyCode: kc, which: kc, ctrlKey: !!m.ctrl, altKey: !!m.alt, shiftKey: !!m.shift, metaKey: !!m.meta, bubbles: true, cancelable: true, composed: true };
    const kd = new KeyboardEvent('keydown', opts);
    const keep = el.dispatchEvent(kd);
    if (keyName === 'Enter' || keyName.length === 1) el.dispatchEvent(new KeyboardEvent('keypress', opts));
    if (keep && keyName === 'Enter' && !m.ctrl && !m.alt && !m.meta) {
      if (['A', 'BUTTON', 'SUMMARY'].includes(el.tagName) && typeof el.click === 'function') {
        el.click();
      } else if (el.form && el.tagName !== 'TEXTAREA') {
        if (typeof el.form.requestSubmit === 'function') el.form.requestSubmit();
        else el.form.submit();
      }
    }
    el.dispatchEvent(new KeyboardEvent('keyup', opts));
    return { ok: true };
  };

  const actWheel = (dx, dy, x, y) => {
    const dpr = devicePixelRatio || 1;
    const lx = dx / dpr, ly = dy / dpr;
    const cx = typeof x === 'number' && Number.isFinite(x) ? x / dpr : innerWidth / 2;
    const cy = typeof y === 'number' && Number.isFinite(y) ? y / dpr : innerHeight / 2;
    const hit = deepElementFromPoint(cx, cy);
    const p = hit ? findScrollerOrSelf(hit.el) : null;
    if (p) {
      p.scrollBy({ left: lx, top: ly, behavior: 'instant' });
      return { ok: true };
    }
    window.scrollBy({ left: lx, top: ly, behavior: 'instant' });
    return { ok: true };
  };

  const exportStorage = () => {
    const dump = (st) => {
      const out = [];
      try {
        for (let i = 0; i < st.length; i++) {
          const k = st.key(i);
          if (k !== null) out.push([k, st.getItem(k) || '']);
        }
      } catch (e) {}
      return out;
    };
    return {
      origin: location.origin,
      url: location.href,
      ua: navigator.userAgent,
      vw: Math.round(innerWidth),
      vh: Math.round(innerHeight),
      sx: window.scrollX,
      sy: window.scrollY,
      dpr: devicePixelRatio || 1,
      local: dump(localStorage),
      session: dump(sessionStorage),
    };
  };

  // Pure DOM/layout geometry check: overlaps between interactive controls or text, clipped overflow,
  // horizontal spill past the viewport, and click targets covered by an unrelated element.
  const layout = () => {
    const vw = innerWidth, vh = innerHeight, dpr = devicePixelRatio || 1;
    const issues = [];
    const MAX = 25;
    const labelOf = (el) => {
      const role = roleOf(el) || el.tagName.toLowerCase();
      const name = clipText(nameOf(el, role) || text(el), 40).replace(/"/g, "'");
      return role + (name ? ' "' + name + '"' : '');
    };
    const isTransparentAncestor = (el) => {
      let cur = el;
      while (cur && cur.nodeType === 1) {
        const cs = getComputedStyle(cur);
        if (cs.display === 'none' || cs.visibility === 'hidden' || parseFloat(cs.opacity) < 0.05) return true;
        cur = cur.parentElement;
      }
      return false;
    };
    const items = [];
    const seen = new Set();
    const inScrollX = (el) => {
      let p = el.parentElement;
      while (p && p !== document.body && p !== document.documentElement) {
        const cs = getComputedStyle(p);
        if ((cs.overflowX === 'auto' || cs.overflowX === 'scroll') && p.scrollWidth > p.clientWidth + 2) return true;
        p = p.parentElement;
      }
      return false;
    };
    for (const { root, ox, oy } of roots()) {
      for (const el of root.querySelectorAll(SEL)) {
        if (seen.has(el) || items.length >= 200) continue;
        seen.add(el);
        const role = roleOf(el);
        if (!role) continue;
        const cs = getComputedStyle(el);
        const r = visibleBox(el, cs);
        if (!r || isTransparentAncestor(el)) continue;
        const x = r.left + ox, y = r.top + oy, w = r.width, h = r.height;
        if (x + w <= 0 || y + h <= 0 || x >= vw || y >= vh) continue;
        const lbl = labelOf(el);
        items.push({ el, lbl, x, y, w, h, interactive: true });
        if (issues.length < MAX && x + w > vw + 2 && !inScrollX(el)) {
          issues.push('offscreen: ' + lbl + ' right=' + Math.round(x + w) + ' > viewport=' + Math.round(vw));
        }
        if (issues.length < MAX && (cs.overflowX === 'hidden' || cs.overflowX === 'clip') && el.scrollWidth > el.clientWidth + 3 && text(el)) {
          issues.push('clipped-x: ' + lbl + ' scroll=' + el.scrollWidth + ' > box=' + el.clientWidth);
        }
        if (issues.length < MAX && (cs.overflowY === 'hidden' || cs.overflowY === 'clip') && el.scrollHeight > el.clientHeight + 3 && text(el)) {
          issues.push('clipped-y: ' + lbl + ' scroll=' + el.scrollHeight + ' > box=' + el.clientHeight);
        }
        if (issues.length < MAX) {
          const cx = r.left + w / 2, cy = r.top + h / 2;
          const dv = el.ownerDocument && el.ownerDocument.defaultView ? el.ownerDocument.defaultView : window;
          if (cx >= 0 && cy >= 0 && cx < dv.innerWidth && cy < dv.innerHeight) {
            const hit = (root.elementFromPoint ? root : el.ownerDocument).elementFromPoint(cx, cy);
            if (hit && hit !== el && !el.contains(hit) && !hit.contains(el)) {
              issues.push('covered: ' + lbl + ' center hit by ' + labelOf(hit));
            }
          }
        }
      }
    }
    // Visible text runs outside interactive elements, to catch buttons overlapping prose.
    const texts = [];
    const clippedParents = new Set();
    if (document.body) {
      const tw = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
      for (let n = tw.nextNode(); n && texts.length < 250; n = tw.nextNode()) {
        const s = clean(n.nodeValue);
        if (s.length < 2) continue;
        const p = n.parentElement;
        if (!p || seen.has(p) || isTransparentAncestor(p)) continue;
        const cs = getComputedStyle(p);
        const range = document.createRange();
        range.selectNodeContents(n);
        const r = range.getBoundingClientRect();
        if (r.width < 2 || r.height < 2 || r.right <= 0 || r.bottom <= 0 || r.left >= vw || r.top >= vh) continue;
        texts.push({ el: p, lbl: 'text "' + clipText(s, 36).replace(/"/g, "'") + '"', x: r.left, y: r.top, w: r.width, h: r.height });
        if (issues.length < MAX && !clippedParents.has(p) && (cs.overflowX === 'hidden' || cs.overflowX === 'clip') && p.scrollWidth > p.clientWidth + 3) {
          clippedParents.add(p);
          issues.push('clipped-x: text "' + clipText(s, 36).replace(/"/g, "'") + '" scroll=' + p.scrollWidth + ' > box=' + p.clientWidth);
        }
      }
    }
    const checkPair = (a, b) => {
      if (a.el === b.el || a.el.contains(b.el) || b.el.contains(a.el)) return;
      const ix = Math.min(a.x + a.w, b.x + b.w) - Math.max(a.x, b.x);
      const iy = Math.min(a.y + a.h, b.y + b.h) - Math.max(a.y, b.y);
      if (ix < 4 || iy < 4) return;
      const minArea = Math.min(a.w * a.h, b.w * b.h);
      if (minArea <= 0 || (ix * iy) / minArea < 0.15) return;
      issues.push('overlap: ' + a.lbl + ' and ' + b.lbl + ' (' + Math.round(ix) + 'x' + Math.round(iy) + 'px)');
    };
    for (let i = 0; i < items.length && issues.length < MAX; i++) {
      for (let j = i + 1; j < items.length && issues.length < MAX; j++) checkPair(items[i], items[j]);
      for (let j = 0; j < texts.length && issues.length < MAX; j++) checkPair(items[i], texts[j]);
    }
    return { vw: Math.round(vw), vh: Math.round(vh), dpr, elements: items.length, texts: texts.length, issues };
  };

  // In-page agent badge + visible virtual cursor (closed Shadow DOM on <html>, pointer-events:none,
  // zero innerHTML and zero <style> tags so Trusted Types and strict style-src CSP never block it).
  let hud = null;
  let hudLabelTimer = null;
  let hudBoxTimer = null;
  const hudInit = () => {
    if (hud && hud.host.isConnected) return true;
    const rootEl = document.documentElement;
    if (!rootEl) return false;
    const stale = rootEl.querySelector('[data-cua-overlay]');
    if (stale) stale.remove();
    const host = document.createElement('div');
    host.setAttribute('data-cua-overlay', '1');
    host.style.cssText = 'position:fixed;inset:0;width:0;height:0;overflow:visible;pointer-events:none;z-index:2147483647;user-select:none;';
    const sh = host.attachShadow({ mode: 'closed' });

    const frame = document.createElement('div');
    frame.style.cssText = 'position:fixed;inset:0;pointer-events:none;box-shadow:inset 0 0 0 3px rgba(37,99,235,0.68);';

    const pill = document.createElement('div');
    pill.style.cssText = 'position:fixed;top:10px;left:50%;transform:translateX(-50%);display:flex;align-items:center;gap:8px;height:28px;padding:0 13px;border-radius:999px;background:rgba(15,23,42,0.94);color:#f8fafc;border:1px solid rgba(96,165,250,0.75);box-shadow:0 4px 16px rgba(0,0,0,0.32);font:600 12px/1 system-ui,-apple-system,"Segoe UI",sans-serif;letter-spacing:0.01em;white-space:nowrap;';
    const dot = document.createElement('span');
    dot.style.cssText = 'width:8px;height:8px;border-radius:50%;background:#3b82f6;box-shadow:0 0 0 3px rgba(59,130,246,0.35);flex:none;';
    try {
      dot.animate(
        [{ boxShadow: '0 0 0 0 rgba(59,130,246,0.7)' }, { boxShadow: '0 0 0 7px rgba(59,130,246,0)' }],
        { duration: 1600, iterations: Infinity, easing: 'ease-out' }
      );
    } catch (e) {}
    const lbl = document.createElement('span');
    lbl.textContent = 'cua-mcp · работает';
    pill.append(dot, lbl);

    const boxEl = document.createElement('div');
    boxEl.style.cssText = 'position:fixed;left:0;top:0;border:2px solid rgba(37,99,235,0.95);background:rgba(59,130,246,0.16);border-radius:6px;box-sizing:border-box;opacity:0;transition:opacity 180ms ease;';

    const rip = document.createElement('div');
    rip.style.cssText = 'position:fixed;left:0;top:0;width:28px;height:28px;margin:-14px 0 0 -14px;border-radius:50%;border:2.5px solid #2563eb;background:rgba(59,130,246,0.24);opacity:0;box-sizing:border-box;';

    const cur = document.createElement('div');
    const startX = Math.max(24, Math.round((innerWidth || 1280) / 2 + 120));
    const startY = 48;
    cur.style.cssText = 'position:fixed;left:0;top:0;display:flex;align-items:flex-start;will-change:transform;transition:transform 150ms cubic-bezier(0.22,1,0.36,1);filter:drop-shadow(0 2px 5px rgba(0,0,0,0.42));transform:translate3d(' + startX + 'px,' + startY + 'px,0);';
    const SVG_NS = 'http://www.w3.org/2000/svg';
    const svg = document.createElementNS(SVG_NS, 'svg');
    svg.setAttribute('width', '26');
    svg.setAttribute('height', '26');
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('fill', 'none');
    const path = document.createElementNS(SVG_NS, 'path');
    path.setAttribute('d', 'M2 2L9.5 21L12.6 13.4L20.5 10.5L2 2Z');
    path.setAttribute('fill', '#2563eb');
    path.setAttribute('stroke', '#ffffff');
    path.setAttribute('stroke-width', '2');
    path.setAttribute('stroke-linejoin', 'round');
    svg.appendChild(path);
    const tag = document.createElement('span');
    tag.textContent = 'cua';
    tag.style.cssText = 'margin:16px 0 0 -2px;padding:2px 7px;border-radius:999px;background:#2563eb;color:#ffffff;border:1.5px solid #ffffff;font:700 11px/1.1 system-ui,-apple-system,"Segoe UI",sans-serif;letter-spacing:0.02em;';
    cur.append(svg, tag);

    sh.append(frame, boxEl, rip, cur, pill);
    rootEl.appendChild(host);
    hud = { host, lbl, boxEl, rip, cur };
    return true;
  };
  const hudMove = (x, y, isClick, label, rx, ry, rw, rh) => {
    if (!hudInit()) return false;
    const cx = Math.round(Number(x) || 0);
    const cy = Math.round(Number(y) || 0);
    hud.cur.style.transform = 'translate3d(' + cx + 'px,' + cy + 'px,0)';
    if (label) {
      hud.lbl.textContent = 'cua-mcp · ' + label;
      clearTimeout(hudLabelTimer);
      hudLabelTimer = setTimeout(() => { if (hud) hud.lbl.textContent = 'cua-mcp · работает'; }, 1600);
    }
    if (rw > 0 && rh > 0) {
      hud.boxEl.style.left = Math.round(rx) + 'px';
      hud.boxEl.style.top = Math.round(ry) + 'px';
      hud.boxEl.style.width = Math.round(rw) + 'px';
      hud.boxEl.style.height = Math.round(rh) + 'px';
      hud.boxEl.style.opacity = '1';
      clearTimeout(hudBoxTimer);
      hudBoxTimer = setTimeout(() => { if (hud) hud.boxEl.style.opacity = '0'; }, 900);
    }
    if (isClick) {
      hud.rip.style.left = cx + 'px';
      hud.rip.style.top = cy + 'px';
      try {
        hud.rip.animate(
          [{ transform: 'scale(0.35)', opacity: 0.95 }, { transform: 'scale(2.1)', opacity: 0 }],
          { duration: 420, easing: 'cubic-bezier(0.16, 1, 0.3, 1)' }
        );
      } catch (e) {}
    }
    return true;
  };
  const hudKey = (k, isClick, label) => {
    const el = find(k);
    if (!el) return false;
    const { ox, oy } = frameOffset(el);
    const r = el.getBoundingClientRect();
    if (r.width < 1 || r.height < 1) return false;
    return hudMove(r.left + ox + r.width / 2, r.top + oy + r.height / 2, isClick, label, r.left + ox, r.top + oy, r.width, r.height);
  };
  const hudOff = () => {
    clearTimeout(hudLabelTimer);
    clearTimeout(hudBoxTimer);
    if (hud && hud.host.isConnected) hud.host.remove();
    const stale = document.documentElement && document.documentElement.querySelector('[data-cua-overlay]');
    if (stale) stale.remove();
    hud = null;
    return true;
  };

  const captchaState = () => {
    let checked = false, loading = false, tiles = 0, ready = false;
    for (const { root } of roots()) {
      if (root.querySelector('[aria-checked="true"], .recaptcha-checkbox-checked')) checked = true;
      const resp = root.querySelector('textarea[name="g-recaptcha-response"], textarea[name="h-captcha-response"], input[name="cf-turnstile-response"]');
      if (resp && String(resp.value || '').trim().length > 10) checked = true;
      const verifying = root.querySelector('[role="checkbox"][aria-disabled="true"]:not([aria-checked="true"]), .recaptcha-checkbox-loading, .cf-turnstile [aria-busy="true"]');
      if (verifying) loading = true;
      const spin = root.querySelector('.recaptcha-checkbox-spinner, .recaptcha-checkbox-spinner-gif, #verifying-text');
      if (spin) {
        const cs = getComputedStyle(spin);
        if (cs.display !== 'none' && cs.visibility !== 'hidden' && parseFloat(cs.opacity || '1') > 0.05) loading = true;
      }
      const ts = Array.from(root.querySelectorAll('.rc-imageselect-tile, .task-image'));
      if (ts.length > 0) {
        tiles += ts.length;
        const fading = ts.some((t) => {
          if (t.classList.contains('rc-imageselect-dynamic-selected')) return true;
          const op = parseFloat(getComputedStyle(t).opacity || '1');
          const img = t.querySelector('img');
          const iop = img ? parseFloat(getComputedStyle(img).opacity || '1') : 1;
          return op < 0.95 || iop < 0.95;
        });
        if (fading) loading = true;
        let loaded = 0;
        for (const t of ts) {
          const img = t.querySelector('img');
          if (img) {
            if (img.complete && img.naturalWidth > 0) loaded++;
          } else {
            const bg = t.querySelector('.image');
            if (!bg || getComputedStyle(bg).backgroundImage !== 'none') loaded++;
          }
        }
        if (ts.length >= 4 && loaded === ts.length && !fading) ready = true;
      } else {
        // Modern canvas-based challenges (e.g. hCaptcha): verify the canvas actually painted pixels.
        const cvs = Array.from(root.querySelectorAll('canvas'));
        for (const cv of cvs) {
          const r = cv.getBoundingClientRect();
          if (r.width < 180 || r.height < 180) continue;
          const cs = getComputedStyle(cv);
          if (cs.display === 'none' || cs.visibility === 'hidden' || parseFloat(cs.opacity || '1') < 0.05) continue;
          let painted = true;
          try {
            const ctx = cv.getContext('2d');
            if (ctx && cv.width > 8 && cv.height > 8) {
              const d0 = ctx.getImageData(Math.floor(cv.width * 0.2), Math.floor(cv.height * 0.2), 1, 1).data;
              let diff = false;
              for (const [fx, fy] of [[0.5, 0.25], [0.8, 0.25], [0.25, 0.5], [0.5, 0.5], [0.75, 0.5], [0.25, 0.75], [0.75, 0.75]]) {
                const p = ctx.getImageData(Math.floor(cv.width * fx), Math.floor(cv.height * fy), 1, 1).data;
                if (Math.abs(p[0] - d0[0]) + Math.abs(p[1] - d0[1]) + Math.abs(p[2] - d0[2]) + Math.abs(p[3] - d0[3]) > 16) {
                  diff = true;
                  break;
                }
              }
              painted = diff;
            }
          } catch {}
          if (painted) ready = true;
          else loading = true;
        }
      }
    }
    return { checked, loading, tiles, ready };
  };

  const styles = (query) => {
    const q = (query || '').trim();
    const nodes = new Set();
    const add = el => { if (el && nodes.size < 5) nodes.add(el); };
    const point = q.match(/^(-?[\d.]+)\s*,\s*(-?[\d.]+)$/);
    if (!q) {
      add(document.documentElement);
      add(document.body);
      for (const sel of ['header,nav', 'main,h1', 'button,[role=button]', 'input:not([type=hidden])']) {
        const el = Array.from(document.querySelectorAll(sel)).find(el => visibleBox(el));
        if (el) nodes.add(el);
      }
    } else if (q.startsWith('key=')) {
      add(find(q.slice(4)));
    } else if (point) {
      add(document.elementFromPoint(+point[1] / devicePixelRatio, +point[2] / devicePixelRatio));
    } else if (q.startsWith('css=')) {
      const css = q.slice(4);
      try {
        for (const el of document.querySelectorAll(css)) { add(el); if (nodes.size === 5) break; }
        if (!nodes.size) for (const {root} of roots()) {
          if (!root.host || root.mode !== 'open') continue;
          for (const el of root.querySelectorAll(css)) { add(el); if (nodes.size === 5) break; }
          if (nodes.size === 5) break;
        }
      } catch (_) { return 'Invalid CSS selector'; }
    } else {
      const needle = q.toLowerCase();
      for (const {root} of roots()) {
        for (const el of root.querySelectorAll(SEL + ',h1,h2,h3,p,label,span')) {
          if (visibleBox(el) && (nameOf(el, roleOf(el)) || text(el)).toLowerCase().includes(needle)) add(el);
          if (nodes.size === 5) break;
        }
        if (nodes.size === 5) break;
      }
    }
    const fields = ['fontFamily','fontSize','fontWeight','lineHeight','letterSpacing','color','backgroundColor',
      'backgroundImage','border','borderRadius','boxShadow','display','position','gap','padding','opacity','zIndex'];
    const lines = [];
    for (const el of nodes) {
      const r = el.getBoundingClientRect();
      const cs = el.ownerDocument.defaultView.getComputedStyle(el);
      const rect = [r.x, r.y, r.width, r.height].map(Math.round).join(',');
      lines.push(el.localName + (el.id ? '#' + clipText(el.id, 60) : '') + ' [' + rect + '] ' +
        fields.map(k => k + '=' + clipText(cs[k], 96)).join(' '));
    }
    if (!nodes.size) lines.push('(no matching elements)');
    const vars = new Set();
    const scan = rules => {
      for (const rule of rules) {
        if (vars.size >= 25) return;
        if (rule.selectorText && rule.selectorText.includes(':root')) {
          for (const name of rule.style) {
            if (name.startsWith('--')) vars.add(name);
            if (vars.size === 25) break;
          }
        }
        if (rule.cssRules) scan(rule.cssRules);
      }
    };
    for (const sheet of document.styleSheets) {
      try { scan(sheet.cssRules); } catch (_) {}
    }
    const rootStyle = getComputedStyle(document.documentElement);
    if (vars.size) lines.push(':root ' + Array.from(vars, k => k + '=' + clipText(rootStyle.getPropertyValue(k).trim(), 60)).join(' '));
    const fonts = new Set();
    for (const font of document.fonts || []) {
      if (font.status === 'loaded') fonts.add(font.family);
      if (fonts.size === 15) break;
    }
    lines.push('loaded fonts: ' + Array.from(fonts).join(', '));
    return clipText(lines.join('\n'), 4000);
  };

  // The parse grammar is data only. Split outside CSS strings, attribute selectors and :is(...).
  const splitQuery = (s, sep) => {
    let quote = '', depth = 0, start = 0;
    const parts = [];
    for (let i = 0; i < s.length; i++) {
      const c = s[i];
      if (c === '\\') { i++; continue; }
      if (quote) { if (c === quote) quote = ''; continue; }
      if (c === '"' || c === "'") quote = c;
      else if (c === '[' || c === '(') depth++;
      else if (c === ']' || c === ')') depth--;
      else if (!depth && c === sep) { parts.push(s.slice(start, i).trim()); start = i + 1; }
    }
    parts.push(s.slice(start).trim());
    return parts;
  };

  const parseText = s => clipText(String(s ?? ''), 4096).replace(/[\uD800-\uDFFF]/gu, '\uFFFD');
  const attr = (el, name) => el?.getAttribute?.(name) ?? '';
  const absolute = (el, name) => {
    let raw = (name === 'src' && el?.currentSrc) || el?.[name] || attr(el, name);
    if (!raw || typeof raw !== 'string') return '';
    try { raw = new URL(raw, el.ownerDocument?.baseURI || document.baseURI).href; } catch {}
    return parseText(raw);
  };
  const tableSelector = 'table,[role="table"],[role="grid"]';
  const parseTable = (table, limit) => {
    const rows = [], headers = [], pending = [];
    const tr = table.rows || table.querySelectorAll('tr,[role="row"]');
    let width = 0, size = 0;
    for (const row of tr) {
      if (row.closest && row.closest(tableSelector) !== table) continue;
      const cells = row.cells || row.querySelectorAll('th,td,[role="cell"],[role="gridcell"],[role="columnheader"],[role="rowheader"]');
      const line = [];
      for (const [i, span] of pending.entries()) {
        if (span?.left > 0) { line[i] = span.value; span.left--; }
      }
      let col = 0, heading = cells.length > 0;
      for (const cell of cells) {
        while (line[col] !== undefined) col++;
        if (col >= 256) break;
        if (cell.localName !== 'th' && attr(cell, 'role') !== 'columnheader') heading = false;
        const span = (k, fallback) => Math.min(256, Math.max(1, parseInt(attr(cell, 'aria-' + k) || attr(cell, k) || fallback, 10) || 1));
        const w = span('colspan', cell.colSpan);
        const h = attr(cell, 'rowspan') === '0' ? (row.parentElement?.rows?.length ?? tr.length) - (row.sectionRowIndex || 0) : span('rowspan', cell.rowSpan);
        const value = parseText(text(cell));
        for (let j = 0; j < w && col < 256; j++, col++) {
          line[col] = value;
          if (h > 1) pending[col] = { value, left: h - 1 };
        }
      }
      width = Math.max(width, line.length);
      size += JSON.stringify(line).length;
      if (size > limit || rows.length >= 1000) break;
      if (!rows.length && (heading || row.parentElement?.localName === 'thead')) {
        line.forEach((v, i) => { if (v && headers[i] !== v) headers[i] = headers[i] ? headers[i] + ' / ' + v : v; });
      } else if (line.length) rows.push(line);
    }
    for (const row of rows) for (let i = 0; i < width; i++) row[i] ??= '';
    return { headers, rows };
  };

  const parse = (query, details = false) => {
    const q = String(query || '').trim() || 'auto';
    const sources = roots();
    function* all(selector) {
      for (const { root } of sources) {
        let els;
        try { els = root.querySelectorAll(selector); }
        catch { throw new Error('Invalid CSS selector: ' + selector); }
        for (const el of els) if (!isOverlayNode(el)) yield el;
      }
    }
    const keys = [], scrolls = new Map();
    const track = el => {
      if (!details) return;
      const doc = el.ownerDocument || document;
      const sc = findScrollerOrSelf(el, 'y') || doc.scrollingElement || doc.documentElement;
      if (sc && sc.scrollHeight > sc.clientHeight) scrolls.set(sc, (scrolls.get(sc) || 0) + 1);
    };
    // Bound the serialized view before crossing the bridge. Never slice serialized JSON.
    const collect = (els, make, limit = 120000) => {
      const out = [];
      for (const el of els) {
        const value = make(el);
        if (value == null) continue;
        limit -= JSON.stringify(value).length + 1;
        if (limit < 0) break;
        track(el);
        out.push(value);
        if (out.length >= 1500) break;
      }
      return out;
    };
    const links = (filter, limit) => {
      const seen = new Set();
      return collect(all('a[href],area[href]'), el => {
        const href = absolute(el, 'href');
        const label = parseText(text(el) || attr(el, 'aria-label') || attr(el, 'alt'));
        if (!href || seen.has(href) || !(label + ' ' + href).toLowerCase().includes(filter)) return;
        seen.add(href);
        const title = parseText(attr(el, 'title'));
        return { text: label, href, ...(title && { title }) };
      }, limit);
    };
    const tables = (filter, limit = 120000) => collect(all(tableSelector), el => {
      if (filter) {
        let matches = false;
        try { matches = el.matches(filter); } catch {}
        if (!matches && ![el.id, attr(el, 'aria-label'), text(el)].join(' ').toLowerCase().includes(filter.toLowerCase())) return;
      }
      return parseTable(el, limit - 128);
    }, limit);
    const metadata = () => {
      const meta = Object.create(null), json_ld = [], json = [];
      let budget = 60000, skipped = 0;
      for (const el of all('meta,link[rel~="canonical"]')) {
        const canonical = el.localName === 'link';
        const k = canonical ? 'canonical' : attr(el, 'property') || attr(el, 'name') || attr(el, 'http-equiv');
        const val = canonical ? absolute(el, 'href') : parseText(attr(el, 'content'));
        if ((budget -= k.length + val.length + 6) < 0) break;
        if (k && val) meta[k] ??= val;
      }
      budget = 80000;
      for (const el of all('script[type],script#__NEXT_DATA__')) {
        const type = (attr(el, 'type') || el.type || '').split(';')[0].trim().toLowerCase();
        if (type !== 'application/ld+json' && type !== 'application/json' && el.id !== '__NEXT_DATA__') continue;
        const raw = el.textContent || '';
        if (!raw) continue;
        if (raw.length > 2000000) { skipped++; continue; }
        try {
          const value = JSON.parse(raw);
          const encoded = JSON.stringify(value);
          // Keep well within the CDP/serde recursion limit even for untrusted scripts.
          if (encoded.length > budget || /\\u[dD][89a-fA-F][\da-fA-F]{2}/.test(encoded)) { skipped++; continue; }
          let depth = 0, max = 0;
          for (const c of encoded.replace(/"(?:\\.|[^"\\])*"/g, '')) {
            if (c === '[' || c === '{') max = Math.max(max, ++depth);
            if (c === ']' || c === '}') depth--;
          }
          if (max > 64) { skipped++; continue; }
          budget -= encoded.length + 1;
          (type === 'application/ld+json' ? json_ld : json).push(value);
        } catch { /* malformed or excessively deep script */ }
      }
      const microdata = collect(all('[itemscope]'), el => {
        const properties = Object.create(null);
        let left = 12000;
        for (const child of el.querySelectorAll('[itemprop]')) {
          if (child.parentElement?.closest('[itemscope]') !== el) continue;
          const val = parseText(attr(child, 'content') || absolute(child, 'href') || absolute(child, 'src') || attr(child, 'datetime') || text(child));
          const name = attr(child, 'itemprop');
          if ((left -= name.length + val.length + 6) < 0) break;
          properties[name] = val;
        }
        return { type: parseText(attr(el, 'itemtype')), properties };
      }, 24000);
      return { url: parseText(document.URL || globalThis.location?.href), title: parseText(document.title), meta, json_ld, json, microdata,
        ...(skipped && { skipped_json_blocks: skipped }) };
    };
    function* repeated() {
      const selector = 'article,li,tr,[role="article"],[role="listitem"],[role="row"],[data-mid],[data-message-id],.message,.card,.bubble,[data-testid="tweet"],[role="feed"] > *';
      for (const { root } of sources) {
        const matches = root.querySelectorAll(selector);
        const ancestors = new Set();
        for (const el of matches) {
          for (let p = el.parentElement; p && !ancestors.has(p); p = p.parentElement) ancestors.add(p);
          if (!isOverlayNode(el) && !el.parentElement?.closest?.(selector)) yield el;
        }
        // Unmarked virtual lists often have sibling divs with one shared class.
        const groups = new Map();
        for (const el of root.querySelectorAll('div,section,a,[data-id]')) {
          if (!el.parentElement || isOverlayNode(el)) continue;
          if (ancestors.has(el) || (matches.length && el.closest?.(selector))) continue;
          let group = groups.get(el.parentElement);
          if (!group) groups.set(el.parentElement, group = new Map());
          const kind = el.localName + '.' + (el.classList?.[0] || '');
          if (!group.has(kind)) group.set(kind, []);
          group.get(kind).push(el);
        }
        for (const group of groups.values()) for (const siblings of group.values()) {
          if (siblings.length >= (matches.length ? 3 : 2)) yield* siblings;
        }
      }
    }
    const items = (selector, fields, limit) => {
      const cols = fields == null ? null : splitQuery(fields, ',').map(part => {
        const eq = part.indexOf('=');
        if (eq < 1) throw new Error('Expected field=selector@attr');
        const [sel, name = 'text', extra] = splitQuery(part.slice(eq + 1), '@');
        if (extra != null || !name) throw new Error('Invalid attribute projection');
        return [part.slice(0, eq).trim(), sel, name];
      });
      return collect(selector ? all(selector) : repeated(), el => {
        const id = parseText(attr(el, 'data-mid') || attr(el, 'data-id') || attr(el, 'data-message-id') || el.id || attr(el, 'id'));
        const test = parseText(attr(el, 'data-testid'));
        const label = parseText(text(el));
        const first = sel => el.matches?.(sel) ? el : el.querySelector?.(sel);
        const href = absolute(first('a[href]'), 'href');
        const src = absolute(first('img,video,audio,source'), 'src');
        const timeEl = first('time');
        const time = timeEl && parseText(attr(timeEl, 'datetime') || text(timeEl));
        const row = { text: label };
        if (id || test) row.id = id || test;
        if (href) row.href = href;
        if (src) row.src = src;
        if (time) row.time = time;
        if (!selector && !label && !id && !href && !src) return;
        const result = !cols ? row : Object.fromEntries(cols.map(([field, sel, name]) => {
          const target = sel ? el.querySelector(sel) : el;
          let value = '';
          if (target) {
            if (name === 'text') value = text(target);
            else if (name === 'html') value = target.innerHTML;
            else if (name === 'href' || name === 'src') value = absolute(target, name);
            else if (name === 'value') value = target.type === 'password' ? '•••' : target.value ?? attr(target, name);
            else value = attr(target, name);
          }
          return [field, parseText(value)];
        }));
        // A test ID can be shared by an entire feed. Include content and projected attributes.
        if (details) {
          const identity = id || JSON.stringify([test, href, label, src, time, cols && result]);
          let hash = 2166136261;
          for (let i = 0; i < identity.length; i++) hash = Math.imul(hash ^ identity.charCodeAt(i), 16777619);
          const frame = el.ownerDocument?.defaultView?.frameElement;
          const prefix = frame ? key(frame) + ':' : '';
          keys.push(prefix + (id && id.length < 128 ? 'id:' + id : 'hash:' + (hash >>> 0)));
        }
        return result;
      }, limit);
    };
    const mode = /^(links|media|tables)(?::([\s\S]*))?$/.exec(q);
    const filter = (mode?.[2] || '').trim();
    let data;
    if (q === 'auto') data = { ...metadata(), tables: tables('', 125000), items: items(null, null, 60000), links: links('', 40000) };
    else if (q === 'meta' || q === 'json') data = metadata();
    else if (mode?.[1] === 'links') data = links(filter.toLowerCase());
    else if (mode?.[1] === 'tables') data = tables(filter);
    else if (mode?.[1] === 'media') {
      data = collect(all('img,video,audio'), el => {
        const tag = el.localName, alt = parseText(attr(el, 'alt') || attr(el, 'aria-label') || attr(el, 'title'));
        const src = absolute(el, 'src') || absolute(el.querySelector?.('source'), 'src');
        if (![src, alt, tag].join(' ').toLowerCase().includes(filter.toLowerCase())) return;
        return { tag, src, alt, width: el.naturalWidth || el.videoWidth || el.width || 0, height: el.naturalHeight || el.videoHeight || el.height || 0 };
      });
    } else if (q === 'items') data = items();
    else {
      const [sel, fields, extra] = splitQuery(q.replace(/^css=/, ''), '|');
      if (!sel || extra != null) throw new Error('Expected a CSS selector and optional | field=selector@attr');
      data = items(sel, fields);
    }
    if (!details) return data;
    let score = 0, scroller = null;
    for (const [el, count] of scrolls) {
      const weight = Math.sqrt(count) * el.clientHeight * (el.clientWidth || 1);
      if (weight > score) { score = weight; scroller = key(el); }
    }
    keys.length = Math.min(keys.length, (Array.isArray(data) ? data : data.items || []).length);
    return { data, keys, score, scroller };
  };

  // Only act invokes this. A row used as an anchor may unmount on the first scroll.
  let lastAnchor;
  const parseScroll = (k, x, y, up) => {
    const el = k ? find(k) : null;
    let sc;
    if (el) {
      sc = findScrollerOrSelf(el, 'y') || el.ownerDocument.scrollingElement || el.ownerDocument.documentElement;
      lastAnchor = { k, ref: new WeakRef(sc) };
    } else if (k) {
      sc = lastAnchor?.k === k && lastAnchor.ref.deref();
      if (!sc?.isConnected) throw new Error('parse scroll container is gone');
    } else {
      sc = scrollTargetAt(x, y).sc;
    }
    if (!sc) return false;
    const before = sc.scrollTop;
    // Do not clamp negative offsets in column-reverse chats.
    const top = before + (up ? -1 : 1) * Math.max(1, Math.floor(sc.clientHeight * 0.8));
    if (sc.scrollTo) sc.scrollTo({ top, behavior: 'instant' });
    else sc.scrollTop = top;
    return before !== sc.scrollTop;
  };

  window.__cua = {
    parse, parseScroll,
    snap, point, box, view, focus, setValue, valueNow, select, findOption, check, wait, settle, loc, findLoc, el: find,
    deepActive, deepElementFromPoint,
    addShadowRoot, actClick, actHover, actDrag, actMouse, actType, actKey, actWheel, exportStorage, layout, styles, captchaState, hudInit, hudMove, hudKey, hudOff,
    text: () => clipText(bodyText(), 60000), textIn, scrollInfo, scrollNudge, fp: () => location.href + '#' + muts, waitQuiet,
    selection: () => String(window.getSelection ? window.getSelection() : ''),
  };
  return 'installed';
})()
