(() => {
  if (window !== window.top || window.__mimiMeetCapture) return;
  window.__mimiMeetCapture = true;

  const TAP_DELAY_MS = 1500;
  const own = new WeakSet();

  function post(msg) {
    const handler = window.webkit?.messageHandlers?.ipc;
    if (!handler) return;
    try {
      handler.postMessage(JSON.stringify(msg));
    } catch (_) {}
  }

  function note(level, text) {
    post({ kind: 'note', level, text });
  }

  function errText(e) {
    return String(e?.name ? `${e.name}: ${e.message}` : e);
  }

  let policy = null;
  function scriptURL(url) {
    if (!window.trustedTypes?.createPolicy) return url;
    if (!policy) policy = trustedTypes.createPolicy('mimi-capture', { createScriptURL: (s) => s });
    return policy.createScriptURL(url);
  }

  function captureWorker() {
    const RATE = 48000;
    const BLOCK = 4800;
    const LOUDEST_SPEAKER_CSRC = 42;
    const HOLD = RATE / 2;
    const STALL = RATE * 3;
    const JUMP = RATE / 2;
    const RETIME_WINDOW = RATE * 10;
    const RETIME_MIN = RATE / 50;
    const SUMMARY_MS = 10000;

    const epochMs = performance.timeOrigin + performance.now();
    const nowSample = () => Math.round(((performance.timeOrigin + performance.now() - epochMs) * RATE) / 1000);
    const emit = (m) => self.postMessage(m);
    const note = (level, text) => emit({ kind: 'note', level, text });

    const clocks = new Map();
    const people = new Map();
    const lanes = new Set();
    let maxPos = 0;
    let frames = 0;
    let decoderErrors = 0;
    let lastSummary = performance.now();

    emit({ kind: 'epoch', wallMs: epochMs });

    function place(key, ssrc, rtp) {
      const id = `${key}:${ssrc}`;
      const now = nowSample();
      let c = clocks.get(id);
      if (!c) {
        c = { last: rtp, unwrapped: rtp, offset: now - rtp, windowMin: Infinity, windowStart: now };
        clocks.set(id, c);
        return now;
      }
      c.unwrapped += (rtp - c.last) | 0;
      c.last = rtp;
      const pos = c.unwrapped + c.offset;
      const residual = now - pos;
      if (Math.abs(residual) > JUMP) {
        c.offset = now - c.unwrapped;
        return now;
      }
      if (residual < c.windowMin) c.windowMin = residual;
      if (now - c.windowStart >= RETIME_WINDOW) {
        if (Math.abs(c.windowMin) > RETIME_MIN) c.offset += c.windowMin;
        c.windowMin = Infinity;
        c.windowStart = now;
      }
      return pos;
    }

    function primaryOpus(bytes, mime) {
      if (mime !== 'audio/red') return mime === 'audio/opus' || !mime ? bytes : null;
      let offset = 0;
      let redundant = 0;
      while (offset < bytes.length) {
        const header = bytes[offset];
        if ((header & 0x80) === 0) {
          const start = offset + 1 + redundant;
          return start < bytes.length ? bytes.subarray(start) : null;
        }
        if (offset + 4 > bytes.length) return null;
        redundant += ((bytes[offset + 2] & 0x03) << 8) | bytes[offset + 3];
        offset += 4;
      }
      return null;
    }

    function person(csrc) {
      let p = people.get(csrc);
      if (!p) {
        p = { track: String(csrc), dec: null, blocks: new Map(), nextBlock: null };
        people.set(csrc, p);
      }
      return p;
    }

    function write(p, ad) {
      try {
        if (ad.sampleRate !== RATE) {
          decoderErrors += 1;
          return;
        }
        const n = ad.numberOfFrames;
        const mono = new Float32Array(n);
        const plane = new Float32Array(n);
        for (let ch = 0; ch < ad.numberOfChannels; ch++) {
          ad.copyTo(plane, { planeIndex: ch, format: 'f32-planar' });
          for (let i = 0; i < n; i++) mono[i] += plane[i] / ad.numberOfChannels;
        }
        const pos = Math.round((ad.timestamp * RATE) / 1e6);
        if (p.nextBlock === null) p.nextBlock = Math.max(0, Math.floor(pos / BLOCK));
        for (let i = 0; i < n; i++) {
          const at = pos + i;
          if (at < 0) continue;
          const b = Math.floor(at / BLOCK);
          if (b < p.nextBlock) continue;
          let buf = p.blocks.get(b);
          if (!buf) {
            buf = new Float32Array(BLOCK);
            p.blocks.set(b, buf);
          }
          buf[at - b * BLOCK] = mono[i];
        }
      } finally {
        ad.close();
      }
    }

    function decoder(p) {
      if (p.dec?.state === 'configured') return p.dec;
      p.dec = new AudioDecoder({
        output: (ad) => write(p, ad),
        error: () => {
          decoderErrors += 1;
        },
      });
      p.dec.configure({ codec: 'opus', sampleRate: RATE, numberOfChannels: 2 });
      return p.dec;
    }

    function onFrame(frame, key, codecs) {
      const m = frame.getMetadata();
      const rtp = m.rtpTimestamp ?? frame.timestamp;
      const csrcs = (m.contributingSources || []).map((c) => (typeof c === 'object' ? c.source : c));
      const named = csrcs.filter((c) => c !== LOUDEST_SPEAKER_CSRC);
      frames += 1;
      if (named.length !== 1) return;
      const mime = (m.mimeType || codecs?.[m.payloadType] || '').toLowerCase();
      const pos = place(key, m.synchronizationSource, rtp);
      if (pos > maxPos) maxPos = pos;
      const opus = primaryOpus(new Uint8Array(frame.data), mime);
      if (!opus) return;
      const p = person(named[0]);
      try {
        decoder(p).decode(new EncodedAudioChunk({ type: 'key', timestamp: Math.round((pos * 1e6) / RATE), data: opus.slice() }));
      } catch (_) {
        decoderErrors += 1;
      }
    }

    function base64(bytes) {
      let s = '';
      for (let i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000));
      return btoa(s);
    }

    function send(p, b) {
      const samples = p.blocks.get(b);
      p.blocks.delete(b);
      let audible = false;
      for (let i = 0; i < samples.length; i++) {
        if (samples[i] !== 0) {
          audible = true;
          break;
        }
      }
      if (!audible) return;
      const bytes = new Uint8Array(samples.buffer, samples.byteOffset, samples.byteLength);
      emit({ kind: 'pcm', track: p.track, pos: b * BLOCK, rate: RATE, b64: base64(bytes) });
    }

    setInterval(() => {
      const horizon = Math.max(maxPos - HOLD, nowSample() - STALL);
      const complete = Math.floor(horizon / BLOCK);
      for (const p of people.values()) {
        if (p.nextBlock === null || complete <= p.nextBlock) continue;
        const ready = [...p.blocks.keys()].filter((b) => b < complete).sort((a, b) => a - b);
        for (const b of ready) send(p, b);
        p.nextBlock = complete;
      }
      if (performance.now() - lastSummary >= SUMMARY_MS && lanes.size) {
        note('info', `meet capture: ${people.size} participants, ${frames} frames, ${decoderErrors} decoder errors in the last 10 s`);
        frames = 0;
        decoderErrors = 0;
        lastSummary = performance.now();
      }
    }, 100);

    self.onrtctransform = (event) => {
      const t = event.transformer;
      const { key, codecs } = t.options || {};
      lanes.add(key);
      t.readable
        .pipeThrough(
          new TransformStream({
            transform(frame, controller) {
              try {
                onFrame(frame, key, codecs);
              } catch (e) {
                decoderErrors += 1;
              }
              controller.enqueue(frame);
            },
          }),
        )
        .pipeTo(t.writable)
        .catch((e) => note('warn', `meet capture: lane ${key} stopped: ${String(e)}`));
    };
  }

  let worker = null;
  function captureWorkerInstance() {
    if (worker) return worker;
    const url = URL.createObjectURL(new Blob([`(${captureWorker.toString()})();`], { type: 'text/javascript' }));
    worker = new Worker(scriptURL(url));
    worker.onmessage = (e) => post(e.data);
    worker.onerror = (e) => note('warn', `meet capture: worker failed: ${e.message || 'error'}`);
    return worker;
  }

  const receivers = new Map();
  const pageTapped = new WeakSet();
  let nextPc = 1;

  function codecMap(receiver) {
    const map = {};
    try {
      for (const c of receiver.getParameters().codecs || []) map[c.payloadType] = (c.mimeType || '').toLowerCase();
    } catch (_) {}
    return map;
  }

  function refuse(key, reason) {
    note('warn', `meet capture: lane ${key} not tapped: ${reason}`);
  }

  function tap(receiver, key) {
    setTimeout(() => {
      if (pageTapped.has(receiver)) return refuse(key, 'page uses createEncodedStreams');
      if (!('transform' in receiver) || typeof RTCRtpScriptTransform !== 'function') return refuse(key, 'no RTCRtpScriptTransform');
      if (receiver.transform) return refuse(key, `page transform ${receiver.transform.constructor?.name ?? ''}`.trim());
      try {
        const t = new RTCRtpScriptTransform(captureWorkerInstance(), { key, codecs: codecMap(receiver) });
        own.add(t);
        receiver.transform = t;
        receivers.get(receiver).tapped = true;
      } catch (e) {
        refuse(key, errText(e));
      }
    }, TAP_DELAY_MS);
  }

  if (typeof RTCRtpReceiver === 'function' && 'transform' in RTCRtpReceiver.prototype) {
    const desc = Object.getOwnPropertyDescriptor(RTCRtpReceiver.prototype, 'transform');
    if (desc?.set) {
      Object.defineProperty(RTCRtpReceiver.prototype, 'transform', {
        ...desc,
        set(value) {
          const info = receivers.get(this);
          if (value && !own.has(value) && info?.tapped) {
            info.tapped = false;
            note('warn', `meet capture: lane ${info.key} lost to page transform ${value.constructor?.name ?? ''}`.trim());
          }
          desc.set.call(this, value);
        },
      });
    }
  }

  if (typeof RTCRtpReceiver?.prototype?.createEncodedStreams === 'function') {
    const original = RTCRtpReceiver.prototype.createEncodedStreams;
    RTCRtpReceiver.prototype.createEncodedStreams = function (...args) {
      pageTapped.add(this);
      return original.apply(this, args);
    };
  }

  function watchPc(pc) {
    const id = nextPc++;
    pc.addEventListener('track', (e) => {
      if (e.track.kind !== 'audio') return;
      const key = `${id}:${e.transceiver?.mid ?? '?'}`;
      receivers.set(e.receiver, { key, tapped: false });
      tap(e.receiver, key);
    });
    pc.addEventListener('datachannel', (e) => {
      if (e.channel.label === 'collections') watchCollections(e.channel);
    });
  }

  if (typeof window.RTCPeerConnection === 'function') {
    const Original = window.RTCPeerConnection;
    const Hooked = function (...args) {
      const pc = new Original(...args);
      watchPc(pc);
      return pc;
    };
    Hooked.prototype = Original.prototype;
    Object.setPrototypeOf(Hooked, Original);
    window.RTCPeerConnection = Hooked;
    if (window.webkitRTCPeerConnection) window.webkitRTCPeerConnection = Hooked;
  }

  class Proto {
    constructor(bytes) {
      this.b = bytes;
      this.p = 0;
    }
    varint() {
      let v = 0;
      let mul = 1;
      while (this.p < this.b.length) {
        const byte = this.b[this.p++];
        v += (byte & 0x7f) * mul;
        if (!(byte & 0x80)) return v;
        mul *= 128;
      }
      return v;
    }
    bytes() {
      const len = this.varint();
      const out = this.b.subarray(this.p, this.p + len);
      this.p += len;
      return out;
    }
    skip(wire) {
      if (wire === 0) this.varint();
      else if (wire === 1) this.p += 8;
      else if (wire === 2) this.bytes();
      else if (wire === 5) this.p += 4;
      else throw new Error(`wire type ${wire}`);
    }
  }

  function fields(bytes, visit) {
    const r = new Proto(bytes);
    while (r.p < r.b.length) {
      const tag = r.varint();
      if (!tag) break;
      if (!visit(tag >>> 3, tag & 7, r)) r.skip(tag & 7);
    }
  }

  function all(bytes, num) {
    const out = [];
    fields(bytes, (f, w, r) => {
      if (f === num && w === 2) {
        out.push(r.bytes());
        return true;
      }
      return false;
    });
    return out;
  }

  const text = new TextDecoder();
  function decodeUser(bytes) {
    const u = { deviceId: '', fullName: '', displayName: '', parentDeviceId: null };
    fields(bytes, (f, w, r) => {
      if (w !== 2 || ![1, 2, 21, 29].includes(f)) return false;
      const s = text.decode(r.bytes());
      if (f === 1) u.deviceId = s;
      else if (f === 2) u.fullName = s;
      else if (f === 21) u.parentDeviceId = s || null;
      else u.displayName = s;
      return true;
    });
    return u;
  }

  function decodeOutput(bytes) {
    const o = { deviceId: '', streamId: '', type: null };
    fields(bytes, (f, w, r) => {
      if (f === 2 && w === 0) {
        o.type = r.varint();
        return true;
      }
      if (w === 2 && (f === 4 || f === 6)) {
        const s = text.decode(r.bytes());
        if (f === 4) o.streamId = s;
        else o.deviceId = s;
        return true;
      }
      return false;
    });
    return o;
  }

  const users = new Map();
  const audioOutputs = new Map();
  const announced = new Map();

  function nameOf(deviceId) {
    const u = users.get(deviceId);
    return u ? u.displayName || u.fullName : '';
  }

  function announce() {
    for (const [csrc, deviceId] of audioOutputs) {
      const parent = users.get(deviceId)?.parentDeviceId ?? null;
      const name = parent ? nameOf(parent) : nameOf(deviceId);
      if (!name || announced.get(csrc) === name) continue;
      announced.set(csrc, name);
      post({ kind: 'participant', track: String(csrc), name });
    }
  }

  function addUsers(list) {
    for (const u of list) {
      if (u.deviceId) users.set(u.deviceId, { ...users.get(u.deviceId), ...Object.fromEntries(Object.entries(u).filter(([, v]) => v !== '' && v !== null)) });
    }
  }

  function applyCollections(bytes) {
    for (const body of all(bytes, 1)) {
      for (const wrap of all(body, 2)) {
        for (const devices of all(wrap, 3)) {
          for (const out of all(devices, 2)) {
            const o = decodeOutput(out);
            const csrc = Number(o.streamId);
            if (o.type === 1 && o.deviceId && Number.isInteger(csrc)) audioOutputs.set(csrc, o.deviceId);
          }
        }
        for (const combo of all(wrap, 13)) for (const list of all(combo, 1)) addUsers(all(list, 2).map(decodeUser));
      }
    }
    announce();
  }

  async function toBytes(data) {
    if (data instanceof ArrayBuffer) return new Uint8Array(data);
    if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    if (data instanceof Blob) return new Uint8Array(await data.arrayBuffer());
    return new TextEncoder().encode(String(data));
  }

  let tail = Promise.resolve();
  function watchCollections(ch) {
    ch.addEventListener('message', (e) => {
      tail = tail
        .then(async () => {
          const bytes = await toBytes(e.data);
          const format = bytes[0] === 0x1f && bytes[1] === 0x8b ? 'gzip' : 'deflate';
          const stream = new Blob([bytes]).stream().pipeThrough(new DecompressionStream(format));
          applyCollections(new Uint8Array(await new Response(stream).arrayBuffer()));
        })
        .catch((err) => note('warn', `meet capture: collections message not read: ${errText(err)}`));
    });
  }

  const SYNC_URL = '/$rpc/google.rtc.meetings.v1.MeetingSpaceService/SyncMeetingSpaceCollections';
  if (typeof window.fetch === 'function') {
    const originalFetch = window.fetch;
    window.fetch = async function (...args) {
      const response = await originalFetch.apply(this, args);
      try {
        if (response.url.includes(SYNC_URL)) {
          response
            .clone()
            .text()
            .then((body) => {
              const bytes = Uint8Array.from(atob(body.trim()), (c) => c.charCodeAt(0));
              for (const a of all(bytes, 2)) for (const b of all(a, 2)) addUsers(all(b, 2).map(decodeUser));
              announce();
            })
            .catch((err) => note('warn', `meet capture: roster not read: ${errText(err)}`));
        }
      } catch (_) {}
      return response;
    };
  }

  function start() {
    try {
      captureWorkerInstance();
    } catch (e) {
      note('warn', `meet capture: worker not created: ${errText(e)}`);
      return;
    }
    note('info', `meet capture started: RTCRtpScriptTransform ${typeof RTCRtpScriptTransform}, AudioDecoder ${typeof AudioDecoder}, DecompressionStream ${typeof DecompressionStream}`);
  }

  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', start, { once: true });
  else start();
})();
