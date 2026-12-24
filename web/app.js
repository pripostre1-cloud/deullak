'use strict';
/* 원격 데스크톱 뷰어
 * - 영상: WebSocket으로 H.264(Annex-B) 패킷을 받아 WebCodecs VideoDecoder로 하드웨어 디코딩 → canvas
 *         (WebCodecs를 못 쓰는 환경에서는 JPEG)
 * - 입력: 마우스/키보드/휠/터치를 JSON 메시지로 호스트에 전달
 */

const $ = (s) => document.querySelector(s);

// 화면 언어: 주소의 ?lang=ko|en, 없으면 브라우저 언어 (한국어면 한국어, 아니면 영어)
const LANG = (() => {
  const q = new URLSearchParams(location.search).get('lang');
  if (q === 'ko' || q === 'en') return q;
  return (navigator.language || '').toLowerCase().startsWith('ko') ? 'ko' : 'en';
})();
const T = (ko, en) => (LANG === 'ko' ? ko : en);

// index.html의 고정 문구: 영어면 data-en(글자), data-en-title, data-en-ph(placeholder), data-en-label(aria-label)로
(function applyLang() {
  document.documentElement.lang = LANG;
  if (LANG === 'ko') return;
  document.title = 'Deullak';
  for (const e of document.querySelectorAll('[data-en]')) e.textContent = e.dataset.en;
  for (const e of document.querySelectorAll('[data-en-title]')) e.title = e.dataset.enTitle;
  for (const e of document.querySelectorAll('[data-en-ph]')) e.placeholder = e.dataset.enPh;
  for (const e of document.querySelectorAll('[data-en-label]')) e.setAttribute('aria-label', e.dataset.enLabel);
})();
const HDR = 14; // kind(1) flags(1) seq(4) captureMs(8)
const MISSING_AFTER = 2500; // 다중 모니터에서 이 시간(ms) 동안 프레임이 없으면 안내 표시
const L = globalThis.DeullakLayout;

const store = {
  get(k, d) { try { const v = localStorage.getItem(k); return v === null ? d : JSON.parse(v); } catch { return d; } },
  set(k, v) { try { localStorage.setItem(k, JSON.stringify(v)); } catch { /* 저장 불가 환경 */ } },
  del(k) { try { localStorage.removeItem(k); } catch { /* 무시 */ } },
};

const hasWebCodecs = typeof VideoDecoder === 'function' && typeof EncodedVideoChunk === 'function';
// 호스트와 같은 PC에서 접속하면 재생한 소리가 다시 캡처돼 메아리가 생기므로 소리를 기본으로 끈다.
const isLoopback = ['localhost', '127.0.0.1', '[::1]'].includes(location.hostname);

const state = {
  ws: null,
  token: store.get('token', null),
  pw: null,
  remember: true,
  authed: false,
  streaming: false,
  kicked: false,
  authFailed: false,
  retry: 0,
  retryTimer: 0,
  host: '',
  hostMulti: false,
  encoders: [],
  monitors: [],
  activeMonitors: [],
  prevSinglePref: null,
  startedStream: null,
  startedCodec: null, // 마지막 start의 코덱
  hinted: [], // 이 호스트에서 지난번에 본 모니터 목록 (접속 직후 새 목록이 오기 전에만 쓴다)
  multiFallback: false,
  multiCodec: null, // 고른 코덱으로는 여러 대를 풀지 못해 이번 연결 동안 대신 쓰는 코덱
  multiLayout: null,
  video: { w: 0, h: 0, codec: 'h264', encoder: '', monitor: 0 },
  fit: null,
  audioAvail: false,
  audioMode: 'off',
  settings: Object.assign({
    fps: 60, bitrate: 20, scale: 1, monitor: -1, monitorPrefs: {}, monitorHints: {}, mouse: 'abs', stats: true, audio: !isLoopback,
    codec: 'auto', transport: 'tcp',
    display: '', // 원격 PC 해상도: '' = 원래대로, 'fit' = 이 기기에 맞춤, '1920x1080' 등
    syskeys: true, // 전체화면에서 Win, Alt+Tab 같은 시스템 키를 원격으로 보내기
  },
    store.get('settings', {})),
  cursor: { x: 0, y: 0, v: false, m: null },
};

// --- 요소 ---
const loginEl = $('#login'), stageEl = $('#stage'), viewportEl = $('#viewport');
const canvas = $('#screen'), multiStageEl = $('#multi-stage'), zoomResetBtn = $('#btn-zoom-reset');
const ctx = canvas.getContext('2d', { alpha: false, desynchronized: true });
const toolbar = $('#toolbar'), statsEl = $('#stats'), toastEl = $('#toast'), cursorEl = $('#remote-cursor');

function hostKey() {
  return state.host || location.host || 'default';
}

function dedupMonitors() {
  return L.dedupValidMonitors(state.monitors);
}

function effectiveMonitorPref() {
  const map = state.settings.monitorPrefs;
  const raw = map && typeof map === 'object' ? map[hostKey()] : null;
  if (raw && typeof raw === 'object') return L.MonitorPref.fromJson(raw);
  return L.MonitorPref.fromLegacyIndex(state.settings.monitor, state.monitors);
}

function resolveActiveMonitors(pref) {
  if (!state.monitors.length) return [];
  if (!state.hostMulti || state.multiFallback) {
    if (pref.mode === 'single' && pref.rawMode === null) return pref.reconcile(state.monitors);
    return L.MonitorPref.followPrimary().reconcile(state.monitors);
  }
  return pref.reconcile(state.monitors);
}

function isMultiActive() {
  return state.hostMulti && !state.multiFallback && state.activeMonitors.length >= 2;
}

/** 지금 쓰는 모니터 목록. 접속 직후 호스트의 목록이 오기 전에는 지난번에 본 목록 */
function viewMonitors() {
  return state.monitors.length ? state.monitors : state.hinted;
}

/** 번호가 가리키는 장치 (목록의 순서가 바뀌어도 같은 모니터를 알아보는 데 쓴다) */
function monitorKeyOf(index) {
  const list = viewMonitors();
  const m = list.find((x) => x.index === index);
  return m ? L.keyIn(m, list).toLowerCase() : `#${index}`;
}

/** 그 장치의 id (video의 id와 견준다). 없으면 '' */
function monitorDeviceOf(index) {
  const m = viewMonitors().find((x) => x.index === index);
  return m ? m.id.trim().toLowerCase() : '';
}

/** 호스트에 보낼 id. 같은 id가 둘이면 호스트가 다른 쪽을 고를 수 있으므로 하나뿐일 때만 */
function monitorIdOf(index) {
  const list = viewMonitors();
  const m = list.find((x) => x.index === index);
  const id = m ? m.id.trim() : '';
  return id && list.filter((x) => x.id.trim().toLowerCase() === id.toLowerCase()).length === 1 ? id : null;
}

function saveMonitorHintIfPref() {
  const prefs = state.settings.monitorPrefs;
  if (!prefs || typeof prefs !== 'object' || !prefs[hostKey()] || !state.monitors.length) return;
  if (!state.settings.monitorHints || typeof state.settings.monitorHints !== 'object') {
    state.settings.monitorHints = {};
  }
  state.settings.monitorHints[hostKey()] = state.monitors.map((m) => ({
    index: m.index,
    id: m.id || '',
    name: m.name || '',
    left: m.left,
    top: m.top,
    width: m.width,
    height: m.height,
    primary: !!m.primary,
    scale: m.scale || 1,
  }));
  store.set('settings', state.settings);
}

function sameStartSpec(a, b) {
  if (a.kind !== b.kind) return false;
  if (a.kind === 'single') return a.monitor === b.monitor;
  return a.streams.length === b.streams.length && a.streams.every((x, i) => {
    const y = b.streams[i];
    return x.m === y.m && x.key === y.key && x.fit[0] === y.fit[0] && x.fit[1] === y.fit[1];
  });
}

/** 호스트의 목록이 오기 전에 바로 여러 대로 시작할 수 있으면 그 번호들 (지난번 목록 기준, 달라졌으면 목록을 받고 다시 시작한다) */
function hintedActive() {
  if (!state.hostMulti || !state.hinted.length) return [];
  const active = effectiveMonitorPref().reconcile(state.hinted);
  return active.length >= 2 && active.every(monitorIdOf) ? active : [];
}

/** 한 대 보기로 n을 받은 호스트가 지금 보여 주는 번호 (host stream.rs와 같은 규칙: 없는 번호면 주 모니터) */
function hostSingleIndex(n) {
  const list = state.monitors;
  if (n >= 0 && n < list.length) return n;
  return (list.find((x) => x.primary) || list[0]).index;
}

function computeStartSpec(selected, fit) {
  if (state.hostMulti && !state.multiFallback && selected.length >= 2) {
    const fits = fit ? L.fitSizes(viewMonitors(), selected, fit[0], fit[1]) : [];
    const sized = fits.length === selected.length ? fits : selected.map((m) => [m, 0, 0]);
    return { kind: 'multi', streams: sized.map(([m, w, h]) => ({ m, id: monitorIdOf(m), key: monitorKeyOf(m), fit: [w, h] })) };
  }
  return { kind: 'single', monitor: selected.length ? selected[0] : state.settings.monitor };
}

/** 볼 모니터를 정한다: 이 보기에서 안 쓰는 디코더를 닫고 칸을 다시 놓는다 */
function setActiveMonitors(active) {
  state.activeMonitors = active;
  if (isMultiActive()) {
    vdec.reset();
    ctx.fillRect(0, 0, canvas.width, canvas.height); // 나중에 한 대 보기로 돌아왔을 때 옛 화면이 비치지 않게 (기본 색 = 검정)
  } else {
    multiDec.reset();
    viewZoom.reset();
  }
  layout();
}

function applyUserMonitorPref(pref, rememberPrevSingle = false) {
  if (rememberPrevSingle) {
    const cur = effectiveMonitorPref();
    if (cur.mode === 'single' && cur.rawMode === null) state.prevSinglePref = cur;
  }
  state.multiFallback = false;
  const active = resolveActiveMonitors(pref);
  if (!state.settings.monitorPrefs || typeof state.settings.monitorPrefs !== 'object') {
    state.settings.monitorPrefs = {};
  }
  state.settings.monitorPrefs[hostKey()] = pref.toJson();
  state.settings.monitor = (pref.mode === 'single' && pref.selected.length > 0 && active.length) ? active[0] : -1;
  if (pref.mode === 'single' && pref.rawMode === null) state.prevSinglePref = pref;
  store.set('settings', state.settings);
  saveMonitorHintIfPref();
  setActiveMonitors(active);
  fillMonitors();
  if (state.streaming) startStream();
}

function send(obj) {
  const ws = state.ws;
  if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(obj));
}

// ===================================================================
// 화면 전환 / 알림
// ===================================================================
let toastTimer = 0;
function toast(msg, ms = 2500) {
  toastEl.textContent = msg;
  toastEl.hidden = false;
  clearTimeout(toastTimer);
  if (ms > 0) toastTimer = setTimeout(() => { toastEl.hidden = true; }, ms);
}
function hideToast() { clearTimeout(toastTimer); toastEl.hidden = true; }

/** 원격 PC에 켜진 모니터가 하나도 없다는 안내. 영상이 오면 지운다 */
const noDisplay = {
  el: $('#no-display'),
  timer: 0,
  show() {
    clearTimeout(this.timer);
    this.el.hidden = false;
    hideToast(); // 호스트가 예전 뷰어를 위해 앞서 보낸 알림
    if (!isMultiActive()) ctx.fillRect(0, 0, canvas.width, canvas.height); // 안내를 지운 뒤에 옛 화면이 비치지 않게
  },
  hide() {
    clearTimeout(this.timer);
    this.el.hidden = true;
  },
  /** 모니터가 돌아왔다: 곧 영상이 온다. 안 오면 이 안내는 틀린 말이 되므로 조금 뒤에 지운다 */
  back() {
    clearTimeout(this.timer);
    this.timer = setTimeout(() => this.hide(), 2000);
  },
};

function showLogin(error = '') {
  state.streaming = false;
  sysKeys.apply(); // 로그인 화면에서는 뷰어 프로그램이 키를 가로채지 않게
  if (document.pointerLockElement) document.exitPointerLock();
  stageEl.hidden = true;
  loginEl.hidden = false;
  $('#login-error').textContent = error;
  $('#login-btn').disabled = false;
  $('#login-btn').textContent = T('접속', 'Connect');
  $('#pw').focus();
}

function showStage() {
  loginEl.hidden = true;
  stageEl.hidden = false;
  state.streaming = true;
  sysKeys.apply();
  $('#host-name').textContent = state.host;
  syncToolbar();
  layout();
  canvas.focus();
}

// ===================================================================
// 연결
// ===================================================================
function connect() {
  clearTimeout(state.retryTimer);
  ach.stop();
  state.kicked = false;
  state.authFailed = false;
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
  const ws = new WebSocket(`${proto}//${location.host}/ws`);
  ws.binaryType = 'arraybuffer';
  state.ws = ws;
  ws.onopen = () => {
    ws.send(JSON.stringify({ t: 'auth', lang: LANG, ach: true, token: state.token || undefined, pw: state.pw || undefined }));
  };
  ws.onmessage = (ev) => {
    if (typeof ev.data === 'string') {
      try { onJson(JSON.parse(ev.data)); } catch (e) { console.warn(e); }
    } else {
      onBinary(ev.data);
    }
  };
  ws.onclose = () => onClose(ws);
}

function onClose(ws) {
  if (ws !== state.ws) return;
  state.ws = null;
  state.fit = null;
  noDisplay.hide();
  ach.stop();
  stopWT();
  order.reset();
  vdec.reset();
  if (state.authed && !state.kicked && !state.authFailed) {
    multiDec.pause(); // 다시 이어질 때까지 마지막 화면을 그대로 둔다 (한 대 보기와 같게)
  } else {
    multiDec.reset();
    viewZoom.reset();
  }
  audio.reset();
  cad.reset();
  if (state.kicked) {
    state.authed = false;
    showLogin(T('다른 기기에서 접속해서 연결이 끊겼습니다.', 'Another device connected, so this connection was closed.'));
  } else if (state.authFailed) {
    state.authed = false;
    showLogin(state.authMsg);
  } else if (state.authed) {
    // 인증까지 됐던 연결이 끊김 → 자동 재연결
    const delay = Math.min(1000 * 2 ** state.retry, 10000);
    state.retry++;
    toast(T('연결이 끊겼습니다. 다시 연결하는 중…', 'Disconnected. Reconnecting…'), 0);
    state.retryTimer = setTimeout(connect, delay);
  } else {
    showLogin(T('호스트에 연결할 수 없습니다. 주소와 호스트 실행 여부를 확인하세요.', "Can't reach the host. Check the address and that the host is running."));
  }
}

function disconnect() {
  state.authed = false;
  state.fit = null;
  clearTimeout(state.retryTimer);
  send({ t: 'rel' });
  if (state.ws) { const ws = state.ws; state.ws = null; ws.close(); }
  ach.stop();
  stopWT();
  order.reset();
  vdec.reset();
  multiDec.reset();
  viewZoom.reset();
  audio.reset();
  hideToast();
  cad.reset();
  showLogin('');
}

