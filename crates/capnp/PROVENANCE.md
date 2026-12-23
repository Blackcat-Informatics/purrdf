<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Sources

- [Cap’n Proto encoding](https://capnproto.org/encoding.html) governs pointer
  bounds, stream framing and the distinction between unpacked, packed and
  canonical messages.
- [Cap’n Proto schema evolution](https://capnproto.org/language.html#evolving-your-protocol)
  governs schema IDs, ordinals and additive compatibility.
- The [Rust framing API](https://docs.rs/capnp/0.28.6/capnp/serialize_packed/index.html)
  defines the packed reader and caller-owned unpacking workspace.
  The [native pack API](https://docs.rs/purrdf-core/latest/purrdf_core/ir/pack/)
  owns the snapshot payload and its RDF identity.
- The generated Rust comes from the shipped schemas, the
  [capnpc compiler plugin](https://crates.io/crates/capnpc) and the Cap’n
  Proto CLI.
- The fixtures use public example IRIs. Each independently produced binary
  fixture matches its sibling text file. Commands and the tool version are
  recorded in the [transport guide](README.md).
- The [native backend contract](https://github.com/Blackcat-Informatics/purrdf/blob/main/docs/design/purrdf-backend-contract.md)
  governs RDF identity, graph layers and view completeness.
- The [public SparqlData schema](https://github.com/Blackcat-Informatics/sparrow/blob/1f10dc1a2df6cbed747448e9d6619783d815662e/crates/sparrow-client/schema/sparrow.capnp)
  supplies the declaration slice in
  [the reference fixture](schema/fixtures/sparrow-results.capnp). It keeps
  the original file ID and field ordinals. It is only a comparison format.
