'use strict';
/* 다중 모니터 배치 계산 모듈 (rust/crates/viewer/src/layout.rs 의 1:1 이식, DOM 의존 없음).
 * - 정수 스냅, 빈 띠 줄이기, 복제 모니터 합치기, snap_to_video, MonitorPref(reconcile/rawMode 보존),
 *   fitSizes, hitTest, monitorToWindow가 Rust 쪽과 픽셀 단위로 같게 동작한다.
 */
(function (root) {
  function roundHalfAway(v) {
    return v < 0 ? -Math.round(-v) : Math.round(v);
  }

  function normScale(s) {
    return typeof s === 'number' && Number.isFinite(s) && s > 0 ? s : 1.0;
  }

  function rectKey(m) {
    return `rect:${m.left},${m.top},${m.width}x${m.height}`;
  }

  function geomKey(m) {
    return `${m.left},${m.top},${m.width},${m.height}`;
  }

  function isValidMonitor(m) {
    return !!m && m.width > 0 && m.height > 0;
  }

  function normalizeMonitor(raw) {
    if (!raw || typeof raw !== 'object' || typeof raw.index !== 'number' || !Number.isFinite(raw.index)) return null;
    const width = Math.max(0, Math.trunc(Number(raw.width) || 0));
    const height = Math.max(0, Math.trunc(Number(raw.height) || 0));
    const left = Math.trunc(Number(raw.left) || 0);
    const top = Math.trunc(Number(raw.top) || 0);
    return {
      index: Math.max(0, Math.trunc(raw.index)),
      id: typeof raw.id === 'string' ? raw.id : '',
      name: typeof raw.name === 'string' ? raw.name : '',
      left,
      top,
      width,
      height,
      primary: !!raw.primary,
      scale: normScale(typeof raw.scale === 'number' ? Math.fround(raw.scale) : 1.0),
    };
  }

  function listFromJson(v) {
    const arr = Array.isArray(v) ? v : (v && Array.isArray(v.list) ? v.list : null);
    if (!arr) return [];
    const out = [];
    for (const item of arr) {
      const m = normalizeMonitor(item);
      if (m) out.push(m);
    }
    return out;
  }

  function dedupValidMonitors(monitors) {
    const out = [];
    const posByGeom = new Map();
    for (const m of monitors) {
      if (!isValidMonitor(m)) continue;
      const g = geomKey(m);
      if (posByGeom.has(g)) {
        const pos = posByGeom.get(g);
        if (m.primary && !out[pos].primary) out[pos] = m;
      } else {
        posByGeom.set(g, out.length);
        out.push(m);
      }
    }
    return out;
  }

  function stableKey(m) {
    const id = (m.id || '').trim();
    if (id) return id;
    const name = (m.name || '').trim();
    if (name) return name;
    return rectKey(m);
  }

  function keyIn(m, monitors) {
    const base = stableKey(m);
    if (!(m.id || '').trim() && !(m.name || '').trim()) return base;
    const valid = dedupValidMonitors(monitors);
    const baseLow = base.toLowerCase();
    let dupCount = 0;
    for (const x of valid) if (stableKey(x).toLowerCase() === baseLow) dupCount++;
    return dupCount > 1 ? `${base}@${rectKey(m)}` : base;
  }

  const KNOWN_MODES = new Set(['single', 'all', 'pick', 'windows']);

  function cleanKeys(keys) {
    const out = [];
    const seen = new Set();
    for (const raw of keys || []) {
      if (typeof raw !== 'string') continue;
      const t = raw.trim();
      if (!t) continue;
      const low = t.toLowerCase();
      if (!seen.has(low)) { seen.add(low); out.push(t); }
    }
    return out;
  }

  class MonitorPref {
    constructor(mode = 'single', selected = [], rawMode = null) {
      this.mode = mode;
      this.selected = selected;
      this.rawMode = rawMode;
    }
    static followPrimary() { return new MonitorPref('single', [], null); }
    static single(key) { return new MonitorPref('single', cleanKeys([key]), null); }
    static allInOne() { return new MonitorPref('all', [], null); }
    static subset(keys) { return new MonitorPref('pick', cleanKeys(keys), null); }
    static fromLegacyIndex(monitor, monitors) {
      if (typeof monitor !== 'number' || monitor < 0) return MonitorPref.followPrimary();
      const valid = dedupValidMonitors(monitors);
      const idx = Math.trunc(monitor);
      const chosen = valid.find((m) => m.index === idx)
        || valid.find((m) => m.primary)
        || valid[0];
      return chosen ? MonitorPref.single(keyIn(chosen, monitors)) : MonitorPref.followPrimary();
    }
    static fromJson(v) {
      if (!v || typeof v !== 'object' || Array.isArray(v)) return MonitorPref.followPrimary();
      if (typeof v.mode !== 'string') return MonitorPref.followPrimary();
      const modeRaw = v.mode.trim();
      if (!modeRaw) return MonitorPref.followPrimary();
      const selected = Array.isArray(v.selected) ? cleanKeys(v.selected) : [];
      const low = modeRaw.toLowerCase();
      if (KNOWN_MODES.has(low)) return new MonitorPref(low, selected, null);
      return new MonitorPref('single', selected, modeRaw);
    }
    toJson() {
      return { mode: this.rawMode !== null ? this.rawMode : this.mode, selected: this.selected.slice() };
    }
    reconcile(monitors) {
      const valid = dedupValidMonitors(monitors);
      if (!valid.length) return [];
      const primary = valid.find((m) => m.primary) || valid[0];
      if (this.rawMode !== null) return [primary.index];

      const validByGeom = new Map();
      for (const v of valid) validByGeom.set(geomKey(v), v);
      const repOf = (m) => validByGeom.get(geomKey(m)) || primary;
      const keyMap = monitors.filter(isValidMonitor).map((m) => [m, keyIn(m, monitors)]);

      const matched = [];
      for (const rawKey of this.selected) {
        const trimmed = rawKey.trim();
        if (!trimmed) continue;
        const low = trimmed.toLowerCase();
        let found = null;
        // 1순위: 현재 목록 기준 유일 키
        for (const [m, k] of keyMap) {
          if (k.toLowerCase() === low) { found = repOf(m); break; }
        }
        // 2순위: 중복 이름이 하나 빠진 뒤에도 @rect 꼬리표로 추적
        if (!found) {
          const at = trimmed.indexOf('@rect:');
          if (at >= 0) {
            const base = trimmed.slice(0, at).toLowerCase();
            const wantRect = ('rect:' + trimmed.slice(at + 6)).toLowerCase();
            for (const [m] of keyMap) {
              if (stableKey(m).toLowerCase() === base && rectKey(m).toLowerCase() === wantRect) {
                found = repOf(m);
                break;
              }
            }
          }
        }
        // 3순위: 옛 name 저장값이 새 id 호스트에서도 이어지도록 id/name 직접 비교
        if (!found) {
          for (const [m] of keyMap) {
            const rep = repOf(m);
            if (matched.some((x) => x.index === rep.index)) continue;
            const idOk = (m.id || '').trim().toLowerCase() === low && (m.id || '').trim() !== '';
            const nmOk = (m.name || '').trim().toLowerCase() === low && (m.name || '').trim() !== '';
            if (idOk || nmOk) { found = rep; break; }
          }
        }
        if (found && !matched.some((x) => x.index === found.index)) matched.push(found);
      }

      if (this.mode === 'single') return [(matched[0] || primary).index];
      if (this.mode === 'all') return valid.map((m) => m.index);
      if (this.mode === 'pick') return matched.length ? matched.map((m) => m.index) : [primary.index];
      if (this.mode === 'windows') {
        if (!this.selected.length) return valid.map((m) => m.index);
        return matched.length ? matched.map((m) => m.index) : [primary.index];
      }
      return [primary.index];
    }
  }

  function rectWidth(r) { return Math.max(0, r.right - r.left); }
  function rectHeight(r) { return Math.max(0, r.bottom - r.top); }
  function rectEmpty(r) { return r.right <= r.left || r.bottom <= r.top; }
  function rectOverlaps(a, b) {
    return a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom;
  }
  function rectWithin(r, winW, winH) {
    return Number.isFinite(r.left) && Number.isFinite(r.top) && Number.isFinite(r.right) && Number.isFinite(r.bottom)
      && r.left >= 0 && r.top >= 0 && r.left <= r.right && r.top <= r.bottom && r.right <= winW && r.bottom <= winH;
  }

  function resolveVirtualOverlaps(rects) {
    let has = false;
    outer: for (let i = 0; i < rects.length; i++) {
      for (let j = i + 1; j < rects.length; j++) {
        if (rectOverlaps(rects[i], rects[j])) { has = true; break outer; }
      }
    }
    if (!has) return;
    const order = rects.map((_, i) => i).sort((a, b) => (
      (rects[a].left - rects[b].left) || (rects[a].top - rects[b].top) || (rects[a].pos - rects[b].pos)
    ));
    const placed = [];
    for (const idx of order) {
      const width = rects[idx].right - rects[idx].left;
      for (;;) {
        let pushTo = null;
        for (const p of placed) {
          if (rectOverlaps(rects[idx], rects[p])) {
            const next = rects[p].right;
            pushTo = pushTo === null ? next : Math.max(pushTo, next);
          }
        }
        if (pushTo === null) break;
        rects[idx].left = pushTo;
        rects[idx].right = pushTo + width;
      }
      placed.push(idx);
    }
  }

  function collapseAxis(rects, horizontal) {
    if (rects.length <= 1) return;
    const spans = rects.map((r) => (horizontal ? [r.left, r.right] : [r.top, r.bottom]));
    spans.sort((a, b) => (a[0] - b[0]) || (a[1] - b[1]));
    const merged = [];
    for (const [s, e] of spans) {
      if (merged.length && s <= merged[merged.length - 1][1]) {
        merged[merged.length - 1][1] = Math.max(merged[merged.length - 1][1], e);
      } else {
        merged.push([s, e]);
      }
    }
    if (merged.length <= 1) return;
    const cum = new Array(merged.length).fill(0);
    for (let i = 1; i < merged.length; i++) {
      cum[i] = cum[i - 1] + (merged[i][0] - merged[i - 1][1]);
    }
    for (const r of rects) {
      const s = horizontal ? r.left : r.top;
      const e = horizontal ? r.right : r.bottom;
      let band = merged.findIndex(([ms, me]) => s >= ms && e <= me);
      if (band < 0) band = 0;
      const shift = cum[band];
      if (horizontal) { r.left -= shift; r.right -= shift; }
      else { r.top -= shift; r.bottom -= shift; }
    }
  }

  function layoutMonitors(monitors, selectedIndices, winW, winH) {
    winW = Math.max(0, Math.trunc(winW));
    winH = Math.max(0, Math.trunc(winH));
    if (winW === 0 || winH === 0) return { win_w: winW, win_h: winH, tiles: [] };

    const chosen = [];
    const posByGeom = new Map();
    for (const idx of selectedIndices || []) {
      const m = monitors.find((x) => x.index === idx && isValidMonitor(x));
      if (!m || chosen.some((c) => c.index === m.index)) continue;
      const g = geomKey(m);
      if (posByGeom.has(g)) {
        const pos = posByGeom.get(g);
        if (m.primary && !chosen[pos].primary) chosen[pos] = m;
      } else {
        posByGeom.set(g, chosen.length);
        chosen.push(m);
      }
    }
    if (!chosen.length) return { win_w: winW, win_h: winH, tiles: [] };

    if (chosen.length === 1) {
      const m = chosen[0];
      const ow = Math.fround(winW), oh = Math.fround(winH);
      const vw = Math.fround(m.width), vh = Math.fround(m.height);
      const s = Math.min(Math.fround(ow / vw), Math.fround(oh / vh));
      const dw = roundHalfAway(Math.fround(vw * s));
      const dh = roundHalfAway(Math.fround(vh * s));
      let rect;
      if (dw >= 1 && dh >= 1 && dw <= ow && dh <= oh) {
        const dx = Math.floor(Math.fround(Math.fround(ow - dw) / 2));
        const dy = Math.floor(Math.fround(Math.fround(oh - dh) / 2));
        rect = { left: dx, top: dy, right: dx + dw, bottom: dy + dh };
      } else {
        const cdw = Math.min(Math.fround(vw * s), ow);
        const cdh = Math.min(Math.fround(vh * s), oh);
        const dx = Math.max(0, Math.fround(Math.fround(ow - cdw) / 2));
        const dy = Math.max(0, Math.fround(Math.fround(oh - cdh) / 2));
        rect = { left: dx, top: dy, right: Math.min(ow, Math.fround(dx + cdw)), bottom: Math.min(oh, Math.fround(dy + cdh)) };
      }
      return {
        win_w: winW,
        win_h: winH,
        tiles: [{ monitor: m.index, rect, src_width: m.width, src_height: m.height, scale: normScale(m.scale) }],
      };
    }

    const vrects = chosen.map((m, pos) => ({
      pos, left: m.left, top: m.top, right: m.left + m.width, bottom: m.top + m.height,
    }));
    resolveVirtualOverlaps(vrects);
    collapseAxis(vrects, true);
    collapseAxis(vrects, false);

    let xMin = Infinity, xMax = -Infinity, yMin = Infinity, yMax = -Infinity;
    for (const r of vrects) {
      if (r.left < xMin) xMin = r.left;
      if (r.right > xMax) xMax = r.right;
      if (r.top < yMin) yMin = r.top;
      if (r.bottom > yMax) yMax = r.bottom;
    }
    const bw = Math.max(1, xMax - xMin);
    const bh = Math.max(1, yMax - yMin);
    const ow = winW, oh = winH;
    const s = Math.min(ow / bw, oh / bh);

    const totalW = Math.min(ow, roundHalfAway(bw * s));
    const totalH = Math.min(oh, roundHalfAway(bh * s));
    const oxSnap = Math.floor((ow - totalW) / 2);
    const oySnap = Math.floor((oh - totalH) / 2);
    const clamp = (v, lo, hi) => (v < lo ? lo : v > hi ? hi : v);
    const snapX = (x) => clamp(oxSnap + roundHalfAway(clamp((x - xMin) / bw, 0, 1) * totalW), 0, ow);
    const snapY = (y) => clamp(oySnap + roundHalfAway(clamp((y - yMin) / bh, 0, 1) * totalH), 0, oh);

    const snapped = vrects.map((r) => ({ left: snapX(r.left), top: snapY(r.top), right: snapX(r.right), bottom: snapY(r.bottom) }));
    const snapOk = snapped.every((r) => !rectEmpty(r));

    let mapped;
    if (snapOk) {
      mapped = snapped;
    } else {
      const scaledW = Math.min(ow, bw * s);
      const scaledH = Math.min(oh, bh * s);
      const ox = Math.max(0, (ow - scaledW) / 2);
      const oy = Math.max(0, (oh - scaledH) / 2);
      const contX = (x) => clamp(Math.fround(ox + clamp((x - xMin) / bw, 0, 1) * scaledW), 0, ow);
      const contY = (y) => clamp(Math.fround(oy + clamp((y - yMin) / bh, 0, 1) * scaledH), 0, oh);
      mapped = vrects.map((r) => ({ left: contX(r.left), top: contY(r.top), right: contX(r.right), bottom: contY(r.bottom) }));
    }

    return {
      win_w: winW,
      win_h: winH,
      tiles: vrects.map((vr, i) => {
        const m = chosen[vr.pos];
        return { monitor: m.index, rect: mapped[i], src_width: m.width, src_height: m.height, scale: normScale(m.scale) };
      }),
    };
  }

  function snapAxis(spans, wants, winDim) {
    const intSpans = [];
    const coordSet = new Set();
    for (const [s, e] of spans) {
      if (!Number.isFinite(s) || !Number.isFinite(e) || Math.abs(s - Math.round(s)) > 1e-3 || Math.abs(e - Math.round(e)) > 1e-3) return null;
      const si = roundHalfAway(s), ei = roundHalfAway(e);
      if (ei <= si) return null;
      intSpans.push([si, ei]);
      coordSet.add(si);
      coordSet.add(ei);
    }
    const coords = [...coordSet].sort((a, b) => a - b);
    if (coords.length < 2) return null;
    const origSegs = [];
    for (let i = 0; i + 1 < coords.length; i++) origSegs.push(coords[i + 1] - coords[i]);
    const segs = origSegs.slice();
    const locked = new Array(segs.length).fill(false);
    const idxOf = (c) => coords.indexOf(c);
    const indexed = intSpans.map(([s, e], i) => [idxOf(s), idxOf(e), wants[i]]);

    // 1단계: 단일 구간 타일
    for (let s = 0; s < segs.length; s++) {
      let target = null;
      let conflict = false;
      for (const [li, ri, w] of indexed) {
        if (li === s && ri === s + 1 && w !== null) {
          if (w < 1) conflict = true;
          else if (target !== null && target !== w) conflict = true;
          else target = w;
        }
      }
      if (conflict) locked[s] = true;
      else if (target !== null) { segs[s] = target; locked[s] = true; }
    }

    // 2단계: 여러 구간에 걸친 타일
    indexed.sort((a, b) => (a[1] - a[0]) - (b[1] - b[0]));
    for (const [li, ri, want] of indexed) {
      if (ri - li <= 1 || want === null) continue;
      let cur = 0;
      for (let s = li; s < ri; s++) cur += segs[s];
      let delta = want - cur;
      while (delta !== 0) {
        if (delta > 0) {
          let pick = -1;
          for (let s = li; s < ri; s++) {
            if (!locked[s] && (pick < 0 || segs[s] < segs[pick])) pick = s;
          }
          if (pick < 0) break;
          segs[pick]++;
          delta--;
        } else {
          let pick = -1;
          for (let s = li; s < ri; s++) {
            if (!locked[s] && segs[s] > 1 && (pick < 0 || segs[s] > segs[pick])) pick = s;
          }
          if (pick < 0) break;
          segs[pick]--;
          delta++;
        }
      }
      for (let s = li; s < ri; s++) locked[s] = true;
    }

    // 창 크기 초과 방지
    const sum = () => segs.reduce((a, b) => a + b, 0);
    while (sum() > winDim) {
      let pick = -1;
      for (let s = 0; s < segs.length; s++) {
        if (segs[s] > origSegs[s] && (pick < 0 || (segs[s] - origSegs[s]) > (segs[pick] - origSegs[pick]))) pick = s;
      }
      if (pick < 0) return null;
      segs[pick]--;
    }

    const total = sum();
    const offset = Math.max(0, Math.trunc((winDim - total) / 2));
    const pos = [offset];
    for (const w of segs) pos.push(pos[pos.length - 1] + w);
    return intSpans.map(([s, e]) => [pos[idxOf(s)], pos[idxOf(e)]]);
  }

  function snapToVideo(lay, videoSizes) {
    if (!lay || !lay.tiles.length || !videoSizes || !videoSizes.length) return lay;
    const wantsX = [], wantsY = [];
    let anyChange = false;
    for (const t of lay.tiles) {
      const tw = rectWidth(t.rect), th = rectHeight(t.rect);
      const found = videoSizes.find((v) => v[0] === t.monitor);
      if (found && found[1] > 0 && found[2] > 0 && Math.abs(tw - found[1]) <= 2 && Math.abs(th - found[2]) <= 2) {
        if (Math.abs(found[1] - tw) > 0.001 || Math.abs(found[2] - th) > 0.001) anyChange = true;
        wantsX.push(Math.trunc(found[1]));
        wantsY.push(Math.trunc(found[2]));
      } else {
        wantsX.push(null);
        wantsY.push(null);
      }
    }
    if (!anyChange) return lay;
    const newX = snapAxis(lay.tiles.map((t) => [t.rect.left, t.rect.right]), wantsX, lay.win_w);
    if (!newX) return lay;
    const newY = snapAxis(lay.tiles.map((t) => [t.rect.top, t.rect.bottom]), wantsY, lay.win_h);
    if (!newY) return lay;
    const tiles = lay.tiles.map((t, i) => ({
      ...t,
      rect: { left: newX[i][0], top: newY[i][0], right: newX[i][1], bottom: newY[i][1] },
    }));
    for (let i = 0; i < tiles.length; i++) {
      if (rectEmpty(tiles[i].rect) || !rectWithin(tiles[i].rect, lay.win_w, lay.win_h)) return lay;
      for (let j = i + 1; j < tiles.length; j++) {
        if (rectOverlaps(tiles[i].rect, tiles[j].rect)) return lay;
      }
    }
    return { win_w: lay.win_w, win_h: lay.win_h, tiles };
  }

  function fitSizes(monitors, selectedIndices, screenW, screenH) {
    const lay = layoutMonitors(monitors, selectedIndices, screenW, screenH);
    const out = [];
    for (const t of lay.tiles) {
      const w = roundHalfAway(rectWidth(t.rect));
      const h = roundHalfAway(rectHeight(t.rect));
      if (w > 0 && h > 0) out.push([t.monitor, w, h]);
    }
    return out;
  }

  function normAxis(pos, start, size, px = 1, isTouch = false) {
    if (isTouch) return size > 0 ? Math.min(Math.max((pos - start) / size, 0), 1) : 0;
    const span = size - px;
    return span > 0 ? Math.min(Math.max((pos - start) / span, 0), 1) : 0.5;
  }

  function hitTest(lay, x, y, clamp = false, px = 1, isTouch = false) {
    if (!lay || !Number.isFinite(x) || !Number.isFinite(y)) return null;
    const tiles = lay.tiles.filter((t) => !rectEmpty(t.rect));
    for (const t of tiles) {
      if (x >= t.rect.left && x < t.rect.right && y >= t.rect.top && y < t.rect.bottom) {
        return {
          monitor: t.monitor,
          x: normAxis(x, t.rect.left, rectWidth(t.rect), px, isTouch),
          y: normAxis(y, t.rect.top, rectHeight(t.rect), px, isTouch),
        };
      }
    }
    if (!clamp || !tiles.length) return null;
    let best = null, bestD2 = Infinity;
    for (const t of tiles) {
      const cx = Math.min(Math.max(x, t.rect.left), Math.max(t.rect.left, t.rect.right - px));
      const cy = Math.min(Math.max(y, t.rect.top), Math.max(t.rect.top, t.rect.bottom - px));
      const d2 = (x - cx) * (x - cx) + (y - cy) * (y - cy);
      if (d2 < bestD2) { bestD2 = d2; best = t; }
    }
    return {
      monitor: best.monitor,
      x: normAxis(x, best.rect.left, rectWidth(best.rect), px, isTouch),
      y: normAxis(y, best.rect.top, rectHeight(best.rect), px, isTouch),
    };
  }

  function monitorToWindow(lay, monitor, nx, ny, px = 1) {
    if (!lay || !Number.isFinite(nx) || !Number.isFinite(ny)) return null;
    const t = lay.tiles.find((x) => x.monitor === monitor);
    if (!t || rectEmpty(t.rect)) return null;
    const clamp01 = (v) => (v < 0 ? 0 : v > 1 ? 1 : v);
    return {
      x: t.rect.left + clamp01(nx) * Math.max(0, rectWidth(t.rect) - px),
      y: t.rect.top + clamp01(ny) * Math.max(0, rectHeight(t.rect) - px),
    };
  }

  const api = {
    normalizeMonitor,
    listFromJson,
    dedupValidMonitors,
    stableKey,
    keyIn,
    MonitorPref,
    layoutMonitors,
    snapToVideo,
    fitSizes,
    hitTest,
    monitorToWindow,
    rectWidth,
    rectHeight,
    rectEmpty,
    rectOverlaps,
  };

  root.DeullakLayout = api;
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
})(typeof globalThis !== 'undefined' ? globalThis : window);