// ===================================================================
// 원격 Ctrl+Alt+Del 상태 (auth_ok.cad / cad_status / cad_result)
// ===================================================================
const cad = {
  status: 'unsupported',
  home: false,
  parse(v) {
    if (typeof v !== 'string' || !v) return 'unsupported';
    return ['ok', 'off', 'no_policy', 'no_service', 'no_dll'].includes(v) ? v : 'unknown';
  },
  canSend() {
    // 완전히 막는 것은 옛 호스트(cad 없음)와 sas.dll 없음 두 경우만
    return this.status !== 'unsupported' && this.status !== 'no_dll';
  },
  reset() {
    this.status = 'unsupported';
    this.home = false;
    this.syncUI();
  },
  fromAuthOk(m) {
    this.status = this.parse(m.cad);
    this.home = !!m.cad_home;
    this.syncUI();
  },
  onStatus(m) {
    if (typeof m.cad === 'string' && m.cad) this.status = this.parse(m.cad);
    if (typeof m.home === 'boolean') this.home = m.home;
    this.syncUI();
  },
  onResult(m) {
    const rawCad = typeof m.cad === 'string' && m.cad ? m.cad : '';
    const reported = rawCad ? this.parse(rawCad) : null;
    if (reported && !(rawCad === 'unknown' && ['off', 'no_policy', 'no_service'].includes(this.status))) {
      this.status = reported;
    }
    if (typeof m.home === 'boolean') this.home = m.home;
    this.syncUI();
    let msg = typeof m.msg === 'string' && m.msg ? m.msg : '';
    if (!msg) {
      msg = m.ok
        ? (this.home
          ? T('원격 PC에 Ctrl+Alt+Del을 요청했습니다 (Windows Home에서는 동작하지 않을 수 있습니다).', 'Requested Ctrl+Alt+Del on the remote PC (may not work on Windows Home).')
          : T('원격 PC에 Ctrl+Alt+Del을 요청했습니다.', 'Requested Ctrl+Alt+Del on the remote PC.'))
        : (this.disabledToast(reported || this.status) || T('Ctrl+Alt+Del을 보내지 못했습니다. 다시 시도해 주세요.', "Couldn't send Ctrl+Alt+Del. Please try again."));
    }
    toast(msg, 8000);
  },
  noteText() {
    const homeWarn = this.home ? T(' (Windows Home에서는 안 될 수 있음)', ' (may not work on Windows Home)') : '';
    switch (this.status) {
      case 'ok':
      case 'unknown':
        return this.home ? T('참고: Windows Home에서는 안 될 수 있음', 'Note: may not work on Windows Home') : '';
      case 'off':
        return T('스위치 꺼짐 · 원격 PC의 들락 → 이 PC 호스팅 → 보안에서 켜기', 'Turned off · remote Deullak → Host this PC → Security') + homeWarn;
      case 'no_policy':
        return this.home
          ? T('보안 정책이 막음 · Windows Home에서는 적용되지 않을 수 있음', 'Blocked by security policy · may not apply on Windows Home')
          : T('보안 정책이 막음 · 원격 PC의 들락 → 이 PC 호스팅 → 보안에서 다시 켜기', 'Blocked by security policy · re-enable in remote Deullak → Host this PC → Security');
      case 'no_service':
        return T('설치하지 않은 호스트', 'Host not installed') + homeWarn;
      case 'no_dll':
        return T('sas.dll 없음', 'sas.dll missing');
      default:
        return T('옛 버전 호스트라 지원 안 함', 'Unsupported (older host)');
    }
  },
  disabledToast(status = this.status) {
    const homeWarn = this.home ? T(' (Windows Home에서는 안 될 수 있음)', ' (may not work on Windows Home)') : '';
    switch (status) {
      case 'ok':
      case 'unknown':
        return '';
      case 'off':
        return T('Ctrl+Alt+Del이 꺼져 있습니다 — 원격 PC의 들락 → 이 PC 호스팅 → 보안에서 켜세요', 'Ctrl+Alt+Del is turned off — turn it on in remote Deullak → Host this PC → Security') + homeWarn + '.';
      case 'no_policy':
        return this.home
          ? T('보안 정책이 Ctrl+Alt+Del을 막고 있습니다 (Windows Home에서는 적용되지 않을 수 있음).', 'Security policy blocks Ctrl+Alt+Del (may not apply on Windows Home).')
          : T('보안 정책이 Ctrl+Alt+Del을 막고 있습니다 — 원격 PC의 들락 → 이 PC 호스팅 → 보안에서 다시 켜세요.', 'Security policy blocks Ctrl+Alt+Del — re-enable it in remote Deullak → Host this PC → Security.');
      case 'no_service':
        return T('설치하지 않은 호스트에서는 Ctrl+Alt+Del을 보낼 수 없습니다', 'Ctrl+Alt+Del requires an installed host') + homeWarn + '.';
      case 'no_dll':
        return T('원격 PC에 sas.dll이 없어 Ctrl+Alt+Del을 보낼 수 없습니다.', "sas.dll is missing on the remote PC, so Ctrl+Alt+Del can't be sent.");
      case 'unsupported':
        return T('옛 버전 호스트라 원격 Ctrl+Alt+Del을 지원하지 않습니다.', "This older host doesn't support remote Ctrl+Alt+Del.");
      default:
        return '';
    }
  },
  syncUI() {
    const btn = $('#btn-cad');
    const note = $('#cad-note');
    if (!btn || !note) return;
    btn.disabled = !this.canSend();
    btn.classList.toggle('soft-off', ['off', 'no_policy', 'no_service'].includes(this.status));
    note.textContent = this.noteText();
    note.classList.toggle('warn', (this.status === 'ok' || this.status === 'unknown') && this.home);
  },
  trigger() {
    if (!state.streaming) return;
    if (!this.canSend()) {
      toast(this.disabledToast(), 5000);
      return;
    }
    send({ t: 'cad' });
  },
};

function onJson(m) {
  switch (m.t) {
    case 'auth_ok':
      state.authed = true;
      state.retry = 0;
      state.token = m.token;
      if (state.remember) store.set('token', m.token); else store.del('token');
      state.host = m.host || '';
      state.hostMulti = m.multi === true;
      state.multiFallback = false;
      state.multiCodec = null;
      state.startedStream = null;
      state.startedCodec = null;
      state.multiLayout = null;
      state.monitors = Array.isArray(m.monitors) ? L.listFromJson(m.monitors) : [];
      state.hinted = L.listFromJson((state.settings.monitorHints || {})[hostKey()]);
      saveMonitorHintIfPref();
      state.codecs = m.codecs || { h264: { encoders: m.encoders || [], hw: true } };
      state.audioAvail = !!m.audio;
      state.wtInfo = m.wt || null;
      state.fit = null;
      ach.stop();
      lastAudioSeq = null;
      order.reset();
      vdec.reset();
      multiDec.sent.clear();
      multiDec.feeds.clear();
      setActiveMonitors(state.monitors.length ? resolveActiveMonitors(effectiveMonitorPref()) : hintedActive());
      display.reset();
      cad.fromAuthOk(m);
      hideToast();
      noDisplay.hide();
      showStage();
      fillMonitors();
      fillCodecs();
      if (typeof m.ach === 'string' && m.ach) ach.start(m.ach);
      startStream();
      startWT();
      break;
    case 'auth_fail':
      state.token = null;
      store.del('token');
      state.authFailed = true;
      state.authMsg = m.reason === 'locked'
        ? T('로그인 실패가 많아 잠시 잠겼습니다. 10분 뒤 다시 시도하세요.', "Too many failed sign-ins, so it's locked for a while. Try again in 10 minutes.")
        : (state.pw ? T('비밀번호가 맞지 않습니다.', 'Wrong password.') : '');
      state.pw = null;
      break;
    case 'kicked':
      state.kicked = true;
      ach.stop();
      break;
    case 'monitors': {
      const list = L.listFromJson(m.list);
      if (!list.length) break;
      noDisplay.back();
      state.monitors = list;
      saveMonitorHintIfPref();
      const active = resolveActiveMonitors(effectiveMonitorPref());
      setActiveMonitors(active);
      fillMonitors();
      const was = state.startedStream; // 아직 start를 안 보냈으면 곧 보낼 때 이 목록을 쓴다
      if (!was) break;
      const now = was.kind === 'single' ? { kind: 'single', monitor: hostSingleIndex(was.monitor) } : was;
      const next = computeStartSpec(active, state.fit || screenFit());
      if (state.streaming && !sameStartSpec(now, next)) startStream();
      else state.startedStream = next;
      break;
    }
    case 'no_display':
      noDisplay.show();
      break;
    case 'codecs':
      onHostCodecs(m.codecs);
      break;
    case 'video': {
      noDisplay.hide();
      const multi = typeof m.m === 'number';
      if (multi !== isMultiActive()) break; // 보기를 바꾸기 전 것이 늦게 왔다
      if (multi) {
        if (m.codec === 'jpeg') {
          fallbackToSingle(T('JPEG 모드에서는 여러 모니터를 한 화면에 볼 수 없어 주 모니터만 보여 줍니다.', "Can't view multiple monitors in JPEG mode, so showing the primary monitor only."));
          break;
        }
        multiDec.onVideo(m);
        layout();
        syncToolbar();
      } else {
        state.video = { w: m.w, h: m.h, codec: m.codec, encoder: m.encoder, monitor: m.monitor };
        if (m.codec === 'jpeg') vdec.reset();
        syncToolbar();
        display.onVideo(m.monitor);
      }
      break;
    }
    case 'cshape':
      onCursorShape(m);
      break;
    case 'cur':
      if ((typeof m.m === 'number') !== isMultiActive()) break;
      // 원격의 커서는 하나뿐이라 여러 대 보기에서도 맨 마지막에 온 것이 맞다
      state.cursor = { x: m.x, y: m.y, v: m.v, id: m.id, m: m.m };
      applyCursor();
      break;
    case 'pong':
      onPong(m);
      break;
    case 'hstat':
      state.hstat = m;
      break;
    case 'ls':
      fileUI.onList(m);
      break;
    case 'dl':
      fileUI.onDownload(m);
      break;
    case 'ul':
      fileUI.onUploadTicket(m);
      break;
    case 'bench_begin':
      bench.begin(m);
      break;
    case 'bench_end':
      bench.finish(m);
      break;
    case 'clip':
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(m.text).catch(() => {});
      }
      break;
    case 'modes':
      display.onModes(m);
      break;
    case 'cad_status':
      cad.onStatus(m);
      break;
    case 'cad_result':
      cad.onResult(m);
      break;
    case 'mon_off':
      if (isMultiActive()) multiDec.onMonOff(m.m, m.msg);
      break;
    case 'error': {
      const base = m.msg || T('오류가 발생했습니다.', 'Something went wrong.');
      const text = typeof m.m === 'number' && Number.isInteger(m.m) && m.m >= 0
        ? `${T('모니터', 'Monitor')} ${m.m + 1}: ${base}`
        : base;
      toast(text, Math.min(m.ms || 4000, 15000));
      break;
    }
  }
}

// 접속 기기 화면 크기 (가로로 눕힌 화소 — 휴대폰을 돌려도 값이 같아서 다시 시작하지 않음)
function screenFit() {
  const dpr = window.devicePixelRatio || 1;
  const w = Math.round(Math.max(screen.width, screen.height) * dpr);
  const h = Math.round(Math.min(screen.width, screen.height) * dpr);
  return w >= 160 && w <= 16384 && h >= 120 && h <= 16384 ? [w, h] : null;
}

function fallbackToSingle(reason) {
  if (state.multiFallback) return;
  state.multiFallback = true;
  setActiveMonitors(resolveActiveMonitors(effectiveMonitorPref()));
  fillMonitors();
  toast(reason, 6000);
  if (state.streaming) startStream();
}

async function startStream() {
  const s = state.settings;
  const fit = screenFit();
  state.fit = fit;
  let codec = await chooseCodec();
  if (isMultiActive()) {
    if (codec === 'jpeg') {
      fallbackToSingle(T('이 기기에서는 여러 모니터 디코딩을 쓸 수 없어 주 모니터만 보여 줍니다.', "This device can't decode multiple monitors, so showing the primary monitor only."));
      return;
    }
    codec = state.multiCodec || codec;
  }
  state.startedCodec = codec;
  let audioMode = 'off';
  if (s.audio && state.audioAvail) {
    audioMode = await audioSupport;
    if (audioMode !== 'off' && !(await audio.init())) audioMode = 'off';
  }
  if (audioMode === 'off') audio.reset();
  state.audioMode = audioMode;
  const spec = computeStartSpec(state.activeMonitors, fit);
  state.startedStream = spec;
  if (spec.kind === 'multi') {
    multiDec.begin(spec.streams, codec);
    const streams = spec.streams.map((x) => {
      const item = { m: x.m };
      if (x.id) item.id = x.id;
      if (x.fit[0] > 0 && x.fit[1] > 0) item.fit = x.fit;
      return item;
    });
    send({
      t: 'start', codec, fps: s.fps, bitrate: s.bitrate, scale: s.scale,
      audio: audioMode, streams,
    });
  } else {
    send({
      t: 'start', codec, fps: s.fps, bitrate: s.bitrate, scale: s.scale,
      monitor: spec.monitor, audio: audioMode, fit: fit || undefined,
    });
  }
}

function applySettings(patch) {
  Object.assign(state.settings, patch);
  store.set('settings', state.settings);
  if (patch.codec) state.multiCodec = null;
  if (state.streaming) startStream();
  syncToolbar();
  if (state.authed) fillCodecs();
}

// ===================================================================
// 영상 수신/디코딩
// ===================================================================
const stats = { frames: 0, bytes: 0, latSum: 0, latN: 0, recv: 0, lastRecv: 0, maxGap: 0, skipped: 0 };
const clock = { samples: [], offset: null, rtt: 0 };

// 패킷 종류: 1=H.264, 2=JPEG, 3=Opus, 4=PCM, 5=H.265, 6=AV1
const VIDEO_KINDS = new Set([1, 2, 5, 6]);

// 소리 패킷 거르기: 영상 연결·전용 연결 두 길로 올 수 있으므로 이미 넘긴 순번보다 같거나 이전이면 버린다
let lastAudioSeq = null;
function deliverAudio(kind, seq, data, flags) {
  if (lastAudioSeq !== null && ((seq - lastAudioSeq) | 0) <= 0) return;
  lastAudioSeq = seq;
  audio.push(kind, data, flags, performance.now() / 1000);
}

// ===================================================================
// 소리 전용 연결 (/ach) — 영상이 회선에 쌓여도 소리가 그 뒤에서 기다리지 않게
// ===================================================================
const ach = {
  ws: null,
  key: null,
  open: false,
  fails: 0,
  timer: 0,
  handshakeTimer: 0,
  start(key) {
    this.stop();
    this.key = key;
    this.fails = 0;
    this.connect();
  },
  stop() {
    this.key = null;
    this.open = false;
    clearTimeout(this.timer);
    this.timer = 0;
    clearTimeout(this.handshakeTimer);
    this.handshakeTimer = 0;
    if (this.ws) {
      const ws = this.ws;
      this.ws = null;
      try { ws.close(); } catch { /* 무시 */ }
    }
  },
  connect() {
    if (!this.key || !state.ws || state.ws.readyState !== WebSocket.OPEN) return;
    clearTimeout(this.timer);
    this.timer = 0;
    const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
    const ws = new WebSocket(`${proto}//${location.host}/ach`);
    ws.binaryType = 'arraybuffer';
    this.ws = ws;
    let opened = false;
    let rejected = false;
    this.handshakeTimer = setTimeout(() => {
      if (this.ws === ws && !opened) { try { ws.close(); } catch { /* 무시 */ } }
    }, 10000);
    ws.onopen = () => {
      if (this.ws !== ws) return;
      ws.send(JSON.stringify({ t: 'ach', key: this.key }));
    };
    ws.onmessage = (ev) => {
      if (this.ws !== ws) return;
      if (typeof ev.data === 'string') {
        try {
          const m = JSON.parse(ev.data);
          if (m.t === 'ach_ok') {
            clearTimeout(this.handshakeTimer);
            this.handshakeTimer = 0;
            opened = true;
            this.open = true;
            this.fails = 0;
          } else if (m.t === 'ach_fail') {
            rejected = true;
            this.stop();
          }
        } catch (e) { console.warn(e); }
        return;
      }
      if (!opened) return;
      const buf = ev.data;
      if (buf.byteLength < HDR) return;
      stats.bytes += buf.byteLength;
      const dv = new DataView(buf);
      const kind = dv.getUint8(0), flags = dv.getUint8(1), seq = dv.getUint32(2, true);
      if (kind === 3 || kind === 4) deliverAudio(kind, seq, new Uint8Array(buf, HDR), flags);
    };
    ws.onclose = () => {
      if (this.ws !== ws) return;
      this.ws = null;
      this.open = false;
      clearTimeout(this.handshakeTimer);
      this.handshakeTimer = 0;
      if (rejected || !this.key || !state.ws || state.ws.readyState !== WebSocket.OPEN) return;
      if (opened) {
        this.fails = 0;
      } else {
        this.fails++;
        if (this.fails >= 3) {
          this.key = null;
          return;
        }
      }
      this.timer = setTimeout(() => this.connect(), 2000);
    };
  },
};

function parseVideoHeader(buf) {
  if (!buf || buf.byteLength < HDR) return null;
  const dv = new DataView(buf);
  const kind = dv.getUint8(0), flags = dv.getUint8(1);
  const seq = dv.getUint32(2, true), capMs = dv.getFloat64(6, true);
  if ((flags & 0x80) !== 0) {
    if (buf.byteLength < 16) return null;
    return {
      kind, flags, seq, capMs,
      key: (flags & 1) === 1,
      monitor: dv.getUint8(14),
      monSeqLo: dv.getUint8(15),
      headerLen: 16,
    };
  }
  return {
    kind, flags, seq, capMs,
    key: (flags & 1) === 1,
    monitor: null,
    monSeqLo: null,
    headerLen: 14,
  };
}

function onBinary(buf) {
  const recvAt = performance.now();
  if (buf.byteLength < HDR) return;
  const dv = new DataView(buf);
  const kind = dv.getUint8(0), flags = dv.getUint8(1), seq = dv.getUint32(2, true);
  stats.bytes += buf.byteLength;
  if (kind === 3 || kind === 4) { deliverAudio(kind, seq, new Uint8Array(buf, HDR), flags); return; } // 소리는 ack 없이
  if (kind === 9) { bench.collect(flags, seq, new Uint8Array(buf, HDR)); return; } // 코덱 비교용 샘플
  if (!VIDEO_KINDS.has(kind)) return;
  const hdr = parseVideoHeader(buf);
  if (!hdr) return;
  const data = new Uint8Array(buf, hdr.headerLen);
  sendAck(hdr.seq, recvAt);
  if (stats.lastRecv) stats.maxGap = Math.max(stats.maxGap, recvAt - stats.lastRecv);
  stats.lastRecv = recvAt;
  stats.recv++;
  order.push({ kind: hdr.kind, seq: hdr.seq, key: hdr.key, monitor: hdr.monitor, monSeqLo: hdr.monSeqLo, data, capMs: hdr.capMs });
}

function route(p) {
  if ((p.monitor !== null) !== isMultiActive()) return; // 보기를 바꾸기 전에 떠난 조각
  if (p.monitor !== null) multiDec.push(p);
  else if (p.kind === 2) jpeg.push(p.data, p.capMs);
  else vdec.push(p.kind, p.seq, p.key, p.data, p.capMs);
}

/* UDP(WebTransport)에서는 프레임마다 다른 스트림으로 오기 때문에 순서가 바뀔 수 있다.
 * 시퀀스 번호 순서대로 디코더에 넘기고, 빠진 프레임이 40ms 안에 안 오면 건너뛰고 키프레임을 요청한다.
 * 다중 모니터에서는 다른 모니터의 패킷을 버리지 않고 순서대로 넘겨 모니터별 순번(monSeqLo)이 빠진 모니터만 kf를 요청한다. */
