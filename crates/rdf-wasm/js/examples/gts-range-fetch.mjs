// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: this worker owns the browser's asynchronous HTTP response stream.

// Same-origin public objects only. Foreign origins can hide response
// headers from script. The browser supplies Accept-Encoding for Range.
async function fetchRange({ resource, start, length, buffer }, signal) {
  const { url, extent, etag } = resource;
  const last = start + length - 1n;
  const response = await fetch(url, {
    mode: "same-origin", credentials: "omit", cache: "no-store",
    redirect: "error", referrerPolicy: "no-referrer", signal,
    headers: { Range: `bytes=${start}-${last}`, "If-Match": etag },
  });
  if (response.status !== 206) return response.status;
  const fields = response.headers;
  if (fields.get("ETag") !== etag) return 412;
  if (fields.has("Content-Encoding") || fields.has("Transfer-Encoding") ||
      /^multipart\//i.test(fields.get("Content-Type") ?? "") ||
      fields.get("Content-Range") !== `bytes ${start}-${last}/${extent}` ||
      fields.get("Content-Length") !== String(length)) return -2;

  const target = new Uint8Array(buffer, 4, Number(length));
  const reader = response.body.getReader();
  let at = 0;
  for (;;) {
    const { value, done } = await reader.read();
    if (done) return at === target.length ? 206 : -3;
    if (value.byteLength > target.length - at) return -3;
    target.set(value, at);
    at += value.byteLength;
  }
}

async function answer({ data }) {
  const state = new Int32Array(data.buffer, 0, 1);
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 10000);
  let status;
  try {
    status = await fetchRange(data, controller.signal);
  } catch (cause) {
    status = -1;
    console.error("GTS fetch failed", cause);
  } finally {
    clearTimeout(timer);
    controller.abort();
    Atomics.store(state, 0, status);
    Atomics.notify(state, 0);
  }
}

if (!globalThis.crossOriginIsolated || typeof DedicatedWorkerGlobalScope !== "function" ||
    !(self instanceof DedicatedWorkerGlobalScope)) {
  throw new Error("GTS range fetches need an isolated dedicated worker");
}

// Only the creator receives the endpoint. No global listener accepts requests.
const { port1, port2 } = new MessageChannel();
port1.onmessage = answer;
self.postMessage(null, [port2]);
