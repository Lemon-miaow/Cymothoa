(function () {
  const root = document.documentElement;
  const mq = window.matchMedia && window.matchMedia('(prefers-color-scheme: dark)');
  function currentTheme() {
    const attr = root.getAttribute('data-theme');
    if (attr === 'light' || attr === 'dark') return attr;
    return mq && mq.matches ? 'dark' : 'light';
  }
  const btn = document.getElementById('theme-toggle');
  function syncThemeLabel() {
    if (!btn) return;
    btn.textContent = currentTheme() === 'dark' ? '浅色模式' : '深色模式';
  }
  syncThemeLabel();
  if (btn) {
    btn.addEventListener('click', () => {
      const next = currentTheme() === 'dark' ? 'light' : 'dark';
      root.setAttribute('data-theme', next);
      localStorage.setItem('cym-theme', next);
      syncThemeLabel();
    });
  }
  if (mq && mq.addEventListener) {
    mq.addEventListener('change', () => {
      if (!localStorage.getItem('cym-theme')) {
        root.setAttribute('data-theme', mq.matches ? 'dark' : 'light');
        syncThemeLabel();
      }
    });
  }
  const menuBtn = document.getElementById('menu-toggle');
  const sidebar = document.getElementById('app-sidebar');
  if (menuBtn && sidebar) {
    menuBtn.addEventListener('click', (ev) => {
      ev.stopPropagation();
      sidebar.classList.toggle('open');
    });
    document.addEventListener('click', (ev) => {
      if (sidebar.classList.contains('open') && !sidebar.contains(ev.target)) {
        sidebar.classList.remove('open');
      }
    });
  }
})();

(function () {
  const statusEl = document.getElementById('sse-conn-text');
  const dotEl = document.getElementById('sse-conn-dot');
  if (!statusEl || !dotEl) return;
  const target = document.querySelector('[data-sse-refresh]');
  const REFRESH_DELAY_MS = 450;
  const STREAM_RETRY_MS = 5000;
  let serverMarkup = target ? target.innerHTML : '';
  let refreshing = false;
  let refreshWanted = false;
  let missedEvents = false;

  async function scheduleRefresh() {
    if (!target) return;
    refreshWanted = true;
    if (refreshing) return;
    refreshing = true;
    while (refreshWanted) {
      await new Promise((resolve) => { setTimeout(resolve, REFRESH_DELAY_MS); });
      refreshWanted = false;
      await refreshTarget().catch(() => {});
    }
    refreshing = false;
  }

  async function refreshTarget() {
    const resp = await fetch(window.location.href, { headers: { 'X-Partial-Refresh': '1' } });
    if (!resp.ok) return;
    const doc = new DOMParser().parseFromString(await resp.text(), 'text/html');
    const fresh = doc.querySelector('[data-sse-refresh]');
    if (!fresh || fresh.innerHTML === serverMarkup) return;
    serverMarkup = fresh.innerHTML;
    swapKeepingLogScroll(serverMarkup);
  }

  function swapKeepingLogScroll(markup) {
    const before = document.getElementById('runtime-logs-pre');
    const scrollTop = before ? before.scrollTop : 0;
    const atNewest = before && before.scrollHeight - scrollTop - before.clientHeight < 8;
    target.innerHTML = markup;
    window.dispatchEvent(new CustomEvent('cym:partial-swapped'));
    const after = document.getElementById('runtime-logs-pre');
    if (after) after.scrollTop = atNewest ? after.scrollHeight : scrollTop;
  }

  function showConnection(text, live) {
    statusEl.textContent = text;
    dotEl.classList.toggle('pulse', live);
  }

  function openStream() {
    const es = new EventSource('/events/stream');
    es.onopen = () => {
      showConnection('实时事件流已连接', true);
      if (missedEvents) scheduleRefresh();
      missedEvents = false;
    };
    es.onerror = () => {
      missedEvents = true;
      if (es.readyState !== EventSource.CLOSED) {
        showConnection('事件流重连中', false);
        return;
      }
      showConnection('事件流已断开', false);
      setTimeout(reopenStream, STREAM_RETRY_MS);
    };
    es.onmessage = (ev) => {
      scheduleRefresh();
      window.dispatchEvent(new CustomEvent('cym:sse', { detail: ev.data }));
    };
  }

  // EventSource hides the HTTP status, so a plain request tells an ended session from an outage.
  async function reopenStream() {
    const probe = await fetch('/system').catch(() => null);
    if (probe && probe.status === 401) window.location.href = '/auth';
    else openStream();
  }

  openStream();
})();

