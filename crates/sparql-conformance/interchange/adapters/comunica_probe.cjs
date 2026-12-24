// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: inspect the actual RDF/JS parser, writer and query engine.
"use strict";
const { readFileSync, writeFileSync, readdirSync, mkdirSync } = require("node:fs");
const { Readable } = require("node:stream");
const { extname } = require("node:path");
const { buffer } = require("node:stream/consumers");
const { ActorRdfParseN3 } = require("@comunica/actor-rdf-parse-n3");
const { ActorRdfSerializeN3 } = require("@comunica/actor-rdf-serialize-n3");
const { ActionContext, Bus } = require("@comunica/core");
const { KeysInitQuery } = require("@comunica/context-entries");
const { QueryEngine } = require("@comunica/query-sparql");
const { DataFactory, Store } = require("n3");
const args = name => ({ name, bus:new Bus({ name }) });
const parse = new ActorRdfParseN3(args("parse"));
const serialize = new ActorRdfSerializeN3(args("serialize"));
const context = new ActionContext().set(KeysInitQuery.dataFactory, DataFactory);
const engine = new QueryEngine();
async function probe() {
  const out = process.argv[2];
  mkdirSync(out);
  const formats = { ".nq": "application/n-quads", ".nt": "application/n-triples", ".ttl":"text/turtle", ".trig":"application/trig" };
  const files = readdirSync("inputs").sort();
  for (const name of files) {
    const type = formats[extname(name)];
    if (!type) continue;
    const data = Readable.from([readFileSync("inputs/" + name)]);
    const quads = [];
    const result = await parse.runHandle({data, context}, type, context);
    for await (const q of result.data) quads.push(q);
    const store = new Store(quads);
    const response = await serialize.runHandle({quadStream:Readable.from(quads), context},type);
    const bytes = await buffer(response.data);
    console.log(name, store.size, store.getGraphs(null,null,null).map(x=>x.value).sort(), bytes.length);
    writeFileSync(out + "/" + name, bytes);
    if (!/^(scope|simple)/.test(name)) continue;
    for (const q of files.filter(x=>x.endsWith(".rq"))) {
      const ans = await engine.query(readFileSync("inputs/"+q,"utf8"), {sources:[store]});
      const media = q === "shared.rq" ? "application/n-triples" : "application/sparql-results+json";
      const stream = await engine.resultToString(ans, media);
      const res = await buffer(stream.data);
      writeFileSync(out + "/" + name + "." + q.slice(0, -3), res);
      console.log(q, res.toString().slice(0,132));
    }
  }
}
probe().catch(e=>{console.error(e);process.exitCode=1});
