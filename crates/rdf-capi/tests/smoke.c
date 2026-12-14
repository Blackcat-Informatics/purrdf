/* SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca> */
/* SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0 */
/* A C smoke test for libpurrdf: it links the real C-ABI (header + shared
 * library), exercises a full round-trip, and returns non-zero on any failure.
 * Driven from tests/c_smoke.rs via the system C compiler. */

#include "purrdf.h"

#include <assert.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(cond, msg)                                                        \
    do {                                                                        \
        if (!(cond)) {                                                          \
            fprintf(stderr, "C smoke FAILED: %s (line %d)\n", (msg), __LINE__); \
            return 1;                                                           \
        }                                                                       \
    } while (0)

/* Accumulates the windows a streaming serialization hands out, so the result can be
 * compared byte-for-byte against the eager spelling. */
struct ChunkSink {
    uint8_t *bytes;
    size_t len;
    size_t calls;
};

static int32_t collect_chunk(const uint8_t *chunk, size_t len, void *user_data) {
    struct ChunkSink *sink = (struct ChunkSink *)user_data;
    uint8_t *grown = (uint8_t *)realloc(sink->bytes, sink->len + len);
    if (grown == NULL) {
        return 1;
    }
    memcpy(grown + sink->len, chunk, len);
    sink->bytes = grown;
    sink->len += len;
    sink->calls += 1;
    return 0;
}

/* Refuses every window. The serialization must fail rather than truncate. */
static int32_t refuse_chunk(const uint8_t *chunk, size_t len, void *user_data) {
    (void)chunk;
    (void)len;
    (void)user_data;
    return 7;
}

static uint8_t *read_file(const char *path, size_t *length) {
    FILE *stream = fopen(path, "rb");
    if (stream == NULL) {
        return NULL;
    }
    if (fseek(stream, 0, SEEK_END) != 0) {
        fclose(stream);
        return NULL;
    }
    long size = ftell(stream);
    if (size < 0 || fseek(stream, 0, SEEK_SET) != 0) {
        fclose(stream);
        return NULL;
    }
    uint8_t *bytes = malloc((size_t)size);
    if (bytes == NULL || fread(bytes, 1, (size_t)size, stream) != (size_t)size) {
        free(bytes);
        fclose(stream);
        return NULL;
    }
    fclose(stream);
    *length = (size_t)size;
    return bytes;
}

/* A portable substring search over a byte buffer.
 *
 * `memmem` is a GNU extension and this program is compiled `-std=c11`, so the
 * search is spelled out rather than reached for. */
static int contains_bytes(const uint8_t *haystack, size_t haystack_len,
                          const char *needle) {
    size_t needle_len = strlen(needle);
    if (needle_len > haystack_len) {
        return 0;
    }
    for (size_t at = 0; at + needle_len <= haystack_len; at++) {
        if (memcmp(haystack + at, needle, needle_len) == 0) {
            return 1;
        }
    }
    return 0;
}

/* Read the request's separate canonical evidence and release only owned buffers.
 * Failure JSON is borrowed from the original error and lives until error_free. */
static int consume_canonicalization(int32_t status, PurrdfBuffer **evidence,
                                    const PurrdfError *error) {
    int valid = 0;
    if (status == PURRDF_STATUS_OK) {
        const uint8_t *bytes = NULL;
        size_t length = 0;
        if (*evidence != NULL &&
            purrdf_buffer_data(*evidence, &bytes, &length) == PURRDF_STATUS_OK) {
            valid = length >= 2 && bytes[0] == '[' && bytes[length - 1] == ']';
        }
    } else {
        const char *borrowed = purrdf_error_canonicalization_json(error);
        if (*evidence == NULL && borrowed != NULL) {
            size_t length = strlen(borrowed);
            valid = length >= 2 && borrowed[0] == '[' && borrowed[length - 1] == ']';
        }
    }
    purrdf_buffer_free(*evidence);
    *evidence = NULL;
    if (!valid) {
        fprintf(stderr, "C smoke FAILED: canonical receipt ownership or JSON array\n");
        return 1;
    }
    return 0;
}

/* ── The entailment golden vector, walked through the C ABI ──────────────────
 *
 * `crates/validate/tests/fixtures/regime-boundary.vectors` is the ONE artifact
 * the Rust test, the WASM module and the Python suite all check. Reading it here
 * is what makes the "one artifact, four hosts" claim true of the C ABI too: the
 * cases below reach `purrdf_entail_materialize_to_nquads` and both of its
 * out-buffers are compared byte for byte against the committed bodies.
 *
 * The format is line-oriented and deliberately dependency-free (see
 * `parse_regime_vectors` in purrdf-validate): a line starting with '@' is a
 * directive, every other line belongs to the body the last body-directive opened,
 * and outside a body only blank lines and '#' comments are legal. */

typedef struct {
    const char *ptr;
    size_t len;
} Slice;

/* A NUL-terminated copy of `s`; an unopened slice becomes the empty string. */
static char *dup_slice(Slice s) {
    char *out = malloc(s.len + 1);
    if (out == NULL) {
        return NULL;
    }
    if (s.len > 0) {
        memcpy(out, s.ptr, s.len);
    }
    out[s.len] = '\0';
    return out;
}

/* Extend `body` to cover the line `[start, end)`, opening it if it is unopened. */
static void extend(Slice *body, const char *start, const char *end) {
    if (body->ptr == NULL) {
        body->ptr = start;
    }
    body->len = (size_t)(end - body->ptr);
}

/* Run one golden case through the C ABI. Returns 0 on a byte-for-byte match. */
static int run_vector_case(const char *regime, Slice input, Slice program,
                           Slice closure, Slice report) {
    char *input_s = dup_slice(input);
    char *program_s = dup_slice(program);
    char *closure_s = dup_slice(closure);
    char *report_s = dup_slice(report);
    PurrdfBuffer *nquads = NULL;
    PurrdfBuffer *rendered = NULL;
    PurrdfBuffer *canonical_evidence = NULL;
    PurrdfError *error = NULL;
    int failed = 1;

    if (input_s == NULL || program_s == NULL || closure_s == NULL ||
        report_s == NULL) {
        goto done;
    }
    /* Match the shared artifact's three explicit finite capacities. */
    const uint64_t max_facts = 4194304;
    const uint64_t max_steps = 1048576;
    const uint64_t max_arena = 16777216;
    int32_t canonical_status = purrdf_entail_materialize_to_nquads(input_s, regime, program_s, NULL, NULL,
                                            0, NULL, 0, &max_facts, &max_steps, &max_arena,
                                            &nquads, &rendered, "unlimited", NULL, &canonical_evidence,
                                            &error);
    if (consume_canonicalization(canonical_status, &canonical_evidence, error) != 0) {
        goto done;
    }
    if (canonical_status != PURRDF_STATUS_OK) {
        fprintf(stderr, "golden case (%s) did not materialize: %s\n", regime,
                error == NULL ? "(no error)" : purrdf_error_message(error));
        goto done;
    }
    const uint8_t *bytes = NULL;
    size_t len = 0;
    purrdf_buffer_data(nquads, &bytes, &len);
    if (len != strlen(closure_s) || memcmp(bytes, closure_s, len) != 0) {
        fprintf(stderr, "golden case (%s): closure mismatch through the C ABI\n",
                regime);
        goto done;
    }
    purrdf_buffer_data(rendered, &bytes, &len);
    if (len != strlen(report_s) || memcmp(bytes, report_s, len) != 0) {
        fprintf(stderr, "golden case (%s): report mismatch through the C ABI\n",
                regime);
        goto done;
    }
    failed = 0;

done:
    if (error != NULL) {
        purrdf_error_free(error);
    }
    purrdf_buffer_free(canonical_evidence);
    /* The raw result buffers and canonical receipt have independent owners. */
    if (rendered != NULL) {
        purrdf_buffer_free(rendered);
    }
    if (nquads != NULL) {
        purrdf_buffer_free(nquads);
    }
    free(report_s);
    free(closure_s);
    free(program_s);
    free(input_s);
    return failed;
}

/* Walk every case of the committed artifact. Returns the number of cases run,
 * or -1 on any mismatch or malformed input. */
static int check_golden_vector(const char *path) {
    size_t length = 0;
    uint8_t *raw = read_file(path, &length);
    if (raw == NULL) {
        fprintf(stderr, "cannot read the golden vector at %s\n", path);
        return -1;
    }
    const char *text = (const char *)raw;
    const char *end = text + length;
    char regime[128];
    regime[0] = '\0';
    Slice input = {NULL, 0};
    Slice program = {NULL, 0};
    Slice closure = {NULL, 0};
    Slice report = {NULL, 0};
    int section = 0; /* 0 none, 1 input, 2 closure, 3 report, 4 program */
    int cases = 0;
    int failed = 0;

    for (const char *line = text; line < end;) {
        const char *newline = memchr(line, '\n', (size_t)(end - line));
        const char *stop = newline == NULL ? end : newline + 1;
        if (line[0] != '@') {
            if (section == 1) {
                extend(&input, line, stop);
            } else if (section == 2) {
                extend(&closure, line, stop);
            } else if (section == 3) {
                extend(&report, line, stop);
            } else if (section == 4) {
                extend(&program, line, stop);
            }
            line = stop;
            continue;
        }
        size_t span = (size_t)((newline == NULL ? end : newline) - line);
        section = 0;
        if (span >= 8 && memcmp(line, "@regime ", 8) == 0) {
            size_t n = span - 8;
            if (n >= sizeof regime) {
                n = sizeof regime - 1;
            }
            memcpy(regime, line + 8, n);
            regime[n] = '\0';
        } else if (span == 6 && memcmp(line, "@input", 6) == 0) {
            section = 1;
        } else if (span == 8 && memcmp(line, "@closure", 8) == 0) {
            section = 2;
        } else if (span == 7 && memcmp(line, "@report", 7) == 0) {
            section = 3;
        } else if (span == 8 && memcmp(line, "@program", 8) == 0) {
            section = 4;
        } else if (span == 4 && memcmp(line, "@end", 4) == 0) {
            failed |= run_vector_case(regime, input, program, closure, report);
            cases += 1;
            regime[0] = '\0';
            input.ptr = NULL;
            input.len = 0;
            program.ptr = NULL;
            program.len = 0;
            closure.ptr = NULL;
            closure.len = 0;
            report.ptr = NULL;
            report.len = 0;
        }
        line = stop;
    }
    free(raw);
    return failed != 0 ? -1 : cases;
}

/* ── The caller's `owl:imports` table, from a REAL C caller ──────────────────
 *
 * `webont-imports-011` is the W3C case the parameter exists for: its premise says
 * `Socrates a ont:Man` and `owl:imports <…/support011-A>`, and `Man ⊑ Mortal` lives
 * only in that support document, so the published answer is reachable only from the
 * imports closure. PurRDF fetches nothing, so the document arrives as configuration.
 *
 * This is the C-ABI leg of that claim, and it is load-bearing in a way a Rust test
 * cannot be: the program below is compiled against the COMMITTED `purrdf.h`, so a
 * header that had lost the import parameters would fail to compile here rather than
 * shipping an entry point no C caller could see. */

/* One RDF/XML file as a NUL-terminated N-Quads string, converted through the C ABI.
 *
 * No base IRI is passed and none is needed: every document in the vendored corpus
 * either declares its own `xml:base` or uses only absolute IRIs. The caller frees
 * the result with `free()`. */
static char *rdfxml_file_to_nquads(const char *path) {
    size_t source_len = 0;
    uint8_t *source = read_file(path, &source_len);
    if (source == NULL) {
        return NULL;
    }
    PurrdfDataset *parsed = NULL;
    PurrdfBuffer *serialized = NULL;
    PurrdfError *error = NULL;
    char *out = NULL;
    if (purrdf_parse(source, source_len, "application/rdf+xml", NULL, NULL, NULL, 0, &parsed,
                     &error) != PURRDF_STATUS_OK) {
        fprintf(stderr, "cannot parse %s: %s\n", path,
                error == NULL ? "(no error)" : purrdf_error_message(error));
        goto done;
    }
    if (purrdf_serialize(parsed, "application/n-quads", NULL, &serialized, NULL,
                         NULL, NULL, &error) != PURRDF_STATUS_OK) {
        fprintf(stderr, "cannot serialize %s: %s\n", path,
                error == NULL ? "(no error)" : purrdf_error_message(error));
        goto done;
    }
    const uint8_t *bytes = NULL;
    size_t len = 0;
    purrdf_buffer_data(serialized, &bytes, &len);
    /* The buffer carries bytes and a length, never a NUL, and the entailment
     * entry points take C strings — so the copy is not incidental. */
    Slice slice = {(const char *)bytes, len};
    out = dup_slice(slice);

done:
    if (error != NULL) {
        purrdf_error_free(error);
    }
    if (serialized != NULL) {
        purrdf_buffer_free(serialized);
    }
    if (parsed != NULL) {
        purrdf_dataset_free(parsed);
    }
    free(source);
    return out;
}

/* Drive `webont-imports-011` through the three conclusion-directed services with
 * the vendored support ontology supplied. Returns 0 on success. */
