// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: browser workers own fetch, shared memory and synchronous waits.

// Call in a dedicated query worker. The set has already passed local
// certification. Supply public URLs, exact lengths and strong tags from
// independent publication metadata. One call serves one operation.
export async function withGtsRanges(members, operation) {
  if (!globalThis.crossOriginIsolated || typeof DedicatedWorkerGlobalScope !== "function" ||
      !(self instanceof DedicatedWorkerGlobalScope)) {
    throw new Error("GTS range queries need an isolated dedicated worker");
  }
  const resources = new Map();
  for (const { publication, url, extent, etag } of members) {
    const target = new URL(url, self.location.href);
    if (target.origin !== self.location.origin || target.username || target.password ||
        target.hash || !["https:", "http:"].includes(target.protocol) ||
        typeof extent !== "bigint" || extent <= 0n || extent > 0xffff_ffff_ffff_ffffn ||
        typeof etag !== "string" || !/^"[!#-~]{1,256}"$/.test(etag)) {
      throw new TypeError("invalid public GTS resource");
    }
    const key = pin(publication);
    if (resources.has(key)) throw new Error("ambiguous GTS publication");
    resources.set(key, { url: target.href, extent, etag });
  }

  // One in-flight request. Never expose the shared buffer to WebAssembly.
  const buffer = new SharedArrayBuffer(4 + 1024 * 1024);
  const state = new Int32Array(buffer, 0, 1);
  const worker = new Worker(new URL("./gts-range-fetch.mjs", import.meta.url), { type: "module" });
  const { port1, port2 } = new MessageChannel();
  let credit = 16n * 1024n * 1024n;
  let calls = 256;
  let active = true;

  function read(publication, start, length) {
    const resource = resources.get(pin(publication));
    if (!active || !resource) throw new Error("unavailable GTS publication");
    if (typeof start !== "bigint" || typeof length !== "bigint" ||
        length <= 0n || start < 0n || start + length > resource.extent ||
        length > 1024n * 1024n || length > credit || --calls < 0) {
      throw new RangeError("GTS range or budget exceeded");
    }
    credit -= length;
    Atomics.store(state, 0, 0);
    port1.postMessage({ resource, start, length, buffer });
    if (Atomics.wait(state, 0, 0, 15000) === "timed-out") {
      active = false;
      worker.terminate();
      throw new Error("GTS range timed out");
    }
    const status = Atomics.load(state, 0);
    if (status === 206) return new Uint8Array(buffer, 4, Number(length)).slice();
    if (status === 404 || status === 503) return null;
    if (status === 412) throw new Error("GTS representation changed");
    throw new Error(`GTS range failed (${status})`);
  }

  let timer;
  try {
    // Starting a nested worker can require the parent's event loop.
    // Let the fetch side acknowledge startup before the first blocking read.
    await new Promise((resolve, reject) => {
      timer = setTimeout(() => reject(new Error("GTS reader failed to start")), 15000);
      worker.onerror = event => reject(new Error(event.message));
      port1.onmessage = resolve;
      worker.postMessage(port2, [port2]);
    });
    return await operation(read);
  } finally {
    clearTimeout(timer);
    port1.close();
    active = false;
    worker.terminate();
  }
}

function pin(bytes) {
  if (!(bytes instanceof Uint8Array) || bytes.length !== 32) {
    throw new TypeError("expected a 32-byte publication pin");
  }
  return bytes.join(",");
}
