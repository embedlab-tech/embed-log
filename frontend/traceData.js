// Where the timeline's answers come from: HTTP when live, WebAssembly in a report. See docs/trace-viewer.md.

function traceDataBreath() {
    return new Promise(resolve => {
        if (typeof requestAnimationFrame === 'function') requestAnimationFrame(() => resolve());
        else setTimeout(resolve, 0);
    });
}

function traceDataBase64Bytes(text) {
    const source = String(text || '').replace(/\s+/g, '');
    if (!source) return new Uint8Array(0);
    const binary = atob(source);
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
    return bytes;
}

function traceDataJoinBytes(list) {
    let total = 0;
    for (const part of list) total += part.length;
    const out = new Uint8Array(total);
    let offset = 0;
    for (const part of list) {
        out.set(part, offset);
        offset += part.length;
    }
    return out;
}

function traceDataAlloc(wasmExports, bytes) {
    const ptr = wasmExports.trace_alloc(Math.max(1, bytes.length));
    if (!ptr) throw new Error('trace memory allocation failed');
    if (bytes.length) new Uint8Array(wasmExports.memory.buffer, ptr, bytes.length).set(bytes);
    return ptr;
}

function traceDataLend(wasmExports, bytes, use) {
    const ptr = traceDataAlloc(wasmExports, bytes);
    try {
        return use(ptr, bytes.length);
    } finally {
        wasmExports.trace_free(ptr, Math.max(1, bytes.length));
    }
}

function traceDataPush(wasmExports, handle, bytes, gapsBytes) {
    const ptr = traceDataAlloc(wasmExports, bytes);
    let gapsPtr = 0;
    if (gapsBytes) gapsPtr = traceDataAlloc(wasmExports, gapsBytes);
    try {
        return wasmExports.trace_push(handle, ptr, bytes.length, gapsPtr, gapsBytes ? gapsBytes.length : 0);
    } finally {
        wasmExports.trace_free(ptr, Math.max(1, bytes.length));
        if (gapsPtr) wasmExports.trace_free(gapsPtr, Math.max(1, gapsBytes.length));
    }
}

function traceDataQuerySync(wasmExports, handle, question) {
    const bytes = new TextEncoder().encode(JSON.stringify(question));
    const ptr = traceDataLend(wasmExports, bytes, (p, len) => wasmExports.trace_query(handle, p, len));
    if (!ptr) throw new Error('trace query failed');
    const view = wasmExports.memory.buffer;
    const length = new DataView(view).getUint32(ptr, true);
    const text = new TextDecoder().decode(new Uint8Array(view, ptr + 4, length));
    return JSON.parse(text);
}

function traceDataProgressEmitter(callback) {
    let last = 0;
    return percent => {
        if (typeof callback !== 'function') return;
        let value = Math.floor(Number(percent));
        if (!Number.isFinite(value)) value = 0;
        value = Math.max(0, Math.min(100, value));
        if (value < last) value = last;
        last = value;
        callback(value);
    };
}

async function traceDataStreamGzip(compressed, onChunk, onProgress) {
    if (typeof DecompressionStream !== 'function') {
        throw new Error('gzip decompression is not available in this browser');
    }
    const stream = new DecompressionStream('gzip');
    const writer = stream.writable.getWriter();
    const reader = stream.readable.getReader();
    let fed = 0;
    let failure = null;
    const writerTask = (async () => {
        try {
            const chunkSize = 64 * 1024;
            for (let offset = 0; offset < compressed.length; offset += chunkSize) {
                const end = Math.min(compressed.length, offset + chunkSize);
                await writer.write(compressed.subarray(offset, end));
                fed = end;
                if (onProgress) onProgress(fed, compressed.length);
            }
            await writer.close();
        } catch (error) {
            failure = error;
            try { await writer.abort(error); } catch {}
        }
    })();
    try {
        while (true) {
            const result = await reader.read();
            if (result.done) break;
            if (result.value && result.value.length) await onChunk(result.value);
        }
    } catch (error) {
        try { await writer.abort(error); } catch {}
        await writerTask;
        throw error;
    }
    await writerTask;
    if (failure) throw failure;
}

function traceDataReadDescriptors() {
    const descriptors = [];
    const traceScripts = document.querySelectorAll('script[type="application/json"][data-trace]');
    const partScripts = Array.from(document.querySelectorAll('script[type="text/plain"][data-trace-part]'));
    traceScripts.forEach(script => {
        const source = script.dataset.trace;
        if (!source) return;
        let info = null;
        let error = null;
        try {
            info = JSON.parse(script.textContent || '');
        } catch (_) {
            error = 'trace metadata is not valid JSON';
            info = { source };
        }
        if (!info || typeof info !== 'object') {
            error = error || 'trace metadata is not readable';
            info = { source };
        }
        if (!error && typeof info.error === 'string' && info.error) error = info.error;
        const parts = partScripts
            .filter(part => part.dataset.tracePart === source)
            .map(part => String(part.textContent || ''));
        descriptors.push({ source, info, error, parts });
    });
    return descriptors;
}