static int check_vendored_imports(const char *premise_path,
                                  const char *conclusion_path,
                                  const char *support_path) {
    char *premise = rdfxml_file_to_nquads(premise_path);
    char *conclusion = rdfxml_file_to_nquads(conclusion_path);
    char *support = rdfxml_file_to_nquads(support_path);
    PurrdfBuffer *answer = NULL;
    PurrdfBuffer *certificate = NULL;
    PurrdfError *error = NULL;
    int failed = 1;

    if (premise == NULL || conclusion == NULL || support == NULL) {
        fprintf(stderr, "the vendored imports case did not convert to N-Quads\n");
        goto done;
    }
    /* The premise really does carry the import, so this cannot pass by having been
     * handed a document that needs none. */
    if (!contains_bytes((const uint8_t *)premise, strlen(premise),
                        "<http://www.w3.org/2002/07/owl#imports>")) {
        fprintf(stderr, "the vendored premise carries no owl:imports\n");
        goto done;
    }

    /* The ontology IRI the support document DECLARES — the name the premise's
     * `owl:imports` object actually is, not the file it happens to live in. */
    const char *import_iris[1] = {"http://www.w3.org/2002/03owlt/imports/support011-A"};
    const char *import_documents[1] = {support};

    const uint8_t *bytes = NULL;
    size_t len = 0;

    if (purrdf_entail_graph_entails("owl-rl", premise, conclusion, import_iris,
                                    import_documents, 1, NULL, 0, NULL, NULL, NULL, &answer,
                                    &certificate,
                                    &error) != PURRDF_STATUS_OK) {
        fprintf(stderr, "graph_entails refused the vendored case: %s\n",
                error == NULL ? "(no error)" : purrdf_error_message(error));
        goto done;
    }
    purrdf_buffer_data(answer, &bytes, &len);
    if (!contains_bytes(bytes, len, "entailment entailed\n")) {
        fprintf(stderr, "the vendored imports case did not answer entailed\n");
        goto done;
    }
    purrdf_buffer_data(certificate, &bytes, &len);
    if (!contains_bytes(bytes, len, "purrdf-reasoning-report 4\n")) {
        fprintf(stderr, "the vendored imports case carried no report\n");
        goto done;
    }
    purrdf_buffer_free(answer);
    purrdf_buffer_free(certificate);
    answer = NULL;
    certificate = NULL;

    /* The pattern-shaped entry point answers the same question the same way: a
     * conclusion graph is the relation with no columns, so a `yes` is one bare row. */
    if (purrdf_entail_certain_answers("owl-rl", premise, conclusion, import_iris,
                                      import_documents, 1, NULL, 0, NULL, NULL, NULL, &answer,
                                      &certificate,
                                      &error) != PURRDF_STATUS_OK) {
        fprintf(stderr, "certain_answers refused the vendored case\n");
        goto done;
    }
    purrdf_buffer_data(answer, &bytes, &len);
    if (len != strlen("mechanism strict-table\nrow\n") ||
        memcmp(bytes, "mechanism strict-table\nrow\n", len) != 0) {
        fprintf(stderr, "the vendored imports case is not one bare row\n");
        goto done;
    }
    purrdf_buffer_free(answer);
    purrdf_buffer_free(certificate);
    answer = NULL;
    certificate = NULL;

    if (purrdf_entail_verify_entailment("owl-rl", premise, conclusion, import_iris,
                                        import_documents, 1, NULL, 0, NULL, NULL, NULL, &answer,
                                        &certificate,
                                        &error) != PURRDF_STATUS_OK) {
        fprintf(stderr, "verify_entailment refused the vendored case\n");
        goto done;
    }
    purrdf_buffer_data(answer, &bytes, &len);
    if (!contains_bytes(bytes, len, "warrant present\nverified true\n")) {
        fprintf(stderr, "the vendored imports warrant did not re-decide\n");
        goto done;
    }
    purrdf_buffer_free(answer);
    purrdf_buffer_free(certificate);
    answer = NULL;
    certificate = NULL;

    /* An empty table with two NULL arrays is accepted as "imports nothing" — and
     * for THIS premise that is a refusal NAMING the document, never an answer
     * computed from a premise missing the axioms it told the caller about. */
    if (purrdf_entail_graph_entails("owl-rl", premise, conclusion, NULL, NULL, 0, NULL, 0,
                                    NULL, NULL, NULL, &answer, &certificate,
                                    &error) != PURRDF_STATUS_PARSE_ERROR) {
        fprintf(stderr, "an unsupplied import was not refused\n");
        goto done;
    }
    if (answer != NULL || certificate != NULL) {
        fprintf(stderr, "a refused call handed out a buffer to free\n");
        goto done;
    }
    if (error == NULL ||
        !contains_bytes((const uint8_t *)purrdf_error_message(error),
                        strlen(purrdf_error_message(error)),
                        "http://www.w3.org/2002/03owlt/imports/support011-A")) {
        fprintf(stderr, "the refusal did not name the unresolved document\n");
        goto done;
    }
    purrdf_error_free(error);
    error = NULL;

    /* A NULL array with a NON-ZERO count is a caller error, refused before any
     * dereference rather than segfaulting. */
    if (purrdf_entail_graph_entails("owl-rl", premise, conclusion, NULL, NULL, 1, NULL, 0,
                                    NULL, NULL, NULL, &answer, &certificate,
                                    &error) != PURRDF_STATUS_NULL_POINTER) {
        fprintf(stderr, "a null import array with a non-zero count was not refused\n");
        goto done;
    }
    if (error != NULL) {
        purrdf_error_free(error);
        error = NULL;
    }

    failed = 0;

done:
    if (error != NULL) {
        purrdf_error_free(error);
    }
    if (answer != NULL) {
        purrdf_buffer_free(answer);
    }
    if (certificate != NULL) {
        purrdf_buffer_free(certificate);
    }
    free(premise);
    free(conclusion);
    free(support);
    return failed;
}

/* The shapes-graph IRI through the real header and linkage, on the constraint of the W3C
 * SHACL 1.0 test sparql/pre-binding/shapesGraph-001: it selects its focus node only when
 * $shapesGraph is bound and GRAPH $shapesGraph reads the shapes graph. Named, the approved
 * ONE result; NULL, SHACL 1.2's ordinary unbound variable, so the data conforms. */
static int check_shapes_graph_iri(void) {
    const char *shapes =
        "@prefix sh: <http://www.w3.org/ns/shacl#> .\n"
        "@prefix ex: <http://example.org/ns#> .\n"
        "ex:TestShape a sh:NodeShape ; sh:targetNode ex:InvalidResource ; ex:property 42 ;\n"
        "  sh:sparql [ sh:message \"Test message\" ; sh:select \"\"\"\n"
        "    SELECT $this WHERE { FILTER bound($shapesGraph) .\n"
        "      GRAPH $shapesGraph { FILTER bound($currentShape) .\n"
        "        $currentShape <http://example.org/ns#property> 42 . } }\"\"\" ] .\n";
    const char *data = "<http://example.org/ns#InvalidResource> "
                       "<http://example.org/ns#p> <http://example.org/ns#o> .\n";
    const char *graphs[2] = {"http://example.org/shapes", NULL};
    for (int i = 0; i < 2; i++) {
        PurrdfBuffer *sarif = NULL;
        PurrdfError *error = NULL;
        const uint8_t *bytes = NULL;
        size_t len = 0;
        int32_t rc = purrdf_shacl_validate_to_sarif(shapes, NULL, graphs[i], data, NULL, 0, NULL,
                                                    NULL, 0, false, &sarif, &error);
        CHECK(rc == PURRDF_STATUS_OK && sarif != NULL, "validate_to_sarif(shapes_graph_iri)");
        purrdf_buffer_data(sarif, &bytes, &len);
        if (graphs[i] != NULL) {
            CHECK(contains_bytes(bytes, len, "\"shaclConforms\": false") &&
                      contains_bytes(bytes, len, "Test message"),
                  "a named shapes graph pre-binds $shapesGraph: the one approved result");
        } else {
            CHECK(contains_bytes(bytes, len, "\"shaclConforms\": true"),
                  "no shapes graph: $shapesGraph is unbound and the data conforms");
        }
        purrdf_buffer_free(sarif);
    }
    PurrdfBuffer *refused = NULL;
    PurrdfError *error = NULL;
    int32_t rc = purrdf_shacl_validate_to_sarif(shapes, NULL, "shapes", data, NULL, 0, NULL, NULL,
                                                0, false, &refused, &error);
    CHECK(rc == PURRDF_STATUS_PARSE_ERROR && refused == NULL,
          "a relative shapes graph with no base names no graph");
    CHECK(strstr(purrdf_error_message(error), "iri-relative-no-base") != NULL,
          "the refusal names its code");
    purrdf_error_free(error);
    printf("shapes_graph_iri: named pre-binds $shapesGraph, NULL leaves it unbound\n");
    return 0;
}

/* Count the rows `purrdf_query_xpath_regex` answers for `query` over `dataset` under
 * `profile` (NULL for the compatibility regular expressions); -1 when the call fails
 * with `*status` and hands back an error and no rows, -2 on a broken contract. */
static int count_regex_rows(const PurrdfDataset *dataset, const char *query,
                            const char *profile, int32_t *status) {
    PurrdfBuffer *receipt = NULL;
    int32_t kind = -1;
    PurrdfRowCursor *rows = NULL;
    PurrdfError *error = NULL;
    *status = purrdf_query_xpath_regex(dataset, query, NULL, profile, NULL, NULL, &receipt, &kind, &rows, NULL, NULL,
                                       &error); purrdf_buffer_free(receipt); receipt = NULL;
    if (*status != PURRDF_STATUS_OK) {
        if (error == NULL || rows != NULL || purrdf_error_code(error) != *status) {
            return -2;
        }
        purrdf_error_free(error);
        return -1;
    }
    if (kind != PURRDF_RESULT_KIND_SOLUTIONS || rows == NULL) {
        return -2;
    }
    int count = 0;
    while (purrdf_rowcursor_next(rows) == PURRDF_STATUS_OK) {
        count++;
    }
    purrdf_rowcursor_free(rows);
    return count;
}

/* Whether SHACL validation of `data` under a single `sh:pattern` conforms under
 * `profile`: 1 conforms, 0 does not, -1 the call failed with `*status`, -2 on a broken
 * contract. */
static int regex_shape_conforms(const char *pattern_literal, const char *target,
                                const char *data, const char *profile, int32_t *status) {
    char shapes[512];
    snprintf(shapes, sizeof shapes,
             "@prefix sh: <http://www.w3.org/ns/shacl#> .\n"
             "@prefix ex: <http://example.org/> .\n"
             "ex:S a sh:NodeShape ; sh:targetNode ex:%s ;\n"
             "  sh:property [ sh:path ex:p ; sh:pattern \"%s\" ] .\n",
             target, pattern_literal);
    PurrdfBuffer *sarif = NULL;
    PurrdfError *error = NULL;
    *status = purrdf_shacl_validate_to_sarif_xpath_regex(shapes, NULL, NULL, data, NULL, 0, NULL,
                                                         NULL, 0, false, profile, &sarif, &error);
    if (*status != PURRDF_STATUS_OK) {
        if (error == NULL || sarif != NULL) {
            return -2;
        }
        purrdf_error_free(error);
        return -1;
    }
    const uint8_t *bytes = NULL;
    size_t len = 0;
    purrdf_buffer_data(sarif, &bytes, &len);
    int conforms = contains_bytes(bytes, len, "\"shaclConforms\": true");
    purrdf_buffer_free(sarif);
    return conforms;
}

/* Validate `data` against `shapes` through `purrdf_shacl_validate_to_sarif_law` under
 * the dated SHACL law `law` (NULL for the compatibility law) and XPath law `regex`
 * (NULL for none). Returns the status; on success `*conforms_out` is the SARIF log's
 * `shaclConforms`, and `*mentions_out` is whether the log names `needle`. On failure
 * `message` receives the error message (empty on success). */
static int32_t validate_under_law(const char *shapes, const char *base, const char *data,
                                  const char *regex, const char *law, const char *needle,
                                  int *mentions_out, char *message, size_t message_len) {
    PurrdfBuffer *sarif = NULL;
    PurrdfError *error = NULL;
    message[0] = '\0';
    int32_t rc = purrdf_shacl_validate_to_sarif_law(shapes, base, NULL, data, NULL, 0, NULL,
                                                    NULL, 0, false, regex, law, &sarif, &error);
    if (rc != PURRDF_STATUS_OK) {
        if (error == NULL || sarif != NULL || purrdf_error_code(error) != rc) {
            return -1000;
        }
        snprintf(message, message_len, "%s", purrdf_error_message(error));
        purrdf_error_free(error);
        return rc;
    }
    const uint8_t *bytes = NULL;
    size_t len = 0;
    purrdf_buffer_data(sarif, &bytes, &len);
    *mentions_out = contains_bytes(bytes, len, needle);
    purrdf_buffer_free(sarif);
    return rc;
}

/* The dated SHACL laws through the real header and linkage, each refusal beside its valid
 * neighbour. `pre-binding-009` (a VALUES over a variable that is not pre-bound): the
 * compatibility law refuses the shapes graph at load, the editor's-draft law
 * (shacl-ed-2026-10-16) validates it. `prefixes-003` (a prefix declared through a
 * version-IRI path): the working draft (shacl-wd-2026-09-18) refuses it at load, the
 * editor's draft validates it. shacl-ed-2026-10-17 names no law. */
static int check_shacl_law(void) {
    const char *values_shapes =
        "@prefix sh: <http://www.w3.org/ns/shacl#> .\n"
        "@prefix ex: <http://example.com/ns#> .\n"
        "@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n"
        "ex: sh:declare [ sh:namespace \"http://example.com/ns#\"^^xsd:anyURI ;\n"
        "  sh:prefix \"ex\" ] .\n"
        "ex:TestShape a sh:NodeShape ; sh:sparql ex:TestShape-sparql ;\n"
        "  sh:targetNode ex:InvalidResource ; sh:targetNode ex:ValidResource1 .\n"
        "ex:TestShape-sparql sh:prefixes ex: ; sh:select \"\"\"\n"
        "  SELECT $this ?value WHERE {\n"
        "    VALUES ?value { \"forbidden\" }\n"
        "    $this ex:property ?value . }\"\"\" .\n";
    const char *values_data =
        "<http://example.com/ns#InvalidResource> <http://example.com/ns#property> "
        "\"forbidden\" .\n"
        "<http://example.com/ns#ValidResource1> <http://example.com/ns#property> "
        "\"fine\" .\n";
    const char *version_shapes =
        "@prefix sh: <http://www.w3.org/ns/shacl#> .\n"
        "@prefix owl: <http://www.w3.org/2002/07/owl#> .\n"
        "@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n"
        "@prefix ex: <http://example.com/ns#> .\n"
        "<http://example.com/base> owl:versionIRI <http://example.com/base/v1> ;\n"
        "  sh:declare [ sh:namespace \"http://example.com/ns#\"^^xsd:anyURI ;\n"
        "    sh:prefix \"ex\" ] .\n"
        "<http://example.com/shapes> owl:imports <http://example.com/base/v1> ;\n"
        "  owl:versionIRI <http://example.com/shapes/v2> ;\n"
        "  sh:declare [ sh:namespace \"http://test.com/ns#\"^^xsd:anyURI ;\n"
        "    sh:prefix \"test\" ] .\n"
        "ex:TestSPARQL sh:prefixes <http://example.com/shapes/v2> ; sh:select \"\"\"\n"
        "  SELECT $this ?value WHERE { $this ex:property ?value .\n"
        "    FILTER (?value = test:Value) . }\"\"\" .\n"
        "ex:TestShape a sh:NodeShape ; sh:sparql ex:TestSPARQL ;\n"
        "  sh:targetNode ex:InvalidResource1 .\n";
    const char *version_data =
        "<http://example.com/ns#InvalidResource1> <http://example.com/ns#property> "
        "<http://test.com/ns#Value> .\n";
    const char *base = "https://example.org/suite/entry.ttl";
    const char *ed = "shacl-ed-2026-10-16";
    const char *wd = "shacl-wd-2026-09-18";
    int mentions = 0;
    char message[512];

    int32_t rc = validate_under_law(values_shapes, base, values_data, NULL, NULL,
                                    "InvalidResource", &mentions, message, sizeof message);
    CHECK(rc == PURRDF_STATUS_PARSE_ERROR && strstr(message, "VALUES is not allowed") != NULL,
          "the compatibility law refuses pre-binding-009 at load");
    rc = validate_under_law(values_shapes, base, values_data, NULL, ed, "InvalidResource",
                            &mentions, message, sizeof message);
    CHECK(rc == PURRDF_STATUS_OK && mentions == 1,
          "the editor's draft validates pre-binding-009 and reports the invalid resource");
    rc = validate_under_law(values_shapes, base, values_data, NULL, ed, "ValidResource1",
                            &mentions, message, sizeof message);
    CHECK(rc == PURRDF_STATUS_OK && mentions == 0, "and not the valid one");

    rc = validate_under_law(version_shapes, base, version_data, NULL, wd, "InvalidResource1",
                            &mentions, message, sizeof message);
    CHECK(rc == PURRDF_STATUS_PARSE_ERROR && strstr(message, "undeclared prefix") != NULL,
          "the working draft refuses prefixes-003 at load");
    rc = validate_under_law(version_shapes, base, version_data, NULL, ed, "InvalidResource1",
                            &mentions, message, sizeof message);
    CHECK(rc == PURRDF_STATUS_OK && mentions == 1, "the editor's draft validates prefixes-003");

    const char *unknown[3] = {"shacl-ed-2026-10-17", "SHACL-ED-2026-10-16", ""};
    for (int i = 0; i < 3; i++) {
        rc = validate_under_law(version_shapes, base, version_data, NULL, unknown[i],
                                "InvalidResource1", &mentions, message, sizeof message);
        CHECK(rc == PURRDF_STATUS_INVALID_ARGUMENT &&
                  strstr(message, "unsupported-profile") != NULL,
              "an id no law has is the unsupported-profile status");
    }
    rc = validate_under_law(version_shapes, base, version_data, "xpath-2.0-2010-12-14", ed,
                            "InvalidResource1", &mentions, message, sizeof message);
    CHECK(rc == PURRDF_STATUS_INVALID_ARGUMENT && strstr(message, "requires") != NULL,
          "a dated law refuses an XPath override of another law");
    rc = validate_under_law(version_shapes, base, version_data, "xpath-3.1-2017-03-21", ed,
                            "InvalidResource1", &mentions, message, sizeof message);
    CHECK(rc == PURRDF_STATUS_OK && mentions == 1,
          "and accepts its own XPath law beside the refused one");
    printf("shacl_law: the dated law is selected, refused and checked against its XPath law\n");
    return 0;
}

