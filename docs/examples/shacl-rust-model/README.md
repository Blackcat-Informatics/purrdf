<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Rust resource models from SHACL

The build script reads the caller's [shapes](shapes.ttl) and compiles the
generated Rust into the consumer. A missing integer choice refuses at the
original named property shape and path. Adding an explicit choice succeeds.
Unsigned storage refuses the negative integer datatype, and signed storage
reads and writes it.
Changing the order of the choices does not change emitted bytes, and
colliding local names still address separate classes and predicates.

```sh
cargo run --manifest-path docs/examples/shacl-rust-model/Cargo.toml
```

The executable uses the generated Book and Person to read, follow a reference
and write a named RDF graph. It independently emits SHACL from a handwritten
Rust mapping and explicit graph constraints. Both authoring routes accept the
selected graph and preserve the source shape, path and focus of a cross-field
ordering violation in its neighbor. Both also refuse a set above its declared
count. The original shapes additionally validate an inverse path that is not
a writable resource field. A prohibited predicate and the resource-owned
type assertion likewise stay out of the writable fields. A conditional
count or datatype does not restrict the native field, but still applies
when the original graph constraint is active.

Use the same resource mapping for `LayoutBinding::new` and
`emit_resource_shapes`. The example reads the selected book's rank and
limit into two signed 16-bit fields. Both 9 and 10 fit in the rank field.
After projecting each edit back to a canonical term, the emitted shape
accepts 9 and rejects 10 because rank must be less than the limit of 10.
The layout checks storage width and exact term fidelity. The shape checks
the declared RDF datatype, cardinality and cross-field relation.

Two books reference one author. The generated book and an application
record derived with the resource attribute share one mapping. The example
decodes the generated JSON into the application record and changes one
rank through a resource edit. It compares all physical records after the
edit, including the original reification, annotation and neighboring graph.

Native resource reads require the mapped class to be asserted on the subject
in the selected graph and read its ordinary assertions. SHACL validation
keeps its own target and class semantics, including subclass reasoning.
Success in either check does not imply success in the other.

For archive qualification, place the example outside the PurRDF workspace.
Replace both local `purrdf` manifest paths with the same extracted application
package and resolve its transitive PurRDF dependencies from the same source
package set. Build and run with a locked resolution. Build-time generation
and run-time RDF resources must use that same package revision.
