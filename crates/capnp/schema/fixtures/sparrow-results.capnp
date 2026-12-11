# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

@0xdcc9fefce9188f9a;

# Declaration slice for the independent SparqlData framing fixture.
struct OptionalText { union { absent @0 :Void; value @1 :Text; } }
enum RdfDirection { absent @0; ltr @1; rtl @2; }
struct RdfBlank { label @0 :Text; scope @1 :UInt32; }
struct RdfLiteral { lexical @0 :Text; datatype @1 :Text; language @2 :OptionalText; direction @3 :RdfDirection; }
struct RdfTripleTerm { subject @0 :UInt32; predicate @1 :UInt32; object @2 :UInt32; }
struct RdfTermNode { union { iri @0 :Text; blank @1 :RdfBlank; literal @2 :RdfLiteral; triple @3 :RdfTripleTerm; } }
struct OptionalRdfTerm { union { unbound @0 :Void; value @1 :UInt32; } }
enum SparqlForm { select @0; ask @1; graph @2; }
struct SparqlSolution { cells @0 :List(OptionalRdfTerm); }
struct RdfQuad { subject @0 :UInt32; predicate @1 :UInt32; object @2 :UInt32; graph @3 :OptionalRdfTerm; }
struct RdfReifier { reifier @0 :UInt32; triple @1 :UInt32; graph @2 :OptionalRdfTerm; }
struct RdfAnnotation { reifier @0 :UInt32; predicate @1 :UInt32; object @2 :UInt32; graph @3 :OptionalRdfTerm; }
struct SparqlGraphItem { auxiliary @0 :Bool; union { declaration @1 :UInt32; quad @2 :RdfQuad; reifier @3 :RdfReifier; annotation @4 :RdfAnnotation; } }
struct SparqlItem { union { solution @0 :SparqlSolution; boolean @1 :Bool; graph @2 :SparqlGraphItem; } }
struct SparqlData { form @0 :SparqlForm; variables @1 :List(Text); terms @2 :List(RdfTermNode); items @3 :List(SparqlItem); }