(function () {
  window.cymPreviewMedia = function (url) {
    const dlg = document.getElementById('media-preview-dialog');
    const img = document.getElementById('media-preview-img');
    if (dlg && img) {
      img.src = url;
      dlg.showModal();
    }
  };

  window.cymFillPreset = function (action, paramsJson) {
    const sel = document.getElementById('action');
    const custom = document.getElementById('custom_action');
    const box = document.getElementById('params_json');
    if (sel) {
      const opt = Array.from(sel.options).find((o) => o.value === action);
      if (opt) {
        sel.value = action;
        if (custom) custom.value = '';
      } else if (custom) {
        custom.value = action;
      }
    }
    if (box) box.value = paramsJson;
  };

  const copyFeedback = new WeakMap();
  function showCopyResult(button, text) {
    const feedback = copyFeedback.get(button) || { label: button.textContent, timer: 0 };
    copyFeedback.set(button, feedback);
    clearTimeout(feedback.timer);
    button.textContent = text;
    feedback.timer = setTimeout(() => { button.textContent = feedback.label; }, 1200);
  }

  // navigator.clipboard is missing when the console is served over plain HTTP on a LAN address.
  function copyThroughSelection(text) {
    const focused = document.activeElement;
    const area = document.createElement('textarea');
    area.value = text;
    area.style.position = 'fixed';
    area.style.opacity = '0';
    document.body.append(area);
    area.select();
    const copied = document.execCommand('copy');
    area.remove();
    if (focused) focused.focus();
    return copied;
  }

  async function writeClipboard(text) {
    if (!navigator.clipboard) return copyThroughSelection(text);
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      return copyThroughSelection(text);
    }
  }

  async function copyFrom(button) {
    const copied = await writeClipboard(button.dataset.copy);
    showCopyResult(button, copied ? '已复制' : '复制失败');
  }

  function openAdapterDialog(config) {
    const dlg = document.getElementById('add-adapter-dialog');
    const form = dlg.querySelector('form');
    form.reset();
    for (const [name, value] of Object.entries(config)) {
      const field = form.elements.namedItem(name);
      if (!field) continue;
      if (field.type === 'checkbox') field.checked = value;
      else field.value = value;
    }
    syncAdapterFields();
    dlg.showModal();
  }

  document.addEventListener('click', (ev) => {
    const preview = ev.target.closest('[data-preview-url]');
    if (preview) {
      window.cymPreviewMedia(preview.dataset.previewUrl);
      return;
    }
    const preset = ev.target.closest('[data-preset-action]');
    if (preset) {
      window.cymFillPreset(preset.dataset.presetAction, preset.dataset.presetParams || '{}');
      return;
    }
    const copy = ev.target.closest('[data-copy]');
    if (copy) {
      copyFrom(copy);
      return;
    }
    const adapter = ev.target.closest('[data-adapter]');
    if (adapter) {
      openAdapterDialog(JSON.parse(adapter.dataset.adapter));
      return;
    }
    if (ev.target.tagName === 'DIALOG' && ev.target.open) {
      const r = ev.target.getBoundingClientRect();
      const inside = ev.clientX >= r.left && ev.clientX <= r.right && ev.clientY >= r.top && ev.clientY <= r.bottom;
      if (!inside) ev.target.close();
    }
  });

  const kindSel = document.getElementById('ad_kind');
  function syncAdapterFields() {
    if (!kindSel) return;
    const isServer = kindSel.value === 'http_server' || kindSel.value === 'ws_server';
    document.querySelectorAll('[data-field-server]').forEach((el) => {
      el.style.display = isServer ? '' : 'none';
    });
    document.querySelectorAll('[data-field-client]').forEach((el) => {
      el.style.display = isServer ? 'none' : '';
    });
  }
  if (kindSel) {
    kindSel.addEventListener('change', syncAdapterFields);
    syncAdapterFields();
  }

  const logBox = document.getElementById('debug-sse-stream');
  if (logBox) {
    let paused = false;
    const pauseBtn = document.getElementById('sse-pause-btn');
    const clearBtn = document.getElementById('sse-clear-btn');
    if (pauseBtn) {
      pauseBtn.addEventListener('click', () => {
        paused = !paused;
        pauseBtn.textContent = paused ? '继续监听' : '暂停监听';
      });
    }
    if (clearBtn) {
      clearBtn.addEventListener('click', () => { logBox.textContent = ''; });
    }
    window.addEventListener('cym:sse', (ev) => {
      if (paused) return;
      const line = '[' + new Date().toLocaleTimeString() + '] ' + ev.detail + '\n';
      if (logBox.textContent === '等待事件到达...') logBox.textContent = '';
      logBox.textContent = (line + logBox.textContent).slice(0, 18000);
    });
  }

  function showLocalTimes() {
    document.querySelectorAll('time[data-ms]').forEach((el) => {
      el.textContent = new Date(Number(el.dataset.ms)).toLocaleString();
    });
  }
  window.addEventListener('cym:partial-swapped', showLocalTimes);
  showLocalTimes();

  const logFilter = document.getElementById('log-filter-input');
  function applyLogFilter() {
    const logPre = document.getElementById('runtime-logs-pre');
    if (!logFilter || !logPre) return;
    if (logPre.dataset.raw === undefined) {
      logPre.dataset.raw = logPre.textContent;
    }
    const q = logFilter.value.trim().toLowerCase();
    const lines = logPre.dataset.raw.split('\n');
    logPre.textContent = q
      ? lines.filter((l) => l.toLowerCase().includes(q)).join('\n')
      : logPre.dataset.raw;
  }
  if (logFilter) {
    logFilter.addEventListener('input', applyLogFilter);
    window.addEventListener('cym:partial-swapped', applyLogFilter);
    applyLogFilter();
  }
})();