export function traceDataProviderKind(profile) {
    const selected = profile || window.__embedLogProfile || {};
    const caps = selected && selected.capabilities ? selected.capabilities : {};
    if (caps.traceWasm === true) return 'wasm';
    if (caps.traceHttp === true) return 'http';
    if (selected.kind === 'static') return 'wasm';
    return 'http';
}

export class TraceHandle {
    constructor(source, queryFn, info, lanes, closeFn) {
        this.source = source;
        this.queryFn = queryFn;
        this.info = info || {};
        this.lanes = lanes || null;
        this.closeFn = closeFn || null;
    }
    query(question) {
        return Promise.resolve().then(() => this.queryFn(question));
    }
    lanesInfo() { return this.query({ get: 'lanes' }); }
    windowInfo(from, to, px) { return this.query({ get: 'window', from, to, px }); }
    statsInfo(from, to) { return this.query({ get: 'stats', from, to }); }
    detailsInfo(thread, at) { return this.query({ get: 'details', thread, at }); }
    searchInfo(text, after, limit) {
        const question = { get: 'search', text };
        if (after !== null && after !== undefined) question.after = after;
        if (limit !== null && limit !== undefined) question.limit = limit;
        return this.query(question);
    }
    linkInfo(question) { return this.query({ get: 'link', ...question }); }
    close() {
        if (this.closeFn) {
            try { this.closeFn(); } catch (_) {}
            this.closeFn = null;
        }
    }
}

export class TraceWasmProvider {
    constructor() {
        this.traceDescriptors = traceDataReadDescriptors();
        this.wasmExports = null;
        this.handles = new Map();
    }
    async listTraces() {
        return this.traceDescriptors.map(item => ({
            source: item.source,
            live: false,
            error: item.error || null,
            events: item.info && Number.isFinite(item.info.events) ? item.info.events : null,
            gaps: item.info && Number.isFinite(item.info.gaps) ? item.info.gaps : null,
            ticks_per_sec: item.info ? item.info.ticks_per_sec : null,
            total_events: item.info ? item.info.total_events : null,
            complete: item.info ? item.info.complete : true,
        }));
    }
    async traceEnsureWasm() {
        if (this.wasmExports) return this.wasmExports;
        if (typeof WebAssembly === 'undefined' || typeof WebAssembly.Module !== 'function') {
            throw new Error('WebAssembly is not available');
        }
        const script = document.getElementById('trace-wasm');
        if (!script) throw new Error('WebAssembly binary is missing from this report');
        const encoded = String(script.textContent || '').trim();
        if (!encoded) throw new Error('WebAssembly binary is empty');
        try {
            const bytes = traceDataBase64Bytes(encoded);
            const module = await WebAssembly.compile(bytes);
            const instance = await WebAssembly.instantiate(module, {});
            this.wasmExports = instance.exports;
            return this.wasmExports;
        } catch (error) {
            throw new Error(`WebAssembly could not be loaded: ${error && error.message ? error.message : 'unknown error'}`);
        }
    }
    async open(source, options = {}) {
        const descriptor = this.traceDescriptors.find(item => item.source === source);
        if (!descriptor) throw new Error(`trace ${source} is not in this report`);
        if (descriptor.error) throw new Error(descriptor.error);
        const info = descriptor.info || {};
        if (typeof info.metadata !== 'string' || !info.metadata) throw new Error('trace metadata is missing');
        if (typeof WebAssembly === 'undefined' || typeof WebAssembly.Module !== 'function') {
            throw new Error('WebAssembly is not available');
        }
        if (this.handles.has(source)) {
            if (typeof options.onProgress === 'function') options.onProgress(100);
            return this.handles.get(source);
        }
        const emit = traceDataProgressEmitter(options.onProgress);
        emit(0);
        let handle = 0;
        try {
            const wasmExports = await this.traceEnsureWasm();
            emit(1);
            await traceDataBreath();
            const encoder = new TextEncoder();
            handle = traceDataLend(wasmExports, encoder.encode(info.metadata), (ptr, len) => wasmExports.trace_open(ptr, len));
            if (!handle) throw new Error('trace metadata could not be read');
            if (Number.isFinite(info.ticks_per_sec) && info.ticks_per_sec > 0) {
                wasmExports.trace_ticks_per_sec(handle, info.ticks_per_sec);
            }
            if (Array.isArray(info.host)) {
                for (const pair of info.host) {
                    const traceNs = Number(pair && pair.trace_ns);
                    const hostMs = Number(pair && pair.host_ms);
                    if (Number.isFinite(traceNs) && Number.isFinite(hostMs)) {
                        wasmExports.trace_clock(handle, BigInt(Math.trunc(traceNs)), hostMs);
                    }
                }
            }
            const encodedParts = (descriptor.parts || []).map(text => String(text || '').replace(/\s+/g, ''));
            const estimatedBytes = encodedParts.reduce((total, text) => total + Math.floor(text.length * 3 / 4), 0);
            let decodedBytes = 0;
            const decodedParts = [];
            for (const encoded of encodedParts) {
                emit(estimatedBytes ? decodedBytes / Math.max(1, estimatedBytes) * 15 : 0);
                const bytes = traceDataBase64Bytes(encoded);
                decodedParts.push(bytes);
                decodedBytes += bytes.length;
                emit(estimatedBytes ? decodedBytes / Math.max(1, estimatedBytes) * 15 : 0);
                await traceDataBreath();
            }
            const compressed = traceDataJoinBytes(decodedParts);
            decodedParts.length = 0;
            emit(15);
            await traceDataBreath();
            if (compressed.length) {
                const gapsText = Array.isArray(info.gaps) && info.gaps.length ? JSON.stringify(info.gaps) : '';
                const gapsBytes = gapsText ? encoder.encode(gapsText) : null;
                const pieceSize = 200 * 1024;
                let pending = new Uint8Array(pieceSize);
                let pendingLength = 0;
                let firstPush = true;
                const pushPiece = async bytes => {
                    const gaps = firstPush ? gapsBytes : null;
                    const result = traceDataPush(wasmExports, handle, bytes, gaps);
                    firstPush = false;
                    if (result !== 0) throw new Error('trace data could not be decoded');
                    await traceDataBreath();
                };
                await traceDataStreamGzip(compressed, async chunk => {
                    let offset = 0;
                    while (offset < chunk.length) {
                        const take = Math.min(pieceSize - pendingLength, chunk.length - offset);
                        pending.set(chunk.subarray(offset, offset + take), pendingLength);
                        pendingLength += take;
                        offset += take;
                        if (pendingLength === pieceSize) {
                            await pushPiece(pending.subarray(0, pieceSize));
                            pendingLength = 0;
                        }
                    }
                }, fed => emit(15 + fed / Math.max(1, compressed.length) * 85));
                if (pendingLength) await pushPiece(pending.subarray(0, pendingLength));
            }
            const lanes = traceDataQuerySync(wasmExports, handle, { get: 'lanes' });
            if (lanes && lanes.error) throw new Error(lanes.error);
            const traceHandle = new TraceHandle(
                source,
                question => traceDataQuerySync(wasmExports, handle, question),
                info,
                lanes,
                () => wasmExports.trace_close(handle),
            );
            this.handles.set(source, traceHandle);
            emit(100);
            return traceHandle;
        } catch (error) {
            if (handle) {
                try { const exports = this.wasmExports; exports.trace_close(handle); } catch (_) {}
            }
            throw error;
        }
    }
}