const order = {
  next: -1,
  pending: new Map(),
  timer: 0,
  reset() {
    this.next = -1;
    this.pending.clear();
    clearTimeout(this.timer);
    this.timer = 0;
  },
  push(p) {
    if (this.next < 0 || p.seq === this.next) { this.deliver(p); this.flush(); return; }
    if (p.seq < this.next) return; // 이미 건너뛴 프레임이 늦게 도착
    if (p.key) { // 키프레임이면 앞의 빠진 프레임을 기다릴 필요가 없다
      if (isMultiActive() && p.monitor !== null) {
        for (const [s, pkt] of [...this.pending.entries()]) {
          if (pkt && pkt.monitor === p.monitor && s < p.seq) this.pending.delete(s);
        }
        route(p);
        this.pending.set(p.seq, null); // 다른 모니터의 늦은 패킷을 버리지 않도록 next는 유지
        if (!this.timer) this.timer = setTimeout(() => this.giveUp(), 40);
        return;
      }
      for (const s of [...this.pending.keys()]) if (s < p.seq) this.pending.delete(s);
      this.deliver(p);
      this.flush();
      return;
    }
    this.pending.set(p.seq, p);
    if (!this.timer) this.timer = setTimeout(() => this.giveUp(), 40);
  },
  deliver(p) {
    this.next = p.seq + 1;
    route(p);
  },
  flush() {
    while (this.pending.has(this.next)) {
      const p = this.pending.get(this.next);
      this.pending.delete(this.next);
      if (p === null) this.next++;
      else this.deliver(p);
    }
    if (!this.pending.size) { clearTimeout(this.timer); this.timer = 0; }
  },
  giveUp() {
    this.timer = 0;
    if (!this.pending.size) return;
    if (isMultiActive()) {
      const seqs = [...this.pending.keys()].sort((a, b) => a - b);
      const last = seqs[seqs.length - 1];
      stats.skipped += Math.max(0, last - this.next + 1 - seqs.length);
      const items = seqs.map((s) => this.pending.get(s)).filter((pkt) => pkt !== null);
      this.pending.clear();
      this.next = last + 1;
      for (const pkt of items) route(pkt);
      return;
    }
    const last = Math.max(...this.pending.keys());
    stats.skipped += last - this.next + 1;
    this.pending.clear();
    this.next = last + 1;
    vdec.waitKey = true; // 참조 프레임이 빠졌으니 다음 키프레임부터 다시
    requestKey();
  },
};

let lastWsAck = 0;
function sendAck(seq, recvAt) {
  const w = state.wtWriter;
  if (w) {
    const b = new Uint8Array(5);
    b[0] = 0x41;
    new DataView(b.buffer).setUint32(1, seq, true);
    w.write(b).catch(() => {});
    // 데이터그램은 유실될 수 있으므로 100ms마다 WebSocket으로도 한 번 보낸다
    const now = performance.now();
    if (now - lastWsAck < 100) return;
    lastWsAck = now;
  }
  send({ t: 'ack', s: seq, r: recvAt });
}

// ===================================================================
// UDP(WebTransport) 연결 — 영상/소리만 이쪽으로 받고, 인증·입력은 WebSocket 그대로
// ===================================================================
async function startWT() {
  const info = state.wtInfo;
  if (state.wt || state.settings.transport !== 'udp') return;
  // UDP를 골랐는데 못 쓰는 이유를 통계 전송 칸에 (호스트가 UDP를 안 알려 줌 = 중계 서버를 거친 접속)
  if (typeof WebTransport !== 'function') { state.transportNote = T('이 브라우저는 UDP 안 됨', 'no UDP in this browser'); return; }
  if (!info) { state.transportNote = T('UDP는 직접 접속에서만', 'UDP only on direct connections'); return; }
  let wt;
  try {
    const hash = Uint8Array.from(atob(info.hash), (c) => c.charCodeAt(0));
    // 'localhost'는 브라우저가 IPv6(::1)로 먼저 시도하는데 호스트는 IPv4로 UDP를 받으므로 127.0.0.1로 바꾼다
    let host = location.hostname === 'localhost' ? '127.0.0.1' : location.hostname;
    if (host.includes(':')) host = `[${host}]`;
    wt = new WebTransport(`https://${host}:${info.port}/wt?t=${encodeURIComponent(info.ticket)}`, {
      serverCertificateHashes: [{ algorithm: 'sha-256', value: hash }],
      congestionControl: 'low-latency',
    });
    await Promise.race([wt.ready, new Promise((_, rej) => setTimeout(() => rej(new Error('timeout')), 4000))]);
  } catch (e) {
    console.warn('UDP(WebTransport) 연결 실패 → TCP로 계속', e);
    try { if (wt) wt.close(); } catch { /* 무시 */ }
    state.transportNote = T('UDP 실패', 'UDP failed');
    return;
  }
  if (!state.authed || state.settings.transport !== 'udp') { wt.close(); return; }
  state.wt = wt;
  state.wtWriter = wt.datagrams.writable.getWriter();
  state.transportNote = '';
  readUniStreams(wt);
  readDatagrams(wt);
  wt.closed.catch(() => {}).finally(() => {
    if (state.wt !== wt) return;
    state.wt = null;
    state.wtWriter = null;
  });
}

function stopWT() {
  const wt = state.wt;
  state.wt = null;
  state.wtWriter = null;
  state.transportNote = '';
  if (wt) {
    send({ t: 'wt_off' }); // 호스트가 바로 WebSocket으로 보내도록
    try { wt.close(); } catch { /* 무시 */ }
  }
}

async function readUniStreams(wt) {
  const reader = wt.incomingUnidirectionalStreams.getReader();
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      readFrameStream(value);
    }
  } catch { /* 연결 종료 */ }
}

async function readFrameStream(stream) {
  const r = stream.getReader();
  const parts = [];
  let n = 0;
  try {
    for (;;) {
      const { value, done } = await r.read();
      if (done) break;
      parts.push(value);
      n += value.byteLength;
    }
  } catch { return; } // 중간에 끊긴 프레임은 버린다
  const buf = new Uint8Array(n);
  let o = 0;
  for (const p of parts) { buf.set(p, o); o += p.byteLength; }
  onBinary(buf.buffer);
}

async function readDatagrams(wt) {
  const reader = wt.datagrams.readable.getReader();
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      onBinary(value.buffer.slice(value.byteOffset, value.byteOffset + value.byteLength));
    }
  } catch { /* 연결 종료 */ }
}

let lastKeyReq = 0;
function requestKey() {
  const now = performance.now();
  if (now - lastKeyReq < 500) return;
  lastKeyReq = now;
  send({ t: 'kf' });
}

// ===================================================================
// 코덱: H.264 / H.265(HEVC) / AV1 — 호스트가 인코딩할 수 있고 이 브라우저가 디코딩할 수 있는 것 중에서
// ===================================================================
const CODEC_PROBE = { h264: 'avc1.640033', hevc: 'hev1.1.6.L153.B0', av1: 'av01.0.13M.08' };
const CODEC_LABEL = { h264: 'H.264', hevc: 'H.265', av1: 'AV1' };
const clientCodecs = (async () => {
  const out = { h264: false, hevc: false, av1: false };
  if (!hasWebCodecs) return out;
  for (const [k, c] of Object.entries(CODEC_PROBE)) {
    try {
      out[k] = !!(await VideoDecoder.isConfigSupported({ codec: c, optimizeForLatency: true })).supported;
    } catch { /* 지원 안 함 */ }
  }
  return out;
})();

async function codecUsable(c) {
  const cc = await clientCodecs;
  const hc = state.codecs && state.codecs[c];
  return !!(cc[c] && hc && hc.encoders && hc.encoders.length);
}

/** 호스트가 인코더를 살폈는지. 모니터 없이 켜진 호스트는 목록이 비어 있다가, 모니터가 생기면 codecs로 알려 준다 */
function hostCodecsKnown() {
  return Object.values(state.codecs || {}).some((c) => c && c.encoders && c.encoders.length);
}

/** 호스트의 코덱 목록이 바뀜: 이제 쓸 수 있는 것이 있으면 그것으로 바꾼다 */
async function onHostCodecs(codecs) {
  if (!codecs) return;
  state.codecs = codecs;
  fillCodecs();
  if (!state.startedCodec) return; // 아직 start를 안 보냈으면 곧 보낼 때 이 목록을 쓴다
  const codec = await chooseCodec();
  if (state.streaming && ((isMultiActive() && state.multiCodec) || codec) !== state.startedCodec) startStream();
}

/** 설정이 '자동'이면 코덱 비교 결과(이 기기·이 화질 설정 기준)를 쓴다. 아직 없으면 H.264로 시작하고 비교를 돌린다. */
async function chooseCodec() {
  if (!hasWebCodecs) return 'jpeg';
  if (!hostCodecsKnown()) return (await clientCodecs).h264 ? 'h264' : 'jpeg';
  const want = state.settings.codec || 'auto';
  if (want !== 'auto' && await codecUsable(want)) return want;
  const cached = bench.cached();
  if (cached && await codecUsable(cached.choice)) {
    // 저장된 비교 결과를 쓴다는 것을 접속마다 한 번 알린다 (다시 비교하려면 '코덱 비교')
    if (want === 'auto' && bench.noticeKey !== bench.cacheKey()) {
      bench.noticeKey = bench.cacheKey();
      toast(T(`코덱 자동 선택: ${CODEC_LABEL[cached.choice]} (지난 비교 결과 · 다시 하려면 '코덱 비교')`,
      `Codec auto: ${CODEC_LABEL[cached.choice]} (last comparison · press ‘Compare codecs’ to redo)`), 3500);
    }
    return cached.choice;
  }
  if (want === 'auto') bench.schedule();
  for (const c of ['h264', 'hevc', 'av1']) if (await codecUsable(c)) return c;
  return 'jpeg';
}

// ===================================================================
// 코덱 비교: 호스트가 지금 화면으로 코덱마다 짧게 인코딩해 보고(인코딩 시간·화질),
// 그 샘플을 이 기기에서 디코딩해 보며(디코딩 시간) 가장 나은 코덱을 고른다.
//   규칙: 가장 빠른 코덱의 화질이 이미 충분하면(PSNR 40dB 이상) 그 코덱,
//         부족하면 지연이 1.5ms 이내로만 늘어나는 코덱 중 화질이 가장 좋은 것.
// ===================================================================
const KIND_OF = { h264: 1, hevc: 5, av1: 6 };
const CODEC_OF_KIND = { 1: 'h264', 5: 'hevc', 6: 'av1' };
const GOOD_PSNR = 40;
const LATENCY_TOLERANCE = 1.5;
const MIN_PSNR_GAIN = 0.5;

const bench = {
  noticeKey: "",
  running: false,
  manual: false,
  timer: 0,
  host: null,
  samples: {},
  cacheKey() {
    const s = state.settings;
    return `${state.host}|${s.bitrate}|${s.scale}|${s.fps}`;
  },
  cached() {
    const all = store.get('codecBench2', {});
    const r = all[this.cacheKey()];
    return r && Date.now() - r.at < 7 * 24 * 3600 * 1000 ? r : null;
  },
  schedule() { // 스트림이 시작돼 호스트가 화면을 한 장 받은 뒤에 돌린다
    clearTimeout(this.timer);
    this.timer = setTimeout(() => this.start(false), 2000);
  },
  start(manual) {
    if (this.running || !state.authed || !hasWebCodecs) return;
    this.running = true;
    this.manual = manual;
    this.samples = {};
    this.host = null;
    toast(T('코덱 비교 중… (2~3초)', 'Comparing codecs… (2–3 s)'), 0);
    send({ t: 'bench' });
  },
  begin(m) { this.host = m.host || {}; },
  collect(flags, seq, data) {
    const codec = CODEC_OF_KIND[seq >>> 16];
    if (codec) (this.samples[codec] ||= []).push({ key: (flags & 1) === 1, data });
  },
  async finish(m) {
    if (m.error) {
      this.running = false;
      toast(T('코덱 비교 실패: ', 'Codec comparison failed: ') + m.error);
      return;
    }
    const cc = await clientCodecs;
    const rows = [];
    for (const [codec, h] of Object.entries(this.host || {})) {
      if (h.skipped) { rows.push({ codec, note: h.skipped }); continue; }
      if (!cc[codec]) { rows.push({ codec, ...h, note: T('이 브라우저에서 디코딩 불가', "can't decode in this browser") }); continue; }
      const dec = await measureDecode(codec, this.samples[codec] || []);
      rows.push({ codec, ...h, dec_ms: dec, note: dec === null ? T('디코딩 실패/지연', 'decode failed/slow') : '' });
    }
    const pick = pickCodec(rows);
    this.running = false;
    this.samples = {};
    hideToast();
    if (!pick) { toast(T('비교할 수 있는 코덱이 없습니다.', 'No codec could be compared.')); return; }
    const all = store.get('codecBench2', {});
    all[this.cacheKey()] = { choice: pick.codec, reason: pick.reason, rows, at: Date.now() };
    store.set('codecBench2', all);
    if (this.manual) showBenchPanel(rows, pick);
    else toast(`${T('코덱 자동 선택', 'Codec auto')}: ${CODEC_LABEL[pick.codec]} — ${pick.reason}`, 4000);
    fillCodecs();
    if ((state.settings.codec || 'auto') === 'auto' && (isMultiActive() ? state.multiCodec === null && multiDec.codec !== pick.codec : state.video.codec !== pick.codec)) startStream();
  },
};

/** 샘플을 이 기기의 디코더로 한 프레임씩 넣어 보고, 넣은 순간부터 화면 프레임이 나올 때까지 시간(중앙값). */
async function measureDecode(codec, samples) {
  if (samples.length < 6 || !samples[0].key) return null;
  const codecStr = codecString(KIND_OF[codec], samples[0].data);
  let wake = null;
  const dec = new VideoDecoder({
    output: (f) => { f.close(); if (wake) { const w = wake; wake = null; w('ok'); } },
    error: () => { if (wake) { const w = wake; wake = null; w('err'); } },
  });
  try {
    dec.configure({ codec: codecStr, optimizeForLatency: true, hardwareAcceleration: vdec.hw });
  } catch { return null; }
  const times = [];
  for (let i = 0; i < samples.length; i++) {
    const s = samples[i];
    const done = new Promise((res) => { wake = res; });
    const t0 = performance.now();
    try {
      dec.decode(new EncodedVideoChunk({ type: s.key ? 'key' : 'delta', timestamp: i * 1000, data: s.data }));
    } catch { break; }
    // 프레임을 바로 내놓지 않고 쌓아 두는 디코더는 지연이 커서 실시간용으로 부적합
    const r = await Promise.race([done, new Promise((res) => setTimeout(() => res('timeout'), 300))]);
    if (r !== 'ok') { times.length = 0; break; }
    times.push(performance.now() - t0);
  }
  try { dec.close(); } catch { /* 무시 */ }
  if (times.length < 4) return null;
  const t = times.slice(2).sort((a, b) => a - b); // 처음 두 프레임(초기화)은 제외
  return Math.round(t[Math.floor(t.length / 2)] * 100) / 100;
}

function pickCodec(rows) {
  const ok = rows.filter((r) => r.enc_ms != null && r.dec_ms != null && r.psnr != null);
  if (!ok.length) return null;
  for (const r of ok) r.total = Math.round((r.enc_ms + r.dec_ms) * 100) / 100;
  const fastest = ok.reduce((a, b) => (b.total < a.total ? b : a));
  if (fastest.psnr >= GOOD_PSNR) {
    return { codec: fastest.codec, reason: T(`지연이 가장 짧고 화질도 충분함 (${fastest.psnr}dB)`, `lowest latency with good quality (${fastest.psnr} dB)`) };
  }
  const near = ok.filter((r) => r.total <= fastest.total + LATENCY_TOLERANCE);
  const best = near.reduce((a, b) => (b.psnr > a.psnr ? b : a));
  // 화질 차이가 0.5dB 미만이면 측정 오차 수준이라 더 빠른 쪽을 쓴다
  if (best === fastest || best.psnr - fastest.psnr < MIN_PSNR_GAIN) {
    return { codec: fastest.codec, reason: T(`지연이 가장 짧음 (${fastest.total}ms)`, `lowest latency (${fastest.total} ms)`) };
  }
  return {
    codec: best.codec,
    reason: `${T('화질', 'quality')} +${(best.psnr - fastest.psnr).toFixed(1)}dB, ${T('지연', 'latency')} +${(best.total - fastest.total).toFixed(1)}ms`,
  };
}

function showBenchPanel(rows, pick) {
  const panel = $('#bench-panel');
  const tbody = panel.querySelector('tbody');
  tbody.innerHTML = '';
  for (const r of rows) {
    const tr = document.createElement('tr');
    if (pick && r.codec === pick.codec) tr.className = 'chosen';
    const cells = [
      (CODEC_LABEL[r.codec] || r.codec) + (r.encoder ? ` · ${r.encoder}` : ''),
      r.enc_ms != null ? `${r.enc_ms}ms` : '-',
      r.dec_ms != null ? `${r.dec_ms}ms` : '-',
      r.total != null ? `${r.total}ms` : '-',
      r.psnr != null ? `${r.psnr}dB` : '-',
      r.note || (pick && r.codec === pick.codec ? T('선택', 'chosen') : ''),
    ];
    for (const c of cells) {
      const td = document.createElement('td');
      td.textContent = c;
      tr.appendChild(td);
    }
    tbody.appendChild(tr);
  }
  panel.querySelector('.reason').textContent = pick
    ? T(`선택: ${CODEC_LABEL[pick.codec]} — ${pick.reason}. (화질 ${state.settings.bitrate}Mbps · 해상도 ${Math.round(state.settings.scale * 100)}% 기준)`,
      `Chosen: ${CODEC_LABEL[pick.codec]} — ${pick.reason}. (at ${state.settings.bitrate} Mbps quality · ${Math.round(state.settings.scale * 100)}% scale)`)
    : T('비교할 수 있는 코덱이 없습니다.', 'No codec could be compared.');
  panel.hidden = false;
}

