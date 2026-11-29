'use strict';
/* 받은 PCM 조각을 이어서 재생하는 AudioWorklet.
 * - 40ms 정도 모이면 재생을 시작하고 (네트워크 흔들림 흡수)
 * - 120ms 넘게 쌓이면 오래된 것을 버려서 지연이 계속 늘지 않게 한다.
 * - 다 떨어지면 무음을 내보내고 다시 모일 때까지 기다린다.
 */
class PcmPlayer extends AudioWorkletProcessor {
  constructor() {
    super();
    this.queue = [];
    this.pos = 0;
    this.avail = 0;
    this.playing = false;
    this.target = Math.round(sampleRate * 0.04);
    this.maxBuf = Math.round(sampleRate * 0.12);
    this.tick = 0;
    this.port.onmessage = (e) => {
      const d = e.data;
      if (d && d.reset) {
        this.queue = []; this.pos = 0; this.avail = 0; this.playing = false;
        return;
      }
      this.queue.push(d);
      this.avail += d[0].length;
      if (this.avail > this.maxBuf) this.trim(this.target);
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
    if (!this.playing && this.avail >= this.target) this.playing = true;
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
      if (i < n) this.playing = false;
    }
    for (let c = 0; c < out.length; c++) out[c].fill(0, i);
    if (++this.tick >= 100) { // 약 0.27초마다 버퍼 상태 보고
      this.tick = 0;
      this.port.postMessage({ ms: (this.avail / sampleRate) * 1000 });
    }
    return true;
  }
}
registerProcessor('pcm-player', PcmPlayer);
