#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

"""Fail if a serializer rewinds output it has already produced.

A streaming emitter cannot un-write a byte. Once a window has drained to the
caller's writer it is gone, so any construction that decides what to emit by
emitting it and then taking it back is not merely inelegant here — it is
unimplementable, and it fails only at the scale where the window actually
drains. Below the drain size every one of these spellings works perfectly.

Three of them were live in this workspace, and each looked local and harmless:

* the Turtle writer emitted its prefix header, emitted the body, and
  ``truncate``d the header back off when the body turned out to be empty;
* the SPARQL-Results JSON writer ``pop``ed the root object's closing brace so it
  could splice in a provenance member and re-close;
* the XML escaper ``truncate``d back to its entry length when it met a scalar
  XML 1.0 cannot represent, so the output was "unchanged on failure".

All three were replaced by deciding before emitting. Nothing but this gate keeps
a fourth from arriving: each is the obvious way to write the thing it does, and
an author reaches for it long before they think about the drain.

``TextSink`` removes the affordance where it can — it exposes no ``truncate``,
``pop``, ``clear`` or read-back, so the mistake is not expressible against a
sink. This gate covers the rest of the path: the ``&mut String`` buffers the
per-codec seam still hands around, where the affordance does exist.

Scope is the two trees that emit documents: ``crates/rdf/src/native_codecs/``
and ``crates/sparql-results/src/``, plus ``crates/lex/src/xml/escape.rs``,
which is not a serializer but is called by four of them and held the third
rewind.

A NOTE ON THE MIRROR BUG
------------------------
``pop`` on a stack and ``pop`` on an output buffer are the same six characters.
A gate that refused both would refuse correct code — the XML writer's element
stack, the JSON-LD compiler's remote-context stack, the OKF reader's path
components — and a gate that rejects the correct spelling teaches authors to
work around the gate rather than to keep the law. That failure is the exact
mirror of the one this gate exists to catch, and it is harder to see, because a
refusal looks like strictness.

So every finding is a *candidate*, and ``ALLOWLIST`` is an explicit, reasoned
exemption table naming each receiver that is not an output buffer. It is never a
silent skip: an entry that stops matching is reported as STALE, so the table
cannot rot into a blanket permission the way an ignore-list does.

Run with ``--self-test`` to check the gate detects the three historical rewinds.
"""

from __future__ import annotations
import re
import sys
from pathlib import Path
REPO_ROOT = Path(__file__).resolve().parent.parent
# The trees that emit documents, plus the escaper four of them call.
SCANNED: tuple[str, ...] = (
    "crates/rdf/src/native_codecs",
    "crates/sparql-results/src",
    "crates/lex/src/xml/escape.rs",
)
# The four shapes that take back something already produced. `truncate` and
# `clear` shorten; `pop` removes the last thing written; `insert(0`/`remove(0`
# rewrite the front, which a drained stream no longer holds at all.
REWIND = re.compile(r"\.(?:truncate\(|clear\(\)|pop\(\)|insert\(0|remove\(0)")

# `r"`, `r#"`, `r##"` … — a raw string opener, whose closer depends on the hash count.
RAW_STRING_OPEN = re.compile(r'r#*"')
# A char literal (`'a'`, `'\\n'`), as opposed to a lifetime (`'a` with no closing quote).
CHAR_LITERAL = re.compile(r"'(?:\\.|[^\\'])'")