async function fillCodecs() {
  const sel = $('#sel-codec');
  for (const o of sel.options) {
    if (o.value === 'auto') {
      const c = bench.cached();
      o.textContent = c ? `${T('자동', 'Auto')} (${CODEC_LABEL[c.choice]})` : T('자동 (비교해서 선택)', 'Auto (compare and pick)');
      continue;
    }
    const ok = await codecUsable(o.value);
    const hc = state.codecs && state.codecs[o.value];
    o.disabled = !ok;
    o.textContent = CODEC_LABEL[o.value] + (!ok && hostCodecsKnown() ? T(' (지원 안 함)', ' (not supported)') : hc && !hc.hw ? ' (CPU)' : '');
  }
  syncToolbar();
}

/** 키프레임에서 WebCodecs 코덱 문자열을 만든다. */
function codecString(kind, data) {
  if (kind === 1) return codecFromSps(data);
  if (kind === 5) return codecFromHevc(data) || CODEC_PROBE.hevc;
  if (kind === 6) return CODEC_PROBE.av1; // AV1 메인 프로파일 8비트, 레벨 5.1 (4K60까지)
  return null;
}

/** NAL 안의 에뮬레이션 방지 바이트(00 00 03)를 걷어낸다. */
function unescapeRbsp(buf, start, maxLen) {
  const out = [];
  let zeros = 0;
  for (let i = start; i < buf.length && out.length < maxLen; i++) {
    const b = buf[i];
    if (zeros >= 2 && b === 3) { zeros = 0; continue; }
    out.push(b);
    zeros = b === 0 ? zeros + 1 : 0;
  }
  return out;
}

/** H.265 SPS의 profile_tier_level에서 코덱 문자열(hev1.P.C.Lxx.xx)을 만든다. */
function codecFromHevc(buf) {
  for (let i = 0; i + 6 < buf.length; i++) {
    if (buf[i] === 0 && buf[i + 1] === 0 && buf[i + 2] === 1) {
      const type = (buf[i + 3] >> 1) & 0x3f;
      if (type === 33) {
        const r = unescapeRbsp(buf, i + 5, 16); // 2바이트 NAL 헤더 다음부터
        if (r.length < 13) return null;
        const space = r[1] >> 6, tier = (r[1] >> 5) & 1, profile = r[1] & 0x1f;
        let compat = ((r[2] << 24) | (r[3] << 16) | (r[4] << 8) | r[5]) >>> 0;
        let rev = 0;
        for (let b = 0; b < 32; b++) { rev = ((rev << 1) | (compat & 1)) >>> 0; compat >>>= 1; }
        const cons = r.slice(6, 12);
        while (cons.length && cons[cons.length - 1] === 0) cons.pop();
        return `hev1.${['', 'A', 'B', 'C'][space]}${profile}.${rev.toString(16)}.${tier ? 'H' : 'L'}${r[12]}` +
          cons.map((c) => '.' + c.toString(16).toUpperCase()).join('');
      }
      if (type < 32) break; // 슬라이스 데이터 시작
      i += 2;
    }
  }
  return null;
}

/** H.264 키프레임 안의 SPS에서 WebCodecs 코덱 문자열(avc1.PPCCLL)을 만든다. */
function codecFromSps(buf) {
  const hex = (n) => n.toString(16).padStart(2, '0');
  const n = buf.length;
  for (let i = 0; i + 4 < n; i++) {
    if (buf[i] === 0 && buf[i + 1] === 0 && buf[i + 2] === 1) {
      const type = buf[i + 3] & 0x1f;
      if (type === 7 && i + 6 < n) return 'avc1.' + hex(buf[i + 4]) + hex(buf[i + 5]) + hex(buf[i + 6]);
      if (type === 5 || type === 1) break; // 슬라이스 데이터 시작 → 더 볼 필요 없음
      i += 2;
    }
  }
  return null;
}

const vdec = {
  dec: null,
  codec: null,
  waitKey: true,
  caps: new Map(),
  hw: 'prefer-hardware', // 하드웨어 디코더 우선, 실패하면 'no-preference'로 다시
  reset() {
    if (this.dec && this.dec.state !== 'closed') { try { this.dec.close(); } catch { /* 무시 */ } }
    this.dec = null;
    this.codec = null;
    this.waitKey = true;
    this.caps.clear();
  },
  ensure(codec) {
    if (this.dec && this.dec.state === 'configured' && this.codec === codec) return true;
    this.reset();
    this.dec = new VideoDecoder({ output: (f) => this.onFrame(f), error: (e) => this.onError(e) });
    try {
      this.dec.configure({ codec, optimizeForLatency: true, hardwareAcceleration: this.hw });
    } catch (e) {
      console.warn('디코더 설정 실패', codec, this.hw, e);
      this.reset();
      if (this.hw !== 'no-preference') { this.hw = 'no-preference'; return this.ensure(codec); }
      return false;
    }
    this.codec = codec;
    return true;
  },
  push(kind, seq, key, data, capMs) {
    if (key) {
      const codec = codecString(kind, data);
      if (codec && !this.ensure(codec)) { requestKey(); return; }
    }
    if (!this.dec || this.dec.state !== 'configured') { requestKey(); return; }
    if (this.waitKey && !key) { requestKey(); return; }
    if (!key && this.dec.decodeQueueSize > 6) { // 디코더가 밀리면 다음 키프레임까지 건너뜀
      this.waitKey = true;
      requestKey();
      return;
    }
    this.caps.set(seq, capMs);
    this.dec.decode(new EncodedVideoChunk({ type: key ? 'key' : 'delta', timestamp: seq * 1000, data }));
    if (key) this.waitKey = false;
  },
  onFrame(frame) {
    draw(frame, frame.displayWidth, frame.displayHeight);
    const seq = Math.round(frame.timestamp / 1000);
    frame.close();
    const cap = this.caps.get(seq);
    if (cap !== undefined) { this.caps.delete(seq); recordLatency(cap); }
    if (this.caps.size > 300) this.caps.clear();
  },
  onError(e) {
    console.warn('디코더 오류', this.codec, this.hw, e);
    // 하드웨어 디코더가 이 스트림을 못 다루면 다음 키프레임부터 브라우저가 고르게 한다
    if (this.hw !== 'no-preference' && this.dec && this.dec.state === 'closed') this.hw = 'no-preference';
    this.reset();
    requestKey();
  },
};

/* 여러 대 보기: 모니터마다 칸(캔버스)과 디코더를 하나씩 둔다.
 * 한 칸의 디코더가 느리거나 안 돼도 다른 칸은 그대로 가고, 목록의 순서가 바뀌면 칸은 번호가 아니라 장치를 따라간다. */
const MAX_QUEUE = 6; // 디코더에 이보다 많이 밀리면 다음 키 프레임까지 건너뛴다 (한 대 보기와 같은 값)
const LOW_QUEUE = 2; // 이만큼으로 줄어야 키 프레임을 달라고 한다 (느린 디코더에 더 쌓이지 않게)
const multiDec = {
  slots: new Map(), // 번호 → 칸
  sent: new Map(), // 번호 → 이 연결에서 호스트에 마지막으로 그 번호로 부탁한 장치
  feeds: new Map(), // 번호 → 호스트가 지금 그 번호로 보내는 장치의 id (예전 호스트는 알려 주지 않는다)
  codec: null, // 마지막 start의 코덱
  timer: 0,
  reset() {
    for (const s of this.slots.values()) this.closeDecoder(s);
    this.slots.clear();
    clearTimeout(this.timer);
    this.timer = 0;
    multiStageEl.textContent = '';
  },
  /** 연결이 끊김: 그림은 두고 디코더만 닫는다 */
  pause() {
    clearTimeout(this.timer);
    this.timer = 0;
    for (const s of this.slots.values()) {
      this.closeDecoder(s);
      s.hasFrame = false;
      s.startedAt = performance.now();
      s.staleAt = 0;
      s.lastSeq = -1;
      s.wait = s.retryAt = 0;
    }
  },
  closeDecoder(s) {
    if (s.dec && s.dec.state !== 'closed') { try { s.dec.close(); } catch { /* 무시 */ } }
    s.dec = null;
    s.codec = null;
    s.waitKey = true;
    s.caps.clear();
  },
  makeSlot(key, id) {
    const el = (name) => { const d = document.createElement('div'); d.className = name; return d; };
    const tile = el('mon-tile'), missingEl = el('mon-missing'), titleEl = el('mon-missing-title'), textEl = el('mon-missing-text');
    const cv = document.createElement('canvas');
    cv.width = 2; cv.height = 2;
    missingEl.hidden = true;
    missingEl.append(titleEl, textEl);
    tile.append(cv, missingEl);
    multiStageEl.appendChild(tile);
    return {
      key, id, monitor: -1, tile, canvas: cv, ctx: cv.getContext('2d', { alpha: false, desynchronized: true }),
      missingEl, titleEl, textEl,
      dec: null, codec: null, hw: 'prefer-hardware', waitKey: true, caps: new Map(),
      lastSeq: -1, lastSeqLo: null,
      staleAt: 0, // 이 번호로 다른 모니터의 조각이 올 수 있는 동안: 그렇게 된 때 (video가 오면 0)
      lostKey: false, // 그동안 버린 키 프레임이 있다
      askedAt: -1e9, hopeAt: -1e9, // 키 프레임을 달라고 한 때, 곧 올 것으로 보는 때
      hasFrame: false, offMsg: null, startedAt: performance.now(),
      errors: 0, wait: 0, retryAt: 0, // 잇따른 오류, 풀지 못했으면 다시 해 볼 때까지의 간격과 그때
      outAt: 0, // 디코더를 만들었거나 마지막으로 그림이 나온 때
      width: 0, height: 0, encoder: '', videoCodec: '', frames: 0,
    };
  },
  /** 칸을 볼 모니터들에 맞춘다 */
  syncTiles() {
    const want = state.activeMonitors.map((m) => [m, monitorKeyOf(m)]);
    if (want.length === this.slots.size && want.every(([m, key]) => (this.slots.get(m) || {}).key === key)) return;
    const old = new Map([...this.slots.values()].map((s) => [s.key, s]));
    this.slots.clear();
    for (const [m, key] of want) {
      const s = old.get(key) || this.makeSlot(key, monitorDeviceOf(m));
      old.delete(key);
      s.monitor = m;
      s.tile.dataset.monitor = String(m);
      s.titleEl.textContent = `${T('모니터', 'Monitor')} ${m + 1}`;
      this.slots.set(m, s);
      this.checkStale(s);
    }
    for (const s of old.values()) { this.closeDecoder(s); s.tile.remove(); }
    this.watch();
  },
  /** 호스트가 지금 이 번호로 보내는 것이 다른 모니터인지. 알 수 없으면 null */
  foreign(s) {
    const id = this.feeds.get(s.monitor);
    return id && s.id ? id !== s.id : null;
  },
  /** 호스트는 아직 이 번호로 다른 모니터를 보내고 있다 → 새로 연다는 알림(video)이 올 때까지 받지 않는다 */
  checkStale(s) {
    const other = this.foreign(s);
    if (other === null ? this.sent.has(s.monitor) && this.sent.get(s.monitor) !== s.key : other) {
      if (!s.staleAt) s.staleAt = performance.now();
    } else if (other === false) s.staleAt = 0; // 바뀌었다가 바로 되돌아옴: 하던 대로 이어서 온다
  },
  applyLayout() {
    const ml = state.multiLayout;
    if (!ml) return;
    for (const t of ml.cssTiles) {
      const s = this.slots.get(t.monitor);
      if (!s) continue;
      s.tile.style.left = t.rect.left + 'px';
      s.tile.style.top = t.rect.top + 'px';
      s.tile.style.width = L.rectWidth(t.rect) + 'px';
      s.tile.style.height = L.rectHeight(t.rect) + 'px';
    }
  },
  /** start를 보낸다 */
  begin(streams, codec) {
    const fresh = this.codec !== codec;
    this.codec = codec;
    for (const x of streams) {
      const s = this.slots.get(x.m);
      if (s) {
        this.checkStale(s);
        if (fresh) { s.wait = s.retryAt = 0; s.hw = 'prefer-hardware'; }
        if (!s.hasFrame) s.startedAt = performance.now();
      }
      this.sent.set(x.m, x.key);
    }
    this.watch();
  },
  /** 호스트가 이 모니터를 새로 열었다 (곧 키 프레임이 온다) */
  onVideo(m) {
    if (m.id) this.feeds.set(m.m, String(m.id).trim().toLowerCase()); else this.feeds.delete(m.m);
    const s = this.slots.get(m.m);
    if (!s) return;
    const other = this.foreign(s);
    if (other) this.checkStale(s);
    if (other === null ? this.sent.get(m.m) !== s.key : other) return; // 목록이 바뀐 뒤 아직 새로 부탁하기 전 = 다른 모니터 이야기
    if (s.offMsg !== null) {
      s.offMsg = null;
      s.missingEl.hidden = true;
      s.startedAt = performance.now();
    }
    s.staleAt = 0;
    s.width = m.w; s.height = m.h;
    s.videoCodec = m.codec; s.encoder = m.encoder;
    s.hopeAt = performance.now();
    if (s.lostKey) this.askKey(s); // UDP에서는 키 프레임이 이 알림보다 먼저 올 수 있다
    this.watch();
  },
  onMonOff(m, msg) {
    const s = this.slots.get(m);
    if (!s) return;
    const text = typeof msg === 'string' && msg.trim() ? msg : this.missingText();
    this.blank(s, text);
    s.offMsg = text;
  },
  /** 칸을 비우고 까닭을 보여 준다 */
  blank(s, text) {
    this.closeDecoder(s);
    s.ctx.fillStyle = '#000';
    s.ctx.fillRect(0, 0, s.canvas.width, s.canvas.height);
    s.hasFrame = false;
    s.textEl.textContent = text;
    s.missingEl.hidden = false;
  },
  missingText() {
    return T('이 모니터의 화면을 받지 못하고 있습니다', 'Not receiving video for this monitor');
  },
  /** 1초마다: 한동안 그림이 없는 칸에 알린다 */
  tickMissing(now = performance.now()) {
    for (const s of this.slots.values()) {
      if (s.hasFrame || !s.missingEl.hidden || now - s.startedAt < MISSING_AFTER) continue;
      s.textEl.textContent = this.missingText();
      s.missingEl.hidden = false;
    }
  },
  askKey(s) {
    const now = performance.now();
    if (now - s.askedAt < 500 || (s.dec && s.dec.decodeQueueSize > LOW_QUEUE)) return;
    s.askedAt = s.hopeAt = now;
    s.lostKey = false;
    send({ t: 'kf', m: s.monitor });
  },
  /** 키 프레임을 기다리는 칸을 1초마다 살핀다. 보기를 아주 빨리 바꾸면 호스트는 하던 대로 이어서 보내는데,
   *  화면이 안 바뀌면 올 조각이 없어서 먼저 달라고 해야 한다. 풀지 못한 칸도 때가 되면 여기서 다시 해 본다. */
  watch() {
    if (this.timer) return;
    this.timer = setTimeout(() => {
      this.timer = 0;
      const now = performance.now();
      let more = false;
      for (const s of this.slots.values()) {
        if (s.offMsg !== null || (!s.waitKey && !s.staleAt)) continue;
        more = true;
        if (s.staleAt && (this.foreign(s) || now - s.staleAt < 1900)) continue;
        s.staleAt = 0;
        if (s.retryAt) {
          if (now < s.retryAt) continue;
          s.retryAt = 0;
          s.hw = 'prefer-hardware';
        } else if (s.dec && s.dec.decodeQueueSize > LOW_QUEUE) {
          if (now - s.outAt < 3000) continue;
          this.closeDecoder(s); // 멈춘 디코더
        } else if (now - s.hopeAt < 2900) continue;
        this.askKey(s);
      }
      if (more) this.watch();
    }, 1000);
  },
  ensure(s, codec) {
    if (s.dec && s.dec.state === 'configured' && s.codec === codec) return true;
    this.closeDecoder(s);
    try {
      const dec = new VideoDecoder({
        output: (f) => this.onFrame(s, dec, f),
        error: (e) => this.onError(s, dec, e),
      });
      s.dec = dec;
      dec.configure({ codec, optimizeForLatency: true, hardwareAcceleration: s.hw });
    } catch (e) {
      console.warn('디코더 설정 실패', s.monitor + 1, codec, s.hw, e);
      this.closeDecoder(s);
      if (s.hw !== 'no-preference') { s.hw = 'no-preference'; return this.ensure(s, codec); }
      this.fail(s, e);
      return false;
    }
    s.codec = codec;
    s.outAt = performance.now();
    return true;
  },
  push(p) {
    const s = this.slots.get(p.monitor);
    if (!s || s.retryAt) return;
    if (s.staleAt || s.offMsg !== null) { s.lostKey = s.lostKey || p.key; return; }
    if (p.seq <= s.lastSeq) return; // UDP: 키 프레임보다 늦게 온 앞 조각
    if (!p.key && s.lastSeqLo !== null && ((s.lastSeqLo + 1) & 0xff) !== p.monSeqLo) s.waitKey = true; // 빠진 조각이 있다
    s.lastSeq = p.seq;
    s.lastSeqLo = p.monSeqLo;
    if (p.key) {
      const codec = codecString(p.kind, p.data);
      if (codec && !this.ensure(s, codec)) return;
    } else if (!s.waitKey && s.dec && s.dec.decodeQueueSize > MAX_QUEUE) {
      s.waitKey = true;
    }
    if (!s.dec || s.dec.state !== 'configured' || (s.waitKey && !p.key)) {
      this.askKey(s);
      this.watch();
      return;
    }
    s.caps.set(p.seq, p.capMs);
    try {
      s.dec.decode(new EncodedVideoChunk({ type: p.key ? 'key' : 'delta', timestamp: p.seq * 1000, data: p.data }));
      s.waitKey = false;
    } catch (e) {
      this.onError(s, s.dec, e);
    }
  },
  onFrame(s, dec, frame) {
    try {
      if (s.dec !== dec) return; // 그 사이 닫은 디코더의 늦은 그림
      const w = frame.displayWidth, h = frame.displayHeight;
      const seq = Math.round(frame.timestamp / 1000), cap = s.caps.get(seq);
      if (s.canvas.width !== w || s.canvas.height !== h) {
        s.canvas.width = w;
        s.canvas.height = h;
      }
      s.ctx.drawImage(frame, 0, 0);
      s.outAt = performance.now();
      s.errors = s.wait = 0;
      if (!s.hasFrame) {
        s.hasFrame = true;
        s.missingEl.hidden = true;
      }
      if (s.width !== w || s.height !== h) {
        s.width = w; s.height = h;
        layout();
      }
      s.frames++;
      stats.frames++;
      if (cap !== undefined) { s.caps.delete(seq); recordLatency(cap); }
      if (s.caps.size > 300) s.caps.clear();
      if (s.waitKey) this.askKey(s); // 밀린 것이 다 풀렸으면 이어서
    } finally {
      frame.close();
    }
  },
  onError(s, dec, e) {
    if (!dec || s.dec !== dec) return;
    console.warn('디코더 오류', s.monitor + 1, s.codec, s.hw, e);
    this.closeDecoder(s);
    // 하드웨어 디코더가 이 스트림을 못 다루면 브라우저가 고르게 하고, 잘 나오다 난 오류는 두 번까지 바로 다시 해 본다
    if (s.hw !== 'no-preference') s.hw = 'no-preference';
    else if (!s.hasFrame || ++s.errors > 2) { this.fail(s, e); return; }
    this.askKey(s);
    this.watch();
  },
  /** 이 칸만 비우고 조금 뒤 다시 해 본다 (1초, 5초, 그 뒤로 두 배씩 1분까지). 되는 칸이 하나도 없으면 여러 대 보기 전체를 바꾼다 */
  fail(s, e) {
    const first = !s.wait && !(e && e.name === 'NotSupportedError'); // 브라우저가 못 푸는 영상이라고 답했으면 금방 다시 해 볼 것 없다
    s.wait = first ? 1000 : Math.min(Math.max(s.wait * 2, 5000), 60000);
    s.errors = 0;
    s.retryAt = performance.now() + s.wait;
    this.blank(s, T('이 기기가 이 모니터의 영상을 풀지 못했습니다. 조금 뒤 다시 해 봅니다.', "This device couldn't decode this monitor's video. Trying again shortly."));
    if ([...this.slots.values()].every((x) => x.offMsg !== null || x.wait >= 5000)) this.giveUp();
    this.watch();
  },
  async giveUp() {
    const codec = this.codec;
    const h264 = codec !== 'h264' && await codecUsable('h264');
    if (!isMultiActive() || this.codec !== codec) return;
    if (h264) {
      state.multiCodec = 'h264';
      toast(T(`이 기기가 여러 모니터를 ${CODEC_LABEL[codec]}로 풀지 못해 H.264로 바꿨습니다.`, `This device couldn't decode several monitors in ${CODEC_LABEL[codec]}, so switched to H.264.`), 6000);
      startStream();
    } else {
      fallbackToSingle(T('이 기기가 여러 모니터의 영상을 풀지 못해 주 모니터만 보여 줍니다.', "This device couldn't decode several monitors, so showing the primary monitor only."));
    }
  },
};

