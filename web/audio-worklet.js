'use strict';
/* 받은 PCM 조각을 이어서 재생하는 AudioWorklet (적응형 지터 버퍼).
 * - 목표 버퍼(처음 40ms)만큼 모이면 재생을 시작한다.
 * - 네트워크 때문에 버퍼가 바닥나면(와이파이 끊김) 목표를 20ms씩 늘린다 (최대 100ms).
 *   단, 호스트가 무음이라 일부러 안 보낸 구간 뒤(resumed 표시)는 끊김으로 치지 않는다.
 * - 15초 동안 끊김이 없으면 목표를 10ms씩 다시 줄인다 (최소 40ms).
 * - 목표 + 80ms 넘게 쌓이면 오래된 것을 버려서 지연이 계속 늘지 않게 한다.
 */
const MIN_TARGET = 0.04;
const MAX_TARGET = 0.10;
const STEP_UP = 0.02;
const STEP_DOWN = 0.01;
const EXTRA = 0.08;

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
    this.tick = 0;
    this.port.onmessage = (e) => {
      const d = e.data;
      if (d.reset) {
        this.queue = []; this.pos = 0; this.avail = 0; this.playing = false; this.dry = false;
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

  process(inputs, outputs) {
    const out = outputs[0];
    const n = out[0].length;
    let i = 0;
    if (!this.playing && this.avail >= Math.round(sampleRate * this.target)) this.playing = true;
    if (this.playing) {
      while (i < n && this.queue.length) {
        const chunk = this.queue[0];
        const take = Math.min(n - i, chunk[0].length - this.pos);
        for (let c = 0; c < out.length; c++) {
          out[c].set(chunk[Math.min(c, chunk.length - 1)].subarray(this.pos, this.pos + take), i);
        }
        i += take;
        this.pos += take;
        this.avail -= take;
        if (this.pos >= chunk[0].length) { this.queue.shift(); this.pos = 0; }
      }
      if (i < n) { this.playing = false; this.dry = true; }
    }
    for (let c = 0; c < out.length; c++) out[c].fill(0, i);
    // 한동안 끊김이 없으면 버퍼를 다시 줄여 지연을 낮춘다
    if (this.target > MIN_TARGET && currentTime - this.lastUnderrun > this.decaySec) {
      this.target = Math.max(MIN_TARGET, this.target - STEP_DOWN);
      this.lastUnderrun = currentTime;
    }
    if (++this.tick >= 100) { // 약 0.27초마다 상태 보고
      this.tick = 0;
      this.port.postMessage({
        ms: (this.avail / sampleRate) * 1000, target: this.target * 1000, underruns: this.underruns,
      });
    }
    return true;
  }
}
registerProcessor('pcm-player', PcmPlayer);
