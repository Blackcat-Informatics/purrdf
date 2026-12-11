# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

@0xd86407211d08aadf;

# An application schema, independent of the portable RDF message and flat table.
struct Expression {
  union {
    absent @0 :Void;
    resource @1 :Text;
    node @2 :Anonymous;
    scalar @3 :Value;
    quoted @4 :Quotation;
  }
}

struct Anonymous {
  name @0 :Text;
  document @1 :UInt32;
}

struct Value {
  spelling @0 :Text;
  typeIri @1 :Text;
  tag @2 :Text;
  orientation @3 :Orientation;
}

enum Orientation {
  undirected @0;
  leftToRight @1;
  rightToLeft @2;
}

struct Quotation {
  source @0 :Expression;
  relation @1 :Expression;
  destination @2 :Expression;
}
