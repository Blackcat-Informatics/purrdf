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
  let port;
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
    const deadline = performance.now() + 15000;
    port.postMessage({ resource, start, length, buffer });
    // A wake can belong to the preceding read. Only a stored status completes this one.
    let status;
    while ((status = Atomics.load(state, 0)) === 0) {
      const remaining = deadline - performance.now();
      if (remaining <= 0 || Atomics.wait(state, 0, 0, remaining) === "timed-out") {
        active = false;
        worker.terminate();
        throw new Error("GTS range timed out");
      }
    }
    if (status === 206) return new Uint8Array(buffer, 4, Number(length)).slice();
    if (status === 404 || status === 503) return null;
    if (status === 412) throw new Error("GTS representation changed");
    throw new Error(`GTS range failed (${status})`);
  }

  let timer;
  try {
    // Starting a nested worker can require the parent's event loop.
    // The private port arrives only after the fetch worker can receive reads.
    port = await new Promise((resolve, reject) => {
      timer = setTimeout(() => reject(new Error("GTS reader failed to start")), 15000);
      worker.onerror = event => reject(new Error(event.message));
      worker.onmessageerror = () => reject(new Error("GTS reader startup message failed"));
      worker.onmessage = ({ ports }) => {
        if (ports.length !== 1) reject(new Error("expected one GTS reader port"));
        else resolve(ports[0]);
      };
    });
    clearTimeout(timer);
    worker.onmessage = null;
    worker.onerror = null;
    worker.onmessageerror = null;
    return await operation(read);
  } finally {
    clearTimeout(timer);
    active = false;
    port?.close();
    worker.terminate();
  }
}

function pin(bytes) {
  if (!(bytes instanceof Uint8Array) || bytes.length !== 32) {
    throw new TypeError("expected a 32-byte publication pin");
  }
  return bytes.join(",");
}
