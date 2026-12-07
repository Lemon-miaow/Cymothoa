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
  const target = document.querySelector('[data-sse-refresh]');
  const statusEl = document.getElementById('sse-conn-text');
  const dotEl = document.getElementById('sse-conn-dot');
  if (typeof EventSource === 'undefined') return;
  let pending = null;
  function scheduleReload() {
    if (!target || document.querySelector('dialog[open]')) return;
    if (pending) return;
    pending = setTimeout(async () => {
      pending = null;
      try {
        const resp = await fetch(window.location.href, { headers: { 'X-Partial-Refresh': '1' } });
        if (!resp.ok) return;
        const doc = new DOMParser().parseFromString(await resp.text(), 'text/html');
        const fresh = doc.querySelector('[data-sse-refresh]');
        if (fresh) {
          target.innerHTML = fresh.innerHTML;
          window.dispatchEvent(new CustomEvent('cym:partial-swapped'));
        }
      } catch {}
    }, 450);
  }
  const es = new EventSource('/events/stream');
  es.onopen = () => {
    if (statusEl) statusEl.textContent = '实时事件流已连接';
    if (dotEl) dotEl.classList.add('pulse');
  };
  es.onerror = () => {
    if (statusEl) statusEl.textContent = '事件流重连中';
    if (dotEl) dotEl.classList.remove('pulse');
  };
  es.onmessage = (ev) => {
    scheduleReload();
    window.dispatchEvent(new CustomEvent('cym:sse', { detail: ev.data }));
  };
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

  window.cymCopyText = function (text, el) {
    if (!navigator.clipboard) return;
    navigator.clipboard.writeText(text).then(() => {
      if (!el) return;
      const prev = el.textContent;
      el.textContent = '已复制';
      setTimeout(() => { el.textContent = prev; }, 1200);
    }).catch(() => {});
  };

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
      window.cymCopyText(copy.dataset.copy, copy);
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

  const screenImg = document.getElementById('live-screen-img');
  const xInput = document.getElementById('takeover-x');
  const yInput = document.getElementById('takeover-y');
  if (screenImg && xInput && yInput) {
    screenImg.addEventListener('click', (ev) => {
      const rect = screenImg.getBoundingClientRect();
      if (!rect.width || !rect.height || !screenImg.naturalWidth) return;
      const x = Math.round(((ev.clientX - rect.left) / rect.width) * screenImg.naturalWidth);
      const y = Math.round(((ev.clientY - rect.top) / rect.height) * screenImg.naturalHeight);
      xInput.value = String(Math.max(0, x));
      yInput.value = String(Math.max(0, y));
    });
  }
})();
