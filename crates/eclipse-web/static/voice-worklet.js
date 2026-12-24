// The dashboard's voice-mode capture processor (`/static/voice-worklet.js`, #2538/#2541).
//
// It lives on the audio thread on purpose: capture, the downsample to 16 kHz and the silence
// check all run here, so the page does nothing per audio frame. A blob: URL cannot be used to
// load it — the page's CSP allows scripts only from its own origin — which is why it is served
// beside xterm.js instead of built in the page.
//
// Messages in:  {type: 'rec'} | {type: 'stop'} | {type: 'listen'} | {type: 'idle'}
// Messages out: {type: 'utterance', pcm: ArrayBuffer} — signed 16-bit mono PCM at 16 kHz, one
//               buffer per utterance, transferred rather than copied.
class EclVoice extends AudioWorkletProcessor {
  constructor() {
    super();
    this.active = 'idle';
    this.pcm = [];
    this.samples = 0;
    this.phase = 'idle';
    this.speechMs = 0;
    this.silMs = 0;
    this.noise = 80;
    this.acc = 0;
    this.ratio = sampleRate / 16000;
    this.maxSamples = 16000 * 60;
    this.port.onmessage = (e) => {
      const m = e.data || {};
      if (m.type === 'rec') { this.reset(); this.active = 'rec'; }
      else if (m.type === 'stop') { this.post(); this.active = 'idle'; }
      else if (m.type === 'listen') { this.reset(); this.active = 'listen'; }
      else { this.reset(); this.active = 'idle'; }
    };
  }

  reset() {
    this.pcm = [];
    this.samples = 0;
    this.phase = 'idle';
    this.speechMs = 0;
    this.silMs = 0;
    this.acc = 0;
  }

  push(ch) {
    if (this.ratio === 1) {
      this.pcm.push(new Float32Array(ch));
      this.samples += ch.length;
      return;
    }
    const out = [];
    for (let i = 0; i < ch.length; i++) {
      this.acc += 1;
      if (this.acc >= this.ratio) { this.acc -= this.ratio; out.push(ch[i]); }
    }
    if (out.length) {
      this.pcm.push(Float32Array.from(out));
      this.samples += out.length;
    }
  }

  post() {
    const out = new Int16Array(this.samples);
    let o = 0;
    for (const b of this.pcm) {
      for (let i = 0; i < b.length; i++) {
        const v = b[i] < -1 ? -1 : (b[i] > 1 ? 1 : b[i]);
        out[o++] = v < 0 ? v * 0x8000 : v * 0x7fff;
      }
    }
    this.port.postMessage({ type: 'utterance', pcm: out.buffer }, [out.buffer]);
    this.pcm = [];
    this.samples = 0;
  }

  process(inputs) {
    const ch = inputs[0] && inputs[0][0];
    if (!ch) return true;
    if (this.active === 'rec') {
      if (this.samples < this.maxSamples) this.push(ch);
      return true;
    }
    if (this.active !== 'listen') return true;
    let sum = 0;
    for (let i = 0; i < ch.length; i++) sum += ch[i] * ch[i];
    const rms = Math.sqrt(sum / ch.length) * 32768;
    const loud = rms > Math.max(this.noise * 3, 300);
    if (!loud) this.noise = this.noise * 0.98 + rms * 0.02;
    else if (rms < this.noise * 4) this.noise = this.noise * 0.995 + rms * 0.005;
    const ms = (ch.length * 1000) / sampleRate;
    if (loud) {
      if (this.phase !== 'speech') {
        this.phase = 'speech';
        this.speechMs = 0;
        this.silMs = 0;
        this.pcm = [];
        this.samples = 0;
      }
      this.speechMs += ms;
      this.silMs = 0;
    } else if (this.phase === 'speech') {
      this.silMs += ms;
    }
    if (this.phase === 'speech') {
      this.push(ch);
      if (this.silMs >= 600) {
        if (this.speechMs >= 250) this.post();
        else { this.pcm = []; this.samples = 0; }
        this.phase = 'idle';
        this.speechMs = 0;
        this.silMs = 0;
      }
    }
    return true;
  }
}

registerProcessor('ecl-voice', EclVoice);
