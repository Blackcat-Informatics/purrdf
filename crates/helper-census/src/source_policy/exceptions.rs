// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A scanner without its own cursor, a property mandated by a grammar,
//! or a mutable receiver holding intermediate state. Every entry must match.

pub(super) const SCANNERS: &[(&str, &str)] = &[
    (
        "crates/geo-kernel/src/geojson.rs",
        "decides GeoJSON lexical boundaries through purrdf_lex::json::Reader; its original cursor is delegated rather than implemented in this file",
    ),
    (
        "crates/geo-kernel/src/json.rs",
        "the GeoJSON document boundary delegates to purrdf_lex::json::read_with; the shared reader owns RFC 8259's exact whitespace cursor. A trim here would widen that document language without creating a local cursor",
    ),
    (
        "crates/shapes/src/text_ingest.rs",
        "scans raw document text for Turtle/SPARQL prefix directives and decides the directive-head boundary itself, with no cursor struct at all. A Unicode-whitespace boundary here scanned a phantom `@prefix` out of a string literal and flipped a `purrdf validate` verdict from a hard error to a reported Violation",
    ),
    (
        "crates/rdf-core/src/csv/read.rs",
        "IS the CSV/TSV reader -- it decides where rows and cells end and which whitespace a CSVW trim removes -- but keeps its position in a local `at` and exposes no `fn peek`, so the structure test misses it. Its trim is `terminals::is_unicode_white_space`, the enumerated Unicode White_Space table; a `str::trim` here would reach the same set through a property call no table pins",
    ),
    (
        "crates/rdf/src/projections/csvw/config.rs",
        "listed so the reasoned NON-fix below cannot be quietly reversed: two separate audits reached the same conclusion here independently, and a third would too unless it is written down",
    ),
    (
        "crates/retrieval/src/render.rs",
        "reads a caller's canonical term lexical back through a `Cursor` whose position is `position` but which exposes no `fn peek`; it decides where a term, a blank-node label and a `<<( )>>` triple term end, and its separator test once admitted FORM FEED through `is_ascii_whitespace`",
    ),
    (
        "crates/rdf-core/src/cdt_blank.rs",
        "walks composite-literal and IRIREF text with a local index to find escapes, IRIREF ends and blank labels, with no cursor struct at all",
    ),
    (
        "crates/json/src/parse.rs",
        "IS the ordered JSON reader, its position in `self.at`, so the cursor pattern misses it; its whitespace and string scans decide RFC 8259 token boundaries",
    ),
    (
        "crates/rdf/src/native_codecs/trix.rs",
        "trims TriX element text by XML `S`, which decides the IRI or literal a `<uri>`/`<plainLiteral>` names; it walks a DOM, so it holds no cursor",
    ),
    (
        "crates/entail/src/rif_xml.rs",
        "reads RIF-XML text content and trims it by XML `S`, over a DOM rather than a cursor",
    ),
    (
        "crates/slice/src/fix_deps.rs",
        "edits Turtle source in place and decides where a term ends by `WS` and punctuation, with byte offsets and no cursor",
    ),
    (
        "crates/rdf-core/src/xsd_regex/classes.rs",
        "builds the `\\i`/`\\I`/`\\c`/`\\C` bracket-class bodies the translator splices; holds no cursor, so the structure test misses it, but a Unicode-property approximation here would silently re-tokenize `sh:pattern`, SPARQL `REGEX` and ShEx `PATTERN` at once",
    ),
    (
        "crates/rdf-core/src/xsd_regex/emit.rs",
        "folds the token stream from the cursor in scan.rs into the emitted `regex` source, including the name/space/word class rewrites; a boundary decision lives here while the cursor lives next door",
    ),
    (
        "crates/rdf-core/src/xsd_regex/ecma.rs",
        "folds the same token stream to decide which constructs change meaning when copied into an ECMA-262 slot; no cursor of its own, so the structure test cannot see it",
    ),
    (
        "crates/rdf-core/src/xsd_regex/xflag.rs",
        "strips the XPath `x`-flag whitespace ahead of translation and must exempt character classes exactly; folds over the scanner's token stream rather than holding a cursor",
    ),
];

