// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// Node real-execution tests for the ASYNCHRONOUS query surface: the Promise-returning
// twins (`queryAsync` … `updateGovernedAsync`, `Dataset#queryAsync`), driven through the
// package root against the actual optimized wasm module under WebAssembly JavaScript
// Promise Integration.
//
// Every host callback here is a deterministic mock — no endpoint is ever contacted — and
// every mock RECORDS what it was handed (endpoint, forwarded text, headers, context), so
// the assertions observe what PurRDF actually forwarded rather than only what came back.
// Every refusal is paired with a valid neighbour whose result observably differs.
//
// Wall-clock bounds are never asserted: the machine running this is not quiet. Where a
// test is about *when* something settled, the oracle is an ordering fact instead — "the
// twin settled before the resolver's own timer fired" — which a loaded machine cannot
// flip.

import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

import {
  CompiledJsonLdContext,
  Dataset,
  QueryEngine,
  ServiceCatalog,
  hasAsyncQueries,
  ready,
} from "../index.mjs";
import init, {
  AsyncJobOptions,
  AsyncOperationKind,
  DeliveryStatus,
  RunStatus,
  asyncStackRegionBytes,
} from "../pkg/purrdf_wasm.js";
import { NO_JSPI_MESSAGE, runJob } from "../pkg/purrdf_jspi.mjs";
import { CROSS_COUNT, crossDataset, expectedCrossCount } from "./fixtures/yield-workload.mjs";
import { canonicalValue } from "./fixtures/poisoned-surface.mjs";
// One-time wasm instantiation before any test runs.
await ready();

const EX = "http://example.org/";
const XSD_INTEGER = "http://www.w3.org/2001/XMLSchema#integer";
const encoder = new TextEncoder();

// Two local rows, `?s ex:p ?o`, whose objects the remote side knows about.
const LOCAL_NT = [`<${EX}a> <${EX}p> <${EX}o1> .`, `<${EX}b> <${EX}p> <${EX}o2> .`, ""].join("\n");
const local = () => Dataset.parse(LOCAL_NT, "nquads");

/** SPARQL Results JSON for `rows` (IRIs for values starting `http`, plain literals else). */
function srj(vars, rows) {
  const cell = (value) =>
    value.startsWith("http") ? { type: "uri", value } : { type: "literal", value };
  return JSON.stringify({
    head: { vars },
    results: {
      bindings: rows.map((row) =>
        Object.fromEntries(Object.entries(row).map(([name, value]) => [name, cell(value)])),
      ),
    },
  });
}

// The remote side's answer to the forwarded `{ ?o ex:q ?x }`.
const REMOTE_OX = srj(
  ["o", "x"],
  [
    { o: `${EX}o1`, x: "x1" },
    { o: `${EX}o2`, x: "x2" },
  ],
);

const joinQuery = (silent = false, endpoint = `${EX}sparql`) =>
  `SELECT ?s ?x WHERE { ?s <${EX}p> ?o . SERVICE ${silent ? "SILENT " : ""}<${endpoint}> { ?o <${EX}q> ?x } }`;

const JOINED = [`s=${EX}a&x=x1`, `s=${EX}b&x=x2`];
const IDENTITY = [`s=${EX}a`, `s=${EX}b`];

/** A select result's rows as sorted `name=value&…` strings (unbound names omitted). */
function rowsOf(select) {
  return select.rows
    .toArray()
    .map((row) =>
      Object.keys(row)
        .sort()
        .map((name) => `${name}=${row[name].value}`)
        .join("&"),
    )
    .sort();
}

/** A governed partial's (or result's) rows, the same way. */
const partialRows = (outcome) => rowsOf(outcome.partial.result);

/** Resolves to the rejection reason, or fails the test if `promise` resolves. */
async function rejection(promise) {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  assert.fail("expected the promise to reject");
}

/** The synchronous throw of `fn`, or fails the test if it returns. */
function syncThrow(fn) {
  try {
    fn();
  } catch (error) {
    return error;
  }
  assert.fail("expected the call to throw");
}

