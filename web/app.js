(() => {
  'use strict';

  const $ = (sel, root = document) => root.querySelector(sel);
  const $$ = (sel, root = document) => Array.from(root.querySelectorAll(sel));
  const TOKEN = new URLSearchParams(location.search).get('token') || '';

  const S = {
    token: TOKEN,
    meta: null,
    items: [],
    filtered: [],
    folders: [],
    player: null,
    ws: null,
    wsOnline: false,
    reconnectDelay: 1000,
    reconnectTimer: null,
    pollTimer: null,
    scanTimer: null,
    loading: false,
    limit: 120,
    search: '',
    folder: '',
    sort: 'name',
    detail: null,
    dirs: null,
    browse: null,
    folderBusy: false,
    folderRefreshTimer: null,
    localItem: null,
    basePos: 0,
    baseAt: 0,
    duration: 0,
    paused: true,
    dragging: false,
    remoteOpen: false,
    notifiedPlayerError: '',
    libVersion: 0,
    hasLoadedOnce: false,
  };

  /* ------------------------------------------------------------------ */
  /* helpers                                                             */
  /* ------------------------------------------------------------------ */

  function withToken(url) {
    if (!S.token) return url;
    return url + (url.includes('?') ? '&' : '?') + 'token=' + encodeURIComponent(S.token);
  }

  function esc(value) {
    return String(value == null ? '' : value)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  async function api(path, options = {}) {
    const opts = { ...options };
    opts.headers = { ...(opts.headers || {}) };
    if (S.token) opts.headers['x-mpvcast-token'] = S.token;
    if (opts.body && !opts.headers['Content-Type']) {
      opts.headers['Content-Type'] = 'application/json';
    }
    const resp = await fetch(withToken(path), opts);
    let data = null;
    const text = await resp.text();
    if (text) {
      try { data = JSON.parse(text); } catch (_) { data = { error: text }; }
    }
    if (!resp.ok) {
      const message = (data && data.error) || `请求失败 (${resp.status})`;
      const err = new Error(message);
      err.status = resp.status;
      throw err;
    }
    return data;
  }

  function fmtDur(seconds) {
    if (!Number.isFinite(seconds) || seconds <= 0) return '--:--';
    const total = Math.max(0, Math.round(seconds));
    const h = Math.floor(total / 3600);
    const m = Math.floor((total % 3600) / 60);
    const s = total % 60;
    if (h > 0) return `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`;
    return `${m}:${String(s).padStart(2, '0')}`;
  }

  function fmtDurShort(seconds) {
    if (!Number.isFinite(seconds) || seconds <= 0) return '0:00';
    return fmtDur(seconds);
  }

  function fmtSize(bytes) {
    if (!bytes) return '';
    const units = ['B', 'KB', 'MB', 'GB', 'TB'];
    let value = bytes;
    let unit = 0;
    while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit++; }
    const digits = value >= 100 ? 0 : value >= 10 ? 1 : 2;
    return `${value.toFixed(digits)} ${units[unit]}`;
  }

  function fmtRes(item) {
    if (item.width && item.height) return `${item.width}×${item.height}`;
    return '';
  }

  function toast(message, type = '') {
    const box = $('#toasts');
    const el = document.createElement('div');
    el.className = 'toast' + (type === 'error' ? ' error' : '');
    el.textContent = message;
    box.appendChild(el);
    setTimeout(() => {
      el.style.opacity = '0';
      el.style.transition = 'opacity .2s';
      setTimeout(() => el.remove(), 220);
    }, type === 'error' ? 5200 : 3000);
  }

  async function copyText(text) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch (_) {
      try {
        const ta = document.createElement('textarea');
        ta.value = text;
        ta.style.position = 'fixed';
        ta.style.opacity = '0';
        document.body.appendChild(ta);
        ta.select();
        document.execCommand('copy');
        ta.remove();
        return true;
      } catch (err) {
        return false;
      }
    }
  }

  function openModal(id) {
    const el = document.getElementById(id);
    if (!el) return;
    el.classList.remove('hidden');
    document.body.classList.add('locked');
  }

  function closeModal(id) {
    const el = document.getElementById(id);
    if (!el) return;
    el.classList.add('hidden');
    if (!$$('.modal:not(.hidden), .remote:not(.hidden)').length) {
      document.body.classList.remove('locked');
    }
    if (id === 'localPlayer') stopLocalVideo();
  }

  function closeAllModals() {
    $$('.modal:not(.hidden)').forEach((el) => closeModal(el.id));
    closeRemote();
  }

  function openRemote() {
    S.remoteOpen = true;
    $('#remote').classList.remove('hidden');
    document.body.classList.add('locked');
    const scroll = $('#remoteScroll');
    if (scroll) scroll.scrollTop = 0;
    syncRemote(true);
  }

  function closeRemote() {
    S.remoteOpen = false;
    $('#remote').classList.add('hidden');
    if (!$('.modal:not(.hidden)')) document.body.classList.remove('locked');
  }

  /* ------------------------------------------------------------------ */
  /* library                                                             */
  /* ------------------------------------------------------------------ */

  async function loadLibrary(opts = {}) {
    if (S.loading) return;
    S.loading = true;
    if (!S.hasLoadedOnce) $('#loading').classList.remove('hidden');
    try {
      const data = await api('/api/library');
      const changedVersion = data.library_version !== S.libVersion || !S.hasLoadedOnce;
      S.meta = data;
      S.items = Array.isArray(data.items) ? data.items : [];
      S.libVersion = data.library_version;
      S.hasLoadedOnce = true;
      S.limit = Math.max(120, Math.min(S.limit, S.items.length || 120));
      buildFolders();
      updateHeader();
      applyFilters();
      updateScanState();
      if (data.scanning) scheduleScanPoll();
      if (opts.scanDone) toast(`扫描完成，共 ${data.count} 个视频`);
      if (changedVersion && opts.reload) {
        // 库版本变化时，保持当前筛选与滚动位置，仅刷新列表。
      }
      if (!$('#folders').classList.contains('hidden')) {
        clearTimeout(S.folderRefreshTimer);
        S.folderRefreshTimer = setTimeout(refreshFolders, 300);
      }
    } catch (err) {
      if (err.status === 401) {
        toast('需要访问口令，请在网址后添加 ?token=...', 'error');
      } else {
        toast(err.message || '读取视频库失败', 'error');
      }
      $('#loading').classList.add('hidden');
      showEmpty('无法读取视频库', err.message || '请确认服务正在运行。', false);
    } finally {
      S.loading = false;
    }
  }

  function folderOptionLabel(folder) {
    if (folder.length <= 24) return folder;
    return folder.slice(0, 14) + '…' + folder.slice(-9);
  }

  function buildFolders() {
    const set = new Set();
    S.items.forEach((item) => { if (item.folder) set.add(item.folder); });
    S.folders = Array.from(set).sort((a, b) => a.localeCompare(b, 'zh-CN'));
    const select = $('#folderSelect');
    const current = S.folder;
    select.innerHTML = '<option value="">全部文件夹</option>' +
      S.folders.map((f) => `<option value="${esc(f)}" title="${esc(f)}">${esc(folderOptionLabel(f))}</option>`).join('');
    if (S.folders.includes(current)) {
      select.value = current;
    } else {
      S.folder = '';
      select.value = '';
    }
    select.title = select.value || '全部文件夹';
  }

  function updateHeader() {
    if (!S.meta) return;
    const d = S.meta;
    $('#deviceName').textContent = d.name || 'MPV Cast';
    $('#lanUrl').textContent = (d.base_url || location.origin) + '/';
    $('#rendererName').textContent = d.dlna?.renderer?.friendly_name || d.name;
    $('#serverName').textContent = d.dlna?.server?.friendly_name || '—';
    $('#helpRenderer').textContent = d.dlna?.renderer?.friendly_name || d.name;
    $('#helpServer').textContent = d.dlna?.server?.friendly_name || '—';
    $('#helpUrl').textContent = (d.base_url || location.origin) + '/';
    $('#versionText').textContent = 'v' + (d.version || '');
    $('#countBadge').textContent = String(S.items.length);
    const qr = $('#qrImg');
    if (qr && !qr.src) {
      qr.src = withToken('/api/qr');
      qr.onerror = () => { const wrap = qr.closest('.hero-qr'); if (wrap) wrap.style.display = 'none'; };
    }
    document.title = 'MPV Cast · 视频投屏与媒体库';
    updateScanState();
  }

  function updateScanState() {
    if (!S.meta) return;
    const scanning = !!S.meta.scanning;
    const done = S.meta.scan_done || 0;
    const total = S.meta.scan_total || 0;
    const libBadge = $('#libBadge');
    const miniLib = $('#miniLib');
    const miniText = scanning
      ? (total > 0 ? `扫描中 ${done}/${total}` : '扫描中…')
      : `${S.items.length} 个视频`;
    if (miniLib) {
      miniLib.textContent = miniText;
      miniLib.className = 'badge ' + (scanning ? 'warn' : 'ok');
    }
    if (scanning) {
      libBadge.textContent = total > 0 ? `扫描中 ${done}/${total}` : '扫描中…';
      libBadge.className = 'badge warn';
      $('#scanHint').textContent = total > 0 ? `正在解析视频元数据 ${done}/${total}…` : '正在扫描视频目录…';
      $('#scanBtn').disabled = true;
      $('#scanBtn').classList.add('busy');
    } else {
      libBadge.textContent = `${S.items.length} 个视频`;
      libBadge.className = 'badge ok';
      $('#scanBtn').disabled = false;
      $('#scanBtn').classList.remove('busy');
      const folderCount = S.folders.length;
      $('#scanHint').textContent = S.items.length
        ? `共 ${S.items.length} 个视频 · ${folderCount} 个文件夹`
        : '';
    }
    if (!S.player) {
      $('#playerBadge').textContent = '检测中';
      $('#playerBadge').className = 'badge';
    }
  }

  function scheduleScanPoll() {
    clearTimeout(S.scanTimer);
    S.scanTimer = setTimeout(async () => {
      const wasScanning = S.meta?.scanning;
      await loadLibrary();
      if (wasScanning && S.meta && !S.meta.scanning) {
        toast(`扫描完成，共 ${S.items.length} 个视频`);
      } else if (S.meta?.scanning) {
        scheduleScanPoll();
      }
    }, 1800);
  }

  function applyFilters(resetLimit = true) {
    if (resetLimit) S.limit = 120;
    const term = S.search.trim().toLowerCase();
    let list = S.items;
    if (term) {
      list = list.filter((item) => {
        const haystack = `${item.title}\n${item.file_name}\n${item.folder}\n${item.rel_dir}`.toLowerCase();
        return haystack.includes(term);
      });
    }
    if (S.folder) list = list.filter((item) => item.folder === S.folder);
    list = list.slice();
    switch (S.sort) {
      case 'recent':
        list.sort((a, b) => (b.added_at || 0) - (a.added_at || 0) || (b.mtime || 0) - (a.mtime || 0));
        break;
      case 'duration':
        list.sort((a, b) => (b.duration || 0) - (a.duration || 0));
        break;
      case 'size':
        list.sort((a, b) => (b.size || 0) - (a.size || 0));
        break;
      default:
        list.sort((a, b) => a.title.localeCompare(b.title, 'zh-CN'));
    }
    S.filtered = list;
    $('#countBadge').textContent = String(list.length);
    renderCards();
    if (!S.meta?.scanning) {
      if (S.items.length === 0) {
        showEmpty(
          '视频库还是空的',
          '点击「添加文件夹」选择电脑上的视频目录；文件夹里的视频会自动递归加入视频库。',
          true
        );
      } else if (list.length === 0) {
        showEmpty('没有匹配的视频', '换个关键词，或清除文件夹筛选试试。', false);
      } else {
        $('#empty').classList.add('hidden');
      }
    } else {
      $('#empty').classList.add('hidden');
    }
    if (term || S.folder) {
      $('#scanHint').textContent = `筛选出 ${list.length} 个视频`;
    } else if (S.meta && !S.meta.scanning) {
      $('#scanHint').textContent = `共 ${S.items.length} 个视频 · ${S.folders.length} 个文件夹`;
    }
  }

  function showEmpty(title, text, showScan) {
    $('#loading').classList.add('hidden');
    $('#grid').innerHTML = '';
    const empty = $('#empty');
    empty.classList.remove('hidden');
    $('h4', empty).textContent = title;
    $('#emptyText').textContent = text;
    $('#emptyScanBtn').classList.toggle('hidden', !showScan);
    $('#emptyAddFolderBtn').classList.toggle('hidden', !showScan);
  }

  function renderCards() {
    $('#loading').classList.add('hidden');
    const grid = $('#grid');
    grid.innerHTML = '';
    const list = S.filtered.slice(0, S.limit);
    const frag = document.createDocumentFragment();
    list.forEach((item) => frag.appendChild(cardElement(item)));
    grid.appendChild(frag);
    $('#loadMoreBtn').classList.toggle('hidden', S.filtered.length <= S.limit);
  }

  function cardElement(item) {
    const card = document.createElement('article');
    card.className = 'card';
    card.dataset.id = item.id;
    const initial = (item.title || '?').trim().charAt(0).toUpperCase();
    const res = fmtRes(item);
    card.innerHTML = `
      <div class="poster">
        <div class="poster-fallback"><svg><use href="#i-film"/></svg><span class="initial">${esc(initial)}</span></div>
        <img loading="lazy" alt="" src="${esc(withToken(item.thumb_url))}">
        <span class="duration-badge">${esc(fmtDur(item.duration))}</span>
        <button class="card-cast" title="在电脑上播放" aria-label="在电脑上播放">
          <svg><use href="#i-cast"/></svg>
        </button>
      </div>
      <div class="card-body">
        <div class="card-title">${esc(item.title)}</div>
        <div class="card-meta">
          ${res ? `<span class="res">${esc(res)}</span><span class="dot"></span>` : ''}
          <span>${esc((item.file_name.split('.').pop() || '').toUpperCase())}</span>
          <span class="dot hide-mobile"></span>
          <span class="hide-mobile">${esc(fmtSize(item.size))}</span>
        </div>
      </div>`;
    const img = $('img', card);
    img.addEventListener('load', () => img.classList.add('ready'));
    img.addEventListener('error', () => img.remove());
    card.addEventListener('click', () => openDetail(item));
    $('.card-cast', card).addEventListener('click', (event) => {
      event.stopPropagation();
      playOnPC(item);
    });
    return card;
  }

  /* ------------------------------------------------------------------ */
  /* detail / playback                                                   */
  /* ------------------------------------------------------------------ */

  function openDetail(item) {
    S.detail = item;
    $('#detailTitle').textContent = item.title;
    const detailFolder = item.folder || item.root || '视频库';
    $('#detailFolder').textContent = detailFolder;
    $('#detailFolder').title = detailFolder;
    $('#detailFile').textContent = item.file_name;
    const dur = $('#detailDuration');
    dur.textContent = fmtDur(item.duration);
    dur.style.display = item.duration > 0 ? '' : 'none';

    const poster = $('#detailPoster');
    const img = $('#detailImg');
    img.classList.remove('ready');
    img.onload = () => img.classList.add('ready');
    img.onerror = () => img.classList.remove('ready');
    img.src = withToken(item.thumb_url);

    const chips = [];
    const res = fmtRes(item);
    if (res) chips.push(`<span class="chip accent">${esc(res)}</span>`);
    if (item.duration > 0) chips.push(`<span class="chip">${esc(fmtDur(item.duration))}</span>`);
    if (item.video_codec || item.audio_codec) {
      chips.push(`<span class="chip">${esc([item.video_codec, item.audio_codec].filter(Boolean).join(' · '))}</span>`);
    }
    const ext = (item.file_name.split('.').pop() || '').toUpperCase();
    if (ext) chips.push(`<span class="chip">${esc(ext)}</span>`);
    if (item.size) chips.push(`<span class="chip">${esc(fmtSize(item.size))}</span>`);
    if (item.subtitle_count > 0) chips.push(`<span class="chip accent">外挂字幕 ${item.subtitle_count}</span>`);
    $('#detailChips').innerHTML = chips.join('');

    const dl = $('#detailDownload');
    dl.href = withToken(`${item.stream_url}?download=1`);
    dl.setAttribute('download', item.file_name || 'video');

    openModal('detail');
  }

  async function playOnPC(item) {
    const queue = S.filtered.slice(0, 300).map((i) => i.id);
    if (!queue.includes(item.id)) queue.unshift(item.id);
    try {
      const res = await api('/api/play', {
        method: 'POST',
        body: JSON.stringify({ id: item.id, queue }),
      });
      setPlayer(res.state);
      closeModal('detail');
      // 远程面板本身会打开，不再弹出重复提示（也避免遮挡面板头部）。
      setTimeout(openRemote, 350);
    } catch (err) {
      toast(err.message || '发送到电脑失败', 'error');
    }
  }

  function playInBrowser(item) {
    S.localItem = item;
    $('#videoTitle').textContent = item.title;
    const video = $('#videoEl');
    $('#videoTip').classList.add('hidden');
    video.poster = withToken(item.thumb_url);
    video.src = withToken(item.stream_url);
    video.load();
    openModal('localPlayer');
    const promise = video.play();
    if (promise && promise.catch) promise.catch(() => {});
  }

  function stopLocalVideo() {
    const video = $('#videoEl');
    if (!video) return;
    try { video.pause(); } catch (_) {}
    video.removeAttribute('src');
    video.load();
    S.localItem = null;
  }

  /* ------------------------------------------------------------------ */
  /* websocket / player state                                            */
  /* ------------------------------------------------------------------ */

  function connectWS() {
    clearTimeout(S.reconnectTimer);
    if (S.ws) {
      try { S.ws.close(); } catch (_) {}
      S.ws = null;
    }
    const proto = location.protocol === 'https:' ? 'wss' : 'ws';
    const url = `${proto}://${location.host}/ws${S.token ? '?token=' + encodeURIComponent(S.token) : ''}`;
    let ws;
    try {
      ws = new WebSocket(url);
    } catch (err) {
      setConn(false);
      scheduleReconnect();
      return;
    }
    S.ws = ws;
    ws.onopen = () => {
      S.wsOnline = true;
      S.reconnectDelay = 1000;
      setConn(true);
      clearInterval(S.pollTimer);
      S.pollTimer = null;
      loadLibrary();
    };
    ws.onmessage = (event) => {
      let msg;
      try { msg = JSON.parse(event.data); } catch (_) { return; }
      if (msg.type === 'player') {
        setPlayer(msg.state);
      } else if (msg.type === 'library') {
        handleLibraryEvent(msg);
      }
    };
    ws.onclose = () => {
      if (S.ws !== ws) return;
      S.wsOnline = false;
      setConn(false);
      startPolling();
      scheduleReconnect();
    };
    ws.onerror = () => { try { ws.close(); } catch (_) {} };
  }

  function scheduleReconnect() {
    clearTimeout(S.reconnectTimer);
    S.reconnectTimer = setTimeout(() => {
      S.reconnectDelay = Math.min(S.reconnectDelay * 1.7, 10000);
      connectWS();
    }, S.reconnectDelay);
  }

  function startPolling() {
    if (S.pollTimer) return;
    S.pollTimer = setInterval(async () => {
      if (S.wsOnline) return;
      try {
        const data = await api('/api/state');
        if (data && data.player) setPlayer(data.player);
      } catch (_) {}
    }, 2000);
  }

  function setConn(online) {
    const dot = $('#wsDot');
    dot.classList.toggle('online', online);
    dot.classList.toggle('offline', !online);
    $('#wsLabel').textContent = online ? '已连接' : '离线';
  }

  function handleLibraryEvent(msg) {
    if (msg.version !== S.libVersion) {
      loadLibrary();
      if (!$('#folders').classList.contains('hidden')) {
        setTimeout(refreshFolders, 900);
      }
    } else if (S.meta) {
      if (typeof msg.scanning === 'boolean' && S.meta.scanning !== msg.scanning) {
        S.meta.scanning = msg.scanning;
      }
      S.meta.scan_done = msg.scan_done;
      S.meta.scan_total = msg.scan_total;
      updateScanState();
      if (msg.scanning) scheduleScanPoll();
    }
  }

  function sourceLabel(source) {
    if (source === 'dlna') return '来自手机投屏';
    if (source === 'web') return '来自视频库';
    return source || '电脑播放';
  }

  function findItem(id) {
    if (!id) return null;
    return S.items.find((i) => i.id === id) || null;
  }

  function setPlayer(state) {
    if (!state) return;
    const previousId = S.player?.item_id;
    const wasAvailable = S.player?.available;
    S.player = state;
    S.basePos = Number.isFinite(state.position) ? state.position : 0;
    S.baseAt = performance.now();
    S.duration = Number.isFinite(state.duration) ? state.duration : 0;
    S.paused = !!state.paused;

    const badge = $('#playerBadge');
    const miniPlayer = $('#miniPlayer');
    if (!state.available) {
      badge.textContent = '播放器离线';
      badge.className = 'badge bad';
      badge.title = state.error || 'mpv 未运行，点击重试';
      badge.disabled = false;
      if (miniPlayer) {
        miniPlayer.textContent = '播放器离线';
        miniPlayer.className = 'badge bad';
      }
      if (state.error && state.error !== S.notifiedPlayerError) {
        S.notifiedPlayerError = state.error;
        toast(state.error, 'error');
      }
    } else {
      badge.textContent = 'mpv 就绪';
      badge.className = 'badge ok';
      badge.title = '点击重启播放器';
      badge.disabled = false;
      if (miniPlayer) {
        miniPlayer.textContent = 'mpv 就绪';
        miniPlayer.className = 'badge ok';
      }
      S.notifiedPlayerError = '';
    }
    if (wasAvailable === false && state.available) {
      toast('播放器已就绪');
    }

    updateNowBar();
    syncRemote(false);
    if (state.item_id) {
      if (state.item_id !== previousId) {
        const item = findItem(state.item_id);
        if (item) updateNowArt(item);
        else clearNowArt();
      }
    } else if (state.title) {
      clearNowArt();
    }
    updateMediaSession(state);
  }

  function currentPosition() {
    if (!S.player) return 0;
    if (S.paused || S.player.idle) return Math.max(0, Math.min(S.basePos, S.duration || S.basePos));
    let pos = S.basePos + (performance.now() - S.baseAt) / 1000 * (S.player.speed || 1);
    if (S.duration > 0) pos = Math.min(pos, S.duration);
    return Math.max(0, pos);
  }

  function updateMediaSession(state) {
    if (!('mediaSession' in navigator) || !state || !state.title) return;
    try {
      const item = findItem(state.item_id);
      navigator.mediaSession.metadata = new MediaMetadata({
        title: state.title,
        artist: 'MPV Cast',
        album: sourceLabel(state.source),
        artwork: item ? [{ src: withToken(item.thumb_url), sizes: '640x360', type: 'image/jpeg' }] : [],
      });
    } catch (_) {}
  }

  function updateNowBar() {
    const bar = $('#nowBar');
    const p = S.player;
    const hasMedia = p && (p.title || (p.queue && p.queue.length));
    if (!hasMedia) {
      bar.classList.add('hidden');
      return;
    }
    bar.classList.remove('hidden');
    const title = p.title || p.queue?.[p.index]?.title || '未在播放';
    $('#nowTitle').textContent = title;
    const sub = [];
    sub.push(sourceLabel(p.source));
    if (p.queue && p.queue.length > 1) sub.push(`${p.index + 1}/${p.queue.length}`);
    if (p.idle) sub.push('已停止');
    else if (p.paused) sub.push('已暂停');
    $('#nowSub').textContent = sub.join(' · ');
    setIcon($('#barToggle'), p.paused || p.idle ? 'i-play' : 'i-pause');
    $('#barToggle').disabled = !p.available;
    if (p.item_id) {
      const item = findItem(p.item_id);
      if (item) updateNowArt(item);
    }
    document.title = p.title
      ? `${p.paused || p.idle ? '' : '▶ '}${p.title} · MPV Cast`
      : 'MPV Cast · 视频投屏与媒体库';
  }

  function setIcon(button, symbol) {
    const use = button.querySelector('use');
    if (use) use.setAttribute('href', `#${symbol}`);
  }

  function clearNowArt() {
    const art = $('#nowArt');
    art.innerHTML = '<svg><use href="#i-film"/></svg>';
    const remote = $('#remoteThumb');
    remote.removeAttribute('src');
    remote.classList.remove('ready');
    remote.dataset.id = '';
  }

  function updateNowArt(item) {
    const art = $('#nowArt');
    art.innerHTML = `<img alt="" src="${esc(withToken(item.thumb_url))}">`;
    const img = $('img', art);
    img.onerror = () => { art.innerHTML = '<svg><use href="#i-film"/></svg>'; };
    const remote = $('#remoteThumb');
    remote.src = withToken(item.thumb_url);
    remote.classList.remove('ready');
    remote.onload = () => remote.classList.add('ready');
    remote.onerror = () => remote.classList.remove('ready');
  }

  async function sendPlayer(action) {
    try {
      const res = await api('/api/player', {
        method: 'POST',
        body: JSON.stringify(action),
      });
      if (res && res.state) setPlayer(res.state);
      return res;
    } catch (err) {
      toast(err.message || '操作失败', 'error');
      return null;
    }
  }

  function togglePlay() {
    if (!S.player || !S.player.available) {
      toast('电脑播放器未就绪，点击右上角状态可重试', 'error');
      return;
    }
    sendPlayer({ action: 'toggle' });
  }

  function seekTo(seconds) {
    if (!S.player || !S.player.available) return;
    const target = Math.max(0, Math.min(seconds, S.duration || seconds));
    S.basePos = target;
    S.baseAt = performance.now();
    sendPlayer({ action: 'seek', position: target });
    updateProgressUI();
  }

  /* ------------------------------------------------------------------ */
  /* remote sheet                                                        */
  /* ------------------------------------------------------------------ */

  function syncRemote(force) {
    if (!S.player) return;
    if (!S.remoteOpen && !force) return;
    const p = S.player;
    const title = p.title || p.queue?.[p.index]?.title || '未在播放';
    $('#remoteTitle').textContent = title;
    $('#remoteSource').textContent = sourceLabel(p.source);
    const item = findItem(p.item_id);
    if (item) {
      const meta = [fmtRes(item), fmtSize(item.size)].filter(Boolean).join(' · ');
      $('#remoteMeta').textContent = meta || (p.queue?.length > 1 ? `第 ${p.index + 1} / ${p.queue.length} 个` : '');
      const thumb = $('#remoteThumb');
      if (thumb.dataset.id !== item.id) {
        thumb.dataset.id = item.id;
        thumb.src = withToken(item.thumb_url);
        thumb.classList.remove('ready');
        thumb.onload = () => thumb.classList.add('ready');
        thumb.onerror = () => thumb.classList.remove('ready');
      }
    } else if (p.queue?.length) {
      $('#remoteMeta').textContent = `第 ${p.index + 1} / ${p.queue.length} 个`;
    } else {
      $('#remoteMeta').textContent = '从视频库选择，或在手机上投屏';
    }
    $('#remoteDur').textContent = fmtDur(S.duration);
    setIcon($('#remoteToggle'), p.paused || p.idle ? 'i-play' : 'i-pause');
    setIcon($('#remoteMute'), p.muted ? 'i-mute' : 'i-volume');
    $('#remoteVolume').value = String(Math.round(p.volume || 0));
    $('#remoteVolume').style.setProperty('--fill', `${Math.round(p.volume || 0)}%`);
    $('#remoteSpeed').value = String(p.speed || 1);
    if (![...$('#remoteSpeed').options].some((o) => Number(o.value) === Number(p.speed || 1))) {
      $('#remoteSpeed').value = '1';
    }
    $('#remoteToggle').disabled = !p.available;
    $('#remotePrev').disabled = !p.available || p.index <= 0;
    $('#remoteNext').disabled = !p.available || !p.queue || p.index >= p.queue.length - 1;
    $('#remoteBack').disabled = !p.available;
    $('#remoteFwd').disabled = !p.available;
    $('#remoteFullscreen').disabled = !p.available;
    $('#remoteMute').disabled = !p.available;
    const errorBox = $('#remoteError');
    if (!p.available && p.error) {
      errorBox.textContent = p.error;
      errorBox.classList.remove('hidden');
    } else {
      errorBox.classList.add('hidden');
    }
    renderQueue();
    updateProgressUI();
  }

  function renderQueue() {
    const p = S.player;
    const box = $('#remoteQueue');
    if (!p || !p.queue || p.queue.length <= 1) {
      const sig = 'empty';
      if (box.dataset.sig !== sig) { box.innerHTML = ''; box.dataset.sig = sig; }
      return;
    }
    const sig = `${p.index}:${p.queue.map((q) => q.id || q.title).join('|')}`;
    if (box.dataset.sig === sig) return;
    box.dataset.sig = sig;
    const start = Math.max(0, p.index - 2);
    const end = Math.min(p.queue.length, start + 14);
    let html = '<p class="queue-title">播放队列</p>';
    for (let i = start; i < end; i++) {
      const q = p.queue[i];
      html += `<button class="queue-item${i === p.index ? ' current' : ''}" data-index="${i}" ${q.id ? '' : 'disabled'}>
        <span class="q-index">${i + 1}</span>
        <span class="q-title">${esc(q.title || '未命名')}</span>
        <span class="q-dur">${q.duration ? esc(fmtDur(q.duration)) : ''}</span>
      </button>`;
    }
    box.innerHTML = html;
    $$('.queue-item', box).forEach((btn) => {
      btn.addEventListener('click', async () => {
        const index = Number(btn.dataset.index);
        const entry = S.player?.queue?.[index];
        if (!entry || !entry.id) return;
        const queue = S.player.queue.map((q) => q.id).filter(Boolean);
        try {
          const res = await api('/api/play', {
            method: 'POST',
            body: JSON.stringify({ id: entry.id, queue }),
          });
          if (res?.state) setPlayer(res.state);
        } catch (err) {
          toast(err.message || '切换视频失败', 'error');
        }
      });
    });
  }

  function updateProgressUI() {
    const p = S.player;
    if (!p) return;
    const pos = currentPosition();
    const dur = S.duration || 0;
    const fraction = dur > 0 ? Math.min(1, pos / dur) : 0;
    const percent = (fraction * 100).toFixed(2);
    $('#nowFill').style.width = `${percent}%`;
    $('#nowKnob').style.left = `${percent}%`;
    $('#nowTime').textContent = `${fmtDurShort(pos)} / ${fmtDurShort(dur)}`;
    $('#remotePos').textContent = fmtDurShort(pos);
    $('#remoteDur').textContent = fmtDurShort(dur);
    const range = $('#remoteRange');
    if (!S.dragging) {
      range.value = String(Math.round(fraction * 1000));
      range.style.setProperty('--fill', `${percent}%`);
    }
    range.disabled = !p.available || dur <= 0;
  }

  /* ------------------------------------------------------------------ */
  /* wiring                                                              */
  /* ------------------------------------------------------------------ */

  /* ------------------------------------------------------------------ */
  /* folder management                                                   */
  /* ------------------------------------------------------------------ */

  function openFolders() {
    openModal('folders');
    $('#folderError').classList.add('hidden');
    $('#dirBrowser').classList.add('hidden');
    $('#folderPathInput').value = '';
    refreshFolders();
  }

  async function refreshFolders() {
    try {
      const data = await api('/api/library/dirs');
      S.dirs = data;
      renderFolderList();
    } catch (err) {
      showFolderError(err.message || '读取文件夹配置失败');
    }
  }

  function renderFolderList() {
    const box = $('#folderList');
    if (!S.dirs) {
      box.innerHTML = '<div class="folder-empty">正在读取…</div>';
      return;
    }
    $('#folderConfigPath').textContent = S.dirs.config_path || '—';
    const dirs = S.dirs.dirs || [];
    if (!dirs.length) {
      box.innerHTML = '<div class="folder-empty">还没有文件夹。添加一个文件夹后，里面的视频会自动出现。</div>';
      return;
    }
    box.innerHTML = dirs.map((dir) => `
      <div class="folder-item${dir.exists ? '' : ' missing'}">
        <span class="folder-icon"><svg><use href="#i-folder"/></svg></span>
        <span class="folder-info">
          <span class="folder-name" title="${esc(dir.path)}">${esc(dir.path)}</span>
          <span class="folder-meta">${dir.exists ? esc(`${dir.video_count} 个视频`) : '文件夹不存在或未挂载'}</span>
        </span>
        <button class="icon-btn folder-remove" data-path="${esc(dir.path)}" title="移除文件夹" aria-label="移除文件夹">
          <svg><use href="#i-trash"/></svg>
        </button>
      </div>`).join('');
    $$('.folder-remove', box).forEach((btn) => {
      btn.addEventListener('click', () => removeFolder(btn.dataset.path));
    });
  }

  function showFolderError(message) {
    const box = $('#folderError');
    box.textContent = message || '';
    box.classList.toggle('hidden', !message);
  }

  function pathIsCovered(path, roots) {
    if (!path) return false;
    return roots.some((root) => {
      if (path === root) return true;
      const prefix = root.endsWith('/') ? root : root + '/';
      return path.startsWith(prefix);
    });
  }

  function refreshDirChooseState() {
    const roots = (S.browse && S.browse.roots) || [];
    const current = (S.browse && S.browse.current) || '';
    const covered = pathIsCovered(current, roots);
    $('#dirChoose').disabled = S.folderBusy || covered;
    $('#dirChoose').title = covered ? '当前文件夹已在视频库中（或被其父文件夹包含）' : '';
  }

  function setFolderBusy(busy) {
    S.folderBusy = busy;
    $('#addFolderBtn').disabled = busy;
    $('#browseFolderBtn').disabled = busy;
    $('#folderPathInput').disabled = busy;
    refreshDirChooseState();
  }

  async function addFolderPath(path) {
    if (S.folderBusy) return;
    path = (path || '').trim();
    if (!path) {
      showFolderError('请输入文件夹路径');
      return;
    }
    showFolderError('');
    setFolderBusy(true);
    try {
      const res = await api('/api/library/dirs', {
        method: 'POST',
        body: JSON.stringify({ path }),
      });
      applyDirChange(res);
      $('#folderPathInput').value = '';
      $('#dirBrowser').classList.add('hidden');
      toast(res.note || '文件夹已添加，正在扫描视频');
      if (res.warning) toast(res.warning, 'error');
    } catch (err) {
      showFolderError(err.message || '添加文件夹失败');
    } finally {
      setFolderBusy(false);
    }
  }

  async function removeFolder(path) {
    if (S.folderBusy) return;
    if (!confirm(`从视频库移除这个文件夹？\n\n${path}\n\n不会删除电脑上的视频文件。`)) return;
    showFolderError('');
    setFolderBusy(true);
    try {
      const res = await api(`/api/library/dirs?path=${encodeURIComponent(path)}`, { method: 'DELETE' });
      applyDirChange(res);
      toast('已移除文件夹');
      if (res.warning) toast(res.warning, 'error');
    } catch (err) {
      showFolderError(err.message || '移除文件夹失败');
    } finally {
      setFolderBusy(false);
    }
  }

  function applyDirChange(res) {
    if (res && res.dirs) {
      S.dirs = res;
      renderFolderList();
    }
    loadLibrary();
    setTimeout(async () => {
      await loadLibrary();
      if (S.meta && S.meta.scanning) scheduleScanPoll();
    }, 700);
  }

  async function openDirBrowser() {
    if (!S.dirs) await refreshFolders();
    showFolderError('');
    $('#dirBrowser').classList.remove('hidden');
    setTimeout(() => {
      const el = $('#dirBrowser');
      if (el) el.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
    }, 60);
    await browsePath((S.dirs && S.dirs.home) || '/');
  }

  async function browsePath(path) {
    const hidden = $('#dirShowHidden').checked;
    const list = $('#dirList');
    list.innerHTML = '<div class="dir-empty">正在读取…</div>';
    try {
      const url = `/api/fs/dirs?path=${encodeURIComponent(path)}${hidden ? '&hidden=true' : ''}`;
      const data = await api(url);
      S.browse = data;
      $('#dirCurrent').textContent = data.current;
      $('#dirCurrent').title = data.current;
      $('#dirUp').disabled = !data.parent;
      $('#dirTruncated').classList.toggle('hidden', !data.truncated);
      refreshDirChooseState();
      const roots = data.roots || [];
      const entries = data.entries || [];
      if (!entries.length) {
        list.innerHTML = '<div class="dir-empty">没有子文件夹</div>';
        return;
      }
      list.innerHTML = entries.map((entry) => {
        const isAdded = roots.includes(entry.path);
        return `<button class="dir-item" data-path="${esc(entry.path)}">
          <svg><use href="#i-folder"/></svg>
          <span class="dir-name">${esc(entry.name)}</span>
          ${isAdded ? '<span class="badge ok">已添加</span>' : ''}
          <svg class="chev"><use href="#i-chevron-right"/></svg>
        </button>`;
      }).join('');
      $$('.dir-item', list).forEach((btn) => {
        btn.addEventListener('click', () => browsePath(btn.dataset.path));
      });
    } catch (err) {
      list.innerHTML = `<div class="dir-empty">${esc(err.message || '无法读取文件夹')}</div>`;
    }
  }

  function bindEvents() {
    $('#searchInput').addEventListener('input', debounce((event) => {
      S.search = event.target.value;
      applyFilters();
    }, 120));
    $('#folderSelect').addEventListener('change', (event) => {
      S.folder = event.target.value;
      event.target.title = S.folder || '全部文件夹';
      applyFilters();
    });
    $('#sortSelect').addEventListener('change', (event) => {
      S.sort = event.target.value;
      applyFilters();
    });
    $('#scanBtn').addEventListener('click', triggerScan);
    $('#emptyScanBtn').addEventListener('click', triggerScan);
    $('#foldersBtn').addEventListener('click', openFolders);
    $('#emptyAddFolderBtn').addEventListener('click', openFolders);
    $('#addFolderBtn').addEventListener('click', () => addFolderPath($('#folderPathInput').value));
    $('#folderPathInput').addEventListener('keydown', (event) => {
      if (event.key === 'Enter') {
        event.preventDefault();
        addFolderPath(event.target.value);
      }
    });
    $('#browseFolderBtn').addEventListener('click', openDirBrowser);
    $('#dirUp').addEventListener('click', () => {
      if (S.browse && S.browse.parent) browsePath(S.browse.parent);
    });
    $('#dirChoose').addEventListener('click', () => {
      if (S.browse && S.browse.current) addFolderPath(S.browse.current);
    });
    $('#dirShowHidden').addEventListener('change', () => {
      if (S.browse && S.browse.current) browsePath(S.browse.current);
    });
    $('#loadMoreBtn').addEventListener('click', () => {
      S.limit += 120;
      renderCards();
    });
    $('#castHelpBtn').addEventListener('click', () => openModal('castHelp'));
    $('#copyUrlBtn').addEventListener('click', copyPhoneUrl);
    $('#playerBadge').addEventListener('click', async () => {
      if (S.player?.available) {
        if (confirm('重启 mpv 播放器？当前播放会停止。')) {
          toast('正在重启播放器…');
          await sendPlayer({ action: 'restart' });
        }
      } else {
        toast('正在尝试启动 mpv…');
        await sendPlayer({ action: 'restart' });
      }
    });

    $('#detailCast').addEventListener('click', () => { if (S.detail) playOnPC(S.detail); });
    $('#detailBrowser').addEventListener('click', () => { if (S.detail) playInBrowser(S.detail); });
    $('#detailCopy').addEventListener('click', async () => {
      if (!S.detail) return;
      const url = withToken(`${location.origin}${S.detail.stream_url}`);
      const ok = await copyText(url);
      toast(ok ? '链接已复制' : '复制失败，请手动复制', ok ? '' : 'error');
    });

    $('#nowOpen').addEventListener('click', openRemote);
    $('#barExpand').addEventListener('click', openRemote);
    $('#barToggle').addEventListener('click', togglePlay);
    $('#nowProgress').addEventListener('click', (event) => {
      if (!S.duration) return;
      const rect = event.currentTarget.getBoundingClientRect();
      const ratio = Math.min(1, Math.max(0, (event.clientX - rect.left) / rect.width));
      seekTo(ratio * S.duration);
    });

    $('#remoteCollapse').addEventListener('click', closeRemote);
    $('#remoteToggle').addEventListener('click', togglePlay);
    $('#remoteStop').addEventListener('click', () => {
      sendPlayer({ action: 'stop' });
      closeRemote();
    });
    $('#remotePrev').addEventListener('click', () => sendPlayer({ action: 'previous' }));
    $('#remoteNext').addEventListener('click', () => sendPlayer({ action: 'next' }));
    $('#remoteBack').addEventListener('click', () => sendPlayer({ action: 'seek_by', delta: -10 }));
    $('#remoteFwd').addEventListener('click', () => sendPlayer({ action: 'seek_by', delta: 10 }));
    $('#remoteFullscreen').addEventListener('click', () => sendPlayer({ action: 'fullscreen' }));
    $('#remoteMute').addEventListener('click', () => sendPlayer({ action: 'toggle_mute' }));
    $('#remoteRange').addEventListener('pointerdown', () => { S.dragging = true; });
    $('#remoteRange').addEventListener('input', (event) => {
      S.dragging = true;
      const ratio = Number(event.target.value) / 1000;
      const pos = ratio * S.duration;
      $('#remotePos').textContent = fmtDurShort(pos);
      event.target.style.setProperty('--fill', `${(ratio * 100).toFixed(2)}%`);
    });
    $('#remoteRange').addEventListener('change', (event) => {
      const ratio = Number(event.target.value) / 1000;
      S.dragging = false;
      seekTo(ratio * S.duration);
    });
    $('#remoteRange').addEventListener('pointerup', () => { S.dragging = false; });
    $('#remoteVolume').addEventListener('input', (event) => {
      const value = Number(event.target.value);
      event.target.style.setProperty('--fill', `${value}%`);
    });
    $('#remoteVolume').addEventListener('change', (event) => {
      sendPlayer({ action: 'volume', volume: Number(event.target.value) });
    });
    $('#remoteSpeed').addEventListener('change', (event) => {
      sendPlayer({ action: 'speed', speed: Number(event.target.value) });
    });

    $('#videoCastBtn').addEventListener('click', () => {
      if (S.localItem) {
        closeModal('localPlayer');
        playOnPC(S.localItem);
      }
    });
    $('#videoEl').addEventListener('error', () => {
      $('#videoTip').classList.remove('hidden');
    });

    $$('[data-close]').forEach((el) => {
      el.addEventListener('click', () => closeModal(el.dataset.close));
    });
    $$('.modal').forEach((modal) => {
      modal.addEventListener('click', (event) => {
        if (event.target === modal && modal.id !== 'localPlayer') closeModal(modal.id);
      });
    });
    $('#remote').addEventListener('click', (event) => {
      if (event.target === $('#remote')) closeRemote();
    });

    document.addEventListener('keydown', (event) => {
      const tag = (event.target.tagName || '').toLowerCase();
      if (tag === 'input' || tag === 'textarea' || tag === 'select') return;
      if (event.key === 'Escape') {
        if (!$('#remote').classList.contains('hidden')) closeRemote();
        else closeAllModals();
        return;
      }
      if (!S.player) return;
      if (event.code === 'Space') {
        event.preventDefault();
        togglePlay();
      } else if (event.key === 'ArrowLeft') {
        sendPlayer({ action: 'seek_by', delta: event.shiftKey ? -30 : -5 });
      } else if (event.key === 'ArrowRight') {
        sendPlayer({ action: 'seek_by', delta: event.shiftKey ? 30 : 5 });
      } else if (event.key.toLowerCase() === 'f') {
        sendPlayer({ action: 'fullscreen' });
      } else if (event.key.toLowerCase() === 'm') {
        sendPlayer({ action: 'toggle_mute' });
      }
    });

    document.addEventListener('visibilitychange', () => {
      if (!document.hidden && !S.wsOnline) connectWS();
    });
  }

  async function triggerScan() {
    try {
      await api('/api/scan', { method: 'POST', body: '{}' });
      toast('已开始重新扫描');
      S.meta = S.meta || {};
      S.meta.scanning = true;
      updateScanState();
      scheduleScanPoll();
    } catch (err) {
      toast(err.message || '扫描失败', 'error');
    }
  }

  async function copyPhoneUrl() {
    if (!S.meta) return;
    let url = (S.meta.base_url || location.origin) + '/';
    if (S.token) url += '?token=' + encodeURIComponent(S.token);
    const ok = await copyText(url);
    toast(ok ? '手机访问地址已复制，在同一 Wi-Fi 下打开' : '复制失败', ok ? '' : 'error');
  }

  function debounce(fn, delay) {
    let timer;
    return (...args) => {
      clearTimeout(timer);
      timer = setTimeout(() => fn(...args), delay);
    };
  }

  function syncViewportInset() {
    const vv = window.visualViewport;
    if (!vv) return;
    const inset = Math.max(0, window.innerHeight - vv.height - vv.offsetTop);
    document.documentElement.style.setProperty('--vv-inset-bottom', `${Math.round(inset)}px`);
  }

  function tick() {
    if (S.player) updateProgressUI();
    requestAnimationFrame(tick);
  }

  async function init() {
    bindEvents();
    setConn(false);
    syncViewportInset();
    if (window.visualViewport) {
      window.visualViewport.addEventListener('resize', syncViewportInset);
      window.visualViewport.addEventListener('scroll', syncViewportInset);
    }
    window.addEventListener('orientationchange', () => setTimeout(syncViewportInset, 250));
    connectWS();
    await loadLibrary();
    requestAnimationFrame(tick);
    setInterval(() => {
      if (!S.wsOnline) startPolling();
    }, 5000);
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init);
  } else {
    init();
  }
})();
