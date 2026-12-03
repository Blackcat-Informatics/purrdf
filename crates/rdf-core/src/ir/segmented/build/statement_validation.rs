// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact certification of the persisted statement-probe directory.

use purrdf_lex::allocation::{Memory, Resident};

use super::{FixedStreamProof, Header};
use crate::RdfDataset;

use super::super::{
    SegmentedError, format,
    statement_index::{WIDTH, postings},
};

pub(super) fn validate_statement_postings(
    bytes: &[u8],
    header: &Header,
    dataset: &RdfDataset,
) -> Result<(), SegmentedError> {
    let Some(stream) = header.statement_postings else {
        return Ok(());
    };
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let expected = postings(dataset, header.first_term_index, &mut memory)?;
    let mut proof = FixedStreamProof::<WIDTH>::new(
        bytes,
        header,
        stream,
        format::STATEMENT_POSTINGS,
        [
            "statement posting block packing disagrees with RDF rows",
            "statement posting contents disagree with RDF rows",
            "statement posting count disagrees with RDF rows",
        ],
    );
    for posting in expected.iter().copied() {
        proof.check(posting.encode())?;
    }
    proof.finish()?;
    memory.release_vec(expected)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{SegmentedBuildLimits, SegmentedImage, encode_prepared_dataset};
    use super::*;
    use crate::RdfDatasetBuilder;

    fn image(version: u32) -> (Vec<u8>, std::sync::Arc<RdfDataset>) {
        let limits = SegmentedBuildLimits::new(12, 2048, 8, 512, 4)
            .unwrap()
            .with_first_term_index(41)
            .unwrap();
        let mut rows = RdfDatasetBuilder::new();
        let reifier_a = rows.intern_iri("urn:posting:reifier:a").unwrap();
        let reifier_b = rows.intern_iri("urn:posting:reifier:b").unwrap();
        let subject = rows.intern_iri("urn:posting:subject").unwrap();
        let predicate = rows.intern_iri("urn:posting:predicate").unwrap();
        let object = rows.intern_iri("urn:posting:object").unwrap();
        let graph = rows.intern_iri("urn:posting:graph").unwrap();
        let triple = rows.intern_triple(subject, predicate, object).unwrap();
        for reifier in [reifier_a, reifier_b] {
            rows.push_reifier_in_graph(reifier, triple, Some(graph))
                .unwrap();
            rows.push_annotation_in_graph(reifier, predicate, object, Some(graph))
                .unwrap();
        }
        let dataset = rows.freeze().unwrap();
        let mut resident = Resident;
        let bytes = dataset
            .with_prepared_statistics(&mut Memory::new(&mut resident), |statistics, _| {
                encode_prepared_dataset(&dataset, statistics, limits, version)
            })
            .unwrap();
        (bytes, dataset)
    }

    #[test]
    fn canonical_directory_and_profiles_without_one_are_accepted() {
        let (indexed, dataset) = image(format::INDEXED_VERSION);
        let header = Header::decode(&indexed).unwrap();
        assert!(header.statement_postings.unwrap().blocks > 1);
        validate_statement_postings(&indexed, &header, &dataset).unwrap();
        SegmentedImage::certify(indexed).unwrap();

        let limits = SegmentedBuildLimits::new(1, 1, 0, 512, 4).unwrap();
        let empty = RdfDatasetBuilder::new().freeze().unwrap();
        let mut resident = Resident;
        let empty_bytes = empty
            .with_prepared_statistics(&mut Memory::new(&mut resident), |statistics, _| {
                encode_prepared_dataset(&empty, statistics, limits, format::INDEXED_VERSION)
            })
            .unwrap();
        let empty_header = Header::decode(&empty_bytes).unwrap();
        assert_eq!(empty_header.statement_postings.unwrap().rows, 0);
        validate_statement_postings(&empty_bytes, &empty_header, &empty).unwrap();

        let (legacy, dataset) = image(format::VERSION);
        let header = Header::decode(&legacy).unwrap();
        assert_eq!(header.statement_postings, None);
        validate_statement_postings(&legacy, &header, &dataset).unwrap();
    }

    #[test]
    fn changed_duplicate_or_reordered_postings_cannot_certify() {
        let (canonical, dataset) = image(format::INDEXED_VERSION);
        let header = Header::decode(&canonical).unwrap();
        let stream = header.statement_postings.unwrap();
        let start = usize::try_from(stream.first).unwrap()
            * usize::try_from(header.block_bytes).unwrap()
            + 9;
        let refusal = SegmentedError::Corrupt("statement posting contents disagree with RDF rows");
        for offset in [0, 1, 25] {
            let mut forged = canonical.clone();
            forged[start + offset] ^= 1;
            assert_eq!(
                validate_statement_postings(&forged, &header, &dataset).unwrap_err(),
                refusal
            );
        }

        let mut duplicate = canonical.clone();
        duplicate.copy_within(start..start + WIDTH, start + WIDTH);
        assert_eq!(
            validate_statement_postings(&duplicate, &header, &dataset).unwrap_err(),
            refusal
        );

        let mut reordered = canonical;
        let second = start + WIDTH;
        for offset in 0..WIDTH {
            reordered.swap(start + offset, second + offset);
        }
        assert_eq!(
            validate_statement_postings(&reordered, &header, &dataset).unwrap_err(),
            refusal
        );
    }

    #[test]
    fn recomputed_hashes_cannot_certify_a_single_family_directory() {
        let (canonical, _) = image(format::INDEXED_VERSION);
        let certified = SegmentedImage::certify(canonical.clone()).unwrap();
        let header = Header::decode(&canonical).unwrap();
        let stream = header.statement_postings.unwrap();
        let block_bytes = usize::try_from(header.block_bytes).unwrap();
        let rows_per_block = (block_bytes - 9) / WIDTH;
        let mut forged = canonical;
        let mut remaining = usize::try_from(stream.rows).unwrap();
        for slot in stream.first..stream.first + stream.blocks {
            let page_rows = remaining.min(rows_per_block);
            let start = usize::try_from(slot).unwrap() * block_bytes + 9;
            for row in 0..page_rows {
                forged[start + row * WIDTH] = 0;
            }
            remaining -= page_rows;
        }
        assert_eq!(remaining, 0);

        let receipt = certified.receipt();
        let data_len = usize::try_from(receipt.block_count).unwrap() * block_bytes;
        let tree = super::super::make_tree(
            &forged[..data_len],
            block_bytes,
            receipt.block_count,
            receipt.leaf_count,
        )
        .unwrap();
        forged[data_len..].copy_from_slice(&tree);
        assert_eq!(
            SegmentedImage::certify(forged).unwrap_err(),
            SegmentedError::Corrupt("statement posting contents disagree with RDF rows")
        );
    }

    #[test]
    fn omitted_or_invented_postings_cannot_certify() {
        let (canonical, dataset) = image(format::INDEXED_VERSION);
        let header = Header::decode(&canonical).unwrap();
        let stream = header.statement_postings.unwrap();
        for rows in [stream.rows - 1, stream.rows + 1] {
            let mut forged = canonical.clone();
            let mut false_header = header;
            false_header.statement_postings.as_mut().unwrap().rows = rows;
            let encoded = false_header.encode();
            forged[..encoded.len()].copy_from_slice(&encoded);
            let false_header = Header::decode(&forged).unwrap();
            assert_eq!(
                validate_statement_postings(&forged, &false_header, &dataset).unwrap_err(),
                SegmentedError::Corrupt("statement posting block packing disagrees with RDF rows")
            );
        }
    }
}