# Receiver keys survive source movement; each reason identifies non-output state.
ALLOWLIST: dict[tuple[str, str], str] = {
    ("crates/rdf/src/native_codecs/text_parse.rs", "steps"): "The native line parser consumes admitted continuation frames for nested input terms, never emitted bytes.",
    ("crates/rdf/src/native_codecs/text_parse.rs", "pending"): "The native Turtle parser consumes admitted continuations for quoted and reifying input syntax, never emitted bytes.",
    ("crates/rdf/src/native_codecs/text_parse.rs", "answers"): "The native parsers consume unpublished child nodes from an admitted semantic result stack to construct their parent term; no serialized output is changed.",
    ("crates/rdf/src/native_codecs/text_parse.rs", "terms"): "The native parser rolls back its just-appended unpublished atom when indexing refuses. This is an in-memory term table, never an emitted byte stream.",
    ("crates/rdf/src/native_codecs/text_parse.rs", "reifiers"): "The native statement fold removes its unindexed trailing reifier row on refusal before any source association or dataset publication. These are semantic rows, not emitted bytes.",
    ("crates/sparql-results/src/json_read.rs", "items"): "The native decoder cleanup consumes original input-owned payloads and restores a refused payload into its vacant admitted slot. The array is cleanup ownership, never serialized output.",
    ("crates/sparql-results/src/json_read.rs", "scratch.open"): "Native decoder cleanup destroys unfinished binding/triple frames before refunding their original allocation. No emitted bytes are held or changed.",
    ("crates/sparql-results/src/json_read.rs", "solutions.rows"): "The native decoder ownership regression destroys decoded rows before releasing their original array allocation; these are input values, never emitted bytes.",
    ("crates/sparql-results/src/json_read.rs", "row"): "The native decoder ownership regression destroys decoded term cells before releasing the row's original array allocation; no output stream is touched.",
    ("crates/sparql-results/src/json_read.rs", "solutions.variables"): "The native decoder ownership regression releases decoded variable strings before their original array allocation; no serialized document is involved.",
    ("crates/rdf/src/native_codecs/ser_model.rs", "held"): "A work stack of pieces still to be written: a nested triple term is emitted front to back by holding its later pieces and popping the next one. Nothing popped has been written yet; no emitted byte is touched.",
    ("crates/sparql-results/src/json.rs", "held"): "A work stack of pieces still to be written: a nested triple term is emitted front to back by holding its later pieces and popping the next one. Nothing popped has been written yet; no emitted byte is touched.",
    ("crates/sparql-results/src/json_read.rs", "open"): "The SPARQL-JSON READER's stacks of containers and triple terms still open while a document is parsed or a binding decoded; popping one closes it. The reader emits nothing.",
    ("crates/sparql-results/src/json_read.rs", "scratch.bound"): "The SPARQL-JSON READER's per-row scratch of which variable columns already have a cell, cleared and resized at the start of each `results.bindings` entry so the buffer is reused across rows. It is decoder bookkeeping over input; the reader emits nothing.",
    ("crates/sparql-results/src/xml.rs", "held"): "A work stack of pieces still to be written: a nested triple term is emitted front to back by holding its later pieces and popping the next one. Nothing popped has been written yet; no emitted byte is touched.",
    ("crates/sparql-results/src/xml_read.rs", "frames"): "The SPARQL XML results READER's stack of triple terms being decoded. It holds input under construction, not output.",
    ("crates/rdf/src/native_codecs/rdfxml.rs", "pending"): "The RDF/XML READER's depth-first work stack over the parsed element tree, which collects a document's `xmlns` declarations. It holds input elements still to visit, not output.",
    ("crates/rdf/src/native_codecs/rdfxml.rs", "stack"): "The RDF/XML writer's open-element stack. Popping it closes a tag; the bytes for that tag were already emitted and are not touched.",
    ("crates/rdf/src/native_codecs/jsonld/context/compiler.rs", "self.remote_stack"): "The JSON-LD context compiler's remote-context stack, which exists to detect cyclic `@context` IRIs. It holds IRIs under consideration, not output.",
    ("crates/rdf/src/native_codecs/jsonld/structural.rs", "walk.tasks"): "The structural expander consumes pending traversal tasks; no task is an emitted byte buffer.",
    ("crates/rdf/src/native_codecs/jsonld/structural.rs", "walk.results"): "The structural expander takes its final owned JSON value from an internal result stack before returning; no serialization occurs.",
    ("crates/rdf/src/native_codecs/jsonld/structural.rs", "self.results"): "Continuation tasks consume admitted child JSON values from an internal result stack, before any RDF lowering or serialization.",
    ("crates/rdf/src/native_codecs/jsonld/structural.rs", "values"): "The value-object constructor takes a sole datatype from an unpublished JSON array; it never changes emitted bytes.",
    ("crates/rdf/src/native_codecs/jsonld/node_map.rs", "tasks"): "The node-map interpreter consumes pending expansion tasks; no task is an emitted byte buffer.",
    ("crates/rdf/src/native_codecs/jsonld/node_map.rs", "self.results"): "Node-map continuations consume normalized child JSON values from a private result stack before any serialization or RDF conversion.",
    ("crates/rdf/src/native_codecs/jsonld/node_map.rs", "pending"): "Blank-label reservation and graph-root validation visit borrowed JSON input and result values; these work lists never contain emitted bytes.",
    ("crates/rdf/src/native_codecs/jsonld/carrier.rs", "stack"): "The JSON-LD carrier's list-fold frames: `fold_lists` walks nested `@list` values over a heap stack of open lists and pops a frame once every item is folded. It holds in-memory values under construction, not output.",
    ("crates/rdf/src/native_codecs/jsonld/carrier.rs", "work"): "The carrier value's `Drop` work list: nested `@list` values are freed over a heap list so depth costs no stack. Nothing here is emitted.",
    ("crates/rdf/src/native_codecs/jsonld/carrier.rs", "self.work"): "The `Parts` iterator's pre-order work list over a carrier value's terms and annotation nodes. It is a read-only tree walk; nothing popped was written.",
    ("crates/rdf/src/native_codecs/jsonld/context/mod.rs", "work"): "The context canonicalizer's work list over a parsed JSON context, checking every object for a repeated member. It walks input values, not output.",
    ("crates/rdf/src/native_codecs/jsonld.rs", "work"): "The folded-list rewrite walks the carrier tree before serialization.",
    ("crates/rdf/src/native_codecs/jsonld/admission.rs", "pending"): "Context admission and YAML source lookup consume input nodes and borrowed values.",
    ("crates/rdf/src/native_codecs/jsonld/admission.rs", "parents"): "JSON source lookup leaves a parent input container at its closing token.",
    (
        "crates/rdf/src/native_codecs/okf/reader.rs",
        "work",
    ): "The OKF number normalizer's work list over a cloned JSON value, respelling "
    "each number in place. It walks an in-memory value, not an emitted document.",
    (
        "crates/rdf/src/native_codecs/okf/reader.rs",
        "components",
    ): "Path components during OKF reference resolution — the `..` segment loop. "
    "This is input being resolved, not a document being written.",
    (
        "crates/rdf/src/native_codecs/ser_model.rs",
        "left",
    ): "One half of a comparison pair. `cmp_terms`/`cmp_graph` render two terms to "
    "text purely to order them; the rendering is thrown away and never emitted.",
    (
        "crates/rdf/src/native_codecs/ser_model.rs",
        "right",
    ): "The other half of the same comparison pair. See `left`.",
    (
        "crates/rdf/src/native_codecs/ser_model.rs",
        "scratch",
    ): "The TriG graph-name scratch. The name is rendered here so it can be compared "
    "against the currently-open graph BEFORE anything is written — which is the "
    "decide-before-emitting shape this gate exists to enforce, not a violation of "
    "it. Note `out` is a separate parameter and is never rewound.",
    ("crates/rdf/src/native_codecs/stream.rs", "self.raw"): "The line reader's INPUT buffer, reused across lines. This is the parse path; there is no document being emitted here to take anything back from.",
    ("crates/rdf/src/native_codecs/stream/encoded.rs", "workspace.text"): "The encoded reader reuses its admitted INPUT line and removes an NDJSON CR terminator before parsing. This is input scratch; scalar contribution callbacks receive separate bytes and no emitted output is rewound.",
    ("crates/rdf/src/native_codecs/stream/encoded.rs", "workspace.sources"): "The encoded reader reuses its admitted current INPUT line's source map and removes the NDJSON CR contribution alongside its input terminator. This map holds source coordinates, never emitted bytes.",
    ("crates/rdf/src/native_codecs/jsonld/carrier/projection.rs", "projection.tasks"): "The typed RDF projector consumes pending Node, Term and annotation construction frames. These tasks contain borrowed carrier references, not emitted bytes.",
    ("crates/rdf/src/native_codecs/jsonld/carrier/projection.rs", "projection.results"): "The typed RDF projector transfers its final owned JSON input from a construction result stack before generic compaction or byte serialization.",
    ("crates/rdf/src/native_codecs/jsonld/carrier/projection.rs", "tasks"): "Typed projection scheduling consumes a reversed Vec of pending tasks while retaining its admitted capacity until explicit release. No task holds emitted bytes.",
    ("crates/rdf/src/native_codecs/jsonld/carrier/projection.rs", "self.results"): "Projection continuations consume unpublished JSON children to assemble fields, arrays and attached annotations before the generic compactor receives them.",
    ("crates/rdf/src/native_codecs/jsonld/carrier/projection.rs", "work"): "Canonical RDF JSON eligibility traverses a newly parsed lexical value and inspects number spellings before choosing its projection. This work list never contains emitted bytes.",
    ("crates/rdf/src/native_codecs/jsonld/compaction.rs", "walk.tasks"): "The generic compactor consumes pending traversal and continuation frames over borrowed input. Frames are not an emitted byte buffer.",
    ("crates/rdf/src/native_codecs/jsonld/compaction.rs", "walk.results"): "The generic compactor takes its final owned lexical JSON value from an internal result stack before root finishing and any byte serialization.",
    ("crates/rdf/src/native_codecs/jsonld/compaction.rs", "values"): "Singleton collection compaction takes the sole unpublished JSON value from its owned array after checking its length; no serialized bytes are changed.",
    ("crates/rdf/src/native_codecs/jsonld/compaction.rs", "self.results"): "Compaction continuations consume owned child JSON values from an internal result stack before assembling their unpublished parent value.",
    ("crates/rdf/src/native_codecs/jsonld/compaction.rs", "terms"): "Type-scope processing consumes sorted compacted type names from admitted planning scratch before constructing the node. These strings are lookup keys, not an output stream.",
    ("crates/rdf/src/native_codecs/jsonld/compaction.rs", "used_lists"): "Per-property List-term ownership keys are destroyed before releasing their admitted planning array. They are selector bookkeeping, not emitted text.",
    ("crates/rdf/src/native_codecs/jsonld/compaction.rs", "explicit_terms"): "Per-property explicit-array encoding keys are destroyed after planning before the admitted key array is released. They never hold emitted document bytes.",
    ("crates/rdf/src/native_codecs/jsonld/compaction.rs", "self.tasks"): "Parent scheduling temporarily moves pending child frames beneath their continuation. Only traversal order changes; no output bytes are read or modified.",
    ("crates/rdf/src/native_codecs/jsonld/compaction.rs", "children"): "The temporary child-task staging stack is consumed in its original scheduling order while retaining admitted capacity until release; no task has been serialized.",
    ("crates/rdf/src/native_codecs/jsonld/compaction.rs", "items"): "Map-key extraction takes the first value from an unpublished JSON metadata array while retaining residual values. The array is document construction, never a drained byte stream.",
    ("crates/rdf/src/native_codecs/jsonld/compaction.rs", "reversed"): "Reverse-property promotion consumes unpublished owned object members before attaching them to the compacted node. The member vector is not serialized output.",
    ("crates/rdf/src/native_codecs/jsonld/framing.rs", "walk.tasks"): "Framing consumes pending semantic construction frames before returning its document value; these are not emitted bytes.",
    ("crates/rdf/src/native_codecs/jsonld/framing.rs", "walk.results"): "Framing transfers its final unpublished lexical value from a private result stack before generic compaction or serialization.",
    ("crates/rdf/src/native_codecs/jsonld/framing.rs", "tasks"): "Frame validation and matching consume borrowed pattern work frames, never an output stream.",
    ("crates/rdf/src/native_codecs/jsonld/framing.rs", "self.results"): "Framing continuations consume unpublished semantic child values to construct their parent objects and arrays.",
    ("crates/rdf/src/native_codecs/jsonld/framing.rs", "self.ancestors"): "The framing ancestor stack records graph and subject indexes to refuse circular embeddings; it contains no document bytes.",
    ("crates/rdf/src/native_codecs/jsonld/framing.rs", "results"): "Iterative matching combines temporary boolean decisions and consumes its final decision; no output buffer is involved.",
    ("crates/rdf/src/native_codecs/jsonld/framing.rs", "scan"): "Subject-copy admission and blank-identity counting consume read-only semantic traversal frames, not serialized output.",
    ("crates/rdf/src/native_codecs/jsonld/framing.rs", "cleanup"): "Blank-identifier pruning traverses an unpublished owned JSON value before compaction; no emitted document is rewound.",
}