const jpeg = {
  busy: false,
  next: null,
  push(data, capMs) {
    this.next = { data, capMs }; // 밀리면 최신 프레임만 그린다
    if (!this.busy) this.run();
  },
  async run() {
    this.busy = true;
    while (this.next) {
      const { data, capMs } = this.next;
      this.next = null;
      try {
        const bmp = await createImageBitmap(new Blob([data], { type: 'image/jpeg' }));
        draw(bmp, bmp.width, bmp.height);
        bmp.close();
        recordLatency(capMs);
      } catch { /* 손상된 프레임 무시 */ }
    }
    this.busy = false;
  },
};

// ===================================================================
// 소리: Opus(WebCodecs AudioDecoder) 또는 PCM → AudioWorklet에서 재생
// ===================================================================
const audioSupport = (async () => {
  if (typeof AudioWorkletNode !== 'function' || !window.isSecureContext) return 'off';
  if (typeof AudioDecoder === 'function') {
    try {
      const r = await AudioDecoder.isConfigSupported({ codec: 'opus', sampleRate: 48000, numberOfChannels: 2 });
      if (r.supported) return 'opus';
    } catch { /* 지원 안 함 → PCM */ }
  }
  return 'pcm';
})();

const audio = {
  ctx: null,
  node: null,
  dec: null,
  ready: null,
  bufferMs: 0,
  targetMs: 40,
  underruns: 0,
  drainedMs: 0,
  filledMs: 0,
  warned: false,
  ts: 0,
  metaQ: [], // Opus 디코더 출력 순서대로 '무음 뒤 재개' 표시와 도착 시각(초)을 넘기기 위한 큐
  /** AudioContext는 사용자 클릭(제스처) 안에서 만들어야 바로 재생 상태가 된다. */
  init() {
    if (this.ready) return this.ready;
    try {
      this.ctx = new AudioContext({ sampleRate: 48000, latencyHint: 'interactive' });
    } catch (e) {
      console.warn('AudioContext 생성 실패', e);
      this.ready = Promise.resolve(false);
      return this.ready;
    }
    this.ready = this.ctx.audioWorklet.addModule('/static/audio-worklet.js').then(() => {
      this.node = new AudioWorkletNode(this.ctx, 'pcm-player', {
        numberOfInputs: 0, numberOfOutputs: 1, outputChannelCount: [2],
      });
      this.node.port.onmessage = (e) => {
        this.bufferMs = e.data.ms;
        this.targetMs = e.data.target;
        this.underruns = e.data.underruns;
        this.drainedMs = e.data.drainedMs;
        this.filledMs = e.data.filledMs;
      };
      this.node.connect(this.ctx.destination);
      return true;
    }).catch((e) => { console.warn('오디오 초기화 실패', e); return false; });
    return this.ready;
  },
  resume() {
    if (this.ctx && this.ctx.state === 'suspended') this.ctx.resume().catch(() => {});
  },
  reset() {
    if (this.dec && this.dec.state !== 'closed') { try { this.dec.close(); } catch { /* 무시 */ } }
    this.dec = null;
    this.bufferMs = 0;
    this.metaQ = [];
    if (this.node) this.node.port.postMessage({ reset: true });
  },
  /** flags bit1(0x02) = 호스트가 무음이라 안 보내던 구간 뒤의 첫 패킷 (네트워크 끊김이 아님), at = 도착 시각(초) */
  push(kind, data, flags = 0, at = performance.now() / 1000) {
    const resumed = (flags & 2) === 2;
    if (!this.node) return;
    if (this.ctx.state !== 'running') {
      if (!this.warned) { this.warned = true; toast(T('소리를 들으려면 화면을 한 번 클릭하세요.', 'Click the screen once to hear sound.'), 4000); }
      return;
    }
    if (kind === 3) {
      if (!this.dec || this.dec.state === 'closed') {
        this.dec = new AudioDecoder({
          output: (ad) => this.play(ad),
          error: (e) => { console.warn('오디오 디코더 오류', e); this.dec = null; this.metaQ = []; },
        });
        this.dec.configure({ codec: 'opus', sampleRate: 48000, numberOfChannels: 2 });
      }
      this.ts += 10000;
      this.metaQ.push({ resumed, at });
      this.dec.decode(new EncodedAudioChunk({ type: 'key', timestamp: this.ts, data }));
    } else {
      // PCM: 16비트 스테레오 인터리브 → 채널별 Float32
      const n = data.byteLength >> 2;
      const s16 = new Int16Array(data.buffer, data.byteOffset, n * 2);
      const l = new Float32Array(n), r = new Float32Array(n);
      for (let i = 0; i < n; i++) { l[i] = s16[2 * i] / 32768; r[i] = s16[2 * i + 1] / 32768; }
      this.node.port.postMessage({ ch: [l, r], resumed, at }, [l.buffer, r.buffer]);
    }
  },
  play(ad) {
    const n = ad.numberOfFrames, chans = [];
    for (let c = 0; c < 2; c++) {
      const arr = new Float32Array(n);
      ad.copyTo(arr, { planeIndex: Math.min(c, ad.numberOfChannels - 1), format: 'f32-planar' });
      chans.push(arr);
    }
    ad.close();
    const meta = this.metaQ.length ? this.metaQ.shift() : { resumed: false, at: performance.now() / 1000 };
    if (this.node) this.node.port.postMessage({ ch: chans, resumed: meta.resumed, at: meta.at }, chans.map((a) => a.buffer));
  },
};

// 브라우저 자동재생 정책: 클릭/키 입력이 있으면 소리 재생을 다시 시작
window.addEventListener('pointerdown', () => audio.resume(), true);
window.addEventListener('keydown', () => audio.resume(), true);

function draw(src, w, h) {
  if (canvas.width !== w || canvas.height !== h) {
    canvas.width = w;
    canvas.height = h;
    layout();
  }
  ctx.drawImage(src, 0, 0);
  stats.frames++;
}

function layout() {
  const multi = isMultiActive();
  canvas.hidden = multi;
  multiStageEl.hidden = !multi;
  if (multi) {
    const dpr = window.devicePixelRatio || 1;
    const sw = window.innerWidth, sh = window.innerHeight;
    const physW = Math.max(1, Math.round(sw * dpr));
    const physH = Math.max(1, Math.round(sh * dpr));
    multiDec.syncTiles();
    const vids = [...multiDec.slots.values()].filter((s) => s.width > 0 && s.height > 0).map((s) => [s.monitor, s.width, s.height]);
    const base = L.layoutMonitors(viewMonitors(), state.activeMonitors, physW, physH);
    const phys = L.snapToVideo(base, vids);
    const cssTiles = phys.tiles.map((t) => ({
      ...t,
      rect: {
        left: t.rect.left / dpr,
        top: t.rect.top / dpr,
        right: t.rect.right / dpr,
        bottom: t.rect.bottom / dpr,
      },
    }));
    state.multiLayout = { dpr, stageW: sw, stageH: sh, phys, cssTiles, win_w: sw, win_h: sh, tiles: cssTiles };
    multiDec.applyLayout();
    viewZoom.apply();
    return;
  }
  state.multiLayout = null;
  const W = window.innerWidth, H = window.innerHeight;
  const vw = canvas.width || 16, vh = canvas.height || 9;
  const s = Math.min(W / vw, H / vh);
  canvas.style.width = Math.floor(vw * s) + 'px';
  canvas.style.height = Math.floor(vh * s) + 'px';
  positionCursor();
}
window.addEventListener('resize', () => {
  layout();
  positionKeysMenu();
  if (!state.streaming) return;
  const fit = screenFit();
  if (fit && (!state.fit || fit[0] !== state.fit[0] || fit[1] !== state.fit[1])) {
    startStream();
  }
});

// --- 지연 측정: ping/pong으로 호스트 시계와의 차이를 추정 ---
function onPong(m) {
  const now = performance.now();
  const rtt = now - m.c;
  clock.rtt = rtt;
  clock.samples.push({ rtt, off: m.h - (m.c + rtt / 2) });
  if (clock.samples.length > 10) clock.samples.shift();
  clock.offset = clock.samples.reduce((a, b) => (b.rtt < a.rtt ? b : a)).off;
}

function recordLatency(capMs) {
  if (clock.offset === null) return;
  const lat = performance.now() + clock.offset - capMs;
  if (lat > -50 && lat < 10000) { stats.latSum += Math.max(lat, 0); stats.latN++; }
}

setInterval(() => {
  if (!state.streaming) return;
  send({ t: 'ping', c: performance.now() });
  const v = state.video;
  const lat = stats.latN ? Math.round(stats.latSum / stats.latN) + ' ms' : '-';
  // 호스트는 소리를 UDP(데이터그램)에 먼저 싣는다 — Opus는 들어가고 PCM은 너무 커서 전용 연결로
  const via = state.wt && state.audioMode === 'opus' ? ' (UDP)' : ach.open ? T(' (전용 연결)', ' (own connection)') : '';
  const snd = state.audioMode === 'off' ? T('꺼짐', 'off')
    : (audio.ctx && audio.ctx.state !== 'running') ? T('대기(클릭 필요)', 'waiting (click needed)')
      : `${state.audioMode}${via} ${T('버퍼', 'buffer')} ${Math.round(audio.bufferMs)}/${Math.round(audio.targetMs)} ms` +
        (audio.underruns ? `  ${T('끊김', 'underruns')} ${audio.underruns}` : '') +
        (audio.drainedMs >= 1 ? `  ${T('지연 보정', 'latency fix')} ${Math.round(audio.drainedMs)} ms` : '');
  const h = state.hstat;
  const cap = h && typeof h.cap === 'number'
    ? T(` (느린 회선 → 최대 ${h.cap} fps)`, ` (slow line → max ${h.cap} fps)`)
    : '';
  // UDP 감시: 호스트는 보낼 게 있어서 응답을 기다리는데(대기>0) 1초 넘게 아무것도 못 받았으면 UDP가 막힌 것 → TCP로
  if (state.wt && h && h.stall > 0 && performance.now() - stats.lastRecv > 1000) {
    stopWT();
    toast(T('UDP 연결이 멈춰서 TCP로 전환했습니다. 10초 뒤 다시 시도합니다.', 'UDP stalled, so switched to TCP. Retrying in 10 seconds.'));
    setTimeout(() => { if (state.authed) startWT(); }, 10000);
  }
  // 호스트 fps는 정상인데 수신 fps가 낮거나 최대 간격이 크면 → 네트워크(와이파이) 문제
  // 호스트 '대기'가 0보다 크면 → 네트워크가 못 따라와서 호스트가 프레임을 건너뛴 것
  const net = state.wt ? 'UDP (QUIC)' : `TCP (WebSocket)${state.transportNote ? ' · ' + state.transportNote : ''}`;
  let headerLine;
  let multiLine = '';
  if (isMultiActive()) {
    if (state.ws && state.ws.readyState === WebSocket.OPEN) multiDec.tickMissing();
    const slots = [...multiDec.slots.values()];
    const parts = slots.map((s) => `[${s.monitor + 1}] ${s.hasFrame ? `${s.width}×${s.height} ${s.frames} fps` : T('화면 없음', 'no video')}`);
    for (const s of slots) s.frames = 0;
    const one = slots.find((s) => s.videoCodec) || { videoCodec: multiDec.codec, encoder: '-' };
    headerLine = `${slots.length}${T('대', ' monitors')}  ${CODEC_LABEL[one.videoCodec] || one.videoCodec} · ${one.encoder}  ${net}`;
    multiLine = `${T('모니터', 'Monitors')}  ${parts.join(' · ')}\n`;
  } else {
    headerLine = `${v.w}×${v.h}  ${CODEC_LABEL[v.codec] || v.codec} · ${v.encoder}  ${net}`;
  }
  const text =
    `${headerLine}\n` +
    multiLine +
    `${T('표시', 'shown')} ${stats.frames} fps  ${T('수신', 'received')} ${stats.recv} fps  ${(stats.bytes * 8 / 1e6).toFixed(1)} Mbps\n` +
    `${T('지연', 'latency')} ${lat}  RTT ${clock.rtt.toFixed(1)} ms  ${T('최대 간격', 'max gap')} ${Math.round(stats.maxGap)} ms` +
    (stats.skipped ? `  ${T('건너뜀', 'skipped')} ${stats.skipped}` : '') + '\n' +
    (h ? `${T('호스트', 'Host')} ${h.fps} fps${cap}  ${T('인코딩', 'encode')} ${h.enc} ms  ${T('대기', 'stalls')} ${h.stall}\n` : '') +
    // 진단: '처리'가 튀면 호스트가 막힌 것, '송신'이 튀면 네트워크가 못 받아 준 것
    (h && h.qmax != null ? `${T('호스트 처리 최대', 'host processing max')} ${h.qmax} ms  ${T('송신 대기 최대', 'send wait max')} ${h.wmax} ms\n` : '') +
    // 멈춤 진단(지난 1초 최대): 어느 단계가 멈췄는지 — 30ms 넘으면 호스트 콘솔에도 기록된다
    (h && h.pmax != null
      ? `${T('멈춤 진단 캡처→준비', 'stall check capture→ready')} ${h.pmax} · ${T('인코딩', 'encode')} ${h.encmax} · ${T('소리', 'sound')} ${h.amax} · GC ${h.gcmax} · ${T('루프', 'loop')} ${h.lagmax} ms\n`
      : '') +
    `${T('소리', 'Sound')} ${snd}`;
  // 세로 화면처럼 좁으면 줄을 접는다: 항목 사이(두 칸 띄움, ' · ' 뒤)에서만 접고 항목 안은 붙여 둔다,
  // 접힌 줄은 들여 써서 다음 줄과 구분 (줄마다 div)
  statsEl.replaceChildren(...text.split('\n').map(line => {
    const d = document.createElement('div');
    d.textContent = line.replace(/(\S) (?=\S)/g, '$1 ').replace(/ · /g, ' · ');
    return d;
  }));
  stats.frames = 0; stats.bytes = 0; stats.latSum = 0; stats.latN = 0; stats.recv = 0; stats.maxGap = 0;
  stats.skipped = 0;
}, 1000);