/* The dated regular-expression laws through the real header and linkage. `(?:a)b` is a
 * non-capturing group only XPath 3.1 defines, so under XPath 2.0 the FILTER keeps no row;
 * `^(a)\1$` is a back-reference both dated laws match against "aa" and the compatibility
 * expressions (NULL) refuse. An inexact name is an invalid argument beside its accepted
 * exact neighbour. */
static int check_xpath_regex(void) {
    const char *nt = "<http://example.org/s1> <http://example.org/p> \"ab\" .\n"
                     "<http://example.org/s2> <http://example.org/p> \"aa\" .\n";
    const char *media = "application/n-triples";
    PurrdfDataset *dataset = NULL;
    PurrdfError *error = NULL;
    CHECK(purrdf_parse((const uint8_t *)nt, strlen(nt), media, NULL, NULL, NULL, 0, &dataset, &error) ==
              PURRDF_STATUS_OK,
          "parse the regex fixture");
    const char *non_capturing =
        "SELECT ?o WHERE { ?s <http://example.org/p> ?o FILTER(REGEX(?o, \"^(?:a)b$\")) }";
    const char *back_reference =
        "SELECT ?o WHERE { ?s <http://example.org/p> ?o FILTER(REGEX(?o, \"^(a)\\\\1$\")) }";
    const char *v20 = "xpath-2.0-2010-12-14";
    const char *v31 = "xpath-3.1-2017-03-21";
    int32_t status = 0;
    CHECK(count_regex_rows(dataset, non_capturing, v31, &status) == 1,
          "XPath 3.1 reads the non-capturing group");
    CHECK(count_regex_rows(dataset, non_capturing, v20, &status) == 0 &&
              status == PURRDF_STATUS_OK,
          "under XPath 2.0 the non-capturing group is a pattern error: no row, no failure");
    CHECK(count_regex_rows(dataset, back_reference, v20, &status) == 1,
          "XPath 2.0 matches the back-reference");
    CHECK(count_regex_rows(dataset, back_reference, v31, &status) == 1,
          "XPath 3.1 matches the back-reference");
    CHECK(count_regex_rows(dataset, back_reference, NULL, &status) == 0,
          "NULL keeps the compatibility expressions, which refuse back-references");
    const char *inexact[3] = {"xpath-3.1", "XPATH-3.1-2017-03-21", ""};
    for (int i = 0; i < 3; i++) {
        CHECK(count_regex_rows(dataset, non_capturing, inexact[i], &status) == -1 &&
                  status == PURRDF_STATUS_INVALID_ARGUMENT,
              "an inexact law name is an invalid argument");
    }

    /* A 64 KiB + 1 pattern source is withheld under the production limits: an error
     * status, never an empty answer. */
    size_t over = 64 * 1024 + 1;
    const char *prefix = "SELECT ?o WHERE { ?s <http://example.org/p> ?o FILTER(REGEX(?o, \"";
    const char *suffix = "\")) }";
    char *huge = (char *)malloc(strlen(prefix) + over + strlen(suffix) + 1);
    CHECK(huge != NULL, "allocate the oversized query");
    strcpy(huge, prefix);
    memset(huge + strlen(prefix), 'a', over);
    strcpy(huge + strlen(prefix) + over, suffix);
    CHECK(count_regex_rows(dataset, huge, v31, &status) == -1 &&
              status == PURRDF_STATUS_REGEX_RESOURCE_ERROR,
          "a withheld pattern resource is PURRDF_STATUS_REGEX_RESOURCE_ERROR");
    free(huge);
    purrdf_dataset_free(dataset);

    CHECK(regex_shape_conforms("^(?:a)b$", "s1", nt, v31, &status) == 1,
          "sh:pattern under XPath 3.1 reads the non-capturing group");
    CHECK(regex_shape_conforms("^(?:a)b$", "s1", nt, v20, &status) == 0,
          "sh:pattern under XPath 2.0 does not");
    CHECK(regex_shape_conforms("^(a)\\\\1$", "s2", nt, v20, &status) == 1 &&
              regex_shape_conforms("^(a)\\\\1$", "s2", nt, v31, &status) == 1,
          "both dated laws match the back-reference in sh:pattern");
    CHECK(regex_shape_conforms("^(a)\\\\1$", "s2", nt, NULL, &status) == 0,
          "NULL keeps the compatibility sh:pattern");
    CHECK(regex_shape_conforms("^a", "s1", nt, "xpath-3.1", &status) == -1 &&
              status == PURRDF_STATUS_INVALID_ARGUMENT,
          "an inexact law name is refused by SHACL validation too");
    printf("xpath_regex: each dated law decides REGEX and sh:pattern; NULL is compatibility\n");
    return 0;
}

/* The check-only SPARQL 1.2 RL entry point through the real header and linkage: a
 * self-negating rule is syntactically valid (level SYNTAX answers with its summary) but
 * not stratifiable (level STRATIFIED refuses it, naming the stage, and writes no
 * summary), while its neighbour differing only in the negated predicate passes. */
static int check_srl_rules(void) {
    const char *cyclic = "PREFIX ex: <http://example.org/ns#>\n"
                         "RULE { ?x ex:p ex:z } WHERE { ?x ex:q ex:o NOT { ?x ex:p ex:z } }\n";
    const char *acyclic = "PREFIX ex: <http://example.org/ns#>\n"
                          "RULE { ?x ex:p ex:z } WHERE { ?x ex:q ex:o NOT { ?x ex:r ex:z } }\n";
    PurrdfBuffer *summary = NULL;
    PurrdfError *error = NULL;
    const uint8_t *bytes = NULL;
    size_t len = 0;

    int32_t rc = purrdf_shacl_check_rules(cyclic, NULL, PURRDF_SRL_CHECK_LEVEL_SYNTAX, NULL,
                                          NULL, 0, &summary, &error);
    CHECK(rc == PURRDF_STATUS_OK && summary != NULL, "check_rules(cyclic, SYNTAX)");
    purrdf_buffer_data(summary, &bytes, &len);
    CHECK(contains_bytes(bytes, len, "is syntactically valid (level syntax)"),
          "the syntax level answers its own question");
    purrdf_buffer_free(summary);

    summary = NULL;
    rc = purrdf_shacl_check_rules(cyclic, NULL, PURRDF_SRL_CHECK_LEVEL_STRATIFIED, NULL, NULL,
                                  0, &summary, &error);
    CHECK(rc == PURRDF_STATUS_PARSE_ERROR && summary == NULL,
          "check_rules(cyclic, STRATIFIED) refuses and writes no summary");
    CHECK(strstr(purrdf_error_message(error), "is not stratifiable") != NULL,
          "the refusal names the stratification stage");
    purrdf_error_free(error);
    error = NULL;

    rc = purrdf_shacl_check_rules(acyclic, NULL, PURRDF_SRL_CHECK_LEVEL_STRATIFIED, NULL,
                                  NULL, 0, &summary, &error);
    CHECK(rc == PURRDF_STATUS_OK && summary != NULL, "check_rules(acyclic, STRATIFIED)");
    purrdf_buffer_data(summary, &bytes, &len);
    CHECK(contains_bytes(bytes, len, "is well formed and stratified (level stratified)"),
          "the stratifiable neighbour passes every level");
    purrdf_buffer_free(summary);
    printf("check_rules: the level decides, and a refusal names its stage\n");
    return 0;
}

/* The XSD value space through the real header and linkage: integers and decimals past
 * every C integer type keep their exact canonical lexical form and order, a SPARQL sum
 * past i128 answers its exact lexical form, and each refusal sits beside the valid
 * neighbour it must keep. */
static int check_xsd_exact_numerics(PurrdfDataset *dataset) {
    PurrdfBuffer *receipt = NULL;
    const char *xsd_integer = "http://www.w3.org/2001/XMLSchema#integer";
    const char *xsd_decimal = "http://www.w3.org/2001/XMLSchema#decimal";
    const char *xsd_double = "http://www.w3.org/2001/XMLSchema#double";
    const char *past_i128 = "170141183460469231731687303715884105728";
    const char *sixty = "123456789012345678901234567890123456789012345678901234567890";
    const char *sixty_next = "123456789012345678901234567890123456789012345678901234567891";
    PurrdfBuffer *canonical = NULL;
    PurrdfError *error = NULL;
    const uint8_t *bytes = NULL;
    size_t len = 0;

    int32_t rc = purrdf_xsd_canonical_lexical(past_i128, xsd_integer, &canonical, &error);
    CHECK(rc == PURRDF_STATUS_OK && error == NULL && canonical != NULL,
          "canonical lexical of i128::MAX + 1");
    purrdf_buffer_data(canonical, &bytes, &len);
    CHECK(len == strlen(past_i128) && memcmp(bytes, past_i128, len) == 0,
          "i128::MAX + 1 keeps every digit");
    purrdf_buffer_free(canonical);

    canonical = NULL;
    rc = purrdf_xsd_canonical_lexical("1.50", xsd_decimal, &canonical, &error);
    CHECK(rc == PURRDF_STATUS_OK && canonical != NULL, "canonical lexical of 1.50");
    purrdf_buffer_data(canonical, &bytes, &len);
    CHECK(len == 3 && memcmp(bytes, "1.5", 3) == 0, "1.50 is canonically 1.5");
    purrdf_buffer_free(canonical);

    canonical = NULL;
    rc = purrdf_xsd_canonical_lexical("12x", xsd_integer, &canonical, &error);
    CHECK(rc == PURRDF_STATUS_PARSE_ERROR && canonical == NULL && error != NULL,
          "a malformed integer is refused");
    purrdf_error_free(error);
    error = NULL;
    rc = purrdf_xsd_canonical_lexical("12", xsd_integer, &canonical, &error);
    CHECK(rc == PURRDF_STATUS_OK && canonical != NULL, "its well-formed neighbour is not");
    purrdf_buffer_free(canonical);

    uint8_t comparable = 9;
    int32_t order = 9;
    rc = purrdf_xsd_value_compare(sixty, xsd_integer, sixty_next, xsd_integer, &comparable,
                                  &order, &error);
    CHECK(rc == PURRDF_STATUS_OK && comparable == 1 && order == -1,
          "sixty-digit integers one apart compare exactly");
    rc = purrdf_xsd_value_compare(sixty, xsd_integer, "1.0e60", xsd_double, &comparable,
                                  &order, &error);
    CHECK(rc == PURRDF_STATUS_OK && comparable == 1, "an integer compares with a double");
    rc = purrdf_xsd_value_compare("NaN", xsd_double, "1", xsd_double, &comparable, &order,
                                  &error);
    CHECK(rc == PURRDF_STATUS_OK && comparable == 0 && order == 0, "NaN is incomparable");
    rc = purrdf_xsd_value_compare("12x", xsd_integer, "12", xsd_integer, &comparable, &order,
                                  &error);
    CHECK(rc == PURRDF_STATUS_PARSE_ERROR, "a malformed operand is refused");
    purrdf_error_free(error);
    error = NULL;
    rc = purrdf_xsd_value_compare("12", xsd_integer, "012", xsd_integer, &comparable, &order,
                                  &error);
    CHECK(rc == PURRDF_STATUS_OK && comparable == 1 && order == 0,
          "its well-formed neighbour compares equal");

    PurrdfBuffer *results = NULL;
    rc = purrdf_query_json(dataset,
                           "SELECT ?n WHERE { BIND(170141183460469231731687303715884105727 + 1 "
                           "AS ?n) }",
                           NULL, NULL, NULL, NULL, NULL, &receipt, &results, &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && results != NULL, "a SPARQL sum past i128");
    purrdf_buffer_data(results, &bytes, &len);
    CHECK(contains_bytes(bytes, len, "\"170141183460469231731687303715884105728\""),
          "the SPARQL sum answers its exact lexical form");
    purrdf_buffer_free(results);
    printf("xsd: exact canonical forms and order past every C integer type\n");
    return 0;
}

/* The dataset handle's division policy and the evidence's expression-error counts
 * through the real header and linkage: an `exact` policy answers 1/8 and leaves 1/3
 * unbound (an expression error), an unparseable policy is refused beside an accepted one and
 * changes nothing, and a governed 1/0 is counted at PURRDF_EXPRESSION_ERROR_CODE_FOAR0001
 * while its valid neighbour counts nothing. The policy is restored before returning. */