export class TraceHttpProvider {
    constructor(options = {}) {
        this.sessionGetter = options.sessionGetter || (() => (window.__embedLogSession && window.__embedLogSession.id) || 'current');
        this.resolvedSessionId = null;
    }
    traceSessionId() {
        const id = String(this.sessionGetter() || 'current');
        if (id !== 'current') return id;
        return this.resolvedSessionId || 'current';
    }
    traceBaseUrl(source, sessionId = null) {
        return `/api/v1/trace/${encodeURIComponent(sessionId ?? this.traceSessionId())}/${encodeURIComponent(source)}`;
    }
    async listTraces() {
        const url = `/api/v1/trace/${encodeURIComponent(this.traceSessionId())}`;
        try {
            const response = await fetch(url, { cache: 'no-store' });
            if (!response.ok) return [];
            const body = await response.json();
            if (body && typeof body.session === 'string' && body.session) this.resolvedSessionId = body.session;
            return Array.isArray(body && body.traces) ? body.traces : [];
        } catch (_) {
            return [];
        }
    }
    traceQuestionPath(source, question, sessionId = null) {
        const rest = { ...question };
        const get = rest.get;
        delete rest.get;
        const params = new URLSearchParams();
        for (const [key, value] of Object.entries(rest)) {
            if (value !== null && value !== undefined) params.set(key, String(value));
        }
        const query = params.toString();
        return `${this.traceBaseUrl(source, sessionId)}/${encodeURIComponent(String(get || ''))}${query ? '?' + query : ''}`;
    }
    async open(source, options = {}) {
        const sessionId = this.traceSessionId();
        const handle = new TraceHandle(source, async question => {
            const response = await fetch(this.traceQuestionPath(source, question, sessionId), { cache: 'no-store' });
            let body = null;
            try { body = await response.json(); } catch (_) { throw new Error('trace answer is not valid JSON'); }
            if (!response.ok) {
                if (body && typeof body.error === 'string') throw new Error(body.error);
                throw new Error(`trace request failed with HTTP ${response.status}`);
            }
            return body;
        }, { source });
        handle.sessionId = sessionId;
        if (typeof options.onProgress === 'function') options.onProgress(100);
        return handle;
    }
}

export function createTraceProvider(profile) {
    return traceDataProviderKind(profile) === 'wasm' ? new TraceWasmProvider() : new TraceHttpProvider();
}