// ===================================================================
// 입력: 마우스 · 휠 · 터치 (+ 다중 모니터 두 손가락 확대·이동)
// ===================================================================
const viewZoom = {
  scale: 1,
  tx: 0,
  ty: 0,
  clamp() {
    this.scale = Math.min(Math.max(this.scale, 1), 4);
    const sw = window.innerWidth, sh = window.innerHeight;
    const minX = Math.min(0, sw - sw * this.scale);
    const minY = Math.min(0, sh - sh * this.scale);
    this.tx = Math.min(Math.max(this.tx, minX), 0);
    this.ty = Math.min(Math.max(this.ty, minY), 0);
  },
  apply() {
    if (!isMultiActive()) {
      viewportEl.style.transform = '';
      zoomResetBtn.hidden = true;
      return;
    }
    this.clamp();
    if (this.scale <= 1.001 && Math.abs(this.tx) < 0.5 && Math.abs(this.ty) < 0.5) {
      viewportEl.style.transform = '';
    } else {
      viewportEl.style.transform = `translate(${this.tx}px, ${this.ty}px) scale(${this.scale})`;
    }
    zoomResetBtn.hidden = this.scale <= 1.05;
    positionCursor();
  },
  reset() {
    this.scale = 1; this.tx = 0; this.ty = 0;
    this.apply();
  },
  toStage(clientX, clientY) {
    return { x: (clientX - this.tx) / this.scale, y: (clientY - this.ty) / this.scale };
  },
  toScreen(sx, sy) {
    return { x: sx * this.scale + this.tx, y: sy * this.scale + this.ty };
  },
};
zoomResetBtn.addEventListener('click', (e) => { e.stopPropagation(); viewZoom.reset(); });

const isLocked = () => document.pointerLockElement === canvas || document.pointerLockElement === multiStageEl;
const activeSurface = () => (isMultiActive() ? multiStageEl : canvas);
const onSurfaceTarget = (t) => t === canvas || t === multiStageEl || (t && t.closest && !!t.closest('#multi-stage'));
const pressed = new Set();
let relAccX = 0, relAccY = 0;

function multiHit(clientX, clientY, isTouch, clamp, allowGap) {
  const ml = state.multiLayout;
  if (!ml || !ml.tiles.length) return null;
  const pt = viewZoom.toStage(clientX, clientY);
  const px = isTouch ? 0 : 1 / ((window.devicePixelRatio || 1) * viewZoom.scale);
  if (clamp) return L.hitTest(ml, pt.x, pt.y, true, px, isTouch);
  const exact = L.hitTest(ml, pt.x, pt.y, false, px, isTouch);
  if (exact) return exact;
  if (!allowGap) return null;
  let minL = Infinity, minT = Infinity, maxR = -Infinity, maxB = -Infinity;
  for (const t of ml.tiles) {
    if (!L.rectEmpty(t.rect)) {
      minL = Math.min(minL, t.rect.left);
      minT = Math.min(minT, t.rect.top);
      maxR = Math.max(maxR, t.rect.right);
      maxB = Math.max(maxB, t.rect.bottom);
    }
  }
  if (minL < maxR && minT < maxB && pt.x >= minL && pt.x < maxR && pt.y >= minT && pt.y < maxB) {
    return L.hitTest(ml, pt.x, pt.y, true, px, isTouch);
  }
  return null;
}

/** 그림이 나오고 있는 칸인가 (안 보이는 화면을 누르지 않게) */
function isLive(h) {
  const s = h && multiDec.slots.get(h.monitor);
  return !!s && s.hasFrame && !s.staleAt;
}

/** 여러 대 보기에서 마우스를 옮긴다. 옮길 수 없는 자리면 아무것도 보내지 않고 false */
function moveTo(h) {
  if (!isLive(h)) return false;
  send({ t: 'mm', m: h.monitor, x: h.x, y: h.y });
  return true;
}

function norm(e) {
  const r = canvas.getBoundingClientRect();
  if (!r.width || !r.height) return { x: 0, y: 0 };
  if (e.pointerType === 'touch') {
    return {
      x: Math.min(Math.max((e.clientX - r.left) / r.width, 0), 1),
      y: Math.min(Math.max((e.clientY - r.top) / r.height, 0), 1),
    };
  }
  const px = 1 / (window.devicePixelRatio || 1);
  const w = r.width - px, h = r.height - px;
  return {
    x: w > 0 ? Math.min(Math.max((e.clientX - r.left) / w, 0), 1) : 0.5,
    y: h > 0 ? Math.min(Math.max((e.clientY - r.top) / h, 0), 1) : 0.5,
  };
}

function lockPointer() {
  const el = activeSurface();
  try {
    const p = el.requestPointerLock({ unadjustedMovement: true });
    if (p && p.catch) p.catch(() => { try { el.requestPointerLock(); } catch { /* 무시 */ } });
  } catch {
    try { el.requestPointerLock(); } catch { /* 무시 */ }
  }
}

window.addEventListener('pointermove', (e) => {
  if (!state.streaming) return;
  if (e.pointerType === 'touch') { touch.move(e); return; }
  if (isLocked()) {
    relAccX += e.movementX; relAccY += e.movementY;
    const dx = Math.round(relAccX), dy = Math.round(relAccY);
    relAccX -= dx; relAccY -= dy;
    if (dx || dy) send({ t: 'mr', dx, dy });
    return;
  }
  if (e.pointerType === 'mouse') {
    if (e.clientY < 6) showToolbar();
    else if (toolbar.classList.contains('show') && !toolbarTimer &&
      e.clientY > toolbar.getBoundingClientRect().bottom + 40) scheduleHideToolbar(600);
  }
  if (state.settings.mouse !== 'abs') return;
  if (!onSurfaceTarget(e.target) && pressed.size === 0) return;
  if (isMultiActive()) {
    moveTo(multiHit(e.clientX, e.clientY, false, pressed.size > 0, true));
    return;
  }
  const p = norm(e);
  send({ t: 'mm', x: p.x, y: p.y });
});

function onSurfacePointerDown(e) {
  if (e.pointerType === 'touch') { touch.down(e); return; }
  activeSurface().focus();
  hideMenus();
}

function onSurfaceMouseDown(e) {
  e.preventDefault();
  if (!state.streaming) return;
  if (state.settings.mouse === 'rel' && !isLocked()) { lockPointer(); return; }
  if (!isLocked()) {
    if (!isMultiActive()) { const p = norm(e); send({ t: 'mm', x: p.x, y: p.y }); }
    else if (!moveTo(multiHit(e.clientX, e.clientY, false, false, false))) return; // 검은 여백, 빈 모서리, 그림이 없는 칸은 누르지 않는다
  }
  pressed.add(e.button);
  send({ t: 'md', b: e.button });
}

canvas.addEventListener('pointerdown', onSurfacePointerDown);
multiStageEl.addEventListener('pointerdown', onSurfacePointerDown);
canvas.addEventListener('mousedown', onSurfaceMouseDown);
multiStageEl.addEventListener('mousedown', onSurfaceMouseDown);

window.addEventListener('mouseup', (e) => {
  if (!pressed.has(e.button)) return;
  e.preventDefault(); // 뒤로/앞으로 버튼이 브라우저 페이지 이동을 하지 않도록
  if (isMultiActive() && !isLocked()) moveTo(multiHit(e.clientX, e.clientY, false, true, true));
  pressed.delete(e.button);
  send({ t: 'mu', b: e.button });
});

canvas.addEventListener('contextmenu', (e) => e.preventDefault());
multiStageEl.addEventListener('contextmenu', (e) => e.preventDefault());

let wheelX = 0, wheelY = 0;
function onSurfaceWheel(e) {
  e.preventDefault();
  if (!state.streaming) return;
  const f = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 400 : 1;
  wheelY += -e.deltaY * f * 1.2; // 브라우저 100px ≈ Windows 휠 한 칸(120)
  wheelX += e.deltaX * f * 1.2;
  const dy = Math.trunc(wheelY), dx = Math.trunc(wheelX);
  wheelY -= dy; wheelX -= dx;
  if (!dx && !dy) return;
  if (!isMultiActive() || isLocked()) { send({ t: 'wh', dx, dy }); return; } // 게임 모드에서는 원격 커서가 있는 곳에 굴린다
  const h = multiHit(e.clientX, e.clientY, false, false, true);
  if (isLive(h)) send({ t: 'wh', m: h.monitor, dx, dy });
}
canvas.addEventListener('wheel', onSurfaceWheel, { passive: false });
multiStageEl.addEventListener('wheel', onSurfaceWheel, { passive: false });

document.addEventListener('pointerlockchange', () => {
  stageEl.classList.toggle('locked', isLocked());
  positionCursor();
  if (!isLocked() && state.streaming && state.settings.mouse === 'rel') {
    send({ t: 'rel' });
    toast(T('마우스 잠금 해제됨 — 화면을 클릭하면 다시 잠깁니다.', 'Mouse released — click the screen to lock it again.'));
  }
});

// --- 원격 커서 모양: 호스트가 보낸 이미지를 CSS 커서로 써서, 내 마우스는 지연 없이 움직이면서 모양은 원격과 같게 ---
const cursorShapes = new Map(); // 커서 핸들 → { url, url2, css, css2, w, h, hx, hy }
// 고해상도 화면(레티나, 배율 125% 이상 등)이면 2배 그림을 쓰도록 image-set을 쓴다 (지원 안 하면 1배)
const IMAGE_SET = ['image-set', '-webkit-image-set'].find((f) => {
  try { return CSS.supports('cursor', `${f}(url("a.png") 1x, url("b.png") 2x) 0 0, default`); } catch { return false; }
});

function rgbaUrl(b64, w, h) {
  const bytes = Uint8ClampedArray.from(atob(b64), (ch) => ch.charCodeAt(0));
  const cv = document.createElement('canvas');
  cv.width = w;
  cv.height = h;
  cv.getContext('2d').putImageData(new ImageData(bytes, w, h), 0, 0);
  return cv.toDataURL('image/png');
}

function onCursorShape(m) {
  try {
    const url = rgbaUrl(m.rgba, m.w, m.h);
    const url2 = m.rgba2 ? rgbaUrl(m.rgba2, m.w * 2, m.h * 2) : null;
    // 핫스팟은 1배 크기 기준 좌표
    const css = `url(${url}) ${m.hx} ${m.hy}, default`;
    const css2 = url2 && IMAGE_SET ? `${IMAGE_SET}(url(${url}) 1x, url(${url2}) 2x) ${m.hx} ${m.hy}, default` : null;
    cursorShapes.set(m.id, { url, url2, css, css2, w: m.w, h: m.h, hx: m.hx, hy: m.hy });
  } catch (e) {
    console.warn('커서 모양 처리 실패', e);
  }
  applyCursor();
}

function applyCursor() {
  const c = state.cursor;
  const shape = cursorShapes.get(c.id);
  const el = activeSurface();
  // 원격 커서가 숨으면(글자 입력 중, 게임 등) 내 커서도 숨긴다
  el.style.cursor = c.v === false ? 'none' : shape ? shape.css : 'default';
  if (c.v !== false && shape && shape.css2) el.style.cursor = shape.css2; // 브라우저가 못 읽으면 위 값이 남는다
  positionCursor();
}

function positionCursor() {
  const c = state.cursor;
  if (!isLocked() || !c.v) { cursorEl.hidden = true; return; }
  let x, y;
  if (isMultiActive() && state.multiLayout) {
    const ml = state.multiLayout;
    const t = ml.tiles.find((tile) => tile.monitor === c.m);
    if (!t) { cursorEl.hidden = true; return; }
    // 호스트는 cur의 x, y를 (픽셀 / 너비)로 보내므로 left + x * width로 그린다
    const sx = t.rect.left + c.x * L.rectWidth(t.rect);
    const sy = t.rect.top + c.y * L.rectHeight(t.rect);
    const sc = viewZoom.toScreen(sx, sy);
    x = sc.x;
    y = sc.y;
  } else {
    const r = canvas.getBoundingClientRect();
    x = r.left + c.x * r.width;
    y = r.top + c.y * r.height;
  }
  const shape = cursorShapes.get(c.id);
  if (shape) { // 게임 모드(마우스 잠금)에서는 원격 커서 위치에 그 모양을 그린다
    cursorEl.classList.add('img');
    cursorEl.style.backgroundImage = `url(${shape.url2 || shape.url})`; // 2배 그림을 1배 크기로 그려서 선명하게
    cursorEl.style.width = shape.w + 'px';
    cursorEl.style.height = shape.h + 'px';
    x -= shape.hx;
    y -= shape.hy;
  } else {
    cursorEl.classList.remove('img');
    cursorEl.style.backgroundImage = '';
    cursorEl.style.width = '';
    cursorEl.style.height = '';
  }
  cursorEl.style.left = x + 'px';
  cursorEl.style.top = y + 'px';
  cursorEl.hidden = false;
}

// --- 터치: 탭=클릭, 끌기=드래그, 길게 누르기=우클릭, 두 손가락=스크롤(단일)/확대·이동(다중) ---
const touch = {
  pts: new Map(),
  mode: 'idle',
  timer: 0,
  start: null,
  last: null,
  accX: 0,
  accY: 0,
  pinchStartDist: 0,
  pinchStartScale: 1,
  pinchStartStage: null,
  downHit: false,
  center() {
    let x = 0, y = 0;
    for (const p of this.pts.values()) { x += p.x; y += p.y; }
    return { x: x / this.pts.size, y: y / this.pts.size };
  },
  dist() {
    const arr = [...this.pts.values()];
    if (arr.length < 2) return 0;
    return Math.hypot(arr[1].x - arr[0].x, arr[1].y - arr[0].y);
  },
  /** 두 손가락 확대의 기준을 지금 손가락 자리로 (손가락 수가 바뀔 때마다 다시 잡아야 화면이 튀지 않는다) */
  anchorPinch() {
    const c = this.center();
    this.pinchStartDist = Math.max(10, this.dist());
    this.pinchStartScale = viewZoom.scale;
    this.pinchStartStage = viewZoom.toStage(c.x, c.y);
  },
  sendMove(e, clamp) {
    if (isMultiActive()) return moveTo(multiHit(e.clientX, e.clientY, true, clamp, clamp));
    send({ t: 'mm', ...norm(e) });
    return true;
  },
  down(e) {
    e.preventDefault();
    if (!state.streaming) return;
    try { activeSurface().setPointerCapture(e.pointerId); } catch { /* 무시 */ }
    hideMenus();
    this.pts.set(e.pointerId, { x: e.clientX, y: e.clientY });
    if (this.pts.size === 1) {
      this.mode = 'pending';
      this.start = { x: e.clientX, y: e.clientY };
      this.downHit = this.sendMove(e, false);
      clearTimeout(this.timer);
      if (!this.downHit) return;
      this.timer = setTimeout(() => {
        if (this.mode !== 'pending') return;
        send({ t: 'md', b: 2 }); send({ t: 'mu', b: 2 });
        this.mode = 'done';
        if (navigator.vibrate) navigator.vibrate(15);
      }, 550);
    } else if (this.pts.size === 2) {
      clearTimeout(this.timer);
      if (this.mode === 'drag') send({ t: 'mu', b: 0 });
      if (isMultiActive()) {
        this.mode = 'pinch';
        this.anchorPinch();
      } else {
        this.mode = 'scroll';
        this.last = this.center();
        this.accX = 0; this.accY = 0;
      }
    } else if (this.mode === 'pinch') this.anchorPinch();
  },
  move(e) {
    if (!this.pts.has(e.pointerId)) return;
    this.pts.set(e.pointerId, { x: e.clientX, y: e.clientY });
    if (this.mode === 'pending') {
      if (this.downHit && Math.hypot(e.clientX - this.start.x, e.clientY - this.start.y) > 10) {
        clearTimeout(this.timer);
        this.mode = 'drag';
        send({ t: 'md', b: 0 });
        this.sendMove(e, true);
      }
    } else if (this.mode === 'drag') {
      this.sendMove(e, true);
    } else if (this.mode === 'pinch' && this.pts.size >= 2) {
      const c = this.center();
      const d = Math.max(10, this.dist());
      const nextScale = Math.min(Math.max(this.pinchStartScale * (d / this.pinchStartDist), 1), 4);
      viewZoom.scale = nextScale;
      viewZoom.tx = c.x - this.pinchStartStage.x * nextScale;
      viewZoom.ty = c.y - this.pinchStartStage.y * nextScale;
      viewZoom.apply();
    } else if (this.mode === 'scroll' && this.pts.size >= 2) {
      const c = this.center();
      this.accY += (c.y - this.last.y) * 3;
      this.accX += -(c.x - this.last.x) * 3;
      this.last = c;
      const dy = Math.trunc(this.accY), dx = Math.trunc(this.accX);
      this.accY -= dy; this.accX -= dx;
      if (dx || dy) send({ t: 'wh', dx, dy });
    }
  },
  up(e) {
    if (!this.pts.has(e.pointerId)) return;
    this.pts.delete(e.pointerId);
    clearTimeout(this.timer);
    if (this.mode === 'pending' && e.type === 'pointerup' && this.downHit) {
      send({ t: 'md', b: 0 }); send({ t: 'mu', b: 0 });
      this.mode = 'done';
    } else if (this.mode === 'drag') {
      this.sendMove(e, true);
      send({ t: 'mu', b: 0 });
      this.mode = 'done';
    }
    if (this.pts.size === 0) { this.mode = 'idle'; this.downHit = false; }
    else if (this.mode === 'pinch') this.anchorPinch();
  },
};
canvas.addEventListener('pointerup', (e) => { if (e.pointerType === 'touch') touch.up(e); });
canvas.addEventListener('pointercancel', (e) => { if (e.pointerType === 'touch') touch.up(e); });
multiStageEl.addEventListener('pointerup', (e) => { if (e.pointerType === 'touch') touch.up(e); });
multiStageEl.addEventListener('pointercancel', (e) => { if (e.pointerType === 'touch') touch.up(e); });

