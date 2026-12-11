# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

@0x9756ddbe73411959;

using Rdf = import "../rdf.capnp";

# A reader-independent compatibility fixture. The original field numbers
# and types are identical to the public envelope; the extension takes only
# unused ordinals.
struct Message {
  version @0 :UInt16;
  union {
    unset @1 :Void;
    term @2 :Rdf.TermDocument;
    dataset @3 :Rdf.Dataset;
    future @4 :Void;
  }
  extra @5 :UInt32;
}
