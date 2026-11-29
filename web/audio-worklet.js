'use strict';
/* 받은 PCM 조각을 이어서 재생하는 AudioWorklet (적응형 지터 버퍼).
 * - 목표 버퍼(처음 40ms)만큼 모이면 재생을 시작한다.
 * - 네트워크 때문에 버퍼가 바닥나면(와이파이 끊김) 목표를 20ms씩 늘린다 (최대 100ms).
 *   단, 호스트가 무음이라 일부러 안 보낸 구간 뒤(resumed 표시)는 끊김으로 치지 않는다.
 * - 15초 동안 끊김이 없으면 목표를 10ms씩 다시 줄인다 (최소 40ms).
 * - 끊김 뒤 밀린 소리가 한꺼번에 도착하면 버퍼가 목표보다 많아져서 소리가 계속 늦게 들린다.
 *   목표보다 15ms 넘게 많은 상태가 1초 넘게 이어지면, 약 2% 빠르게 재생해서(선형 보간)
 *   몇 초에 걸쳐 목표 근처(+5ms)로 되돌린다. 소리를 잘라내지 않으므로 끊기거나 튀지 않는다.
 * - 목표 + 80ms 넘게 쌓이면 오래된 것을 바로 버린다 (최후의 안전장치).
 */
const MIN_TARGET = 0.04;
const MAX_TARGET = 0.10;
const STEP_UP = 0.02;
const STEP_DOWN = 0.01;
const EXTRA = 0.08;
const DRAIN_START = 0.015; // 목표보다 이만큼 넘게 많으면
const DRAIN_AFTER = 1.0; //   이 시간(초) 넘게 이어질 때 빠르게 재생 시작
const DRAIN_STOP = 0.005; // 목표 + 이만큼까지 줄면 정상 속도로
const DRAIN_RATE = 0.02; // 재생 속도 +2% (128샘플마다 3샘플 더 소비)

class PcmPlayer extends AudioWorkletProcessor {
  constructor() {
    super();
    this.queue = [];
    this.pos = 0;
    this.avail = 0;
    this.playing = false;
    this.target = MIN_TARGET;
    this.decaySec = 15;
    this.lastUnderrun = currentTime;
    this.dry = false; // 재생 중에 버퍼가 바닥난 상태 (다음 조각이 오면 원인을 판단)
    this.underruns = 0;
    this.overSince = null;
    this.draining = false;
    this.drained = 0; // 빠르게 재생해서 줄인 양 (샘플)
    this.tmp = [new Float32Array(512), new Float32Array(512)];
    this.tick = 0;
    this.port.onmessage = (e) => {
      const d = e.data;
      if (d.reset) {
        this.queue = []; this.pos = 0; this.avail = 0; this.playing = false; this.dry = false;
        this.overSince = null; this.draining = false;
        return;
      }
      if (d.cfg) { // 테스트용 설정 변경
        if (d.cfg.decaySec) this.decaySec = d.cfg.decaySec;
        return;
      }
      if (this.dry) {
        this.dry = false;
        if (!d.resumed) { // 네트워크 끊김으로 바닥남 → 버퍼를 늘린다
          this.target = Math.min(MAX_TARGET, this.target + STEP_UP);
          this.underruns++;
          this.lastUnderrun = currentTime;
        }
      }
      this.queue.push(d.ch);
      this.avail += d.ch[0].length;
      const max = Math.round(sampleRate * (this.target + EXTRA));
      if (this.avail > max) this.trim(Math.round(sampleRate * this.target));
    };
  }

  trim(keep) {
    while (this.queue.length > 1) {
      const rest = this.queue[0][0].length - this.pos;
      if (this.avail - rest < keep) break;
      this.avail -= rest;
      this.queue.shift();
      this.pos = 0;
    }
  }

  /** 큐에서 count 샘플을 꺼내 this.tmp에 채운다 (채널별). */
  read(count) {
    let o = 0;
    while (o < count && this.queue.length) {
      const chunk = this.queue[0];
      const take = Math.min(count - o, chunk[0].length - this.pos);
      for (let c = 0; c < 2; c++) {
        this.tmp[c].set(chunk[Math.min(c, chunk.length - 1)].subarray(this.pos, this.pos + take), o);
      }
      o += take;
      this.pos += take;
      this.avail -= take;
      if (this.pos >= chunk[0].length) { this.queue.shift(); this.pos = 0; }
    }
    return o;
  }

  updateDrain(targetS) {
    const excess = this.avail - targetS;
    if (this.draining) {
      if (excess <= sampleRate * DRAIN_STOP) { this.draining = false; this.overSince = null; }
    } else if (excess > sampleRate * DRAIN_START) {
      if (this.overSince === null) this.overSince = currentTime;
      else if (currentTime - this.overSince > DRAIN_AFTER) this.draining = true;
    } else {
      this.overSince = null;
    }
  }

  process(inputs, outputs) {
    const out = outputs[0];
    const n = out[0].length;
    const targetS = Math.round(sampleRate * this.target);
    let written = 0;
    if (!this.playing && this.avail >= targetS) this.playing = true;
    if (this.playing) {
      this.updateDrain(targetS);
      const want = this.draining ? n + Math.ceil(n * DRAIN_RATE) : n;
      if (this.avail >= want) {
        this.read(want);
        for (let c = 0; c < out.length; c++) {
          const src = this.tmp[Math.min(c, 1)];
          const dst = out[c];
          if (want === n) {
            dst.set(src.subarray(0, n));
          } else { // want 샘플을 n 샘플로 줄여서(선형 보간) 내보낸다 = 약간 빠르게 재생
            const step = (want - 1) / (n - 1);
            for (let j = 0; j < n; j++) {
              const x = j * step;
              const i0 = x | 0;
              const i1 = Math.min(i0 + 1, want - 1);
              dst[j] = src[i0] + (src[i1] - src[i0]) * (x - i0);
            }
          }
        }
        if (want > n) this.drained += want - n;
        written = n;
      } else { // 버퍼 부족: 남은 만큼 내보내고 바닥 처리
        const got = Math.min(this.read(Math.min(this.avail, n)), n); // 출력 크기(n)를 넘지 않게
        for (let c = 0; c < out.length; c++) out[c].set(this.tmp[Math.min(c, 1)].subarray(0, got));
        written = got;
        this.playing = false;
        this.dry = true;
        this.draining = false;
        this.overSince = null;
      }
    }
    for (let c = 0; c < out.length; c++) out[c].fill(0, written);
    // 한동안 끊김이 없으면 버퍼 목표를 다시 줄여 지연을 낮춘다
    if (this.target > MIN_TARGET && currentTime - this.lastUnderrun > this.decaySec) {
      this.target = Math.max(MIN_TARGET, this.target - STEP_DOWN);
      this.lastUnderrun = currentTime;
    }
    if (++this.tick >= 100) { // 약 0.27초마다 상태 보고
      this.tick = 0;
      this.port.postMessage({
        ms: (this.avail / sampleRate) * 1000, target: this.target * 1000, underruns: this.underruns,
        draining: this.draining, drainedMs: (this.drained / sampleRate) * 1000,
      });
    }
    return true;
  }
}
registerProcessor('pcm-player', PcmPlayer);