(function () {
  const img = document.getElementById('live-screen-img');
  if (!img) return;
  const statusEl = document.getElementById('screen-status');
  const liveUrl = img.getAttribute('src');
  const stillUrl = img.dataset.still;
  const LIVE_RESTART_MS = 14 * 60 * 1000;
  let mode = 'live';
  let restartTimer = setTimeout(startLive, LIVE_RESTART_MS);

  function setStatus(text) {
    if (statusEl) statusEl.textContent = text;
  }

  function startLive() {
    mode = 'live';
    img.src = liveUrl + '?t=' + Date.now();
    clearTimeout(restartTimer);
    restartTimer = setTimeout(startLive, LIVE_RESTART_MS);
  }

  function pollStill() {
    if (mode !== 'poll') return;
    if (document.hidden) {
      setTimeout(pollStill, 1000);
      return;
    }
    const next = new Image();
    next.onload = () => {
      if (mode === 'poll') img.src = next.src;
      setTimeout(pollStill, 1000);
    };
    next.onerror = () => setTimeout(pollStill, 3000);
    next.src = stillUrl + '?t=' + Date.now();
  }

  function fallBackToStills() {
    if (mode !== 'live') return;
    mode = 'poll';
    clearTimeout(restartTimer);
    setStatus('实时画面不可用，已改为每秒刷新快照');
    pollStill();
  }

  img.addEventListener('error', fallBackToStills);
  // The stream starts during HTML parsing, so it may have failed before this listener existed.
  if (img.complete && img.naturalWidth === 0) fallBackToStills();

  document.addEventListener('visibilitychange', () => {
    if (document.hidden && mode === 'live') {
      mode = 'paused';
      clearTimeout(restartTimer);
      img.src = 'data:,';
    } else if (!document.hidden && mode === 'paused') {
      startLive();
    }
  });

  if (img.dataset.takeover !== '1') return;

  const ERRORS = {
    rejected: '该输入不受支持或包含不允许的字符',
    failed: '宿主未能执行该输入',
  };
  const KEYMAP = {
    Enter: 'Return', Backspace: 'BackSpace', Escape: 'Escape', Tab: 'Tab', Delete: 'Delete',
    ArrowUp: 'Up', ArrowDown: 'Down', ArrowLeft: 'Left', ArrowRight: 'Right',
    Home: 'Home', End: 'End', PageUp: 'Prior', PageDown: 'Next',
  };
  let ws = null;
  let wsReady = false;
  let failedConnects = 0;
  let lastPoint = null;
  let heldButton = null;
  let lastMoveAt = 0;
  const wheelAcc = { x: 0, y: 0 };

  function connect() {
    const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
    ws = new WebSocket(proto + '//' + location.host + '/screen/ws');
    ws.onopen = () => {
      wsReady = true;
      failedConnects = 0;
      setStatus('接管输入已连接：画面支持点击、拖动、滚轮与键盘输入');
    };
    ws.onmessage = (ev) => {
      let msg = {};
      try { msg = JSON.parse(ev.data); } catch {}
      if (msg.error === 'readonly') location.href = '/screen?msg=readonly';
      else if (msg.error) setStatus(ERRORS[msg.error] || msg.error);
    };
    ws.onclose = () => {
      const wasReady = wsReady;
      wsReady = false;
      failedConnects = wasReady ? 0 : failedConnects + 1;
      if (failedConnects >= 3) {
        setStatus('接管输入不可用（接管可能已结束），请刷新页面');
        return;
      }
      setStatus('接管输入已断开，正在重连');
      setTimeout(connect, 2000);
    };
  }

  function send(msg) {
    if (!wsReady) return false;
    ws.send(JSON.stringify(msg));
    return true;
  }

  function point(ev) {
    const r = img.getBoundingClientRect();
    const w = img.naturalWidth;
    const h = img.naturalHeight;
    if (!r.width || !r.height || !w || !h) return null;
    const x = Math.round(((ev.clientX - r.left) / r.width) * w);
    const y = Math.round(((ev.clientY - r.top) / r.height) * h);
    return { x: Math.min(Math.max(0, x), w - 1), y: Math.min(Math.max(0, y), h - 1) };
  }

  img.addEventListener('contextmenu', (ev) => ev.preventDefault());
  img.addEventListener('pointerdown', (ev) => {
    const p = point(ev);
    if (!p || !wsReady) return;
    ev.preventDefault();
    img.focus({ preventScroll: true });
    img.setPointerCapture(ev.pointerId);
    lastPoint = p;
    heldButton = ev.button;
    send({ t: 'down', x: p.x, y: p.y, b: heldButton, at: Math.round(ev.timeStamp) });
  });
  img.addEventListener('pointermove', (ev) => {
    const now = performance.now();
    if (now - lastMoveAt < 40) return;
    const p = point(ev);
    if (!p) return;
    lastMoveAt = now;
    lastPoint = p;
    send({ t: 'move', x: p.x, y: p.y });
  });
  // With several buttons down, pointerup reports the last one released, not the one pressed first.
  function release(ev) {
    if (heldButton === null) return;
    const p = point(ev) || lastPoint;
    send({ t: 'up', x: p.x, y: p.y, b: heldButton, at: Math.round(ev.timeStamp) });
    heldButton = null;
  }
  img.addEventListener('pointerup', release);
  img.addEventListener('pointercancel', release);
  img.addEventListener('wheel', (ev) => {
    const p = point(ev);
    if (!p || !wsReady) return;
    ev.preventDefault();
    const scale = ev.deltaMode === 1 ? 40 : ev.deltaMode === 2 ? 800 : 1;
    wheelAcc.x += ev.deltaX * scale;
    wheelAcc.y += ev.deltaY * scale;
    const dx = Math.trunc(wheelAcc.x / 100);
    const dy = Math.trunc(wheelAcc.y / 100);
    if (!dx && !dy) return;
    wheelAcc.x -= dx * 100;
    wheelAcc.y -= dy * 100;
    send({ t: 'wheel', x: p.x, y: p.y, dx, dy });
  }, { passive: false });

  function keyName(ev) {
    const mods = (ev.ctrlKey ? 'ctrl+' : '') + (ev.altKey ? 'alt+' : '') + (ev.metaKey ? 'super+' : '');
    const special = KEYMAP[ev.key] || (/^F\d{1,2}$/.test(ev.key) ? ev.key : '');
    if (special) return mods + (ev.shiftKey ? 'shift+' : '') + special;
    if (!mods) return '';
    if (ev.key === ' ') return mods + 'space';
    return /^[a-z0-9]$/i.test(ev.key) ? mods + (ev.shiftKey ? 'shift+' : '') + ev.key.toLowerCase() : '';
  }
  img.addEventListener('keydown', (ev) => {
    if (ev.isComposing || !wsReady) return;
    const name = keyName(ev);
    if (name) {
      ev.preventDefault();
      send({ t: 'key', key: name });
    } else if (ev.key.length === 1 && !ev.ctrlKey && !ev.altKey && !ev.metaKey) {
      ev.preventDefault();
      send({ t: 'text', text: ev.key });
    }
  });

  const keysForm = document.querySelector('[data-screen-keys]');
  if (keysForm) {
    keysForm.addEventListener('submit', (ev) => {
      const key = ev.submitter && ev.submitter.value;
      if (key && send({ t: 'key', key })) ev.preventDefault();
    });
  }
  const textForm = document.querySelector('[data-screen-text]');
  if (textForm) {
    textForm.addEventListener('submit', (ev) => {
      const input = textForm.querySelector('input[name="text"]');
      if (!input || !input.value || !send({ t: 'text', text: input.value })) return;
      ev.preventDefault();
      input.value = '';
    });
  }
  const xInput = document.getElementById('takeover-x');
  const yInput = document.getElementById('takeover-y');
  img.addEventListener('click', (ev) => {
    if (wsReady || !xInput || !yInput) return;
    const p = point(ev);
    if (!p) return;
    xInput.value = String(p.x);
    yInput.value = String(p.y);
  });

  connect();
})();
