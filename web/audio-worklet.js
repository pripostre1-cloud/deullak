'use strict';
/* 받은 PCM 조각(48kHz 스테레오)을 이어서 재생하는 AudioWorklet (적응형 지터 버퍼 — viewer/src/audio.rs와 같은 방식).
 * - 패킷이 '제때'보다 얼마나 늦게 오는지 잰다 (메인 스레드 도착 시각 기준, 소리 시간으로).
 *   최근 가장 늦었던 만큼 + 25ms가 목표 (40~120ms, 10ms 단위). 가장 늦었던 값은 15초 동안 유지한 뒤 15초마다 반씩 줄어든다.
 * - 접속 직후 첫 조각이 도착한 뒤 10초 동안은 목표를 80ms 아래로 내리지 않는다 (시작 여유).
 * - 그래도 버퍼가 비면(끊김) 목표를 20ms 올린다. 단, 호스트가 무음이라 안 보낸 구간 뒤(resumed 표시)는 끊김으로 치지 않는다.
 * - 버퍼를 목표에 맞추기: 목표보다 15ms 넘게 많은 상태가 1초 → 2% 빠르게, 목표보다 15ms 넘게 적은 상태가 0.5초 → 2% 느리게,
 *   목표 ±5ms까지 오면 보통 속도. 소수 재생 위치(pos)로 선형 보간해 블록 사이가 튀지 않는다.
 * - 빈틈 감추기: 버퍼가 8ms 아래로 줄면 남은 양에 맞춰 소리를 줄여 빌 때 0이 되게 하고, 다시 나올 때 8ms 동안 0→1로 키운다.
 * - 목표 + 80ms 넘게 쌓이면 목표만큼만 남기고 오래된 것을 바로 버린다 (최후의 안전장치).
 */
const RATE = 48000;
const MS = 48; // 1ms의 프레임 수 (48kHz 기준)
const MIN_TARGET = 40 * MS;
const MAX_TARGET = 120 * MS;
const START_TARGET = 80 * MS; // 접속 직후 START_SECS초 동안의 가장 낮은 목표
const START_SECS = 10.0;
const FADE_OUT = 8 * MS; // 버퍼가 이만큼 아래로 줄면 소리를 줄여 간다
const FADE_IN = 8 * MS; // 다시 나올 때 키우는 길이
const MARGIN_MS = 25.0; // 목표 = 최근 가장 늦었던 만큼 + 이만큼 (ms)
const BUMP_MS = 20.0; // 끊기면 목표를 이만큼 올린다 (ms)
const HOLD = 15.0; // 가장 늦었던 값을 그대로 두는 시간 (초)
const HALF_LIFE = 15.0; // 그 뒤 반으로 줄어드는 시간 (초)
const CREEP = 0.002; // '가장 일찍 온 때' 기준이 초당 올라갈 수 있는 양 (시계 차이·경로 변화 추적)
const OVERFLOW = 80 * MS; // 목표보다 이만큼 넘게 쌓이면 바로 버린다
const BAND = 15 * MS; // 목표에서 이만큼 넘게 벗어나면 속도 조절 준비
const SETTLE = 5 * MS; // 목표 ±이만큼까지 오면 보통 속도로
const DRAIN_AFTER = 1.0; // 많음 지속 시간 (초)
const FILL_AFTER = 0.5; // 적음 지속 시간 (초)
const SPEED = 0.02; // 재생 속도 조절 폭 (2%)