static int check_division_policy(PurrdfDataset *dataset) {
    PurrdfBuffer *receipt = NULL;
    PurrdfError *error = NULL;
    PurrdfBuffer *buffer = NULL;
    const uint8_t *bytes = NULL;
    size_t len = 0;

    int32_t rc = purrdf_dataset_division_policy(dataset, &buffer, &error);
    CHECK(rc == PURRDF_STATUS_OK && buffer != NULL, "read the default division policy");
    purrdf_buffer_data(buffer, &bytes, &len);
    CHECK(len == strlen("exact-or-18:half-even") && memcmp(bytes, "exact-or-18:half-even", len) == 0,
          "the default division policy is exact-or-18:half-even");
    purrdf_buffer_free(buffer);

    buffer = NULL;
    rc = purrdf_query_json(dataset, "SELECT (1/1048576 AS ?x) {}", NULL, NULL, NULL,
                           NULL, NULL, &receipt, &buffer, &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && buffer != NULL, "default terminating quotient answers");
    purrdf_buffer_data(buffer, &bytes, &len);
    CHECK(contains_bytes(bytes, len, "\"0.00000095367431640625\""),
          "default terminating quotient keeps more than eighteen places");
    purrdf_buffer_free(buffer);

    buffer = NULL;
    rc = purrdf_query_json(dataset, "SELECT (2/3 AS ?x) {}", NULL, NULL, NULL,
                           NULL, NULL, &receipt, &buffer, &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && buffer != NULL, "default repeating quotient answers");
    purrdf_buffer_data(buffer, &bytes, &len);
    CHECK(contains_bytes(bytes, len, "\"0.666666666666666667\""),
          "default repeating quotient rounds half to even at eighteen places");
    purrdf_buffer_free(buffer);

    buffer = NULL;
    rc = purrdf_query_json(dataset,
                           "SELECT (SECONDS(\"2024-01-02T03:04:05.123456789012345678901Z\"^^"
                           "<http://www.w3.org/2001/XMLSchema#dateTime>) AS ?x) {}",
                           NULL, NULL, NULL, NULL, NULL, &receipt, &buffer, &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && buffer != NULL, "exact temporal seconds answer");
    purrdf_buffer_data(buffer, &bytes, &len);
    CHECK(contains_bytes(bytes, len, "\"05.123456789012345678901\""),
          "exact temporal seconds are the two-digit seconds field with twenty-one fractional places");
    purrdf_buffer_free(buffer);

    rc = purrdf_dataset_set_division_policy(dataset, "exact", &error);
    CHECK(rc == PURRDF_STATUS_OK && error == NULL, "set an exact division policy");
    rc = purrdf_dataset_set_division_policy(dataset, "5:sideways", &error);
    CHECK(rc == PURRDF_STATUS_INVALID_ARGUMENT && error != NULL,
          "an unparseable division policy is refused");
    purrdf_error_free(error);
    error = NULL;

    buffer = NULL;
    rc = purrdf_query_json(dataset, "SELECT (1/8 AS ?x) {}", NULL, NULL, NULL, NULL, NULL, &receipt, &buffer,
                           &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && buffer != NULL, "exact 1/8 answers");
    purrdf_buffer_data(buffer, &bytes, &len);
    CHECK(contains_bytes(bytes, len, "\"0.125\""), "exact 1/8 is 0.125");
    purrdf_buffer_free(buffer);

    buffer = NULL;
    rc = purrdf_query_json(dataset, "SELECT (1/3 AS ?x) {}", NULL, NULL, NULL, NULL, NULL, &receipt, &buffer,
                           &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && buffer != NULL,
          "the refused policy left exact in force: 1/3 answers");
    purrdf_buffer_data(buffer, &bytes, &len);
    CHECK(!contains_bytes(bytes, len, "\"x\":"), "exact leaves 1/3 unbound");
    purrdf_buffer_free(buffer);

    rc = purrdf_dataset_set_division_policy(dataset, "5:half-even", &error);
    CHECK(rc == PURRDF_STATUS_OK, "set 5:half-even");
    buffer = NULL;
    rc = purrdf_query_json(dataset, "SELECT (2/3 AS ?x) {}", NULL, NULL, NULL, NULL, NULL, &receipt, &buffer,
                           &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && buffer != NULL, "5:half-even 2/3 answers");
    purrdf_buffer_data(buffer, &bytes, &len);
    CHECK(contains_bytes(bytes, len, "\"0.66667\""), "5:half-even 2/3 is 0.66667");
    purrdf_buffer_free(buffer);

    rc = purrdf_dataset_set_division_policy(dataset, "2:half-even", &error);
    CHECK(rc == PURRDF_STATUS_OK, "set 2:half-even for an exact tie");
    buffer = NULL;
    rc = purrdf_query_json(dataset, "SELECT (3/8 AS ?x) {}", NULL, NULL, NULL, NULL, NULL, &receipt, &buffer,
                           &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && buffer != NULL, "half-even tie answers");
    purrdf_buffer_data(buffer, &bytes, &len);
    CHECK(contains_bytes(bytes, len, "\"0.38\""), "3/8 ties upward to an even cent");
    purrdf_buffer_free(buffer);

    rc = purrdf_dataset_set_division_policy(dataset, "2", &error);
    CHECK(rc == PURRDF_STATUS_OK, "set bare scale policy");
    buffer = NULL;
    rc = purrdf_query_json(dataset, "SELECT (2/3 AS ?x) {}", NULL, NULL, NULL,
                           NULL, NULL, &receipt, &buffer, &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && buffer != NULL, "bare scale quotient answers");
    purrdf_buffer_data(buffer, &bytes, &len);
    CHECK(contains_bytes(bytes, len, "\"0.66\""), "bare scale truncates toward zero");
    purrdf_buffer_free(buffer);

    PurrdfQueryGovernors governors;
    CHECK(purrdf_query_governors_init(&governors) == PURRDF_STATUS_OK,
          "governor initializer");
    const char *queries[2] = {"SELECT (1/0 AS ?x) {}", "SELECT (1/2 AS ?x) {}"};
    for (size_t query = 0; query < 2; query += 1) {
        int32_t outcome = -1;
        int32_t kind = -1;
        PurrdfRowCursor *rows = NULL;
        PurrdfGovernorEvidence evidence;
        PurrdfPartialCertificate partial;
        rc = purrdf_query_governed(dataset, queries[query], NULL, NULL, &governors,
                                   NULL, NULL, &receipt, &outcome, &kind, &rows, NULL, NULL, &evidence, &partial,
                                   &error); purrdf_buffer_free(receipt); receipt = NULL;
        CHECK(rc == PURRDF_STATUS_OK && outcome == PURRDF_QUERY_OUTCOME_KIND_COMPLETE,
              "a governed division completes");
        for (size_t code = 0; code < PURRDF_EXPRESSION_ERROR_CODE_COUNT; code += 1) {
            uint64_t expected =
                (query == 0 && code == PURRDF_EXPRESSION_ERROR_CODE_FOAR0001) ? 1 : 0;
            CHECK(evidence.expression_errors[code] == expected,
                  "1/0 counts one err:FOAR0001 and 1/2 counts nothing");
        }
        purrdf_rowcursor_free(rows);
    }

    rc = purrdf_dataset_set_division_policy(dataset, "exact-or-18:half-even", &error);
    CHECK(rc == PURRDF_STATUS_OK, "restore the default division policy");
    printf("division: policy set, refused, applied and counted\n");
    return 0;
}

/* Opaque geographic handles must work from the installed C declaration, including
 * the distinct semantic/operational error channels and a retained child index. */
static int check_geo_handles(const PurrdfDataset *dataset) {
    PurrdfBuffer *receipt = NULL;
    const char *distance =
        "{\"version\":1,\"operation\":\"distance\","
        "\"a\":{\"longitude\":\"0\",\"latitude\":\"0\"},"
        "\"b\":{\"longitude\":\"0\",\"latitude\":\"0\"}}";
    PurrdfGeoSession *session = NULL;
    PurrdfGeoPointIndex *index = NULL;
    PurrdfBuffer *response = NULL;
    PurrdfError *error = NULL;
    const uint8_t *bytes = NULL;
    size_t len = 0;
    CHECK(purrdf_geo_session_create(NULL, &session, &error) == PURRDF_STATUS_OK &&
              session != NULL && error == NULL, "geo session creation");
    CHECK(purrdf_geo_session_call(session, distance, &response, &error) ==
              PURRDF_STATUS_OK && response != NULL && error == NULL,
          "geo distance completes through C");
    CHECK(purrdf_buffer_data(response, &bytes, &len) == PURRDF_STATUS_OK &&
              contains_bytes(bytes, len, "\"micrometres\":\"0\""),
          "geo distance has the native exact zero result");
    purrdf_buffer_free(response);
    response = NULL;
    CHECK(purrdf_geo_session_call(session,
              "{\"version\":1,\"operation\":\"not-an-operation\"}",
              &response, &error) == PURRDF_STATUS_GEO_ERROR &&
              response != NULL && error != NULL,
          "geo semantic refusal retains its complete response and error");
    CHECK(purrdf_buffer_data(response, &bytes, &len) == PURRDF_STATUS_OK &&
              contains_bytes(bytes, len, "\"code\":\"invalid-record\"") &&
              purrdf_error_code(error) == PURRDF_STATUS_GEO_ERROR,
          "geo semantic refusal preserves the typed code");
    purrdf_buffer_free(response);
    response = NULL;
    purrdf_error_free(error);
    error = NULL;
    CHECK(purrdf_geo_point_index_create(session,
              "{\"version\":1,\"operation\":\"point-index\",\"grid\":\"wgs84\","
              "\"level\":2,\"points\":[{\"key\":\"7\",\"point\":{\"longitude\":\"0\","
              "\"latitude\":\"0\"}},{\"key\":\"11\",\"point\":{\"longitude\":\"1\","
              "\"latitude\":\"0\"}}]}", &index, &error) == PURRDF_STATUS_OK &&
              index != NULL && error == NULL, "geo index creation");
    purrdf_geo_session_free(session);
    session = NULL;
    CHECK(purrdf_geo_point_index_call(index,
              "{\"version\":1,\"operation\":\"search-physical\","
              "\"center\":{\"longitude\":\"0\",\"latitude\":\"0\"},"
              "\"radius_metres\":\"0\"}", &response, &error) == PURRDF_STATUS_OK &&
              response != NULL && error == NULL,
          "geo index outlives the creating session");
    CHECK(purrdf_buffer_data(response, &bytes, &len) == PURRDF_STATUS_OK &&
              contains_bytes(bytes, len, "\"keys\":[\"7\"]"),
          "retained geo index refines its original points");
    purrdf_buffer_free(response);
    response = NULL;
    purrdf_geo_point_index_free(index);
    CHECK(purrdf_geo_session_create(
              "{\"version\":1,\"limits\":{\"max_work_items\":1}}",
              &session, &error) == PURRDF_STATUS_OK && error == NULL,
          "bounded geo session creation");
    CHECK(purrdf_geo_session_call(session, distance, &response, &error) ==
              PURRDF_STATUS_GEO_ERROR && response == NULL && error != NULL,
          "geo operational refusal emits no partial response");
    CHECK(purrdf_error_code(error) == PURRDF_STATUS_GEO_ERROR &&
              strstr(purrdf_error_message(error), "geometry work exhausted at 1 items") != NULL,
          "geo operational refusal preserves the original work cause");
    purrdf_error_free(error);
    error = NULL;
    purrdf_geo_session_free(session);
    session = NULL;

    const char *axes_query =
        "ASK { FILTER(<http://www.opengis.net/def/function/geosparql/distance>("
        "\"<http://www.opengis.net/def/crs/EPSG/0/4326> POINT(0 1)\""
        "^^<http://www.opengis.net/ont/geosparql#wktLiteral>,"
        "\"POINT(1 0)\"^^<http://www.opengis.net/ont/geosparql#wktLiteral>,"
        "<http://www.opengis.net/def/uom/OGC/1.0/metre>) = 0) }";
    PurrdfRowCursor *rows = NULL;
    PurrdfDataset *graph = NULL;
    uint8_t boolean = 0;
    int32_t kind = -1;
    CHECK(purrdf_query_with_geo(NULL, dataset, axes_query, NULL, NULL,
              NULL, NULL, &receipt, &kind, &rows, &graph, &boolean, &error) != PURRDF_STATUS_OK &&
              error != NULL && rows == NULL && graph == NULL &&
              strstr(purrdf_error_message(error), "unregistered") != NULL,
          "C query refuses undeclared geographic axes"); purrdf_buffer_free(receipt); receipt = NULL;
    purrdf_error_free(error);
    error = NULL;
    CHECK(purrdf_geo_session_create(
              "{\"version\":1,\"references\":[{"
              "\"crs\":\"http://www.opengis.net/def/crs/EPSG/0/4326\","
              "\"ellipsoid\":\"wgs84\",\"axes\":\"lat-lon\"}]}",
              &session, &error) == PURRDF_STATUS_OK && error == NULL,
          "C query geographic profile creation");
    CHECK(purrdf_query_with_geo(session, dataset, axes_query, NULL, NULL,
              NULL, NULL, &receipt, &kind, &rows, &graph, &boolean, &error) == PURRDF_STATUS_OK &&
              error == NULL && rows == NULL && graph == NULL &&
              kind == PURRDF_RESULT_KIND_BOOLEAN && boolean == 1,
          "C query forwards the declared geographic axes"); purrdf_buffer_free(receipt); receipt = NULL;
    purrdf_geo_session_free(session);
    printf("geo: session, typed refusals, retained index and query profile passed\n");
    return 0;
}

