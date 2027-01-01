function parseSearchQuery(raw) {
  var src = String(raw || '').trim();
  if (!src) return [];
  var rawTokens = [];
  var text = '';
  var started = false;
  var inQuote = false;
  var sawQuote = false;
  var negated = false;
  var unquotedColonIdx = -1;

  for (var i = 0; i < src.length; i++) {
    var ch = src.charAt(i);
    if (!inQuote && /\s/.test(ch)) {
      if (started) {
        rawTokens.push({ negated: negated, text: text, unquotedColonIdx: unquotedColonIdx });
        text = '';
        started = false;
        sawQuote = false;
        negated = false;
        unquotedColonIdx = -1;
      }
      continue;
    }
    if (ch === '"') {
      inQuote = !inQuote;
      sawQuote = true;
      started = true;
      continue;
    }
    if (!started && !inQuote && ch === '-' && i + 1 < src.length && !/\s/.test(src.charAt(i + 1))) {
      negated = true;
      started = true;
      continue;
    }
    started = true;
    if (!sawQuote && !inQuote && ch === ':' && unquotedColonIdx === -1) {
      unquotedColonIdx = text.length;
    }
    text += ch;
  }
  if (started) {
    rawTokens.push({ negated: negated, text: text, unquotedColonIdx: unquotedColonIdx });
  }

  var validQuals = {
    ws: true,
    cl: true,
    kind: true,
    role: true,
    action: true,
    is: true,
    ext: true
  };
  var out = [];
  for (var j = 0; j < rawTokens.length; j++) {
    var item = rawTokens[j];
    var tok = item.text;
    var colonIdx = item.unquotedColonIdx;
    var qualifier = null;
    var val = tok;
    if (colonIdx > 0) {
      var maybeQual = tok.slice(0, colonIdx).toLowerCase();
      if (validQuals[maybeQual]) {
        qualifier = maybeQual;
        val = tok.slice(colonIdx + 1);
      }
    }
    val = val.toLowerCase();
    if (!val) continue;
    out.push({ negated: item.negated, qualifier: qualifier, value: val });
  }
  return out;
}

