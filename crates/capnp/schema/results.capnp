# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

@0xcb3386e2f15874a9;

using Terms = import "terms.capnp";
using Rdf = import "rdf.capnp";

struct Page {
  # Set to one only after completing the page.
  version @0 :UInt16;
  # The caller's position in a page sequence, not query completion evidence.
  ordinal @1 :UInt64;
  terms @2 :List(Terms.Term);
  completion @3 :Completion;
  union {
    unset @4 :Void;
    select @5 :Solutions;
    ask @6 :Ask;
    graph @7 :List(GraphItem);
  }
}

struct Ask {
  union {
    unset @0 :Void;
    value @1 :Bool;
    absent @2 :Void;
  }
}

struct Solutions {
  variables @0 :List(Text);
  rows @1 :List(Solution);
  auxiliary @2 :List(GraphItem);
}

struct Solution {
  # One cell per projected column, in projection order.
  # Zero denotes an unbound cell, never a term row.
  cells @0 :List(UInt32);
}

enum Membership {
  primary @0;
  auxiliary @1;
}

struct GraphItem {
  membership @0 :Membership;
  union {
    unset @1 :Void;
    asserted @2 :Rdf.Statement;
    reifier @3 :Rdf.Reifier;
    annotation @4 :Rdf.Statement;
    namedGraph @5 :UInt32;
  }
}

struct Completion {
  union {
    unset @0 :Void;
    continued @1 :Void;
    complete @2 :Void;
    consumerStopped @3 :Void;
    truncated @4 :Truncation;
  }
}

struct Truncation {
  cause @0 :Trip;
  union {
    unset @1 :Void;
    certain @2 :Prefix;
    atMost @3 :Prefix;
    withheld @4 :Text;
  }
}

struct Prefix {
  # This counts rows covered by the source certificate, not rows in the page.
  rows @0 :UInt64;
  positional @1 :Bool;
}

enum Dimension {
  fuel @0;
  answerRows @1;
  intermediateCells @2;
  scratchBytes @3;
  remoteRequests @4;
  udfDepth @5;
  pages @6;
  bytes @7;
  liveBytes @8;
}

enum Stop {
  cancelled @0;
  deadline @1;
}

struct Trip {
  union {
    unset @0 :Void;
    budget @1 :Quantity;
    stopped @2 :Stop;
    refused @3 :Quantity;
  }
}

struct Quantity {
  dimension @0 :Dimension;
  limit @1 :UInt64;
  # Consumption for budget exhaustion, estimate for admission refusal.
  amount @2 :UInt64;
}