// ===================================================================
// 시스템 키 (Win, Alt+Tab, Alt+F4, Esc 등) — 단축키로 원격/이 기기 켜고 끄기
// 브라우저는 전체화면일 때만 이 키들을 페이지로 넘겨 준다 (Keyboard Lock API, Chrome/Edge).
// Win+L, Ctrl+Alt+Del은 Windows가 먼저 가져가서 어떤 브라우저도 잡을 수 없다 → 특수키 메뉴(또는 Ctrl+Alt+End)로 보낸다.
// ===================================================================
const canLockKeys = !!(navigator.keyboard && navigator.keyboard.lock);
const SYSKEY_HOTKEY = 'Ctrl+Alt+Shift+K';
const isSysHotkey = (e) => e.ctrlKey && e.altKey && e.shiftKey && !e.metaKey && e.code === 'KeyK';
const isMultiToggleHotkey = (e) => e.ctrlKey && e.altKey && e.shiftKey && !e.metaKey && e.code === 'Digit0';
const isCadHotkey = (e) => e.ctrlKey && e.altKey && !e.shiftKey && !e.metaKey && (e.code === 'End' || e.key === 'End');

function toggleAllInOneHotkey() {
  const deduped = dedupMonitors();
  if (!state.hostMulti) {
    toast(T('이 호스트는 여러 모니터 보기를 지원하지 않습니다.', "This host doesn't support viewing multiple monitors."));
    return;
  }
  if (deduped.length < 2) {
    toast(T('연결된 모니터가 한 대뿐입니다.', 'Only one monitor is connected.'));
    return;
  }
  const cur = effectiveMonitorPref();
  if (cur.mode === 'all') {
    const back = state.prevSinglePref || L.MonitorPref.followPrimary();
    applyUserMonitorPref(back, false);
    const idx = state.activeMonitors[0];
    toast(typeof idx === 'number' ? `${T('모니터', 'Monitor')} ${idx + 1}` : T('주 모니터', 'Primary monitor'));
  } else {
    applyUserMonitorPref(L.MonitorPref.allInOne(), true);
    toast(T('모두 한 창에 보기', 'All in one window'));
  }
}
const sysKeys = {
  // 지금 실제로 원격으로 가고 있는지 (브라우저에서는 설정이 켜져 있어도 창 모드에서는 넘겨 주지 않는다)
  get active() {
    if (state.settings.syskeys === false) return false;
    return canLockKeys && !!document.fullscreenElement;
  },
  async apply() {
    if (!canLockKeys) return;
    try {
      navigator.keyboard.unlock();
      if (!document.fullscreenElement) return;
      if (state.settings.syskeys !== false) await navigator.keyboard.lock();
      else await navigator.keyboard.lock(['Escape']); // 꺼도 Esc는 원격으로 (길게 누르면 전체화면 해제)
    } catch { /* 지원 안 함 */ }
  },
  toggle() {
    if (!canLockKeys) {
      toast(T('이 브라우저는 시스템 키를 원격으로 보낼 수 없습니다 (Chrome이나 Edge 필요).', "This browser can't send system keys to the remote PC (needs Chrome or Edge)."), 3500);
      return;
    }
    const on = !this.active;
    state.settings.syskeys = on;
    store.set('settings', state.settings);
    if (on && !document.fullscreenElement) {
      // 전체화면이 되면 fullscreenchange에서 키를 잡는다 (사용자 입력 안에서 바로 요청해야 허용됨)
      document.documentElement.requestFullscreen({ navigationUI: 'hide' })
        .catch(() => toast(T('전체화면으로 바꾸지 못해 시스템 키를 원격으로 보낼 수 없습니다.', "Couldn't switch to full screen, so system keys can't be sent."), 3500));
      return;
    }
    this.apply();
    syncToolbar();
    toast(on ? T(`시스템 키: 원격 — Win, Alt+Tab 등을 원격 PC로 보냅니다 (${SYSKEY_HOTKEY}로 끄기)`,
      `System keys: remote — Win, Alt+Tab, … go to the remote PC (${SYSKEY_HOTKEY} to turn off)`)
      : T(`시스템 키: 이 기기 — Win, Alt+Tab 등은 이 기기에서 동작합니다 (${SYSKEY_HOTKEY}로 켜기)`,
      `System keys: this device — Win, Alt+Tab, … work on this device (${SYSKEY_HOTKEY} to turn on)`), 3500);
  },
};

// ===================================================================
// 입력: 키보드 (+ Ctrl+V 때 로컬 클립보드를 먼저 보내기)
// ===================================================================
let pasteV = false, pasteTimer = 0;
const swallowed = new Set(); // 이 기기에서 처리한 키 (원격에 누름을 보내지 않았으므로 뗌도 보내지 않음)

// 글자 입력란/선택 상자에 포커스가 있을 때만 키를 원격으로 보내지 않는다.
function isUiTarget(e) {
  const t = e.target;
  return !!(t && t.closest && t.closest('input, select, textarea'));
}

window.addEventListener('keydown', (e) => {
  if (!state.streaming || isUiTarget(e) || !e.code) return;
  if (e.repeat && swallowed.has(e.code)) {
    e.preventDefault();
    return;
  }
  if (isSysHotkey(e)) {
    e.preventDefault();
    swallowed.add(e.code);
    if (!e.repeat) {
      // 원격에는 Ctrl/Alt/Shift만 눌렸다 떼어진 것으로 보이므로 아무 일도 안 하는 키를 끼워 넣는다
      send({ t: 'combo', keys: ['MaskKey'] });
      sysKeys.toggle();
    }
    return;
  }
  if (isMultiToggleHotkey(e)) {
    e.preventDefault();
    swallowed.add(e.code);
    if (!e.repeat) {
      send({ t: 'combo', keys: ['MaskKey'] });
      toggleAllInOneHotkey();
    }
    return;
  }
  if (isCadHotkey(e)) {
    e.preventDefault();
    swallowed.add(e.code);
    if (!e.repeat) {
      send({ t: 'combo', keys: ['MaskKey'] });
      cad.trigger();
    }
    return;
  }
  if (e.ctrlKey && !e.altKey && e.code === 'KeyV' && !e.repeat) {
    // 기본 동작을 막지 않으면 브라우저가 paste 이벤트로 로컬 클립보드를 넘겨준다.
    pasteV = true;
    clearTimeout(pasteTimer);
    pasteTimer = setTimeout(() => { if (pasteV) { pasteV = false; send({ t: 'kd', c: 'KeyV' }); } }, 120);
    return;
  }
  e.preventDefault();
  if (!e.repeat) swallowed.delete(e.code);
  send({ t: 'kd', c: e.code });
}, true);

window.addEventListener('keyup', (e) => {
  if (!state.streaming || isUiTarget(e) || !e.code) return;
  e.preventDefault();
  if (swallowed.delete(e.code)) return;
  if (e.code === 'KeyV' && pasteV) { pasteV = false; clearTimeout(pasteTimer); send({ t: 'kd', c: 'KeyV' }); }
  send({ t: 'ku', c: e.code });
}, true);

window.addEventListener('paste', (e) => {
  if (!pasteV) return;
  e.preventDefault();
  pasteV = false;
  clearTimeout(pasteTimer);
  const text = e.clipboardData && e.clipboardData.getData('text/plain');
  if (text) send({ t: 'clip', text });
  send({ t: 'kd', c: 'KeyV' });
});

function releaseAll() {
  if (!state.streaming) return;
  pressed.clear();
  swallowed.clear();
  send({ t: 'rel' });
}
window.addEventListener('blur', releaseAll);
document.addEventListener('visibilitychange', () => { if (document.hidden) releaseAll(); });

// ===================================================================
// 도구 모음
// ===================================================================
let toolbarTimer = 0;
function showToolbar() {
  toolbar.classList.add('show');
  clearTimeout(toolbarTimer);
  toolbarTimer = 0;
}
function scheduleHideToolbar(ms = 1200) {
  clearTimeout(toolbarTimer);
  toolbarTimer = setTimeout(() => {
    toolbarTimer = 0;
    if (toolbar.matches(':hover') || !$('#keys-menu').hidden || !$('#monitor-pick-menu').hidden) return;
    if (document.activeElement && document.activeElement.tagName === 'SELECT' && toolbar.contains(document.activeElement)) return;
    toolbar.classList.remove('show');
  }, ms);
}
toolbar.addEventListener('mouseenter', showToolbar);
toolbar.addEventListener('mouseleave', () => scheduleHideToolbar());
$('#handle').addEventListener('click', () => {
  if (toolbar.classList.contains('show')) { toolbar.classList.remove('show'); hideMenus(); } else showToolbar();
});

function hideMenus() {
  $('#keys-menu').hidden = true;
  $('#monitor-pick-menu').hidden = true;
}

function monitorOptionLabel(m) {
  return `${m.index + 1}${m.primary ? T(' (주)', ' (primary)') : ''} ${m.width}×${m.height}`;
}

function fillMonitorPickList() {
  const list = $('#monitor-pick-list');
  if (!list) return;
  const focused = list.contains(document.activeElement) ? document.activeElement.dataset.key : null;
  list.textContent = '';
  const deduped = dedupMonitors();
  for (const m of deduped) {
    const label = document.createElement('label');
    label.className = 'monitor-pick-item';
    const cb = document.createElement('input');
    cb.type = 'checkbox';
    cb.dataset.key = L.keyIn(m, state.monitors);
    const checked = state.activeMonitors.includes(m.index);
    cb.checked = checked;
    const locked = checked && state.activeMonitors.length <= 1;
    cb.disabled = locked;
    if (locked) label.classList.add('disabled');
    cb.addEventListener('change', () => {
      const next = [];
      for (const dm of deduped) {
        const wasOn = state.activeMonitors.includes(dm.index);
        const nowOn = dm.index === m.index ? cb.checked : wasOn;
        if (nowOn) next.push(dm);
      }
      if (!next.length) { cb.checked = true; return; }
      const pref = next.length === 1
        ? L.MonitorPref.single(L.keyIn(next[0], state.monitors))
        : L.MonitorPref.subset(next.map((x) => L.keyIn(x, state.monitors)));
      applyUserMonitorPref(pref, true);
    });
    const text = document.createElement('span');
    text.textContent = monitorOptionLabel(m);
    label.append(cb, text);
    list.appendChild(label);
    if (cb.dataset.key === focused) cb.focus(); // 새로 그려도 키보드로 이어서 고를 수 있게 (놓치면 누른 키가 원격으로 간다)
  }
}

let monitorsLate = false; // 목록이 바뀌었지만 고르는 창이 열려 있어 아직 다시 안 채웠다
function fillMonitors(force = false) {
  const sel = $('#sel-monitor');
  const deduped = dedupMonitors();
  if (deduped.length < 3) $('#monitor-pick-menu').hidden = true;
  fillMonitorPickList();
  // 고르는 창이 열려 있을 때 바꾸면 보고 고른 것과 다른 모니터가 골라질 수 있다 (휴대폰은 몇 번째인지로 고른다)
  monitorsLate = !force && document.activeElement === sel;
  if (monitorsLate) { syncToolbar(); return; }
  sel.innerHTML = '';
  for (const m of deduped) {
    const o = document.createElement('option');
    o.value = String(m.index);
    o.dataset.key = L.keyIn(m, state.monitors);
    o.textContent = monitorOptionLabel(m);
    sel.appendChild(o);
  }
  if (state.hostMulti && deduped.length >= 2) {
    const allOpt = document.createElement('option');
    allOpt.value = 'all';
    allOpt.textContent = T('모두 보기', 'All monitors');
    sel.appendChild(allOpt);
    if (deduped.length >= 3) {
      const pickOpt = document.createElement('option');
      pickOpt.value = 'pick';
      pickOpt.textContent = T('골라서 보기…', 'Pick monitors…');
      sel.appendChild(pickOpt);
    }
  }
  syncToolbar();
}
$('#sel-monitor').addEventListener('blur', () => { if (monitorsLate) fillMonitors(true); });

function syncToolbar() {
  const s = state.settings;
  const deduped = dedupMonitors();
  const pref = effectiveMonitorPref();
  const selMon = $('#sel-monitor');
  if (monitorsLate) {
    // 옛 목록이 열려 있다: 닫힌 뒤 새 목록과 함께 맞춘다
  } else if (state.hostMulti && !state.multiFallback && deduped.length >= 2 && pref.mode === 'all') {
    selMon.value = 'all';
  } else if (state.hostMulti && !state.multiFallback && deduped.length >= 3 && pref.mode === 'pick') {
    selMon.value = 'pick';
  } else {
    const active = state.activeMonitors[0];
    selMon.value = String(typeof active === 'number' ? active : (state.video.monitor ?? s.monitor));
  }
  const pickBtn = $('#btn-monitor-pick');
  if (pickBtn) {
    pickBtn.hidden = !(state.hostMulti && deduped.length >= 3 && pref.mode === 'pick');
  }
  $('#sel-fps').value = String(s.fps);
  $('#sel-bitrate').value = String(s.bitrate);
  $('#sel-scale').value = String(s.scale);
  $('#sel-codec').value = s.codec || 'auto';
  $('#sel-transport').value = s.transport === 'udp' ? 'udp' : 'tcp';
  const rel = s.mouse === 'rel';
  $('#btn-mouse').textContent = rel ? T('마우스: 게임', 'Mouse: game') : T('마우스: 데스크톱', 'Mouse: desktop');
  $('#btn-mouse').classList.toggle('on', rel);
  $('#btn-stats').classList.toggle('on', !!s.stats);
  $('#btn-audio').textContent = s.audio ? T('소리: 켬', 'Sound: on') : T('소리: 끔', 'Sound: off');
  $('#btn-audio').classList.toggle('on', !!s.audio);
  $('#btn-audio').disabled = state.authed && !state.audioAvail;
  statsEl.hidden = !s.stats;
  $('#btn-full').textContent = document.fullscreenElement ? T('전체화면 해제', 'Exit full screen') : T('전체화면', 'Full screen');
  const sk = sysKeys.active;
  $('#btn-syskeys').textContent = sk ? T('시스템 키: 원격', 'System keys: remote') : T('시스템 키: 이 기기', 'System keys: local');
  $('#btn-syskeys').classList.toggle('on', sk);
  $('#btn-syskeys').disabled = !canLockKeys;
  display.syncModeSelect();
  cad.syncUI();
  positionKeysMenu();
}

$('#sel-monitor').addEventListener('change', (e) => {
  const v = e.target.value;
  if (v === 'all') {
    applyUserMonitorPref(L.MonitorPref.allInOne(), true);
  } else if (v === 'pick') {
    const deduped = dedupMonitors();
    const curPref = effectiveMonitorPref();
    if (curPref.mode !== 'pick') {
      const seed = state.activeMonitors.length >= 2
        ? state.activeMonitors.map((idx) => deduped.find((m) => m.index === idx)).filter(Boolean)
        : deduped.slice(0, 2);
      if (seed.length >= 2) {
        applyUserMonitorPref(L.MonitorPref.subset(seed.map((m) => L.keyIn(m, state.monitors))), true);
      }
    }
    fillMonitorPickList();
    $('#keys-menu').hidden = true;
    const pm = $('#monitor-pick-menu');
    pm.hidden = false;
    positionMenu(pm);
    e.target.blur();
    return;
  } else {
    applyUserMonitorPref(L.MonitorPref.single(e.target.options[e.target.selectedIndex].dataset.key), false);
  }
  e.target.blur();
  activeSurface().focus();
});

$('#btn-monitor-pick').addEventListener('click', (e) => {
  e.stopPropagation();
  $('#keys-menu').hidden = true;
  fillMonitorPickList();
  const pm = $('#monitor-pick-menu');
  pm.hidden = !pm.hidden;
  if (!pm.hidden) positionMenu(pm);
});
$('#monitor-pick-close').addEventListener('click', () => {
  $('#monitor-pick-menu').hidden = true;
  activeSurface().focus();
});

for (const [id, key] of [['#sel-fps', 'fps'], ['#sel-bitrate', 'bitrate'], ['#sel-scale', 'scale']]) {
  $(id).addEventListener('change', (e) => {
    applySettings({ [key]: +e.target.value });
    e.target.blur();
    activeSurface().focus();
  });
}

$('#sel-codec').addEventListener('change', (e) => {
  applySettings({ codec: e.target.value });
  e.target.blur();
  canvas.focus();
});

$('#btn-bench').addEventListener('click', () => bench.start(true));