def rust_sources() -> list[Path]:
    """Every first-party ``.rs`` file in scope, tests excluded."""
    found: list[Path] = []
    for entry in SCANNED:
        target = REPO_ROOT / entry
        if target.is_file():
            found.append(target)
            continue
        found.extend(
            path
            for path in sorted(target.rglob("*.rs"))
            if not path.name.endswith("tests.rs")
        )
    return found


def receiver(line: str) -> str:
    """The expression a rewind was called on, or ``""`` when unreadable.

    Deliberately textual: the point is to name the receiver in a table a human
    reads, not to resolve it. An unreadable receiver returns ``""``, which
    matches no allowlist key and is therefore reported rather than skipped.
    """
    match = re.search(r"([A-Za-z_][A-Za-z0-9_.]*)\.(?:truncate|clear|pop|insert|remove)\(", line)
    return match.group(1) if match else ""


def strip_noncode(source: str) -> list[str]:
    """`source` with comments and string literals blanked, line structure intact.

    Only real code is scanned. A line comment mentioning a rewind is prose; so is a
    block comment, and so is a string literal that happens to contain one. Reporting
    any of those is the mirror bug this gate is built around — a gate that fails
    ``make check`` on correct code teaches authors to work around it.

    Characters are replaced by spaces rather than removed, so reported line numbers
    and the quoted line still match the file.
    """
    out = list(source)
    index = 0
    end = len(source)
    while index < end:
        char = source[index]
        if char == "/" and index + 1 < end and source[index + 1] == "/":
            while index < end and source[index] != "\n":
                out[index] = " "
                index += 1
        elif char == "/" and index + 1 < end and source[index + 1] == "*":
            # Rust block comments NEST, so track depth rather than finding `*/`.
            depth = 0
            while index < end:
                if source.startswith("/*", index):
                    depth += 1
                    out[index] = out[index + 1] = " "
                    index += 2
                elif source.startswith("*/", index):
                    depth -= 1
                    out[index] = out[index + 1] = " "
                    index += 2
                    if depth == 0:
                        break
                else:
                    if source[index] != "\n":
                        out[index] = " "
                    index += 1
        elif char == "r" and (match := RAW_STRING_OPEN.match(source, index)):
            close = '"' + "#" * (len(match.group(0)) - 2)
            stop = source.find(close, match.end())
            stop = end if stop == -1 else stop + len(close)
            for position in range(index, stop):
                if source[position] != "\n":
                    out[position] = " "
            index = stop
        elif char in {'"', "'"}:
            # A Rust lifetime (`'a`) is not a literal; a char literal is.
            if char == "'" and not CHAR_LITERAL.match(source, index):
                index += 1
                continue
            quote = char
            out[index] = " "
            index += 1
            while index < end:
                if source[index] == "\\":
                    out[index] = " "
                    if index + 1 < end and source[index + 1] != "\n":
                        out[index + 1] = " "
                    index += 2
                    continue
                done = source[index] == quote
                if source[index] != "\n":
                    out[index] = " "
                index += 1
                if done:
                    break
        else:
            index += 1
    return "".join(out).splitlines()