int main(int argc, char **argv) {
    PurrdfBuffer *receipt = NULL;
    CHECK(argc == 7,
          "shared OKF fixture, OKF config, entailment golden vector, and the three "
          "vendored webont-imports-011 documents");
    /* ABI version */
    PurrdfAbiVersion version;
    CHECK(purrdf_abi_version(&version) == PURRDF_STATUS_OK, "abi_version");
    printf("libpurrdf ABI %u.%u.%u\n", version.major, version.minor, version.patch);
    /* The invariant a real C consumer depends on: the library it LINKED against
     * reports the same ABI the header it COMPILED against declares. Comparing
     * against the header macros rather than a literal means an intentional bump
     * needs no edit here, while a library/header mismatch — the exact condition
     * that silently mis-binds arguments — still fails loudly. The prototype list
     * behind this triple is frozen in tests/abi_signatures.snapshot, and the
     * literal `0.16.0` is pinned in tests/abi.rs. */
    CHECK(version.major == PURRDF_ABI_MAJOR && version.minor == PURRDF_ABI_MINOR &&
              version.patch == PURRDF_ABI_PATCH,
          "linked library reports the header's ABI version");

    /* parse */
    const char *doc = "<http://a> <http://b> <http://c> .";
    PurrdfDataset *dataset = NULL;
    PurrdfError *error = NULL;
    PurrdfBuffer *canonical_evidence = NULL;
    int rc = purrdf_parse((const uint8_t *)doc, strlen(doc), "text/turtle", NULL,
                          NULL, NULL, 0, &dataset, &error);
    CHECK(rc == PURRDF_STATUS_OK && error == NULL && dataset != NULL, "parse");
    CHECK(check_geo_handles(dataset) == 0, "geographic C handles");

    size_t quad_count = 0;
    CHECK(purrdf_dataset_quad_count(dataset, &quad_count) == PURRDF_STATUS_OK,
          "quad_count");
    CHECK(quad_count == 1, "one quad");

    /* capabilities */
    PurrdfCapabilities caps;
    CHECK(purrdf_capabilities(dataset, &caps) == PURRDF_STATUS_OK, "capabilities");
    CHECK(caps.quoted_triples == 0, "plain graph has no star layer");

    /* pattern cursor */
    PurrdfGraphMatch any;
    memset(&any, 0, sizeof(any));
    any.kind = PURRDF_GRAPH_MATCH_KIND_ANY;
    PurrdfCursor *cursor = NULL;
    rc = purrdf_quads_for_pattern(dataset, NULL, NULL, NULL, &any, &cursor, &error);
    CHECK(rc == PURRDF_STATUS_OK && cursor != NULL, "quads_for_pattern");

    int rows = 0;
    PurrdfTermView s, p, o, g;
    uint8_t has_graph = 0;
    while ((rc = purrdf_cursor_next(cursor, &s, &p, &o, &g, &has_graph)) ==
           PURRDF_STATUS_OK) {
        printf("  quad: subject=%.*s\n", (int)s.lexical.len, (const char *)s.lexical.ptr);
        CHECK(s.kind == PURRDF_TERM_KIND_IRI, "subject is an IRI");
        rows++;
    }
    CHECK(rc == PURRDF_STATUS_CURSOR_EXHAUSTED, "cursor exhausted");
    CHECK(rows == 1, "one row iterated");
    purrdf_cursor_free(cursor);

    /* serialize */
    PurrdfBuffer *serialized = NULL;
    size_t dropped = 99;
    size_t directional = 99;
    size_t named_graph_rows = 99;
    rc = purrdf_serialize(dataset, "application/n-triples", NULL, &serialized,
                          &dropped, &directional, &named_graph_rows, &error);
    CHECK(rc == PURRDF_STATUS_OK && serialized != NULL, "serialize");
    CHECK(dropped == 0, "no statement rows dropped for n-triples");
    CHECK(directional == 0, "no base directions dropped for n-triples");
    CHECK(named_graph_rows == 0,
          "no named-graph rows dropped: this dataset has no named graph");
    const uint8_t *sbytes = NULL;
    size_t slen = 0;
    CHECK(purrdf_buffer_data(serialized, &sbytes, &slen) == PURRDF_STATUS_OK,
          "buffer_data");
    CHECK(slen > 0, "serialized bytes present");

    /* The streaming twin: the same bytes, delivered a window at a time.
     *
     * This is why the sink's destination is a trait rather than a Rust writer — a C
     * function pointer is not `io::Write`, and a caller behind this boundary would
     * otherwise have to take delivery of a whole document before writing a byte of
     * it. The assertion is byte equality against the buffer above, because the only
     * thing that may differ between the two spellings is the delivery. */
    struct ChunkSink streamed = {0};
    size_t s_dropped = 99, s_directional = 99, s_named = 99;
    rc = purrdf_serialize_to_callback(dataset, "application/n-triples", NULL,
                                      collect_chunk, &streamed, &s_dropped,
                                      &s_directional, &s_named, &error);
    CHECK(rc == PURRDF_STATUS_OK, "serialize_to_callback");
    CHECK(streamed.calls > 0, "the callback was actually invoked");
    CHECK(streamed.len == slen, "streamed length equals eager length");
    CHECK(memcmp(streamed.bytes, sbytes, slen) == 0,
          "streamed bytes equal eager bytes");
    CHECK(s_dropped == dropped && s_directional == directional &&
              s_named == named_graph_rows,
          "streamed loss counts equal eager loss counts");
    free(streamed.bytes);

    /* A callback that refuses must surface as an error, not as a short document.
     * Accepting-and-discarding would return OK with the caller holding a truncated
     * answer and no way to know. */
    struct ChunkSink refusing = {0};
    rc = purrdf_serialize_to_callback(dataset, "application/n-triples", NULL,
                                      refuse_chunk, &refusing, NULL, NULL, NULL,
                                      &error);
    CHECK(rc != PURRDF_STATUS_OK, "a refusing callback must fail the call");
    purrdf_error_free(error);
    error = NULL;

    /* A null callback is a usage error, not a silent no-op. */
    rc = purrdf_serialize_to_callback(dataset, "application/n-triples", NULL, NULL,
                                      NULL, NULL, NULL, NULL, &error);
    CHECK(rc == PURRDF_STATUS_NULL_POINTER, "a null callback is refused");
    purrdf_error_free(error);
    error = NULL;

    purrdf_buffer_free(serialized);

    /* A graph-carrying dataset meeting a single-graph syntax.
     *
     * This lane FLATTENS and COUNTS: it does not refuse the way the query lane
     * does, and it does not widen to a syntax the caller did not name. Both rows
     * below are scoped to a named graph, so `text/turtle` is the correct rendering
     * of an EMPTY default graph — status OK, no error object, zero bytes — with the
     * whole of the loss in `out_named_graph_rows_dropped`. Asserted from C because
     * that is the contract purrdf.h publishes to a C consumer, and prose alone has
     * already drifted from it once. */
    const char *graph_doc = "<http://s1> <http://p> <http://o1> <http://g1> .\n"
                            "<http://s2> <http://p> <http://o2> <http://g2> .\n";
    PurrdfDataset *graph_dataset = NULL;
    rc = purrdf_parse((const uint8_t *)graph_doc, strlen(graph_doc),
                      "application/n-quads", NULL, NULL, NULL, 0, &graph_dataset, &error);
    CHECK(rc == PURRDF_STATUS_OK && error == NULL && graph_dataset != NULL,
          "parse an all-named-graph n-quads document");

    PurrdfBuffer *flattened = NULL;
    size_t flat_statements = 99;
    size_t flat_directional = 99;
    size_t flat_named_graph_rows = 99;
    rc = purrdf_serialize(graph_dataset, "text/turtle", NULL, &flattened,
                          &flat_statements, &flat_directional,
                          &flat_named_graph_rows, &error);
    CHECK(rc == PURRDF_STATUS_OK && error == NULL && flattened != NULL,
          "turtle serialization of a graph-carrying dataset SUCCEEDS (no refusal)");
    CHECK(flat_statements == 0, "turtle carries the star layer: nothing charged there");
    CHECK(flat_directional == 0, "no directional literal in this document");
    CHECK(flat_named_graph_rows == 2,
          "both graph-scoped base quads charged to the named-graph count");
    const uint8_t *fbytes = NULL;
    size_t flen = 99;
    CHECK(purrdf_buffer_data(flattened, &fbytes, &flen) == PURRDF_STATUS_OK,
          "buffer_data over the flattened document");
    CHECK(flen == 0, "an all-named-graph dataset flattens to an EMPTY turtle document");
    purrdf_buffer_free(flattened);

    /* The same call with every count DECLINED. Null means "do not report", never
     * "do not serialize": identical status, identical (empty) bytes, no error. The
     * counts are the only signal this lane offers, so a caller that declines all
     * three has asked for the document alone and receives exactly that. */
    PurrdfBuffer *flattened_unreported = NULL;
    rc = purrdf_serialize(graph_dataset, "text/turtle", NULL, &flattened_unreported,
                          NULL, NULL, NULL, &error);
    CHECK(rc == PURRDF_STATUS_OK && error == NULL && flattened_unreported != NULL,
          "null loss counts still serialize");
    const uint8_t *ubytes = NULL;
    size_t ulen = 99;
    CHECK(purrdf_buffer_data(flattened_unreported, &ubytes, &ulen) ==
              PURRDF_STATUS_OK,
          "buffer_data with the counts declined");
    CHECK(ulen == 0, "declining the counts does not change the document");
    purrdf_buffer_free(flattened_unreported);

    /* And the loss is a property of the TARGET, not of the dataset: a
     * dataset-capable syntax keeps both graphs and charges nothing. */
    PurrdfBuffer *kept = NULL;
    flat_named_graph_rows = 99;
    rc = purrdf_serialize(graph_dataset, "application/n-quads", NULL, &kept,
                          &flat_statements, &flat_directional,
                          &flat_named_graph_rows, &error);
    CHECK(rc == PURRDF_STATUS_OK && error == NULL && kept != NULL,
          "n-quads serialization of the same dataset");
    CHECK(flat_named_graph_rows == 0, "a dataset-capable target drops no graph row");
    const uint8_t *kbytes = NULL;
    size_t klen = 0;
    CHECK(purrdf_buffer_data(kept, &kbytes, &klen) == PURRDF_STATUS_OK,
          "buffer_data over the n-quads document");
    CHECK(contains_bytes(kbytes, klen, "http://g1") &&
              contains_bytes(kbytes, klen, "http://g2"),
          "both graph names survive into n-quads");
    purrdf_buffer_free(kept);

    /* The neighbouring dataset: graph rows, but no graph declared empty, so no
     * target drops a declaration. */
    size_t empty_dropped = 99;
    rc = purrdf_serialize_empty_named_graphs_dropped(graph_dataset, "application/n-quads",
                                                     &empty_dropped, &error);
    CHECK(rc == PURRDF_STATUS_OK && error == NULL && empty_dropped == 0,
          "a dataset with no declared empty graph drops none");
    purrdf_dataset_free(graph_dataset);

    /* A TriG dataset declaring two graphs with no row, one IRI-named and one
     * blank-named. N-Quads, HexTuples and Turtle cannot write an empty graph, and
     * none of purrdf_serialize's three row counts can see a graph that owns no row;
     * the added query reports them. TriG writes them, so it reports none. */
    const char *declared_doc = "<http://s> <http://p> <http://o> .\n"
                               "<http://g1> { <http://s> <http://p> <http://o2> . }\n"
                               "<http://empty> { }\n"
                               "_:bg { }\n";
    PurrdfDataset *declared_dataset = NULL;
    rc = purrdf_parse((const uint8_t *)declared_doc, strlen(declared_doc),
                      "application/trig", NULL, NULL, NULL, 0, &declared_dataset, &error);
    CHECK(rc == PURRDF_STATUS_OK && error == NULL && declared_dataset != NULL,
          "parse a trig document declaring empty graphs");
    const char *lossy_targets[] = {"application/n-quads", "application/x-hextuples",
                                   "text/turtle"};
    for (size_t i = 0; i < sizeof lossy_targets / sizeof lossy_targets[0]; ++i) {
        empty_dropped = 99;
        rc = purrdf_serialize_empty_named_graphs_dropped(declared_dataset, lossy_targets[i],
                                                         &empty_dropped, &error);
        CHECK(rc == PURRDF_STATUS_OK && error == NULL && empty_dropped == 2,
              "a target without an empty-graph spelling drops both declarations");
    }
    empty_dropped = 99;
    rc = purrdf_serialize_empty_named_graphs_dropped(declared_dataset, "application/trig",
                                                     &empty_dropped, &error);
    CHECK(rc == PURRDF_STATUS_OK && error == NULL && empty_dropped == 0,
          "trig writes declared empty graphs");
    rc = purrdf_serialize_empty_named_graphs_dropped(declared_dataset, "application/trig",
                                                     NULL, &error);
    CHECK(rc == PURRDF_STATUS_NULL_POINTER, "a null out_count is refused");
    purrdf_error_free(error);
    error = NULL;
    purrdf_dataset_free(declared_dataset);

    /* GTS round-trip (plain graph) */
    PurrdfBuffer *gts = NULL;
    rc = purrdf_to_gts(dataset, "dist", &gts, &error);
    CHECK(rc == PURRDF_STATUS_OK && gts != NULL, "to_gts");
    const uint8_t *gbytes = NULL;
    size_t glen = 0;
    purrdf_buffer_data(gts, &gbytes, &glen);
    CHECK(glen > 0, "gts bytes present");
    PurrdfDataset *restored = NULL;
    rc = purrdf_from_gts(gbytes, glen, &restored, &error);
    CHECK(rc == PURRDF_STATUS_OK && restored != NULL, "from_gts");
    size_t restored_count = 0;
    purrdf_dataset_quad_count(restored, &restored_count);
    CHECK(restored_count == 1, "gts round-trip preserves the quad");
    purrdf_buffer_free(gts);
    purrdf_dataset_free(restored);

    /* deterministic graph/tabular/research-object carrier surface + explicit ledger */
    const char *projection_config =
        "{\"profile\":\"lpg-csv\",\"config\":{\"rdf_type\":"
        "\"https://example.org/type\",\"scope\":{\"mode\":\"all\"},"
        "\"limits\":{\"max_artifacts\":16,"
        "\"max_artifact_bytes\":1000000,\"max_total_bytes\":4000000,"
        "\"max_archive_bytes\":5000000,\"max_term_depth\":16},"
        "\"execution_limits\":{\"max_input_records\":1000,"
        "\"max_model_records\":1000,\"max_nodes\":1000,"
        "\"max_edges\":1000}}}";
    PurrdfBuffer *projection = NULL;
    PurrdfBuffer *project_ledger = NULL;
    rc = purrdf_project(dataset, "lpg-csv",
                        (const uint8_t *)projection_config,
                        strlen(projection_config), &projection, &project_ledger,
                        &error);
    CHECK(rc == PURRDF_STATUS_OK && projection != NULL && project_ledger != NULL,
          "project");
    const uint8_t *projection_bytes = NULL;
    size_t projection_len = 0;
    purrdf_buffer_data(projection, &projection_bytes, &projection_len);
    CHECK(projection_len > 0, "projection archive bytes present");
    const uint8_t *ledger_bytes = NULL;
    size_t ledger_len = 0;
    purrdf_buffer_data(project_ledger, &ledger_bytes, &ledger_len);
    const char *ledger_prefix = "{\n  \"schema_version\": 2,";
    CHECK(ledger_len >= strlen(ledger_prefix) &&
              memcmp(ledger_bytes, ledger_prefix, strlen(ledger_prefix)) == 0,
          "projection ledger JSON present");
    PurrdfDataset *projection_restored = NULL;
    PurrdfBuffer *lift_ledger = NULL;
    rc = purrdf_lift(projection_bytes, projection_len, "lpg-csv",
                     (const uint8_t *)projection_config, strlen(projection_config),
                     &projection_restored, &lift_ledger, &error);
    CHECK(rc == PURRDF_STATUS_OK && projection_restored != NULL && lift_ledger != NULL,
          "lift");
    size_t projection_restored_count = 0;
    purrdf_dataset_quad_count(projection_restored, &projection_restored_count);
    CHECK(projection_restored_count == 1, "projection round-trip preserves the quad");
    purrdf_buffer_free(lift_ledger);
    purrdf_dataset_free(projection_restored);
    purrdf_buffer_free(project_ledger);
    purrdf_buffer_free(projection);

    /* caller-declared curated CSVW terms is projected through the same C ABI */
    const char *terms_config =
        "{\"profile\":\"csvw-terms\",\"config\":{"
        "\"csvw\":{\"metadata_base_iri\":\"https://example.org/catalog/metadata.json\","
        "\"context\":{\"iri\":\"http://www.w3.org/ns/csvw\",\"prefixes\":{}},"
        "\"table_group_iri\":\"https://example.org/catalog\","
        "\"vocabulary\":{\"csvw_namespace\":\"http://www.w3.org/ns/csvw#\","
        "\"rdf_namespace\":\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\","
        "\"rdfs_namespace\":\"http://www.w3.org/2000/01/rdf-schema#\","
        "\"xsd_namespace\":\"http://www.w3.org/2001/XMLSchema#\"},"
        "\"mode\":\"minimal\",\"limits\":{\"max_artifacts\":8,"
        "\"max_artifact_bytes\":1000000,\"max_total_bytes\":4000000,"
        "\"max_archive_bytes\":5000000,\"max_term_depth\":16},\"max_records\":1000},"
        "\"metadata_path\":\"csvw-metadata.json\","
        "\"graph_selection\":{\"kind\":\"all\"},\"tables\":[{"
        "\"name\":\"terms\",\"table_url\":\"https://example.org/catalog/terms.csv\","
        "\"artifact_path\":\"terms.csv\",\"selector\":{\"type_predicate\":null,"
        "\"any_types\":[],\"all_types\":[],\"none_types\":[],"
        "\"iri_prefixes\":[\"https://example.org/\"]},\"identity\":{"
        "\"name\":\"iri\",\"titles\":{},\"datatype\":{\"id\":null,"
        "\"base\":\"http://www.w3.org/2001/XMLSchema#anyURI\",\"format\":null,"
        "\"length\":null,\"min_length\":null,\"max_length\":null,"
        "\"minimum\":null,\"maximum\":null,\"min_inclusive\":null,"
        "\"max_inclusive\":null,\"min_exclusive\":null,\"max_exclusive\":null}},"
        "\"columns\":[{\"name\":\"object\",\"titles\":{},"
        "\"predicate\":\"https://example.org/p\",\"value_mode\":{\"kind\":\"iri\","
        "\"datatype\":{\"id\":null,\"base\":\"http://www.w3.org/2001/XMLSchema#anyURI\","
        "\"format\":null,\"length\":null,\"min_length\":null,\"max_length\":null,"
        "\"minimum\":null,\"maximum\":null,\"min_inclusive\":null,"
        "\"max_inclusive\":null,\"min_exclusive\":null,\"max_exclusive\":null}},"
        "\"cardinality\":{\"kind\":\"one\"},\"required\":false}]}],"
        "\"execution_limits\":{\"max_rows\":100,\"max_values\":1000,"
        "\"max_values_per_cell\":10}}}";
    PurrdfBuffer *terms_projection = NULL;
    PurrdfBuffer *terms_ledger = NULL;
    rc = purrdf_project(dataset, "csvw-terms", (const uint8_t *)terms_config,
                        strlen(terms_config), &terms_projection, &terms_ledger,
                        &error);
    CHECK(rc == PURRDF_STATUS_OK && terms_projection != NULL && terms_ledger != NULL,
          "project csvw-terms");
    purrdf_buffer_free(terms_ledger);
    purrdf_buffer_free(terms_projection);

    /* the shared strict OKF terms fixture reaches the exact same Rust engine */
    size_t okf_source_len = 0;
    size_t okf_config_len = 0;
    uint8_t *okf_source = read_file(argv[1], &okf_source_len);
    uint8_t *okf_config = read_file(argv[2], &okf_config_len);
    CHECK(okf_source != NULL && okf_config != NULL, "read shared OKF fixtures");
    PurrdfDataset *okf_dataset = NULL;
    rc = purrdf_parse(okf_source, okf_source_len, "application/trig", NULL, NULL, NULL, 0,
                      &okf_dataset, &error);
    CHECK(rc == PURRDF_STATUS_OK && okf_dataset != NULL, "parse shared OKF source");
    PurrdfBuffer *okf_projection = NULL;
    PurrdfBuffer *okf_ledger = NULL;
    rc = purrdf_project(okf_dataset, "okf-terms", okf_config, okf_config_len,
                        &okf_projection, &okf_ledger, &error);
    CHECK(rc == PURRDF_STATUS_OK && okf_projection != NULL && okf_ledger != NULL,
          "project shared OKF terms fixture");
    const uint8_t *okf_projection_bytes = NULL;
    size_t okf_projection_len = 0;
    purrdf_buffer_data(okf_projection, &okf_projection_bytes, &okf_projection_len);
    CHECK(okf_projection_bytes != NULL && okf_projection_len == 6144,
          "shared OKF archive has exact canonical size");
    const uint8_t *okf_ledger_bytes = NULL;
    size_t okf_ledger_len = 0;
    purrdf_buffer_data(okf_ledger, &okf_ledger_bytes, &okf_ledger_len);
    CHECK(okf_ledger_bytes != NULL && okf_ledger_len > 0,
          "shared OKF projection carries its loss ledger");
    purrdf_buffer_free(okf_ledger);
    purrdf_buffer_free(okf_projection);
    purrdf_dataset_free(okf_dataset);
    free(okf_config);
    free(okf_source);

    /* SPARQL JSON */
    PurrdfBuffer *json = NULL;
    const uint64_t query_seed = 0;
    const char *query_now = "2020-01-02T03:04:05.123456789+05:30";
    rc = purrdf_query_json(dataset, "SELECT ?s (NOW() AS ?clock) WHERE { ?s ?p ?o }", NULL, NULL,
                           NULL, query_now, &query_seed, &receipt, &json, &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && json != NULL, "query_json");
    const uint8_t *jbytes = NULL;
    size_t jlen = 0;
    purrdf_buffer_data(json, &jbytes, &jlen);
    CHECK(contains_bytes(jbytes, jlen, query_now), "query time crosses the linked C boundary");
    purrdf_buffer_free(json);

    /* `provenance_prefix`/`provenance_iri` anchor the additive purrdf extension. */
    PurrdfBuffer *prov_json = NULL;
    rc = purrdf_query_json(dataset, "SELECT ?s WHERE { ?s ?p ?o }", NULL, "prov",
                           "https://example.org/ns/prov#", NULL, NULL, &receipt, &prov_json, &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && prov_json != NULL, "query_json with provenance");
    const uint8_t *pbytes = NULL;
    size_t plen = 0;
    purrdf_buffer_data(prov_json, &pbytes, &plen);
    CHECK(contains_bytes(pbytes, plen, "\"prov\":{"),
          "additive prov member present");
    CHECK(contains_bytes(pbytes, plen, "\"engine\":\"purrdf-sparql-eval\""),
          "engine populated");
    purrdf_buffer_free(prov_json);

    /* governed SPARQL: exhaustion is an OK outcome carrying typed evidence and a
     * certified result, never a query error or a complete answer. */
    PurrdfQueryGovernors governors;
    CHECK(purrdf_query_governors_init(&governors) == PURRDF_STATUS_OK,
          "governor initializer");
    governors.enabled = PURRDF_GOVERNOR_FLAG_MAX_ANSWERS;
    governors.max_answers = 0;
    int32_t query_outcome = -1;
    int32_t result_kind = -1;
    PurrdfRowCursor *partial_rows = NULL;
    PurrdfDataset *partial_graph = NULL;
    uint8_t partial_boolean = 0;
    PurrdfGovernorEvidence query_evidence;
    PurrdfPartialCertificate partial_certificate;
    rc = purrdf_query_governed(
        dataset, "SELECT ?s WHERE { ?s ?p ?o }", NULL, NULL, &governors,
        NULL, NULL, &receipt, &query_outcome, &result_kind, &partial_rows, &partial_graph,
        &partial_boolean, &query_evidence, &partial_certificate, &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && error == NULL, "governed query outcome");
    CHECK(query_outcome == PURRDF_QUERY_OUTCOME_KIND_BUDGET_EXHAUSTED,
          "governed query is typed exhaustion");
    CHECK(result_kind == PURRDF_RESULT_KIND_SOLUTIONS,
          "governed SELECT names its result kind");
    CHECK(query_evidence.trip.kind == PURRDF_GOVERNOR_TRIP_KIND_BUDGET &&
              query_evidence.trip.dimension ==
                  PURRDF_RESOURCE_DIMENSION_ANSWER_ROWS,
          "governed query carries answer-cap evidence");
    CHECK(partial_certificate.kind == PURRDF_PARTIAL_KIND_CERTAIN,
          "governed query carries a certain lower bound");
    if (partial_rows != NULL) {
        purrdf_rowcursor_free(partial_rows);
    }
    CHECK(partial_graph == NULL, "a SELECT writes no partial graph");

    /* `aggregate_namespace` end-to-end: registers purrdf's first-party statistical
     * aggregate set and actually COMPUTES `MEDIAN` through the real C ABI (header +
     * linkage) — the reachability gap this parameter closes. */
    const char *median_doc =
        "<http://example.org/s1> <http://example.org/value> \"1\"^^"
        "<http://www.w3.org/2001/XMLSchema#integer> .\n"
        "<http://example.org/s2> <http://example.org/value> \"2\"^^"
        "<http://www.w3.org/2001/XMLSchema#integer> .\n"
        "<http://example.org/s3> <http://example.org/value> \"3\"^^"
        "<http://www.w3.org/2001/XMLSchema#integer> .\n";
    PurrdfDataset *median_dataset = NULL;
    rc = purrdf_parse((const uint8_t *)median_doc, strlen(median_doc), "text/turtle",
                      NULL, NULL, NULL, 0, &median_dataset, &error);
    CHECK(rc == PURRDF_STATUS_OK && error == NULL && median_dataset != NULL,
          "median fixture parses");

    CHECK(purrdf_query_governors_init(&governors) == PURRDF_STATUS_OK,
          "median governor initializer");
    int32_t median_outcome = -1;
    int32_t median_kind = -1;
    PurrdfRowCursor *median_rows = NULL;
    PurrdfGovernorEvidence median_evidence;
    PurrdfPartialCertificate median_partial;
    rc = purrdf_query_governed(
        median_dataset,
        "SELECT (AGG(<https://example.org/agg#MEDIAN>, ?v) AS ?m) "
        "WHERE { ?s <http://example.org/value> ?v }",
        NULL, "https://example.org/agg#", &governors, NULL, NULL, &receipt, &median_outcome,
        &median_kind, &median_rows, NULL, NULL, &median_evidence,
        &median_partial, &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && error == NULL, "aggregate_namespace query runs");
    CHECK(median_outcome == PURRDF_QUERY_OUTCOME_KIND_COMPLETE,
          "aggregate_namespace query completes");
    CHECK(purrdf_rowcursor_next(median_rows) == PURRDF_STATUS_OK,
          "MEDIAN row present");
    PurrdfTermView median_view;
    uint8_t median_bound = 0;
    CHECK(purrdf_rowcursor_term(median_rows, 0, &median_view, &median_bound) ==
                  PURRDF_STATUS_OK &&
              median_bound == 1,
          "?m is bound");
    CHECK(median_view.lexical.len == 3 &&
              memcmp(median_view.lexical.ptr, "2.0", 3) == 0,
          "MEDIAN of {1, 2, 3} is the computed decimal 2.0");
    purrdf_rowcursor_free(median_rows);
    purrdf_dataset_free(median_dataset);

    /* The entailment-aware carrier keeps phase two and its closure report together. */
    CHECK(purrdf_query_governors_init(&governors) == PURRDF_STATUS_OK,
          "entailment governor initializer");
    int32_t entailment_outcome = -1;
    int32_t entailment_kind = -1;
    uint8_t entailment_boolean = 0;
    PurrdfGovernedEntailmentEvidence entailment_evidence;
    PurrdfPartialCertificate entailment_partial;
    PurrdfBuffer *entailment_report = NULL;
    rc = purrdf_query_entailment_governed(
        dataset, "ASK { ?s ?p ?o }", NULL, "simple", "", NULL, NULL, 0, NULL,
        0, NULL, NULL, NULL, NULL, &governors,
        NULL, NULL, &receipt, &entailment_outcome, &entailment_kind, NULL, NULL,
        &entailment_boolean, &entailment_evidence, &entailment_partial,
        &entailment_report, &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && error == NULL,
          "governed entailment query outcome");
    CHECK(entailment_outcome == PURRDF_ENTAILMENT_QUERY_OUTCOME_KIND_COMPLETE &&
              entailment_kind == PURRDF_RESULT_KIND_BOOLEAN &&
              entailment_boolean == 1,
          "governed entailment query answers");
    CHECK(entailment_evidence.query_ran == 1 && entailment_report != NULL,
          "governed entailment query carries both phases");
    purrdf_buffer_free(entailment_report);

    /* `aggregate_namespace` reaches MEDIAN over a binding the RDFS closure itself
     * produced: three cats entailed `Animal`, each carrying a distinct weight. */
    const char *entailed_median_doc =
        "<http://example.org/Cat> "
        "<http://www.w3.org/2000/01/rdf-schema#subClassOf> "
        "<http://example.org/Animal> .\n"
        "<http://example.org/tom> "
        "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type> "
        "<http://example.org/Cat> .\n"
        "<http://example.org/tom> <http://example.org/weight> \"1\"^^"
        "<http://www.w3.org/2001/XMLSchema#integer> .\n"
        "<http://example.org/felix> "
        "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type> "
        "<http://example.org/Cat> .\n"
        "<http://example.org/felix> <http://example.org/weight> \"2\"^^"
        "<http://www.w3.org/2001/XMLSchema#integer> .\n"
        "<http://example.org/garfield> "
        "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type> "
        "<http://example.org/Cat> .\n"
        "<http://example.org/garfield> <http://example.org/weight> \"3\"^^"
        "<http://www.w3.org/2001/XMLSchema#integer> .\n";
    PurrdfDataset *entailed_median_dataset = NULL;
    rc = purrdf_parse((const uint8_t *)entailed_median_doc,
                      strlen(entailed_median_doc), "text/turtle", NULL, NULL, NULL, 0,
                      &entailed_median_dataset, &error);
    CHECK(rc == PURRDF_STATUS_OK && error == NULL &&
              entailed_median_dataset != NULL,
          "entailed median fixture parses");
    CHECK(purrdf_query_governors_init(&governors) == PURRDF_STATUS_OK,
          "entailed median governor initializer");
    int32_t entailed_median_outcome = -1;
    int32_t entailed_median_kind = -1;
    PurrdfRowCursor *entailed_median_rows = NULL;
    PurrdfGovernedEntailmentEvidence entailed_median_evidence;
    PurrdfPartialCertificate entailed_median_partial;
    PurrdfBuffer *entailed_median_report = NULL;
    rc = purrdf_query_entailment_governed(
        entailed_median_dataset,
        "PREFIX ex: <http://example.org/> "
        "SELECT (AGG(<https://example.org/agg#MEDIAN>, ?w) AS ?m) "
        "WHERE { ?s a ex:Animal . ?s ex:weight ?w }",
        NULL, "rdfs", "", NULL, NULL, 0, NULL, 0, NULL, NULL, NULL, "https://example.org/agg#",
        &governors,
        NULL, NULL, &receipt, &entailed_median_outcome, &entailed_median_kind,
        &entailed_median_rows, NULL, NULL, &entailed_median_evidence,
        &entailed_median_partial, &entailed_median_report, &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && error == NULL,
          "aggregate_namespace query over an entailed closure runs");
    CHECK(entailed_median_outcome ==
              PURRDF_ENTAILMENT_QUERY_OUTCOME_KIND_COMPLETE,
          "aggregate_namespace query over an entailed closure completes");
    CHECK(purrdf_rowcursor_next(entailed_median_rows) == PURRDF_STATUS_OK,
          "entailed MEDIAN row present");
    PurrdfTermView entailed_median_view;
    uint8_t entailed_median_bound = 0;
    CHECK(purrdf_rowcursor_term(entailed_median_rows, 0, &entailed_median_view,
                                &entailed_median_bound) == PURRDF_STATUS_OK &&
              entailed_median_bound == 1,
          "entailed ?m is bound");
    CHECK(entailed_median_view.lexical.len == 3 &&
              memcmp(entailed_median_view.lexical.ptr, "2.0", 3) == 0,
          "MEDIAN of the entailed {1, 2, 3} is the computed decimal 2.0");
    const uint8_t *arena_report_bytes = NULL;
    size_t arena_report_len = 0;
    purrdf_buffer_data(entailed_median_report, &arena_report_bytes, &arena_report_len);
    char *arena_report = dup_slice((Slice){(const char *)arena_report_bytes, arena_report_len});
    CHECK(arena_report != NULL, "copy the baseline arena report");
    const char *arena_prefix = "\nbudget term-arena-bytes ";
    const char *arena_line = strstr(arena_report, arena_prefix);
    CHECK(arena_line != NULL, "the baseline reports its original arena count");
    char *arena_end = NULL;
    const uint64_t arena_needed = strtoull(arena_line + strlen(arena_prefix), &arena_end, 10);
    CHECK(arena_needed > 0 && *arena_end == '\n', "the arena count is exact");
    free(arena_report);
    char arena_counts[128];
    snprintf(arena_counts, sizeof(arena_counts), "%" PRIu64 " observed, %" PRIu64 " permitted",
             arena_needed, arena_needed - 1);
    purrdf_buffer_free(entailed_median_report);
    purrdf_rowcursor_free(entailed_median_rows);
    entailed_median_report = NULL;
    const uint64_t arena_limits[2] = {arena_needed - 1, arena_needed};
    for (size_t arena_case = 0; arena_case < 2; ++arena_case) {
        rc = purrdf_query_entailment_governed(
            entailed_median_dataset, "ASK { ?s ?p ?o }", NULL, "rdfs", "",
            NULL, NULL, 0, NULL, 0, NULL, NULL, &arena_limits[arena_case], NULL,
            &governors, NULL, NULL, &receipt, &entailment_outcome, &entailment_kind, NULL, NULL,
            &entailment_boolean, &entailment_evidence, &entailment_partial,
            &entailed_median_report, &error); purrdf_buffer_free(receipt); receipt = NULL;
        if (arena_case == 0) {
            CHECK(rc != PURRDF_STATUS_OK && error != NULL &&
                      entailed_median_report == NULL,
                  "term-arena refusal returns no closure report");
            CHECK(strstr(purrdf_error_message(error), "term arena bytes limit:") != NULL &&
                      strstr(purrdf_error_message(error), arena_counts) != NULL &&
                      strstr(purrdf_error_message(error), "purrdf_query_entailment_governed's max_term_arena_bytes") != NULL,
                  "term-arena refusal preserves counts and names the actual C parameter");
            purrdf_error_free(error);
            error = NULL;
        } else {
            CHECK(rc == PURRDF_STATUS_OK && error == NULL && entailment_boolean == 1,
                  "raising the actual C arena parameter completes the same query");
            purrdf_buffer_free(entailed_median_report);
            entailed_median_report = NULL;
        }
    }
    purrdf_dataset_free(entailed_median_dataset);

    /* C cancellation is a shareable monotone handle. */
    PurrdfCancellation *cancellation = NULL;
    uint8_t cancelled = 0;
    CHECK(purrdf_cancellation_new(&cancellation) == PURRDF_STATUS_OK &&
              cancellation != NULL,
          "cancellation new");
    CHECK(purrdf_cancellation_cancel(cancellation) == PURRDF_STATUS_OK,
          "cancellation cancel");
    CHECK(purrdf_cancellation_is_cancelled(cancellation, &cancelled) ==
                  PURRDF_STATUS_OK &&
              cancelled == 1,
          "cancellation latch");
    purrdf_cancellation_free(cancellation);

    /* Governed UPDATE publishes all or nothing. Zero fuel must preserve the same
     * dataset contents and report exhaustion through the shared evidence carrier. */
    CHECK(purrdf_query_governors_init(&governors) == PURRDF_STATUS_OK,
          "update governor initializer");
    governors.enabled = PURRDF_GOVERNOR_FLAG_FUEL;
    governors.fuel = 0;
    int32_t update_outcome = -1;
    PurrdfGovernorEvidence update_evidence;
    rc = purrdf_update_governed(
        dataset,
        "INSERT DATA { <http://new> <http://predicate> <http://value> }", NULL,
        NULL, PURRDF_GRAPH_EXISTENCE_IMPLICIT, &governors, NULL, NULL, &receipt, &update_outcome, &update_evidence, &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && error == NULL, "governed update outcome");
    CHECK(update_outcome == PURRDF_UPDATE_OUTCOME_KIND_BUDGET_EXHAUSTED,
          "governed update is typed exhaustion");
    CHECK(update_evidence.trip.dimension == PURRDF_RESOURCE_DIMENSION_FUEL,
          "governed update carries fuel evidence");
    size_t after_update_count = 0;
    CHECK(purrdf_dataset_quad_count(dataset, &after_update_count) ==
                  PURRDF_STATUS_OK &&
              after_update_count == 1,
          "exhausted update applied no mutation");

    /* Supplied coordinates cross the actual linked UPDATE ABI. */
    PurrdfDataset *coordinate_dataset = NULL;
    CHECK(purrdf_parse((const uint8_t *)"", 0, "text/turtle", NULL, NULL, NULL, 0,
                      &coordinate_dataset, &error) == PURRDF_STATUS_OK,
          "empty coordinate dataset");
    CHECK(purrdf_query_governors_init(&governors) == PURRDF_STATUS_OK,
          "coordinate governor initializer");
    rc = purrdf_update_governed(coordinate_dataset,
        "INSERT { <urn:s> <urn:clock> ?clock; <urn:random> ?random } "
        "WHERE { BIND(NOW() AS ?clock) BIND(RAND() AS ?random) }",
        NULL, NULL, PURRDF_GRAPH_EXISTENCE_IMPLICIT, &governors,
        query_now, &query_seed, &receipt, &update_outcome, &update_evidence, &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && error == NULL &&
              update_outcome == PURRDF_UPDATE_OUTCOME_KIND_APPLIED,
          "supplied UPDATE coordinates apply");
    PurrdfBuffer *coordinate_json = NULL;
    rc = purrdf_query_json(coordinate_dataset,
        "SELECT ?clock ?random WHERE { "
        "<urn:s> <urn:clock> ?clock; <urn:random> ?random FILTER(?random = RAND()) }",
        NULL, NULL, NULL, NULL, &query_seed, &receipt, &coordinate_json, &error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_OK && coordinate_json != NULL,
          "read inserted coordinate values");
    const uint8_t *coordinate_bytes = NULL;
    size_t coordinate_len = 0;
    purrdf_buffer_data(coordinate_json, &coordinate_bytes, &coordinate_len);
    CHECK(contains_bytes(coordinate_bytes, coordinate_len, query_now),
          "UPDATE time and seed cross the linked C boundary");
    purrdf_buffer_free(coordinate_json);
    purrdf_dataset_free(coordinate_dataset);

    /* Every rule coordinate prototype is exercised through the linked library. */
    const char *coordinate_shapes =
        "@prefix sh: <http://www.w3.org/ns/shacl#> . "
        "@prefix ex: <http://example.org/> . "
        "ex:S a sh:NodeShape; sh:targetNode ex:s; sh:rule [ a sh:SPARQLRule; "
        "sh:runOnce true; sh:construct \"\"\"CONSTRUCT { "
        "<http://example.org/s> <http://example.org/time> ?t; "
        "<http://example.org/id> ?u } WHERE { BIND(NOW() AS ?t) "
        "BIND(UUID() AS ?u) }\"\"\" ] .";
    const char *coordinate_srl =
        "PREFIX : <http://example.org/> RULE { :s :time ?t; :id ?u } "
        "WHERE { SET(?t := NOW()) SET(?u := UUID()) }";
    for (int entry = 0; entry < 4; ++entry) {
        PurrdfBuffer *rule_result = NULL;
        PurrdfBuffer *rule_proof = NULL;
        PurrdfBuffer *rule_diagnostics = NULL;
        if (entry == 0) {
            rc = purrdf_shacl_entail_to_ntriples(coordinate_shapes, NULL, NULL, "",
                NULL, NULL, 0, NULL, NULL, NULL, NULL, query_now, &query_seed, &receipt,
                &rule_result, &rule_diagnostics, "unlimited", NULL, &canonical_evidence, &error); purrdf_buffer_free(receipt); receipt = NULL;
            CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
                  "purrdf_shacl_entail_to_ntriples canonical receipt ownership");
        } else if (entry == 1) {
            rc = purrdf_shacl_entail_to_ntriples_xpath_regex(coordinate_shapes,
                NULL, NULL, "", NULL, NULL, 0, NULL, NULL, NULL, NULL,
                "xpath-3.1-2017-03-21", query_now, &query_seed, &receipt,
                &rule_result, &rule_diagnostics, "unlimited", NULL, &canonical_evidence, &error); purrdf_buffer_free(receipt); receipt = NULL;
            CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
                  "purrdf_shacl_entail_to_ntriples_xpath_regex canonical receipt ownership");
        } else if (entry == 2) {
            rc = purrdf_shacl_apply_rules("", coordinate_shapes, NULL, NULL, NULL,
                NULL, NULL, NULL, NULL, NULL, NULL, NULL, 0, query_now, &query_seed, &receipt,
                &rule_result, &rule_proof, &rule_diagnostics, &error); purrdf_buffer_free(receipt); receipt = NULL;
        } else {
            rc = purrdf_shacl_apply_rules_xpath_regex("", NULL, NULL, NULL,
                coordinate_srl, NULL, NULL, NULL, NULL, NULL, NULL, NULL, 0,
                "xpath-3.1-2017-03-21", query_now, &query_seed, &receipt,
                &rule_result, &rule_proof, &rule_diagnostics, &error); purrdf_buffer_free(receipt); receipt = NULL;
        }
        CHECK(rc == PURRDF_STATUS_OK && error == NULL,
              "supplied coordinates cross each linked rule entry");
        const uint8_t *rule_bytes = NULL;
        size_t rule_len = 0;
        CHECK(purrdf_buffer_data(rule_result, &rule_bytes, &rule_len) == PURRDF_STATUS_OK,
              "read coordinate rule result");
        CHECK(contains_bytes(rule_bytes, rule_len, query_now) &&
                  contains_bytes(rule_bytes, rule_len, "urn:uuid:"),
              "rule outputs retain exact time and generated values");
        purrdf_buffer_free(rule_result);
        purrdf_buffer_free(rule_proof);
        purrdf_buffer_free(rule_diagnostics);
    }

    /* All three governed UPDATE doors carry the explicit graph lifetime. These calls
     * compile against the generated public header and use the shared library. */
    const char *lifetime_document =
        "<http://example.org/s> <http://example.org/p> <http://example.org/o> <http://example.org/g> .";
    const int32_t lifetime_modes[] = {
        PURRDF_GRAPH_EXISTENCE_REMEMBER_EMPTY, PURRDF_GRAPH_EXISTENCE_IMPLICIT
    };
    CHECK(purrdf_query_governors_init(&governors) == PURRDF_STATUS_OK,
          "lifetime governor initializer");
    for (size_t mode_index = 0; mode_index < 2; ++mode_index) {
        for (int entry = 0; entry < 3; ++entry) {
            PurrdfDataset *lifetime_dataset = NULL;
            CHECK(purrdf_parse((const uint8_t *)lifetime_document,
                               strlen(lifetime_document), "application/n-quads",
                               NULL, NULL, NULL, 0, &lifetime_dataset, &error) == PURRDF_STATUS_OK,
                  "lifetime source");
            PurrdfGraph *branch = NULL;
            CHECK(purrdf_graph_from_dataset(lifetime_dataset, -1, &branch) ==
                      PURRDF_STATUS_INVALID_ARGUMENT && branch == NULL,
                  "invalid graph selector publishes no branch");
            CHECK(purrdf_graph_from_dataset(lifetime_dataset,
                                           lifetime_modes[mode_index], &branch) ==
                      PURRDF_STATUS_OK && branch != NULL,
                  "explicit graph selector constructs branch");
            purrdf_graph_free(branch);
            update_outcome = -1;
            if (entry == 2) {
                rc = purrdf_update_governed_with_geo(
                    NULL, lifetime_dataset, "CLEAR GRAPH <http://example.org/g>",
                    NULL, NULL, "xpath-3.1-2017-03-21", lifetime_modes[mode_index],
                    &governors, NULL, NULL, &receipt, &update_outcome, &update_evidence, &error); purrdf_buffer_free(receipt); receipt = NULL;
            } else if (entry == 1) {
                rc = purrdf_update_governed_xpath_regex(
                    lifetime_dataset, "CLEAR GRAPH <http://example.org/g>",
                    NULL, NULL, "xpath-3.1-2017-03-21", lifetime_modes[mode_index],
                    &governors, NULL, NULL, &receipt, &update_outcome, &update_evidence, &error); purrdf_buffer_free(receipt); receipt = NULL;
            } else {
                rc = purrdf_update_governed(
                    lifetime_dataset, "CLEAR GRAPH <http://example.org/g>",
                    NULL, NULL, lifetime_modes[mode_index], &governors, NULL, NULL, &receipt,
                    &update_outcome, &update_evidence, &error); purrdf_buffer_free(receipt); receipt = NULL;
            }
            CHECK(rc == PURRDF_STATUS_OK && error == NULL &&
                      update_outcome == PURRDF_UPDATE_OUTCOME_KIND_APPLIED,
                  "selected lifetime CLEAR applied");
            PurrdfCapabilities lifetime_caps;
            CHECK(purrdf_capabilities(lifetime_dataset, &lifetime_caps) == PURRDF_STATUS_OK &&
                      lifetime_caps.named_graphs == (mode_index == 0),
                  "remembered CLEAR retains slot and explicit implicit removes it");
            PurrdfGovernorEvidence evidence_before = update_evidence;
            update_outcome = -1;
            if (entry == 2) {
                rc = purrdf_update_governed_with_geo(
                    NULL, lifetime_dataset, "DELETE WHERE {", NULL, NULL,
                    "xpath-3.1-2017-03-21", 2, &governors, NULL, NULL, &receipt,
                    &update_outcome, &update_evidence, &error); purrdf_buffer_free(receipt); receipt = NULL;
            } else if (entry == 1) {
                rc = purrdf_update_governed_xpath_regex(
                    lifetime_dataset, "DELETE WHERE {", NULL, NULL,
                    "xpath-3.1-2017-03-21", 2, &governors, NULL, NULL, &receipt,
                    &update_outcome, &update_evidence, &error); purrdf_buffer_free(receipt); receipt = NULL;
            } else {
                rc = purrdf_update_governed(
                    lifetime_dataset, "DELETE WHERE {", NULL, NULL, 2,
                    &governors, NULL, NULL, &receipt, &update_outcome, &update_evidence, &error); purrdf_buffer_free(receipt); receipt = NULL;
            }
            CHECK(rc == PURRDF_STATUS_INVALID_ARGUMENT && error != NULL &&
                      update_outcome == -1 &&
                      update_evidence.consumed.fuel == evidence_before.consumed.fuel &&
                      update_evidence.trip.kind == evidence_before.trip.kind,
                  "invalid UPDATE selector precedes parse and preserves outputs");
            purrdf_error_free(error);
            error = NULL;
            CHECK(purrdf_capabilities(lifetime_dataset, &lifetime_caps) == PURRDF_STATUS_OK &&
                      lifetime_caps.named_graphs == (mode_index == 0),
                  "invalid UPDATE selector preserves slots");
            purrdf_dataset_free(lifetime_dataset);
        }
    }

    /* error path: malformed input produces a readable error, no abort */
    const char *bad = "<http://a> <http://b> @@@";
    PurrdfDataset *bad_dataset = NULL;
    PurrdfError *bad_error = NULL;
    rc = purrdf_parse((const uint8_t *)bad, strlen(bad), "text/turtle", NULL, NULL, NULL, 0,
                      &bad_dataset, &bad_error);
    CHECK(rc == PURRDF_STATUS_PARSE_ERROR, "malformed parse error");
    CHECK(bad_dataset == NULL && bad_error != NULL, "error set");
    CHECK(purrdf_error_message(bad_error) != NULL, "error message present");
    CHECK(purrdf_error_presentation_json(bad_error) != NULL,
          "diagnostic JSON record present");
    CHECK(strstr(purrdf_error_presentation_json(bad_error),
                 "purrdf-diagnostic-v1") != NULL,
          "diagnostic JSON record schema");
    purrdf_error_free(bad_error);
    CHECK(purrdf_error_presentation_json(NULL) == NULL,
          "null error has no diagnostic record");

    const char *bad_iri = "<http://example.org/%zz> <http://example.org/p> <http://example.org/o> .";
    bad_error = NULL;
    rc = purrdf_parse((const uint8_t *)bad_iri, strlen(bad_iri), "application/n-triples",
                      NULL, NULL, NULL, 0, &bad_dataset, &bad_error);
    CHECK(rc == PURRDF_STATUS_PARSE_ERROR && bad_error != NULL,
          "IRI producer refuses invalid percent escape");
    const char *iri_record = purrdf_error_presentation_json(bad_error);
    CHECK(iri_record != NULL && strstr(iri_record, "iri-bad-percent-encoding") != NULL,
          "IRI producer retains structured message identity");
    CHECK(strstr(iri_record, "\"offset\":{\"kind\":\"unsigned\"") != NULL,
          "IRI producer retains typed offset without parsing English");
    purrdf_error_free(bad_error);

    /* SPARQL parse refusals carry the parser's typed condition: a stable
     * sparql-parse-* identity, the byte offset as a typed unsigned integer, and an
     * IRI refusal's purrdf-iri condition as nested typed detail. */
    int32_t parse_kind = -1;
    PurrdfRowCursor *parse_rows = NULL;
    PurrdfDataset *parse_graph = NULL;
    uint8_t parse_boolean = 0;
    bad_error = NULL;
    rc = purrdf_query(dataset, "ASK {", NULL, NULL, NULL, &receipt, &parse_kind, &parse_rows,
                      &parse_graph, &parse_boolean, &bad_error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_QUERY_ERROR && bad_error != NULL,
          "malformed query refused");
    const char *query_record = purrdf_error_presentation_json(bad_error);
    CHECK(query_record != NULL &&
              strstr(query_record, "\"messageId\":\"sparql-parse-syntax\"") != NULL,
          "query refusal carries sparql-parse-syntax");
    CHECK(strstr(query_record, "\"at\":{\"kind\":\"unsigned\",\"value\":\"5\"}") != NULL,
          "query refusal carries a typed unsigned at");
    purrdf_error_free(bad_error);

    bad_error = NULL;
    rc = purrdf_query(dataset, "SELECT * WHERE { <http://example.org/%zz> ?p ?o }",
                      NULL, NULL, NULL, &receipt, &parse_kind, &parse_rows, &parse_graph, &parse_boolean,
                      &bad_error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_QUERY_ERROR && bad_error != NULL,
          "query with a malformed IRI refused");
    query_record = purrdf_error_presentation_json(bad_error);
    CHECK(query_record != NULL &&
              strstr(query_record, "\"messageId\":\"sparql-parse-iri\"") != NULL &&
              strstr(query_record, "\"messageId\":\"iri-bad-percent-encoding\"") != NULL,
          "IRI refusal carries sparql-parse-iri with the typed IRI cause");
    CHECK(strstr(query_record, "\"offset\":{\"kind\":\"unsigned\",\"value\":\"19\"}") != NULL,
          "IRI cause carries a typed unsigned offset");
    purrdf_error_free(bad_error);

    CHECK(purrdf_query_governors_init(&governors) == PURRDF_STATUS_OK,
          "parse-refusal governor initializer");
    int32_t parse_outcome = -1;
    PurrdfGovernorEvidence parse_evidence;
    bad_error = NULL;
    rc = purrdf_update_governed(dataset, "DELETE WHERE {", NULL, NULL, PURRDF_GRAPH_EXISTENCE_IMPLICIT, &governors, NULL, NULL, &receipt,
                                &parse_outcome, &parse_evidence, &bad_error); purrdf_buffer_free(receipt); receipt = NULL;
    CHECK(rc == PURRDF_STATUS_QUERY_ERROR && bad_error != NULL,
          "malformed governed update refused");
    const char *update_record = purrdf_error_presentation_json(bad_error);
    CHECK(update_record != NULL &&
              strstr(update_record, "\"messageId\":\"sparql-parse-syntax\"") != NULL,
          "update refusal carries sparql-parse-syntax");
    CHECK(strstr(update_record, "\"at\":{\"kind\":\"unsigned\",\"value\":\"14\"}") != NULL,
          "update refusal carries a typed unsigned at");
    purrdf_error_free(bad_error);

    /* ── entailment: the tri-host golden vector, and the reasoning services ── */
    int golden_cases = check_golden_vector(argv[3]);
    CHECK(golden_cases > 0, "the committed entailment golden vector runs through the C ABI");
    printf("entailment golden vector: %d case(s) matched through the C ABI\n",
           golden_cases);

    /* the rule inventories: the specification's counts, which do not move */
    PurrdfBuffer *rule_table = NULL;
    rc = purrdf_entail_rules("owl-rl", &rule_table, &error);
    CHECK(rc == PURRDF_STATUS_OK && rule_table != NULL, "entail_rules(owl-rl)");
    const uint8_t *rule_bytes = NULL;
    size_t rule_len = 0;
    purrdf_buffer_data(rule_table, &rule_bytes, &rule_len);
    CHECK(rule_len > 0, "the OWL 2 RL rule table is not empty");
    purrdf_buffer_free(rule_table);

    /* what this build fires BEYOND that table — a third, disjoint inventory. The
     * exact bytes, not merely non-emptiness: a caller filtering for strictly
     * normative conclusions has to be able to read the name. */
    PurrdfBuffer *added = NULL;
    /* The conclusion-directed services, with the caller's `owl:imports` table —
       the parameter that makes a premise naming another ontology answerable here
       at all. */
    CHECK(check_vendored_imports(argv[4], argv[5], argv[6]) == 0,
          "webont-imports-011 answers from its own premise, owl:imports intact");
    printf("webont-imports-011: entailed through the C ABI with its support "
           "ontology supplied\n");

    rc = purrdf_entail_extensions("owl-rl", &added, &error);
    CHECK(rc == PURRDF_STATUS_OK && added != NULL, "entail_extensions(owl-rl)");
    const uint8_t *added_bytes = NULL;
    size_t added_len = 0;
    purrdf_buffer_data(added, &added_bytes, &added_len);
    CHECK(added_len == strlen("ext-eq-diff-sym\n") &&
              memcmp(added_bytes, "ext-eq-diff-sym\n", added_len) == 0,
          "the OWL 2 RL lane's one extension is named");
    printf("entail_extensions(owl-rl): %.*s", (int)added_len, (const char *)added_bytes);
    purrdf_buffer_free(added);

    /* and a lane with nothing added to it is EMPTY, not absent */
    PurrdfBuffer *none = NULL;
    rc = purrdf_entail_extensions("rdfs", &none, &error);
    CHECK(rc == PURRDF_STATUS_OK && none != NULL, "entail_extensions(rdfs)");
    const uint8_t *none_bytes = NULL;
    size_t none_len = 0;
    purrdf_buffer_data(none, &none_bytes, &none_len);
    CHECK(none_len == 0, "RDFS has had no extension taken for it");
    purrdf_buffer_free(none);

    /* the OWL 2 Direct-Semantics services: an answer AND its certificate.
     * `A ⊑ B ⊑ C` with one instance of `A` — enough to entail `A ⊑ C`, which is
     * asserted nowhere. */
    const char *taxonomy =
        "<http://example.org/A> "
        "<http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://example.org/B> .\n"
        "<http://example.org/B> "
        "<http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://example.org/C> .\n"
        "<http://example.org/x> "
        "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/A> .\n";
    const char *chain_axiom =
        "<http://example.org/A> "
        "<http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://example.org/C> .\n";

    PurrdfBuffer *answer = NULL;
    PurrdfBuffer *certificate = NULL;
    const uint8_t *abytes = NULL;
    size_t alen = 0;
    const uint8_t *cbytes = NULL;
    size_t clen = 0;

    rc = purrdf_entail_consistency(taxonomy, NULL, NULL, 0, NULL, 0, 0, 0, &answer,
                                   &certificate, "unlimited", NULL, &canonical_evidence, &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_entail_consistency canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK && answer != NULL && certificate != NULL,
          "entail_consistency");
    purrdf_buffer_data(answer, &abytes, &alen);
    CHECK(alen == strlen("consistency true\n") &&
              memcmp(abytes, "consistency true\n", alen) == 0,
          "the taxonomy has a model");
    purrdf_buffer_data(certificate, &cbytes, &clen);
    CHECK(clen > 0 && memcmp(cbytes, "purrdf-dl-certificate 1\n",
                             strlen("purrdf-dl-certificate 1\n")) == 0,
          "the DL certificate is not the chase report");
    purrdf_buffer_free(certificate);
    purrdf_buffer_free(answer);

    rc = purrdf_entail_entails(taxonomy, chain_axiom, 0, 0, &answer, &certificate, "unlimited", NULL, &canonical_evidence, &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_entail_entails canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK, "entail_entails");
    purrdf_buffer_data(answer, &abytes, &alen);
    CHECK(alen > strlen("entails true\n") &&
              memcmp(abytes, "entails true\n", strlen("entails true\n")) == 0,
          "the chain entails A subClassOf C");
    purrdf_buffer_free(certificate);
    purrdf_buffer_free(answer);

    /* a narrowed step cap answers `unknown`, never `false`: the third
     * completeness state, reachable through the C ABI. */
    rc = purrdf_entail_entails(taxonomy, chain_axiom, 1, 0, &answer, &certificate, "unlimited", NULL, &canonical_evidence,
                               &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_entail_entails canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK, "entail_entails under a narrowed cap");
    purrdf_buffer_data(answer, &abytes, &alen);
    CHECK(alen > strlen("entails unknown\n") &&
              memcmp(abytes, "entails unknown\n", strlen("entails unknown\n")) == 0,
          "an exhausted search is unknown, not false");
    purrdf_buffer_data(certificate, &cbytes, &clen);
    CHECK(contains_bytes(cbytes, clen, "completeness budget-exhausted\n"),
          "the certificate says the budget ran out");
    purrdf_buffer_free(certificate);
    purrdf_buffer_free(answer);

    /* the SECOND cap, narrowed the same way. A round is a pass rather than a
     * unit of cost, so this one bounds the work done inside a round — and it
     * reaches the same three-valued answer through the C ABI. */
    rc = purrdf_entail_entails(taxonomy, chain_axiom, 0, 1, &answer, &certificate, "unlimited", NULL, &canonical_evidence,
                               &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_entail_entails canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK, "entail_entails under a narrowed work cap");
    purrdf_buffer_data(answer, &abytes, &alen);
    CHECK(alen > strlen("entails unknown\n") &&
              memcmp(abytes, "entails unknown\n", strlen("entails unknown\n")) == 0,
          "a work-exhausted search is unknown, not false");
    purrdf_buffer_data(certificate, &cbytes, &clen);
    CHECK(contains_bytes(cbytes, clen, "completeness budget-exhausted\n") &&
              contains_bytes(cbytes, clen, "work-budget 1\n"),
          "the certificate reports the narrowed WORK budget it ran under");
    purrdf_buffer_free(certificate);
    purrdf_buffer_free(answer);

    rc = purrdf_entail_classify(taxonomy, 0, 0, &answer, &certificate, "unlimited", NULL, &canonical_evidence, &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_entail_classify canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK, "entail_classify");
    purrdf_buffer_data(answer, &abytes, &alen);
    CHECK(contains_bytes(abytes, alen, "subclass <http://example.org/A> <http://example.org/C>\n"),
          "classification derives the transitive subsumption");
    purrdf_buffer_free(certificate);
    purrdf_buffer_free(answer);

    rc = purrdf_entail_realize(taxonomy, 0, 0, &answer, &certificate, "unlimited", NULL, &canonical_evidence, &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_entail_realize canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK, "entail_realize");
    purrdf_buffer_free(certificate);
    purrdf_buffer_free(answer);

    rc = purrdf_entail_instances(taxonomy, "<http://example.org/C>", 0, 0, &answer,
                                 &certificate, "unlimited", NULL, &canonical_evidence, &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_entail_instances canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK, "entail_instances");
    purrdf_buffer_data(answer, &abytes, &alen);
    CHECK(alen == strlen("instance <http://example.org/x>\n") &&
              memcmp(abytes, "instance <http://example.org/x>\n", alen) == 0,
          "instance retrieval reaches through the hierarchy");
    purrdf_buffer_free(certificate);
    purrdf_buffer_free(answer);

    rc = purrdf_entail_profile(taxonomy, &answer, &certificate, &error);
    CHECK(rc == PURRDF_STATUS_OK, "entail_profile");
    purrdf_buffer_data(answer, &abytes, &alen);
    CHECK(memcmp(abytes, "certified EL\n", strlen("certified EL\n")) == 0,
          "a bare sub-class taxonomy is in every profile, most restrictive first");
    purrdf_buffer_data(certificate, &cbytes, &clen);
    CHECK(contains_bytes(cbytes, clen, "one-directional true\n"),
          "a certification proves membership; a violation does not disprove it");
    purrdf_buffer_free(certificate);
    purrdf_buffer_free(answer);

    rc = purrdf_entail_extract_module(taxonomy, "<http://example.org/A>\n", "bot",
                                      &answer, &certificate, "unlimited", NULL, &canonical_evidence, &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_entail_extract_module canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK, "entail_extract_module");
    purrdf_buffer_data(certificate, &cbytes, &clen);
    CHECK(contains_bytes(cbytes, clen, "method BOT\n"),
          "the extraction names the locality notion it used");
    purrdf_buffer_free(certificate);
    purrdf_buffer_free(answer);

    rc = purrdf_entail_justify(taxonomy, chain_axiom, &answer, &certificate, "unlimited", NULL, &canonical_evidence, &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_entail_justify canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK, "entail_justify");
    purrdf_buffer_data(certificate, &cbytes, &clen);
    CHECK(contains_bytes(cbytes, clen, "sufficient true\n") &&
              contains_bytes(cbytes, clen, "minimal true\n"),
          "the justification re-decides both halves of its claim");
    purrdf_buffer_free(certificate);
    purrdf_buffer_free(answer);

    rc = purrdf_entail_explain_conclusion(
        taxonomy, "owl-rl",
        "<http://example.org/x> "
        "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/C> .\n",
        &answer, &certificate, &error);
    CHECK(rc == PURRDF_STATUS_OK, "entail_explain_conclusion");
    purrdf_buffer_data(certificate, &cbytes, &clen);
    CHECK(contains_bytes(cbytes, clen, "checked true\n"),
          "the proof term re-derives against the clause program");
    purrdf_buffer_free(certificate);
    purrdf_buffer_free(answer);

    /* the refusal path: neither out-param is written, so nothing is leaked */
    PurrdfError *dl_error = NULL;
    answer = NULL;
    certificate = NULL;
    rc = purrdf_entail_instances(taxonomy, "not a term", 0, 0, &answer, &certificate, "unlimited", NULL, &canonical_evidence,
                                 &dl_error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, dl_error) == 0,
          "purrdf_entail_instances canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_PARSE_ERROR, "a malformed class term is refused");
    CHECK(answer == NULL && certificate == NULL, "a failing DL call frees nothing");
    CHECK(dl_error != NULL && purrdf_error_message(dl_error) != NULL,
          "the refusal carries a message");
    purrdf_error_free(dl_error);

    /* ── the reasoning session ────────────────────────────────────────────
       The one-shot calls above each parse and reverse-map the ontology again.
       A session holds it. What is checked here is that the C surface REACHES
       the session at all — the six services were briefly generated by a Rust
       macro, which compiled and exported from the cdylib while the header check, which
       reads items and not expansions, did not see them, so the code below would not have linked. */
    PurrdfReasoner *session = NULL;
    rc = purrdf_reasoner_open(taxonomy, 0, 0, &session, &error);
    CHECK(rc == PURRDF_STATUS_OK && session != NULL, "reasoner_open");

    /* Every service, through the handle, reusing ONE session: `instances` and
       `entails` mutate the shared knowledge base, so a later call answering
       differently would be state leaking between questions. */
    PurrdfBuffer *s_answer = NULL;
    PurrdfBuffer *s_cert = NULL;

    rc = purrdf_reasoner_consistency(session, &s_answer, &s_cert, "unlimited", NULL, &canonical_evidence, &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_reasoner_consistency canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK, "reasoner_consistency");
    purrdf_buffer_data(s_answer, &cbytes, &clen);
    CHECK(contains_bytes(cbytes, clen, "consistency true"), "the session decides");
    purrdf_buffer_free(s_answer);
    purrdf_buffer_free(s_cert);

    rc = purrdf_reasoner_classify(session, &s_answer, &s_cert, "unlimited", NULL, &canonical_evidence, &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_reasoner_classify canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK, "reasoner_classify");
    purrdf_buffer_free(s_answer);
    purrdf_buffer_free(s_cert);

    rc = purrdf_reasoner_realize(session, &s_answer, &s_cert, "unlimited", NULL, &canonical_evidence, &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_reasoner_realize canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK, "reasoner_realize");
    purrdf_buffer_free(s_answer);
    purrdf_buffer_free(s_cert);

    rc = purrdf_reasoner_instances(session, "<http://example.org/C>", &s_answer,
                                   &s_cert, "unlimited", NULL, &canonical_evidence, &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_reasoner_instances canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK, "reasoner_instances");
    purrdf_buffer_free(s_answer);
    purrdf_buffer_free(s_cert);

    rc = purrdf_reasoner_entails(session,
        "<http://example.org/A> "
        "<http://www.w3.org/2000/01/rdf-schema#subClassOf> "
        "<http://example.org/C> .\n",
        &s_answer, &s_cert, "unlimited", NULL, &canonical_evidence, &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_reasoner_entails canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK, "reasoner_entails");
    purrdf_buffer_free(s_answer);
    purrdf_buffer_free(s_cert);

    rc = purrdf_reasoner_profile(session, &s_answer, &s_cert, &error);
    CHECK(rc == PURRDF_STATUS_OK, "reasoner_profile");
    purrdf_buffer_free(s_answer);
    purrdf_buffer_free(s_cert);

    rc = purrdf_reasoner_extract_module(session, "<http://example.org/C>", "star",
                                        &s_answer, &s_cert, "unlimited", NULL, &canonical_evidence, &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_reasoner_extract_module canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK, "reasoner_extract_module");
    purrdf_buffer_free(s_answer);
    purrdf_buffer_free(s_cert);

    /* The SAME question the first call answered, now after six siblings ran on
       this handle: the session must still say `consistency true`. */
    rc = purrdf_reasoner_consistency(session, &s_answer, &s_cert, "unlimited", NULL, &canonical_evidence, &error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, error) == 0,
          "purrdf_reasoner_consistency canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_OK, "reasoner_consistency after siblings");
    purrdf_buffer_data(s_answer, &cbytes, &clen);
    CHECK(contains_bytes(cbytes, clen, "consistency true"),
          "a reused session does not change its answer");
    purrdf_buffer_free(s_answer);
    purrdf_buffer_free(s_cert);

    /* The refusal path through the handle writes neither out-param. */
    PurrdfError *sess_error = NULL;
    s_answer = NULL;
    s_cert = NULL;
    rc = purrdf_reasoner_instances(session, "not a term", &s_answer, &s_cert, "unlimited", NULL, &canonical_evidence,
                                   &sess_error);
    CHECK(consume_canonicalization(rc, &canonical_evidence, sess_error) == 0,
          "purrdf_reasoner_instances canonical receipt ownership");
    CHECK(rc == PURRDF_STATUS_PARSE_ERROR, "the session refuses a malformed term");
    CHECK(s_answer == NULL && s_cert == NULL, "a failing session call frees nothing");
    purrdf_error_free(sess_error);

    purrdf_reasoner_free(session);
    purrdf_reasoner_free(NULL); /* documented no-op */

    CHECK(check_shapes_graph_iri() == 0, "the shapes-graph IRI");
    CHECK(check_srl_rules() == 0, "the check-only SPARQL 1.2 RL entry point");
    CHECK(check_xpath_regex() == 0, "the dated regular-expression laws");
    CHECK(check_shacl_law() == 0, "the dated SHACL laws");
    CHECK(check_xsd_exact_numerics(dataset) == 0, "the exact XSD value space");
    CHECK(check_division_policy(dataset) == 0, "the division policy and expression errors");

    purrdf_dataset_free(dataset);
    printf("C smoke OK\n");
    return 0;
}
