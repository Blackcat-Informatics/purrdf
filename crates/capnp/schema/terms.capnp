# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

@0xe5284bd3ec70e2b0;

# A term reference is a one-based row ordinal in the enclosing term table.
# It must refer to an earlier row in the table from inside a term.
struct Term {
  union {
    unset @0 :Void;
    iri @1 :Text;
    blank @2 :Blank;
    literal @3 :Literal;
    triple @4 :Triple;
  }
}

struct Blank {
  label @0 :Text;
  # A namespace local to the message, not a native blank-node scope.
  scope @1 :UInt32;
}

struct Literal {
  lexical @0 :Text;
  # The reference must resolve to an IRI.
  datatype @1 :UInt32;
  language @2 :Text;
  direction @3 :Direction;
}

enum Direction {
  none @0;
  ltr @1;
  rtl @2;
}

struct Triple {
  subject @0 :UInt32;
  predicate @1 :UInt32;
  object @2 :UInt32;
}