def scan() -> tuple[list[str], set[tuple[str, str]]]:
    """Findings, and which allowlist keys were actually used."""
    findings: list[str] = []
    used: set[tuple[str, str]] = set()
    for path in rust_sources():
        rel = path.relative_to(REPO_ROOT).as_posix()
        source = path.read_text(encoding="utf-8")
        raw = source.splitlines()
        for number, code in enumerate(strip_noncode(source), 1):
            line = raw[number - 1]
            if not REWIND.search(code):
                continue
            key = (rel, receiver(code))
            if key in ALLOWLIST:
                used.add(key)
                continue
            findings.append(
                f"{rel}:{number}: rewind on `{key[1] or '<unreadable receiver>'}`: "
                f"{line.strip()}"
            )
    return findings, used


def self_test() -> int:
    """The gate detects each of the three rewinds that were actually removed."""
    historical = (
        ("turtle header retraction", "        out.truncate(start);"),
        ("SRJ root-brace splice", "    if out.pop() != Some('}') {"),
        ("xml_escape failure rewind", "            output.truncate(original_length);"),
    )
    failures = 0
    for name, line in historical:
        if not REWIND.search(line.split("//", 1)[0]):
            print(f"SELF-TEST FAIL: would not have caught the {name}: {line.strip()}")
            failures += 1
    # And it does NOT fire on a receiver the table exempts, which is the half a
    # gate like this gets wrong: a rule that catches everything catches the
    # element stack too, and then it gets disabled.
    exempt = "        while let Some(step) = stack.pop() {"
    if receiver(exempt.split("//", 1)[0]) != "stack":
        print(f"SELF-TEST FAIL: receiver not read from an exempt line: {exempt.strip()}")
        failures += 1
    # Prose mentioning a rewind is not a rewind. Each of these is a shape that
    # appears in real Rust and that a naive `//`-only strip would report — the
    # over-refusal this gate is built to avoid, which would fail `make check` on
    # correct code and teach authors to route around it.
    prose = (
        ("line comment", "        // the old spelling called out.truncate(start) here"),
        ("block comment", "        /* out.truncate(start) */ let x = 1;"),
        ("nested block comment", "        /* outer /* out.pop() */ still comment */"),
        ("string literal", '        let message = "call out.truncate(0) to reset";'),
        ("raw string", '        let pattern = r"out.pop() is not a rewind here";'),
        ("hashed raw string", '        let pattern = r#"out.clear() inside "quotes""#;'),
        ("trailing comment after code", "        let n = v.len(); // v.pop() explained"),
    )
    for name, line in prose:
        stripped = strip_noncode(line)
        if stripped and REWIND.search(stripped[0]):
            print(f"SELF-TEST FAIL: fired on a {name}: {line.strip()}")
            failures += 1

    # And the other direction: stripping must not blind the gate to real code on a
    # line that ALSO carries prose, or a rewind hides behind a comment.
    mixed = '        out.truncate(start); // retract the header'
    stripped = strip_noncode(mixed)
    if not (stripped and REWIND.search(stripped[0])):
        print(f"SELF-TEST FAIL: stripping hid real code: {mixed.strip()}")
        failures += 1

    # A lifetime is not a char literal; treating `\'a` as opening a string would
    # swallow the rest of the line and hide anything after it.
    lifetime = "        fn f<'a>(out: &'a mut String) { out.truncate(0); }"
    stripped = strip_noncode(lifetime)
    if not (stripped and REWIND.search(stripped[0])):
        print(f"SELF-TEST FAIL: a lifetime blinded the scan: {lifetime.strip()}")
        failures += 1
    if failures:
        return 1
    print("OK: check-serializer-rewinds self-test")
    return 0


def main() -> int:
    if "--self-test" in sys.argv:
        return self_test()

    findings, used = scan()
    stale = sorted(set(ALLOWLIST) - used)

    for finding in findings:
        print(f"REWIND: {finding}")
    for key in stale:
        print(
            f"STALE ALLOWLIST: {key[0]} no longer rewinds `{key[1]}`; "
            f"delete the entry rather than leaving a standing exemption"
        )

    if findings:
        print(
            f"\n{len(findings)} rewind(s) on an emitted document. A streaming "
            f"emitter cannot un-write a drained byte, so this works only while "
            f"the document stays under the drain window. Decide before emitting, "
            f"or add a reasoned ALLOWLIST entry naming why the receiver is not "
            f"output."
        )
    if stale:
        print(f"\n{len(stale)} stale allowlist entr(ies).")
    if findings or stale:
        return 1

    print(f"OK: no serializer rewinds ({len(ALLOWLIST)} reasoned exemptions, all live)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