const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** Turn the event loop until `predicate()` holds (bounded, never a sleep). */
async function turnUntil(predicate, label) {
  for (let turns = 0; turns < 10_000; turns += 1) {
    if (predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
  assert.fail(`the event loop turned 10 000 times without ${label}`);
}

/**
 * A `resolveService` that records every call — request and context, with the signal's
 * state — and answers with `answer(request, ctx)`.
 */
function recordingResolver(answer) {
  const calls = [];
  const resolveService = (request, ctx) => {
    calls.push({ request, ctx, abortedAtCall: ctx.signal.aborted });
    return answer(request, ctx);
  };
  return { calls, resolveService };
}

/** A resolver whose answers the test releases by hand, in any order. */
function deferredResolver() {
  const pending = [];
  const resolveService = (request, ctx) =>
    new Promise((resolve) => {
      pending.push({ request, ctx, resolve });
    });
  return { pending, resolveService };
}

// ---------------------------------------------------------------------------
// An awaited SERVICE, and the host's answers
// ---------------------------------------------------------------------------

test("queryAsync joins remote bindings with local rows", async () => {
  const engine = new QueryEngine();
  const mock = recordingResolver(async () => {
    await delay(5);
    return encoder.encode(REMOTE_OX);
  });
  const result = await engine.queryAsync(local(), joinQuery(), { networkProfile: "v4-unrestricted", resolveService: mock.resolveService });
  assert.equal(result.kind, "select");
  assert.deepEqual(rowsOf(result), JOINED);
  assert.equal(mock.calls.length, 1, "one SERVICE clause, one remote request");
  const [{ request, ctx }] = mock.calls;
  assert.equal(request.kind, "service");
  assert.equal(request.endpoint, `${EX}sparql`);
  assert.match(request.queryText, /^SELECT/);
  assert.match(request.queryText, new RegExp(`<${EX}q>`));
  assert.equal(request.contentType, "application/sparql-query");
  assert.equal(request.accept, "application/sparql-results+json");
  assert.deepEqual(request.headers, []);
  assert.equal(ctx.silent, false);
  assert.ok(ctx.signal instanceof AbortSignal);
});

test("a delayed promise is awaited, not raced", async () => {
  const engine = new QueryEngine();
  let answeredAt;
  const started = performance.now();
  const result = await engine.queryAsync(local(), joinQuery(), {
    networkProfile: "v4-unrestricted", resolveService: async () => {
      // Waits until at least 50 ms have passed by this clock, however the timer rounds.
      const called = performance.now();
      while (performance.now() - called < 50) await delay(50 - (performance.now() - called));
      answeredAt = performance.now();
      return REMOTE_OX;
    },
  });
  const settledAt = performance.now();
  assert.deepEqual(rowsOf(result), JOINED, "the delayed answer is the one joined");
  assert.ok(answeredAt !== undefined, "the resolver ran to its answer");
  assert.ok(settledAt >= answeredAt, "the twin settled only after the resolver answered");
  assert.ok(settledAt - started >= 50, `elapsed ${settledAt - started} ms`);
});

test("a transport failure is a thrown error without SILENT", async () => {
  const engine = new QueryEngine();
  const mock = recordingResolver(async () => ({ kind: "transport", message: "endpoint unreachable" }));
  const error = await rejection(engine.queryAsync(local(), joinQuery(false), { networkProfile: "v4-unrestricted", resolveService: mock.resolveService }));
  assert.ok(error instanceof Error);
  assert.match(error.message, /SERVICE <http:\/\/example\.org\/sparql>: transport: endpoint unreachable/);
  assert.equal(mock.calls.length, 1);
  assert.equal(mock.calls[0].ctx.silent, false);
  assert.equal(typeof error.evidence.async.polls, "number", "a twin's error carries the job's evidence");
});

test("a transport failure is the join identity under SILENT", async () => {
  const engine = new QueryEngine();
  const mock = recordingResolver(async () => ({ kind: "transport", message: "endpoint unreachable" }));
  const result = await engine.queryAsync(local(), joinQuery(true), { networkProfile: "v4-unrestricted", resolveService: mock.resolveService });
  assert.deepEqual(rowsOf(result), IDENTITY, "the local rows survive, nothing remote is bound");
  assert.equal(mock.calls.length, 1, "SILENT still asked the endpoint");
  assert.equal(mock.calls[0].ctx.silent, true, "the host is told the clause is SILENT");
});

// SPARQL 1.1 Federated Query §3.2: a handler that throws or rejects has failed the
// invocation it was answering. That failure is the invocation's, never the job's: SILENT
// answers it with the join identity and records it as a silenced `fault`; without SILENT
// the query fails with the host-fault code, and the handler's own words never reach the
// error a client is shown.
test("a resolver that throws fails its invocation: the join identity under SILENT, recorded as a fault; native-sparql-host-fault without", async () => {
  const engine = new QueryEngine();
  const throwing = {
    networkProfile: "v4-unrestricted", resolveService: () => {
      throw new Error("host bug");
    },
  };
  const rejecting = {
    networkProfile: "v4-unrestricted", resolveService: async () => {
      throw new Error("async host bug");
    },
  };
  for (const [host, words] of [
    [throwing, "host bug"],
    [rejecting, "async host bug"],
  ]) {
    // Under SILENT: the local rows survive unextended, and the governed evidence records
    // the invocation as a fault of the host.
    assert.deepEqual(rowsOf(await engine.queryAsync(local(), joinQuery(true), host)), IDENTITY, words);
    const silenced = await engine.queryGovernedAsync(local(), joinQuery(true), host);
    assert.equal(silenced.isComplete, true);
    assert.deepEqual(rowsOf(silenced.result), IDENTITY, words);
    assert.deepEqual(
      silenced.evidence.silenced.map(({ target, endpoint, kind }) => ({ target, endpoint, kind })),
      [{ target: "service", endpoint: `${EX}sparql`, kind: "fault" }],
      words,
    );
    assert.deepEqual(silenced.evidence.async.silenced, silenced.evidence.silenced);

    // Without SILENT: the request fails under the host-fault code, carrying the job's
    // evidence and the handler's own words — the caller is the host that wrote the
    // handler. (The SPARQL endpoint adapter answers its clients without those words.)
    const loud = await rejection(engine.queryAsync(local(), joinQuery(false), host));
    assert.ok(loud instanceof Error);
    assert.equal(loud.name, "Error");
    assert.equal(loud.code, "native-sparql-host-fault", words);
    assert.match(loud.message, new RegExp(words), "the handler's own words reach the host that wrote it");
    assert.equal(typeof loud.evidence.async.stackHighWaterBytes, "number");
  }

  // The valid neighbour: the same SILENT clause, the resolver reporting its failure as a
  // typed transport failure, is the join identity too — recorded as a transport failure,
  // not a fault.
  const neighbour = await engine.queryGovernedAsync(local(), joinQuery(true), {
    networkProfile: "v4-unrestricted", resolveService: async () => ({ kind: "transport", message: "caught its own network error" }),
  });
  assert.deepEqual(rowsOf(neighbour.result), IDENTITY);
  assert.deepEqual(
    neighbour.evidence.silenced.map(({ kind }) => kind),
    ["transport"],
  );
});

test("a host denial with no catalog installed fails the query, is the identity under SILENT, and never invents a catalog cause", async () => {
  const engine = new QueryEngine();
  const resolveService = async () => ({ kind: "denied", message: "tenant may not federate" });
  const error = await rejection(engine.queryAsync(local(), joinQuery(false), { networkProfile: "v4-unrestricted", resolveService }));
  // No `catalog` option is installed at all: whatever this host reports is its own
  // policy, never a capability a catalog withheld — see the neighbour below, which
  // installs a real catalog and keeps the "withholds the ... capability" wording.
  assert.match(
    error.message,
    /SERVICE <http:\/\/example\.org\/sparql>: the host denied the request: tenant may not federate/,
  );
  assert.doesNotMatch(
    error.message,
    /withholds the .* capability/,
    "a bare host denial must not invent a catalog-capability cause",
  );
  // Under SILENT the denied invocation is the join identity, and the governed evidence
  // records it as a host denial.
  assert.deepEqual(rowsOf(await engine.queryAsync(local(), joinQuery(true), { networkProfile: "v4-unrestricted", resolveService })), IDENTITY);
  const outcome = await engine.queryGovernedAsync(local(), joinQuery(true), { networkProfile: "v4-unrestricted", resolveService });
  assert.deepEqual(
    outcome.evidence.silenced.map(({ target, endpoint, kind }) => ({ target, endpoint, kind })),
    [{ target: "service", endpoint: `${EX}sparql`, kind: "host-denied" }],
  );
  assert.deepEqual(outcome.evidence.async.silenced, outcome.evidence.silenced);
  // The neighbour: a resolver that answers under the same SILENT joins its rows and
  // records nothing.
  const answered = await engine.queryGovernedAsync(local(), joinQuery(true), { networkProfile: "v4-unrestricted", resolveService: async () => REMOTE_OX });
  assert.deepEqual(answered.evidence.silenced, []);
});

test("a catalog denies an endpoint it does not list, before any host call", async () => {
  const engine = new QueryEngine();
  const legacy = recordingResolver(async () => REMOTE_OX);
  assert.deepEqual(rowsOf(await engine.queryAsync(local(), joinQuery(false), { resolveService: legacy.resolveService })), JOINED);
  assert.equal(legacy.calls.length, 1, "profile omission preserves the handler-only v4 behavior");
  const secure = recordingResolver(async () => REMOTE_OX);
  const missing = await rejection(engine.queryAsync(local(), joinQuery(false), { networkProfile: "secure-v1", resolveService: secure.resolveService }));
  assert.match(missing.message, /secure-v1 network profile requires a deny-by-default service catalog/);
  assert.equal(secure.calls.length, 0, "explicit secure-v1 refuses before the host is called");
  const catalog = new ServiceCatalog();
  catalog.addService(
    `${EX}sparql`,
    JSON.stringify({
      capabilities: ["query", "network", "credentials"],
      headers: [
        ["X-Tenant", "a"],
        ["X-Trace", "t-1"],
      ],
      credential: { header: "Authorization", value: "Bearer token" },
      userAgent: "example-agent/1",
      timeoutMs: 1234,
    }),
  );
  const unlisted = recordingResolver(async () => REMOTE_OX);
  const denied = await rejection(
    engine.queryAsync(local(), joinQuery(false, `${EX}elsewhere`), { catalog, resolveService: unlisted.resolveService }),
  );
  assert.match(
    denied.message,
    /SERVICE federation denied: <http:\/\/example\.org\/elsewhere> withholds the query capability: no profile is configured for this service/,
  );
  assert.deepEqual(
    rowsOf(
      await engine.queryAsync(local(), joinQuery(true, `${EX}elsewhere`), { catalog, resolveService: unlisted.resolveService }),
    ),
    IDENTITY,
  );
  assert.equal(unlisted.calls.length, 0, "the host is never asked about a denied endpoint");

  const listed = recordingResolver(async () => REMOTE_OX);
  const result = await engine.queryAsync(local(), joinQuery(false), { catalog, resolveService: listed.resolveService });
  assert.deepEqual(rowsOf(result), JOINED);
  const { request } = listed.calls[0];
  assert.deepEqual(request.headers, [
    ["X-Tenant", "a"],
    ["X-Trace", "t-1"],
    ["Authorization", "Bearer token"],
  ]);
  assert.equal(request.userAgent, "example-agent/1");
  assert.equal(request.timeoutMs, 1234);
});

test("SERVICE SILENT with a resolver still forwards the request", async () => {
  const engine = new QueryEngine();
  const mock = recordingResolver(async () => REMOTE_OX);
  const result = await engine.queryAsync(local(), joinQuery(true), { networkProfile: "v4-unrestricted", resolveService: mock.resolveService });
  assert.deepEqual(rowsOf(result), JOINED, "the answer is joined, not replaced by the identity");
  assert.equal(mock.calls.length, 1);
  assert.equal(mock.calls[0].ctx.silent, true);
  assert.match(mock.calls[0].request.queryText, /^SELECT/);
});

// ---------------------------------------------------------------------------
// Variable and nested endpoints
// ---------------------------------------------------------------------------

// The remote side of a variable endpoint: every endpoint answers with its own name, so a
// row joined to the wrong endpoint's answer is visible.
const answerWithEndpointName = async (request) =>
  srj(["x"], [{ x: `answer-from-${request.endpoint.slice(EX.length)}` }]);

test("a variable endpoint bound by VALUES resolves per row", async () => {
  const engine = new QueryEngine();
  // Both spellings the evaluator accepts: the explicit LATERAL, and the plain join whose
  // VALUES binding reaches the SERVICE as a correlated substitution.
  for (const shape of [
    `SELECT ?g ?x WHERE { VALUES ?g { <${EX}e1> <${EX}e2> } LATERAL { SERVICE ?g { ?s ?p ?x } } }`,
    `SELECT ?g ?x WHERE { VALUES ?g { <${EX}e1> <${EX}e2> } SERVICE ?g { ?s ?p ?x } }`,
  ]) {
    const mock = recordingResolver(answerWithEndpointName);
    const result = await engine.queryAsync(local(), shape, { networkProfile: "v4-unrestricted", resolveService: mock.resolveService });
    assert.deepEqual(
      rowsOf(result),
      [`g=${EX}e1&x=answer-from-e1`, `g=${EX}e2&x=answer-from-e2`],
      shape,
    );
    assert.deepEqual(
      mock.calls.map((call) => call.request.endpoint).sort(),
      [`${EX}e1`, `${EX}e2`],
      "one request per bound endpoint",
    );
    for (const call of mock.calls) assert.match(call.request.queryText, /^SELECT/);
  }
});

test("an endpoint variable nothing binds is refused, under SILENT too", async () => {
  const engine = new QueryEngine();
  const MESSAGE = /^error native-sparql-unsupported: unsupported: SERVICE \?g with no endpoint: .*LATERAL/;
  for (const shape of [
    `SELECT ?g ?x WHERE { SERVICE ?g { ?s ?p ?x } }`,
    // A LATERAL whose left side never binds the endpoint variable.
    `SELECT ?g ?x WHERE { ?a <${EX}p> ?o . LATERAL { SERVICE ?g { ?s ?p ?x } } }`,
    // No invocation is made, so there is no failed invocation for SILENT to absorb:
    // answering the left rows alone would look complete when nobody was asked.
    `SELECT ?s ?g ?x WHERE { ?s <${EX}p> ?o . SERVICE SILENT ?g { ?a ?b ?x } }`,
    `SELECT ?s ?g ?x WHERE { ?s <${EX}p> ?o . OPTIONAL { SERVICE SILENT ?g { ?a ?b ?x } } }`,
  ]) {
    const mock = recordingResolver(answerWithEndpointName);
    const error = await rejection(engine.queryAsync(local(), shape, { networkProfile: "v4-unrestricted", resolveService: mock.resolveService }));
    assert.match(error.message, MESSAGE, shape);
    assert.match(syncThrow(() => engine.query(local(), shape)).message, MESSAGE, "the sync lane says the same");
    assert.equal(mock.calls.length, 0, "an endpoint that was never bound is never asked");
  }
  // The neighbours: the same SILENT clauses with the endpoint bound on the left answer
  // from the endpoint, not with the left rows alone.
  for (const shape of [
    `SELECT ?s ?g ?x WHERE { ?s <${EX}p> ?o . VALUES ?g { <${EX}e1> } SERVICE SILENT ?g { ?a ?b ?x } }`,
    `SELECT ?s ?g ?x WHERE { ?s <${EX}p> ?o . VALUES ?g { <${EX}e1> } OPTIONAL { SERVICE SILENT ?g { ?a ?b ?x } } }`,
  ]) {
    const mock = recordingResolver(answerWithEndpointName);
    const result = await engine.queryAsync(local(), shape, { networkProfile: "v4-unrestricted", resolveService: mock.resolveService });
    assert.deepEqual(
      rowsOf(result),
      [`g=${EX}e1&s=${EX}a&x=answer-from-e1`, `g=${EX}e1&s=${EX}b&x=answer-from-e1`],
      shape,
    );
    assert.deepEqual([...new Set(mock.calls.map((call) => call.request.endpoint))], [`${EX}e1`], shape);
  }
});

// SPARQL 1.1 Federated Query §3.2: an invocation that does not succeed is Ω0 under
// SILENT, whatever the reason. A query run with nowhere to send the request (no source)
// and a SERVICE whose endpoint value is not an IRI are both such invocations: the join
// identity on both lanes, with nobody asked.
test("SERVICE SILENT with no source, or with an endpoint that is not an IRI, is the join identity on both lanes", async () => {
  const engine = new QueryEngine();
  // No source: the job has no resolveService, the synchronous lane never has one. Each
  // lane's result is materialised once, into its own array, and compared from there.
  const noSource = joinQuery(true);
  const asyncIdentity = rowsOf(await engine.queryAsync(local(), noSource));
  const syncIdentity = rowsOf(engine.select(local(), noSource));
  assert.deepEqual(asyncIdentity, IDENTITY);
  assert.deepEqual(syncIdentity, IDENTITY);
  // Without SILENT: the same error on both lanes.
  const asyncError = await rejection(engine.queryAsync(local(), joinQuery(false)));
  assert.equal(
    asyncError.message,
    `error native-sparql-service-unconfigured: SERVICE federation error: no remote query source configured for SERVICE <${EX}sparql>`,
  );
  assert.equal(syncThrow(() => engine.query(local(), joinQuery(false))).message, asyncError.message);
  // Local services and no handler: an unlisted endpoint has no source either.
  assert.deepEqual(
    rowsOf(await engine.queryAsync(local(), noSource, { localServices: { [`${EX}elsewhere`]: local() } })),
    IDENTITY,
  );

  // An endpoint value that is not an IRI, bound before the clause and on the left of an
  // OPTIONAL: Ω0 for its rows, nobody asked; an error without SILENT.
  for (const shape of [
    `SELECT ?s ?e ?x WHERE { ?s <${EX}p> ?o . BIND("x" AS ?e) SERVICE SILENT ?e { ?a ?b ?x } }`,
    `SELECT ?s ?e ?x WHERE { ?s <${EX}p> ?o . VALUES ?e { "x" } OPTIONAL { SERVICE SILENT ?e { ?a ?b ?x } } }`,
  ]) {
    const mock = recordingResolver(answerWithEndpointName);
    const asyncRows = rowsOf(await engine.queryAsync(local(), shape, { networkProfile: "v4-unrestricted", resolveService: mock.resolveService }));
    const syncRows = rowsOf(engine.select(local(), shape));
    assert.deepEqual(asyncRows, [`e=x&s=${EX}a`, `e=x&s=${EX}b`], shape);
    assert.deepEqual(syncRows, asyncRows, shape);
    assert.equal(mock.calls.length, 0, `${shape}: nobody is asked`);
    const loud = shape.replace("SILENT ", "");
    const error = await rejection(engine.queryAsync(local(), loud, { networkProfile: "v4-unrestricted", resolveService: mock.resolveService }));
    assert.match(error.message, /\?e is bound to the literal "x", which is not an IRI/, loud);
    assert.equal(mock.calls.length, 0, `${loud}: nobody is asked`);
  }

  // The answered neighbour: with an IRI endpoint the clause answers from the endpoint.
  const answering = recordingResolver(answerWithEndpointName);
  const bound = `SELECT ?s ?e ?x WHERE { ?s <${EX}p> ?o . BIND(<${EX}e1> AS ?e) SERVICE SILENT ?e { ?a ?b ?x } }`;
  assert.deepEqual(rowsOf(await engine.queryAsync(local(), bound, { networkProfile: "v4-unrestricted", resolveService: answering.resolveService })), [
    `e=${EX}e1&s=${EX}a&x=answer-from-e1`,
    `e=${EX}e1&s=${EX}b&x=answer-from-e1`,
  ]);
  assert.deepEqual([...new Set(answering.calls.map((call) => call.request.endpoint))], [`${EX}e1`]);
});

// A left side binding `?e` to endpoints: `ex:e1` twice, `ex:e2`, `ex:e3` (which answers
// nothing) and `ex:down` (which fails at the transport).
const ENDPOINTS_NT = [
  ["g1", "e1"],
  ["g2", "e2"],
  ["g3", "e1"],
  ["g4", "e3"],
  ["g5", "down"],
]
  .map(([g, e]) => `<${EX}${g}> <${EX}endpoint> <${EX}${e}> .`)
  .concat([""])
  .join("\n");
const endpointsLocal = () => Dataset.parse(ENDPOINTS_NT, "nquads");

// A join is commutative: the endpoint bound on the right of a group join answers the rows,
// and asks the endpoints, of the left-bound form; an OPTIONAL on the right, which need not
// bind it, is refused with nobody asked.
test("a group join binding the endpoint on its right answers as the left-bound form", async () => {
  const engine = new QueryEngine();
  const run = async (shape) => {
    const mock = recordingResolver(answerWithEndpointName);
    const result = await engine.queryAsync(endpointsLocal(), shape, { networkProfile: "v4-unrestricted", resolveService: mock.resolveService });
    return { rows: rowsOf(result), asked: mock.calls.map((call) => call.request.endpoint).sort() };
  };
  const bound = `VALUES ?e { <${EX}e1> <${EX}e2> } ?g <${EX}endpoint> ?e`;
  const leftBound = await run(`SELECT ?g ?e ?x WHERE { { ${bound} } { SERVICE ?e { ?s ?p ?x } } }`);
  assert.equal(leftBound.rows.length, 3);
  assert.deepEqual(leftBound.asked, [`${EX}e1`, `${EX}e2`]);
  for (const shape of [
    `SELECT ?g ?e ?x WHERE { { SERVICE ?e { ?s ?p ?x } } { ${bound} } }`,
    `SELECT ?g ?e ?x WHERE { SERVICE ?e { ?s ?p ?x } { ${bound} } }`,
  ]) {
    assert.deepEqual(await run(shape), leftBound, shape);
    const text = syncThrow(() => engine.query(endpointsLocal(), shape)).message;
    assert.match(text, /no remote query source configured/, "the synchronous lane reaches the endpoint, not a refusal");
  }
  const mock = recordingResolver(answerWithEndpointName);
  const refused = await rejection(
    engine.queryAsync(
      endpointsLocal(),
      `SELECT * WHERE { SERVICE ?e { ?s ?p ?x } OPTIONAL { ?g <${EX}endpoint> ?e } }`,
      { networkProfile: "v4-unrestricted", resolveService: mock.resolveService },
    ),
  );
  assert.match(refused.message, /SERVICE \?e with no endpoint/);
  assert.equal(mock.calls.length, 0);
});

// A left solution that names no endpoint — `?e` left unbound by an OPTIONAL, or bound to a
// literal — refuses the clause before any endpoint is asked, in either row order. Before,
// the solutions ahead of it had already sent their requests (with any credentials the
// handler attaches), so whether a refused query contacted a remote depended on row order.
test("a variable endpoint some solution cannot name refuses the query before any request, in either row order", async () => {
  const engine = new QueryEngine();
  for (const shape of [
    `SELECT * WHERE { VALUES ?g { <${EX}g1> <${EX}nobody> } OPTIONAL { ?g <${EX}endpoint> ?e } SERVICE ?e { ?s ?p ?x } }`,
    `SELECT * WHERE { VALUES ?g { <${EX}nobody> <${EX}g1> } OPTIONAL { ?g <${EX}endpoint> ?e } SERVICE ?e { ?s ?p ?x } }`,
    `SELECT * WHERE { VALUES ?e { <${EX}e1> "x" } SERVICE ?e { ?s ?p ?x } }`,
    `SELECT * WHERE { VALUES ?e { "x" <${EX}e1> } SERVICE ?e { ?s ?p ?x } }`,
  ]) {
    const mock = recordingResolver(answerWithEndpointName);
    const error = await rejection(engine.queryAsync(endpointsLocal(), shape, { networkProfile: "v4-unrestricted", resolveService: mock.resolveService }));
    assert.match(error.message, /some solutions of the pattern before it leave it unbound|which is not an IRI/, shape);
    assert.equal(mock.calls.length, 0, `${shape}: nobody is asked`);
    assert.equal(syncThrow(() => engine.query(endpointsLocal(), shape)).message, error.message, shape);
  }
  // The valid neighbour: every solution names an endpoint, and each is asked once.
  const mock = recordingResolver(answerWithEndpointName);
  const answered = await engine.queryAsync(
    endpointsLocal(),
    `SELECT ?g ?e ?x WHERE { VALUES ?g { <${EX}g1> <${EX}g2> } OPTIONAL { ?g <${EX}endpoint> ?e } SERVICE ?e { ?s ?p ?x } }`,
    { networkProfile: "v4-unrestricted", resolveService: mock.resolveService },
  );
  assert.deepEqual(rowsOf(answered), [
    `e=${EX}e1&g=${EX}g1&x=answer-from-e1`,
    `e=${EX}e2&g=${EX}g2&x=answer-from-e2`,
  ]);
  assert.deepEqual(mock.calls.map((call) => call.request.endpoint).sort(), [`${EX}e1`, `${EX}e2`]);
});
const answerPerEndpoint = async (request) => {
  const name = request.endpoint.slice(EX.length);
  if (name === "down") return { kind: "transport", message: "endpoint unreachable" };
  if (name === "e3") return srj(["x"], []);
  return srj(["x"], [{ x: `answer-from-${name}` }]);
};
const BOUND_LEFT = `VALUES ?e { <${EX}e1> <${EX}e2> <${EX}e3> } ?g <${EX}endpoint> ?e`;
const distinctEndpoints = (mock) => [...new Set(mock.calls.map((call) => call.request.endpoint))].sort();
const row = (g, e, x) => [`e=${EX}${e}`, `g=${EX}${g}`].concat(x ? [`x=${x}`] : []).join("&");

test("a variable endpoint bound by an OPTIONAL, group join or MINUS left side is asked once per endpoint", async () => {
  const engine = new QueryEngine();
  const cases = [
    {
      shape: `${BOUND_LEFT} OPTIONAL { SERVICE ?e { ?s ?p ?x } }`,
      // ex:g4's endpoint answered nothing: the OPTIONAL keeps its left bindings.
      rows: [
        row("g1", "e1", "answer-from-e1"),
        row("g2", "e2", "answer-from-e2"),
        row("g3", "e1", "answer-from-e1"),
        row("g4", "e3"),
      ],
    },
    {
      shape: `{ ${BOUND_LEFT} } { SERVICE ?e { ?s ?p ?x } }`,
      rows: [row("g1", "e1", "answer-from-e1"), row("g2", "e2", "answer-from-e2"), row("g3", "e1", "answer-from-e1")],
    },
    {
      // Every row whose endpoint has an answer is removed; ex:g4's has none.
      shape: `${BOUND_LEFT} MINUS { SERVICE ?e { ?s ?p ?x } }`,
      rows: [row("g4", "e3")],
    },
  ];
  for (const { shape, rows } of cases) {
    const query = `SELECT ?g ?e ?x WHERE { ${shape} }`;
    const mock = recordingResolver(answerPerEndpoint);
    const result = await engine.queryAsync(endpointsLocal(), query, { networkProfile: "v4-unrestricted", resolveService: mock.resolveService });
    assert.deepEqual(rowsOf(result), [...rows].sort(), shape);
    assert.equal(mock.calls.length, 3, `${shape}: one request per distinct endpoint`);
    assert.deepEqual(distinctEndpoints(mock), [`${EX}e1`, `${EX}e2`, `${EX}e3`], shape);
    for (const call of mock.calls) assert.match(call.request.queryText, /^SELECT/);
  }
});

test("SILENT swallows one variable endpoint's failure for that endpoint only", async () => {
  const engine = new QueryEngine();
  const left = `?g <${EX}endpoint> ?e`;
  const answered = [row("g1", "e1", "answer-from-e1"), row("g2", "e2", "answer-from-e2"), row("g3", "e1", "answer-from-e1")];
  for (const [shape, rows] of [
    [`${left} OPTIONAL { SERVICE SILENT ?e { ?s ?p ?x } }`, [...answered, row("g4", "e3"), row("g5", "down")]],
    // The failed endpoint contributes its own left row and pads nobody else's.
    [`{ ${left} } { SERVICE SILENT ?e { ?s ?p ?x } }`, [...answered, row("g5", "down")]],
    // Under MINUS the failed endpoint subtracts nothing from its own row, while each
    // answering endpoint removes its own rows; ex:e3 answered nothing and removes none.
    [`${left} MINUS { SERVICE SILENT ?e { ?s ?p ?x } }`, [row("g4", "e3"), row("g5", "down")]],
  ]) {
    const mock = recordingResolver(answerPerEndpoint);
    const result = await engine.queryAsync(endpointsLocal(), `SELECT ?g ?e ?x WHERE { ${shape} }`, {
      networkProfile: "v4-unrestricted", resolveService: mock.resolveService,
    });
    assert.deepEqual(rowsOf(result).sort(), rows.sort(), shape);
    assert.equal(mock.calls.length, 4, shape);
    assert.ok(mock.calls.every((call) => call.ctx.silent === true), shape);
  }
  // Without SILENT the failure fails the query.
  const mock = recordingResolver(answerPerEndpoint);
  const error = await rejection(
    engine.queryAsync(endpointsLocal(), `SELECT ?g ?e ?x WHERE { ${left} OPTIONAL { SERVICE ?e { ?s ?p ?x } } }`, {
      networkProfile: "v4-unrestricted", resolveService: mock.resolveService,
    }),
  );
  assert.match(error.message, /SERVICE <http:\/\/example\.org\/down>/);
});

test("a nested SERVICE is forwarded inside the outer request text", async () => {
  const engine = new QueryEngine();
  const mock = recordingResolver(async () => srj(["x", "y"], [{ x: "outer-x", y: "inner-y" }]));
  const result = await engine.queryAsync(
    local(),
    `SELECT ?x ?y WHERE { SERVICE <${EX}outer> { ?s ?p ?x SERVICE <${EX}inner> { ?x ?q ?y } } }`,
    { networkProfile: "v4-unrestricted", resolveService: mock.resolveService },
  );
  assert.deepEqual(rowsOf(result), ["x=outer-x&y=inner-y"]);
  assert.equal(mock.calls.length, 1, "only the outer endpoint is asked; it owns the inner clause");
  assert.equal(mock.calls[0].request.endpoint, `${EX}outer`);
  assert.match(mock.calls[0].request.queryText, new RegExp(`SERVICE <${EX}inner> \\{`));
});

// ---------------------------------------------------------------------------
// The synchronous lane is unchanged
// ---------------------------------------------------------------------------

test("queryAsync without resolveService fails like the sync path", async () => {
  const engine = new QueryEngine();
  const asyncError = await rejection(engine.queryAsync(local(), joinQuery()));
  const syncError = syncThrow(() => engine.query(local(), joinQuery()));
  assert.equal(asyncError.message, syncError.message);
  assert.match(asyncError.message, /no remote query source configured for SERVICE <http:\/\/example\.org\/sparql>/);
  // The neighbour: the same query with a resolver answers.
  const answered = await engine.queryAsync(local(), joinQuery(), { networkProfile: "v4-unrestricted", resolveService: async () => REMOTE_OX });
  assert.deepEqual(rowsOf(answered), JOINED);
});

test("synchronous query methods are unchanged", () => {
  const TRIG = `
@prefix ex: <https://example.org/> .
ex:a ex:knows ex:b .
ex:a ex:name "Ann" .
ex:b ex:name "Bob" .
graph <https://example.org/g> { ex:c ex:knows ex:a . }
`;
  // A SERVICE clause hard-fails offline.
  assert.throws(() =>
    Dataset.parse(TRIG, "trig").query(
      "PREFIX ex: <https://example.org/> SELECT ?o WHERE { SERVICE <https://remote.example.org/sparql> { ?s ex:knows ?o } }",
    ),
  );

  // SERVICE SILENT and LOAD SILENT succeed with nothing fetched.
  const ds = Dataset.parse("@prefix ex: <https://example.org/> . ex:a ex:p ex:b .", "turtle");
  assert.throws(() => ds.query("SELECT * WHERE { ?s ?p ?o SERVICE <https://example.org/endpoint> { ?a ?b ?c } }").body);
  const json = JSON.parse(
    ds.query("SELECT * WHERE { ?s ?p ?o SERVICE SILENT <https://example.org/endpoint> { ?a ?b ?c } }").body,
  );
  assert.equal(json.results.bindings.length, 1);
  assert.equal("a" in json.results.bindings[0], false, "nothing remote may be bound");
  assert.equal(json.results.bindings[0].s.value, "https://example.org/a");
  const engine = new QueryEngine();
  const before = canonicalValue(ds.canonicalize("unlimited"));
  assert.throws(() => engine.update(ds, "LOAD <https://example.org/doc>").dataset);
  engine.update(ds, "LOAD SILENT <https://example.org/doc>").dataset;
  assert.equal(canonicalValue(ds.canonicalize("unlimited")), before, "LOAD SILENT must leave the dataset untouched");

  // A genuine query error still throws on the governed lane.
  const governed = Dataset.parse(TRIG, "trig");
  assert.throws(() => engine.queryGoverned(governed, "SELECT ?x WHERE { this is not sparql"));
  assert.throws(() =>
    engine.queryGoverned(
      governed,
      "PREFIX ex: <https://example.org/> SELECT ?o WHERE { SERVICE <https://remote.example.org/sparql> { ?s ex:knows ?o } }",
    ),
  );
});

// ---------------------------------------------------------------------------
// U1: every evaluating surface has a twin
// ---------------------------------------------------------------------------

const TWIN_NT = [
  `<${EX}a> <${EX}p> <${EX}o1> .`,
  `<${EX}b> <${EX}p> <${EX}o2> .`,
  `<${EX}a> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <${EX}Cat> .`,
  `<${EX}Cat> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <${EX}Animal> .`,
  "",
].join("\n");
const twinData = () => Dataset.parse(TWIN_NT, "nquads");

test("every async twin evaluates", async () => {
  const engine = new QueryEngine();
  const data = twinData();
  const SELECT = `SELECT ?s ?o WHERE { ?s <${EX}p> ?o }`;
  const ASK = `ASK { ?s <${EX}p> ?o }`;
  const CONSTRUCT = `CONSTRUCT { ?o <${EX}back> ?s } WHERE { ?s <${EX}p> ?o }`;
  const DESCRIBE = `DESCRIBE <${EX}a>`;

  const query = await engine.queryAsync(data, SELECT);
  assert.equal(query.kind, "select");
  assert.deepEqual(rowsOf(query), rowsOf(engine.query(data, SELECT)));
  assert.equal(query.rowCount, 2);

  const select = await engine.selectAsync(data, SELECT);
  const selectSync = engine.select(data, SELECT);
  assert.deepEqual(select.variables, selectSync.variables);
  assert.deepEqual(rowsOf(select), rowsOf(selectSync));

  assert.equal(await engine.askAsync(data, ASK).then(result => result.boolean), true);
  assert.equal(await engine.askAsync(data, `ASK { ?s <${EX}absent> ?o }`).then(result => result.boolean), false);
  assert.equal(engine.ask(data, ASK).boolean, true);

  const constructed = await engine.constructAsync(data, CONSTRUCT).then(result => result.dataset);
  assert.ok(constructed instanceof Dataset);
  assert.equal(constructed.size, 2);
  assert.ok(canonicalValue(constructed.isomorphic(engine.construct(data, CONSTRUCT).dataset, "unlimited")));

  const described = await engine.describeAsync(data, DESCRIBE).then(result => result.dataset);
  const describedSync = engine.describe(data, DESCRIBE).dataset;
  assert.ok(described.size > 0);
  assert.ok(canonicalValue(described.isomorphic(describedSync, "unlimited")));

  // queryRawAsync: JSON and Turtle, the default format, and a provenance namespace.
  assert.equal(await engine.queryRawAsync(data, SELECT, { format: "json" }).then(result => result.body), engine.queryRaw(data, SELECT, { format: "json" }).body);
  const turtle = await engine.queryRawAsync(data, CONSTRUCT, { format: "turtle" }).then(result => result.body);
  assert.equal(turtle, engine.queryRaw(data, CONSTRUCT, { format: "turtle" }).body);
  assert.match(turtle, /back/);
  assert.equal(await engine.queryRawAsync(data, SELECT).then(result => result.body), engine.queryRaw(data, SELECT).body);
  const provenanceNamespace = { prefix: "prov", iri: `${EX}ns/prov#` };
  assert.equal(
    await engine.queryRawAsync(data, ASK, { format: "json", provenanceNamespace }).then(result => result.body),
    engine.queryRaw(data, ASK, { format: "json", provenanceNamespace }).body,
  );

  // queryRawBytesAsync: the UTF-8 of the string.
  const json = await engine.queryRawAsync(data, SELECT, { format: "json" }).then(result => result.body);
  const bytes = await engine.queryRawBytesAsync(data, SELECT, { format: "json" }).then(result => result.body);
  assert.ok(bytes instanceof Uint8Array);
  assert.deepEqual(bytes, encoder.encode(json));

  // The configured and compiled-context JSON-LD lanes.
  const optionsJson = JSON.stringify({ version: 1, mode: "context", prefixes: { ex: EX } });
  assert.equal(
    await engine.queryRawAsync(data, CONSTRUCT, { format: "jsonld", optionsJson }).then(result => result.body),
    engine.queryRawConfigured(data, CONSTRUCT, undefined, "jsonld", optionsJson).body,
  );
  const context = new CompiledJsonLdContext(optionsJson);
  assert.equal(
    await engine.queryRawWithContextAsync(data, CONSTRUCT, "jsonld", context).then(result => result.body),
    engine.queryRawWithContext(data, CONSTRUCT, undefined, "jsonld", context).body,
  );

  // Dataset#queryAsync, with and without a base.
  assert.equal(await data.queryAsync(SELECT).then(result => result.body), data.query(SELECT).body);
  assert.equal(
    await data.queryAsync("SELECT ?s WHERE { ?s <p> ?o }", { base: EX }).then(result => result.body),
    data.query("SELECT ?s WHERE { ?s <p> ?o }", EX).body,
  );

  // The governed query twin: equal answers, the async evidence attached.
  const governed = await engine.queryGovernedAsync(data, SELECT, { fuel: 1_000_000 });
  const governedSync = engine.queryGoverned(data, SELECT, { fuel: 1_000_000 });
  assert.equal(governed.isComplete, true);
  assert.deepEqual(rowsOf(governed.result), rowsOf(governedSync.result));
  assert.equal(governed.evidence.limits.fuel, governedSync.evidence.limits.fuel);
  assert.ok(governed.evidence.async.polls > 0);
  const capped = await engine.queryGovernedAsync(data, SELECT, { maxAnswers: 1 });
  const cappedSync = engine.queryGoverned(data, SELECT, { maxAnswers: 1 });
  assert.equal(capped.isComplete, false);
  assert.equal(capped.tripped.label, cappedSync.tripped.label);
  assert.equal(capped.partial.result.rowCount, cappedSync.partial.result.rowCount);

  // The entailment twin.
  const ANIMALS = `SELECT ?x WHERE { ?x a <${EX}Animal> }`;
  const entailed = await engine.queryEntailmentGovernedAsync(data, ANIMALS, "rdfs", { fuel: 10_000_000 });
  const entailedSync = engine.queryEntailmentGoverned(data, ANIMALS, "rdfs", { fuel: 10_000_000 });
  assert.equal(entailed.phase, "answered");
  assert.equal(entailed.phase, entailedSync.phase);
  const entailedRows = rowsOf(entailed.outcome.result);
  assert.deepEqual(entailedRows, [`x=${EX}a`]);
  assert.deepEqual(entailedRows, rowsOf(entailedSync.outcome.result));
  assert.equal(entailed.report, entailedSync.report);
  assert.ok(entailed.evidence.async.polls > 0);
  assert.equal(entailed.outcome.evidence.async, entailed.evidence.async);

  // The update twins apply exactly what the synchronous ones do.
  const INSERT = `INSERT { ?o <${EX}inv> ?s } WHERE { ?s <${EX}p> ?o }`;
  const target = twinData();
  const generation = target.generation;
  assert.equal(await engine.updateAsync(target, INSERT).then(result => result.dataset), target);
  const control = engine.update(twinData(), INSERT).dataset;
  assert.ok(canonicalValue(target.isomorphic(control, "unlimited")));
  assert.equal(target.size, 6);
  assert.equal(target.generation, generation + 1n);
  const governedTarget = twinData();
  const applied = await engine.updateGovernedAsync(governedTarget, INSERT, { fuel: 1_000_000 });
  const governedControl = twinData();
  assert.equal(engine.updateGoverned(governedControl, INSERT, { fuel: 1_000_000 }).isApplied, true);
  assert.equal(applied.isApplied, true);
  assert.ok(canonicalValue(governedTarget.isomorphic(governedControl, "unlimited")));
  assert.equal(typeof applied.evidence.async.polls, "number");
  const trippedTarget = twinData();
  const tripped = await engine.updateGovernedAsync(trippedTarget, INSERT, { fuel: 0 });
  assert.equal(tripped.isApplied, false, "a tripped update applies nothing");
  assert.equal(trippedTarget.size, 4);
  assert.equal(trippedTarget.generation, 0n);

  // Kind mismatches and parse errors carry the synchronous messages.
  for (const [asyncCall, syncCall] of [
    [() => engine.selectAsync(data, ASK), () => engine.select(data, ASK)],
    [() => engine.askAsync(data, SELECT).then(result => result.boolean), () => engine.ask(data, SELECT).boolean],
    [() => engine.constructAsync(data, SELECT).then(result => result.dataset), () => engine.construct(data, SELECT).dataset],
    [() => engine.describeAsync(data, SELECT).then(result => result.dataset), () => engine.describe(data, SELECT).dataset],
    [() => engine.queryAsync(data, "SELEKT"), () => engine.query(data, "SELEKT")],
  ]) {
    const asyncError = await rejection(asyncCall());
    assert.equal(asyncError.message, syncThrow(syncCall).message);
  }

  // updateGovernedAsync refuses maxAnswers with the synchronous message; the neighbour
  // without it applies.
  const refusedTarget = twinData();
  const refused = await rejection(engine.updateGovernedAsync(refusedTarget, INSERT, { maxAnswers: 1 }));
  assert.equal(refused.message, syncThrow(() => engine.updateGoverned(twinData(), INSERT, { maxAnswers: 1 })).message);
  assert.equal(refusedTarget.size, 4, "the refused update applied nothing");
  const neighbour = twinData();
  const neighbourOutcome = await engine.updateGovernedAsync(neighbour, INSERT, { fuel: 1_000_000 });
  assert.equal(neighbourOutcome.isApplied, true);
  assert.equal(neighbour.size, 6);
});

// ---------------------------------------------------------------------------
// U2: yielding and cancellation
// ---------------------------------------------------------------------------

// The oracle is another party's `setTimeout(…, 0)` timer, scheduled before the job
// begins, which records whether the job was still running when it fired. Every yield is
// itself a `setTimeout(…, 0)` task queued after that timer, so the first yield lets it
// fire while the job runs; a job that never yields runs to completion inside the turn
// that began it, and the timer fires only afterwards. Both are event-loop orderings,
// not durations: no clock is read and nothing is calibrated.
test("a yielding job lets a setTimeout(…, 0) timer another party scheduled fire between its turns; a job that never yields does not", async () => {
  const engine = new QueryEngine();
  const size = 100;
  const dataset = crossDataset(size);
  const expected = expectedCrossCount(size);
  // Arm a timer and run `job()`; resolves to what the timer saw when it fired.
  const raceTimer = async (job) => {
    let done = false;
    const seen = new Promise((resolve) => {
      setTimeout(() => resolve({ jobDoneWhenTimerFired: done }), 0);
    });
    const outcome = await job();
    done = true;
    return { ...(await seen), outcome };
  };
  try {
    // Every 64th poll is a yield: thousands of candidate pairs make many turns.
    const yielding = await raceTimer(() => engine.queryGovernedAsync(dataset, CROSS_COUNT, { yieldEveryPolls: 64 }));
    assert.equal(yielding.outcome.isComplete, true);
    assert.equal(yielding.outcome.result.rows.take(0).c.value, expected);
    assert.ok(yielding.outcome.evidence.async.yields > 0, `evidence.async.yields = ${yielding.outcome.evidence.async.yields}`);
    assert.equal(yielding.jobDoneWhenTimerFired, false, "the timer fired between the job's turns, while it was still running");

    // The neighbour: a yield quantum the job's poll count never reaches, so it never
    // yields, finishes in the turn that began it, and the timer fires only after it.
    const quantum = 2 ** 31 - 1;
    const unyielding = await raceTimer(() => engine.queryGovernedAsync(dataset, CROSS_COUNT, { yieldEveryPolls: quantum }));
    assert.equal(unyielding.outcome.isComplete, true);
    assert.equal(unyielding.outcome.result.rows.take(0).c.value, expected);
    assert.equal(unyielding.outcome.evidence.async.yields, 0, "a quantum past the poll count yields nowhere");
    assert.ok(unyielding.outcome.evidence.async.polls < quantum);
    assert.equal(unyielding.jobDoneWhenTimerFired, true, "the timer fired only once the job had finished");

    // The synchronous lane gives the same count, so the async lane's answers are the
    // query's, not an artifact of yielding.
    assert.equal(engine.select(dataset, CROSS_COUNT).rows.take(0).c.value, expected);
  } finally {
    dataset.free();
  }
});

// A dataset whose three-way self cross product cannot finish in any time a test would
// wait for, so a cancellation always lands while it runs.
function wideDataset(size) {
  const lines = [];
  for (let index = 0; index < size; index += 1) {
    lines.push(`<${EX}w${index}> <${EX}v> "${index}"^^<${XSD_INTEGER}> .`);
  }
  return Dataset.parse(`${lines.join("\n")}\n`, "nquads");
}
const ENDLESS_COUNT = `SELECT (COUNT(*) AS ?n) WHERE { ?a <${EX}v> ?x . ?b <${EX}v> ?y . ?c <${EX}v> ?z }`;
// A query whose SERVICE is its leading pattern: a trip while the exchange is awaited
// truncates at the origin, where the positional-prefix claim is exact.
const LEADING_SERVICE = (silent = false) =>
  `SELECT ?o ?x WHERE { SERVICE ${silent ? "SILENT " : ""}<${EX}sparql> { ?o <${EX}q> ?x } }`;
const ENDLESS_ROWS = `SELECT ?a ?b ?c WHERE { ?a <${EX}v> ?x . ?b <${EX}v> ?y . ?c <${EX}v> ?z }`;

test("AbortSignal cancels a running query", async () => {
  const engine = new QueryEngine();
  const wide = wideDataset(1000);

  // Ungoverned: the twin rejects with the signal's reason, an AbortError.
  const controller = new AbortController();
  setTimeout(() => controller.abort(), 20);
  const error = await rejection(engine.queryAsync(wide, ENDLESS_COUNT, { signal: controller.signal, yieldEveryPolls: 1024 }));
  assert.equal(error.name, "AbortError");
  assert.equal(error.cause, controller.signal.reason);

  // Governed: the trip is an outcome carrying certain rows.
  const governedController = new AbortController();
  setTimeout(() => governedController.abort(), 20);
  const outcome = await engine.queryGovernedAsync(wideDataset(100), ENDLESS_ROWS, {
    signal: governedController.signal,
    yieldEveryPolls: 1024,
  });
  assert.equal(outcome.isComplete, false);
  assert.equal(outcome.tripped.kind, "stopped");
  assert.equal(outcome.tripped.cause, "cancelled");
  assert.equal(outcome.partial.isCertain, true);
  assert.ok(outcome.evidence.async.yields > 0, "the cancellation was observed between slices");

  // A cancellation that lands while a SERVICE is awaited is the honouring row: the
  // exchange is abandoned where it stands, so the (empty) rows in hand keep their
  // positional-prefix claim.
  const serviceController = new AbortController();
  const awaited = engine.queryGovernedAsync(local(), LEADING_SERVICE(), {
    signal: serviceController.signal, networkProfile: "v4-unrestricted",
    resolveService: (request, ctx) =>
      new Promise((resolve) => {
        serviceController.abort();
        ctx.signal.addEventListener("abort", () => resolve(REMOTE_OX));
      }),
  });
  const serviceOutcome = await awaited;
  assert.equal(serviceOutcome.tripped.cause, "cancelled");
  assert.equal(serviceOutcome.partial.isPositionalPrefix, true);
  assert.deepEqual(partialRows(serviceOutcome), []);

  // The neighbour: the same governed call with a signal that never fires completes.
  const neighbour = await engine.queryGovernedAsync(local(), LEADING_SERVICE(), {
    signal: new AbortController().signal, networkProfile: "v4-unrestricted",
    resolveService: async () => REMOTE_OX,
  });
  assert.equal(neighbour.isComplete, true);
  assert.deepEqual(rowsOf(neighbour.result), [`o=${EX}o1&x=x1`, `o=${EX}o2&x=x2`]);
});

test("a resolver that ignores ctx.signal still cancels promptly", async () => {
  const engine = new QueryEngine();
  let resolverAnswered = false;
  const controller = new AbortController();
  setTimeout(() => controller.abort(), 20);
  const error = await rejection(
    engine.queryAsync(local(), joinQuery(), {
      signal: controller.signal, networkProfile: "v4-unrestricted",
      // Never looks at its signal: answers after 500 ms whatever happens.
      resolveService: () =>
        new Promise((resolve) =>
          setTimeout(() => {
            resolverAnswered = true;
            resolve(REMOTE_OX);
          }, 500),
        ),
    }),
  );
  assert.equal(error.name, "AbortError");
  assert.equal(resolverAnswered, false, "the twin settled on the abort, not on the resolver's answer");

  // Through the scheduler directly: the late answer, delivered by the mock to the job it
  // was asked for, is refused — the job has finished, nothing is resumed.
  const options = AsyncJobOptions.fromJs(AsyncOperationKind.Raw, { format: "json", networkProfile: "v4-unrestricted" }, 1, false, undefined);
  const job = engine.beginAsync(local(), AsyncOperationKind.Raw, joinQuery(), options);
  options.free();
  const late = {};
  let lateDone;
  const lateDelivered = new Promise((resolve) => {
    lateDone = resolve;
  });
  const lowLevel = new AbortController();
  setTimeout(() => lowLevel.abort(), 20);
  try {
    const status = await runJob(job, {
      signal: lowLevel.signal,
      resolveService: () =>
        new Promise((resolve) =>
          setTimeout(() => {
            late.status = job.deliverFailure(1, "transport", "the answer arrived late");
            resolve(REMOTE_OX);
            lateDone();
          }, 500),
        ),
    });
    assert.equal(status, RunStatus.Error, "the run stored an error");
    assert.equal(job.errorKind, "cancelled");
    assert.equal(job.errorCode, "native-sparql-cancelled");
    await lateDelivered;
    assert.equal(late.status, DeliveryStatus.Finished, "a delivery after the job finished is refused");
    assert.equal(job.isFinished, true);
  } finally {
    job.finish();
    job.free();
  }

  // The neighbour: an answer that arrives before the abort is accepted and joined.
  const neighbourController = new AbortController();
  const answered = engine.queryAsync(local(), joinQuery(), {
    signal: neighbourController.signal, networkProfile: "v4-unrestricted",
    resolveService: async () => REMOTE_OX,
  });
  const result = await answered;
  neighbourController.abort();
  assert.deepEqual(rowsOf(result), JOINED);
});

test("deadlineMs spans the awaited SERVICE time", async () => {
  const engine = new QueryEngine();
  for (const silent of [false, true]) {
    let resolverAnswered = false;
    const outcome = await engine.queryGovernedAsync(local(), LEADING_SERVICE(silent), {
      deadlineMs: 30, networkProfile: "v4-unrestricted",
      resolveService: () =>
        new Promise((resolve) =>
          setTimeout(() => {
            resolverAnswered = true;
            resolve(REMOTE_OX);
          }, 60),
        ),
    });
    assert.equal(outcome.isComplete, false, `silent=${silent}: a deadline is never the join identity`);
    assert.equal(outcome.tripped.kind, "stopped");
    assert.equal(outcome.tripped.cause, "deadline-exceeded");
    assert.equal(outcome.partial.isPositionalPrefix, true, "the abandoned exchange leaves a prefix");
    assert.deepEqual(partialRows(outcome), []);
    assert.equal(resolverAnswered, false, "the deadline, not the 60 ms answer, ended the wait");
    assert.equal(outcome.evidence.async.serviceEffects, 1);
  }
  // The neighbour: a deadline beyond the resolver's answer completes.
  const neighbour = await engine.queryGovernedAsync(local(), LEADING_SERVICE(), {
    deadlineMs: 60_000, networkProfile: "v4-unrestricted",
    resolveService: () => new Promise((resolve) => setTimeout(() => resolve(REMOTE_OX), 60)),
  });
  assert.equal(neighbour.isComplete, true);
  assert.deepEqual(rowsOf(neighbour.result), [`o=${EX}o1&x=x1`, `o=${EX}o2&x=x2`]);
});

// ---------------------------------------------------------------------------
// Governors over the awaited exchange
// ---------------------------------------------------------------------------

const TWO_BLOCKS = `SELECT ?x ?y WHERE { SERVICE <${EX}e1> { ?s ?p ?x } SERVICE <${EX}e2> { ?t ?q ?y } }`;

test("maxRemoteRequests governs async SERVICE dispatch", async () => {
  const engine = new QueryEngine();
  const answer = async (request) => srj(request.endpoint.endsWith("e1") ? ["x"] : ["y"], [
    request.endpoint.endsWith("e1") ? { x: "x1" } : { y: "y1" },
  ]);
  const capped = recordingResolver(answer);
  const outcome = await engine.queryGovernedAsync(local(), TWO_BLOCKS, {
    maxRemoteRequests: 1, networkProfile: "v4-unrestricted",
    resolveService: capped.resolveService,
  });
  assert.equal(outcome.isComplete, false);
  assert.equal(outcome.tripped.kind, "budget");
  assert.equal(outcome.tripped.dimension, "remote-requests");
  assert.equal(outcome.tripped.label, "remote-exhausted");
  assert.equal(outcome.tripped.limit, 1n);
  assert.equal(capped.calls.length, 1, "the second request was prevented, not made and discarded");

  const neighbour = recordingResolver(answer);
  const complete = await engine.queryGovernedAsync(local(), TWO_BLOCKS, {
    maxRemoteRequests: 2, networkProfile: "v4-unrestricted",
    resolveService: neighbour.resolveService,
  });
  assert.equal(complete.isComplete, true);
  assert.deepEqual(rowsOf(complete.result), ["x=x1&y=y1"]);
  assert.equal(neighbour.calls.length, 2);
  assert.equal(complete.evidence.consumed["remote-requests"], 2n);
});

test("maxIntermediateCells bounds the decoded remote answer", async () => {
  const engine = new QueryEngine();
  const thousand = srj(
    ["x"],
    Array.from({ length: 1000 }, (_, index) => ({ x: `v${index}` })),
  );
  const query = `SELECT ?x WHERE { SERVICE <${EX}e> { ?s ?p ?x } }`;
  const capped = recordingResolver(async () => thousand);
  const outcome = await engine.queryGovernedAsync(local(), query, {
    maxIntermediateCells: 10, networkProfile: "v4-unrestricted",
    resolveService: capped.resolveService,
  });
  assert.equal(capped.calls[0].ctx.maxIntermediateCells, 10n, "the host is told the ceiling");
  assert.equal(outcome.isComplete, false);
  assert.equal(outcome.tripped.dimension, "intermediate-cells");
  assert.equal(outcome.tripped.limit, 10n);
  assert.ok(outcome.partial.result.rowCount <= 10, `${outcome.partial.result.rowCount} rows kept`);

  const neighbour = recordingResolver(async () => thousand);
  const complete = await engine.queryGovernedAsync(local(), query, {
    maxIntermediateCells: 100_000, networkProfile: "v4-unrestricted",
    resolveService: neighbour.resolveService,
  });
  assert.equal(neighbour.calls[0].ctx.maxIntermediateCells, 100_000n);
  assert.equal(complete.isComplete, true);
  assert.equal(complete.result.rowCount, 1000);
});

test("an unconfigured cell ceiling never reaches the resolver as the metering sentinel", async () => {
  // `queryAsync` and a `queryGovernedAsync` that sets no `maxIntermediateCells` both run
  // the query under the engine's internal METERED governor, which engages the
  // intermediate-cell dimension purely to keep its counter running. That is a bookkeeping
  // value, not a ceiling any caller asked for, and a host that read it as one (sizing a
  // remote `LIMIT` from it, say) would size real infrastructure off a number that means
  // "measure this, bound nothing" — so the resolver must see `undefined`, never a number.
  const query = `SELECT ?x WHERE { SERVICE <${EX}e> { ?s ?p ?x } }`;
  const oneRow = async () => srj(["x"], [{ x: "x1" }]);

  const ungoverned = recordingResolver(oneRow);
  const engine = new QueryEngine();
  const plain = await engine.queryAsync(local(), query, { networkProfile: "v4-unrestricted", resolveService: ungoverned.resolveService });
  assert.equal(plain.kind, "select");
  assert.equal(
    ungoverned.calls[0].ctx.maxIntermediateCells,
    undefined,
    "an ungoverned query set no ceiling, so the resolver must see none — not the metering value",
  );

  const deadlineOnly = recordingResolver(oneRow);
  const timed = await engine.queryGovernedAsync(local(), query, {
    deadlineMs: 60_000, networkProfile: "v4-unrestricted",
    resolveService: deadlineOnly.resolveService,
  });
  assert.equal(timed.isComplete, true);
  assert.equal(
    deadlineOnly.calls[0].ctx.maxIntermediateCells,
    undefined,
    "a deadline-only governed query configured no cell ceiling either",
  );

  // Neighbour, over the same deadline-only shape: a caller who DOES configure a cell
  // ceiling must still have the resolver see it exactly — the fix must not turn every
  // ceiling into `undefined`, only the one nobody configured.
  const withCeiling = recordingResolver(oneRow);
  const bounded = await engine.queryGovernedAsync(local(), query, {
    deadlineMs: 60_000, networkProfile: "v4-unrestricted",
    maxIntermediateCells: 7,
    resolveService: withCeiling.resolveService,
  });
  assert.equal(bounded.isComplete, true);
  assert.equal(withCeiling.calls[0].ctx.maxIntermediateCells, 7n);
});

// ---------------------------------------------------------------------------
// LOAD and UPDATE
// ---------------------------------------------------------------------------

const DOC = `${EX}doc`;

test("LOAD resolves through resolveLoad", async () => {
  const engine = new QueryEngine();
  const answers = {
    text: async () => ({ text: `<${EX}s> <${EX}p> "from text" .`, mediaType: "text/turtle" }),
    bytes: async () => ({ bytes: encoder.encode(`<${EX}s> <${EX}p> "from bytes" .\n`), mediaType: "application/n-triples" }),
    dataset: async () => Dataset.parse(`<${EX}s> <${EX}p> "from a Dataset" .\n`, "nquads"),
    response: async () =>
      new Response(`<${EX}s> <${EX}p> "from a Response" .`, {
        headers: { "content-type": "text/turtle; charset=utf-8" },
      }),
  };
  const expected = {
    text: "from text",
    bytes: "from bytes",
    dataset: "from a Dataset",
    response: "from a Response",
  };
  for (const [shape, answer] of Object.entries(answers)) {
    const target = new Dataset();
    const requests = [];
    const returned = await engine.updateAsync(target, `LOAD <${DOC}> INTO GRAPH <${EX}g>`, {
      networkProfile: "v4-unrestricted", resolveLoad: (request, ctx) => {
        requests.push({ request, signal: ctx.signal });
        return answer();
      },
    }).then(result => result.dataset);
    assert.equal(returned, target);
    assert.equal(requests.length, 1, shape);
    const { accept, ...request } = requests[0].request;
    assert.deepEqual(request, {
      kind: "load",
      iri: DOC,
      userAgent: undefined,
      headers: [],
      timeoutMs: 30_000,
    });
    assert.match(accept, /^text\/turtle, application\/trig, /, "every RDF syntax a LOAD parses");
    assert.ok(requests[0].signal instanceof AbortSignal);
    const loaded = engine.select(target, `SELECT ?o WHERE { GRAPH <${EX}g> { <${EX}s> <${EX}p> ?o } }`);
    assert.deepEqual(rowsOf(loaded), [`o=${expected[shape]}`], shape);
    assert.equal(target.generation, 1n, "the committed LOAD advanced the generation once");
  }
});

test("LOAD without resolveLoad fails unless SILENT", async () => {
  const engine = new QueryEngine();
  const target = Dataset.parse(`<${EX}a> <${EX}p> <${EX}o> .\n`, "nquads");
  const before = canonicalValue(target.canonicalize("unlimited"));
  const error = await rejection(engine.updateAsync(target, `LOAD <${DOC}>`).then(result => result.dataset));
  const syncError = syncThrow(() => engine.update(Dataset.parse(`<${EX}a> <${EX}p> <${EX}o> .\n`, "nquads"), `LOAD <${DOC}>`).dataset);
  assert.equal(error.message, syncError.message);
  assert.match(error.message, /^error native-sparql-load-no-resolver: /);
  assert.equal(canonicalValue(target.canonicalize("unlimited")), before);
  // The neighbour: LOAD SILENT succeeds with nothing fetched.
  assert.equal(await engine.updateAsync(target, `LOAD SILENT <${DOC}>`).then(result => result.dataset), target);
  assert.equal(canonicalValue(target.canonicalize("unlimited")), before);
  // And with a resolveLoad whose document cannot be fetched, the same.
  const resolveLoad = async () => ({ kind: "transport", message: "the example.org host is down" });
  assert.equal(await engine.updateAsync(target, `LOAD SILENT <${DOC}>`, { networkProfile: "v4-unrestricted", resolveLoad }).then(result => result.dataset), target);
  assert.equal(canonicalValue(target.canonicalize("unlimited")), before);
  await rejection(engine.updateAsync(target, `LOAD <${DOC}>`, { networkProfile: "v4-unrestricted", resolveLoad }).then(result => result.dataset));
});

test("LOAD: a host policy denial reads distinctly from a catalog capability denial, and LOAD SILENT loads nothing over either", async () => {
  const engine = new QueryEngine();

  // A bare host denial: no catalog anywhere, the host's own resolveLoad decides on its
  // own. It never invents a catalog-capability cause, and carries its own code.
  const hostDenial = { networkProfile: "v4-unrestricted", resolveLoad: async () => ({ kind: "denied", message: "tenant may not fetch" }) };
  const error = await rejection(engine.updateAsync(new Dataset(), `LOAD <${DOC}>`, hostDenial).then(result => result.dataset));
  assert.match(error.message, /LOAD <http:\/\/example\.org\/doc>: the host denied the request: tenant may not fetch/);
  assert.doesNotMatch(error.message, /withholds the .* capability/);
  assert.equal(error.code, "native-sparql-load-host-denied");
  // LOAD SILENT succeeds over the denial with nothing loaded.
  const silentTarget = new Dataset();
  assert.equal(await engine.updateAsync(silentTarget, `LOAD SILENT <${DOC}>`, hostDenial).then(result => result.dataset), silentTarget);
  assert.equal(silentTarget.size, 0);

  // The neighbour: a real catalog refusal, decided in Rust before the host is asked —
  // the profile for DOC withholds the network capability, so the catalog's own wording is
  // the message, the host is never called, and LOAD SILENT loads nothing over it too.
  const catalog = new ServiceCatalog();
  catalog.addService(DOC, JSON.stringify({ capabilities: ["query"] }));
  const asked = [];
  const resolveLoad = async (request) => {
    asked.push(request.iri);
    return { text: `<${EX}s> <${EX}p> "loaded" .`, mediaType: "text/turtle" };
  };
  const catalogError = await rejection(engine.updateAsync(new Dataset(), `LOAD <${DOC}>`, { resolveLoad, catalog }).then(result => result.dataset));
  assert.match(catalogError.message, /withholds the network capability/);
  assert.equal(catalogError.code, "native-sparql-load-denied");
  const catalogTarget = new Dataset();
  assert.equal(await engine.updateAsync(catalogTarget, `LOAD SILENT <${DOC}>`, { resolveLoad, catalog }).then(result => result.dataset), catalogTarget);
  assert.equal(catalogTarget.size, 0);
  assert.deepEqual(asked, [], "a source the catalog refuses is never fetched");
  // A source the same catalog grants `network` is fetched and loaded.
  catalog.addService(DOC, JSON.stringify({ capabilities: ["network"], headers: [["X-Tenant", "a"]] }));
  const loaded = new Dataset();
  let seen;
  await engine.updateAsync(loaded, `LOAD <${DOC}>`, {
    resolveLoad: async (request, ctx) => {
      seen = request;
      return resolveLoad(request, ctx);
    },
    catalog,
  }).then(result => result.dataset);
  assert.equal(loaded.size, 1);
  assert.deepEqual(seen.headers, [["X-Tenant", "a"]], "the profile's headers are the fetch's");
});

// A redirect is followed by the job, not the host: its location is resolved against the
// IRI that redirected, authorized against the catalog as a fresh source, and fetched with
// that source's own headers; a location the catalog refuses is its denial, never fetched,
// and a loop fails as a transport failure after the job's fixed limit of five hops.
test("LOAD redirect: every hop is resolved and authorized in Rust, with its own profile's headers", async () => {
  const engine = new QueryEngine();
  const catalog = new ServiceCatalog();
  catalog.addService(DOC, JSON.stringify({ capabilities: ["network", "credentials"], credential: { header: "X-Key", value: "source" } }));
  catalog.addService(`${EX}moved/doc`, JSON.stringify({ capabilities: ["network"], headers: [["X-Mirror", "m"]] }));
  const hops = [];
  const resolveLoad = async (request) => {
    hops.push({ iri: request.iri, headers: request.headers });
    if (request.iri === DOC) return { kind: "redirect", location: "moved/doc" };
    return { text: `<${EX}s> <${EX}p> <rel> .`, mediaType: "text/turtle", base: request.iri };
  };
  const target = new Dataset();
  await engine.updateAsync(target, `LOAD <${DOC}>`, { resolveLoad, catalog }).then(result => result.dataset);
  assert.deepEqual(hops, [
    { iri: DOC, headers: [["X-Key", "source"]] },
    { iri: `${EX}moved/doc`, headers: [["X-Mirror", "m"]] },
  ], "the redirected hop sends its own profile's headers, never the source's credential");
  assert.deepEqual(
    rowsOf(engine.select(target, `SELECT ?o WHERE { <${EX}s> <${EX}p> ?o }`)),
    [`o=${EX}moved/rel`],
    "a relative IRI resolves against the final hop",
  );

  // A redirect to a location the catalog does not list: the catalog's denial, not fetched.
  const unlisted = [];
  const toUnlisted = async (request) => {
    unlisted.push(request.iri);
    return { kind: "redirect", location: "https://elsewhere.example.org/doc" };
  };
  const denied = await rejection(engine.updateAsync(new Dataset(), `LOAD <${DOC}>`, { resolveLoad: toUnlisted, catalog }).then(result => result.dataset));
  assert.equal(denied.code, "native-sparql-load-denied");
  assert.deepEqual(unlisted, [DOC], "the unlisted location is never fetched");

  // A loop: five hops are followed, the sixth redirect fails the LOAD.
  const loop = [];
  const looping = async (request) => {
    loop.push(request.iri);
    return { kind: "redirect", location: request.iri };
  };
  const exceeded = await rejection(engine.updateAsync(new Dataset(), `LOAD <${DOC}>`, { resolveLoad: looping, catalog }).then(result => result.dataset));
  assert.equal(exceeded.code, "native-sparql-load-failed");
  assert.match(exceeded.message, /exceeded 5 redirect hops/);
  assert.equal(loop.length, 6, "the source and five followed hops");
});

test("a LOAD parse error is the LOAD's decode failure", async () => {
  const engine = new QueryEngine();
  const resolveLoad = async () => ({ text: "this is not turtle", mediaType: "text/turtle" });
  const target = new Dataset();
  const error = await rejection(engine.updateAsync(target, `LOAD <${DOC}>`, { networkProfile: "v4-unrestricted", resolveLoad }).then(result => result.dataset));
  assert.match(error.message, /native-sparql-load-decode: LOAD <http:\/\/example\.org\/doc>: .*native-codec-parse/);
  assert.equal(error.code, "native-sparql-load-decode");
  assert.equal(target.size, 0);
  // The SILENT neighbour: the same unparseable document is swallowed — a no-op.
  const silentTarget = new Dataset();
  assert.equal(await engine.updateAsync(silentTarget, `LOAD SILENT <${DOC}>`, { networkProfile: "v4-unrestricted", resolveLoad }).then(result => result.dataset), silentTarget);
  assert.equal(silentTarget.size, 0);
  assert.equal(silentTarget.generation, 1n, "the SILENT update committed (an empty change)");
});

test("INSERT WHERE federates through resolveService", async () => {
  const engine = new QueryEngine();
  const target = local();
  const mock = recordingResolver(async () => REMOTE_OX);
  await engine.updateAsync(
    target,
    `INSERT { ?s <${EX}x> ?x } WHERE { ?s <${EX}p> ?o . SERVICE <${EX}sparql> { ?o <${EX}q> ?x } }`,
    { networkProfile: "v4-unrestricted", resolveService: mock.resolveService },
  ).then(result => result.dataset);
  assert.equal(mock.calls.length, 1);
  assert.match(mock.calls[0].request.queryText, /^SELECT/);
  assert.deepEqual(rowsOf(engine.select(target, `SELECT ?s ?x WHERE { ?s <${EX}x> ?x }`)), JOINED);
  // The neighbour: the synchronous update has no source and refuses.
  const syncError = syncThrow(() =>
    engine.update(local(), `INSERT { ?s <${EX}x> ?x } WHERE { ?s <${EX}p> ?o . SERVICE <${EX}sparql> { ?o <${EX}q> ?x } }`).dataset,
  );
  assert.match(syncError.message, /no remote query source configured/);
});

const FEDERATED_INSERT = `INSERT { ?s <${EX}x> ?x } WHERE { ?s <${EX}p> ?o . SERVICE <${EX}sparql> { ?o <${EX}q> ?x } }`;

test("dataset mutation during an async update is refused", async () => {
  const engine = new QueryEngine();
  const target = local();
  const deferred = deferredResolver();
  const pending = engine.updateAsync(target, FEDERATED_INSERT, { networkProfile: "v4-unrestricted", resolveService: deferred.resolveService }).then(result => result.dataset);
  await turnUntil(() => deferred.pending.length === 1, "the update suspending on its SERVICE");
  target.delete(target.quads()[0]);
  assert.equal(target.generation, 1n);
  deferred.pending[0].resolve(REMOTE_OX);
  const error = await rejection(pending);
  assert.equal(
    error.message,
    "dataset mutated while an asynchronous update was in flight (generation 0 → 1); the update was not applied",
  );
  assert.equal(error.code, "native-sparql-update-in-flight");
  assert.equal(target.size, 1, "only the synchronous deletion took effect");

  // The neighbour: a re-add of a quad already present changes nothing, so the generation
  // stays and the update applies.
  const untouched = local();
  const neighbourDeferred = deferredResolver();
  const neighbourPending = engine.updateAsync(untouched, FEDERATED_INSERT, {
    networkProfile: "v4-unrestricted", resolveService: neighbourDeferred.resolveService,
  }).then(result => result.dataset);
  await turnUntil(() => neighbourDeferred.pending.length === 1, "the neighbour suspending");
  untouched.add(untouched.quads()[0]);
  assert.equal(untouched.generation, 0n);
  neighbourDeferred.pending[0].resolve(REMOTE_OX);
  assert.equal(await neighbourPending, untouched);
  assert.equal(untouched.size, 4);
  assert.equal(untouched.generation, 1n);
});

test("commitUpdate refuses a different dataset", async () => {
  const engine = new QueryEngine();
  const target = local();
  const other = local();
  const run = async () => {
    const options = AsyncJobOptions.fromJs(AsyncOperationKind.Update, {}, undefined, false, undefined);
    const job = engine.beginAsync(target, AsyncOperationKind.Update, `INSERT DATA { <${EX}n> <${EX}p> <${EX}o> }`, options);
    options.free();
    assert.equal(await runJob(job, {}), RunStatus.Outcome);
    return job;
  };
  const job = await run();
  try {
    const error = syncThrow(() => job.commitUpdate(other));
    assert.match(error.message, /commit targets a different dataset/);
    assert.equal(other.size, 2);
    assert.equal(other.generation, 0n);
    // The neighbour: the dataset the job was begun on accepts the commit.
    job.commitUpdate(target);
    assert.equal(target.size, 3);
    assert.equal(target.generation, 1n);
  } finally {
    job.finish();
    job.free();
  }
  assert.notEqual(target.id, other.id);
});

test("queries see a snapshot; mutation during a query is allowed", async () => {
  const engine = new QueryEngine();
  const data = local();
  const deferred = deferredResolver();
  const pending = engine.queryAsync(data, joinQuery(), { networkProfile: "v4-unrestricted", resolveService: deferred.resolveService });
  await turnUntil(() => deferred.pending.length === 1, "the query suspending on its SERVICE");
  // A third row whose object the remote side also knows — visible only to a later query.
  data.add(Dataset.parse(`<${EX}c> <${EX}p> <${EX}o1> .\n`, "nquads").quads()[0]);
  assert.equal(data.size, 3);
  assert.equal(data.generation, 1n);
  deferred.pending[0].resolve(REMOTE_OX);
  assert.deepEqual(rowsOf(await pending), JOINED, "the in-flight query answered over its snapshot");
  // The neighbour: a query begun after the mutation sees the new row.
  const after = await engine.queryAsync(data, joinQuery(), { networkProfile: "v4-unrestricted", resolveService: async () => REMOTE_OX });
  assert.deepEqual(rowsOf(after), [...JOINED, `s=${EX}c&x=x1`].sort());
});

test("refusal pair: an update begun while another update of the dataset is in flight is refused; a sequential one applies", async () => {
  const engine = new QueryEngine();
  const insertAs = (predicate) =>
    `INSERT { ?s <${EX}${predicate}> ?x } WHERE { ?s <${EX}p> ?o . SERVICE <${EX}sparql> { ?o <${EX}q> ?x } }`;

  // One dataset: the second update, begun while the first is in flight, is refused with
  // its own code and never asks the host anything; the first still applies.
  const shared = local();
  const first = deferredResolver();
  const second = deferredResolver();
  const firstPending = engine.updateAsync(shared, insertAs("first"), { networkProfile: "v4-unrestricted", resolveService: first.resolveService }).then(result => result.dataset);
  await turnUntil(() => first.pending.length === 1, "the first update suspending");
  const refused = await rejection(
    engine.updateGovernedAsync(shared, insertAs("second"), { networkProfile: "v4-unrestricted", resolveService: second.resolveService }),
  );
  assert.equal(refused.code, "native-sparql-update-in-flight");
  assert.match(refused.message, /already in flight/);
  assert.equal(second.pending.length, 0, "the refused update asked nothing");
  // A query of the same dataset meanwhile claims nothing and answers.
  assert.deepEqual(rowsOf(await engine.queryAsync(shared, joinQuery(), { networkProfile: "v4-unrestricted", resolveService: async () => REMOTE_OX })), JOINED);
  first.pending[0].resolve(REMOTE_OX);
  await firstPending;
  assert.equal(shared.generation, 1n, "only the first applied");
  assert.equal(shared.size, 4);

  // The neighbour: the same update, begun once the first has finished, applies.
  const sequential = engine.updateAsync(shared, insertAs("second"), { networkProfile: "v4-unrestricted", resolveService: second.resolveService }).then(result => result.dataset);
  await turnUntil(() => second.pending.length === 1, "the sequential update suspending");
  second.pending[0].resolve(REMOTE_OX);
  assert.equal(await sequential, shared);
  assert.equal(shared.generation, 2n, "both applied, one generation each");
  assert.equal(shared.size, 6);

  // The neighbour: two datasets — both updates are in flight at once.
  const left = local();
  const right = local();
  const onLeft = deferredResolver();
  const onRight = deferredResolver();
  const pair = [
    engine.updateAsync(left, insertAs("first"), { networkProfile: "v4-unrestricted", resolveService: onLeft.resolveService }).then(result => result.dataset),
    engine.updateAsync(right, insertAs("second"), { networkProfile: "v4-unrestricted", resolveService: onRight.resolveService }).then(result => result.dataset),
  ];
  await turnUntil(
    () => onLeft.pending.length === 1 && onRight.pending.length === 1,
    "both updates suspending together",
  );
  onRight.pending[0].resolve(REMOTE_OX);
  onLeft.pending[0].resolve(REMOTE_OX);
  await Promise.all(pair);
  assert.equal(left.generation, 1n);
  assert.equal(right.generation, 1n);
});

// ---------------------------------------------------------------------------
// Hosts without JSPI (child processes)
// ---------------------------------------------------------------------------

/** Run a fixture script in a child `node` with `--import <preload>`; its one JSON line. */
function runChild(preload, script, env = {}) {
  const child = spawnSync(
    process.execPath,
    ["--import", fileURLToPath(new URL(`./fixtures/${preload}`, import.meta.url)), fileURLToPath(new URL(`./fixtures/${script}`, import.meta.url))],
    { encoding: "utf8", timeout: 120_000, env: { ...process.env, ...env } },
  );
  assert.equal(child.status, 0, `the child exited ${child.status}: ${child.stderr}`);
  return JSON.parse(child.stdout.trim());
}

test("hasAsyncQueries reports JSPI", () => {
  assert.equal(typeof WebAssembly.Suspending, "function");
  assert.equal(typeof WebAssembly.promising, "function");
  assert.equal(hasAsyncQueries(), true);
});

test("async methods hard-fail without JSPI", async () => {
  const report = runChild("no-jspi-preload.mjs", "no-jspi-child.mjs");
  assert.equal(report.suspendingPresent, "undefined");
  assert.equal(report.promisingPresent, "undefined");
  assert.equal(report.hasAsyncQueries, false);
  assert.equal(report.noJspiMessage, NO_JSPI_MESSAGE);
  assert.equal(report.syncRows, 1, "the synchronous API is unaffected");
  for (const call of ["queryAsync", "updateAsync", "datasetQueryAsync", "beforeWasm"]) {
    assert.deepEqual(report[call], { settled: "rejected", name: "Error", message: NO_JSPI_MESSAGE }, call);
  }
  assert.equal(report.sizeAfter, 1);
  // The neighbour for "before touching wasm": here, with JSPI, the same bogus dataset
  // reaches wasm and is refused for what it is.
  const reached = await rejection(new QueryEngine().queryAsync({ notADataset: true }, "SELECT * WHERE { ?s ?p ?o }"));
  assert.notEqual(reached.message, NO_JSPI_MESSAGE);
});

// ---------------------------------------------------------------------------
// The governor corpus's federated vectors, through the asynchronous lane
// ---------------------------------------------------------------------------

const CORPUS = new URL("../../../../vectors/sparql-governors/", import.meta.url);
const corpusText = (path) => readFileSync(new URL(path, CORPUS), "utf8");

/** The rows of a `.tsv` sidecar, comments and blank lines dropped. */
function tsvRows(path) {
  return corpusText(path)
    .split("\n")
    .filter((line) => line.trim() !== "" && !line.startsWith("#"))
    .map((line) => line.split("\t"));
}

function escapeLexical(lexical) {
  return lexical.replace(/[\\"\n\r\t]/g, (character) => ({ "\\": "\\\\", '"': '\\"', "\n": "\\n", "\r": "\\r", "\t": "\\t" })[character]);
}

/** The corpus's term rendering (`render_term`), for the terms a federated case can bind. */
function renderTerm(term) {
  switch (term.termType) {
    case "NamedNode":
      return `<${term.value}>`;
    case "Literal": {
      const body = `"${escapeLexical(term.value)}"`;
      if (term.language !== "") return term.direction === "" ? `${body}@${term.language}` : `${body}@${term.language}--${term.direction}`;
      return `${body}^^<${term.datatype.value}>`;
    }
    case "Quad":
      return `<<( ${renderTerm(term.subject)} ${renderTerm(term.predicate)} ${renderTerm(term.object)} )>>`;
    default:
      throw new Error(`the federated vectors bind no ${term.termType}`);
  }
}

/** The corpus's `render_answer`, over a governed outcome from the package root. */
function renderAnswer(outcome) {
  const result = outcome.isComplete ? outcome.result : outcome.partial.result;
  let out = "";
  if (outcome.isComplete) {
    out += "outcome\tcomplete\n";
  } else {
    out += "outcome\tbudget-exhausted\n";
    const tripped = outcome.tripped;
    out +=
      tripped.kind === "stopped"
        ? `tripped\tstopped\t${tripped.cause === "deadline-exceeded" ? "deadline" : tripped.cause}\n`
        : `tripped\t${tripped.kind}\t${tripped.dimension}\t${tripped.label}\tlimit=${tripped.limit}\t${tripped.kind === "refused" ? `estimate=${tripped.estimate}` : `consumed=${tripped.consumed}`}\n`;
    out += `certificate\t${outcome.partial.certainty}\tpositional-prefix=${outcome.partial.isPositionalPrefix}\n`;
  }
  assert.equal(result.kind, "select", "the federated vectors are SELECT queries");
  out += `variables${result.variables.map((name) => `\t${name}`).join("")}\n`;
  for (const row of result.rows.toArray()) {
    out += `row${result.variables.map((name) => `\t${row[name] === undefined ? "UNBOUND" : renderTerm(row[name])}`).join("")}\n`;
  }
  return out;
}

test("governor vectors: service transport cases certify identically on the async lane", async () => {
  const engine = new QueryEngine();
  const transports = new Map(tsvRows("transport.tsv").map(([name, stopHandling, onFirstPost, posts]) => [name, { stopHandling, onFirstPost, posts: Number(posts) }]));
  const cases = tsvRows("manifest.tsv").filter(([name]) => name.startsWith("service-"));
  assert.equal(cases.length, 3, "the corpus's three service transport cases");
  const mismatches = [];
  for (const [name, dataPath, queryPath, source, governors] of cases) {
    assert.equal(source, "http", name);
    const transport = transports.get(name);
    assert.ok(transport !== undefined, `${name} has a transport row`);
    const data = Dataset.parse(corpusText(dataPath), "turtle");
    const sparql = corpusText(queryPath);
    // Endpoint responses are found from the query fixture's stem, keyed by the
    // endpoint IRI's last path segment — exactly as the corpus harness finds them.
    const stem = queryPath.replace(/^cases\//, "").replace(/\.rq$/, "");
    const responses = new Map(["a", "b"].map((key) => [key, readFileSync(new URL(`cases/${stem}.${key}.srj`, CORPUS))]));

    const options = { networkProfile: "v4-unrestricted" };
    const ceilings = new Map();
    for (const setting of governors.split(",")) {
      const [key, value] = setting.split("=");
      if (key === "remote-requests") {
        options.maxRemoteRequests = Number(value);
        ceilings.set("remote-requests", BigInt(value));
      } else if (key === "stop") {
        assert.equal(value, "cancellation", `${name}: a live cancellation signal`);
      } else {
        assert.fail(`${name}: unmapped governor ${setting}`);
      }
    }
    const controller = new AbortController();
    if (governors.includes("stop=cancellation")) options.signal = controller.signal;

    let posts = 0;
    options.resolveService = (request, ctx) => {
      posts += 1;
      // `cancel`: the exchange cancels the caller's signal, standing in for a host that
      // cancels while the evaluator waits on it.
      if (posts === 1 && transport.onFirstPost === "cancel") controller.abort();
      // `honours`: the transport reads the caller's signal and abandons the exchange —
      // it answers nothing until its own exchange signal is aborted; `ignores`: it never
      // looks and answers regardless.
      if (transport.stopHandling === "honours" && controller.signal.aborted) {
        return new Promise((resolve) => {
          ctx.signal.addEventListener("abort", () => resolve({ kind: "transport", message: "abandoned" }));
        });
      }
      const key = request.endpoint.slice(request.endpoint.lastIndexOf("/") + 1);
      return responses.get(key);
    };

    const outcome = await engine.queryGovernedAsync(data, sparql, options);
    const answer = renderAnswer(outcome);
    // The asynchronous lane cannot be deaf to a stop: the scheduler races every awaited
    // effect against the job's own signal and abandons the exchange before a byte of it
    // is delivered, whatever the host does. So a case whose transport ignores a stop is
    // answered here as its honouring counterpart is, and it is held to that counterpart's
    // pinned answer — which the corpus itself says differs from the deaf one only in the
    // positional-prefix claim the discarded exchange withdrew.
    let expectedName = name;
    if (transport.stopHandling === "ignores" && governors.includes("stop=")) {
      expectedName = name.replace("-deaf-transport-", "-honouring-transport-");
      assert.notEqual(expectedName, name, `${name} names its honouring counterpart`);
      const deafLines = corpusText(`expected/${name}.answer`).split("\n");
      const honouringLines = corpusText(`expected/${expectedName}.answer`).split("\n");
      const differing = deafLines.filter((line, index) => line !== honouringLines[index]);
      assert.deepEqual(
        differing,
        ["certificate\tcertain\tpositional-prefix=false"],
        `${name} and ${expectedName} differ only in the withdrawn positional-prefix claim`,
      );
    }
    const expected = corpusText(`expected/${expectedName}.answer`);
    if (answer !== expected) mismatches.push(`${name}.answer\n--- expected\n${expected}--- observed\n${answer}`);
    if (posts !== transport.posts) mismatches.push(`${name}: ${posts} exchanges, the corpus pins ${transport.posts}`);

    // The spend record: a dimension the case engages is pinned exactly; the package
    // meters every other dimension too (the corpus's harness leaves them unmetered and
    // records 0), so those are held to the case's full metered cost instead.
    const spend = new Map(tsvRows(`expected/${name}.spend`).map(([dimension, value]) => [dimension, BigInt(value)]));
    const metered = new Map(tsvRows(`expected/${name}.metered`).map(([dimension, value]) => [dimension, BigInt(value)]));
    for (const [dimension, pinned] of spend) {
      const consumed = outcome.evidence.consumed[dimension];
      if (ceilings.has(dimension)) {
        if (consumed !== pinned) mismatches.push(`${name}: ${dimension} spent ${consumed}, the corpus pins ${pinned}`);
      } else if (consumed > metered.get(dimension)) {
        mismatches.push(`${name}: ${dimension} spent ${consumed}, above the metered cost ${metered.get(dimension)}`);
      }
    }
    assert.equal(outcome.evidence.async.serviceEffects, transport.posts, `${name}: effects issued`);
  }
  assert.deepEqual(mismatches, []);
});

// ---------------------------------------------------------------------------
// Refusal pairs: each invalid input beside a valid neighbour whose result differs
// ---------------------------------------------------------------------------

test("refusal pair: yieldEveryPolls -1 is refused, 0 yields at every poll", async () => {
  const engine = new QueryEngine();
  const query = `SELECT ?s ?o WHERE { ?s <${EX}p> ?o }`;
  const refused = await rejection(engine.queryGovernedAsync(local(), query, { yieldEveryPolls: -1 }));
  assert.match(refused.message, /yieldEveryPolls must be an integer from 0 to 4294967295 inclusive, got -1/);
  const every = await engine.queryGovernedAsync(local(), query, { yieldEveryPolls: 0 });
  assert.equal(every.isComplete, true);
  assert.equal(every.result.rowCount, 2);
  assert.equal(every.evidence.async.yields, every.evidence.async.polls, "0 yields at every poll");
  assert.ok(every.evidence.async.yields > 0);
});

// Every job's stack region is exactly as large as the module's own shadow stack. The
// shipped module is linked stack-first — the shadow stack occupies `[0, idle pointer)`
// — so the size the module reports is the idle stack pointer's value; and a job's
// deepest poll lies inside that region.
test("a job's stack region is the size of the module's own shadow stack", async () => {
  const exports = await init();
  const idle = exports.purrdf_stack_pointer.value >>> 0;
  const regionBytes = asyncStackRegionBytes();
  assert.equal(regionBytes, idle, "the region is the shadow stack [0, idle pointer)");
  assert.equal(regionBytes % 16, 0, "the region keeps the stack pointer's 16-byte alignment");
  const engine = new QueryEngine();
  const answered = await engine.queryGovernedAsync(local(), `SELECT ?s ?o WHERE { ?s <${EX}p> ?o }`);
  assert.equal(answered.result.rowCount, 2);
  assert.ok(answered.evidence.async.stackHighWaterBytes > 0);
  assert.ok(answered.evidence.async.stackHighWaterBytes < regionBytes);
  assert.equal(exports.purrdf_stack_pointer.value >>> 0, idle, "the job left the pointer idle");
});

test("refusal pair: a failure kind \"nope\" is a host fault the request reports, \"denied\" is a denial; SILENT answers both with the join identity", async () => {
  const engine = new QueryEngine();
  // A failure kind the protocol does not define is the handler's fault: the invocation
  // failed, and SILENT answers it with the join identity, recorded as a fault.
  const noping = { networkProfile: "v4-unrestricted", resolveService: async () => ({ kind: "nope", message: "?" }) };
  assert.deepEqual(rowsOf(await engine.queryAsync(local(), joinQuery(true), noping)), IDENTITY);
  const silenced = await engine.queryGovernedAsync(local(), joinQuery(true), noping);
  assert.deepEqual(rowsOf(silenced.result), IDENTITY);
  assert.deepEqual(
    silenced.evidence.silenced.map(({ target, endpoint, kind }) => ({ target, endpoint, kind })),
    [{ target: "service", endpoint: `${EX}sparql`, kind: "fault" }],
  );
  // Without SILENT the request fails under the host-fault code, and the handler's own
  // words never reach the error.
  const nope = await rejection(engine.queryAsync(local(), joinQuery(false), noping));
  assert.equal(nope.code, "native-sparql-host-fault");
  assert.match(nope.message, /unknown failure kind "nope"/, "the fault names the kind the host invented");

  const denying = { networkProfile: "v4-unrestricted", resolveService: async () => ({ kind: "denied", message: "policy" }) };
  const denied = await rejection(engine.queryAsync(local(), joinQuery(false), denying));
  assert.match(denied.message, /SERVICE <.*>: the host denied the request: policy/);
  assert.doesNotMatch(denied.message, /withholds the .* capability/);
  assert.equal(denied.code, "native-sparql-service-host-denied");
  // A denial is an answer: SILENT answers it with the join identity.
  assert.deepEqual(rowsOf(await engine.queryAsync(local(), joinQuery(true), denying)), IDENTITY);
});

test("refusal pair: mediaType text/x-unknown fails the LOAD, text/turtle loads", async () => {
  const engine = new QueryEngine();
  const text = `<${EX}s> <${EX}p> "loaded" .`;
  const unknownTarget = new Dataset();
  const refused = await rejection(
    engine.updateAsync(unknownTarget, `LOAD <${DOC}>`, { networkProfile: "v4-unrestricted", resolveLoad: async () => ({ text, mediaType: "text/x-unknown" }) }).then(result => result.dataset),
  );
  assert.match(refused.message, /native-sparql-load-decode: LOAD <http:\/\/example\.org\/doc>: unsupported RDF format "text\/x-unknown"/);
  assert.equal(refused.code, "native-sparql-load-decode");
  assert.equal(unknownTarget.size, 0);
  const turtleTarget = new Dataset();
  await engine.updateAsync(turtleTarget, `LOAD <${DOC}>`, { networkProfile: "v4-unrestricted", resolveLoad: async () => ({ text, mediaType: "text/turtle" }) }).then(result => result.dataset);
  assert.equal(turtleTarget.size, 1);
});

test("refusal pair: the cancel option is refused, signal is accepted", async () => {
  const engine = new QueryEngine();
  const query = `SELECT ?s ?o WHERE { ?s <${EX}p> ?o }`;
  const refused = await rejection(engine.queryAsync(local(), query, { cancel: {} }));
  assert.ok(refused instanceof TypeError);
  assert.match(refused.message, /pass an AbortSignal as signal instead/);
  const answered = await engine.queryAsync(local(), query, { signal: new AbortController().signal });
  assert.equal(answered.rowCount, 2);
  // An already-aborted signal is honoured before the job begins.
  const already = AbortSignal.abort();
  assert.equal(await rejection(engine.queryAsync(local(), query, { signal: already })), already.reason);
});

// ---------------------------------------------------------------------------
// Options are validated in Rust against the operation's own table
// ---------------------------------------------------------------------------

test("refusal pair: a localServices value that is not a Dataset is refused; a Dataset serves, and stays the caller's", async () => {
  const engine = new QueryEngine();
  const refused = await rejection(
    engine.queryAsync(local(), joinQuery(), { localServices: { [`${EX}sparql`]: { size: 1 } } }),
  );
  assert.ok(refused instanceof TypeError);
  assert.equal(refused.code, "purrdf-wasm-options");
  assert.match(refused.message, /must map every endpoint to a Dataset/);
  const remote = Dataset.parse(`<${EX}o1> <${EX}q> "x1" .\n<${EX}o2> <${EX}q> "x2" .\n`, "nquads");
  const answered = await engine.queryAsync(local(), joinQuery(), { localServices: { [`${EX}sparql`]: remote } });
  assert.deepEqual(rowsOf(answered), JOINED);
  // The job served a snapshot: the caller's dataset is untouched and still usable.
  assert.equal(remote.size, 2);
  assert.equal(remote.generation, 0n);
});

test("refusal pair: a catalog that is not a ServiceCatalog is refused; a ServiceCatalog governs, and stays usable", async () => {
  const engine = new QueryEngine();
  const resolveService = async () => REMOTE_OX;
  const refused = await rejection(
    engine.queryAsync(local(), joinQuery(), { resolveService, catalog: { addService() {} } }),
  );
  assert.ok(refused instanceof TypeError);
  assert.match(refused.message, /catalog must be a ServiceCatalog/);
  const catalog = new ServiceCatalog();
  catalog.addService(`${EX}sparql`, JSON.stringify({ capabilities: ["query", "network"] }));
  for (let round = 0; round < 2; round += 1) {
    assert.deepEqual(rowsOf(await engine.queryAsync(local(), joinQuery(), { resolveService, catalog })), JOINED);
  }
  // The job took a copy: a change to the caller's catalog governs only later jobs.
  const copy = catalog.copy();
  catalog.addService(`${EX}sparql`, JSON.stringify({ capabilities: ["query"] }));
  const denied = await rejection(engine.queryAsync(local(), joinQuery(), { resolveService, catalog }));
  assert.equal(denied.code, "native-sparql-service-denied");
  assert.deepEqual(rowsOf(await engine.queryAsync(local(), joinQuery(), { resolveService, catalog: copy })), JOINED);
});

test("refusal pair: a profile timeout no JavaScript timer can honour is refused; the longest one is accepted", () => {
  const catalog = new ServiceCatalog();
  const error = syncThrow(() =>
    catalog.addService(`${EX}sparql`, JSON.stringify({ capabilities: ["query"], timeoutMs: 2 ** 31 })),
  );
  assert.equal(error.code, "purrdf-wasm-options");
  assert.match(error.message, /timeoutMs must be an integer from 1 to 2147483647/);
  catalog.addService(`${EX}sparql`, JSON.stringify({ capabilities: ["query"], timeoutMs: 2 ** 31 - 1 }));
});

// A job answers a request it repeats from its memo only when the first answer was rows:
// a failure is asked again, so a transient failure is never replayed.
test("a job's memo keeps rows only: a repeated request whose first answer failed asks again", async () => {
  const engine = new QueryEngine();
  const twice = `SELECT ?o ?x WHERE { { SERVICE SILENT <${EX}sparql> { ?o <${EX}q> ?x } } UNION { SERVICE SILENT <${EX}sparql> { ?o <${EX}q> ?x } } }`;
  let asked = 0;
  const flaky = async () => {
    asked += 1;
    return asked === 1 ? { kind: "transport", message: "the example.org endpoint blinked" } : REMOTE_OX;
  };
  const answered = await engine.queryGovernedAsync(local(), twice, { networkProfile: "v4-unrestricted", resolveService: flaky });
  assert.equal(asked, 2, "the failed request was asked again");
  // The failed branch is the join identity (one empty row), the second branch the rows.
  assert.equal(answered.result.rowCount, 3, "the second branch answered with the second answer's rows");
  assert.equal(answered.evidence.silenced.length, 1, "the first branch's failure was silenced");
  // The neighbour: rows are reused, so the same shape with a steady endpoint asks once.
  let steady = 0;
  const outcome = await engine.queryGovernedAsync(local(), twice, {
    networkProfile: "v4-unrestricted", resolveService: async () => {
      steady += 1;
      return REMOTE_OX;
    },
  });
  assert.equal(steady, 1);
  assert.equal(outcome.result.rowCount, 4);
});
