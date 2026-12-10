// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A scope carried through `DatasetImporter` into a fresh builder writes the
//! bytes a consumer archives. Generation 1 canonicalizes term order, so it writes
//! the bytes of the dataset the scope came from. Generation 2 writes terms in the
//! dictionary's arrival order, which the import fixes by the order it visits
//! rows, so two imports of one scope write the same segment.

use purrdf_rdf::RdfLookaside;
use purrdf_rdf::gts::read_gts_dataset;
use purrdf_rdf::gts_write::{to_gts, to_gts_v2};

#[path = "support/archive_scope.rs"]
mod fixture;

#[test]
fn an_imported_scope_writes_a_stable_segment_in_both_generations() {
    let source = fixture::scope(fixture::RECORDS, 12);
    let imported = fixture::import(&source);
    assert_eq!(imported.quad_count(), source.quad_count());
    let lookaside = RdfLookaside::default();
    assert_eq!(
        to_gts(&imported, &lookaside, "purrdf").expect("imported scope writes generation 1"),
        to_gts(&source, &lookaside, "purrdf").expect("source writes generation 1"),
    );
    let segment = to_gts_v2(&imported).expect("imported scope writes generation 2");
    assert_eq!(
        segment,
        to_gts_v2(&fixture::import(&source)).expect("a second import writes generation 2"),
    );
    let read = read_gts_dataset(&segment).expect("the segment reads back");
    assert_eq!(read.quad_count(), source.quad_count());
}