function pxInitWorkbench(engine) {
  if (typeof document === 'undefined' || !engine) return;

  var state = {
    theme: 'dark',
    cvd: false,
    diffMode: 'unified',
    wordDiff: true,
    syntax: true,
    wrap: false,
    facets: {
      ws: [],
      kind: [],
      status: [],
      action: []
    },
    query: '',
    currentKey: null,
    hunkIdx: 0,
    hunkCount: 0,
    grTab: 'overlaps',
    suppressHashSync: false
  };

  function actionMeta(action) {
    if (action === 'add' || action === 'import') return ['act-add', 'A'];
    if (action === 'branch') return ['act-branch', 'B'];
    if (action === 'delete') return ['act-del', 'D'];
    if (action === 'move/add') return ['act-move', 'R'];
    if (action === 'move/delete') return ['act-del', 'R'];
    if (action === 'integrate') return ['act-int', 'I'];
    if (action === 'purge') return ['act-del', 'X'];
    if (action === 'archive') return ['act-muted', 'X'];
    return ['act-edit', 'M'];
  }

  function splitPath(depotPath) {
    var p = depotPath || '';
    var idx = p.lastIndexOf('/');
    if (idx < 0) return ['', p];
    var dir = p.slice(0, idx);
    if (dir.indexOf('//depot/') === 0) dir = dir.slice(8);
    else if (dir.indexOf('//') === 0) dir = dir.slice(2);
    return [dir + '/', p.slice(idx + 1)];
  }

  var diffsEl = document.getElementById('px-diffs-data');
  var metaEl = document.getElementById('px-meta-data');
  var diffs = {};
  var meta = { initial_key: null, review_urls: {} };
  try { if (diffsEl) diffs = JSON.parse(diffsEl.textContent || '{}'); } catch (_e) {}
  try { if (metaEl) meta = JSON.parse(metaEl.textContent || '{}'); } catch (_e) {}
  state.currentKey = meta.initial_key || null;

  var workbench = document.getElementById('px-workbench');
  var treeEl = document.getElementById('px-tree');
  var treeEmptyEl = document.getElementById('px-tree-empty');
  var treeEmptyMsgEl = document.getElementById('px-tree-empty-msg');
  var treeEmptyActionsEl = document.getElementById('px-tree-empty-actions');
  var searchInput = document.getElementById('px-search');
  var searchCountEl = document.getElementById('px-search-count');
  var filterStatusEl = document.getElementById('px-filter-status');
  var searchClearBtn = document.getElementById('px-search-clear');
  var activeChipsEl = document.getElementById('px-active-chips');
  var wsStripEl = document.getElementById('px-ws-strip');
  var filterToolbarEl = document.getElementById('px-filter-toolbar');
  var resetFiltersBtn = document.getElementById('px-reset-filters');
  var alertPrevBtn = document.getElementById('px-alert-prev');
  var alertNextBtn = document.getElementById('px-alert-next');
  var expandAllBtn = document.getElementById('px-expand-all');
  var collapseAllBtn = document.getElementById('px-collapse-all');
  var guardrailsEl = document.getElementById('px-guardrails');
  var grToggleBtn = document.getElementById('px-gr-toggle');
  var grFilterOverlapsBtn = document.getElementById('px-gr-filter-overlaps');
  var splitterEl = document.getElementById('px-splitter');

  var themeBtn = document.getElementById('px-btn-theme');
  var themeLbl = document.getElementById('px-theme-lbl');
  var cvdBtn = document.getElementById('px-btn-cvd');
  var helpBtn = document.getElementById('px-btn-help');
  var helpPop = document.getElementById('px-shortcuts-popover');
  var helpCloseBtn = document.getElementById('px-pop-close');

  var actEl = document.getElementById('px-diff-act');
  var pathEl = document.getElementById('px-diff-path');
  var dirEl = document.getElementById('px-diff-dir');
  var nameEl = document.getElementById('px-diff-name');
  var copyBtn = document.getElementById('px-copy-path');
  var badgesEl = document.getElementById('px-diff-badges');
  var revsEl = document.getElementById('px-diff-revs');
  var reviewLinkEl = document.getElementById('px-diff-review-link');
  var subEl = document.getElementById('px-diff-subbar');
  var statEl = document.getElementById('px-diff-stat');
  var bodyEl = document.getElementById('px-diff-body');
  var hunkPosEl = document.getElementById('px-hunk-pos');
  var hunkPrevBtn = document.getElementById('px-hunk-prev');
  var hunkNextBtn = document.getElementById('px-hunk-next');

  var modeUnifiedBtn = document.getElementById('px-mode-unified');
  var modeSplitBtn = document.getElementById('px-mode-split');
  var optWordBtn = document.getElementById('px-opt-word');
  var optSyntaxBtn = document.getElementById('px-opt-syntax');
  var optWrapBtn = document.getElementById('px-opt-wrap');

  var tplChev = document.getElementById('px-tpl-chev');
  var tplBin = document.getElementById('px-tpl-bin');
  var tplOk = document.getElementById('px-tpl-ok');

  function loadPref(k, fallback) {
    try {
      var v = window.localStorage.getItem(k);
      return v === null ? fallback : v;
    } catch (_e) { return fallback; }
  }
  function savePref(k, v) {
    try { window.localStorage.setItem(k, String(v)); } catch (_e) {}
  }

  function prefersReducedMotion() {
    return typeof window !== 'undefined' && window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  }

  function makeEl(tag, cls, text, title) {
    var el = document.createElement(tag);
    if (cls) el.className = cls;
    if (text !== undefined && text !== null) el.textContent = text;
    if (title) el.title = title;
    return el;
  }

  function cloneIcon(tpl) {
    return tpl ? tpl.cloneNode(true) : document.createElement('span');
  }

  function makeDiffstatPips(added, deleted) {
    if (!(added + deleted)) return null;
    var ratio = engine.statRatio(added, deleted, 5);
    var wrap = makeEl('span', 'stat-pips', null, '+' + added + ' -' + deleted);
    wrap.setAttribute('aria-hidden', 'true');
    for (var i = 0; i < ratio.addBlocks; i++) wrap.appendChild(makeEl('i', 'pip pip-add'));
    for (var j = 0; j < ratio.delBlocks; j++) wrap.appendChild(makeEl('i', 'pip pip-del'));
    for (var k = 0; k < ratio.neutralBlocks; k++) wrap.appendChild(makeEl('i', 'pip pip-neu'));
    return wrap;
  }

  /* ---- Theme, CVD, Help Popover ---- */
  function applyTheme(t) {
    state.theme = t === 'light' ? 'light' : 'dark';
    if (state.theme === 'light') {
      document.documentElement.setAttribute('data-theme', 'light');
    } else {
      document.documentElement.removeAttribute('data-theme');
    }
    if (themeBtn) themeBtn.setAttribute('aria-pressed', String(state.theme === 'light'));
    if (themeLbl) themeLbl.textContent = state.theme === 'light' ? 'Light' : 'Dark';
    savePref('px-theme', state.theme);
  }

  function applyCvd(on) {
    state.cvd = !!on;
    if (state.cvd) document.documentElement.setAttribute('data-cvd', 'true');
    else document.documentElement.removeAttribute('data-cvd');
    if (cvdBtn) cvdBtn.setAttribute('aria-pressed', String(state.cvd));
    savePref('px-cvd', state.cvd ? '1' : '0');
  }

  var lastHelpFocus = null;
  function setHelpOpen(open, restoreFocus) {
    if (!helpPop || !helpBtn) return;
    var wasOpen = !helpPop.classList.contains('hidden');
    var nextOpen = !!open;
    helpPop.classList.toggle('hidden', !nextOpen);
    helpBtn.setAttribute('aria-expanded', String(nextOpen));
    if (nextOpen && !wasOpen) {
      lastHelpFocus = (document.activeElement && document.activeElement !== document.body)
        ? document.activeElement
        : helpBtn;
      if (helpCloseBtn && typeof helpCloseBtn.focus === 'function') {
        helpCloseBtn.focus();
      }
    } else if (!nextOpen && wasOpen) {
      var target = (lastHelpFocus && (!document.contains || document.contains(lastHelpFocus)))
        ? lastHelpFocus
        : helpBtn;
      lastHelpFocus = null;
      if (restoreFocus !== false && target && typeof target.focus === 'function') {
        target.focus();
      }
    }
  }

  /* ---- Guardrails Drawer ---- */
  function openGuardrails(tab, toggleIfSame) {
    if (!guardrailsEl) return;
    var isOpen = guardrailsEl.classList.contains('open');
    if (toggleIfSame && isOpen && state.grTab === tab) {
      setGuardrailsOpen(false);
      return;
    }
    state.grTab = tab;
    setGuardrailsOpen(true);
    var tabs = guardrailsEl.querySelectorAll('[data-gr-tab]');
    for (var i = 0; i < tabs.length; i++) {
      var active = tabs[i].getAttribute('data-gr-tab') === tab;
      tabs[i].classList.toggle('active', active);
      tabs[i].setAttribute('aria-selected', String(active));
    }
    var pOvl = document.getElementById('px-panel-overlaps');
    var pGate = document.getElementById('px-panel-gates');
    if (pOvl) pOvl.classList.toggle('hidden', tab !== 'overlaps');
    if (pGate) pGate.classList.toggle('hidden', tab !== 'gates');
  }

  function setGuardrailsOpen(open) {
    if (!guardrailsEl || !grToggleBtn) return;
    guardrailsEl.classList.toggle('open', !!open);
    grToggleBtn.setAttribute('aria-expanded', String(!!open));
  }

  /* ---- Draggable Splitter ---- */
  function setRailWidth(px) {
    if (!workbench) return;
    var clamped = Math.max(260, Math.min(640, Math.round(px)));
    workbench.style.setProperty('--rail-w', clamped + 'px');
    if (splitterEl) splitterEl.setAttribute('aria-valuenow', String(clamped));
    savePref('px-rail-w', clamped);
  }

  if (splitterEl && workbench) {
    var savedW = parseInt(loadPref('px-rail-w', ''), 10);
    if (savedW >= 260 && savedW <= 640) {
      workbench.style.setProperty('--rail-w', savedW + 'px');
      splitterEl.setAttribute('aria-valuenow', String(savedW));
    }

    splitterEl.addEventListener('mousedown', function (ev) {
      ev.preventDefault();
      document.body.classList.add('resizing');
      function onMove(e) { setRailWidth(e.clientX); }
      function onUp() {
        document.body.classList.remove('resizing');
        window.removeEventListener('mousemove', onMove);
        window.removeEventListener('mouseup', onUp);
      }
      window.addEventListener('mousemove', onMove);
      window.addEventListener('mouseup', onUp);
    });
    splitterEl.addEventListener('dblclick', function () { setRailWidth(380); });
    splitterEl.addEventListener('keydown', function (ev) {
      var cur = parseInt(getComputedStyle(workbench).getPropertyValue('--rail-w'), 10) || 380;
      if (ev.key === 'ArrowLeft') { ev.preventDefault(); setRailWidth(cur - 20); }
      else if (ev.key === 'ArrowRight') { ev.preventDefault(); setRailWidth(cur + 20); }
      else if (ev.key === 'Home') { ev.preventDefault(); setRailWidth(260); }
      else if (ev.key === 'End') { ev.preventDefault(); setRailWidth(640); }
    });
  }

  /* ---- Diff Rendering (Powered by canonical diff-engine.js) ---- */
  function appendTokenSpan(host, seg) {
    if (state.syntax && seg.token && seg.token !== 'plain') {
      host.appendChild(makeEl('span', 'syn-' + seg.token, seg.text));
    } else {
      host.appendChild(document.createTextNode(seg.text));
    }
  }

  function renderSegmentsInto(container, segments, markCls) {
    if (!segments || !segments.length) return;
    var i = 0;
    while (i < segments.length) {
      var seg = segments[i];
      if (state.wordDiff && markCls && seg.changed) {
        var mark = makeEl('mark', markCls);
        while (i < segments.length && segments[i].changed) {
          appendTokenSpan(mark, segments[i]);
          i++;
        }
        container.appendChild(mark);
      } else {
        appendTokenSpan(container, seg);
        i++;
      }
    }
  }

  function buildUnifiedRowEl(r) {
    var cls = r.kind === '+' ? 'diff-row diff-add' : (r.kind === '-' ? 'diff-row diff-del' : 'diff-row diff-ctx');
    var sign = r.kind === '+' ? '+' : (r.kind === '-' ? '-' : (r.kind === ' ' ? ' ' : ''));
    var row = makeEl('div', cls);
    row.appendChild(makeEl('span', 'diff-ln', r.old != null ? String(r.old) : ''));
    row.appendChild(makeEl('span', 'diff-ln', r.next != null ? String(r.next) : ''));
    row.appendChild(makeEl('span', 'diff-sign', sign));
    var code = makeEl('span', 'diff-code');
    var markCls = r.kind === '+' ? 'wd-add' : (r.kind === '-' ? 'wd-del' : '');
    renderSegmentsInto(code, r.segments, markCls);
    row.appendChild(code);
    return row;
  }

  function buildSplitCellEl(cell) {
    if (!cell) {
      var fill = makeEl('div', 'split-cell split-filler');
      fill.appendChild(makeEl('span', 'diff-ln', ''));
      fill.appendChild(makeEl('span', 'diff-sign', ''));
      fill.appendChild(makeEl('span', 'diff-code', ''));
      return fill;
    }
    var cls = cell.kind === '+' ? 'split-cell diff-add' : (cell.kind === '-' ? 'split-cell diff-del' : 'split-cell diff-ctx');
    var sign = cell.kind === '+' ? '+' : (cell.kind === '-' ? '-' : (cell.kind === ' ' ? ' ' : ''));
    var el = makeEl('div', cls);
    el.appendChild(makeEl('span', 'diff-ln', cell.lineNo != null ? String(cell.lineNo) : ''));
    el.appendChild(makeEl('span', 'diff-sign', sign));
    var code = makeEl('span', 'diff-code');
    var markCls = cell.kind === '+' ? 'wd-add' : (cell.kind === '-' ? 'wd-del' : '');
    renderSegmentsInto(code, cell.segments, markCls);
    el.appendChild(code);
    return el;
  }

  function buildHunkHeaderEl(r) {
    var hdrEl = makeEl('div', r.hunkIndex === 1 ? 'diff-hunk-hdr hunk-active' : 'diff-hunk-hdr');
    var toggleBtn = makeEl('button', 'hunk-toggle');
    toggleBtn.type = 'button';
    toggleBtn.setAttribute('aria-expanded', 'true');
    toggleBtn.title = (r.hunk && r.hunk.raw) || 'Click to fold / unfold hunk';
    toggleBtn.appendChild(cloneIcon(tplChev));
    toggleBtn.appendChild(makeEl('span', 'hunk-range', (r.hunk && r.hunk.label) || r.text || 'Diff'));
    if (r.hunk && r.hunk.context) {
      toggleBtn.appendChild(makeEl('span', 'hunk-ctx', r.hunk.context));
    }
    hdrEl.appendChild(toggleBtn);
    hdrEl.appendChild(makeEl('span', 'hunk-badge', 'Hunk ' + r.hunkIndex + ' / ' + r.hunkTotal));
    return hdrEl;
  }

  function renderSplitHunkBody(hBody, pairRows) {
    if (state.wrap) {
      for (var i = 0; i < pairRows.length; i++) {
        var row = makeEl('div', 'split-row');
        row.appendChild(buildSplitCellEl(pairRows[i].left));
        row.appendChild(buildSplitCellEl(pairRows[i].right));
        hBody.appendChild(row);
      }
      return;
    }

    var panes = makeEl('div', 'split-panes');
    var oldPane = makeEl('div', 'split-pane split-pane-old');
    var oldInner = makeEl('div', 'split-pane-inner');
    var newPane = makeEl('div', 'split-pane split-pane-new');
    var newInner = makeEl('div', 'split-pane-inner');

    for (var j = 0; j < pairRows.length; j++) {
      oldInner.appendChild(buildSplitCellEl(pairRows[j].left));
      newInner.appendChild(buildSplitCellEl(pairRows[j].right));
    }
    oldPane.appendChild(oldInner);
    newPane.appendChild(newInner);
    panes.appendChild(oldPane);
    panes.appendChild(newPane);
    hBody.appendChild(panes);

    var syncing = false;
    var syncScroll = function (src, dst) {
      src.addEventListener('scroll', function () {
        if (syncing) return;
        syncing = true;
        dst.scrollLeft = src.scrollLeft;
        syncing = false;
      }, { passive: true });
    };
    syncScroll(oldPane, newPane);
    syncScroll(newPane, oldPane);
  }

  function buildMetadataCard(d) {
    var wrap = makeEl('div', 'diff-card-wrap');
    var card = makeEl('div', 'diff-meta-card');
    var head = makeEl('div', 'diff-meta-head');
    head.appendChild(cloneIcon(d.is_binary ? tplBin : tplOk));
    var headText = makeEl('div');
    headText.appendChild(makeEl('div', 'diff-meta-title', d.is_binary ? 'Binary Asset — No Textual Diff' : 'No Content Changes to Display'));
    headText.appendChild(makeEl('div', 'diff-meta-sub', d.note || 'No unified diff lines available for this file.'));
    head.appendChild(headText);
    card.appendChild(head);

    var dl = makeEl('dl', 'diff-meta-grid');
    var addMeta = function (label, value, isCode) {
      var item = makeEl('div');
      item.appendChild(makeEl('dt', null, label));
      var dd = makeEl('dd');
      if (isCode) dd.appendChild(makeEl('code', null, value));
      else dd.textContent = value;
      item.appendChild(dd);
      dl.appendChild(item);
    };
    var haveTxt = d.have_rev != null ? ('#' + d.have_rev) : '#-';
    var headTxt = d.head_rev != null ? ('#' + d.head_rev) : '#-';
    var lockTxt = d.other_lock ? 'Locked by another client'
      : (d.our_lock && d.exclusive ? 'Exclusive lock (+l) held by you'
      : (d.our_lock ? 'Locked by you'
      : (d.exclusive ? 'Exclusive (+l) filetype' : 'Unlocked')));
    addMeta('Depot Path', d.depot_path || '-', true);
    addMeta('Action / Type', (d.action || 'edit') + ' · ' + (d.file_type || 'text'), true);
    addMeta('Revisions', 'have ' + haveTxt + ' · head ' + headTxt, true);
    addMeta('Lock Status', lockTxt, false);
    addMeta('Workspace / CL', (d.workspace_name || d.workspace_id) + ' (' + (d.p4client || '') + ') · ' + (d.cl === 'default' ? 'default' : ('CL #' + d.cl)), false);
    addMeta('Overlaps', (d.overlaps && d.overlaps.length) ? d.overlaps.join(', ') : 'None', false);

    card.appendChild(dl);
    wrap.appendChild(card);
    return wrap;
  }

  function updateHunkIndicator() {
    if (!hunkPosEl) return;
    if (state.hunkCount === 0) {
      hunkPosEl.textContent = '0 hunks';
      return;
    }
    hunkPosEl.textContent = 'Hunk ' + (state.hunkIdx + 1) + ' / ' + state.hunkCount;
    var hdrs = bodyEl ? bodyEl.querySelectorAll('.diff-hunk-hdr') : [];
    for (var i = 0; i < hdrs.length; i++) {
      hdrs[i].classList.toggle('hunk-active', i === state.hunkIdx);
    }
  }

  function jumpHunk(delta) {
    if (!bodyEl || state.hunkCount === 0) return;
    state.hunkIdx = (state.hunkIdx + delta + state.hunkCount) % state.hunkCount;
    updateHunkIndicator();
    var hdrs = bodyEl.querySelectorAll('.diff-hunk-hdr');
    var target = hdrs[state.hunkIdx];
    if (target) {
      target.scrollIntoView({ behavior: prefersReducedMotion() ? 'auto' : 'smooth', block: 'start' });
    }
  }

  function renderDiff(key, resetScroll) {
    var d = diffs[key];
    if (!d) return;
    state.currentKey = key;
    syncHashState();

    // Update tree selection + aria-selected
    var rows = document.querySelectorAll('.file-row[data-diff-key]');
    for (var i = 0; i < rows.length; i++) {
      var sel = rows[i].getAttribute('data-diff-key') === key;
      rows[i].classList.toggle('selected', sel);
      rows[i].setAttribute('aria-selected', String(sel));
    }

    // Tier 1 Header: Action, Breadcrumb, Copy
    var act = actionMeta(d.action || 'edit');
    if (actEl) {
      actEl.className = 'act ' + act[0];
      actEl.textContent = act[1];
      actEl.title = d.action || 'edit';
    }
    var sp = splitPath(d.depot_path);
    if (dirEl) dirEl.textContent = sp[0];
    if (nameEl) nameEl.textContent = sp[1];
    if (pathEl) pathEl.title = d.depot_path || '';
    if (copyBtn) {
      copyBtn.classList.remove('hidden', 'copied');
      var lbl = copyBtn.querySelector('.copy-lbl');
      if (lbl) lbl.textContent = 'Copy';
    }

    // Context badges
    if (badgesEl) {
      badgesEl.textContent = '';
      var roleCls = (d.role || '').toLowerCase() === 'reviewer' ? 'chip chip-purple' : 'chip chip-ok';
      badgesEl.appendChild(makeEl('span', roleCls, d.workspace_name || d.workspace_id || ''));
      badgesEl.appendChild(makeEl('span', 'chip chip-info', d.p4client || ''));
      badgesEl.appendChild(makeEl('span', 'chip chip-accent', d.cl === 'default' ? 'default' : ('CL #' + d.cl)));
      if ((d.cl_kind || '').toLowerCase() === 'review') {
        badgesEl.appendChild(makeEl('span', 'chip chip-purple', 'Review', 'Review CL — excluded from work-vs-work overlap alerts'));
      }
      if (d.exclusive || d.our_lock || d.other_lock) {
        var lockLbl = d.other_lock ? 'LOCKED(other)' : (d.exclusive ? '+l LOCK' : 'LOCKED');
        badgesEl.appendChild(makeEl('span', 'badge-warn', lockLbl));
      }
      if (d.overlaps && d.overlaps.length > 0) {
        badgesEl.appendChild(makeEl('span', 'badge-danger', 'OVERLAP (' + d.overlaps.length + ')', 'Overlaps with: ' + d.overlaps.join(', ')));
      }
    }

    if (revsEl) {
      var haveTxt = d.have_rev != null ? ('#' + d.have_rev) : '#-';
      var headTxt = d.head_rev != null ? ('#' + d.head_rev) : '#-';
      revsEl.textContent = 'have ' + haveTxt + ' · head ' + headTxt;
      var outdated = d.have_rev != null && d.head_rev != null && d.have_rev < d.head_rev;
      revsEl.classList.toggle('rev-outdated', outdated);
      revsEl.title = outdated ? 'Workspace revision is behind depot head' : '';
    }

    if (reviewLinkEl) {
      var rUrl = meta.review_urls && meta.review_urls[(d.workspace_id || '') + '::' + (d.cl || '')];
      if (rUrl && /^https?:\/\//i.test(rUrl)) {
        reviewLinkEl.href = rUrl;
        reviewLinkEl.textContent = 'Review ↗';
        reviewLinkEl.classList.remove('hidden');
      } else {
        reviewLinkEl.removeAttribute('href');
        reviewLinkEl.classList.add('hidden');
      }
    }

    // Tier 2 Header: Description & Diffstat
    var descLine = ((d.cl_description || '').split(/\r?\n/)[0] || '').trim();
    var subTxt = descLine || ((d.action || 'edit') + ' · ' + (d.file_type || 'text') + ' · ' + (d.rel_path || ''));
    if (subEl) { subEl.textContent = subTxt; subEl.title = subTxt; }

    if (statEl) {
      statEl.textContent = '';
      if (d.is_binary) {
        statEl.appendChild(makeEl('span', 'chip chip-muted', d.file_type || 'binary'));
      } else if (d.added > 0 || d.deleted > 0) {
        var pips = makeDiffstatPips(d.added, d.deleted);
        if (pips) statEl.appendChild(pips);
        if (d.added > 0) statEl.appendChild(makeEl('span', 'stat-add', '+' + d.added));
        if (d.deleted > 0) statEl.appendChild(makeEl('span', 'stat-del', '−' + d.deleted));
      }
    }

    // Diff Viewport
    if (!bodyEl) return;
    bodyEl.textContent = '';
    bodyEl.setAttribute('data-mode', state.diffMode);
    bodyEl.setAttribute('data-wrap', String(state.wrap));

    var lines = d.lines || [];
    if (!lines.length) {
      state.hunkCount = 0;
      state.hunkIdx = 0;
      updateHunkIndicator();
      bodyEl.appendChild(buildMetadataCard(d));
      return;
    }

    var filePath = d.depot_path || d.rel_path || '';
    var built = state.diffMode === 'split'
      ? engine.buildSplitRows(lines, filePath)
      : engine.buildUnifiedRows(lines, filePath);

    state.hunkCount = built.hunkCount;
    state.hunkIdx = 0;

    var frag = document.createDocumentFragment();
    var groups = [];
    var curGroup = null;
    for (var ri = 0; ri < built.rows.length; ri++) {
      var r = built.rows[ri];
      if (r.kind === '@') {
        curGroup = { header: r, rows: [] };
        groups.push(curGroup);
      } else {
        if (!curGroup) {
          curGroup = { header: null, rows: [] };
          groups.push(curGroup);
        }
        curGroup.rows.push(r);
      }
    }

    for (var gi = 0; gi < groups.length; gi++) {
      var g = groups[gi];
      var blockEl = makeEl('div', 'diff-hunk-block');
      if (g.header) {
        blockEl.setAttribute('data-hunk-idx', String(g.header.hunkIndex));
        blockEl.appendChild(buildHunkHeaderEl(g.header));
      }
      var hBody = makeEl('div', 'hunk-body');
      if (state.diffMode === 'split') {
        renderSplitHunkBody(hBody, g.rows);
      } else {
        for (var ui = 0; ui < g.rows.length; ui++) {
          hBody.appendChild(buildUnifiedRowEl(g.rows[ui]));
        }
      }
      blockEl.appendChild(hBody);
      frag.appendChild(blockEl);
    }

    if (d.note) {
      frag.appendChild(makeEl('div', 'diff-note', d.note));
    }
    bodyEl.appendChild(frag);
    updateHunkIndicator();
    if (resetScroll !== false) bodyEl.scrollTop = 0;
  }

  /* ---- Diff Display Controls ---- */
  function setDiffMode(mode) {
    state.diffMode = mode === 'split' ? 'split' : 'unified';
    if (modeUnifiedBtn) {
      modeUnifiedBtn.classList.toggle('active', state.diffMode === 'unified');
      modeUnifiedBtn.setAttribute('aria-pressed', String(state.diffMode === 'unified'));
    }
    if (modeSplitBtn) {
      modeSplitBtn.classList.toggle('active', state.diffMode === 'split');
      modeSplitBtn.setAttribute('aria-pressed', String(state.diffMode === 'split'));
    }
    savePref('px-diff-mode', state.diffMode);
    if (state.currentKey && diffs[state.currentKey]) renderDiff(state.currentKey, false);
  }

  function syncToggleBtn(btn, active) {
    if (!btn) return;
    btn.classList.toggle('active', !!active);
    btn.setAttribute('aria-pressed', String(!!active));
  }

  /* ---- Tree Expand / Collapse & Composable Multi-Facet Filtering ---- */
  function setNodeExpanded(node, expanded) {
    if (!node || !node.hasAttribute('aria-expanded')) return;
    node.setAttribute('aria-expanded', String(!!expanded));
    var grp = node.nextElementSibling;
    if (grp && grp.classList.contains('tree-group')) {
      grp.classList.toggle('collapsed', !expanded);
    }
  }

  var FACET_GROUPS = ['ws', 'kind', 'status', 'action'];
  var FACET_LABELS = {
    kind: { work: 'Work', review: 'Review', shelved: 'Shelved', default: 'Default' },
    status: {
      alerts: 'Alerts',
      overlaps: 'Overlaps',
      locked: 'Locked',
      outdated: 'Outdated',
      unresolved: 'Unresolved',
      binary: 'Binary'
    },
    action: { edit: 'Edit', add: 'Add', delete: 'Delete', move: 'Move/Int' }
  };

  function hasActiveFacets() {
    for (var i = 0; i < FACET_GROUPS.length; i++) {
      if (state.facets[FACET_GROUPS[i]].length > 0) return true;
    }
    return false;
  }

  function hasActiveConstraints() {
    return hasActiveFacets() || !!(state.query && state.query.trim());
  }

  function clearAllFacets() {
    state.facets.ws = [];
    state.facets.kind = [];
    state.facets.status = [];
    state.facets.action = [];
  }

  function resolveCanonicalWsId(rawWsId) {
    if (!treeEl || !rawWsId) return null;
    var target = String(rawWsId).toLowerCase();
    var wsNodes = treeEl.querySelectorAll('.tree-ws');
    for (var i = 0; i < wsNodes.length; i++) {
      var id = wsNodes[i].getAttribute('data-ws-id') || '';
      if (id && id.toLowerCase() === target) return id;
    }
    return null;
  }

  function indexOfFacetValue(group, value) {
    var arr = state.facets[group];
    if (!arr || value === undefined || value === null) return -1;
    var target = String(value).toLowerCase();
    for (var i = 0; i < arr.length; i++) {
      if (String(arr[i]).toLowerCase() === target) return i;
    }
    return -1;
  }

  function toggleFacetValue(group, value) {
    if (group === 'reset' || (group === 'ws' && String(value || '').toLowerCase() === 'all')) {
      if (group === 'ws') state.facets.ws = [];
      else clearAllFacets();
      return;
    }
    var arr = state.facets[group];
    if (!arr) return;
    var normalized = group === 'ws'
      ? (resolveCanonicalWsId(value) || String(value || ''))
      : String(value || '').toLowerCase();
    if (!normalized) return;
    var idx = indexOfFacetValue(group, normalized);
    if (idx >= 0) arr.splice(idx, 1);
    else arr.push(normalized);
  }

  function removeFacetValue(group, value) {
    var arr = state.facets[group];
    if (!arr) return;
    var idx = indexOfFacetValue(group, value);
    if (idx >= 0) arr.splice(idx, 1);
  }

  function readFileAttrs(row) {
    var cl = (row.getAttribute('data-cl') || '').toLowerCase();
    var action = (row.getAttribute('data-action') || '').toLowerCase();
    var actionRaw = (row.getAttribute('data-action-raw') || action).toLowerCase();
    return {
      wsId: (row.getAttribute('data-ws-id') || '').toLowerCase(),
      wsName: (row.getAttribute('data-ws-name') || '').toLowerCase(),
      client: (row.getAttribute('data-client') || '').toLowerCase(),
      cl: cl,
      clKind: (row.getAttribute('data-cl-kind') || 'work').toLowerCase(),
      role: (row.getAttribute('data-role') || 'worker').toLowerCase(),
      action: action,
      actionRaw: actionRaw,
      ext: (row.getAttribute('data-ext') || '').toLowerCase(),
      overlap: row.getAttribute('data-overlap') === '1',
      locked: row.getAttribute('data-locked') === '1',
      outdated: row.getAttribute('data-outdated') === '1',
      unresolved: row.getAttribute('data-unresolved') === '1',
      shelved: row.getAttribute('data-shelved') === '1',
      binary: row.getAttribute('data-binary') === '1',
      alert: row.getAttribute('data-alert') === '1',
      isDefault: cl === 'default',
      depot: (row.getAttribute('data-depot') || '').toLowerCase(),
      search: (row.getAttribute('data-search') || '').toLowerCase()
    };
  }

  function matchesFacetValue(attrs, group, val) {
    var v = (val || '').toLowerCase();
    if (group === 'ws') return attrs.wsId === v;
    if (group === 'kind') {
      if (v === 'work') return attrs.clKind === 'work';
      if (v === 'review') return attrs.clKind === 'review';
      if (v === 'shelved') return attrs.shelved;
      if (v === 'default') return attrs.isDefault;
      return false;
    }
    if (group === 'status') {
      if (v === 'alerts') return attrs.alert;
      if (v === 'overlaps') return attrs.overlap;
      if (v === 'locked') return attrs.locked;
      if (v === 'outdated') return attrs.outdated;
      if (v === 'unresolved') return attrs.unresolved;
      if (v === 'binary') return attrs.binary;
      return false;
    }
    if (group === 'action') {
      if (v === 'move') {
        return attrs.action === 'move' || attrs.action === 'integrate' || attrs.action === 'branch';
      }
      return attrs.action === v;
    }
    return true;
  }

  function matchesFacets(attrs, facets, excludeGroup) {
    for (var i = 0; i < FACET_GROUPS.length; i++) {
      var g = FACET_GROUPS[i];
      if (g === excludeGroup) continue;
      var vals = facets[g];
      if (!vals || !vals.length) continue;
      var any = false;
      for (var j = 0; j < vals.length; j++) {
        if (matchesFacetValue(attrs, g, vals[j])) {
          any = true;
          break;
        }
      }
      if (!any) return false;
    }
    return true;
  }

  function matchesSingleToken(attrs, tok) {
    var v = tok.value;
    var q = tok.qualifier;
    var matched = false;
    if (!q) {
      matched = attrs.search.indexOf(v) !== -1 || attrs.depot.indexOf(v) !== -1;
    } else if (q === 'ws') {
      matched = attrs.wsId.indexOf(v) !== -1 || attrs.wsName.indexOf(v) !== -1 || attrs.client.indexOf(v) !== -1;
    } else if (q === 'cl') {
      matched = attrs.cl === v || attrs.cl.indexOf(v) !== -1;
    } else if (q === 'kind') {
      matched = matchesFacetValue(attrs, 'kind', v);
    } else if (q === 'role') {
      matched = attrs.role === v;
    } else if (q === 'action') {
      matched = !!attrs.action && (attrs.action === v || attrs.actionRaw.indexOf(v) !== -1);
    } else if (q === 'is') {
      if (v === 'overlap' || v === 'overlaps') matched = attrs.overlap;
      else if (v === 'locked' || v === 'lock') matched = attrs.locked;
      else if (v === 'outdated') matched = attrs.outdated;
      else if (v === 'unresolved') matched = attrs.unresolved;
      else if (v === 'shelved') matched = attrs.shelved;
      else if (v === 'binary' || v === 'bin') matched = attrs.binary;
      else if (v === 'alert' || v === 'alerts') matched = attrs.alert;
      else if (v === 'default') matched = attrs.isDefault;
    } else if (q === 'ext') {
      var cleanExt = v.charAt(0) === '.' ? v.slice(1) : v;
      matched = !!cleanExt && attrs.ext === cleanExt;
    }
    return tok.negated ? !matched : matched;
  }

  function matchesQuery(attrs, tokens) {
    for (var i = 0; i < tokens.length; i++) {
      if (!matchesSingleToken(attrs, tokens[i])) return false;
    }
    return true;
  }

  function lookupWorkspaceLabel(wsId) {
    if (!treeEl) return wsId;
    var wsNodes = treeEl.querySelectorAll('.tree-ws');
    for (var i = 0; i < wsNodes.length; i++) {
      if ((wsNodes[i].getAttribute('data-ws-id') || '').toLowerCase() === wsId.toLowerCase()) {
        return wsNodes[i].getAttribute('data-ws-name') || wsId;
      }
    }
    return wsId;
  }

  function facetDisplayLabel(group, val) {
    if (group === 'ws') return lookupWorkspaceLabel(val);
    if (FACET_LABELS[group] && FACET_LABELS[group][val]) return FACET_LABELS[group][val];
    return val;
  }

  function syncToolbarPressedStates() {
    var anyActive = hasActiveFacets();
    var wsAny = state.facets.ws.length > 0;
    if (wsStripEl) {
      var wsBtns = wsStripEl.querySelectorAll('[data-facet="ws"]');
      for (var i = 0; i < wsBtns.length; i++) {
        var val = wsBtns[i].getAttribute('data-value') || '';
        var on = val === 'all' ? !wsAny : indexOfFacetValue('ws', val) >= 0;
        wsBtns[i].classList.toggle('active', on);
        wsBtns[i].setAttribute('aria-pressed', String(on));
      }
    }
    if (filterToolbarEl) {
      var pills = filterToolbarEl.querySelectorAll('[data-facet]');
      for (var j = 0; j < pills.length; j++) {
        var f = pills[j].getAttribute('data-facet') || '';
        var v = pills[j].getAttribute('data-value') || '';
        var active = f === 'reset'
          ? !anyActive
          : (state.facets[f] ? indexOfFacetValue(f, v) >= 0 : false);
        pills[j].classList.toggle('active', active);
        pills[j].setAttribute('aria-pressed', String(active));
      }
    }
    if (grFilterOverlapsBtn) {
      var ovlOn = indexOfFacetValue('status', 'overlaps') >= 0;
      grFilterOverlapsBtn.setAttribute('aria-pressed', String(ovlOn));
    }
  }

  function updateFacetCounts(allFileAttrs, tokens) {
    var total = allFileAttrs.length;
    if (wsStripEl) {
      var wsBtns = wsStripEl.querySelectorAll('[data-facet="ws"]');
      for (var i = 0; i < wsBtns.length; i++) {
        var val = wsBtns[i].getAttribute('data-value') || '';
        var cnt = 0;
        for (var a = 0; a < allFileAttrs.length; a++) {
          var fa = allFileAttrs[a];
          if (!matchesFacets(fa, state.facets, 'ws') || !matchesQuery(fa, tokens)) continue;
          if (val === 'all' || matchesFacetValue(fa, 'ws', val)) cnt++;
        }
        var cntEl = wsBtns[i].querySelector('.f-cnt');
        if (cntEl) cntEl.textContent = String(cnt);
        var isActive = wsBtns[i].classList.contains('active');
        wsBtns[i].classList.toggle('is-zero', cnt === 0 && !isActive);
      }
    }
    if (filterToolbarEl) {
      var pills = filterToolbarEl.querySelectorAll('[data-facet]');
      for (var j = 0; j < pills.length; j++) {
        var f = pills[j].getAttribute('data-facet') || '';
        var v = pills[j].getAttribute('data-value') || '';
        var c = 0;
        if (f === 'reset') {
          c = total;
        } else {
          for (var b = 0; b < allFileAttrs.length; b++) {
            var fb = allFileAttrs[b];
            if (!matchesFacets(fb, state.facets, f) || !matchesQuery(fb, tokens)) continue;
            if (matchesFacetValue(fb, f, v)) c++;
          }
        }
        var ce = pills[j].querySelector('.f-cnt');
        if (ce) ce.textContent = String(c);
        var act = pills[j].classList.contains('active');
        pills[j].classList.toggle('is-zero', f !== 'reset' && c === 0 && !act);
      }
    }
  }

  function renderActiveChips() {
    if (!activeChipsEl) return;
    activeChipsEl.textContent = '';
    if (!hasActiveConstraints()) {
      activeChipsEl.classList.add('hidden');
      return;
    }
    activeChipsEl.classList.remove('hidden');

    for (var i = 0; i < FACET_GROUPS.length; i++) {
      var g = FACET_GROUPS[i];
      var vals = state.facets[g];
      for (var j = 0; j < vals.length; j++) {
        (function (group, val) {
          var lbl = facetDisplayLabel(group, val);
          var chip = makeEl('button', 'active-chip', null, 'Remove filter: ' + lbl);
          chip.type = 'button';
          chip.appendChild(document.createTextNode(lbl));
          chip.appendChild(makeEl('span', 'active-chip-x', '×'));
          chip.addEventListener('click', function () {
            removeFacetValue(group, val);
            applyTreeFilters();
          });
          activeChipsEl.appendChild(chip);
        })(g, vals[j]);
      }
    }

    var trimmedQ = (state.query || '').trim();
    if (trimmedQ) {
      var qChip = makeEl('button', 'active-chip', null, 'Clear search query');
      qChip.type = 'button';
      qChip.appendChild(document.createTextNode('"' + trimmedQ + '"'));
      qChip.appendChild(makeEl('span', 'active-chip-x', '×'));
      qChip.addEventListener('click', function () {
        state.query = '';
        if (searchInput) searchInput.value = '';
        applyTreeFilters();
      });
      activeChipsEl.appendChild(qChip);
    }

    var clearBtn = makeEl('button', 'active-chip-clear', 'Clear all');
    clearBtn.type = 'button';
    clearBtn.addEventListener('click', function () {
      resetAllFilters();
    });
    activeChipsEl.appendChild(clearBtn);
  }

  function renderZeroResultRecovery(showEmpty) {
    if (!treeEmptyEl) return;
    treeEmptyEl.classList.toggle('hidden', !showEmpty);
    if (!showEmpty) return;

    var labels = [];
    for (var i = 0; i < FACET_GROUPS.length; i++) {
      var g = FACET_GROUPS[i];
      for (var j = 0; j < state.facets[g].length; j++) {
        labels.push(facetDisplayLabel(g, state.facets[g][j]));
      }
    }
    var trimmedQ = (state.query || '').trim();
    if (trimmedQ) labels.push('query "' + trimmedQ + '"');

    if (treeEmptyMsgEl) {
      treeEmptyMsgEl.textContent = labels.length
        ? ('No files match: ' + labels.join(' + '))
        : 'No files match the active filter.';
    }

    if (treeEmptyActionsEl) {
      treeEmptyActionsEl.textContent = '';
      for (var gi = 0; gi < FACET_GROUPS.length; gi++) {
        var grp = FACET_GROUPS[gi];
        for (var vi = 0; vi < state.facets[grp].length; vi++) {
          (function (group, val) {
            var lbl = facetDisplayLabel(group, val);
            var btn = makeEl('button', 'link-btn', 'Remove "' + lbl + '"');
            btn.type = 'button';
            btn.addEventListener('click', function () {
              removeFacetValue(group, val);
              applyTreeFilters();
            });
            treeEmptyActionsEl.appendChild(btn);
          })(grp, state.facets[grp][vi]);
        }
      }
      if (trimmedQ) {
        var clearQBtn = makeEl('button', 'link-btn', 'Clear search');
        clearQBtn.type = 'button';
        clearQBtn.addEventListener('click', function () {
          state.query = '';
          if (searchInput) searchInput.value = '';
          applyTreeFilters();
        });
        treeEmptyActionsEl.appendChild(clearQBtn);
      }
      var resetAll = makeEl('button', 'link-btn', 'Reset all filters');
      resetAll.type = 'button';
      resetAll.id = 'px-reset-filters';
      resetAll.addEventListener('click', function () {
        resetAllFilters();
      });
      treeEmptyActionsEl.appendChild(resetAll);
    }
  }

  function resetAllFilters() {
    clearAllFacets();
    state.query = '';
    if (searchInput) searchInput.value = '';
    applyTreeFilters();
  }

  /* ---- URL Hash State Persistence ---- */
  function serializeHashState() {
    var parts = [];
    for (var i = 0; i < FACET_GROUPS.length; i++) {
      var g = FACET_GROUPS[i];
      if (state.facets[g].length > 0) {
        parts.push(g + '=' + encodeURIComponent(state.facets[g].join(',')));
      }
    }
    var trimmedQ = (state.query || '').trim();
    if (trimmedQ) parts.push('q=' + encodeURIComponent(trimmedQ));
    if (state.currentKey) parts.push('file=' + encodeURIComponent(state.currentKey));
    return parts.length ? ('#' + parts.join('&')) : '';
  }

  function syncHashState() {
    if (state.suppressHashSync) return;
    try {
      if (typeof window === 'undefined' || !window.location || !window.history || !window.history.replaceState) {
        return;
      }
      var nextHash = serializeHashState();
      if ((window.location.hash || '') === nextHash) return;
      var base = (window.location.pathname || '') + (window.location.search || '');
      window.history.replaceState(null, '', nextHash ? (base + nextHash) : base);
    } catch (_e) {}
  }

  function restoreFromHash(isHashChange) {
    try {
      if (typeof window === 'undefined' || !window.location) return false;
      var raw = (window.location.hash || '').replace(/^#/, '');
      if (!raw) {
        if (isHashChange) {
          clearAllFacets();
          state.query = '';
          if (searchInput) searchInput.value = '';
          return true;
        }
        return false;
      }
      clearAllFacets();
      state.query = '';
      var pairs = raw.split('&');
      for (var i = 0; i < pairs.length; i++) {
        var eq = pairs[i].indexOf('=');
        if (eq <= 0) continue;
        var k = pairs[i].slice(0, eq);
        var v;
        try {
          v = decodeURIComponent(pairs[i].slice(eq + 1));
        } catch (_decErr) {
          continue;
        }
        if (k === 'ws') {
          var wsItems = v.split(',');
          for (var wi = 0; wi < wsItems.length; wi++) {
            var wsRaw = wsItems[wi].trim();
            if (!wsRaw) continue;
            var canonicalWs = resolveCanonicalWsId(wsRaw);
            if (canonicalWs && indexOfFacetValue('ws', canonicalWs) < 0) {
              state.facets.ws.push(canonicalWs);
            }
          }
        } else if (k === 'kind' || k === 'status' || k === 'action') {
          var items = v.split(',');
          for (var j = 0; j < items.length; j++) {
            var item = items[j].trim().toLowerCase();
            if (item
              && Object.prototype.hasOwnProperty.call(FACET_LABELS[k], item)
              && indexOfFacetValue(k, item) < 0) {
              state.facets[k].push(item);
            }
          }
        } else if (k === 'q') {
          state.query = v;
        } else if (k === 'file' && diffs[v]) {
          state.currentKey = v;
        }
      }
      if (searchInput) searchInput.value = state.query;
      return true;
    } catch (_e) {
      return false;
    }
  }

  /* ---- WAI-ARIA Toolbar Roving Tabindex ---- */
  function initToolbarRoving(toolbarEl) {
    if (!toolbarEl) return;
    function getButtons() {
      return toolbarEl.querySelectorAll('button');
    }
    toolbarEl.addEventListener('keydown', function (ev) {
      if (ev.key !== 'ArrowLeft' && ev.key !== 'ArrowRight' && ev.key !== 'Home' && ev.key !== 'End') {
        return;
      }
      var btns = getButtons();
      if (!btns.length) return;
      var idx = -1;
      for (var i = 0; i < btns.length; i++) {
        if (btns[i] === document.activeElement) { idx = i; break; }
      }
      if (idx < 0) idx = 0;
      var next = idx;
      if (ev.key === 'ArrowRight') next = (idx + 1) % btns.length;
      else if (ev.key === 'ArrowLeft') next = (idx - 1 + btns.length) % btns.length;
      else if (ev.key === 'Home') next = 0;
      else if (ev.key === 'End') next = btns.length - 1;
      ev.preventDefault();
      for (var j = 0; j < btns.length; j++) btns[j].setAttribute('tabindex', j === next ? '0' : '-1');
      if (btns[next] && typeof btns[next].focus === 'function') btns[next].focus();
    });
    toolbarEl.addEventListener('click', function (ev) {
      var btn = ev.target && ev.target.closest ? ev.target.closest('button') : null;
      if (!btn) return;
      var btns = getButtons();
      for (var j = 0; j < btns.length; j++) btns[j].setAttribute('tabindex', btns[j] === btn ? '0' : '-1');
    });
  }

  function isVisibleTreeItem(el) {
    if (!el || el.classList.contains('hidden')) return false;
    if (el.closest('.hidden') || el.closest('.tree-group.collapsed')) return false;
    return true;
  }

  function getVisibleTreeItems() {
    if (!treeEl) return [];
    var all = treeEl.querySelectorAll('[role="treeitem"]');
    var out = [];
    for (var i = 0; i < all.length; i++) {
      if (isVisibleTreeItem(all[i])) out.push(all[i]);
    }
    return out;
  }

  function ensureTreeTabbable() {
    if (!treeEl) return;
    var visibleItems = getVisibleTreeItems();
    if (!visibleItems.length) return;
    var hasTabbable = false;
    var selectedVisible = null;
    for (var i = 0; i < visibleItems.length; i++) {
      if (visibleItems[i].getAttribute('tabindex') === '0') hasTabbable = true;
      if (!selectedVisible && visibleItems[i].classList.contains('selected')) {
        selectedVisible = visibleItems[i];
      }
    }
    if (!hasTabbable) {
      var all = treeEl.querySelectorAll('[role="treeitem"]');
      for (var j = 0; j < all.length; j++) all[j].setAttribute('tabindex', '-1');
      (selectedVisible || visibleItems[0]).setAttribute('tabindex', '0');
    }
  }

  function setAllExpanded(expanded) {
    if (!treeEl) return;
    var nodes = treeEl.querySelectorAll('.tree-item[aria-expanded]');
    for (var i = 0; i < nodes.length; i++) setNodeExpanded(nodes[i], expanded);
    ensureTreeTabbable();
  }

  function readEmptyClAttrs(ws, cl) {
    var clNum = (cl.getAttribute('data-cl') || '').toLowerCase();
    return {
      wsId: (ws.getAttribute('data-ws-id') || '').toLowerCase(),
      wsName: (ws.getAttribute('data-ws-name') || '').toLowerCase(),
      client: (ws.getAttribute('data-client') || '').toLowerCase(),
      cl: clNum,
      clKind: (cl.getAttribute('data-cl-kind') || 'work').toLowerCase(),
      role: (ws.getAttribute('data-role') || 'worker').toLowerCase(),
      action: '',
      actionRaw: '',
      ext: '',
      overlap: false,
      locked: false,
      outdated: false,
      unresolved: false,
      shelved: cl.getAttribute('data-shelved') === '1',
      binary: false,
      alert: false,
      isDefault: cl.getAttribute('data-default') === '1' || clNum === 'default',
      depot: '',
      search: (cl.getAttribute('data-cl-search') || '').toLowerCase()
    };
  }

  function applyTreeFilters() {
    if (!treeEl) return;
    var tokens = parseSearchQuery(state.query);
    var activeConstraints = hasActiveConstraints();
    var totalFiles = 0;
    var matchedFiles = 0;
    var visibleWsCount = 0;
    var allFileAttrs = [];

    var wsList = treeEl.querySelectorAll('.tree-ws');
    for (var i = 0; i < wsList.length; i++) {
      var ws = wsList[i];
      var wsId = ws.getAttribute('data-ws-id') || '';
      var wsFilterOk = !state.facets.ws.length || indexOfFacetValue('ws', wsId) >= 0;
      var wsHeader = ws.querySelector('.ws-node');
      var cls = ws.querySelectorAll('.tree-cl');
      var wsVisibleCls = 0;

      for (var j = 0; j < cls.length; j++) {
        var cl = cls[j];
        var clHeader = cl.querySelector('.cl-node');
        var files = cl.querySelectorAll('.file-row[data-search]');
        var clMatched = 0;

        for (var k = 0; k < files.length; k++) {
          var row = files[k];
          totalFiles++;
          var attrs = readFileAttrs(row);
          allFileAttrs.push(attrs);
          var ok = matchesFacets(attrs, state.facets, null) && matchesQuery(attrs, tokens);
          row.classList.toggle('hidden', !ok);
          if (ok) { matchedFiles++; clMatched++; }
        }

        var showCl = clMatched > 0;
        if (files.length === 0 && wsFilterOk && !state.facets.status.length && !state.facets.action.length) {
          var clAttrs = readEmptyClAttrs(ws, cl);
          if (matchesFacets(clAttrs, state.facets, null) && matchesQuery(clAttrs, tokens)) {
            showCl = true;
          }
        }
        cl.classList.toggle('hidden', !showCl);
        if (showCl) {
          wsVisibleCls++;
          if (activeConstraints && clMatched > 0) setNodeExpanded(clHeader, true);
        }
      }

      var showWs = wsFilterOk && (wsVisibleCls > 0 || (cls.length === 0 && !activeConstraints));
      ws.classList.toggle('hidden', !showWs);
      if (showWs) {
        visibleWsCount++;
        if (activeConstraints) setNodeExpanded(wsHeader, true);
      }
    }

    syncToolbarPressedStates();
    updateFacetCounts(allFileAttrs, tokens);
    renderActiveChips();

    if (searchCountEl) {
      searchCountEl.textContent = totalFiles ? (matchedFiles + '/' + totalFiles) : '';
    }
    if (filterStatusEl) {
      if (!totalFiles) {
        filterStatusEl.textContent = '';
      } else if (matchedFiles === 0) {
        filterStatusEl.textContent = 'No files match the active filters';
      } else {
        filterStatusEl.textContent = 'Showing ' + matchedFiles + ' of ' + totalFiles + ' files across '
          + visibleWsCount + ' workspace' + (visibleWsCount === 1 ? '' : 's');
      }
    }
    if (searchClearBtn) searchClearBtn.classList.toggle('hidden', !(state.query && state.query.trim()));
    renderZeroResultRecovery(visibleWsCount === 0 && wsList.length > 0);
    ensureTreeTabbable();
    syncHashState();
  }

  /* ---- Interactive Alert & Guardrails Triage ---- */
  function expandAncestorsForRow(row) {
    if (!row || !row.closest) return;
    var clWrap = row.closest('.tree-cl');
    if (clWrap) {
      var clNode = clWrap.querySelector('.cl-node');
      if (clNode) setNodeExpanded(clNode, true);
    }
    var wsWrap = row.closest('.tree-ws');
    if (wsWrap) {
      var wsNode = wsWrap.querySelector('.ws-node');
      if (wsNode) setNodeExpanded(wsNode, true);
    }
  }

  function jumpToOverlap(depot, primaryClient, conflictClient) {
    if (!treeEl || !depot) return;
    var depotLow = depot.toLowerCase();
    var primLow = (primaryClient || '').toLowerCase();
    var confLow = (conflictClient || '').toLowerCase();
    var rows = treeEl.querySelectorAll('.file-row[data-search]');
    var exactPrim = null;
    var exactConf = null;
    var anyMatch = null;
    for (var i = 0; i < rows.length; i++) {
      var rd = (rows[i].getAttribute('data-depot') || '').toLowerCase();
      if (rd !== depotLow) continue;
      var rc = (rows[i].getAttribute('data-client') || '').toLowerCase();
      if (!anyMatch) anyMatch = rows[i];
      if (primLow && rc === primLow && !exactPrim) exactPrim = rows[i];
      if (confLow && rc === confLow && !exactConf) exactConf = rows[i];
    }
    var target = exactPrim || exactConf || anyMatch;
    if (!target) return;
    if (target.classList.contains('hidden') || (target.closest && target.closest('.hidden'))) {
      resetAllFilters();
    }
    expandAncestorsForRow(target);
    focusTreeItem(target, true);
  }

  function stepAlertFile(delta) {
    if (!treeEl) return;
    var all = treeEl.querySelectorAll('.file-row[data-search]');
    var alerts = [];
    for (var i = 0; i < all.length; i++) {
      if (all[i].getAttribute('data-alert') !== '1') continue;
      if (all[i].classList.contains('hidden')) continue;
      var clParent = all[i].closest ? all[i].closest('.tree-cl') : null;
      var wsParent = all[i].closest ? all[i].closest('.tree-ws') : null;
      if ((clParent && clParent.classList.contains('hidden')) || (wsParent && wsParent.classList.contains('hidden'))) {
        continue;
      }
      alerts.push(all[i]);
    }
    if (!alerts.length) return;
    var curIdx = -1;
    for (var j = 0; j < alerts.length; j++) {
      if (alerts[j].classList.contains('selected') || alerts[j] === document.activeElement) {
        curIdx = j;
        break;
      }
    }
    var nextIdx = curIdx < 0
      ? (delta >= 0 ? 0 : alerts.length - 1)
      : (curIdx + delta + alerts.length) % alerts.length;
    var target = alerts[nextIdx];
    expandAncestorsForRow(target);
    focusTreeItem(target, true);
  }

  function cycleQuickFilter() {
    var st = state.facets.status;
    var kd = state.facets.kind;
    if (!hasActiveFacets()) {
      clearAllFacets();
      state.facets.status.push('alerts');
    } else if (st.length === 1 && st[0] === 'alerts' && !kd.length && !state.facets.ws.length && !state.facets.action.length) {
      clearAllFacets();
      state.facets.status.push('overlaps');
    } else if (st.length === 1 && st[0] === 'overlaps' && !kd.length && !state.facets.ws.length && !state.facets.action.length) {
      clearAllFacets();
      state.facets.kind.push('review');
    } else {
      clearAllFacets();
    }
    applyTreeFilters();
  }

  /* ---- WAI-ARIA Roving Tabindex & Tree Navigation ---- */
  function focusTreeItem(target, selectIfFile) {
    if (!target || !treeEl) return;
    var all = treeEl.querySelectorAll('[role="treeitem"]');
    for (var i = 0; i < all.length; i++) all[i].setAttribute('tabindex', '-1');
    target.setAttribute('tabindex', '0');
    target.focus();
    target.scrollIntoView({ behavior: prefersReducedMotion() ? 'auto' : 'nearest', block: 'nearest' });
    if (selectIfFile && target.hasAttribute('data-diff-key')) {
      renderDiff(target.getAttribute('data-diff-key'), true);
    }
  }

  function getActiveTreeIndex(items) {
    var active = document.activeElement;
    for (var i = 0; i < items.length; i++) {
      if (items[i] === active) return i;
    }
    for (var j = 0; j < items.length; j++) {
      if (items[j].classList.contains('selected')) return j;
    }
    for (var k = 0; k < items.length; k++) {
      if (items[k].getAttribute('tabindex') === '0') return k;
    }
    return 0;
  }

  function stepTree(delta) {
    var items = getVisibleTreeItems();
    if (!items.length) return;
    var idx = getActiveTreeIndex(items);
    var next = Math.max(0, Math.min(items.length - 1, idx + delta));
    focusTreeItem(items[next], true);
  }

  function isTreeArrowContext(target) {
    if (!target || target === document.body || target === document.documentElement) return true;
    return !!(treeEl && treeEl.contains && treeEl.contains(target));
  }

  /* ---- Event Bindings ---- */
  if (themeBtn) themeBtn.addEventListener('click', function () { applyTheme(state.theme === 'light' ? 'dark' : 'light'); });
  if (cvdBtn) cvdBtn.addEventListener('click', function () { applyCvd(!state.cvd); });
  if (helpBtn) helpBtn.addEventListener('click', function () { setHelpOpen(helpPop.classList.contains('hidden')); });
  if (helpCloseBtn) helpCloseBtn.addEventListener('click', function () { setHelpOpen(false); });

  var kpiBtns = document.querySelectorAll('[data-kpi-action]');
  for (var ki = 0; ki < kpiBtns.length; ki++) {
    kpiBtns[ki].addEventListener('click', function () {
      var act = this.getAttribute('data-kpi-action');
      if (act === 'overlaps' || act === 'gates') {
        openGuardrails(act, true);
      } else {
        resetAllFilters();
      }
    });
  }

  if (grToggleBtn) {
    grToggleBtn.addEventListener('click', function () {
      setGuardrailsOpen(!guardrailsEl.classList.contains('open'));
    });
  }
  var grTabs = document.querySelectorAll('[data-gr-tab]');
  for (var gi = 0; gi < grTabs.length; gi++) {
    grTabs[gi].addEventListener('click', function () {
      openGuardrails(this.getAttribute('data-gr-tab'), true);
    });
  }

  if (grFilterOverlapsBtn) {
    grFilterOverlapsBtn.addEventListener('click', function () {
      toggleFacetValue('status', 'overlaps');
      applyTreeFilters();
      if (state.facets.status.indexOf('overlaps') >= 0 && treeEl) {
        var rows = treeEl.querySelectorAll('.file-row[data-search]');
        for (var i = 0; i < rows.length; i++) {
          if (!rows[i].classList.contains('hidden')) {
            expandAncestorsForRow(rows[i]);
            focusTreeItem(rows[i], true);
            break;
          }
        }
      }
    });
  }

  if (searchInput) {
    searchInput.addEventListener('input', function () {
      state.query = searchInput.value;
      applyTreeFilters();
    });
    searchInput.addEventListener('keydown', function (ev) {
      if (ev.key === 'Escape') {
        ev.preventDefault();
        if (searchInput.value) {
          searchInput.value = '';
          state.query = '';
          applyTreeFilters();
        } else {
          searchInput.blur();
        }
      } else if (ev.key === 'Enter' || ev.key === 'ArrowDown') {
        ev.preventDefault();
        var items = getVisibleTreeItems();
        if (items.length) focusTreeItem(items[0], true);
      }
    });
  }

  if (searchClearBtn) {
    searchClearBtn.addEventListener('click', function () {
      if (searchInput) { searchInput.value = ''; searchInput.focus(); }
      state.query = '';
      applyTreeFilters();
    });
  }

  if (resetFiltersBtn) {
    resetFiltersBtn.addEventListener('click', function () {
      resetAllFilters();
    });
  }

  function bindFacetButtons(container) {
    if (!container) return;
    var btns = container.querySelectorAll('[data-facet]');
    for (var fi = 0; fi < btns.length; fi++) {
      btns[fi].addEventListener('click', function () {
        var facet = this.getAttribute('data-facet') || 'reset';
        var val = this.getAttribute('data-value') || 'all';
        toggleFacetValue(facet, val);
        applyTreeFilters();
      });
    }
  }
  bindFacetButtons(wsStripEl);
  bindFacetButtons(filterToolbarEl);
  initToolbarRoving(wsStripEl);
  initToolbarRoving(filterToolbarEl);

  if (alertPrevBtn) alertPrevBtn.addEventListener('click', function () { stepAlertFile(-1); });
  if (alertNextBtn) alertNextBtn.addEventListener('click', function () { stepAlertFile(1); });
  if (expandAllBtn) expandAllBtn.addEventListener('click', function () { setAllExpanded(true); });
  if (collapseAllBtn) collapseAllBtn.addEventListener('click', function () { setAllExpanded(false); });

  if (modeUnifiedBtn) modeUnifiedBtn.addEventListener('click', function () { setDiffMode('unified'); });
  if (modeSplitBtn) modeSplitBtn.addEventListener('click', function () { setDiffMode('split'); });
  if (optWordBtn) {
    optWordBtn.addEventListener('click', function () {
      state.wordDiff = !state.wordDiff;
      syncToggleBtn(optWordBtn, state.wordDiff);
      savePref('px-opt-word', state.wordDiff ? '1' : '0');
      if (state.currentKey && diffs[state.currentKey]) renderDiff(state.currentKey, false);
    });
  }
  if (optSyntaxBtn) {
    optSyntaxBtn.addEventListener('click', function () {
      state.syntax = !state.syntax;
      syncToggleBtn(optSyntaxBtn, state.syntax);
      savePref('px-opt-syntax', state.syntax ? '1' : '0');
      if (state.currentKey && diffs[state.currentKey]) renderDiff(state.currentKey, false);
    });
  }
  if (optWrapBtn) {
    optWrapBtn.addEventListener('click', function () {
      state.wrap = !state.wrap;
      syncToggleBtn(optWrapBtn, state.wrap);
      savePref('px-opt-wrap', state.wrap ? '1' : '0');
      if (bodyEl) bodyEl.setAttribute('data-wrap', String(state.wrap));
      if (state.diffMode === 'split' && state.currentKey && diffs[state.currentKey]) {
        renderDiff(state.currentKey, false);
      }
    });
  }
  if (hunkPrevBtn) hunkPrevBtn.addEventListener('click', function () { jumpHunk(-1); });
  if (hunkNextBtn) hunkNextBtn.addEventListener('click', function () { jumpHunk(1); });

  // Copy depot path
  var copyTimer = null;
  if (copyBtn) {
    copyBtn.addEventListener('click', function () {
      var d = state.currentKey && diffs[state.currentKey];
      var text = (d && d.depot_path) || (pathEl && pathEl.title) || '';
      if (!text) return;
      var finish = function () {
        copyBtn.classList.add('copied');
        var lbl = copyBtn.querySelector('.copy-lbl');
        if (lbl) lbl.textContent = 'Copied';
        clearTimeout(copyTimer);
        copyTimer = setTimeout(function () {
          copyBtn.classList.remove('copied');
          if (lbl) lbl.textContent = 'Copy';
        }, 1600);
      };
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(finish, function () { fallbackCopy(text, finish); });
      } else {
        fallbackCopy(text, finish);
      }
    });
  }
  function fallbackCopy(text, cb) {
    var ta = document.createElement('textarea');
    ta.value = text;
    ta.style.position = 'fixed';
    ta.style.opacity = '0';
    document.body.appendChild(ta);
    ta.select();
    try { document.execCommand('copy'); } catch (_e) {}
    document.body.removeChild(ta);
    cb();
  }

  // Click delegation: tree items, hunk folding, outside popover close
  document.addEventListener('click', function (ev) {
    var t = ev.target;
    if (!t || !t.closest) return;

    if (helpPop && !helpPop.classList.contains('hidden')) {
      if (!t.closest('#px-shortcuts-popover') && !t.closest('#px-btn-help')) {
        var interactive = t.closest('button, a, input, [tabindex]');
        setHelpOpen(false, !interactive);
      }
    }

    var hunkToggle = t.closest('.hunk-toggle');
    if (hunkToggle) {
      var block = hunkToggle.closest('.diff-hunk-block');
      var hb = block && block.querySelector('.hunk-body');
      if (hb) {
        var nextExp = hunkToggle.getAttribute('aria-expanded') !== 'true';
        hunkToggle.setAttribute('aria-expanded', String(nextExp));
        hb.classList.toggle('folded', !nextExp);
      }
      return;
    }

    if (t.closest('a.review-link')) return;

    var grOverlapBtn = t.closest('.gr-item[data-gr-depot]');
    if (grOverlapBtn) {
      jumpToOverlap(
        grOverlapBtn.getAttribute('data-gr-depot') || '',
        grOverlapBtn.getAttribute('data-gr-primary') || '',
        grOverlapBtn.getAttribute('data-gr-conflict') || ''
      );
      return;
    }

    var fileRow = t.closest('.file-row[data-diff-key]');
    if (fileRow) {
      focusTreeItem(fileRow, false);
      renderDiff(fileRow.getAttribute('data-diff-key'), true);
      return;
    }

    var branchNode = t.closest('.tree-item[aria-expanded]');
    if (branchNode) {
      var exp = branchNode.getAttribute('aria-expanded') === 'true';
      setNodeExpanded(branchNode, !exp);
      focusTreeItem(branchNode, false);
    }
  });

  // Global keyboard shortcuts & WAI-ARIA Tree APG
  document.addEventListener('keydown', function (ev) {
    if (ev.metaKey || ev.ctrlKey || ev.altKey) return;

    // Modal shortcut isolation: when shortcuts dialog is open, handle only Escape, ?, and Tab
    if (helpPop && !helpPop.classList.contains('hidden')) {
      if (ev.key === 'Escape' || ev.key === '?') {
        ev.preventDefault();
        setHelpOpen(false);
      } else if (ev.key === 'Tab') {
        ev.preventDefault();
        if (helpCloseBtn && typeof helpCloseBtn.focus === 'function') helpCloseBtn.focus();
      }
      return;
    }

    var tag = (ev.target && ev.target.tagName || '').toLowerCase();
    var isInput = tag === 'input' || tag === 'textarea' || (ev.target && ev.target.isContentEditable);
    if (isInput) return;

    if (ev.key === '/') {
      ev.preventDefault();
      if (searchInput) { searchInput.focus(); searchInput.select(); }
      return;
    }
    if (ev.key === 'Escape') {
      if (state.query) {
        ev.preventDefault();
        state.query = '';
        if (searchInput) searchInput.value = '';
        applyTreeFilters();
        return;
      }
      if (hasActiveFacets()) {
        ev.preventDefault();
        clearAllFacets();
        applyTreeFilters();
      }
      return;
    }
    if (ev.key === '?') {
      ev.preventDefault();
      setHelpOpen(helpPop ? helpPop.classList.contains('hidden') : false);
      return;
    }
    if (ev.key === 'a') { ev.preventDefault(); stepAlertFile(1); return; }
    if (ev.key === 'A') { ev.preventDefault(); stepAlertFile(-1); return; }
    if (ev.key === 'f') { ev.preventDefault(); cycleQuickFilter(); return; }
    if (ev.key === 'u') { ev.preventDefault(); setDiffMode('unified'); return; }
    if (ev.key === 's') { ev.preventDefault(); setDiffMode('split'); return; }
    if (ev.key === 'c') { ev.preventDefault(); applyCvd(!state.cvd); return; }
    if (ev.key === '[' || ev.key === 'p') { ev.preventDefault(); jumpHunk(-1); return; }
    if (ev.key === ']' || ev.key === 'n') { ev.preventDefault(); jumpHunk(1); return; }

    if (ev.key === 'j') {
      ev.preventDefault();
      stepTree(1);
      return;
    }
    if (ev.key === 'k') {
      ev.preventDefault();
      stepTree(-1);
      return;
    }

    var inTreeArrowCtx = isTreeArrowContext(document.activeElement || ev.target);
    if (inTreeArrowCtx && ev.key === 'ArrowDown') {
      ev.preventDefault();
      stepTree(1);
      return;
    }
    if (inTreeArrowCtx && ev.key === 'ArrowUp') {
      ev.preventDefault();
      stepTree(-1);
      return;
    }
    if (inTreeArrowCtx && ev.key === 'Home') {
      ev.preventDefault();
      var firsts = getVisibleTreeItems();
      if (firsts.length) focusTreeItem(firsts[0], true);
      return;
    }
    if (inTreeArrowCtx && ev.key === 'End') {
      ev.preventDefault();
      var lasts = getVisibleTreeItems();
      if (lasts.length) focusTreeItem(lasts[lasts.length - 1], true);
      return;
    }

    var focusedItem = document.activeElement && document.activeElement.closest ? document.activeElement.closest('.tree-item') : null;
    if (!focusedItem) return;

    if (ev.key === 'ArrowRight') {
      ev.preventDefault();
      if (focusedItem.hasAttribute('aria-expanded')) {
        if (focusedItem.getAttribute('aria-expanded') === 'false') {
          setNodeExpanded(focusedItem, true);
        } else {
          var grp = focusedItem.nextElementSibling;
          if (grp) {
            var candidates = grp.querySelectorAll('.tree-item');
            for (var ci = 0; ci < candidates.length; ci++) {
              if (isVisibleTreeItem(candidates[ci])) {
                focusTreeItem(candidates[ci], true);
                break;
              }
            }
          }
        }
      }
      return;
    }
    if (ev.key === 'ArrowLeft') {
      ev.preventDefault();
      if (focusedItem.hasAttribute('aria-expanded') && focusedItem.getAttribute('aria-expanded') === 'true') {
        setNodeExpanded(focusedItem, false);
      } else {
        var parentGrp = focusedItem.parentElement && focusedItem.parentElement.closest('.tree-group');
        var parentItem = parentGrp && parentGrp.previousElementSibling;
        if (parentItem && parentItem.classList.contains('tree-item')) {
          focusTreeItem(parentItem, false);
        }
      }
      return;
    }
    if (ev.key === 'Enter' || ev.key === ' ') {
      ev.preventDefault();
      if (focusedItem.hasAttribute('data-diff-key')) {
        renderDiff(focusedItem.getAttribute('data-diff-key'), true);
      } else if (focusedItem.hasAttribute('aria-expanded')) {
        var isExp = focusedItem.getAttribute('aria-expanded') === 'true';
        setNodeExpanded(focusedItem, !isExp);
      }
    }
  });

  /* ---- Initial Boot ---- */
  applyTheme(loadPref('px-theme', 'dark'));
  applyCvd(loadPref('px-cvd', '0') === '1');
  state.wordDiff = loadPref('px-opt-word', '1') !== '0';
  state.syntax = loadPref('px-opt-syntax', '1') !== '0';
  state.wrap = loadPref('px-opt-wrap', '0') === '1';
  syncToggleBtn(optWordBtn, state.wordDiff);
  syncToggleBtn(optSyntaxBtn, state.syntax);
  syncToggleBtn(optWrapBtn, state.wrap);
  state.diffMode = loadPref('px-diff-mode', 'unified') === 'split' ? 'split' : 'unified';
  if (modeUnifiedBtn) {
    modeUnifiedBtn.classList.toggle('active', state.diffMode === 'unified');
    modeUnifiedBtn.setAttribute('aria-pressed', String(state.diffMode === 'unified'));
  }
  if (modeSplitBtn) {
    modeSplitBtn.classList.toggle('active', state.diffMode === 'split');
    modeSplitBtn.setAttribute('aria-pressed', String(state.diffMode === 'split'));
  }

  state.suppressHashSync = true;
  restoreFromHash(false);
  applyTreeFilters();
  if (state.currentKey && diffs[state.currentKey]) {
    renderDiff(state.currentKey, false);
  } else if (bodyEl) {
    var ssrHunks = bodyEl.querySelectorAll('.diff-hunk-block[data-hunk-idx]');
    state.hunkCount = ssrHunks.length;
    state.hunkIdx = 0;
    if (state.hunkCount > 0) updateHunkIndicator();
  }
  state.suppressHashSync = false;

  if (typeof window !== 'undefined' && window.addEventListener) {
    window.addEventListener('hashchange', function () {
      state.suppressHashSync = true;
      restoreFromHash(true);
      applyTreeFilters();
      if (state.currentKey && diffs[state.currentKey]) {
        renderDiff(state.currentKey, false);
      }
      state.suppressHashSync = false;
    });
  }
}