// ===================================================================
// 원격 PC 해상도 — 원격 PC의 실제 화면 해상도를 바꾼다 (연결을 끊으면 원래대로 돌아감)
// ===================================================================
const display = {
  monitor: null, // 해상도 목록을 받은 모니터
  info: null, // { cur, orig, list, changed }
  autoKey: '', // 이번 연결에서 저장된 설정을 이미 적용한 모니터
  locked: false, // 여러 대 보기라 고르지 못하게 해 두었다

  reset() { this.monitor = null; this.info = null; this.autoKey = ''; },

  onVideo(monitor) {
    if (monitor === this.monitor) return;
    this.monitor = monitor;
    send({ t: 'modes' });
  },

  // '이 기기에 맞춤': 이 기기 화면(실제 픽셀)과 가로세로 비율이 가장 가까운 해상도 중, 화면 안에 들어가는 가장 큰 것
  fitMode(list) {
    const dpr = window.devicePixelRatio || 1;
    const tw = Math.round(screen.width * dpr), th = Math.round(screen.height * dpr);
    const ar = Math.log(tw / th);
    const diff = (m) => Math.abs(Math.log(m.w / m.h) - ar);
    const best = Math.min(...list.map(diff));
    const group = list.filter((m) => diff(m) <= best + 0.02);
    const fits = group.filter((m) => m.w <= tw && m.h <= th);
    return fits.length ? fits[0] : group[group.length - 1]; // 목록은 큰 것부터
  },

  target(pref, info) {
    if (!pref) return null;
    if (pref === 'fit') return this.fitMode(info.list);
    const [w, h] = pref.split('x').map(Number);
    return info.list.find((m) => m.w === w && m.h === h) || null;
  },

  onModes(m) {
    if (isMultiActive()) { this.monitor = null; return; } // 한 대 보기로 돌아오면 다시 묻는다
    this.info = m;
    this.fill();
    // 저장해 둔 설정(맞춤/특정 해상도)이 있으면 연결할 때 모니터마다 한 번 적용
    const key = String(m.monitor);
    if (this.autoKey !== key) {
      this.autoKey = key;
      const t = this.target(state.settings.display, m);
      if (t && (t.w !== m.cur.w || t.h !== m.cur.h)) this.apply(t);
    }
  },

  syncModeSelect() {
    if (this.locked === isMultiActive()) return;
    this.locked = !this.locked;
    const sel = $('#sel-mode'), wrap = sel.parentElement;
    if (this.locked) {
      sel.disabled = true;
      const reason = T(
        '여러 모니터를 한 화면에 볼 때는 어느 모니터의 해상도를 바꿀지 애매해서 막아 두었습니다. 한 대만 보기로 바꾼 뒤 사용하세요.',
        'Resolution switching is disabled while viewing multiple monitors so it stays unambiguous. Switch to a single monitor first.',
      );
      sel.title = reason;
      if (wrap) wrap.title = reason;
      sel.innerHTML = '';
      const o = document.createElement('option');
      o.value = '';
      o.textContent = T('한 대 볼 때만', 'Single monitor only');
      sel.appendChild(o);
      return;
    }
    sel.disabled = false;
    const normalTitle = T('원격 PC 화면의 실제 해상도를 바꿉니다. 연결을 끊으면 원래대로 돌아갑니다', "Changes the remote PC's actual resolution. It goes back when you disconnect");
    sel.title = normalTitle;
    if (wrap) wrap.title = normalTitle;
    if (this.info) this.fill();
    else {
      sel.innerHTML = '';
      const o = document.createElement('option');
      o.value = '';
      o.textContent = T('원래대로', 'Original');
      sel.appendChild(o);
    }
  },

  fill() {
    const sel = $('#sel-mode'), m = this.info;
    if (!m || isMultiActive()) return;
    sel.innerHTML = '';
    const add = (value, text) => {
      const o = document.createElement('option');
      o.value = value;
      o.textContent = text;
      sel.appendChild(o);
    };
    add('', `${T('원래대로', 'Original')} (${m.orig.w}×${m.orig.h})`);
    const fit = this.fitMode(m.list);
    if (fit) add('fit', `${T('이 기기에 맞춤', 'Fit this device')} (${fit.w}×${fit.h})`);
    for (const x of m.list) add(`${x.w}x${x.h}`, `${x.w}×${x.h}`);
    const pref = state.settings.display || '';
    sel.value = [...sel.options].some((o) => o.value === pref) ? pref : '';
  },

  apply(t) {
    if (t) send({ t: 'set_mode', w: t.w, h: t.h });
    else send({ t: 'set_mode', reset: true });
    toast(t ? T(`원격 PC 해상도를 ${t.w}×${t.h}(으)로 바꾸는 중… (연결을 끊으면 원래대로)`, `Changing the remote PC's resolution to ${t.w}×${t.h}… (restored when you disconnect)`)
    : T('원격 PC 해상도를 원래대로 되돌리는 중…', "Restoring the remote PC's resolution…"));
  },
};

$('#sel-mode').addEventListener('change', (e) => {
  const pref = e.target.value;
  state.settings.display = pref;
  store.set('settings', state.settings);
  if (display.info) {
    const t = display.target(pref, display.info);
    if (t) display.apply(t);
    else if (display.info.changed) display.apply(null);
  }
  e.target.blur();
  canvas.focus();
});

// ===================================================================
// 파일 주고받기 — 목록은 WebSocket으로, 전송은 일회용 HTTP 주소로 (브라우저가 진행률·저장 처리)
// ===================================================================
function fmtSize(n) {
  if (n < 1024) return `${n} B`;
  const u = ['KB', 'MB', 'GB', 'TB'];
  let i = -1;
  do { n /= 1024; i++; } while (n >= 1024 && i < u.length - 1);
  return `${n.toFixed(n < 10 ? 1 : 0)} ${u[i]}`;
}

const fileUI = {
  panel: $('#file-panel'),
  path: null, // null = 호스트의 다운로드 폴더, '' = 드라이브 목록(내 PC)
  parent: null,
  nextId: 1,
  pending: new Map(), // 업로드 id → File
  open() {
    this.panel.hidden = false;
    this.list(this.path);
  },
  close() {
    this.panel.hidden = true;
    canvas.focus();
  },
  list(path) { send({ t: 'ls', path }); },
  join(name) {
    if (!this.path) return name; // 드라이브 목록에서는 이름이 곧 경로 (예: C:\)
    return this.path.endsWith('\\') ? this.path + name : `${this.path}\\${name}`;
  },
  onList(m) {
    if (m.error) { toast(m.error); return; }
    this.path = m.path;
    this.parent = m.parent;
    $('#fp-path').textContent = m.path || T('내 PC (드라이브)', 'This PC (drives)');
    $('#fp-up').disabled = m.parent === null || m.parent === undefined;
    const ul = $('#fp-list');
    ul.innerHTML = '';
    if (!m.entries.length) {
      const li = document.createElement('li');
      li.className = 'empty';
      li.textContent = T('비어 있음', 'Empty');
      ul.appendChild(li);
    }
    for (const e of m.entries) {
      const li = document.createElement('li');
      li.className = e.d ? 'dir' : 'file';
      const nm = document.createElement('span');
      nm.className = 'nm';
      nm.textContent = e.n;
      const sz = document.createElement('span');
      sz.className = 'sz';
      sz.textContent = e.d ? '' : fmtSize(e.s);
      li.append(nm, sz);
      li.title = e.d ? T('열기', 'Open') : T('이 기기로 받기', 'Download to this device');
      li.addEventListener('click', () => (e.d ? this.list(this.join(e.n)) : this.download(e.n)));
      ul.appendChild(li);
    }
  },
  download(name) {
    send({ t: 'dl', path: this.join(name) });
  },
  onDownload(m) {
    if (m.error) { toast(m.error); return; }
    const a = document.createElement('a');
    a.href = m.url;
    a.download = m.name;
    document.body.appendChild(a);
    a.click();
    a.remove();
    this.addRow(`dl${Date.now()}`, `${T('받기', 'Download')}: ${m.name}`, `${fmtSize(m.size)} · ${T('브라우저 다운로드', 'browser download')}`, 'ok');
  },
  upload(fileList) {
    if (!fileList || !fileList.length) return;
    for (const f of fileList) {
      const id = this.nextId++;
      this.pending.set(id, f);
      this.addRow(`ul${id}`, `${T('보내기', 'Send')}: ${f.name}`, T('준비 중…', 'Preparing…'));
      send({ t: 'ul', id, dir: this.path || '', name: f.name, size: f.size });
    }
    if (this.panel.hidden) this.open();
  },
  onUploadTicket(m) {
    const f = this.pending.get(m.id);
    this.pending.delete(m.id);
    if (m.error || !f) { this.setRow(`ul${m.id}`, m.error || T('취소됨', 'Cancelled'), 'err'); return; }
    const xhr = new XMLHttpRequest();
    xhr.open('POST', m.url);
    xhr.upload.onprogress = (e) => {
      if (e.lengthComputable) this.setRow(`ul${m.id}`, `${Math.floor((e.loaded / e.total) * 100)}% / ${fmtSize(e.total)}`);
    };
    xhr.onload = () => {
      let r = {};
      try { r = JSON.parse(xhr.responseText); } catch { /* 무시 */ }
      if (xhr.status === 200) {
        this.setRow(`ul${m.id}`, `${T('완료', 'Done')} → ${r.path}`, 'ok');
        if (!this.panel.hidden) this.list(this.path);
      } else {
        this.setRow(`ul${m.id}`, `${T('실패', 'Failed')}: ${r.error || xhr.status}`, 'err');
      }
    };
    xhr.onerror = () => this.setRow(`ul${m.id}`, T('실패: 연결 끊김', 'Failed: disconnected'), 'err');
    xhr.send(f);
  },
  addRow(key, label, status, cls = '') {
    const li = document.createElement('li');
    li.dataset.key = key;
    const a = document.createElement('span');
    a.textContent = label;
    const b = document.createElement('span');
    b.className = `st ${cls}`;
    b.textContent = status;
    li.append(a, b);
    $('#fp-transfers').prepend(li);
  },
  setRow(key, status, cls = '') {
    const li = $('#fp-transfers').querySelector(`[data-key="${key}"]`);
    if (!li) return;
    const b = li.querySelector('.st');
    b.textContent = status;
    b.className = `st ${cls}`;
  },
};

$('#btn-files').addEventListener('click', () => (fileUI.panel.hidden ? fileUI.open() : fileUI.close()));
$('#fp-close').addEventListener('click', () => fileUI.close());
$('#fp-up').addEventListener('click', () => fileUI.list(fileUI.parent));
$('#fp-drives').addEventListener('click', () => fileUI.list(''));
$('#fp-home').addEventListener('click', () => fileUI.list(null));
$('#fp-upload').addEventListener('click', () => $('#file-input').click());
$('#file-input').addEventListener('change', (e) => { fileUI.upload(e.target.files); e.target.value = ''; });

// 화면에 파일을 끌어다 놓으면 원격 PC의 지금 폴더(처음엔 다운로드 폴더)로 보낸다
const dropHint = $('#drop-hint');
let dragDepth = 0;
const hasFiles = (e) => e.dataTransfer && [...e.dataTransfer.types].includes('Files');
window.addEventListener('dragenter', (e) => {
  if (!state.streaming || !hasFiles(e)) return;
  e.preventDefault();
  dragDepth++;
  dropHint.hidden = false;
});
window.addEventListener('dragover', (e) => { if (state.streaming && hasFiles(e)) e.preventDefault(); });
window.addEventListener('dragleave', () => {
  dragDepth = Math.max(0, dragDepth - 1);
  if (!dragDepth) dropHint.hidden = true;
});
window.addEventListener('drop', (e) => {
  if (!state.streaming || !hasFiles(e)) return;
  e.preventDefault();
  dragDepth = 0;
  dropHint.hidden = true;
  fileUI.upload(e.dataTransfer.files);
});
$('#bench-close').addEventListener('click', () => { $('#bench-panel').hidden = true; canvas.focus(); });

$('#sel-transport').addEventListener('change', (e) => {
  const t = e.target.value;
  Object.assign(state.settings, { transport: t });
  store.set('settings', state.settings);
  if (t === 'udp') startWT(); else stopWT();
  e.target.blur();
  canvas.focus();
});

$('#btn-mouse').addEventListener('click', () => {
  const rel = state.settings.mouse !== 'rel';
  applySettings({ mouse: rel ? 'rel' : 'abs' });
  if (rel) toast(T('게임 모드: 화면을 클릭하면 마우스가 잠깁니다. 해제는 Esc.', 'Game mode: click the screen to lock the mouse. Esc releases it.'), 3500);
  else if (document.pointerLockElement) document.exitPointerLock();
});

$('#btn-stats').addEventListener('click', () => applySettings({ stats: !state.settings.stats }));

$('#btn-audio').addEventListener('click', () => {
  const on = !state.settings.audio;
  if (on) { audio.init(); audio.resume(); } // 클릭 안에서 AudioContext를 깨운다
  if (on && isLoopback) toast(T('같은 PC에서 접속 중이라 소리가 메아리처럼 되돌아올 수 있습니다.', "You're connected from the same PC, so the sound may echo."), 4000);
  applySettings({ audio: on });
});

function positionMenu(menu) {
  if (!menu || menu.hidden) return;
  menu.style.left = '';
  menu.style.right = '';
  menu.style.maxHeight = '';
  const r0 = menu.getBoundingClientRect();
  const tb = toolbar.getBoundingClientRect();
  // #toolbar가 transform transition으로 내려오는 중이어도 최종 위치 기준으로 높이를 잡는다
  const top = toolbar.classList.contains('show')
    ? Math.max(r0.top, toolbar.offsetTop + (r0.top - tb.top))
    : r0.top;
  const vv = window.visualViewport;
  const bottom = vv ? Math.min(window.innerHeight, vv.offsetTop + vv.height) : window.innerHeight;
  menu.style.maxHeight = Math.max(80, Math.floor(bottom - top - 8)) + 'px';
  if (window.innerWidth <= 640) return;
  const r = menu.getBoundingClientRect();
  if (r.right > window.innerWidth - 12) {
    menu.style.left = 'auto';
    menu.style.right = '0';
    const r2 = menu.getBoundingClientRect();
    if (r2.left < 8) {
      menu.style.left = (8 - r.left) + 'px';
      menu.style.right = 'auto';
    }
  }
}

function positionKeysMenu() {
  positionMenu($('#keys-menu'));
  positionMenu($('#monitor-pick-menu'));
}

if (window.visualViewport) {
  window.visualViewport.addEventListener('resize', positionKeysMenu);
  window.visualViewport.addEventListener('scroll', positionKeysMenu);
}
toolbar.addEventListener('transitionend', (e) => {
  if (e.propertyName === 'transform') positionKeysMenu();
});

$('#btn-keys').addEventListener('click', (e) => {
  e.stopPropagation();
  $('#monitor-pick-menu').hidden = true;
  const menu = $('#keys-menu');
  menu.hidden = !menu.hidden;
  if (!menu.hidden) positionKeysMenu();
});
$('#keys-menu').addEventListener('click', (e) => {
  const b = e.target.closest('button[data-combo], button[data-cmd]');
  if (!b || b.disabled) return;
  if (b.dataset.cmd === 'cad') cad.trigger();
  else if (b.dataset.cmd) send({ t: b.dataset.cmd });
  else send({ t: 'combo', keys: b.dataset.combo.split(',') });
  hideMenus();
  canvas.focus();
});

$('#btn-full').addEventListener('click', async () => {
  try {
    if (document.fullscreenElement) await document.exitFullscreen();
    else await document.documentElement.requestFullscreen({ navigationUI: 'hide' });
  } catch { toast(T('이 브라우저에서는 전체화면을 쓸 수 없습니다.', "Full screen isn't available in this browser.")); }
});
document.addEventListener('fullscreenchange', () => {
  syncToolbar();
  layout();
  // 전체화면에서는 Win, Alt+Tab 같은 키도 원격으로 보낼 수 있다 (시스템 키 설정에 따라)
  sysKeys.apply();
  if (!document.fullscreenElement) return;
  if (sysKeys.active) {
    toast(T(`전체화면: Win, Alt+Tab 등도 원격으로 보냅니다 (${SYSKEY_HOTKEY}로 끄기). Esc를 길게 누르면 빠져나옵니다.`,
      `Full screen: Win, Alt+Tab, … also go to the remote PC (${SYSKEY_HOTKEY} to turn off). Hold Esc to exit.`), 4000);
  } else {
    toast(T(`전체화면: Esc를 길게 누르면 빠져나옵니다. 시스템 키는 ${SYSKEY_HOTKEY}로 원격에 보낼 수 있습니다.`,
      `Full screen: hold Esc to exit. ${SYSKEY_HOTKEY} sends system keys to the remote PC.`), 4000);
  }
});

$('#btn-syskeys').addEventListener('click', () => {
  sysKeys.toggle();
  canvas.focus();
});

$('#btn-exit').addEventListener('click', disconnect);

// --- 텍스트 입력 바 (휴대폰/한글 직접 입력용) ---
const textbar = $('#textbar'), textInput = $('#text-input');
$('#btn-text').addEventListener('click', () => {
  textbar.hidden = !textbar.hidden;
  if (!textbar.hidden) textInput.focus();
});
textbar.addEventListener('submit', (e) => {
  e.preventDefault();
  if (textInput.value) send({ t: 'type', text: textInput.value });
  textInput.value = '';
});
textbar.addEventListener('click', (e) => {
  const b = e.target.closest('button[data-key]');
  if (b) send({ t: 'combo', keys: [b.dataset.key] });
});
$('#text-close').addEventListener('click', () => { textbar.hidden = true; canvas.focus(); });

document.addEventListener('click', (e) => {
  if (!e.target.closest('.menu-wrap')) hideMenus();
});

// ===================================================================
// 로그인
// ===================================================================
$('#host-hint').textContent = location.host;
if (!hasWebCodecs) {
  const w = $('#codec-warn');
  w.hidden = false;
  w.textContent = window.isSecureContext
    ? T('이 브라우저는 WebCodecs를 지원하지 않아 JPEG 모드(느림)로 동작합니다. 최신 Chrome/Edge/Safari를 권장합니다.',
      "This browser doesn't support WebCodecs, so it runs in slow JPEG mode. A recent Chrome, Edge or Safari is recommended.")
    : T('HTTPS가 아니라서 하드웨어 디코딩을 못 쓰고 JPEG 모드(느림)로 동작합니다. https:// 주소로 접속하세요.',
      "Not HTTPS, so hardware decoding is unavailable and it runs in slow JPEG mode. Use the https:// address.");
}

$('#login-form').addEventListener('submit', (e) => {
  e.preventDefault();
  state.pw = $('#pw').value;
  state.remember = $('#remember').checked;
  $('#pw').value = '';
  if (state.settings.audio) { audio.init(); audio.resume(); } // 접속 버튼 클릭 = 소리 재생 허용
  $('#login-error').textContent = '';
  $('#login-btn').disabled = true;
  $('#login-btn').textContent = T('연결 중…', 'Connecting…');
  connect();
});

if (state.token) {
  $('#login-btn').disabled = true;
  $('#login-btn').textContent = T('연결 중…', 'Connecting…');
  connect();
} else {
  showLogin('');
}