pub(super) const TERMINALS: &[(&str, &str, &str)] = &[(
    "crates/rdf/src/projections/csvw/config.rs",
    "unicode-name-class",
    "validates JSON-LD TERM keys, not XML NCNames. JSON-LD 1.1 §3.1: 'Terms are case sensitive and most valid strings that are not reserved JSON-LD keywords are valid terms', and CSVW adds no NCName constraint -- so tightening this to NCName would be an UNSOURCED refusal, the mirror bug this gate is otherwise here to prevent. The class is deliberately wrong in both directions relative to NCName: it refuses '.', which NCNameChar admits, to protect the prefix:local split, and it admits U+00AA, which NCName excludes -- both lawful JSON-LD terms. And nothing here decides a token boundary: a prefix arrives as a whole, already-delimited JSON key, so this is a membership test, which is the one thing a liberal class may safely be.",
)];

pub(super) const REWINDS: &[(&str, &str, &str)] = &[
    (
        "crates/rdf/src/native_codecs/text_parse.rs",
        "steps",
        "The native line parser consumes admitted continuation frames for nested input terms, never emitted bytes.",
    ),
    (
        "crates/rdf/src/native_codecs/text_parse.rs",
        "pending",
        "The native Turtle parser consumes admitted continuations for quoted and reifying input syntax, never emitted bytes.",
    ),
    (
        "crates/rdf/src/native_codecs/text_parse.rs",
        "answers",
        "The native parsers consume unpublished child nodes from an admitted semantic result stack to construct their parent term; no serialized output is changed.",
    ),
    (
        "crates/rdf/src/native_codecs/text_parse.rs",
        "terms",
        "The native parser rolls back its just-appended unpublished atom when indexing refuses. This is an in-memory term table, never an emitted byte stream.",
    ),
    (
        "crates/rdf/src/native_codecs/text_parse.rs",
        "reifiers",
        "The native statement fold removes its unindexed trailing reifier row on refusal before any source association or dataset publication. These are semantic rows, not emitted bytes.",
    ),
    (
        "crates/sparql-results/src/json_read.rs",
        "items",
        "The native decoder cleanup consumes original input-owned payloads and restores a refused payload into its vacant admitted slot. The array is cleanup ownership, never serialized output.",
    ),
    (
        "crates/sparql-results/src/json_read.rs",
        "scratch.open",
        "Native decoder cleanup destroys unfinished binding/triple frames before refunding their original allocation. No emitted bytes are held or changed.",
    ),
    (
        "crates/sparql-results/src/json_read.rs",
        "solutions.rows",
        "The native decoder ownership regression destroys decoded rows before releasing their original array allocation; these are input values, never emitted bytes.",
    ),
    (
        "crates/sparql-results/src/json_read.rs",
        "row",
        "The native decoder ownership regression destroys decoded term cells before releasing the row's original array allocation; no output stream is touched.",
    ),
    (
        "crates/sparql-results/src/json_read.rs",
        "solutions.variables",
        "The native decoder ownership regression releases decoded variable strings before their original array allocation; no serialized document is involved.",
    ),
    (
        "crates/rdf/src/native_codecs/ser_model.rs",
        "held",
        "A work stack of pieces still to be written: a nested triple term is emitted front to back by holding its later pieces and popping the next one. Nothing popped has been written yet; no emitted byte is touched.",
    ),
    (
        "crates/sparql-results/src/json.rs",
        "held",
        "A work stack of pieces still to be written: a nested triple term is emitted front to back by holding its later pieces and popping the next one. Nothing popped has been written yet; no emitted byte is touched.",
    ),
    (
        "crates/sparql-results/src/json_read.rs",
        "open",
        "The SPARQL-JSON READER's stacks of containers and triple terms still open while a document is parsed or a binding decoded; popping one closes it. The reader emits nothing.",
    ),
    (
        "crates/sparql-results/src/json_read.rs",
        "scratch.bound",
        "The SPARQL-JSON READER's per-row scratch of which variable columns already have a cell, cleared and resized at the start of each `results.bindings` entry so the buffer is reused across rows. It is decoder bookkeeping over input; the reader emits nothing.",
    ),
    (
        "crates/sparql-results/src/xml.rs",
        "held",
        "A work stack of pieces still to be written: a nested triple term is emitted front to back by holding its later pieces and popping the next one. Nothing popped has been written yet; no emitted byte is touched.",
    ),
    (
        "crates/sparql-results/src/xml_read.rs",
        "frames",
        "The SPARQL XML results READER's stack of triple terms being decoded. It holds input under construction, not output.",
    ),
    (
        "crates/rdf/src/native_codecs/rdfxml.rs",
        "pending",
        "The RDF/XML READER's depth-first work stack over the parsed element tree, which collects a document's `xmlns` declarations. It holds input elements still to visit, not output.",
    ),
    (
        "crates/rdf/src/native_codecs/rdfxml.rs",
        "stack",
        "The RDF/XML writer's open-element stack. Popping it closes a tag; the bytes for that tag were already emitted and are not touched.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/context/compiler.rs",
        "self.remote_stack",
        "The JSON-LD context compiler's remote-context stack, which exists to detect cyclic `@context` IRIs. It holds IRIs under consideration, not output.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/structural.rs",
        "walk.tasks",
        "The structural expander consumes pending traversal tasks; no task is an emitted byte buffer.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/structural.rs",
        "walk.results",
        "The structural expander takes its final owned JSON value from an internal result stack before returning; no serialization occurs.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/structural.rs",
        "self.results",
        "Continuation tasks consume admitted child JSON values from an internal result stack, before any RDF lowering or serialization.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/structural.rs",
        "values",
        "The value-object constructor takes a sole datatype from an unpublished JSON array; it never changes emitted bytes.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/node_map.rs",
        "tasks",
        "The node-map interpreter consumes pending expansion tasks; no task is an emitted byte buffer.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/node_map.rs",
        "self.results",
        "Node-map continuations consume normalized child JSON values from a private result stack before any serialization or RDF conversion.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/node_map.rs",
        "pending",
        "Blank-label reservation and graph-root validation visit borrowed JSON input and result values; these work lists never contain emitted bytes.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/carrier.rs",
        "stack",
        "The JSON-LD carrier's list-fold frames: `fold_lists` walks nested `@list` values over a heap stack of open lists and pops a frame once every item is folded. It holds in-memory values under construction, not output.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/carrier.rs",
        "work",
        "The carrier value's `Drop` work list: nested `@list` values are freed over a heap list so depth costs no stack. Nothing here is emitted.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/carrier.rs",
        "self.work",
        "The `Parts` iterator's pre-order work list over a carrier value's terms and annotation nodes. It is a read-only tree walk; nothing popped was written.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/context/mod.rs",
        "work",
        "The context canonicalizer's work list over a parsed JSON context, checking every object for a repeated member. It walks input values, not output.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld.rs",
        "work",
        "The folded-list rewrite walks the carrier tree before serialization.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/admission.rs",
        "pending",
        "Context admission and YAML source lookup consume input nodes and borrowed values.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/admission.rs",
        "parents",
        "JSON source lookup leaves a parent input container at its closing token.",
    ),
    (
        "crates/rdf/src/native_codecs/okf/reader.rs",
        "work",
        "The OKF number normalizer's work list over a cloned JSON value, respelling each number in place. It walks an in-memory value, not an emitted document.",
    ),
    (
        "crates/rdf/src/native_codecs/okf/reader.rs",
        "components",
        "Path components during OKF reference resolution — the `..` segment loop. This is input being resolved, not a document being written.",
    ),
    (
        "crates/rdf/src/native_codecs/ser_model.rs",
        "left",
        "One half of a comparison pair. `cmp_terms`/`cmp_graph` render two terms to text purely to order them; the rendering is thrown away and never emitted.",
    ),
    (
        "crates/rdf/src/native_codecs/ser_model.rs",
        "right",
        "The other half of the same comparison pair. See `left`.",
    ),
    (
        "crates/rdf/src/native_codecs/ser_model.rs",
        "scratch",
        "The TriG graph-name scratch. The name is rendered here so it can be compared against the currently-open graph BEFORE anything is written — which is the decide-before-emitting shape this gate exists to enforce, not a violation of it. Note `out` is a separate parameter and is never rewound.",
    ),
    (
        "crates/rdf/src/native_codecs/stream.rs",
        "self.raw",
        "The line reader's INPUT buffer, reused across lines. This is the parse path; there is no document being emitted here to take anything back from.",
    ),
    (
        "crates/rdf/src/native_codecs/stream/encoded.rs",
        "workspace.text",
        "The encoded reader reuses its admitted INPUT line and removes an NDJSON CR terminator before parsing. This is input scratch; scalar contribution callbacks receive separate bytes and no emitted output is rewound.",
    ),
    (
        "crates/rdf/src/native_codecs/stream/encoded.rs",
        "workspace.sources",
        "The encoded reader reuses its admitted current INPUT line's source map and removes the NDJSON CR contribution alongside its input terminator. This map holds source coordinates, never emitted bytes.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/carrier/projection.rs",
        "projection.tasks",
        "The typed RDF projector consumes pending Node, Term and annotation construction frames. These tasks contain borrowed carrier references, not emitted bytes.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/carrier/projection.rs",
        "projection.results",
        "The typed RDF projector transfers its final owned JSON input from a construction result stack before generic compaction or byte serialization.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/carrier/projection.rs",
        "tasks",
        "Typed projection scheduling consumes a reversed Vec of pending tasks while retaining its admitted capacity until explicit release. No task holds emitted bytes.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/carrier/projection.rs",
        "self.results",
        "Projection continuations consume unpublished JSON children to assemble fields, arrays and attached annotations before the generic compactor receives them.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/carrier/projection.rs",
        "work",
        "Canonical RDF JSON eligibility traverses a newly parsed lexical value and inspects number spellings before choosing its projection. This work list never contains emitted bytes.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/compaction.rs",
        "walk.tasks",
        "The generic compactor consumes pending traversal and continuation frames over borrowed input. Frames are not an emitted byte buffer.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/compaction.rs",
        "walk.results",
        "The generic compactor takes its final owned lexical JSON value from an internal result stack before root finishing and any byte serialization.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/compaction.rs",
        "values",
        "Singleton collection compaction takes the sole unpublished JSON value from its owned array after checking its length; no serialized bytes are changed.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/compaction.rs",
        "self.results",
        "Compaction continuations consume owned child JSON values from an internal result stack before assembling their unpublished parent value.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/compaction.rs",
        "terms",
        "Type-scope processing consumes sorted compacted type names from admitted planning scratch before constructing the node. These strings are lookup keys, not an output stream.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/compaction.rs",
        "used_lists",
        "Per-property List-term ownership keys are destroyed before releasing their admitted planning array. They are selector bookkeeping, not emitted text.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/compaction.rs",
        "explicit_terms",
        "Per-property explicit-array encoding keys are destroyed after planning before the admitted key array is released. They never hold emitted document bytes.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/compaction.rs",
        "self.tasks",
        "Parent scheduling temporarily moves pending child frames beneath their continuation. Only traversal order changes; no output bytes are read or modified.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/compaction.rs",
        "children",
        "The temporary child-task staging stack is consumed in its original scheduling order while retaining admitted capacity until release; no task has been serialized.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/compaction.rs",
        "items",
        "Map-key extraction takes the first value from an unpublished JSON metadata array while retaining residual values. The array is document construction, never a drained byte stream.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/compaction.rs",
        "reversed",
        "Reverse-property promotion consumes unpublished owned object members before attaching them to the compacted node. The member vector is not serialized output.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/framing.rs",
        "walk.tasks",
        "Framing consumes pending semantic construction frames before returning its document value; these are not emitted bytes.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/framing.rs",
        "walk.results",
        "Framing transfers its final unpublished lexical value from a private result stack before generic compaction or serialization.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/framing.rs",
        "tasks",
        "Frame validation and matching consume borrowed pattern work frames, never an output stream.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/framing.rs",
        "self.results",
        "Framing continuations consume unpublished semantic child values to construct their parent objects and arrays.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/framing.rs",
        "self.ancestors",
        "The framing ancestor stack records graph and subject indexes to refuse circular embeddings; it contains no document bytes.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/framing.rs",
        "results",
        "Iterative matching combines temporary boolean decisions and consumes its final decision; no output buffer is involved.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/framing.rs",
        "scan",
        "Subject-copy admission and blank-identity counting consume read-only semantic traversal frames, not serialized output.",
    ),
    (
        "crates/rdf/src/native_codecs/jsonld/framing.rs",
        "cleanup",
        "Blank-identifier pruning traverses an unpublished owned JSON value before compaction; no emitted document is rewound.",
    ),
];
