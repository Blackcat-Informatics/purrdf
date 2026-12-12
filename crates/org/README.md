<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# purrdf-org

Keep an Org notebook as a self-contained, verifiable RDF 1.2 graph.
Read the [profile](SPEC.md) for the syntax boundary and the
[optimization guide](OPTIMIZATIONS.md) for resource limits.

```rust
use purrdf_org::{Limits, Profile, analyze, decode_document, project};
let limits = Limits { bytes: 4096, nodes: 512, depth: 32 };
let profile = Profile::new("https://example.org/terms#", &["TODO", "DONE"], limits)?;
let source = b"* TODO Check the agenda\r\n";
let doc = analyze("https://example.org/notes", source, &profile)?;
let graph = project(&doc, &profile)?;
assert_eq!(decode_document(&graph, doc.id(), &profile)?.as_bytes(), source);
# Ok::<(), purrdf_org::OrgError>(())
```

Run `cargo test -p purrdf-org --locked` and
`cargo clippy -p purrdf-org --all-targets --locked -- -D warnings`
from the workspace root.

## License

Choose any one of these licenses.

- [MIT license](licenses/LICENSE-MIT)
- [Apache License, Version 2.0](licenses/LICENSE-APACHE)
- [Mulan Permissive Software License, Version 2 (MulanPSL-2.0)](licenses/LICENSE-MULAN)
