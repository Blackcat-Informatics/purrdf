# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

@0xfc500ebda5b329b9;

using Terms = import "terms.capnp";

struct Message {
  # Set this explicitly to 1. The default is not a supported version.
  version @0 :UInt16;
  union {
    unset @1 :Void;
    term @2 :TermDocument;
    dataset @3 :Dataset;
  }
}

struct TermDocument {
  terms @0 :List(Terms.Term);
  root @1 :UInt32;
}

struct Dataset {
  terms @0 :List(Terms.Term);
  asserted @1 :List(Statement);
  reifiers @2 :List(Reifier);
  annotations @3 :List(Statement);
  namedGraphs @4 :List(UInt32);
}

struct Statement {
  subject @0 :UInt32;
  predicate @1 :UInt32;
  object @2 :UInt32;
  # Zero designates the default graph, not a table row.
  graph @3 :UInt32;
}

struct Reifier {
  reifier @0 :UInt32;
  # A term-table reference to an unasserted triple term.
  target @1 :UInt32;
  graph @2 :UInt32;
}
