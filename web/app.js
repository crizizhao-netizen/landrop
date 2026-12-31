/* ==========================================================================
   LanDrop 桌面工作台前端逻辑（零依赖原生 JS）
   - 会话模型：'all' = 局域网群聊（广播 + 全部文件）；peerId = 与某台设备的私聊
   - 数据来源：REST 拉取初始快照 + SSE 实时增量；断线自动重连并全量刷新
   - 安全：paired 模式下 PIN 保存在 localStorage，所有请求带 X-Landrop-Token
   ========================================================================== */
(function () {
  'use strict';

  var LS_TOKEN = 'landrop_token_v1';
  var LS_TARGETS = 'landrop_file_targets_v1';
  var MSG_GROUP = 'all';
  var MAX_MESSAGE_WARN = 5000;
  var MSG_PREVIEW_CHARS = 900; // 超长消息（如大段剪贴板文本）在气泡中只预览前 N 个字符，避免整页重绘卡死
  var TIME_SEP_GAP = 300; // 秒：相邻消息间隔超过 5 分钟插入时间分隔条
  // 内联预览白名单：与服务端 `/raw` 路由保持一致，仅常见位图可直接在聊天里显示
  var PREVIEW_IMAGE_MIMES = ['image/png', 'image/jpeg', 'image/gif', 'image/webp', 'image/bmp', 'image/x-icon'];
  var PREVIEW_IMAGE_EXTS = ['png', 'jpg', 'jpeg', 'gif', 'webp', 'bmp', 'ico'];

  var state = {
    health: null,
    token: '',
    peers: new Map(),
    messages: new Map(),
    files: new Map(),
    fileTargets: {}, // fileId -> peerId（本机定向发送记录，页面刷新后仍能归入对应会话）
    active: MSG_GROUP,
    unread: Object.create(null),
    uploads: new Map(), // 本机浏览器上传（界面 → 本机服务）进度
    transfers: new Map(), // 服务器跟踪的文件传输（发送 / 接收）进度
    sending: false,
    started: false,
    sseState: 'connecting',
    exited: false,
    viewerFileId: '',
    settings: null
  };

  // ===== 纯享版状态（由 /api/health 的 edition 决定，简洁版保持 false 完全不受影响） =====
  var IS_PRO = false;
  var proInfo = null;
  var lockMode = '';
  var pairing = { code: '', remaining: 0, timer: null };

  var dom = {};
  var es = null;
  var reconnectTimer = null;
  var sseOpenedOnce = false;
  var uploadSeq = 0;
  var uploadQueue = [];
  var activeUploadCount = 0;
  // 同时上传的文件数上限：一次拖入很多文件时排队上传，避免内存、连接与磁盘 IO 被瞬间占满
  var MAX_CONCURRENT_UPLOADS = 2;
  var dragDepth = 0;
  var transferRenderQueued = false;
  var liveRenderQueued = false;

  var AVATAR_GRADIENTS = [
    ['#6b8cff', '#3d6bf5'],
    ['#5ec6a8', '#1e9e7a'],
    ['#f6a35c', '#e2792b'],
    ['#b18cff', '#7c55f0'],
    ['#f57ea8', '#d94c86'],
    ['#4fc3e8', '#1f93c9'],
    ['#f2b84b', '#d9921a'],
    ['#7f93ad', '#5a6d88']
  ];
  var GROUP_GRADIENT = 'linear-gradient(135deg, #4f8dff, #2f6bff)';

  /* ============================== 基础工具 ============================== */

  function $(id) { return document.getElementById(id); }

  function esc(value) {
    return String(value === null || value === undefined ? '' : value).replace(/[&<>"']/g, function (c) {
      return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c];
    });
  }

  function pad2(n) { return n < 10 ? '0' + n : '' + n; }

  function hashStr(s) {
    var h = 2166136261 >>> 0;
    s = String(s || '');
    for (var i = 0; i < s.length; i++) {
      h ^= s.charCodeAt(i);
      h = Math.imul(h, 16777619) >>> 0;
    }
    return h >>> 0;
  }

  function avatarBg(id) {
    var g = AVATAR_GRADIENTS[hashStr(id) % AVATAR_GRADIENTS.length];
    return 'linear-gradient(135deg, ' + g[0] + ', ' + g[1] + ')';
  }

  function initialOf(name) {
    var s = String(name || '').trim();
    if (!s) return '?';
    var first = Array.from(s)[0];
    return first.toUpperCase();
  }

  function toMs(ts) {
    var n = Number(ts) || 0;
    return n > 1e12 ? n : n * 1000;
  }

  function fmtClock(ts) {
    var d = new Date(toMs(ts));
    return pad2(d.getHours()) + ':' + pad2(d.getMinutes());
  }

  function dayStart(d) {
    return new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
  }

  function fmtSeparator(ts) {
    var d = new Date(toMs(ts));
    var now = new Date();
    var diffDays = Math.round((dayStart(now) - dayStart(d)) / 86400000);
    var hm = fmtClock(ts);
    if (diffDays === 0) return '今天 ' + hm;
    if (diffDays === 1) return '昨天 ' + hm;
    if (d.getFullYear() === now.getFullYear()) return (d.getMonth() + 1) + '月' + d.getDate() + '日 ' + hm;
    return d.getFullYear() + '年' + (d.getMonth() + 1) + '月' + d.getDate() + '日 ' + hm;
  }

  function fmtListTime(ts) {
    var d = new Date(toMs(ts));
    var now = new Date();
    var diffDays = Math.round((dayStart(now) - dayStart(d)) / 86400000);
    if (diffDays === 0) return fmtClock(ts);
    if (diffDays === 1) return '昨天';
    if (d.getFullYear() === now.getFullYear()) return (d.getMonth() + 1) + '/' + d.getDate();
    return String(d.getFullYear()).slice(2) + '/' + (d.getMonth() + 1) + '/' + d.getDate();
  }

  function fmtSize(bytes) {
    var n = Number(bytes) || 0;
    if (n < 1024) return n + ' B';
    var units = ['KB', 'MB', 'GB', 'TB'];
    var v = n / 1024;
    var i = 0;
    while (v >= 1024 && i < units.length - 1) { v /= 1024; i++; }
    var text = v >= 100 ? v.toFixed(0) : v >= 10 ? v.toFixed(1) : v.toFixed(2);
    return text + ' ' + units[i];
  }

  function oneLine(text, max) {
    var s = String(text || '').replace(/\s+/g, ' ').trim();
    var limit = max || 42;
    var chars = Array.from(s);
    if (chars.length > limit) return chars.slice(0, limit).join('') + '…';
    return s;
  }

  function fileCategory(name) {    var parts = String(name || '').split('.');
    var ext = parts.length > 1 ? parts.pop().toLowerCase() : '';
    var groups = {
      pdf: ['pdf'],
      img: ['png', 'jpg', 'jpeg', 'gif', 'webp', 'bmp', 'svg', 'ico', 'heic', 'tif', 'tiff', 'psd'],
      zip: ['zip', 'rar', '7z', 'tar', 'gz', 'bz2', 'xz', 'iso'],
      sheet: ['xls', 'xlsx', 'csv', 'et', 'ods'],
      doc: ['doc', 'docx', 'rtf', 'odt', 'wps', 'txt', 'md', 'ppt', 'pptx', 'key', 'dps', 'odp'],
      vid: ['mp4', 'mkv', 'avi', 'mov', 'wmv', 'flv', 'webm', 'm4v', 'ts'],
      audio: ['mp3', 'wav', 'flac', 'aac', 'ogg', 'm4a', 'wma'],
      exe: ['exe', 'msi', 'bat', 'cmd', 'apk', 'dmg', 'sh', 'ps1', 'jar']
    };
    var found = '';
    Object.keys(groups).forEach(function (key) {
      if (!found && groups[key].indexOf(ext) >= 0) found = key;
    });
    var label = ext ? ext.toUpperCase().slice(0, 4) : 'FILE';
    return { cls: found || 'gen', label: label };
  }

  function fileExt(name) {
    var parts = String(name || '').split('.');
    return parts.length > 1 ? parts.pop().toLowerCase() : '';
  }

  // 是否为可直接内联预览的位图（SVG 等含脚本风险的类型仍按普通文件处理）
  function isImageFile(f) {
    if (!f) return false;
    var mime = String(f.mime || '').toLowerCase();
    if (mime && mime.indexOf(';') >= 0) mime = mime.split(';')[0].trim();
    if (PREVIEW_IMAGE_MIMES.indexOf(mime) >= 0) return true;
    return PREVIEW_IMAGE_EXTS.indexOf(fileExt(f.name)) >= 0;
  }

  /* ============================== 轻提示 / 复制 ============================== */

  function showToast(text, type, duration) {
    if (!dom.toastContainer) return;
    var el = document.createElement('div');
    el.className = 'toast' + (type ? ' ' + type : '');
    el.textContent = text;
    dom.toastContainer.appendChild(el);
    while (dom.toastContainer.children.length > 4) {
      dom.toastContainer.removeChild(dom.toastContainer.firstChild);
    }
    window.setTimeout(function () {
      el.classList.add('out');
      window.setTimeout(function () { if (el.parentNode) el.parentNode.removeChild(el); }, 260);
    }, duration || 2600);
  }

  function copyText(text) {
    return new Promise(function (resolve) {
      if (navigator.clipboard && window.isSecureContext) {
        navigator.clipboard.writeText(text).then(function () { resolve(true); }, function () {
          resolve(legacyCopy(text));
        });
        return;
      }
      resolve(legacyCopy(text));
    });
  }

  function legacyCopy(text) {
    try {
      var ta = document.createElement('textarea');
      ta.value = text;
      ta.setAttribute('readonly', 'readonly');
      ta.style.position = 'fixed';
      ta.style.top = '-1000px';
      ta.style.opacity = '0';
      document.body.appendChild(ta);
      ta.focus();
      ta.select();
      var ok = document.execCommand('copy');
      document.body.removeChild(ta);
      return !!ok;
    } catch (e) {
      return false;
    }
  }

  /* ============================== 存储（token / 发送记录） ============================== */

  function loadLocalState() {
    try { state.token = localStorage.getItem(LS_TOKEN) || ''; } catch (e) { state.token = ''; }
    try {
      var raw = localStorage.getItem(LS_TARGETS);
      if (raw) {
        var obj = JSON.parse(raw);
        if (obj && typeof obj === 'object') state.fileTargets = obj;
      }
    } catch (e) { state.fileTargets = {}; }
  }

  function saveToken(token) {
    state.token = token || '';
    try {
      if (state.token) localStorage.setItem(LS_TOKEN, state.token);
      else localStorage.removeItem(LS_TOKEN);
    } catch (e) { /* 隐私模式下忽略 */ }
  }

  function saveTargets() {
    try {
      var keys = Object.keys(state.fileTargets);
      if (keys.length > 400) {
        keys.slice(0, keys.length - 400).forEach(function (k) { delete state.fileTargets[k]; });
      }
      localStorage.setItem(LS_TARGETS, JSON.stringify(state.fileTargets));
    } catch (e) { /* 忽略 */ }
  }

  /* ============================== API 封装 ============================== */

  function api(path, options) {
    options = options || {};
    var headers = {};
    var key;
    if (options.headers) {
      for (key in options.headers) {
        if (Object.prototype.hasOwnProperty.call(options.headers, key)) headers[key] = options.headers[key];
      }
    }
    if (!IS_PRO && state.token) headers['X-Landrop-Token'] = state.token;
    var init = { method: options.method || 'GET', headers: headers };
    if (options.body !== undefined) init.body = options.body;
    // 给普通接口加 20 秒超时，避免服务异常时按钮/加载状态永远卡住
    var controller = window.AbortController ? new AbortController() : null;
    var timer = null;
    if (controller) {
      init.signal = controller.signal;
      timer = window.setTimeout(function () { try { controller.abort(); } catch (e) { /* 忽略 */ } }, 20000);
    }
    function clearTimer() { if (timer) { window.clearTimeout(timer); timer = null; } }
    return fetch(path, init).then(function (res) {
      clearTimer();
      if (res.status === 401) {
        var err;
        if (IS_PRO) {
          handleLocked();
          err = new Error('已锁定，请重新输入主密码解锁');
        } else {
          showAuthModal();
          err = new Error('需要配对 PIN');
        }
        err.unauthorized = true;
        throw err;
      }
      return res.text().then(function (text) {
        var data = null;
        try { data = text ? JSON.parse(text) : null; } catch (e) { data = null; }
        if (!res.ok) {
          var msg = (data && data.error) ? data.error : ('请求失败（HTTP ' + res.status + '）');
          throw new Error(msg);
        }
        return data;
      });
    }, function () {
      clearTimer();
      var err = new Error(controller && controller.signal.aborted
        ? '请求超时，请稍后重试'
        : '无法连接本机 LanDrop 服务，请确认程序仍在运行');
      err.network = true;
      throw err;
    });
  }

  function handleErr(err) {
    if (!err || err.unauthorized) return;
    showToast(err.message || '操作失败', 'error');
  }

  /* ============================== 数据加载 ============================== */

  function loadPeers() {
    return api('/api/peers').then(function (list) {
      var next = new Map();
      (Array.isArray(list) ? list : []).forEach(function (p) {
        if (p && p.device_id) next.set(p.device_id, p);
      });
      state.peers = next;
      if (state.active !== MSG_GROUP && !state.peers.has(state.active)) state.active = MSG_GROUP;
      updateHeader();
      renderConvList();
    });
  }

  function loadMessages() {
    return api('/api/messages').then(function (list) {
      (Array.isArray(list) ? list : []).forEach(function (m) {
        if (m && m.id) state.messages.set(m.id, m);
      });
    });
  }

  function loadFiles() {
    return api('/api/files').then(function (list) {
      (Array.isArray(list) ? list : []).forEach(function (f) {
        if (f && f.id) state.files.set(f.id, f);
      });
    });
  }

  function loadTransfers() {
    return api('/api/transfers').then(function (list) {
      var next = new Map();
      (Array.isArray(list) ? list : []).forEach(function (t) {
        // 快照只恢复进行中的传输；已结束的由 SSE 事件短暂展示，避免刷新后残留
        if (t && t.id && t.status === 'transferring') next.set(t.id, t);
      });
      state.transfers = next;
      scheduleTransferRender();
    }).catch(function (err) {
      if (err && err.unauthorized) throw err;
      // 传输列表读取失败不影响聊天主流程
    });
  }

  function refreshAll() {
    return Promise.all([loadPeers(), loadMessages(), loadFiles(), loadTransfers()]).then(function () {
      renderAll(true);
    });
  }

  function renderAll(forceBottom) {
    updateHeader();
    renderConvList();
    renderFeed(!!forceBottom);
    renderTransferPanel();
  }

  /* ============================== 会话与消息归属 ============================== */

  function myId() { return (state.health && state.health.device_id) || ''; }

  function msgInConv(convId, m) {
    // 群聊：to_id 为空或 all；私聊：严格按 to_id 判定，群消息不再混入私聊记录
    if (convId === MSG_GROUP) return !m.to_id || m.to_id === MSG_GROUP;
    if (m.from_id === myId()) return m.to_id === convId;
    return m.from_id === convId && m.to_id === myId();
  }

  function fileInConv(convId, f) {
    // 归属依据：服务端 FileMeta.to_id（空 = 群聊广播；非空 = 定向私聊接收方 device_id）
    // 兼容兜底：旧记录 / 旧服务端没有 to_id 时，退回 localStorage 中的 fileTargets 映射
    var me = myId();
    var to = (f.to_id && f.to_id !== MSG_GROUP) ? f.to_id : '';
    var legacy = state.fileTargets[f.id];
    var privateTo = to || ((legacy && legacy !== MSG_GROUP) ? legacy : '');
    if (convId === MSG_GROUP) return !privateTo; // 私聊文件不进入群聊记录
    if (f.from_id === me) return privateTo === convId; // 我发出的定向文件
    // 对方发来的文件：私聊文件只归属于 from_id 对应的私聊会话
    return f.from_id === convId && !!privateTo;
  }

  function isGroupConv(id) { return id === MSG_GROUP; }

  function onlinePeers() {
    var out = [];
    state.peers.forEach(function (p) { if (p.online) out.push(p); });
    return out;
  }

  function sortedPeers() {
    var list = Array.from(state.peers.values());
    list.sort(function (a, b) {
      if (!!a.online !== !!b.online) return a.online ? -1 : 1;
      try {
        return String(a.name || '').localeCompare(String(b.name || ''), 'zh-Hans-CN');
      } catch (e) {
        return String(a.name || '') < String(b.name || '') ? -1 : 1;
      }
    });
    return list;
  }

  function selectConv(id) {
    if (id !== MSG_GROUP && !state.peers.has(id)) id = MSG_GROUP;
    state.active = id;
    state.unread[id] = 0;
    updateHeader();
    renderConvList();
    renderFeed(true);
    renderTransferPanel();
    if (dom.messageInput) dom.messageInput.focus();
  }

  function convTitle(id) {
    if (isGroupConv(id)) return '局域网群聊';
    var p = state.peers.get(id);
    return p ? (p.name || '未命名设备') : '未知设备';
  }

  /* ============================== 渲染：顶部 / 侧栏 ============================== */

  function updateHeader() {
    if (!state.health) return;
    var active = state.active;
    if (isGroupConv(active)) {
      var peers = Array.from(state.peers.values());
      var online = peers.filter(function (p) { return p.online; }).length;
      var discoveryOn = !!(state.health && state.health.discovery);
      dom.chatTitle.textContent = '局域网群聊';
      dom.chatSubtitle.textContent = peers.length
        ? (IS_PRO
            ? (online + ' 台可信设备在线 · 共 ' + peers.length + ' 台已配对 · 端到端加密传输')
            : (online + ' 台设备在线 · 共 ' + peers.length + ' 台已连接 · 发送给全部已连接设备'))
        : (IS_PRO
            ? '还没有配对的可信设备 · 点击右上角 + 生成或输入配对码完成配对'
            : (discoveryOn
                ? '等待发现局域网设备…（可点右上角 + 手动添加）'
                : '隐私模式：不广播、不自动发现；点右上角 + 手动添加对方 IP 与端口'));
      dom.chatAvatar.textContent = '群';
      dom.chatAvatar.style.background = GROUP_GRADIENT;
      dom.messageInput.placeholder = IS_PRO ? '发消息到 可信设备群聊…' : '发消息到 局域网群聊…';
      dom.dropHint.textContent = '将发送到：局域网群聊';
    } else {
      var p = state.peers.get(active);
      if (!p) { state.active = MSG_GROUP; updateHeader(); return; }
      dom.chatTitle.textContent = p.name || '未命名设备';
      dom.chatSubtitle.textContent = (p.online ? '在线' : '离线') + ' · ' + p.ip + ':' + p.http_port
        + (IS_PRO ? ' · 端到端加密' : (p.manual ? ' · 手动添加' : ''));
      dom.chatAvatar.textContent = initialOf(p.name);
      dom.chatAvatar.style.background = avatarBg(p.device_id);
      dom.messageInput.placeholder = '发消息给 ' + (p.name || '对方') + '…';
      dom.dropHint.textContent = '将发送到：' + (p.name || '对方');
    }
  }

  function lastItemOfConv(convId) {
    var best = null;
    var me = myId();
    state.messages.forEach(function (m) {
      if (!msgInConv(convId, m)) return;
      if (!best || toMs(m.ts) >= best.ts) {
        var text = (m.kind === 'clipboard' ? '[剪贴板] ' : '');
        var body = oneLine(m.content);
        if (isGroupConv(convId) && m.from_id !== me) {
          text += (m.from_name || '对方') + ': ' + body;
        } else if (m.from_id === me) {
          text += '我: ' + body;
        } else {
          text += body;
        }
        best = { ts: toMs(m.ts), text: text, rawTs: m.ts };
      }
    });
    state.files.forEach(function (f) {
      if (!fileInConv(convId, f)) return;
      if (!best || toMs(f.ts) >= best.ts) {
        var kindLabel = isImageFile(f) ? '[图片] ' : '[文件] ';
        var text = kindLabel + f.name;
        if (f.from_id === me) text = '我: ' + text;
        else if (f.from_name) text = f.from_name + ': ' + text;
        best = { ts: toMs(f.ts), text: text, rawTs: f.ts };
      }
    });
    return best;
  }

  function renderConvList() {
    if (!state.health || !dom.convList) return;
    var peers = sortedPeers();
    var online = peers.filter(function (p) { return p.online; }).length;
    dom.peerCountBadge.textContent = online + '/' + peers.length;

    var html = '';
    // 群聊
    var groupLast = lastItemOfConv(MSG_GROUP);
    var groupUnread = state.unread[MSG_GROUP] || 0;
    html += '<button type="button" class="conv-item' + (state.active === MSG_GROUP ? ' active' : '') + '" role="option" aria-selected="' + (state.active === MSG_GROUP) + '" data-conv="' + MSG_GROUP + '">'
      + '<span class="avatar" style="background:' + GROUP_GRADIENT + '"><span>群</span></span>'
      + '<span class="conv-meta">'
      + '<span class="conv-top"><span class="conv-name">局域网群聊</span>'
      + (groupUnread ? '<span class="unread">' + (groupUnread > 99 ? '99+' : groupUnread) + '</span>' : '')
      + '<span class="conv-time">' + (groupLast ? esc(fmtListTime(groupLast.rawTs)) : '') + '</span></span>'
      + '<span class="conv-sub">' + (groupLast ? esc(groupLast.text) : (online > 0 ? online + ' 台设备在线' : '发送消息或拖入文件，广播给所有在线设备')) + '</span>'
      + '</span></button>';

    // 私聊
    peers.forEach(function (p) {
      var id = p.device_id;
      var last = lastItemOfConv(id);
      var unread = state.unread[id] || 0;
      var sub = last ? last.text : (p.online ? '在线 · 点击开始私聊' : '离线 · 上次可见 ' + fmtListTime(p.last_seen));
      html += '<button type="button" class="conv-item' + (state.active === id ? ' active' : '') + '" role="option" aria-selected="' + (state.active === id) + '" data-conv="' + esc(id) + '">'
        + '<span class="avatar" style="background:' + avatarBg(id) + '"><span>' + esc(initialOf(p.name)) + '</span>'
        + '<i class="presence' + (p.online ? ' online' : '') + '"></i></span>'
        + '<span class="conv-meta">'
        + '<span class="conv-top"><span class="conv-name">' + esc(p.name || '未命名设备') + '</span>'
        + (unread ? '<span class="unread">' + (unread > 99 ? '99+' : unread) + '</span>' : '')
        + '<span class="conv-time">' + (last ? esc(fmtListTime(last.rawTs)) : '') + '</span></span>'
        + '<span class="conv-sub' + (p.online ? '' : ' offline') + '">' + esc(sub) + '</span>'
        + '</span></button>';
    });

    if (!peers.length) {
      var discoveryOn = !!(state.health && state.health.discovery);
      html += '<div class="conv-empty">还没有连接其它设备。<br>'
        + (IS_PRO
            ? '纯享版仅与已配对的可信设备通信。<br>点击右上角 <b>+</b> 生成配对码，<br>或输入对方配对码与地址完成配对。'
            : (discoveryOn
                ? '请确认对方已启动 LanDrop 且在同一局域网；<br>若广播被拦截，点右上角 <b>+</b> 手动添加 IP。'
                : '默认不广播、不自动发现（隐私模式）。<br>请把对方窗口左上角显示的 IP:端口，<br>点右上角 <b>+</b> 手动添加。'))
        + '</div>';
    }
    dom.convList.innerHTML = html;
  }

  /* ============================== 渲染：消息流 ============================== */

  function nearBottom() {
    if (!dom.feed) return true;
    return dom.feed.scrollHeight - dom.feed.scrollTop - dom.feed.clientHeight < 120;
  }

  function emptyFeedHtml() {
    var group = isGroupConv(state.active);
    return '<div class="feed-empty">'
      + '<div class="empty-ico"><svg viewBox="0 0 24 24" width="30" height="30" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">'
      + '<path d="M21 11.5a8.4 8.4 0 0 1-8.5 8.3 8.8 8.8 0 0 1-3.9-.9L3.5 20.5l1.6-4.8A8 8 0 0 1 4 11.5 8.4 8.4 0 0 1 12.5 3.2 8.4 8.4 0 0 1 21 11.5Z"></path>'
      + '</svg></div>'
      + '<strong>' + (group ? '还没有人发言' : '还没有私聊记录') + '</strong>'
      + '<span>' + (group ? '发一句文字打个招呼，或把图片/文件直接拖进窗口、粘贴截图' : '在下方输入消息，或拖入文件/图片、粘贴截图发给对方') + '</span>'
      + '</div>';
  }

  function avatarHtml(id, name) {
    return '<span class="avatar" style="background:' + avatarBg(id) + '">' + esc(initialOf(name)) + '</span>';
  }

  function collectFeedItems() {
    var active = state.active;
    var items = [];
    state.messages.forEach(function (m) {
      if (msgInConv(active, m)) items.push({ type: 'msg', ts: toMs(m.ts), id: m.id, data: m });
    });
    state.files.forEach(function (f) {
      if (fileInConv(active, f)) items.push({ type: 'file', ts: toMs(f.ts), id: f.id, data: f });
    });
    items.sort(function (a, b) {
      if (a.ts !== b.ts) return a.ts - b.ts;
      if (a.type !== b.type) return a.type === 'file' ? -1 : 1;
      return a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
    });
    return items;
  }

  function renderFeed(forceBottom) {
    if (!state.health || !dom.feed) return;
    var stick = forceBottom || nearBottom();
    var items = collectFeedItems();
    var html = '';
    var lastTs = 0;
    var me = myId();
    var active = state.active;

    if (!items.length) {
      html = emptyFeedHtml();
    }

    items.forEach(function (item) {
      if (lastTs === 0 || item.ts - lastTs > TIME_SEP_GAP * 1000) {
        html += '<div class="time-sep">' + esc(fmtSeparator(item.ts / 1000)) + '</div>';
        lastTs = item.ts;
      }
      if (item.type === 'msg') {
        html += renderMessageRow(item.data, me, active);
      } else {
        html += renderFileRow(item.data, me);
      }
    });

    dom.feed.innerHTML = html;
    if (stick) dom.feed.scrollTop = dom.feed.scrollHeight;
  }

  function renderMessageRow(m, me, active) {
    var mine = m.from_id === me;
    var showName = !mine && isGroupConv(active);
    var clip = m.kind === 'clipboard';
    var content = m.content || '';
    var isLong = content.length > MSG_PREVIEW_CHARS;
    var shown = isLong ? content.slice(0, MSG_PREVIEW_CHARS) + '…' : content;
    var more = isLong
      ? '<span class="msg-more">已折叠显示前 ' + MSG_PREVIEW_CHARS + ' 个字符（共 ' + content.length + ' 字符）· 点击气泡复制完整内容</span>'
      : '';
    return '<div class="msg-row ' + (mine ? 'me' : 'other') + '" data-msg-id="' + esc(m.id) + '">'
      + (mine ? '' : avatarHtml(m.from_id, m.from_name || '对方'))
      + '<div class="msg-body">'
      + (showName ? '<div class="msg-name">' + esc(m.from_name || '对方') + '</div>' : '')
      + '<div class="msg-bubble copyable' + (isLong ? ' is-long' : '') + '" data-copy-msg="' + esc(m.id) + '" title="' + (isLong ? '点击复制完整内容' : '点击复制文字') + '">' + esc(shown) + more + '</div>'
      + '<div class="msg-sub">' + (clip ? '<span class="msg-tag">剪贴板</span>' : '') + '<span>' + esc(fmtClock(m.ts)) + '</span>'
      + '<button type="button" class="msg-del" data-del-msg="' + esc(m.id) + '" title="'
      + (mine ? '撤回这条消息（同时尝试从对方记录中移除）' : '删除这条消息（仅本机）') + '">'
      + (mine ? '撤回' : '删除') + '</button>'
      + '</div>'
      + '</div></div>';
  }

  /// 把短时间内的多条实时事件合并到下一帧统一重绘，避免连续事件（如剪贴板同步、
  /// 批量到文件）触发整页 DOM 反复重建造成卡顿。
  function scheduleLiveRender() {
    if (liveRenderQueued) return;
    liveRenderQueued = true;
    var run = function () {
      liveRenderQueued = false;
      renderFeed(false);
      renderConvList();
    };
    if (window.requestAnimationFrame) window.requestAnimationFrame(run);
    else window.setTimeout(run, 16);
  }

  function renderFileRow(f, me) {
    if (isImageFile(f)) return renderImageRow(f, me);
    var mine = f.from_id === me;
    var cat = fileCategory(f.name);
    var meta = (mine ? '我' : (f.from_name || '对方')) + ' · ' + fmtSize(f.size);
    return '<div class="msg-row ' + (mine ? 'me' : 'other') + '" data-file-id="' + esc(f.id) + '">'
      + (mine ? '' : avatarHtml(f.from_id, f.from_name || '对方'))
      + '<div class="msg-body">'
      + '<div class="file-card">'
      + '<span class="file-ico ' + cat.cls + '">' + esc(cat.label) + '</span>'
      + '<span class="file-info">'
      + '<span class="file-name" title="' + esc(f.name) + '">' + esc(f.name) + '</span>'
      + '<span class="file-meta">' + esc(meta) + ' · ' + esc(fmtClock(f.ts)) + '</span>'
      + '</span>'
      + '<span class="file-actions">'
      + '<a class="file-btn" href="' + esc(fileDownloadUrl(f.id)) + '" download="' + esc(f.name) + '">下载</a>'
      + '<button type="button" class="file-btn danger" data-del-file="' + esc(f.id) + '">删除</button>'
      + '</span>'
      + '</div></div></div>';
  }

  function renderImageRow(f, me) {
    var mine = f.from_id === me;
    var meta = (mine ? '我' : (f.from_name || '对方')) + ' · ' + fmtSize(f.size) + ' · ' + fmtClock(f.ts);
    return '<div class="msg-row ' + (mine ? 'me' : 'other') + '" data-file-id="' + esc(f.id) + '">'
      + (mine ? '' : avatarHtml(f.from_id, f.from_name || '对方'))
      + '<div class="msg-body">'
      + '<div class="img-card">'
      + '<img class="img-thumb" src="' + esc(filePreviewUrl(f.id)) + '" alt="' + esc(f.name) + '" title="点击查看大图" loading="lazy" data-preview-file="' + esc(f.id) + '">'
      + '<div class="img-meta">'
      + '<span class="img-name" title="' + esc(f.name) + '">' + esc(f.name) + '</span>'
      + '<span class="img-actions">'
      + '<a class="file-btn" href="' + esc(fileDownloadUrl(f.id)) + '" download="' + esc(f.name) + '">下载</a>'
      + '<button type="button" class="file-btn danger" data-del-file="' + esc(f.id) + '">删除</button>'
      + '</span>'
      + '</div>'
      + '<div class="img-meta" style="padding-top:0">' + esc(meta) + '</div>'
      + '</div></div></div>';
  }

  function fileDownloadUrl(id) {
    var url = '/api/files/' + encodeURIComponent(id) + '/download';
    if (!IS_PRO && state.token) url += '?token=' + encodeURIComponent(state.token);
    return url;
  }

  function filePreviewUrl(id) {
    var url = '/api/files/' + encodeURIComponent(id) + '/raw';
    if (!IS_PRO && state.token) url += '?token=' + encodeURIComponent(state.token);
    return url;
  }

  /* ============================== 图片查看层 ============================== */

  function openViewer(f) {
    if (!f || !dom.imageViewer) return;
    state.viewerFileId = f.id;
    dom.viewerImg.src = filePreviewUrl(f.id);
    dom.viewerImg.alt = f.name || '图片';
    dom.viewerName.textContent = (f.name || '图片') + ' · ' + fmtSize(f.size);
    dom.viewerDownload.href = fileDownloadUrl(f.id);
    dom.viewerDownload.setAttribute('download', f.name || 'image');
    dom.imageViewer.classList.remove('hidden');
    if (dom.viewerCloseBtn) dom.viewerCloseBtn.focus();
  }

  function closeViewer() {
    if (!dom.imageViewer) return;
    dom.imageViewer.classList.add('hidden');
    dom.viewerImg.removeAttribute('src');
    state.viewerFileId = '';
  }

  /* ============================== 渲染：传输进度面板 ============================== */
  // 统一展示两类传输：
  // 1) 本机界面 → 本机服务 的上传（XHR progress，含上传速度）；
  // 2) 服务器跟踪的 本机 ↔ 对端 文件发送 / 接收（SSE transfer 事件，含实时速度与大小）。

  function fmtSpeed(bps) {
    var n = Number(bps) || 0;
    if (n <= 0) return '';
    if (n < 1024) return Math.round(n) + ' B/s';
    if (n < 1048576) return (n / 1024).toFixed(1) + ' KB/s';
    if (n < 1073741824) return (n / 1048576).toFixed(1) + ' MB/s';
    return (n / 1073741824).toFixed(2) + ' GB/s';
  }

  function scheduleTransferRender() {
    if (transferRenderQueued) return;
    transferRenderQueued = true;
    var run = function () {
      transferRenderQueued = false;
      renderTransferPanel();
    };
    if (window.requestAnimationFrame) window.requestAnimationFrame(run);
    else window.setTimeout(run, 16);
  }

  function collectTransferRows() {
    var rows = [];
    state.uploads.forEach(function (u) {
      var total = u.total || u.size || 0;
      var status = u.status === 'error' ? 'failed' : (u.status === 'done' ? 'done' : 'active');
      var target = u.target;
      var peerLabel;
      if (target && target !== MSG_GROUP) {
        var tp = state.peers.get(target);
        peerLabel = '发送给 ' + ((tp && tp.name) || '私聊');
      } else {
        peerLabel = '发送到群聊';
      }
      rows.push({
        name: u.name || '未命名文件',
        kind: 'upload',
        total: total,
        done: status === 'done' ? total : (u.loaded || 0),
        pct: status === 'done' ? 100 : (u.pct || 0),
        speed: Number(u.speed) || 0,
        status: status,
        peerLabel: peerLabel,
        note: u.note || ''
      });
    });
    state.transfers.forEach(function (t) {
      var total = Number(t.total) || 0;
      var done = Number(t.done) || 0;
      if (total > 0 && done > total) done = total;
      var status = t.status === 'failed' ? 'failed' : (t.status === 'done' ? 'done' : 'active');
      var pct = status === 'done' ? 100 : (total > 0 ? Math.floor(done / total * 100) : 0);
      var receive = t.direction === 'receive';
      rows.push({
        name: t.name || '文件',
        kind: receive ? 'receive' : 'send',
        total: total,
        done: done,
        pct: pct,
        speed: Number(t.speed) || 0,
        status: status,
        peerLabel: receive
          ? ('来自 ' + (t.peer_name || '对方'))
          : (t.peer_name ? ('发送给 ' + t.peer_name) : '局域网群聊'),
        note: t.error || ''
      });
    });
    // 进行中的排在前面，已结束的排在后面（同状态保持插入顺序）
    rows.sort(function (a, b) {
      return (a.status === 'active' ? 0 : 1) - (b.status === 'active' ? 0 : 1);
    });
    return rows;
  }

  function renderTransferPanel() {
    if (!dom.transferPanel) return;
    var rows = collectTransferRows();
    if (!rows.length) {
      if (!dom.transferPanel.classList.contains('hidden')) dom.transferPanel.classList.add('hidden');
      if (dom.transferPanel.innerHTML) dom.transferPanel.innerHTML = '';
      return;
    }
    var html = '';
    rows.forEach(function (r) {
      var failed = r.status === 'failed';
      var done = r.status === 'done';
      var pct = failed ? 100 : Math.max(0, Math.min(100, done ? 100 : (r.pct || 0)));
      var badge = r.kind === 'receive' ? '接收' : '发送';
      var badgeCls = r.kind === 'receive' ? 'transfer-badge receive' : 'transfer-badge';
      var cat = fileCategory(r.name);
      var pctText = failed ? '失败' : done ? '完成' : (pct + '%');
      var detail;
      if (failed) {
        detail = '传送失败' + (r.note ? '：' + r.note : '');
      } else if (done) {
        detail = '已完成 · ' + fmtSize(r.total) + (r.speed > 0 ? ' · 平均 ' + fmtSpeed(r.speed) : '');
      } else {
        detail = '传送中 · ' + fmtSize(r.done) + ' / ' + fmtSize(r.total)
          + (r.speed > 0 ? ' · ' + fmtSpeed(r.speed) : '');
      }
      html += '<div class="transfer-item' + (failed ? ' error' : '') + (done ? ' done' : '') + '">'
        + '<div class="transfer-top">'
        + '<span class="file-ico ' + cat.cls + ' transfer-ico" aria-hidden="true">' + esc(cat.label) + '</span>'
        + '<span class="' + badgeCls + '">' + badge + '</span>'
        + '<span class="transfer-name" title="' + esc(r.name) + '">' + esc(r.name) + '</span>'
        + '<span class="transfer-pct">' + esc(pctText) + '</span>'
        + '</div>'
        + '<div class="transfer-bar"><i style="width:' + pct + '%"></i></div>'
        + '<div class="transfer-note">'
        + '<span class="transfer-detail" title="' + esc(detail) + '">' + esc(detail) + '</span>'
        + '<span class="transfer-peer" title="' + esc(r.peerLabel) + '">' + esc(r.peerLabel) + '</span>'
        + '</div>'
        + '</div>';
    });
    dom.transferPanel.innerHTML = html;
    dom.transferPanel.classList.remove('hidden');
  }

  // SSE `transfer`：更新传输进度；完成 / 失败后短暂保留提示再自动移除
  function onTransferEvent(t) {
    if (!t || !t.id) return;
    if (t.status === 'done') {
      window.setTimeout(function () {
        var cur = state.transfers.get(t.id);
        if (cur && cur.status === 'done') {
          state.transfers.delete(t.id);
          scheduleTransferRender();
        }
      }, 1400);
    } else if (t.status === 'failed') {
      window.setTimeout(function () {
        var cur = state.transfers.get(t.id);
        if (cur && cur.status === 'failed') {
          state.transfers.delete(t.id);
          scheduleTransferRender();
        }
      }, 6000);
    }
    state.transfers.set(t.id, t);
    scheduleTransferRender();
  }

  /* ============================== 发送文字 ============================== */

  function updateComposerState() {
    if (!dom.messageInput) return;
    var text = dom.messageInput.value;
    var trimmed = text.trim();
    dom.sendBtn.disabled = state.sending || !trimmed;
    // 直接使用 length 计数，避免对超长文本每次输入都 Array.from 分配数组导致输入卡顿
    dom.charCount.textContent = String(text.length);
    dom.charCount.classList.toggle('over', text.length > MAX_MESSAGE_WARN);
  }

  function autoResize() {
    var ta = dom.messageInput;
    ta.style.height = 'auto';
    var max = 132;
    var h = Math.min(ta.scrollHeight, max);
    ta.style.height = h + 'px';
    ta.style.overflowY = ta.scrollHeight > max ? 'auto' : 'hidden';
  }

  function sendMessage() {
    if (state.sending) return;
    var content = dom.messageInput.value;
    if (!content.trim()) return;
    var toId = state.active;
    state.sending = true;
    updateComposerState();
    api('/api/messages', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ content: content, to_id: toId, kind: 'text' })
    }).then(function (data) {
      if (data && data.message && data.message.id) {
        state.messages.set(data.message.id, data.message);
      }
      dom.messageInput.value = '';
      autoResize();
      updateComposerState();
      renderFeed(true);
      renderConvList();
      var n = (data && Number(data.queued_peers)) || 0;
      if (isGroupConv(toId)) {
        showToast(n > 0 ? ('已发送，正在推送到 ' + n + ' 台已连接设备') : '已记入群聊（当前没有其它已连接设备）', 'success', 2000);
      } else if (n > 0) {
        if (data && Number(data.delivered) > 0) {
          showToast('已送达 ' + convTitle(toId), 'success', 1800);
        } else {
          // 服务端同步投递失败：明确告知未送达，不再假装「已发送」
          showToast('未送达 ' + convTitle(toId) + '：对方可能未启动 LanDrop、IP/端口变了或被防火墙拦截', 'error', 4600);
        }
      } else {
        showToast('已记录（' + convTitle(toId) + ' 当前离线，对方上线前无法送达）', 'info', 2600);
      }
    }).catch(function (err) {
      handleErr(err);
    }).then(function () {
      state.sending = false;
      updateComposerState();
      dom.messageInput.focus();
    });
  }

  /* ============================== 文件上传 ============================== */

  function uploadFiles(fileList) {
    if (!state.started || state.exited) return;
    var files = Array.prototype.slice.call(fileList || []);
    if (!files.length) return;
    files.forEach(function (f) { uploadQueue.push(f); });
    pumpUploadQueue();
  }

  function pumpUploadQueue() {
    while (activeUploadCount < MAX_CONCURRENT_UPLOADS && uploadQueue.length) {
      var next = uploadQueue.shift();
      activeUploadCount++;
      uploadOne(next, releaseUploadSlot);
    }
  }

  function releaseUploadSlot() {
    if (activeUploadCount > 0) activeUploadCount--;
    pumpUploadQueue();
  }

  function isImageMime(type) {
    var mime = String(type || '').toLowerCase().split(';')[0].trim();
    return PREVIEW_IMAGE_MIMES.indexOf(mime) >= 0;
  }

  function stampNow() {
    var d = new Date();
    return String(d.getFullYear()) + pad2(d.getMonth() + 1) + pad2(d.getDate())
      + '-' + pad2(d.getHours()) + pad2(d.getMinutes()) + pad2(d.getSeconds());
  }

  // 粘贴截图：File 对象来自剪贴板时名字通常是 "image.png"，改成带时间戳的易读名称
  function renamePastedImage(file, type, seq) {
    var mime = String(type || file.type || '').toLowerCase();
    var extMap = {
      'image/png': 'png', 'image/jpeg': 'jpg', 'image/gif': 'gif',
      'image/webp': 'webp', 'image/bmp': 'bmp', 'image/x-icon': 'ico'
    };
    var ext = extMap[mime] || 'png';
    var name = '截图-' + stampNow() + (seq ? '-' + (seq + 1) : '') + '.' + ext;
    try {
      return new File([file], name, { type: file.type || mime, lastModified: Date.now() });
    } catch (e) {
      try { file.name = name; } catch (e2) { /* 忽略 */ }
      return file;
    }
  }

  // 粘贴文件名判定：截图 / 匿名位图在剪贴板里通常叫 "image.png" 或没有名字；
  // 从资源管理器复制的真实文件保留原文件名。仅匿名图片改成带时间戳的「截图-…」名称。
  var GENERIC_CLIPBOARD_IMAGE_NAMES = /^(image|blob|untitled)(\.(png|jpe?g|gif|webp|bmp|ico))?$/i;

  function normalizePastedFile(file, seq) {
    var type = String(file.type || '').toLowerCase();
    var rawName = String(file.name || '').trim();
    var isImage = isImageMime(type) || /\.(png|jpe?g|gif|webp|bmp|ico)$/i.test(rawName);
    if (isImage && (!rawName || GENERIC_CLIPBOARD_IMAGE_NAMES.test(rawName))) {
      return renamePastedImage(file, type || 'image/png', seq);
    }
    if (!rawName) {
      var sub = type.split('/')[1] ? type.split('/')[1].replace(/[^a-z0-9]/g, '') : '';
      var name = '粘贴文件-' + stampNow() + (seq ? '-' + (seq + 1) : '') + '.' + (sub || 'bin');
      try {
        return new File([file], name, { type: file.type || 'application/octet-stream', lastModified: Date.now() });
      } catch (e) {
        try { file.name = name; } catch (e2) { /* 忽略 */ }
        return file;
      }
    }
    return file;
  }

  // 粘贴发送：支持任意文件（资源管理器里复制文件后 Ctrl+V）、图片与截图（Win+Shift+S 等）。
  // 纯文字 / 富文本（如 Excel 单元格）没有文件项，继续走浏览器默认粘贴到输入框。
  function handlePasteFiles(e) {
    if (!state.started || state.exited) return;
    var cd = e.clipboardData || window.clipboardData;
    if (!cd) return;
    var raw = [];
    if (cd.items && cd.items.length) {
      for (var i = 0; i < cd.items.length; i++) {
        var it = cd.items[i];
        if (it && it.kind === 'file') {
          var f = it.getAsFile();
          if (f) raw.push(f);
        }
      }
    }
    if (!raw.length && cd.files && cd.files.length) {
      for (var j = 0; j < cd.files.length; j++) {
        if (cd.files[j]) raw.push(cd.files[j]);
      }
    }
    if (!raw.length) return; // 纯文字粘贴走浏览器默认行为
    e.preventDefault();
    var files = raw.map(function (f, idx) { return normalizePastedFile(f, idx); });
    uploadFiles(files);
    var imageCount = 0;
    files.forEach(function (f) {
      if (isImageMime(f.type) || /\.(png|jpe?g|gif|webp|bmp|ico)$/i.test(f.name || '')) imageCount++;
    });
    var tip;
    if (imageCount === files.length) {
      tip = '正在发送粘贴的图片（' + files.length + ' 张）…';
    } else if (files.length === 1) {
      tip = '正在发送粘贴的文件「' + files[0].name + '」…';
    } else {
      tip = '正在发送粘贴的 ' + files.length + ' 个文件…';
    }
    showToast(tip, 'info', 1800);
  }

  function uploadOne(file, onSlotDone) {
    var slotReleased = false;
    function releaseSlot() {
      if (slotReleased) return;
      slotReleased = true;
      if (onSlotDone) onSlotDone();
    }
    if (!state.health) { showToast('尚未连接到 LanDrop 服务', 'error'); releaseSlot(); return; }
    var id = 'up_' + (++uploadSeq) + '_' + Date.now().toString(36);
    var target = state.active;
    var item = {
      id: id, name: file.name || 'unnamed', size: file.size || 0, target: target,
      total: file.size || 0, loaded: 0, pct: 0, speed: 0, status: 'uploading', note: '', xhr: null,
      startedAt: Date.now(), _lastT: 0, _lastLoaded: 0, _lastRender: 0
    };
    state.uploads.set(id, item);
    scheduleTransferRender();

    var xhr = new XMLHttpRequest();
    item.xhr = xhr;
    xhr.open('POST', '/api/files/upload', true);
    xhr.setRequestHeader('Content-Type', 'application/octet-stream');
    xhr.setRequestHeader('X-Filename', encodeURIComponent(item.name));
    xhr.setRequestHeader('X-From-Id', state.health.device_id);
    xhr.setRequestHeader('X-From-Name', encodeURIComponent(state.health.device_name || ''));
    if (!IS_PRO && state.token) xhr.setRequestHeader('X-Landrop-Token', state.token);
    // 群聊传 "all"（服务端解析为全部在线设备）；私聊传对端 device_id
    xhr.setRequestHeader('X-Target-Peer', target);

    xhr.upload.onprogress = function (ev) {
      if (!(ev.lengthComputable && ev.total > 0)) return;
      var now = Date.now();
      if (ev.total > 0) item.total = ev.total;
      if (ev.loaded > item.loaded) {
        if (!item._lastT) {
          item._lastT = now;
          item._lastLoaded = ev.loaded;
        } else {
          var dt = (now - item._lastT) / 1000;
          if (dt >= 0.08) {
            var inst = (ev.loaded - item._lastLoaded) / dt;
            item.speed = item.speed > 0 ? (item.speed * 0.65 + inst * 0.35) : inst;
            item._lastT = now;
            item._lastLoaded = ev.loaded;
          }
        }
        item.loaded = ev.loaded;
      }
      item.pct = Math.floor(ev.loaded / ev.total * 100);
      if (now - item._lastRender >= 80) {
        item._lastRender = now;
        scheduleTransferRender();
      }
    };

    xhr.onload = function () {
      releaseSlot();
      var data = null;
      try { data = xhr.responseText ? JSON.parse(xhr.responseText) : null; } catch (e) { data = null; }
      if (xhr.status === 200 && data && data.id) {
        item.status = 'done';
        item.pct = 100;
        item.loaded = item.size;
        var secs = Math.max(0.001, (Date.now() - item.startedAt) / 1000);
        item.speed = item.size > 0 ? item.size / secs : 0;
        scheduleTransferRender();
        if (!isGroupConv(target)) {
          state.fileTargets[data.id] = target;
          saveTargets();
        }
        state.files.set(data.id, data);
        renderFeed(state.active === target);
        renderConvList();
        var receivers;
        if (isGroupConv(target)) {
          receivers = onlinePeers().length;
        } else {
          var peer = state.peers.get(target);
          receivers = peer && peer.online ? 1 : 0;
        }
        var tip = '已发送「' + data.name + '」' + (receivers > 0 ? '，推送至 ' + receivers + ' 台设备' : '（已保存，暂无在线接收方）');
        showToast(tip, 'success', 2600);
        window.setTimeout(function () {
          state.uploads.delete(id);
          scheduleTransferRender();
        }, 900);
      } else if (xhr.status === 401) {
        state.uploads.delete(id);
        scheduleTransferRender();
        if (IS_PRO) handleLocked();
        else showAuthModal();
      } else {
        failUpload(item, (data && data.error) || ('上传失败（HTTP ' + xhr.status + '）'));
      }
    };

    xhr.onerror = function () { releaseSlot(); failUpload(item, '网络错误，上传中断'); };
    xhr.onabort = function () { releaseSlot(); failUpload(item, '上传已取消'); };

    try {
      xhr.send(file);
    } catch (e) {
      releaseSlot();
      failUpload(item, '无法读取文件：' + (e && e.message ? e.message : '未知错误'));
    }
  }

  function failUpload(item, message) {
    item.status = 'error';
    item.note = message;
    item.speed = 0;
    scheduleTransferRender();
    showToast('「' + item.name + '」上传失败：' + message, 'error', 3600);
    window.setTimeout(function () {
      state.uploads.delete(item.id);
      scheduleTransferRender();
    }, 5200);
  }

  /* ============================== 文件删除 ============================== */

  function deleteFile(id) {
    var f = state.files.get(id);
    if (!f) return;
    var ok = window.confirm('确定删除文件「' + f.name + '」？\n将同时删除接收目录中的文件，且无法恢复。');
    if (!ok) return;
    api('/api/files/' + encodeURIComponent(id), { method: 'DELETE' }).then(function () {
      state.files.delete(id);
      if (state.viewerFileId === id) closeViewer();
      if (state.fileTargets[id]) { delete state.fileTargets[id]; saveTargets(); }
      renderFeed(true);
      renderConvList();
      showToast('文件已删除', 'info', 1600);
    }).catch(handleErr);
  }

  /* ============================== 消息删除 / 撤回 / 清空 ============================== */

  function deleteMessage(id) {
    var m = state.messages.get(id);
    if (!m) return;
    var mine = m.from_id === myId();
    var preview = oneLine(m.content, 24);
    var ask = mine
      ? '撤回这条消息？\n\n「' + preview + '」\n\n将同时尝试通知对方移除记录；若对方当前离线或使用的是旧版本，对方可能仍保留。'
      : '删除这条消息？\n\n「' + preview + '」\n\n仅从本机记录中移除，不影响对方。';
    if (!window.confirm(ask)) return;
    api('/api/messages/' + encodeURIComponent(id), { method: 'DELETE' }).then(function (data) {
      state.messages.delete(id);
      renderFeed(false);
      renderConvList();
      if (mine && data && Number(data.recall_targets) > 0) {
        showToast('已撤回，并已通知 ' + data.recall_targets + ' 台设备同步移除', 'success', 2000);
      } else if (mine) {
        showToast('已撤回（对方离线时可能仍保留记录）', 'info', 2200);
      } else {
        showToast('消息已从本机删除', 'info', 1600);
      }
    }).catch(handleErr);
  }

  function clearConversation() {
    var conv = state.active;
    var count = 0;
    state.messages.forEach(function (m) {
      if (msgInConv(conv, m)) count++;
    });
    if (!count) {
      showToast('当前会话没有可清空的消息记录', 'info', 1800);
      return;
    }
    var label = convTitle(conv);
    if (!window.confirm('清空「' + label + '」的 ' + count + ' 条消息记录？\n\n仅清空本机记录，不影响对方；聊天中的文件不会被删除。')) return;
    api('/api/messages/clear', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ to_id: conv })
    }).then(function (data) {
      var ids = [];
      state.messages.forEach(function (m) {
        if (msgInConv(conv, m)) ids.push(m.id);
      });
      ids.forEach(function (id) { state.messages.delete(id); });
      renderFeed(true);
      renderConvList();
      var n = data && typeof data.cleared === 'number' ? data.cleared : ids.length;
      showToast('已清空 ' + n + ' 条消息记录', 'success', 1800);
    }).catch(handleErr);
  }

  /* ============================== 剪贴板 ============================== */

  function pushClipboard() {
    if (dom.pushClipboardBtn.disabled) return;
    dom.pushClipboardBtn.disabled = true;
    var prevText = dom.pushClipboardBtn.textContent;
    dom.pushClipboardBtn.textContent = '推送中…';
    api('/api/clipboard/push', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ to_id: state.active })
    }).then(function (data) {
      if (data && data.message && data.message.id) {
        state.messages.set(data.message.id, data.message);
      }
      renderFeed(true);
      renderConvList();
      var n = (data && Number(data.queued_peers)) || 0;
      showToast(n > 0 ? ('剪贴板已推送到 ' + n + ' 台在线设备') : '剪贴板内容已记录（当前没有在线接收方）', 'success', 2200);
    }).catch(handleErr).then(function () {
      dom.pushClipboardBtn.disabled = false;
      dom.pushClipboardBtn.textContent = prevText;
    });
  }

  function setClipboardEnabled(enabled) {
    if (!dom.clipboardToggle) return;
    dom.clipboardToggle.checked = !!enabled;
    if (state.health) state.health.auto_clipboard_sync = !!enabled;
  }

  /* ============================== 手动添加设备 ============================== */

  function showManualPeerForm() {
    dom.manualPeerForm.classList.remove('hidden');
    dom.toggleManualPeerBtn.setAttribute('aria-expanded', 'true');
    dom.manualPeerIp.focus();
  }

  function hideManualPeerForm() {
    dom.manualPeerForm.classList.add('hidden');
    dom.toggleManualPeerBtn.setAttribute('aria-expanded', 'false');
    dom.manualPeerForm.reset();
    dom.manualPeerPort.value = (state.health && state.health.http_port) || 18080;
  }

  function submitManualPeer(e) {
    e.preventDefault();
    var ip = dom.manualPeerIp.value.trim();
    var port = Number(dom.manualPeerPort.value);
    if (!ip) { showToast('请填写对方 IP 地址', 'error'); dom.manualPeerIp.focus(); return; }
    if (!isFinite(port) || Math.floor(port) !== port || port < 1 || port > 65535) {
      showToast('端口号需为 1-65535 的整数', 'error');
      dom.manualPeerPort.focus();
      return;
    }
    dom.submitManualPeerBtn.disabled = true;
    api('/api/peers/manual', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ ip: ip, http_port: port })
    }).then(function (peer) {
      if (peer && peer.device_id) {
        state.peers.set(peer.device_id, peer);
        hideManualPeerForm();
        showToast('已连接设备「' + (peer.name || ip) + '」', 'success', 2200);
        selectConv(peer.device_id);
      } else {
        showToast('设备已登记', 'success', 1800);
      }
    }).catch(handleErr).then(function () {
      dom.submitManualPeerBtn.disabled = false;
    });
  }

  /* ============================== SSE 实时通道 ============================== */

  function setSSE(mode) {
    if (state.sseState === mode && dom.sseDot) return;
    state.sseState = mode;
    if (!dom.sseDot) return;
    dom.sseDot.classList.remove('connecting', 'online', 'offline');
    dom.sseDot.classList.add(mode);
    dom.sseStatusText.textContent = mode === 'online' ? '已连接' : mode === 'offline' ? '已断开' : '连接中';
    dom.sseChip.title = mode === 'online' ? '实时通道已连接' : mode === 'offline' ? '实时通道断开，正在重连…' : '正在连接实时通道…';
  }

  function closeSSE() {
    if (reconnectTimer) { window.clearTimeout(reconnectTimer); reconnectTimer = null; }
    if (es) {
      try { es.close(); } catch (e) { /* 忽略 */ }
      es = null;
    }
  }

  function scheduleReconnect() {
    if (state.exited) return;
    if (reconnectTimer) return;
    reconnectTimer = window.setTimeout(function () {
      reconnectTimer = null;
      if (!state.started || state.exited) return;
      // 先确认凭据是否仍然有效，避免无效凭据下无限重连
      var probe;
      if (IS_PRO) {
        // 纯享版使用 HttpOnly 会话 Cookie；服务端自动锁定后返回 401 → 回到锁屏
        probe = fetch('/api/peers').then(function (r) {
          if (r.status === 401) { closeSSE(); handleLocked(); return false; }
          return true;
        }, function () { return true; });
      } else if (state.health && state.health.auth_required) {
        probe = fetch('/api/peers', { headers: state.token ? { 'X-Landrop-Token': state.token } : {} }).then(function (r) {
          if (r.status === 401) { closeSSE(); showAuthModal(); return false; }
          return true;
        }, function () { return true; });
      } else {
        probe = Promise.resolve(true);
      }
      probe.then(function (ok) {
        if (ok && state.started) connectSSE();
      });
    }, 2500);
  }

  function exitApp() {
    if (state.exited) return;
    if (!window.confirm(IS_PRO
      ? '退出 LanDrop 纯享版？\n\n将停止本机加密服务与界面并移除托盘图标。\n其它可信设备会看到你离线。'
      : '退出 LanDrop？\n\n将停止本机服务并关闭聊天窗口，托盘图标也会移除。\n其它设备会看到你离线，无法再向你发送消息或文件。')) return;
    api('/api/shutdown', { method: 'POST' }).then(function () {
      markExited();
    }).catch(function (err) {
      if (err && err.network) { markExited(); return; }
      handleErr(err);
    });
  }

  function markExited() {
    state.exited = true;
    closeSSE();
    setSSE('offline');
    if (IS_PRO) hideLockScreen();
    if (dom.sseStatusText) dom.sseStatusText.textContent = '已退出';
    if (dom.exitOverlay) {
      if (IS_PRO) {
        var title = $('exit-overlay-title');
        var desc = $('exit-overlay-desc');
        if (title) title.textContent = 'LanDrop 纯享版已退出';
        if (desc) desc.textContent = '本机加密服务与界面已停止，聊天窗口即将自动关闭，托盘图标也会移除。再次启动程序并解锁主密码即可恢复；其它可信设备会看到本机离线。';
      }
      dom.exitOverlay.classList.remove('hidden');
    }
  }

  function connectSSE() {
    closeSSE();
    setSSE('connecting');
    var url = '/api/events' + (!IS_PRO && state.token ? ('?token=' + encodeURIComponent(state.token)) : '');
    try {
      es = new EventSource(url);
    } catch (e) {
      setSSE('offline');
      scheduleReconnect();
      return;
    }

    es.onopen = function () {
      var wasOpened = sseOpenedOnce;
      sseOpenedOnce = true;
      setSSE('online');
      if (wasOpened) {
        refreshAll().then(function () {
          if (IS_PRO) refreshProInfo();
        }).catch(function () { /* 忽略刷新失败 */ });
      }
    };
    es.onerror = function () {
      setSSE('offline');
      scheduleReconnect();
    };

    es.addEventListener('message', function (ev) {
      var msg = safeParse(ev.data);
      if (!msg || !msg.id) return;
      onIncomingMessage(msg);
    });
    es.addEventListener('peers', function (ev) {
      var list = safeParse(ev.data);
      if (!Array.isArray(list)) return;
      var next = new Map();
      list.forEach(function (p) { if (p && p.device_id) next.set(p.device_id, p); });
      state.peers = next;
      if (state.active !== MSG_GROUP && !state.peers.has(state.active)) state.active = MSG_GROUP;
      updateHeader();
      renderConvList();
    });
    es.addEventListener('peer_update', function (ev) {
      var peer = safeParse(ev.data);
      if (!peer || !peer.device_id) return;
      state.peers.set(peer.device_id, peer);
      updateHeader();
      renderConvList();
    });
    es.addEventListener('file_ready', function (ev) {
      var meta = safeParse(ev.data);
      if (!meta || !meta.id) return;
      onIncomingFile(meta);
    });
    es.addEventListener('transfer', function (ev) {
      var t = safeParse(ev.data);
      if (!t || !t.id) return;
      onTransferEvent(t);
    });
    es.addEventListener('file_deleted', function (ev) {
      var data = safeParse(ev.data);
      if (!data || !data.id) return;
      state.files.delete(data.id);
      if (state.viewerFileId === data.id) closeViewer();
      if (state.fileTargets[data.id]) { delete state.fileTargets[data.id]; saveTargets(); }
      renderFeed(false);
      renderConvList();
    });
    es.addEventListener('config_change', function (ev) {
      var data = safeParse(ev.data);
      if (data && typeof data.auto_clipboard_sync === 'boolean') {
        setClipboardEnabled(data.auto_clipboard_sync);
      }
      if (data && (data.download_dir || data.cache_dir) && dom.settingsModal && !dom.settingsModal.classList.contains('hidden')) {
        loadSettings().then(fillSettings).catch(function () { /* 忽略 */ });
      }
    });
    es.addEventListener('message_deleted', function (ev) {
      var data = safeParse(ev.data);
      if (!data || !data.id) return;
      state.messages.delete(data.id);
      scheduleLiveRender();
    });
    es.addEventListener('messages_cleared', function (ev) {
      var data = safeParse(ev.data);
      if (!data || !Array.isArray(data.ids)) return;
      data.ids.forEach(function (id) { state.messages.delete(id); });
      scheduleLiveRender();
    });
  }

  function safeParse(text) {
    try { return text ? JSON.parse(text) : null; } catch (e) { return null; }
  }

  function onIncomingMessage(msg) {
    var isNew = !state.messages.has(msg.id);
    state.messages.set(msg.id, msg);
    if (isNew && msg.from_id !== myId()) {
      var primary;
      if (msg.to_id && msg.to_id !== MSG_GROUP && msg.to_id !== msg.from_id) primary = msg.from_id;
      else primary = MSG_GROUP;
      if (primary === state.active && !document.hidden) {
        // 正在查看，无需未读
      } else {
        state.unread[primary] = (state.unread[primary] || 0) + 1;
      }
      if (msg.kind === 'clipboard' && primary === state.active) {
        // 剪贴板同步不弹出提示，避免打扰
      }
    }
    scheduleLiveRender();
  }

  function onIncomingFile(meta) {
    var isNew = !state.files.has(meta.id);
    state.files.set(meta.id, meta);
    if (isNew && meta.from_id && meta.from_id !== myId()) {
      var to = (meta.to_id && meta.to_id !== MSG_GROUP) ? meta.to_id : '';
      if (to) {
        // 定向私聊文件：只计入对应私聊的未读，不污染群聊
        if (state.peers.has(meta.from_id) && state.active !== meta.from_id) {
          state.unread[meta.from_id] = (state.unread[meta.from_id] || 0) + 1;
        }
      } else if (state.active !== MSG_GROUP) {
        state.unread[MSG_GROUP] = (state.unread[MSG_GROUP] || 0) + 1;
      }
      showToast('收到文件「' + meta.name + '」' + (meta.from_name ? '，来自 ' + meta.from_name : ''), 'success', 3000);
    }
    scheduleLiveRender();
  }

  /* ============================== 认证弹窗 ============================== */

  function showAuthModal() {
    if (!dom.authModal) return;
    dom.authModal.classList.remove('hidden');
    dom.authError.classList.add('hidden');
    dom.pinInput.value = '';
    window.setTimeout(function () { dom.pinInput.focus(); }, 30);
  }

  function hideAuthModal() {
    dom.authModal.classList.add('hidden');
    dom.authError.classList.add('hidden');
  }

  function setAuthError(text) {
    dom.authError.textContent = text || '';
    dom.authError.classList.toggle('hidden', !text);
  }

  function verifyToken(token) {
    var init = { headers: token ? { 'X-Landrop-Token': token } : {} };
    var controller = window.AbortController ? new AbortController() : null;
    var timer = null;
    if (controller) {
      init.signal = controller.signal;
      timer = window.setTimeout(function () { try { controller.abort(); } catch (e) { /* 忽略 */ } }, 6000);
    }
    return fetch('/api/peers', init).then(function (res) {
      if (timer) window.clearTimeout(timer);
      return res.ok;
    }, function () {
      if (timer) window.clearTimeout(timer);
      return false;
    });
  }

  function submitPin(e) {
    e.preventDefault();
    var pin = dom.pinInput.value.trim();
    if (!pin) { setAuthError('请输入配对 PIN'); return; }
    dom.authSubmitBtn.disabled = true;
    dom.authSubmitBtn.textContent = '验证中…';
    verifyToken(pin).then(function (ok) {
      if (ok) {
        saveToken(pin);
        hideAuthModal();
        return startApp();
      }
      setAuthError('PIN 不正确，请核对对方控制台里显示的 6 位配对码');
      dom.pinInput.select();
    }).then(function () {
      dom.authSubmitBtn.disabled = false;
      dom.authSubmitBtn.textContent = '进入';
      dom.pinInput.focus();
    });
  }

  /* ============================== 纯享版：锁屏 / 主密码 ============================== */
  // 纯享版认证全部依赖同源 HttpOnly Cookie（ld_launch + ld_session），JS 不保存任何口令；
  // 首次打开窗口设置主密码，之后锁定 / 自动锁定后输入主密码解锁。

  function postJson(path, payload) {
    return fetch(path, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload || {})
    }).then(function (res) {
      return res.text().then(function (text) {
        var data = null;
        try { data = text ? JSON.parse(text) : null; } catch (e) { data = null; }
        if (!res.ok) {
          var err = new Error((data && data.error) || ('请求失败（HTTP ' + res.status + '）'));
          err.status = res.status;
          throw err;
        }
        return data || {};
      });
    }, function () {
      var err = new Error('无法连接本机 LanDrop 服务，请确认程序仍在运行');
      err.network = true;
      throw err;
    });
  }

  // 启动令牌只用于首次下发 ld_launch Cookie，读到后立即从地址栏移除
  function stripLaunchParam() {
    try {
      var u = new URL(window.location.href);
      if (u.searchParams.has('launch')) {
        u.searchParams.delete('launch');
        window.history.replaceState(null, '', u.pathname + (u.search ? u.search : ''));
      }
    } catch (e) { /* 忽略 */ }
  }

  function bootPro() {
    return fetch('/api/auth/status', { headers: { 'Accept': 'application/json' } }).then(function (res) {
      return res.json();
    }).catch(function () { return null; }).then(function (st) {
      if (!st || !st.ok) {
        setSSE('offline');
        showBootError('无法读取纯享版认证状态', '请确认本机程序仍在运行；也可以右键系统托盘里的 LanDrop 图标选择「打开主界面」或「退出 LanDrop」，然后重新启动。');
        return;
      }
      if (st.initialized && st.authenticated) {
        hideBootError();
        return startApp();
      }
      setSSE('offline');
      hideBootError();
      showLockScreen(st.initialized ? 'login' : 'setup');
    });
  }

  function setLockError(which, text) {
    var el = which === 'setup' ? dom.lockSetupError : dom.lockLoginError;
    if (!el) return;
    el.textContent = text || '';
    el.classList.toggle('hidden', !text);
  }

  function showLockScreen(mode, message) {
    if (!dom.lockScreen) return;
    lockMode = mode === 'setup' ? 'setup' : 'login';
    dom.lockScreen.classList.remove('hidden');
    dom.lockSetupForm.classList.toggle('hidden', lockMode !== 'setup');
    dom.lockLoginForm.classList.toggle('hidden', lockMode !== 'login');
    dom.lockTitle.textContent = lockMode === 'setup' ? '设置主密码' : '解锁 LanDrop 纯享版';
    dom.lockDesc.textContent = lockMode === 'setup'
      ? '首次使用纯享版，请先设置本机主密码。之后每次打开窗口都需要输入主密码解锁；纯享版仅可通过桌面程序在本机访问，不提供浏览器远程访问。'
      : '请输入主密码以解锁本机工作台。纯享版仅可通过桌面程序在本机访问，不提供任何网页服务。';
    setLockError('setup', '');
    setLockError('login', '');
    if (message) setLockError(lockMode, message);
    if (lockMode === 'setup') {
      dom.lockNewPwd.value = '';
      dom.lockNewPwd2.value = '';
      window.setTimeout(function () { dom.lockNewPwd.focus(); }, 40);
    } else {
      dom.lockPwd.value = '';
      window.setTimeout(function () { dom.lockPwd.focus(); }, 40);
    }
  }

  function hideLockScreen() {
    if (dom.lockScreen) dom.lockScreen.classList.add('hidden');
    setLockError('setup', '');
    setLockError('login', '');
    lockMode = '';
  }

  // 会话失效 / 手动锁定 / 自动锁定：断开实时通道并清空内存中的聊天数据，回到锁屏
  function handleLocked() {
    closeSSE();
    setSSE('offline');
    if (state.started || state.messages.size || state.files.size || state.peers.size) {
      state.started = false;
      state.messages = new Map();
      state.files = new Map();
      state.peers = new Map();
      state.fileTargets = {};
      state.uploads.clear();
      state.transfers = new Map();
      state.unread = Object.create(null);
      state.active = MSG_GROUP;
      if (dom.feed) dom.feed.innerHTML = '';
      if (dom.convList) dom.convList.innerHTML = '';
      renderTransferPanel();
      closeViewer();
      if (dom.settingsModal) dom.settingsModal.classList.add('hidden');
      if (dom.pairModal) dom.pairModal.classList.add('hidden');
      stopPairCode();
    }
    hideAuthModal();
    if (!state.exited) showLockScreen('login');
  }

  function submitLockSetup(e) {
    e.preventDefault();
    var p1 = dom.lockNewPwd.value;
    var p2 = dom.lockNewPwd2.value;
    if (p1.length < 8) { setLockError('setup', '主密码至少 8 位'); dom.lockNewPwd.focus(); return; }
    if (p1.length > 128) { setLockError('setup', '主密码过长（最多 128 位）'); dom.lockNewPwd.focus(); return; }
    if (p1 !== p2) { setLockError('setup', '两次输入的主密码不一致'); dom.lockNewPwd2.focus(); return; }
    dom.lockSetupBtn.disabled = true;
    dom.lockSetupBtn.textContent = '设置中…';
    postJson('/api/auth/setup', { password: p1 }).then(function () {
      hideLockScreen();
      hideBootError();
      showToast('主密码已设置', 'success', 1800);
      return startApp();
    }).catch(function (err) {
      setLockError('setup', (err && err.message) ? err.message : '设置失败');
    }).then(function () {
      dom.lockSetupBtn.disabled = false;
      dom.lockSetupBtn.textContent = '设置并进入';
    });
  }

  function submitLockLogin(e) {
    e.preventDefault();
    var pwd = dom.lockPwd.value;
    if (!pwd) { setLockError('login', '请输入主密码'); dom.lockPwd.focus(); return; }
    dom.lockLoginBtn.disabled = true;
    dom.lockLoginBtn.textContent = '解锁中…';
    postJson('/api/auth/login', { password: pwd }).then(function () {
      hideLockScreen();
      hideBootError();
      return startApp();
    }).catch(function (err) {
      setLockError('login', (err && err.message) ? err.message : '解锁失败');
      try { dom.lockPwd.select(); } catch (e) { /* 忽略 */ }
    }).then(function () {
      dom.lockLoginBtn.disabled = false;
      dom.lockLoginBtn.textContent = '解锁';
    });
  }

  function lockNow() {
    api('/api/auth/logout', { method: 'POST' }).catch(function () { /* 忽略 */ }).then(function () {
      handleLocked();
      showToast('已锁定', 'info', 1500);
    });
  }

  /* ============================== 纯享版：配对 / 可信设备 / 安全设置 ============================== */

  function proLocalAddr() {
    if (!proInfo) return '';
    var ips = Array.isArray(proInfo.lan_ips) ? proInfo.lan_ips : [];
    var host = ips.length ? ips[0] : '127.0.0.1';
    return host + ':' + (proInfo.lan_port || '');
  }

  function refreshProInfo() {
    if (!IS_PRO) return Promise.resolve(null);
    return api('/api/pro/info').then(function (info) {
      proInfo = info || null;
      renderProIdentity();
      renderPairState();
      renderProSettings();
      return info;
    }).catch(function () { return null; });
  }

  function renderProIdentity() {
    if (!proInfo) return;
    var addr = proLocalAddr();
    if (dom.lanUrlText) dom.lanUrlText.textContent = addr || ('加密端口 ' + ((state.health && state.health.http_port) || ''));
    if (dom.lanUrlChip) dom.lanUrlChip.title = '点击复制本机配对地址：' + addr;
    if (dom.pairLocalAddr) dom.pairLocalAddr.textContent = addr || '--';
    if (dom.pairLocalFp) dom.pairLocalFp.textContent = proInfo.fingerprint || '--';
    if (dom.lockFingerprint) dom.lockFingerprint.textContent = proInfo.fingerprint ? ('设备指纹 ' + proInfo.fingerprint) : '';
    if (dom.footHint) dom.footHint.textContent = '纯享版：端到端加密 · 仅可信设备互信 · 仅本机桌面窗口可访问';
    if (dom.lockBtn) dom.lockBtn.classList.remove('hidden');
    if (dom.proSettingsSection) dom.proSettingsSection.classList.remove('hidden');
    if (dom.toggleManualPeerBtn) dom.toggleManualPeerBtn.title = '配对可信设备';
  }

  function renderProSettings() {
    if (!IS_PRO || !proInfo) return;
    if (dom.proAutoLockInput) dom.proAutoLockInput.value = proInfo.auto_lock_minutes || 15;
    renderTrusted();
  }

  function renderTrusted() {
    if (!dom.proTrustedList) return;
    var list = (proInfo && proInfo.trusted) || [];
    if (!list.length) {
      dom.proTrustedList.innerHTML = '<div class="pro-trusted-empty">还没有已配对的可信设备。点击会话列表右上角「+」生成配对码，或输入对方地址与配对码完成配对。</div>';
      return;
    }
    var html = '';
    list.forEach(function (d) {
      var online = !!d.online;
      var addr = (d.ip || '') + ':' + (d.http_port || '');
      html += '<div class="trusted-item">'
        + '<span class="avatar" style="background:' + avatarBg(d.device_id || d.name) + '"><span>' + esc(initialOf(d.name)) + '</span><i class="presence' + (online ? ' online' : '') + '"></i></span>'
        + '<span class="trusted-meta">'
        + '<span class="trusted-name">' + esc(d.name || '未命名设备') + '<em class="trusted-state' + (online ? ' on' : '') + '">' + (online ? '在线' : '离线') + '</em></span>'
        + '<span class="trusted-sub mono" title="设备身份指纹">' + esc(d.fingerprint || '') + '</span>'
        + '<span class="trusted-sub">' + esc(addr) + (d.paired_at ? ' · 配对于 ' + esc(fmtSeparator(d.paired_at)) : '') + '</span>'
        + '</span>'
        + '<button type="button" class="mini-btn danger" data-remove-trusted="' + esc(d.device_id || '') + '" data-trusted-name="' + esc(d.name || '') + '">移除</button>'
        + '</div>';
    });
    dom.proTrustedList.innerHTML = html;
  }

  function removeTrusted(id, name) {
    if (!id) return;
    if (!window.confirm('移除可信设备「' + (name || '该设备') + '」？\n\n移除后双方将无法再建立加密会话，需要重新配对方可通信。')) return;
    api('/api/pro/trusted/' + encodeURIComponent(id), { method: 'DELETE' }).then(function () {
      showToast('已移除可信设备', 'info', 1600);
      return refreshProInfo().then(function () { return refreshAll(false); });
    }).catch(handleErr);
  }

  function setProMsg(id, text, ok) {
    var el = $(id);
    if (!el) return;
    el.textContent = text || '';
    el.classList.toggle('bad', !!text && !ok);
    el.classList.toggle('good', !!text && !!ok);
  }

  function openPairModal() {
    if (!dom.pairModal) return;
    dom.pairModal.classList.remove('hidden');
    setProMsg('pair-msg', '');
    refreshProInfo();
    window.setTimeout(function () { if (dom.pairPeerAddr) dom.pairPeerAddr.focus(); }, 40);
  }

  function closePairModal() {
    if (dom.pairModal) dom.pairModal.classList.add('hidden');
  }

  function updatePairCountdown() {
    if (!dom.pairCountdown) return;
    dom.pairCountdown.textContent = '剩余 ' + Math.max(0, pairing.remaining) + ' 秒（5 分钟内有效，仅可使用一次）';
  }

  function stopPairCode() {
    if (pairing.timer) { window.clearInterval(pairing.timer); pairing.timer = null; }
    pairing.code = '';
    pairing.remaining = 0;
    if (dom.pairCodeBox) dom.pairCodeBox.classList.add('hidden');
    if (dom.pairStartBtn) dom.pairStartBtn.classList.remove('hidden');
    if (dom.pairCancelBtn) dom.pairCancelBtn.classList.add('hidden');
  }

  function showPairCode(code, remaining) {
    if (!dom.pairCodeBox || !code) return;
    pairing.code = code;
    pairing.remaining = Number(remaining) > 0 ? Number(remaining) : 300;
    dom.pairCodeBox.classList.remove('hidden');
    dom.pairCode.textContent = code;
    dom.pairStartBtn.classList.add('hidden');
    dom.pairCancelBtn.classList.remove('hidden');
    if (pairing.timer) { window.clearInterval(pairing.timer); pairing.timer = null; }
    updatePairCountdown();
    pairing.timer = window.setInterval(function () {
      pairing.remaining -= 1;
      if (pairing.remaining <= 0) { stopPairCode(); return; }
      updatePairCountdown();
    }, 1000);
  }

  function renderPairState() {
    if (!IS_PRO || !proInfo || !proInfo.pairing) return;
    var p = proInfo.pairing;
    if (p.active && p.code) {
      if (pairing.code !== p.code || !pairing.timer) showPairCode(p.code, p.expires_in);
    } else if (pairing.code) {
      stopPairCode();
    }
  }

  function startPairing() {
    if (dom.pairStartBtn.disabled) return;
    dom.pairStartBtn.disabled = true;
    setProMsg('pair-msg', '');
    api('/api/pro/pair/start', { method: 'POST' }).then(function (data) {
      if (data && data.ok && data.code) {
        showPairCode(data.code, data.expires_in);
        if (data.lan_ips && data.lan_port && proInfo) {
          proInfo.lan_ips = data.lan_ips;
          proInfo.lan_port = data.lan_port;
          renderProIdentity();
        }
        showToast('配对码已生成，请在另一台设备输入', 'success', 2000);
      }
    }).catch(handleErr).then(function () {
      dom.pairStartBtn.disabled = false;
    });
  }

  function cancelPairing() {
    api('/api/pro/pair/cancel', { method: 'POST' }).catch(function () { /* 忽略 */ }).then(function () {
      stopPairCode();
      showToast('已取消配对码', 'info', 1500);
    });
  }

  function connectPair(e) {
    e.preventDefault();
    var addr = (dom.pairPeerAddr.value || '').trim();
    var code = (dom.pairPeerCode.value || '').trim();
    if (!addr) { setProMsg('pair-msg', '请填写对方地址（IP 或 IP:端口）'); dom.pairPeerAddr.focus(); return; }
    if (!/^\d{6}$/.test(code)) { setProMsg('pair-msg', '请输入对方生成的 6 位数字配对码'); dom.pairPeerCode.focus(); return; }
    dom.pairConnectBtn.disabled = true;
    dom.pairConnectBtn.textContent = '配对中…';
    setProMsg('pair-msg', '正在与 ' + addr + ' 进行加密握手…');
    api('/api/pro/pair/connect', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ address: addr, code: code })
    }).then(function (data) {
      if (data && data.ok) {
        setProMsg('pair-msg', '');
        showToast('配对成功「' + ((data.peer && data.peer.name) || addr) + '」已加入可信设备', 'success', 2600);
        dom.pairPeerAddr.value = '';
        dom.pairPeerCode.value = '';
        return refreshProInfo().then(function () { return refreshAll(true); });
      }
      setProMsg('pair-msg', '配对失败');
    }).catch(function (err) {
      if (!err || !err.unauthorized) setProMsg('pair-msg', (err && err.message) ? err.message : '配对失败，请核对地址与配对码');
    }).then(function () {
      dom.pairConnectBtn.disabled = false;
      dom.pairConnectBtn.textContent = '配对连接';
    });
  }

  function submitProPassword(e) {
    e.preventDefault();
    var cur = dom.proCurPwd.value;
    var n1 = dom.proNewPwd.value;
    var n2 = dom.proNewPwd2.value;
    if (!cur) { setProMsg('pro-pwd-msg', '请输入当前主密码'); dom.proCurPwd.focus(); return; }
    if (n1.length < 8) { setProMsg('pro-pwd-msg', '新主密码至少 8 位'); dom.proNewPwd.focus(); return; }
    if (n1 !== n2) { setProMsg('pro-pwd-msg', '两次输入的新主密码不一致'); dom.proNewPwd2.focus(); return; }
    dom.proPwdSaveBtn.disabled = true;
    dom.proPwdSaveBtn.textContent = '修改中…';
    setProMsg('pro-pwd-msg', '');
    api('/api/auth/change-password', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ current: cur, new_password: n1 })
    }).then(function () {
      dom.proCurPwd.value = '';
      dom.proNewPwd.value = '';
      dom.proNewPwd2.value = '';
      setProMsg('pro-pwd-msg', '主密码已修改，其它已解锁窗口需重新解锁', true);
      showToast('主密码已修改', 'success', 2200);
    }).catch(function (err) {
      if (err && err.unauthorized) return;
      setProMsg('pro-pwd-msg', (err && err.message) ? err.message : '修改失败');
    }).then(function () {
      dom.proPwdSaveBtn.disabled = false;
      dom.proPwdSaveBtn.textContent = '修改主密码';
    });
  }

  function submitAutoLock(e) {
    e.preventDefault();
    var m = Number(dom.proAutoLockInput.value);
    if (!isFinite(m) || Math.floor(m) !== m || m < 5 || m > 240) {
      showToast('自动锁定时间需为 5–240 的整数分钟', 'error');
      dom.proAutoLockInput.focus();
      return;
    }
    api('/api/auth/auto-lock', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ minutes: m })
    }).then(function (data) {
      if (proInfo && data && typeof data.auto_lock_minutes === 'number') proInfo.auto_lock_minutes = data.auto_lock_minutes;
      showToast('自动锁定已设为 ' + ((data && data.auto_lock_minutes) || m) + ' 分钟', 'success', 1800);
    }).catch(handleErr);
  }

  /* ============================== 启动流程 ============================== */

  function applyHealth(health) {
    state.health = health;
    if (health.edition === 'pro') {
      IS_PRO = true;
      document.body.classList.add('edition-pro');
    }
    document.title = 'LanDrop' + (IS_PRO ? ' 纯享版' : '') + ' · ' + (health.device_name || '');
    dom.localDeviceName.textContent = health.device_name || '未命名设备';
    dom.localDeviceName.title = health.device_name || '';
    dom.meAvatar.textContent = initialOf(health.device_name);
    dom.meAvatar.style.background = GROUP_GRADIENT;

    if (IS_PRO) {
      // 纯享版：窗口左上角显示加密端口（供对方配对时填写），不提供任何网页地址
      dom.lanUrlText.textContent = '加密端口 ' + (health.http_port || '');
      dom.lanUrlChip.title = '点击复制本机配对地址';
    } else {
      var lanUrl = health.lan_url || '';
      if (lanUrl) {
        dom.lanUrlText.textContent = lanUrl.replace(/^https?:\/\//, '');
        dom.lanUrlChip.title = '点击复制本机地址并告诉对方（隐私模式下对方需手动添加此地址）：' + lanUrl;
      } else {
        dom.lanUrlText.textContent = '127.0.0.1:' + (health.http_port || '');
        dom.lanUrlChip.title = '未探测到局域网地址，点击复制本机地址';
      }
    }
    setClipboardEnabled(!!health.auto_clipboard_sync);
    dom.clipboardToggle.disabled = false;
  }

  function copyLanUrl() {
    if (!state.health) return;
    if (IS_PRO) {
      var addr = proLocalAddr();
      copyText(addr).then(function (ok) {
        showToast(ok ? ('已复制本机配对地址：' + addr) : '复制失败，请手动记录', ok ? 'success' : 'error', 2200);
      });
      return;
    }
    var url = state.health.lan_url || ('http://127.0.0.1:' + (state.health.http_port || 18080));
    copyText(url).then(function (ok) {
      showToast(ok ? ('已复制局域网地址：' + url) : '复制失败，请手动复制地址栏', ok ? 'success' : 'error', 2200);
    });
  }

  function startApp() {
    var already = state.started;
    state.started = true;
    if (already) {
      return refreshAll(true).then(function () {
        connectSSE();
        if (IS_PRO) refreshProInfo();
      });
    }
    return refreshAll(true).then(function () {
      connectSSE();
      renderAll(true);
      if (IS_PRO) refreshProInfo();
      if (dom.messageInput) dom.messageInput.focus();
    }).catch(function (err) {
      handleErr(err);
    });
  }

  /* 启动错误提示层：即使服务未响应或浏览器过旧，也要给出可见原因和出口提示，
     不再无声地停在「加载中…/正在连接…」让人以为程序卡死。 */
  function showBootError(title, desc) {
    var overlay = document.getElementById('boot-overlay');
    if (!overlay) return;
    var t = document.getElementById('boot-overlay-title');
    var d = document.getElementById('boot-overlay-desc');
    if (t && title) t.textContent = title;
    if (d && desc) d.textContent = desc;
    overlay.classList.remove('hidden');
    try { setSSE('offline'); } catch (e) { /* 忽略 */ }
  }

  function hideBootError() {
    var overlay = document.getElementById('boot-overlay');
    if (overlay) overlay.classList.add('hidden');
  }

  // 带超时的健康检查：fetch 本身没有超时，服务假死时会永远停在「正在连接…」
  function fetchHealthOnce(timeoutMs) {
    return new Promise(function (resolve, reject) {
      var controller = window.AbortController ? new AbortController() : null;
      var settled = false;
      var timer = window.setTimeout(function () {
        if (settled) return;
        settled = true;
        if (controller) { try { controller.abort(); } catch (e) { /* 忽略 */ } }
        reject(new Error('连接本机服务超时'));
      }, timeoutMs || 6000);
      var init = controller ? { signal: controller.signal } : {};
      fetch('/api/health', init).then(function (res) {
        return res.text().then(function (text) {
          var data = null;
          try { data = text ? JSON.parse(text) : null; } catch (e) { data = null; }
          if (settled) return;
          settled = true;
          window.clearTimeout(timer);
          if (!data || !data.device_id) { reject(new Error('本机服务返回了异常响应')); return; }
          resolve(data);
        });
      }, function () {
        if (settled) return;
        settled = true;
        window.clearTimeout(timer);
        reject(new Error('无法连接本机服务'));
      });
    });
  }

  function loadHealthWithRetry() {
    var attempt = 0;
    function once() {
      attempt++;
      return fetchHealthOnce(6000).catch(function (err) {
        if (attempt >= 2) throw err;
        return new Promise(function (resolve) { window.setTimeout(resolve, 800); }).then(once);
      });
    }
    return once();
  }

  function boot() {
    // 极旧的 IE / 旧内核浏览器缺少基础 API；不做检测会永远停在静态页面且按钮全部无效
    var missing = [];
    if (!window.fetch) missing.push('fetch');
    if (!window.Promise) missing.push('Promise');
    if (!window.URLSearchParams) missing.push('URLSearchParams');
    if (!window.EventSource) missing.push('EventSource');
    if (missing.length) {
      showBootError('当前浏览器版本过低', '无法运行 LanDrop 界面（缺少 ' + missing.join('、') + '）。请改用 Edge 或 Chrome 打开：' + window.location.origin + '/');
      return;
    }
    try {
      cacheDom();
      loadLocalState();
      bindEvents();
    } catch (e) {
      showBootError('界面初始化失败', (e && e.message ? e.message : String(e)) + '。可右键系统托盘里的 LanDrop 图标选择「退出 LanDrop」，然后重新启动。');
      return;
    }
    setSSE('connecting');

    // URL 里带 ?token= 时（控制台打印的免输链接），取出口令并清理地址栏
    var params = new URLSearchParams(window.location.search);
    var urlToken = params.get('token');
    if (urlToken) {
      saveToken(urlToken);
      try { window.history.replaceState(null, '', window.location.pathname); } catch (e) { /* 忽略 */ }
    }
    // 支持 ?conv=<device_id> 直接打开某个会话（刷新后仍停留在当前聊天对象）
    var convParam = params.get('conv');
    if (convParam) state.active = convParam;

    loadHealthWithRetry().then(function (health) {
      applyHealth(health);
      if (IS_PRO) {
        stripLaunchParam();
        return bootPro();
      }
      if (health.auth_required) {
        if (!state.token) { setSSE('offline'); showAuthModal(); return; }
        return verifyToken(state.token).then(function (ok) {
          if (!ok) { saveToken(''); setSSE('offline'); showAuthModal(); return; }
          hideBootError();
          return startApp();
        });
      }
      hideBootError();
      return startApp();
    }).catch(function (err) {
      var reason = err && err.message ? err.message : '无法连接本机服务';
      showBootError('无法连接本机 LanDrop 服务', reason + '。请确认 LanDrop 程序仍在运行；也可以右键系统托盘里的 LanDrop 图标选择「打开主界面」或「退出 LanDrop」，然后重新启动。');
    });

    // 周期刷新设备在线状态与时间显示（SSE 断线时也能兜底）；窗口最小化/隐藏时暂停，减少无谓占用
    window.setInterval(function () {
      if (!state.started || state.sseState !== 'online' || document.hidden) return;
      loadPeers().catch(function () { /* 忽略 */ });
    }, 20000);

    window.setInterval(function () {
      if (!state.started || document.hidden) return;
      renderConvList();
    }, 30000);
  }

  /* ============================== 设置（精简版：保存目录 / 缓存目录 / 清理缓存） ============================== */

  function loadSettings() {
    return api('/api/settings');
  }

  function setSettingsError(text) {
    if (!dom.settingsError) return;
    dom.settingsError.textContent = text || '';
    dom.settingsError.classList.toggle('hidden', !text);
  }

  function openSettings() {
    if (!dom.settingsModal) return;
    setSettingsError('');
    setProMsg('pro-pwd-msg', '');
    dom.settingsModal.classList.remove('hidden');
    if (IS_PRO) refreshProInfo();
    loadSettings().then(fillSettings).catch(function (err) {
      handleErr(err);
      setSettingsError(err && err.message ? err.message : '无法读取设置');
    });
  }

  function closeSettings() {
    if (!dom.settingsModal) return;
    dom.settingsModal.classList.add('hidden');
    setSettingsError('');
  }

  function fillSettings(data) {
    if (!data) return;
    state.settings = data;
    if (dom.setDownloadDir) dom.setDownloadDir.value = data.download_dir || '';
    if (dom.setCacheDir) dom.setCacheDir.value = data.cache_dir || '';
    if (!dom.settingsUsage) return;
    var u = data.usage || {};
    var rows = [
      ['保存目录', fmtSize(u.download_bytes) + (u.download_files ? ' · ' + u.download_files + ' 个文件' : '')],
      ['缓存目录', fmtSize(u.cache_bytes) + (u.cache_files ? ' · ' + u.cache_files + ' 个文件' : '')],
      ['数据目录（不含缓存）', fmtSize(u.data_bytes) + ' · 日志 ' + fmtSize(u.log_bytes || 0)]
    ];
    if (u.total_bytes) rows.push(['磁盘可用', fmtSize(u.free_bytes) + ' / ' + fmtSize(u.total_bytes)]);
    var html = rows.map(function (r) {
      return '<div class="usage-row"><span>' + esc(r[0]) + '</span><b>' + esc(r[1]) + '</b></div>';
    }).join('');
    html += '<div class="usage-path" title="' + esc(data.data_dir || '') + '">数据目录：' + esc(data.data_dir || '') + '</div>';
    dom.settingsUsage.innerHTML = html;
  }

  function saveSettings(e) {
    if (e) e.preventDefault();
    setSettingsError('');
    var payload = {
      download_dir: dom.setDownloadDir ? dom.setDownloadDir.value.trim() : '',
      cache_dir: dom.setCacheDir ? dom.setCacheDir.value.trim() : ''
    };
    if (!payload.download_dir || !payload.cache_dir) {
      setSettingsError('保存目录与缓存目录都不能为空');
      return;
    }
    dom.settingsSaveBtn.disabled = true;
    dom.settingsSaveBtn.textContent = '保存中…';
    api('/api/settings', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload)
    }).then(function (data) {
      fillSettings(data);
      closeSettings();
      showToast('设置已保存并立即生效', 'success', 2000);
    }).catch(function (err) {
      if (err && !err.unauthorized) setSettingsError(err.message || '保存失败');
      else handleErr(err);
    }).then(function () {
      dom.settingsSaveBtn.disabled = false;
      dom.settingsSaveBtn.textContent = '保存设置';
    });
  }

  function clearCacheNow() {
    if (!window.confirm('清理缓存？\n\n将删除聊天窗口的浏览器缓存与过期的上传临时文件（浏览器会自动重建缓存）。\n已接收的文件与聊天记录不受影响。')) return;
    dom.clearCacheBtn.disabled = true;
    var old = dom.clearCacheBtn.textContent;
    dom.clearCacheBtn.textContent = '清理中…';
    api('/api/settings/clear-cache', { method: 'POST' }).then(function (data) {
      var freed = data && data.freed_bytes ? fmtSize(data.freed_bytes) : '0 B';
      showToast('缓存已清理，释放 ' + freed, 'success', 2400);
      return loadSettings().then(fillSettings);
    }).catch(function (err) {
      if (err && !err.unauthorized) setSettingsError(err.message || '清理失败');
      else handleErr(err);
    }).then(function () {
      dom.clearCacheBtn.disabled = false;
      dom.clearCacheBtn.textContent = old || '清理缓存';
    });
  }

  function openFolder(which) {
    api('/api/settings/open-folder', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ which: which })
    }).catch(handleErr);
  }

  /* ============================== DOM 缓存与事件绑定 ============================== */

  function cacheDom() {
    dom.meAvatar = $('me-avatar');
    dom.localDeviceName = $('local-device-name');
    dom.lanUrlChip = $('lan-url-chip');
    dom.lanUrlText = $('lan-url-text');
    dom.sseChip = $('sse-status-chip');
    dom.sseDot = $('sse-dot');
    dom.sseStatusText = $('sse-status-text');
    dom.peerCountBadge = $('peer-count-badge');
    dom.toggleManualPeerBtn = $('toggle-manual-peer-btn');
    dom.refreshPeersBtn = $('refresh-peers-btn');
    dom.exitAppBtn = $('exit-app-btn');
    dom.exitOverlay = $('exit-overlay');
    dom.bootOverlay = $('boot-overlay');
    dom.bootRetryBtn = $('boot-retry-btn');
    dom.manualPeerForm = $('manual-peer-form');
    dom.manualPeerIp = $('manual-peer-ip');
    dom.manualPeerPort = $('manual-peer-port');
    dom.cancelManualPeerBtn = $('cancel-manual-peer-btn');
    dom.submitManualPeerBtn = $('submit-manual-peer-btn');
    dom.convList = $('conv-list');
    dom.clipboardToggle = $('clipboard-toggle');
    dom.pushClipboardBtn = $('push-clipboard-btn');
    dom.chatPanel = $('chat-panel');
    dom.chatAvatar = $('chat-avatar');
    dom.chatTitle = $('chat-title');
    dom.chatSubtitle = $('chat-subtitle');
    dom.sendFileBtn = $('send-file-btn');
    dom.clearConvBtn = $('clear-conv-btn');
    dom.feed = $('messages-feed');
    dom.transferPanel = $('transfer-panel');
    dom.attachBtn = $('attach-btn');
    dom.sendImageBtn = $('send-image-btn');
    dom.composerHint = $('composer-hint');
    dom.charCount = $('message-char-count');
    dom.messageInput = $('message-input');
    dom.sendBtn = $('send-message-btn');
    dom.dropOverlay = $('drop-overlay');
    dom.dropHint = $('drop-hint');
    dom.fileInput = $('file-input');
    dom.imageInput = $('image-input');
    dom.imageViewer = $('image-viewer');
    dom.viewerImg = $('viewer-img');
    dom.viewerName = $('viewer-name');
    dom.viewerDownload = $('viewer-download');
    dom.viewerCloseBtn = $('viewer-close-btn');
    dom.authModal = $('auth-modal');
    dom.authForm = $('auth-form');
    dom.pinInput = $('pin-input');
    dom.authError = $('auth-error');
    dom.authSubmitBtn = $('auth-submit-btn');
    dom.toastContainer = $('toast-container');
    dom.settingsBtn = $('settings-btn');
    dom.settingsModal = $('settings-modal');
    dom.settingsForm = $('settings-form');
    dom.settingsCloseBtn = $('settings-close-btn');
    dom.settingsCancelBtn = $('settings-cancel-btn');
    dom.settingsSaveBtn = $('settings-save-btn');
    dom.settingsError = $('settings-error');
    dom.settingsUsage = $('settings-usage');
    dom.setDownloadDir = $('set-download-dir');
    dom.setCacheDir = $('set-cache-dir');
    dom.openDownloadDirBtn = $('open-download-dir-btn');
    dom.openCacheDirBtn = $('open-cache-dir-btn');
    dom.clearCacheBtn = $('clear-cache-btn');
    // 纯享版专属 DOM（简洁版页面中不存在对应节点时返回 null，相关逻辑不会执行）
    dom.footHint = $('foot-hint');
    dom.lockBtn = $('lock-btn');
    dom.lockScreen = $('lock-screen');
    dom.lockTitle = $('lock-title');
    dom.lockDesc = $('lock-desc');
    dom.lockSetupForm = $('lock-setup-form');
    dom.lockNewPwd = $('lock-new-pwd');
    dom.lockNewPwd2 = $('lock-new-pwd2');
    dom.lockSetupError = $('lock-setup-error');
    dom.lockSetupBtn = $('lock-setup-btn');
    dom.lockLoginForm = $('lock-login-form');
    dom.lockPwd = $('lock-pwd');
    dom.lockLoginError = $('lock-login-error');
    dom.lockLoginBtn = $('lock-login-btn');
    dom.lockFingerprint = $('lock-fingerprint');
    dom.lockExitBtn = $('lock-exit-btn');
    dom.pairModal = $('pair-modal');
    dom.pairCloseBtn = $('pair-close-btn');
    dom.pairLocalAddr = $('pair-local-addr');
    dom.pairLocalFp = $('pair-local-fp');
    dom.pairCodeBox = $('pair-code-box');
    dom.pairCode = $('pair-code');
    dom.pairCountdown = $('pair-countdown');
    dom.pairStartBtn = $('pair-start-btn');
    dom.pairCancelBtn = $('pair-cancel-btn');
    dom.pairConnectForm = $('pair-connect-form');
    dom.pairPeerAddr = $('pair-peer-addr');
    dom.pairPeerCode = $('pair-peer-code');
    dom.pairMsg = $('pair-msg');
    dom.pairConnectBtn = $('pair-connect-btn');
    dom.proSettingsSection = $('pro-settings-section');
    dom.proPasswordForm = $('pro-password-form');
    dom.proCurPwd = $('pro-cur-pwd');
    dom.proNewPwd = $('pro-new-pwd');
    dom.proNewPwd2 = $('pro-new-pwd2');
    dom.proPwdMsg = $('pro-pwd-msg');
    dom.proPwdSaveBtn = $('pro-pwd-save-btn');
    dom.proAutoLockForm = $('pro-autolock-form');
    dom.proAutoLockInput = $('pro-autolock-input');
    dom.proAutoLockSaveBtn = $('pro-autolock-save-btn');
    dom.proTrustedList = $('pro-trusted-list');
  }

  function bindEvents() {
    dom.lanUrlChip.addEventListener('click', copyLanUrl);

    // 「退出程序」与「设置」仅在本机页面（回环地址）显示，避免远程设备误关服务或改动本机目录
    var host = window.location.hostname;
    var isLocalHost = host === '127.0.0.1' || host === 'localhost' || host === '::1' || host === '[::1]';
    if (dom.exitAppBtn) {
      if (isLocalHost) dom.exitAppBtn.classList.remove('hidden');
      dom.exitAppBtn.addEventListener('click', exitApp);
    }
    if (dom.settingsBtn) {
      if (isLocalHost) dom.settingsBtn.classList.remove('hidden');
      else dom.settingsBtn.classList.add('hidden');
      dom.settingsBtn.addEventListener('click', openSettings);
    }
    if (dom.settingsForm) dom.settingsForm.addEventListener('submit', saveSettings);
    if (dom.settingsCloseBtn) dom.settingsCloseBtn.addEventListener('click', closeSettings);
    if (dom.settingsCancelBtn) dom.settingsCancelBtn.addEventListener('click', closeSettings);
    if (dom.settingsModal) dom.settingsModal.addEventListener('click', function (e) {
      if (e.target === dom.settingsModal) closeSettings();
    });
    if (dom.openDownloadDirBtn) dom.openDownloadDirBtn.addEventListener('click', function () { openFolder('downloads'); });
    if (dom.openCacheDirBtn) dom.openCacheDirBtn.addEventListener('click', function () { openFolder('cache'); });
    if (dom.clearCacheBtn) dom.clearCacheBtn.addEventListener('click', clearCacheNow);

    if (dom.bootRetryBtn) {
      dom.bootRetryBtn.addEventListener('click', function () {
        hideBootError();
        window.location.reload();
      });
    }

    // 启动阶段的脚本异常不要静默吞掉：直接显示可见的错误层，方便定位而不是以为「卡死」
    window.addEventListener('error', function (ev) {
      if (state.started) return;
      showBootError('界面脚本出错', (ev && ev.message ? ev.message + '（' + (ev.filename || '') + ':' + (ev.lineno || 0) + '）' : '未知脚本错误') + '。点击「重试连接」刷新页面。');
    });
    window.addEventListener('unhandledrejection', function (ev) {
      if (state.started) return;
      var reason = ev && ev.reason;
      showBootError('界面初始化失败', (reason && reason.message ? reason.message : String(reason || '未知错误')) + '。点击「重试连接」刷新页面，或从系统托盘菜单退出后重新启动。');
    });

    dom.toggleManualPeerBtn.addEventListener('click', function () {
      if (IS_PRO) { openPairModal(); return; }
      if (dom.manualPeerForm.classList.contains('hidden')) showManualPeerForm();
      else hideManualPeerForm();
    });
    bindProEvents();
    dom.cancelManualPeerBtn.addEventListener('click', hideManualPeerForm);
    dom.manualPeerForm.addEventListener('submit', submitManualPeer);

    dom.refreshPeersBtn.addEventListener('click', function () {
      if (dom.refreshPeersBtn.classList.contains('spin')) return;
      dom.refreshPeersBtn.classList.add('spin');
      loadPeers().then(function () {
        renderFeed(false);
        showToast('设备列表已刷新', 'info', 1500);
      }).catch(handleErr).then(function () {
        window.setTimeout(function () { dom.refreshPeersBtn.classList.remove('spin'); }, 350);
      });
    });

    dom.convList.addEventListener('click', function (e) {
      var btn = e.target.closest ? e.target.closest('.conv-item') : null;
      if (!btn) return;
      selectConv(btn.getAttribute('data-conv'));
    });

    dom.clipboardToggle.addEventListener('change', function () {
      var want = !!dom.clipboardToggle.checked;
      api('/api/clipboard/toggle', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ enabled: want })
      }).then(function (data) {
        var enabled = !!(data && data.auto_clipboard_sync);
        setClipboardEnabled(enabled);
        showToast(enabled ? '已开启自动同步剪贴板' : '已关闭自动同步剪贴板', 'info', 1800);
      }).catch(function (err) {
        setClipboardEnabled(!want);
        handleErr(err);
      });
    });

    dom.pushClipboardBtn.addEventListener('click', pushClipboard);

    dom.attachBtn.addEventListener('click', function () { dom.fileInput.click(); });
    dom.sendFileBtn.addEventListener('click', function () { dom.fileInput.click(); });
    dom.fileInput.addEventListener('change', function () {
      var files = dom.fileInput.files;
      if (files && files.length) uploadFiles(files);
      dom.fileInput.value = '';
    });

    if (dom.clearConvBtn) dom.clearConvBtn.addEventListener('click', clearConversation);
    if (dom.sendImageBtn) dom.sendImageBtn.addEventListener('click', function () { dom.imageInput.click(); });
    if (dom.imageInput) dom.imageInput.addEventListener('change', function () {
      var files = dom.imageInput.files;
      if (files && files.length) uploadFiles(files);
      dom.imageInput.value = '';
    });
    document.addEventListener('paste', handlePasteFiles);

    if (dom.viewerCloseBtn) dom.viewerCloseBtn.addEventListener('click', closeViewer);
    if (dom.imageViewer) dom.imageViewer.addEventListener('click', function (e) {
      // 点击遮罩或关闭按钮关闭；点击图片本身不关闭
      if (e.target === dom.imageViewer || e.target === dom.viewerCloseBtn) closeViewer();
    });
    document.addEventListener('keydown', function (e) {
      if (e.key !== 'Escape') return;
      if (state.viewerFileId) closeViewer();
      else if (dom.settingsModal && !dom.settingsModal.classList.contains('hidden')) closeSettings();
      else if (dom.pairModal && !dom.pairModal.classList.contains('hidden')) closePairModal();
    });

    dom.messageInput.addEventListener('input', function () {
      autoResize();
      updateComposerState();
    });
    dom.messageInput.addEventListener('keydown', function (e) {
      if (e.key === 'Enter' && !e.shiftKey && !e.isComposing && e.keyCode !== 229) {
        e.preventDefault();
        sendMessage();
      }
    });
    dom.sendBtn.addEventListener('click', sendMessage);

    dom.feed.addEventListener('click', function (e) {
      var del = e.target.closest ? e.target.closest('[data-del-file]') : null;
      if (del) {
        e.preventDefault();
        deleteFile(del.getAttribute('data-del-file'));
        return;
      }
      var delMsg = e.target.closest ? e.target.closest('[data-del-msg]') : null;
      if (delMsg) {
        e.preventDefault();
        deleteMessage(delMsg.getAttribute('data-del-msg'));
        return;
      }
      var preview = e.target.closest ? e.target.closest('[data-preview-file]') : null;
      if (preview) {
        e.preventDefault();
        var pf = state.files.get(preview.getAttribute('data-preview-file'));
        if (pf) openViewer(pf);
        return;
      }
      var bubble = e.target.closest ? e.target.closest('[data-copy-msg]') : null;
      if (bubble) {
        var msg = state.messages.get(bubble.getAttribute('data-copy-msg'));
        if (!msg) return;
        copyText(msg.content).then(function (ok) {
          showToast(ok ? '已复制到剪贴板' : '复制失败，请手动选择文字复制', ok ? 'success' : 'error', 1600);
        });
      }
    });

    // 拖拽文件到聊天区发送
    window.addEventListener('dragenter', function (e) {
      if (!dragHasFiles(e)) return;
      e.preventDefault();
      dragDepth++;
      dom.dropOverlay.classList.add('show');
    });
    window.addEventListener('dragover', function (e) {
      if (!dragHasFiles(e)) return;
      e.preventDefault();
      if (e.dataTransfer) e.dataTransfer.dropEffect = 'copy';
    });
    window.addEventListener('dragleave', function (e) {
      if (!dragHasFiles(e)) return;
      dragDepth = Math.max(0, dragDepth - 1);
      if (dragDepth === 0) dom.dropOverlay.classList.remove('show');
    });
    window.addEventListener('drop', function (e) {
      if (!dragHasFiles(e)) return;
      e.preventDefault();
      dragDepth = 0;
      dom.dropOverlay.classList.remove('show');
      var files = e.dataTransfer && e.dataTransfer.files;
      if (files && files.length) uploadFiles(files);
    });

    dom.authForm.addEventListener('submit', submitPin);

    // 回到窗口时清除当前会话未读角标
    function clearActiveUnread() {
      if (document.hidden) return;
      if (state.unread[state.active]) {
        state.unread[state.active] = 0;
        renderConvList();
      }
    }
    window.addEventListener('focus', clearActiveUnread);
    document.addEventListener('visibilitychange', clearActiveUnread);
  }

  function bindProEvents() {
    // 纯享版锁屏
    if (dom.lockSetupForm) dom.lockSetupForm.addEventListener('submit', submitLockSetup);
    if (dom.lockLoginForm) dom.lockLoginForm.addEventListener('submit', submitLockLogin);
    if (dom.lockExitBtn) dom.lockExitBtn.addEventListener('click', exitApp);
    if (dom.lockBtn) dom.lockBtn.addEventListener('click', lockNow);

    // 配对弹窗
    if (dom.pairCloseBtn) dom.pairCloseBtn.addEventListener('click', closePairModal);
    if (dom.pairModal) dom.pairModal.addEventListener('click', function (e) {
      if (e.target === dom.pairModal) closePairModal();
    });
    if (dom.pairStartBtn) dom.pairStartBtn.addEventListener('click', startPairing);
    if (dom.pairCancelBtn) dom.pairCancelBtn.addEventListener('click', cancelPairing);
    if (dom.pairConnectForm) dom.pairConnectForm.addEventListener('submit', connectPair);
    if (dom.pairPeerCode) dom.pairPeerCode.addEventListener('input', function () {
      var v = String(dom.pairPeerCode.value || '').replace(/\D/g, '').slice(0, 6);
      if (v !== dom.pairPeerCode.value) dom.pairPeerCode.value = v;
    });

    // 安全设置
    if (dom.proPasswordForm) dom.proPasswordForm.addEventListener('submit', submitProPassword);
    if (dom.proAutoLockForm) dom.proAutoLockForm.addEventListener('submit', submitAutoLock);
    if (dom.proTrustedList) dom.proTrustedList.addEventListener('click', function (e) {
      var btn = e.target.closest ? e.target.closest('[data-remove-trusted]') : null;
      if (!btn) return;
      removeTrusted(btn.getAttribute('data-remove-trusted'), btn.getAttribute('data-trusted-name'));
    });
  }

  function dragHasFiles(e) {
    if (!state.started || state.exited) return false;
    var dt = e.dataTransfer;
    if (!dt) return false;
    var types = dt.types;
    if (!types) return false;
    for (var i = 0; i < types.length; i++) {
      if (String(types[i]).toLowerCase() === 'files') return true;
    }
    return false;
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', boot);
  } else {
    boot();
  }
})();
