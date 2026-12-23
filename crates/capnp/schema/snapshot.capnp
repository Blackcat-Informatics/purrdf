# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
@0x9397bc8f4bdd7ea0;

# One complete PurRDF pack. The pack selects its own identity algorithm.
struct Snapshot {
  version @0 :UInt16; # Set to one after writing the payload.
  pack @1 :Data;
}
