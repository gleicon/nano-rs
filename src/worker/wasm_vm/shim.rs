//! Guest host-shim prelude for the tab worker.
//!
//! A tab boots an unkernel (Linux-in-WASM) guest inside a bare V8 isolate, which
//! lacks the Web globals the guest's loader touches. This prelude installs the
//! minimal set traced during the spike (docs/wasm-vm-architecture.md
//! §17.1b): the standard Web globals plus thin bridges to the Rust host
//! functions (`__perfNow`, `__getRandom`, `__log`, `__setTimeout`,
//! `__clearTimeout`) that `install_host_functions` binds first.
//!
//! The JS below is payload: each line was validated against a real boot. Two are
//! load-bearing and non-obvious — `performance.timeOrigin` (the guest computes
//! `BigInt(timeOrigin * 1e6)` and crashes on `NaN`) and `MessageChannel` (the
//! scheduler yields through it on `sched_yield`). Do not trim either.

/// JavaScript installed into a fresh tab context before the unkernel bundle runs.
pub(crate) const PRELUDE_JS: &str = r#"
    globalThis.navigator = globalThis.navigator || {};
    // Minimal URL stub: only the eager default-kernel URL (unused, we pass bytes) needs it.
    globalThis.URL = globalThis.URL || class {
      constructor(u, b){ this.href = (b != null ? String(b) : '') + String(u); this.pathname = String(u); }
      toString(){ return this.href; }
    };
    globalThis.queueMicrotask = globalThis.queueMicrotask || ((f)=>Promise.resolve().then(f));
    // Minimal AbortController/AbortSignal: vm.fetch reads signal.aborted.
    globalThis.AbortSignal = globalThis.AbortSignal || class {
      constructor(){ this.aborted=false; this.reason=undefined; this.onabort=null; }
      addEventListener(){} removeEventListener(){} dispatchEvent(){ return true; }
    };
    globalThis.AbortController = globalThis.AbortController || class {
      constructor(){ this.signal = new globalThis.AbortSignal(); }
      abort(r){ this.signal.aborted=true; this.signal.reason=r; if(this.signal.onabort) this.signal.onabort({type:'abort'}); }
    };
    // timeOrigin is load-bearing: guest does BigInt(Math.round(timeOrigin * 1e6)), NaN crashes it.
    globalThis.performance = { now: () => __perfNow(), timeOrigin: Date.now() - __perfNow() };
    globalThis.crypto = globalThis.crypto || { getRandomValues: (a)=>__getRandom(a) };
    // Scheduler yield (sched_yield -> yieldToEventLoop) uses MessageChannel as a macrotask.
    globalThis.MessageChannel = globalThis.MessageChannel || class {
      constructor(){
        const mk = (peer) => ({ onmessage:null, start(){}, close(){},
          postMessage:(d)=>{ __setTimeout(()=>{ peer.onmessage && peer.onmessage({data:d}); }, 0); } });
        this.port1 = mk(null); this.port2 = mk(this.port1);
        this.port1.postMessage = (d)=>{ __setTimeout(()=>{ this.port2.onmessage && this.port2.onmessage({data:d}); }, 0); };
      }
    };
    globalThis.setTimeout = (f,d)=> __setTimeout(f, (d|0));
    globalThis.clearTimeout = (id)=> __clearTimeout(id|0);
    globalThis.setInterval = (f,d)=> __setTimeout(f, (d|0));  // best-effort: one-shot, no reschedule yet
    globalThis.clearInterval = (id)=> __clearTimeout(id|0);
    globalThis.console = { log:(...a)=>__log(a.join(' ')), error:(...a)=>__log('ERR '+a.join(' ')),
                           warn:(...a)=>__log('WARN '+a.join(' ')), info:()=>{}, debug:()=>{} };
    globalThis.TextEncoder = globalThis.TextEncoder || class {
      get encoding(){return 'utf-8';}
      encode(s){ const u=unescape(encodeURIComponent(String(s))); const a=new Uint8Array(u.length);
                 for(let i=0;i<u.length;i++)a[i]=u.charCodeAt(i); return a; }
    };
    globalThis.TextDecoder = globalThis.TextDecoder || class {
      constructor(){} get encoding(){return 'utf-8';}
      decode(b){ if(!b) return ''; const u = b instanceof ArrayBuffer ? new Uint8Array(b)
                    : (ArrayBuffer.isView(b) ? new Uint8Array(b.buffer,b.byteOffset,b.byteLength) : new Uint8Array(b));
                 let s=''; for(let i=0;i<u.length;i++)s+=String.fromCharCode(u[i]);
                 try { return decodeURIComponent(escape(s)); } catch(e){ return s; } }
    };
    // nano's Request (from bind_all) has no `signal`; unkernel's fetch reads
    // request.signal.aborted. Add a lazy, non-aborted signal so that read works.
    if (globalThis.Request && globalThis.Request.prototype && !('signal' in globalThis.Request.prototype)) {
      Object.defineProperty(globalThis.Request.prototype, 'signal', {
        configurable: true,
        get(){ if(!this.__abortSignal) this.__abortSignal = new globalThis.AbortSignal(); return this.__abortSignal; }
      });
    }
    // Build the createKernel options from the injected globals: the kernel wasm
    // always, plus an optional distro image (an OCI/container rootfs as erofs)
    // wrapped in a read-only in-memory BlockDevice over the injected bytes. With
    // a distro, unkernel mounts it read-only under an overlay root and runs its
    // init instead of the base shell.
    // Guest networking backend (installed only when nano sets __netEnabled, i.e.
    // the app's egress policy allows something). connect/lookup bridge to the host
    // functions; socket events arrive via __netDeliver, called from the host each
    // pump turn. `buffered` reports host-side queued bytes so the guest throttles
    // writes (guest->host backpressure); pause/resume stay no-ops (host->guest flow
    // control is handled by the host's bounded event queue).
    globalThis.__netConns = {};
    globalThis.__netDeliver = function(id, kind, payload){
      const ev = globalThis.__netConns[id];
      if (!ev) return;
      if (kind === 'connect') ev.onConnect();
      else if (kind === 'data') ev.onData(new Uint8Array(payload));
      else if (kind === 'end') ev.onEnd();
      else if (kind === 'close') { delete globalThis.__netConns[id]; ev.onClose(payload ? new Error('reset') : null); }
    };
    // UDP flows (backend.udp): the guest's net stack opens one per peer and pumps
    // datagrams; onMessage delivers received datagrams, onClose signals an error
    // (ECONNREFUSED -> the guest raises ICMP port-unreachable).
    globalThis.__netUdps = {};
    globalThis.__netUdpDeliver = function(id, kind, payload){
      const cb = globalThis.__netUdps[id];
      if (!cb) return;
      if (kind === 'message') cb.onMessage(new Uint8Array(payload));
      else if (kind === 'close') { delete globalThis.__netUdps[id]; cb.onClose && cb.onClose({ code: 'ECONNREFUSED' }); }
    };
    globalThis.__netBackend = {
      lookup(name){ const s = globalThis.__netLookup(name); return Promise.resolve(s ? s.split(',') : []); },
      connect(addr, ev){
        const id = globalThis.__netConnect(addr.host, addr.port);
        if (id < 0){ Promise.resolve().then(()=>ev.onClose(new Error('refused')));
          return { write(){}, end(){}, destroy(){}, pause(){}, resume(){}, get buffered(){return 0;} }; }
        globalThis.__netConns[id] = ev;
        return { write(d){ globalThis.__netWrite(id, d); }, end(){ globalThis.__netEnd(id); },
          destroy(){ delete globalThis.__netConns[id]; globalThis.__netDestroy(id); },
          pause(){}, resume(){}, get buffered(){ return globalThis.__netBuffered(id); } };
      },
      udp(addr, cb){
        const id = globalThis.__netUdpOpen(addr.host, addr.port);
        if (id < 0){ Promise.resolve().then(()=>cb.onClose && cb.onClose({ code: 'ECONNREFUSED' }));
          return { send(){}, close(){} }; }
        globalThis.__netUdps[id] = cb;
        return { send(d){ globalThis.__netUdpSend(id, d); },
          close(){ delete globalThis.__netUdps[id]; globalThis.__netUdpClose(id); } };
      },
    };
    globalThis.__kernelOpts = function(){
      const opts = { kernel: new Uint8Array(globalThis.__wasm) };
      if (globalThis.__netEnabled) { opts.net = globalThis.__netBackend; }
      if (globalThis.__distro && globalThis.__distro.byteLength > 0) {
        const d = new Uint8Array(globalThis.__distro);
        opts.distro = {
          size: d.length, readOnly: true, blockSize: 512,
          read(off, views){ let p = off; for (const v of views){ v.set(d.subarray(p, p + v.length)); p += v.length; } },
          write(){ throw new Error('read-only distro disk'); },
        };
      }
      // Restore from a host-supplied snapshot (skips cold boot). The snapshot's
      // kernel fingerprint and distro identity must match the opts above, or
      // createKernel rejects — the host only sets __restore for the same image.
      if (globalThis.__restore && globalThis.__restore.byteLength > 0) {
        opts.restore = globalThis.decodeSnapshot(new Uint8Array(globalThis.__restore));
      }
      return opts;
    };
    'prelude-ok'
"#;
