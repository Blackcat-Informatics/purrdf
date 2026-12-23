// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
// Why not Rust: the independent RDFC implementation exposes a JavaScript API.

"use strict";

const { readFileSync } = require("node:fs");
const { resolve } = require("node:path");

async function canonicalize() {
  const root = resolve(process.argv[2], "node_modules/rdf-canonize");
  const { version } = require(resolve(root, "package.json"));
  const { canonize } = require(root);
  const { input, hash } = JSON.parse(readFileSync(0, "utf8"));
  const maxDeepIterations = 100000;
  try {
    const output = await canonize(input, {
      algorithm: "RDFC-1.0",
      inputFormat: "application/n-quads",
      messageDigestAlgorithm: hash,
      maxDeepIterations,
    });
    return { version, kind: "canonicalized", output };
  } catch (error) {
    // This peer provides only a message for the iteration limit.
    if (error.message !== "Maximum deep iterations exceeded (" + maxDeepIterations + ").") {
      throw error;
    }
    return { version, kind: "budget" };
  }
}

canonicalize().then(result => process.stdout.write(JSON.stringify(result)));