class PcmPlayer extends AudioWorkletProcessor {
  constructor() {
    super();
    this.queue = [];
    this.head = 0; // queue[0] 안의 현재 앞 프레임 정수 위치
    this.pos = 0; // 현재 프레임에서의 소수 위치 [0, 1)
    this.avail = 0; // 큐에 남은 전체 프레임 수 (48kHz)
    this.primed = false;
    this.starved = false; // 재생 중 버퍼가 바닥남 (다음 조각의 resumed 여부로 원인 판단)
    this.target = MIN_TARGET;
    this.underruns = 0;
    this.clock = 0; // 출력한 시간 (초, 내보낸 샘플 수 기준)
    this.offDir = 0; // 목표에서 벗어난 방향: +1 많음, -1 적음, 0 범위 안
    this.offSince = 0; // 벗어나기 시작한 출력 시각 (초)
    this.adjust = 0; // 재생 속도: +1 빠르게, -1 느리게, 0 보통
    this.drained = 0; // 빠르게 재생해서 줄인 양 (48kHz 프레임)
    this.filled = 0; // 느리게 재생해서 늘린 양 (48kHz 프레임)
    this.gain = 0; // 빈틈 감추기용 소리 크기 (0~1)
    this.jit = { synced: false, media: 0, base: 0, last: 0, peak: 0, peakT: 0 };
    this.newSession = true;
    this.startAt = null;
    this.tick = 0;

    this.port.onmessage = (e) => {
      const d = e.data;
      if (d.reset) {
        this.queue = [];
        this.head = 0;
        this.pos = 0;
        this.avail = 0;
        this.primed = false;
        this.starved = false;
        this.offDir = 0;
        this.offSince = 0;
        this.adjust = 0;
        this.gain = 0;
        this.target = MIN_TARGET;
        this.jit = { synced: false, media: 0, base: 0, last: 0, peak: 0, peakT: 0 };
        this.newSession = true;
        this.startAt = null;
        return;
      }
      const ch = d.ch;
      if (!ch || !ch[0] || !ch[0].length) return;
      const frames = ch[0].length;
      const resumed = !!d.resumed;
      const now = typeof d.at === 'number' ? d.at : currentTime;

      if (this.newSession) {
        this.newSession = false;
        this.startAt = now;
      }
      if (this.starved) {
        this.starved = false;
        if (!resumed) {
          // 네트워크가 늦어서 비었음 → 목표를 BUMP_MS 올린다
          this.underruns++;
          const want = (this.target / MS) + BUMP_MS - MARGIN_MS;
          this.jit.peak = Math.max(this.jit.peak, want / 1000);
          this.jit.peakT = now;
        }
      }
      this.arrive(now, frames / RATE, resumed);
      const want = Math.ceil((this.jit.peak * 1000 + MARGIN_MS) / 10) * 10 * MS;
      const floor = (this.startAt !== null && now - this.startAt < START_SECS) ? START_TARGET : MIN_TARGET;
      this.target = Math.max(floor, Math.min(MAX_TARGET, want));

      this.queue.push(ch);
      this.avail += frames;
      if (this.avail > this.target + OVERFLOW) {
        this.consume(this.avail - this.target);
      }
    };
  }

  /** 패킷이 '제때'보다 얼마나 늦게 왔는지 기록한다 (audio.rs Jitter::arrive와 동일). */
  arrive(now, dur, resumed) {
    const j = this.jit;
    const dt = j.synced ? Math.max(0, now - j.last) : 0;
    if (!j.synced || resumed || dt > 1.0) {
      // 처음이거나 쉬었다가 다시: 이 패킷을 '제때'로 본다
      j.synced = true;
      j.media = 0;
      j.base = now;
    }
    j.last = now;
    const lag = now - j.media;
    j.media += dur;
    j.base = Math.min(j.base + CREEP * dt, lag);
    const late = lag - j.base;
    if (now - j.peakT > HOLD) {
      j.peak *= Math.pow(0.5, dt / HALF_LIFE);
    }
    if (late >= j.peak) {
      j.peak = late;
      j.peakT = now;
    }
  }

  /** 앞에서 n프레임을 소비하거나 버린다. */
  consume(n) {
    let left = Math.min(n, this.avail);
    this.avail -= left;
    while (left > 0 && this.queue.length > 0) {
      const rem = this.queue[0][0].length - this.head;
      if (left < rem) {
        this.head += left;
        left = 0;
      } else {
        left -= rem;
        this.queue.shift();
        this.head = 0;
      }
    }
  }

  process(inputs, outputs) {
    const out = outputs[0];
    if (!out || !out.length) return true;
    const n = out[0].length;
    const baseStep = RATE / sampleRate;

    if (!this.primed && this.avail >= this.target) {
      this.primed = true;
      this.offDir = 0;
      this.adjust = 0;
    }

    // 버퍼를 목표에 맞추기: 출력 블록마다 한 번 판단
    if (this.primed) {
      const len = this.avail;
      if (this.adjust === 1) {
        if (len <= this.target + SETTLE) this.adjust = 0;
      } else if (this.adjust === -1) {
        if (len + SETTLE >= this.target) this.adjust = 0;
      } else {
        const dir = len > this.target + BAND ? 1 : (len + BAND < this.target ? -1 : 0);
        if (dir === 0) {
          this.offDir = 0;
        } else if (dir === this.offDir) {
          const after = dir > 0 ? DRAIN_AFTER : FILL_AFTER;
          if (this.clock - this.offSince > after) {
            this.adjust = dir;
            this.offDir = 0;
          }
        } else {
          this.offDir = dir;
          this.offSince = this.clock;
        }
      }
    }

    const st = baseStep * (1 + SPEED * this.adjust);
    const outL = out[0];
    const outR = out.length > 1 ? out[1] : null;
    for (let j = 0; j < n; j++) {
      let sl = 0;
      let sr = 0;
      if (this.primed && this.avail >= 2) {
        // pos는 항상 [0, 1) 범위이므로 현재 샘플은 head, 다음 샘플은 head+1 (또는 다음 청크의 0)
        const t = this.pos;
        const c0 = this.queue[0];
        const c0L = c0[0];
        const c0R = c0.length > 1 ? c0[1] : c0L;
        const aL = c0L[this.head];
        const aR = c0R[this.head];
        let bL;
        let bR;
        if (this.head + 1 < c0L.length) {
          bL = c0L[this.head + 1];
          bR = c0R[this.head + 1];
        } else {
          const c1 = this.queue[1];
          bL = c1[0][0];
          bR = c1.length > 1 ? c1[1][0] : bL;
        }
        this.pos += st;
        if (st > baseStep) this.drained += st - baseStep;
        else this.filled += baseStep - st;
        const used = Math.floor(this.pos);
        if (used > 0) {
          this.consume(used);
          this.pos -= used;
        }
        // 빈틈 감추기: 다시 나올 때는 키워 가고, 버퍼가 FADE_OUT 아래로 줄면 남은 만큼에 맞춰 줄인다 (빌 때 0)
        const left = this.avail / FADE_OUT;
        this.gain = Math.min(this.gain + 1 / FADE_IN, left, 1);
        const g = this.gain;
        sl = (aL + (bL - aL) * t) * g;
        sr = (aR + (bR - aR) * t) * g;
      } else {
        this.gain = 0;
        if (this.primed) {
          this.primed = false;
          this.starved = true;
          this.adjust = 0;
          this.offDir = 0;
        }
      }
      outL[j] = sl;
      if (outR) outR[j] = sr;
      for (let c = 2; c < out.length; c++) out[c][j] = (c & 1) ? sr : sl;
    }
    this.clock += n / sampleRate;

    if (++this.tick >= 100) { // 약 0.27초마다 상태 보고
      this.tick = 0;
      this.port.postMessage({
        ms: (this.avail / RATE) * 1000,
        target: (this.target / RATE) * 1000,
        underruns: this.underruns,
        draining: this.adjust > 0,
        drainedMs: (this.drained / RATE) * 1000,
        filledMs: (this.filled / RATE) * 1000,
      });
    }
    return true;
  }
}
registerProcessor('pcm-player', PcmPlayer);
