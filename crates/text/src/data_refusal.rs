// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Original operands of data the text index cannot index, rank or query.
//!
//! Every refusal the index raises against its input data or its own retained
//! structure is one of these values. It travels as the typed cause of a
//! [`purrdf_sparql_eval::RetainedNativeFailure`], so a consumer reads its stable
//! code and fields through [`purrdf_hash::error::StructuredError`] and never
//! parses the human-readable message, which `Display` alone produces.

use purrdf_core::TermValue;

/// Which source text exceeded the `u32` source record space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceText {
    /// The caller's analysis input as supplied.
    Analysis,
    /// The analysis input after HTML character-reference decoding.
    Decoded,
}

impl SourceText {
    const fn code(self) -> &'static str {
        match self {
            Self::Analysis => "analysis-input",
            Self::Decoded => "decoded-input",
        }
    }

    const fn noun(self) -> &'static str {
        match self {
            Self::Analysis => "analysis input",
            Self::Decoded => "decoded input",
        }
    }
}

/// Declare the index's retained-structure invariants once: each has a stable
/// code for inspection and its existing message for presentation.
macro_rules! index_invariants {
    ($($variant:ident => $code:literal, $message:literal;)+) => {
        /// A retained index structure that disagrees with itself, for a check
        /// reported without operands. Three kinds of site remain here: lookups
        /// addressed by a partition key, whose graph and language terms are
        /// caller-sized and would need their own admitted copy; the retired
        /// posting row, generic over its key and value; and a membership removal
        /// reached only when both counts are zero.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum IndexInvariant {
            $($variant,)+
        }

        impl IndexInvariant {
            #[cfg(test)]
            const ALL: &'static [Self] = &[$(Self::$variant,)+];

            const fn code(self) -> &'static str {
                match self {
                    $(Self::$variant => $code,)+
                }
            }

            const fn message(self) -> &'static str {
                match self {
                    $(Self::$variant => $message,)+
                }
            }
        }
    };
}

index_invariants! {
    SurfaceMembership => "surface-membership",
        "a removed surface document membership is absent";
    RetiredSurfacePosting => "retired-surface-posting",
        "a retired surface term has no original keyed posting";
    RankingPartition => "ranking-partition",
        "ranking partition is absent";
    RemovedDocumentPartition => "removed-document-partition",
        "removed document has no partition";
    PartitionStatistics => "partition-statistics",
        "ranking partition statistics are absent";
    FieldTotals => "field-totals",
        "ranking field totals are absent";
    FieldPopulations => "field-populations",
        "ranking field populations are absent";
}

/// Data the text index cannot index, rank or query, with the operands the
/// refusing site held.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DataRefusal {
    /// An indexed surface update lacks original document-coordinate owners.
    SurfaceUpdateOwners { current: bool, added: bool },
    /// A retired surface source names no original term.
    RetiredSurfaceSource { span: bool },
    /// A retired surface source has no original term occurrences.
    SurfaceSourceOccurrences { span: bool },
    /// A surface document occurrence population cannot take the change.
    SurfaceOccurrencePopulation {
        before: usize,
        count: usize,
        added: bool,
    },
    /// A surface projection range lies outside its normalized text.
    ProjectionRange {
        ordinal: usize,
        start: usize,
        end: usize,
    },
    /// A surface projection spelling disagrees with its normalized range.
    ProjectionSpelling {
        ordinal: usize,
        start: usize,
        end: usize,
    },
    /// Observed source coverage cannot take one more or one fewer statement.
    ObservedCoverage {
        ordinal: usize,
        count: u128,
        next: bool,
    },
    /// Source coverage overflowed while adding a summary's statements.
    CoverageOverflow {
        ordinal: usize,
        count: u128,
        added: u128,
    },
    /// A source change count overflowed.
    SourceChangeOverflow {
        hash: [u8; 32],
        count: i128,
        amount: i128,
    },
    /// A document's partition ordinal names no partition.
    DocumentPartition { document: u32, ordinal: usize },
    /// The occurrence order has no document at an ordinal.
    OccurrenceGap { ordinal: usize },
    /// The occurrence order names a document the source does not hold.
    OccurrenceDocument { document: u32 },
    /// The dictionary occurrence order is incomplete within a subject run.
    DictionaryOccurrenceOrder {
        begin: usize,
        end: Option<usize>,
        at: usize,
    },
    /// The source term dictionary has no term at an ordinal.
    DictionaryOrdinal { ordinal: u64 },
    /// A partition disappeared while it was being summarized.
    PartitionDisappeared { partition: usize },
    /// A ranked posting seek stopped short of its target.
    PostingSeek {
        document: Option<u32>,
        target: Option<u32>,
    },
    /// A ranked posting window has malformed bounds.
    PostingWindow {
        document: u32,
        block_end: u32,
        fields: usize,
        block: usize,
        suffix: usize,
    },
    /// An analysis produced more tokens than `u32` positions address.
    TokenPositions { tokens: usize },
    /// A source text is longer than the `u32` source record space.
    SourceRecordSpace { text: SourceText, bytes: usize },
    /// The dataset yields more documents than `u32` document identifiers address.
    DocumentIdentifiers { documents: usize },
    /// An edit-distance input is longer than the native scalar limit.
    EditDistanceInput { limit: usize },
    /// A substring needle does not normalize to one nonempty span.
    SubstringSpan { terms: usize },
    /// An explanation names a document the index does not hold.
    ExplainAbsentDocument { document: u32 },
    /// A score request names a document the index does not hold.
    ScoreAbsentDocument { document: u32 },
    /// The ranking profile requires explicit field populations.
    FieldPopulationsRequired,
    /// Field populations disagree with the ranking mode or field count.
    FieldPopulationShape {
        populations_mode: bool,
        fields: usize,
        populations: usize,
    },
    /// Corpus field totals disagree with the profile's field count.
    CorpusFieldCount { fields: usize, totals: usize },
    /// A field population or token total exceeds its corpus bound.
    CorpusFieldBound {
        field: usize,
        documents: u64,
        population: u64,
        total: u128,
    },
    /// Prepared query terms are empty, repeated or out of order.
    QueryTermOrder {
        position: usize,
        term_bytes: usize,
        prior_bytes: Option<usize>,
    },
    /// Query document frequencies exceed every token in their corpus.
    QueryFrequencyTotal {
        position: usize,
        frequency_sum: Option<u128>,
        total: Option<u128>,
    },
    /// An empty corpus contains no document to score.
    EmptyCorpus,
    /// A query term ordinal outside the prepared query.
    QueryTermOrdinal { ordinal: usize },
    /// A document's field count disagrees with the ranking profile.
    DocumentFieldCount { expected: usize, actual: usize },
    /// A document's term count disagrees with its prepared query.
    QueryTermCount { expected: usize, actual: usize },
    /// One document reports different field lengths for different query terms.
    FieldLengthsDisagree {
        ordinal: usize,
        first: Vec<u64>,
        found: Vec<u64>,
    },
    /// Distinct query term frequencies exceed the document field length.
    TermFrequencyExceedsLength {
        ordinal: usize,
        running: u64,
        term_frequency: u64,
        length: u64,
    },
    /// A field's frequency, length and corpus total are inconsistent.
    FieldInputInconsistent {
        term_frequency: u64,
        length: u64,
        total: u128,
    },
    /// The remaining corpus cannot hold the declared field total.
    RemainingCorpusTotal {
        total: u128,
        length: u64,
        remaining: u64,
    },
    /// A nonempty document or term belongs to an empty corpus or posting list.
    EmptyCorpusMember {
        documents: u64,
        document_frequency: u64,
        term_frequency: u64,
        length: u64,
    },
    /// A document frequency exceeds its corpus population.
    DocumentFrequency { frequency: u64, documents: u64 },
    /// Source coverage counts disagree with the configured predicate count.
    CoverageShape { configured: usize, observed: usize },
    /// A source holding no statement reports nonzero predicate coverage.
    EmptySourceCoverage {
        ordinals: Vec<usize>,
        counts: Vec<u128>,
    },
    /// An empty scoring population reports nonzero tokens.
    EmptyPopulationTokens { total_tokens: u64 },
    /// A field input names a document the index does not hold.
    FieldInputDocument { document: u32 },
    /// A source reference names a document the source does not hold.
    SourceDocument { document: u32 },
    /// A source occurrence names a dictionary term the source does not hold.
    SourceTerm { term: u32 },
    /// A posting names a predicate ordinal outside the configuration.
    PostingPredicate { predicate: u32 },
    /// An indexed document has no ranking partition.
    UnpartitionedDocument { document: u32 },
    /// More distinct surface terms than `u32` identifiers address.
    SurfaceTermIdentifiers { terms: usize },
    /// More distinct terms than `u32` dictionary ordinals address.
    TermOrdinals { terms: usize },
    /// A document's token position passed the `u32` position space.
    DocumentTokenPositions { position: u32 },
    /// A partition population or token count cannot take the change.
    PartitionPopulation {
        before: u64,
        amount: u64,
        added: bool,
    },
    /// A document's field count differs from its partition's.
    PartitionFieldShape { expected: usize, actual: usize },
    /// A partition field token total cannot take the change.
    PartitionFieldTotal {
        before: u128,
        amount: u128,
        added: bool,
    },
    /// The source subject index names a document with no partition.
    SubjectPartition { document: u32 },
    /// A dictionary document has no partition.
    DictionaryPartition { document: u32 },
    /// A ranked cursor head differs from the document it was read for.
    CursorHeadChanged { expected: u32, read: u32 },
    /// A ranked posting cursor did not advance past its head.
    CursorAdvance { prior: u32, current: u32 },
    /// A source posting frequency sum overflowed.
    PostingFrequencyOverflow { total: u64, count: u64 },
    /// A token table replacement is outside its row space.
    TableReplacement { index: usize, length: usize },
    /// A token table insertion is outside its document space.
    TableInsertion { index: usize, length: usize },
    /// A token table removal is outside its document space.
    TableRemoval { index: usize, length: usize },
    /// Relation bounds measured over another source generation.
    SourceGeneration {
        expected: [u8; 32],
        actual: [u8; 32],
    },
    /// The index was built over a different dataset.
    SourceDigest {
        expected: [u8; 32],
        actual: [u8; 32],
    },
    /// The dataset holds statements but none under these configured predicates.
    UncoveredPredicates { predicates: Vec<TermValue> },
    /// A retained index structure disagrees with itself.
    Invariant(IndexInvariant),
    /// A ranked cursor reported no head for a document it was walking.
    CursorHead { document: u32, ordinal: usize },
    /// One source identity names two different analyses.
    ConflictingAnalyses { identity: [u8; 32] },
}

impl purrdf_hash::error::StructuredError for DataRefusal {
    purrdf_hash::error_visit! {
        TokenPositions { tokens } => "text-data-token-positions" {
            "tokens" => Unsigned(*tokens as u128),
        },
        SourceRecordSpace { text, bytes } => "text-data-source-record-space" {
            "text" => Code(text.code()), "bytes" => ByteCount(*bytes as u128),
        },
        DocumentIdentifiers { documents } => "text-data-document-identifiers" {
            "documents" => Unsigned(*documents as u128),
        },
        EditDistanceInput { limit } => "text-data-edit-distance-input" {
            "limit" => Unsigned(*limit as u128),
        },
        SurfaceUpdateOwners { current, added } => "text-data-surface-update-owners" {
            "current" => Boolean(*current), "added" => Boolean(*added),
        },
        RetiredSurfaceSource { span } => "text-data-retired-surface-source" { "span" => Boolean(*span) },
        SurfaceSourceOccurrences { span } => "text-data-surface-source-occurrences" { "span" => Boolean(*span) },
        SurfaceOccurrencePopulation { before, count, added } => "text-data-surface-occurrence-population" {
            "before" => Unsigned(*before as u128), "count" => Unsigned(*count as u128), "added" => Boolean(*added),
        },
        ProjectionRange { ordinal, start, end } => "text-data-projection-range" {
            "ordinal" => Unsigned(*ordinal as u128), "start" => Unsigned(*start as u128), "end" => Unsigned(*end as u128),
        },
        ProjectionSpelling { ordinal, start, end } => "text-data-projection-spelling" {
            "ordinal" => Unsigned(*ordinal as u128), "start" => Unsigned(*start as u128), "end" => Unsigned(*end as u128),
        },
        ObservedCoverage { ordinal, count, next } => "text-data-observed-coverage" {
            "ordinal" => Unsigned(*ordinal as u128), "count" => Unsigned(*count), "next" => Boolean(*next),
        },
        CoverageOverflow { ordinal, count, added } => "text-data-coverage-overflow" {
            "ordinal" => Unsigned(*ordinal as u128), "count" => Unsigned(*count), "added" => Unsigned(*added),
        },
        SourceChangeOverflow { hash, count, amount } => "text-data-source-change-overflow" {
            "hash" => Bytes(hash), "count" => Signed(*count), "amount" => Signed(*amount),
        },
        DocumentPartition { document, ordinal } => "text-data-document-partition" {
            "document" => Unsigned(u128::from(*document)), "ordinal" => Unsigned(*ordinal as u128),
        },
        OccurrenceGap { ordinal } => "text-data-occurrence-gap" { "ordinal" => Unsigned(*ordinal as u128) },
        OccurrenceDocument { document } => "text-data-occurrence-document" {
            "document" => Unsigned(u128::from(*document)),
        },
        DictionaryOccurrenceOrder { begin, end, at } => "text-data-dictionary-occurrence-order" {
            "begin" => Unsigned(*begin as u128), "end" => Value(end.map_or(purrdf_hash::error::ErrorValue::Absent, |end| purrdf_hash::error::ErrorValue::Unsigned(end as u128))), "at" => Unsigned(*at as u128),
        },
        DictionaryOrdinal { ordinal } => "text-data-dictionary-ordinal" { "ordinal" => Unsigned(u128::from(*ordinal)) },
        PartitionDisappeared { partition } => "text-data-partition-disappeared" {
            "partition" => Unsigned(*partition as u128),
        },
        PostingSeek { document, target } => "text-data-posting-seek" {
            "document" => Value(document.map_or(purrdf_hash::error::ErrorValue::Absent, |value| purrdf_hash::error::ErrorValue::Unsigned(u128::from(value)))),
            "target" => Value(target.map_or(purrdf_hash::error::ErrorValue::Absent, |value| purrdf_hash::error::ErrorValue::Unsigned(u128::from(value)))),
        },
        PostingWindow { document, block_end, fields, block, suffix } => "text-data-posting-window" {
            "document" => Unsigned(u128::from(*document)), "block_end" => Unsigned(u128::from(*block_end)),
            "fields" => Unsigned(*fields as u128), "block" => Unsigned(*block as u128), "suffix" => Unsigned(*suffix as u128),
        },
        SubstringSpan { terms } => "text-data-substring-span" { "terms" => Unsigned(*terms as u128) },
        ExplainAbsentDocument { document } => "text-data-explain-absent-document" {
            "document" => Unsigned(u128::from(*document)),
        },
        ScoreAbsentDocument { document } => "text-data-score-absent-document" {
            "document" => Unsigned(u128::from(*document)),
        },
        FieldPopulationsRequired => "text-data-field-populations-required" {},
        FieldPopulationShape { populations_mode, fields, populations } => "text-data-field-population-shape" {
            "populations_mode" => Boolean(*populations_mode),
            "fields" => Unsigned(*fields as u128),
            "populations" => Unsigned(*populations as u128),
        },
        CorpusFieldCount { fields, totals } => "text-data-corpus-field-count" {
            "fields" => Unsigned(*fields as u128), "totals" => Unsigned(*totals as u128),
        },
        CorpusFieldBound { field, documents, population, total } => "text-data-corpus-field-bound" {
            "field" => Unsigned(*field as u128),
            "documents" => Unsigned(u128::from(*documents)),
            "population" => Unsigned(u128::from(*population)),
            "total" => Unsigned(*total),
        },
        QueryTermOrder { position, term_bytes, prior_bytes } => "text-data-query-term-order" {
            "position" => Unsigned(*position as u128),
            "term_bytes" => ByteCount(*term_bytes as u128),
            "prior_bytes" => Value(prior_bytes.map_or(purrdf_hash::error::ErrorValue::Absent, |bytes| purrdf_hash::error::ErrorValue::ByteCount(bytes as u128))),
        },
        QueryFrequencyTotal { position, frequency_sum, total } => "text-data-query-frequency-total" {
            "position" => Unsigned(*position as u128),
            "frequency_sum" => Value(frequency_sum.map_or(purrdf_hash::error::ErrorValue::Absent, purrdf_hash::error::ErrorValue::Unsigned)),
            "total" => Value(total.map_or(purrdf_hash::error::ErrorValue::Absent, purrdf_hash::error::ErrorValue::Unsigned)),
        },
        EmptyCorpus => "text-data-empty-corpus" {},
        QueryTermOrdinal { ordinal } => "text-data-query-term-ordinal" {
            "ordinal" => Unsigned(*ordinal as u128),
        },
        DocumentFieldCount { expected, actual } => "text-data-document-field-count" {
            "expected" => Unsigned(*expected as u128), "actual" => Unsigned(*actual as u128),
        },
        QueryTermCount { expected, actual } => "text-data-query-term-count" {
            "expected" => Unsigned(*expected as u128), "actual" => Unsigned(*actual as u128),
        },
        FieldLengthsDisagree { ordinal, first, found } => "text-data-field-lengths-disagree" {
            "ordinal" => Unsigned(*ordinal as u128),
            "first" => List(first.iter().map(|length| purrdf_hash::error::ErrorValue::Unsigned(u128::from(*length)))),
            "found" => List(found.iter().map(|length| purrdf_hash::error::ErrorValue::Unsigned(u128::from(*length)))),
        },
        TermFrequencyExceedsLength { ordinal, running, term_frequency, length } => "text-data-term-frequency-exceeds-length" {
            "ordinal" => Unsigned(*ordinal as u128),
            "running" => Unsigned(u128::from(*running)),
            "term_frequency" => Unsigned(u128::from(*term_frequency)),
            "length" => Unsigned(u128::from(*length)),
        },
        FieldInputInconsistent { term_frequency, length, total } => "text-data-field-input-inconsistent" {
            "term_frequency" => Unsigned(u128::from(*term_frequency)),
            "length" => Unsigned(u128::from(*length)),
            "total" => Unsigned(*total),
        },
        RemainingCorpusTotal { total, length, remaining } => "text-data-remaining-corpus-total" {
            "total" => Unsigned(*total),
            "length" => Unsigned(u128::from(*length)),
            "remaining" => Unsigned(u128::from(*remaining)),
        },
        EmptyCorpusMember { documents, document_frequency, term_frequency, length } => "text-data-empty-corpus-member" {
            "documents" => Unsigned(u128::from(*documents)),
            "document_frequency" => Unsigned(u128::from(*document_frequency)),
            "term_frequency" => Unsigned(u128::from(*term_frequency)),
            "length" => Unsigned(u128::from(*length)),
        },
        DocumentFrequency { frequency, documents } => "text-data-document-frequency" {
            "frequency" => Unsigned(u128::from(*frequency)),
            "documents" => Unsigned(u128::from(*documents)),
        },
        CoverageShape { configured, observed } => "text-data-coverage-shape" {
            "configured" => Unsigned(*configured as u128), "observed" => Unsigned(*observed as u128),
        },
        EmptySourceCoverage { ordinals, counts } => "text-data-empty-source-coverage" {
            "ordinals" => List(ordinals.iter().map(|value| purrdf_hash::error::ErrorValue::Unsigned(*value as u128))),
            "counts" => List(counts.iter().map(|value| purrdf_hash::error::ErrorValue::Unsigned(*value))),
        },
        EmptyPopulationTokens { total_tokens } => "text-data-empty-population-tokens" {
            "total_tokens" => Unsigned(u128::from(*total_tokens)),
        },
        FieldInputDocument { document } => "text-data-field-input-document" {
            "document" => Unsigned(u128::from(*document)),
        },
        SourceDocument { document } => "text-data-source-document" {
            "document" => Unsigned(u128::from(*document)),
        },
        SourceTerm { term } => "text-data-source-term" {
            "term" => Unsigned(u128::from(*term)),
        },
        PostingPredicate { predicate } => "text-data-posting-predicate" {
            "predicate" => Unsigned(u128::from(*predicate)),
        },
        UnpartitionedDocument { document } => "text-internal-unpartitioned-document" {
            "document" => Unsigned(u128::from(*document)),
        },
        SurfaceTermIdentifiers { terms } => "text-data-surface-term-identifiers" {
            "terms" => Unsigned(*terms as u128),
        },
        TermOrdinals { terms } => "text-data-term-ordinals" { "terms" => Unsigned(*terms as u128) },
        DocumentTokenPositions { position } => "text-data-document-token-positions" {
            "position" => Unsigned(u128::from(*position)),
        },
        PartitionPopulation { before, amount, added } => "text-data-partition-population" {
            "before" => Unsigned(u128::from(*before)),
            "amount" => Unsigned(u128::from(*amount)),
            "added" => Boolean(*added),
        },
        PartitionFieldShape { expected, actual } => "text-data-partition-field-shape" {
            "expected" => Unsigned(*expected as u128), "actual" => Unsigned(*actual as u128),
        },
        PartitionFieldTotal { before, amount, added } => "text-data-partition-field-total" {
            "before" => Unsigned(*before), "amount" => Unsigned(*amount), "added" => Boolean(*added),
        },
        SubjectPartition { document } => "text-data-subject-partition" {
            "document" => Unsigned(u128::from(*document)),
        },
        DictionaryPartition { document } => "text-data-dictionary-partition" {
            "document" => Unsigned(u128::from(*document)),
        },
        CursorHeadChanged { expected, read } => "text-data-cursor-head-changed" {
            "expected" => Unsigned(u128::from(*expected)), "read" => Unsigned(u128::from(*read)),
        },
        CursorAdvance { prior, current } => "text-data-cursor-advance" {
            "prior" => Unsigned(u128::from(*prior)), "current" => Unsigned(u128::from(*current)),
        },
        PostingFrequencyOverflow { total, count } => "text-data-posting-frequency-overflow" {
            "total" => Unsigned(u128::from(*total)), "count" => Unsigned(u128::from(*count)),
        },
        TableReplacement { index, length } => "text-data-table-replacement" {
            "index" => Unsigned(*index as u128), "length" => Unsigned(*length as u128),
        },
        TableInsertion { index, length } => "text-data-table-insertion" {
            "index" => Unsigned(*index as u128), "length" => Unsigned(*length as u128),
        },
        TableRemoval { index, length } => "text-data-table-removal" {
            "index" => Unsigned(*index as u128), "length" => Unsigned(*length as u128),
        },
        SourceGeneration { expected, actual } => "text-data-source-generation" {
            "expected" => Bytes(expected), "actual" => Bytes(actual),
        },
        SourceDigest { expected, actual } => "text-data-source-digest" {
            "expected" => Bytes(expected), "actual" => Bytes(actual),
        },
        UncoveredPredicates { predicates } => "text-data-uncovered-predicates" {
            "predicates" => List(predicates.iter().map(|predicate| purrdf_hash::error::ErrorValue::Term(predicate))),
        },
        CursorHead { document, ordinal } => "text-data-cursor-head" {
            "document" => Unsigned(u128::from(*document)), "ordinal" => Unsigned(*ordinal as u128),
        },
        ConflictingAnalyses { identity } => "text-data-conflicting-analyses" { "identity" => Bytes(identity) },
        Invariant(invariant) => "text-data-invariant" {
            "invariant" => Code(invariant.code()),
        },
    }
}

impl core::fmt::Display for DataRefusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TokenPositions { .. } => f.write_str("token positions exceed u32"),
            Self::SourceRecordSpace { text, .. } => {
                write!(f, "{} exceeds source record space", text.noun())
            }
            Self::DocumentIdentifiers { documents } => write!(
                f,
                "the dataset yields {documents} documents, which exceeds the u32 document-id space this index addresses"
            ),
            Self::EditDistanceInput { limit } => {
                write!(f, "edit-distance input exceeds {limit} scalars")
            }
            Self::SubstringSpan { .. } => {
                f.write_str("substring query must normalize to one nonempty span")
            }
            Self::ExplainAbsentDocument { document } => write!(
                f,
                "document {document} is not in this index, so there is nothing to explain"
            ),
            Self::ScoreAbsentDocument { document } => write!(
                f,
                "document {document} is not in this index, so there is nothing to score"
            ),
            Self::FieldPopulationsRequired => {
                f.write_str("this ranking profile requires explicit field populations")
            }
            Self::FieldPopulationShape { .. } => {
                f.write_str("field populations require their ranking mode and one count per field")
            }
            Self::CorpusFieldCount { .. } => {
                f.write_str("corpus population or field count exceeds the ranking profile")
            }
            Self::CorpusFieldBound { .. } => {
                f.write_str("a field population or token total exceeds its corpus bound")
            }
            Self::QueryTermOrder { .. } => {
                f.write_str("prepared query terms must be nonempty, distinct and strictly sorted")
            }
            Self::QueryFrequencyTotal { .. } => {
                f.write_str("distinct query document frequencies exceed all tokens in their corpus")
            }
            Self::EmptyCorpus => f.write_str("an empty corpus contains no document to score"),
            Self::QueryTermOrdinal { .. } => f.write_str("query term ordinal is absent"),
            Self::DocumentFieldCount { .. } => {
                f.write_str("document field count disagrees with its ranking profile")
            }
            Self::QueryTermCount { .. } => {
                f.write_str("document term count disagrees with its prepared query")
            }
            Self::FieldLengthsDisagree { .. } => {
                f.write_str("one document has inconsistent field lengths across query terms")
            }
            Self::TermFrequencyExceedsLength { .. } => {
                f.write_str("distinct query term frequencies exceed the document field length")
            }
            Self::FieldInputInconsistent { .. } => {
                f.write_str("field frequency, length, and corpus total are inconsistent")
            }
            Self::RemainingCorpusTotal { .. } => {
                f.write_str("the remaining corpus cannot hold the declared field total")
            }
            Self::EmptyCorpusMember { .. } => f.write_str(
                "a nonempty document or term cannot belong to an empty corpus or posting list",
            ),
            Self::DocumentFrequency { .. } => {
                f.write_str("document frequency exceeds its corpus population")
            }
            Self::CoverageShape { .. } => {
                f.write_str("source coverage does not match configured predicate count")
            }
            Self::EmptySourceCoverage { .. } => {
                f.write_str("an empty source has nonzero predicate coverage")
            }
            Self::EmptyPopulationTokens { .. } => {
                f.write_str("an empty scoring population has nonzero tokens")
            }
            Self::FieldInputDocument { .. } => f.write_str("field input names an absent document"),
            Self::SourceDocument { .. } => f.write_str("source reference names an absent document"),
            Self::SourceTerm { .. } => {
                f.write_str("source occurrence names an absent dictionary term")
            }
            Self::PostingPredicate { .. } => f.write_str("posting names an absent predicate"),
            Self::UnpartitionedDocument { document } => {
                write!(f, "text index document {document} has no partition")
            }
            Self::TableReplacement { .. } => {
                f.write_str("index table replacement is outside its row space")
            }
            Self::TableInsertion { .. } => {
                f.write_str("token table insertion is outside the document space")
            }
            Self::TableRemoval { .. } => {
                f.write_str("token table removal is outside the document space")
            }
            Self::SourceGeneration { .. } => {
                f.write_str("text relation bounds belong to another source generation")
            }
            Self::SourceDigest { expected, actual } => write!(
                f,
                "this index was built over a different dataset: its source digest is {expected:02x?} \
                 and the supplied dataset digests to {actual:02x?}. Rebuild the index from the dataset \
                 the query runs against, or pair the query with the dataset the index was built from — \
                 an index joined to the wrong dataset returns no rows and reports nothing."
            ),
            Self::UncoveredPredicates { predicates } => write!(
                f,
                "this dataset holds statements but carries none under {} of this configuration's \
                 predicates: {predicates:?}. Each contributes no text, so the corpus is short by their \
                 share of it while every digest agrees. Check the spelling of those predicate IRIs and \
                 of the configured graph — a named graph the dataset does not hold leaves every \
                 configured predicate with nothing in scope. If the data is instead still arriving, \
                 read TextIndex::source_coverage rather than asking for this verdict: the index \
                 answers, and reports the corpus it has.",
                predicates.len()
            ),
            Self::SurfaceTermIdentifiers { .. } => {
                f.write_str("surface index exceeds u32 distinct-term identifiers")
            }
            Self::TermOrdinals { .. } => {
                f.write_str("term dictionary exceeds the u32 ordinal space")
            }
            Self::DocumentTokenPositions { .. } => {
                f.write_str("document exceeds the u32 token position space")
            }
            Self::PartitionPopulation { .. } => {
                f.write_str("partition population or token count is inconsistent")
            }
            Self::PartitionFieldShape { .. } => {
                f.write_str("partition field shape is inconsistent")
            }
            Self::PartitionFieldTotal { .. } => {
                f.write_str("partition field token total is inconsistent")
            }
            Self::SubjectPartition { .. } => {
                f.write_str("source subject index names an absent document partition")
            }
            Self::DictionaryPartition { .. } => f.write_str("dictionary document has no partition"),
            Self::CursorHeadChanged { .. } => {
                f.write_str("ranked cursor head changed within its snapshot")
            }
            Self::CursorAdvance { .. } => {
                f.write_str("ranked posting cursor did not advance past its head")
            }
            Self::PostingFrequencyOverflow { .. } => {
                f.write_str("source posting frequency overflow")
            }
            Self::SurfaceUpdateOwners { .. } => {
                f.write_str("indexed surface update requires original document-coordinate owners")
            }
            Self::RetiredSurfaceSource { .. } => {
                f.write_str("a retired surface source has no original term")
            }
            Self::SurfaceSourceOccurrences { .. } => {
                f.write_str("a surface source has no original term occurrences")
            }
            Self::SurfaceOccurrencePopulation { .. } => {
                f.write_str("surface document occurrence population is inconsistent")
            }
            Self::ProjectionRange { .. } => {
                f.write_str("surface projection has an invalid normalized range")
            }
            Self::ProjectionSpelling { .. } => {
                f.write_str("surface projection spelling disagrees with its normalized range")
            }
            Self::ObservedCoverage { .. } => {
                f.write_str("observed source coverage population is inconsistent")
            }
            Self::CoverageOverflow { .. } => f.write_str("source coverage population overflow"),
            Self::SourceChangeOverflow { .. } => f.write_str("text source change count overflow"),
            Self::DocumentPartition { .. } => f.write_str("document names an absent partition"),
            Self::OccurrenceGap { .. } => {
                f.write_str("source occurrence order contains a missing document")
            }
            Self::OccurrenceDocument { .. } => {
                f.write_str("source occurrence order names an absent document")
            }
            Self::DictionaryOccurrenceOrder { .. } => {
                f.write_str("dictionary occurrence order is incomplete")
            }
            Self::DictionaryOrdinal { .. } => {
                f.write_str("source term dictionary contains a missing ordinal")
            }
            Self::PartitionDisappeared { .. } => f.write_str("source partition disappeared"),
            Self::PostingSeek { .. } => f.write_str("ranked posting seek did not reach its target"),
            Self::PostingWindow { .. } => f.write_str("ranked posting window has malformed bounds"),
            Self::CursorHead { .. } => f.write_str("ranked cursor head is absent"),
            Self::ConflictingAnalyses { .. } => {
                f.write_str("one source identity names conflicting analyses")
            }
            Self::Invariant(invariant) => f.write_str(invariant.message()),
        }
    }
}

impl std::error::Error for DataRefusal {}

purrdf_lex::variant_from!(DataRefusal {
    Invariant(IndexInvariant),
});

impl DataRefusal {
    /// Retain this refusal as [`crate::TextError::Data`] under the resident
    /// owner used by construction APIs, which have no query workspace.
    pub(crate) fn into_error(self) -> crate::TextError {
        crate::query_workspace::data_error(self, None)
    }
}

impl IndexInvariant {
    /// Retain this invariant failure as [`crate::TextError::Data`].
    pub(crate) fn into_error(self) -> crate::TextError {
        DataRefusal::Invariant(self).into_error()
    }
}

/// One original scalar of a structured error, owned so tests can compare it.
#[cfg(test)]
#[derive(Debug, PartialEq)]
pub(crate) enum Flat {
    Variant(&'static str),
    Absent,
    Unsigned(u128),
    Signed(i128),
    Boolean(bool),
    Float32(u32),
    Float64(u64),
    Character(char),
    Code(String),
    Text(String),
    Message(String),
    Iri(String),
    Bytes(Vec<u8>),
    ByteCount(u128),
    Field(Option<&'static str>),
    Begin(Option<&'static str>, usize),
    Record(Option<&'static str>, &'static str),
    End,
}

/// Every variant code, field name and value of an error and of each nested
/// cause, record and term, in visiting order. Retained causes compare by owner,
/// so a test compares this complete structure instead.
#[cfg(test)]
pub(crate) fn structure(error: &dyn purrdf_hash::error::StructuredError) -> Vec<Flat> {
    use purrdf_hash::error::{ErrorValue, ErrorVisitor};
    struct Flatten(Vec<Flat>);
    impl<'error> ErrorVisitor<'error> for Flatten {
        fn variant(&mut self, code: &'static str) {
            self.0.push(Flat::Variant(code));
        }
        fn value(&mut self, name: Option<&'static str>, value: ErrorValue<'error>) {
            self.0.push(Flat::Field(name));
            let flat = match value {
                ErrorValue::Absent => Flat::Absent,
                ErrorValue::Unsigned(value) => Flat::Unsigned(value),
                ErrorValue::Signed(value) => Flat::Signed(value),
                ErrorValue::Boolean(value) => Flat::Boolean(value),
                ErrorValue::Float32Bits(value) => Flat::Float32(value),
                ErrorValue::Float64Bits(value) => Flat::Float64(value),
                ErrorValue::Character(value) => Flat::Character(value),
                ErrorValue::Code(value) => Flat::Code(value.to_owned()),
                ErrorValue::Text(value) => Flat::Text(value.to_owned()),
                ErrorValue::Message(value) => Flat::Message(value.to_owned()),
                ErrorValue::Iri(value) => Flat::Iri(value.to_owned()),
                ErrorValue::Bytes(value) => Flat::Bytes(value.to_vec()),
                ErrorValue::ByteCount(value) => Flat::ByteCount(value),
                ErrorValue::Cause(nested)
                | ErrorValue::Record(nested)
                | ErrorValue::Term(nested) => {
                    self.0.push(Flat::Begin(name, 0));
                    nested.visit(self);
                    Flat::End
                }
            };
            self.0.push(flat);
        }
        fn begin_list(&mut self, name: Option<&'static str>, length: usize) {
            self.0.push(Flat::Begin(name, length));
        }
        fn end_list(&mut self) {
            self.0.push(Flat::End);
        }
        fn begin_record(&mut self, name: Option<&'static str>, code: &'static str) {
            self.0.push(Flat::Record(name, code));
        }
        fn end_record(&mut self) {
            self.0.push(Flat::End);
        }
    }
    let mut flatten = Flatten(Vec::new());
    error.visit(&mut flatten);
    flatten.0
}

#[cfg(test)]
mod tests {
    use super::{DataRefusal, IndexInvariant, SourceText};
    use purrdf_hash::error::ErrorValue;
    use purrdf_testkit::error_capture::{Capture, Event};

    /// A comparable projection of the scalar kinds these refusals report.
    #[derive(Debug, PartialEq, Eq)]
    enum Field<'a> {
        Unsigned(u128),
        Boolean(bool),
        Code(&'a str),
        Bytes(&'a [u8]),
        Text(&'a str),
        Signed(i128),
        Absent,
        ByteCount(u128),
    }

    fn field(value: ErrorValue<'_>) -> Field<'_> {
        match value {
            ErrorValue::Unsigned(value) => Field::Unsigned(value),
            ErrorValue::Boolean(value) => Field::Boolean(value),
            ErrorValue::Code(value) => Field::Code(value),
            ErrorValue::Bytes(value) => Field::Bytes(value),
            ErrorValue::Text(value) => Field::Text(value),
            ErrorValue::Signed(value) => Field::Signed(value),
            ErrorValue::Absent => Field::Absent,
            ErrorValue::ByteCount(value) => Field::ByteCount(value),
            _ => panic!("an unexpected field kind"),
        }
    }

    /// Ordinal of each variant, so the table below must name every one.
    const fn ordinal(refusal: &DataRefusal) -> usize {
        match refusal {
            DataRefusal::TokenPositions { .. } => 0,
            DataRefusal::SourceRecordSpace { .. } => 1,
            DataRefusal::DocumentIdentifiers { .. } => 2,
            DataRefusal::EditDistanceInput { .. } => 3,
            DataRefusal::SubstringSpan { .. } => 4,
            DataRefusal::ExplainAbsentDocument { .. } => 5,
            DataRefusal::ScoreAbsentDocument { .. } => 6,
            DataRefusal::FieldPopulationsRequired => 7,
            DataRefusal::FieldPopulationShape { .. } => 8,
            DataRefusal::CorpusFieldCount { .. } => 9,
            DataRefusal::CorpusFieldBound { .. } => 10,
            DataRefusal::QueryTermOrder { .. } => 11,
            DataRefusal::QueryFrequencyTotal { .. } => 12,
            DataRefusal::EmptyCorpus => 13,
            DataRefusal::QueryTermOrdinal { .. } => 14,
            DataRefusal::DocumentFieldCount { .. } => 15,
            DataRefusal::QueryTermCount { .. } => 16,
            DataRefusal::FieldLengthsDisagree { .. } => 17,
            DataRefusal::TermFrequencyExceedsLength { .. } => 18,
            DataRefusal::FieldInputInconsistent { .. } => 19,
            DataRefusal::RemainingCorpusTotal { .. } => 20,
            DataRefusal::EmptyCorpusMember { .. } => 21,
            DataRefusal::DocumentFrequency { .. } => 22,
            DataRefusal::CoverageShape { .. } => 23,
            DataRefusal::EmptySourceCoverage { .. } => 24,
            DataRefusal::EmptyPopulationTokens { .. } => 25,
            DataRefusal::FieldInputDocument { .. } => 26,
            DataRefusal::SourceDocument { .. } => 27,
            DataRefusal::SourceTerm { .. } => 28,
            DataRefusal::PostingPredicate { .. } => 29,
            DataRefusal::UnpartitionedDocument { .. } => 30,
            DataRefusal::TableReplacement { .. } => 31,
            DataRefusal::TableInsertion { .. } => 32,
            DataRefusal::TableRemoval { .. } => 33,
            DataRefusal::SourceGeneration { .. } => 34,
            DataRefusal::SourceDigest { .. } => 35,
            DataRefusal::UncoveredPredicates { .. } => 36,
            DataRefusal::Invariant(_) => 37,
            DataRefusal::CursorHead { .. } => 66,
            DataRefusal::ConflictingAnalyses { .. } => 67,
            DataRefusal::SurfaceUpdateOwners { .. } => 49,
            DataRefusal::RetiredSurfaceSource { .. } => 50,
            DataRefusal::SurfaceSourceOccurrences { .. } => 51,
            DataRefusal::SurfaceOccurrencePopulation { .. } => 52,
            DataRefusal::ProjectionRange { .. } => 53,
            DataRefusal::ProjectionSpelling { .. } => 54,
            DataRefusal::ObservedCoverage { .. } => 55,
            DataRefusal::CoverageOverflow { .. } => 56,
            DataRefusal::SourceChangeOverflow { .. } => 57,
            DataRefusal::DocumentPartition { .. } => 58,
            DataRefusal::OccurrenceGap { .. } => 59,
            DataRefusal::OccurrenceDocument { .. } => 60,
            DataRefusal::DictionaryOccurrenceOrder { .. } => 61,
            DataRefusal::DictionaryOrdinal { .. } => 62,
            DataRefusal::PartitionDisappeared { .. } => 63,
            DataRefusal::PostingSeek { .. } => 64,
            DataRefusal::PostingWindow { .. } => 65,
            DataRefusal::SurfaceTermIdentifiers { .. } => 38,
            DataRefusal::TermOrdinals { .. } => 39,
            DataRefusal::DocumentTokenPositions { .. } => 40,
            DataRefusal::PartitionPopulation { .. } => 41,
            DataRefusal::PartitionFieldShape { .. } => 42,
            DataRefusal::PartitionFieldTotal { .. } => 43,
            DataRefusal::SubjectPartition { .. } => 44,
            DataRefusal::DictionaryPartition { .. } => 45,
            DataRefusal::CursorHeadChanged { .. } => 46,
            DataRefusal::CursorAdvance { .. } => 47,
            DataRefusal::PostingFrequencyOverflow { .. } => 48,
        }
    }
    const VARIANTS: usize = 68;

    /// One refusal, its stable code, its expected fields and a message fragment.
    type Case<'a> = (
        DataRefusal,
        &'static str,
        Vec<(&'static str, Field<'a>)>,
        &'static str,
    );

    /// Every refusal reports its stable code and every operand, full width,
    /// through the borrowed visitor; its presentation keeps the existing text.
    #[test]
    fn every_data_refusal_reports_its_code_and_typed_operands() {
        use Field::{Boolean, ByteCount, Bytes, Code, Unsigned};
        const WIDE: u128 = u128::MAX;
        const DOCUMENTS: u64 = u64::MAX;
        let expected = [3_u8; 32];
        let actual = [4_u8; 32];
        let cases: Vec<Case<'_>> = vec![
            (
                DataRefusal::TokenPositions { tokens: usize::MAX },
                "text-data-token-positions",
                vec![("tokens", Unsigned(usize::MAX as u128))],
                "token positions exceed u32",
            ),
            (
                DataRefusal::SourceRecordSpace {
                    text: SourceText::Decoded,
                    bytes: usize::MAX,
                },
                "text-data-source-record-space",
                vec![
                    ("text", Code("decoded-input")),
                    ("bytes", ByteCount(usize::MAX as u128)),
                ],
                "decoded input exceeds source record space",
            ),
            (
                DataRefusal::DocumentIdentifiers {
                    documents: 5_000_000_000,
                },
                "text-data-document-identifiers",
                vec![("documents", Unsigned(5_000_000_000))],
                "the dataset yields 5000000000 documents, which exceeds the u32 document-id space this index addresses",
            ),
            (
                DataRefusal::EditDistanceInput { limit: 2048 },
                "text-data-edit-distance-input",
                vec![("limit", Unsigned(2048))],
                "edit-distance input exceeds 2048 scalars",
            ),
            (
                DataRefusal::SubstringSpan { terms: 2 },
                "text-data-substring-span",
                vec![("terms", Unsigned(2))],
                "substring query must normalize to one nonempty span",
            ),
            (
                DataRefusal::ExplainAbsentDocument { document: u32::MAX },
                "text-data-explain-absent-document",
                vec![("document", Unsigned(u128::from(u32::MAX)))],
                "document 4294967295 is not in this index, so there is nothing to explain",
            ),
            (
                DataRefusal::ScoreAbsentDocument { document: 8 },
                "text-data-score-absent-document",
                vec![("document", Unsigned(8))],
                "document 8 is not in this index, so there is nothing to score",
            ),
            (
                DataRefusal::FieldPopulationsRequired,
                "text-data-field-populations-required",
                vec![],
                "this ranking profile requires explicit field populations",
            ),
            (
                DataRefusal::FieldPopulationShape {
                    populations_mode: false,
                    fields: 2,
                    populations: 3,
                },
                "text-data-field-population-shape",
                vec![
                    ("populations_mode", Boolean(false)),
                    ("fields", Unsigned(2)),
                    ("populations", Unsigned(3)),
                ],
                "field populations require their ranking mode and one count per field",
            ),
            (
                DataRefusal::CorpusFieldCount {
                    fields: 2,
                    totals: 1,
                },
                "text-data-corpus-field-count",
                vec![("fields", Unsigned(2)), ("totals", Unsigned(1))],
                "corpus population or field count exceeds the ranking profile",
            ),
            (
                DataRefusal::CorpusFieldBound {
                    field: 1,
                    documents: DOCUMENTS,
                    population: 7,
                    total: WIDE,
                },
                "text-data-corpus-field-bound",
                vec![
                    ("field", Unsigned(1)),
                    ("documents", Unsigned(u128::from(DOCUMENTS))),
                    ("population", Unsigned(7)),
                    ("total", Unsigned(WIDE)),
                ],
                "a field population or token total exceeds its corpus bound",
            ),
            (
                DataRefusal::QueryTermOrder {
                    position: 2,
                    term_bytes: 1,
                    prior_bytes: Some(1),
                },
                "text-data-query-term-order",
                vec![
                    ("position", Unsigned(2)),
                    ("term_bytes", ByteCount(1)),
                    ("prior_bytes", ByteCount(1)),
                ],
                "prepared query terms must be nonempty, distinct and strictly sorted",
            ),
            (
                DataRefusal::QueryFrequencyTotal {
                    position: 1,
                    frequency_sum: Some(WIDE),
                    total: None,
                },
                "text-data-query-frequency-total",
                vec![
                    ("position", Unsigned(1)),
                    ("frequency_sum", Unsigned(WIDE)),
                    ("total", Field::Absent),
                ],
                "distinct query document frequencies exceed all tokens in their corpus",
            ),
            (
                DataRefusal::EmptyCorpus,
                "text-data-empty-corpus",
                vec![],
                "an empty corpus contains no document to score",
            ),
            (
                DataRefusal::QueryTermOrdinal { ordinal: 4 },
                "text-data-query-term-ordinal",
                vec![("ordinal", Unsigned(4))],
                "query term ordinal is absent",
            ),
            (
                DataRefusal::DocumentFieldCount {
                    expected: 2,
                    actual: 1,
                },
                "text-data-document-field-count",
                vec![("expected", Unsigned(2)), ("actual", Unsigned(1))],
                "document field count disagrees with its ranking profile",
            ),
            (
                DataRefusal::QueryTermCount {
                    expected: 3,
                    actual: 2,
                },
                "text-data-query-term-count",
                vec![("expected", Unsigned(3)), ("actual", Unsigned(2))],
                "document term count disagrees with its prepared query",
            ),
            (
                DataRefusal::FieldLengthsDisagree {
                    ordinal: 1,
                    first: vec![3, u64::MAX],
                    found: vec![3, 4],
                },
                "text-data-field-lengths-disagree",
                vec![("ordinal", Unsigned(1))],
                "one document has inconsistent field lengths across query terms",
            ),
            (
                DataRefusal::TermFrequencyExceedsLength {
                    ordinal: 2,
                    running: u64::MAX,
                    term_frequency: 1,
                    length: 9,
                },
                "text-data-term-frequency-exceeds-length",
                vec![
                    ("ordinal", Unsigned(2)),
                    ("running", Unsigned(u128::from(u64::MAX))),
                    ("term_frequency", Unsigned(1)),
                    ("length", Unsigned(9)),
                ],
                "distinct query term frequencies exceed the document field length",
            ),
            (
                DataRefusal::FieldInputInconsistent {
                    term_frequency: 9,
                    length: 8,
                    total: WIDE,
                },
                "text-data-field-input-inconsistent",
                vec![
                    ("term_frequency", Unsigned(9)),
                    ("length", Unsigned(8)),
                    ("total", Unsigned(WIDE)),
                ],
                "field frequency, length, and corpus total are inconsistent",
            ),
            (
                DataRefusal::RemainingCorpusTotal {
                    total: WIDE,
                    length: 1,
                    remaining: 0,
                },
                "text-data-remaining-corpus-total",
                vec![
                    ("total", Unsigned(WIDE)),
                    ("length", Unsigned(1)),
                    ("remaining", Unsigned(0)),
                ],
                "the remaining corpus cannot hold the declared field total",
            ),
            (
                DataRefusal::EmptyCorpusMember {
                    documents: 0,
                    document_frequency: 0,
                    term_frequency: 1,
                    length: 2,
                },
                "text-data-empty-corpus-member",
                vec![
                    ("documents", Unsigned(0)),
                    ("document_frequency", Unsigned(0)),
                    ("term_frequency", Unsigned(1)),
                    ("length", Unsigned(2)),
                ],
                "a nonempty document or term cannot belong to an empty corpus or posting list",
            ),
            (
                DataRefusal::DocumentFrequency {
                    frequency: DOCUMENTS,
                    documents: 1,
                },
                "text-data-document-frequency",
                vec![
                    ("frequency", Unsigned(u128::from(DOCUMENTS))),
                    ("documents", Unsigned(1)),
                ],
                "document frequency exceeds its corpus population",
            ),
            (
                DataRefusal::CoverageShape {
                    configured: 2,
                    observed: 1,
                },
                "text-data-coverage-shape",
                vec![("configured", Unsigned(2)), ("observed", Unsigned(1))],
                "source coverage does not match configured predicate count",
            ),
            (
                DataRefusal::EmptySourceCoverage {
                    ordinals: vec![1],
                    counts: vec![WIDE],
                },
                "text-data-empty-source-coverage",
                vec![],
                "an empty source has nonzero predicate coverage",
            ),
            (
                DataRefusal::EmptyPopulationTokens { total_tokens: 6 },
                "text-data-empty-population-tokens",
                vec![("total_tokens", Unsigned(6))],
                "an empty scoring population has nonzero tokens",
            ),
            (
                DataRefusal::FieldInputDocument { document: 1 },
                "text-data-field-input-document",
                vec![("document", Unsigned(1))],
                "field input names an absent document",
            ),
            (
                DataRefusal::SourceDocument { document: 2 },
                "text-data-source-document",
                vec![("document", Unsigned(2))],
                "source reference names an absent document",
            ),
            (
                DataRefusal::SourceTerm { term: 3 },
                "text-data-source-term",
                vec![("term", Unsigned(3))],
                "source occurrence names an absent dictionary term",
            ),
            (
                DataRefusal::PostingPredicate { predicate: 4 },
                "text-data-posting-predicate",
                vec![("predicate", Unsigned(4))],
                "posting names an absent predicate",
            ),
            (
                DataRefusal::UnpartitionedDocument { document: 5 },
                "text-internal-unpartitioned-document",
                vec![("document", Unsigned(5))],
                "text index document 5 has no partition",
            ),
            (
                DataRefusal::TableReplacement {
                    index: 6,
                    length: 6,
                },
                "text-data-table-replacement",
                vec![("index", Unsigned(6)), ("length", Unsigned(6))],
                "index table replacement is outside its row space",
            ),
            (
                DataRefusal::TableInsertion {
                    index: 8,
                    length: 7,
                },
                "text-data-table-insertion",
                vec![("index", Unsigned(8)), ("length", Unsigned(7))],
                "token table insertion is outside the document space",
            ),
            (
                DataRefusal::TableRemoval {
                    index: 7,
                    length: 7,
                },
                "text-data-table-removal",
                vec![("index", Unsigned(7)), ("length", Unsigned(7))],
                "token table removal is outside the document space",
            ),
            (
                DataRefusal::SourceGeneration { expected, actual },
                "text-data-source-generation",
                vec![("expected", Bytes(&expected)), ("actual", Bytes(&actual))],
                "text relation bounds belong to another source generation",
            ),
            (
                DataRefusal::SourceDigest { expected, actual },
                "text-data-source-digest",
                vec![("expected", Bytes(&expected)), ("actual", Bytes(&actual))],
                "this index was built over a different dataset",
            ),
            (
                DataRefusal::UncoveredPredicates {
                    predicates: vec![purrdf_core::TermValue::iri("https://example.org/p")],
                },
                "text-data-uncovered-predicates",
                vec![],
                "carries none under 1 of this configuration's predicates",
            ),
            (
                DataRefusal::SurfaceUpdateOwners {
                    current: true,
                    added: false,
                },
                "text-data-surface-update-owners",
                vec![("current", Boolean(true)), ("added", Boolean(false))],
                "indexed surface update requires original document-coordinate owners",
            ),
            (
                DataRefusal::RetiredSurfaceSource { span: true },
                "text-data-retired-surface-source",
                vec![("span", Boolean(true))],
                "a retired surface source has no original term",
            ),
            (
                DataRefusal::SurfaceSourceOccurrences { span: false },
                "text-data-surface-source-occurrences",
                vec![("span", Boolean(false))],
                "a surface source has no original term occurrences",
            ),
            (
                DataRefusal::SurfaceOccurrencePopulation {
                    before: 1,
                    count: 2,
                    added: false,
                },
                "text-data-surface-occurrence-population",
                vec![
                    ("before", Unsigned(1)),
                    ("count", Unsigned(2)),
                    ("added", Boolean(false)),
                ],
                "surface document occurrence population is inconsistent",
            ),
            (
                DataRefusal::ProjectionRange {
                    ordinal: 3,
                    start: 4,
                    end: 99,
                },
                "text-data-projection-range",
                vec![
                    ("ordinal", Unsigned(3)),
                    ("start", Unsigned(4)),
                    ("end", Unsigned(99)),
                ],
                "surface projection has an invalid normalized range",
            ),
            (
                DataRefusal::ProjectionSpelling {
                    ordinal: 3,
                    start: 4,
                    end: 6,
                },
                "text-data-projection-spelling",
                vec![
                    ("ordinal", Unsigned(3)),
                    ("start", Unsigned(4)),
                    ("end", Unsigned(6)),
                ],
                "surface projection spelling disagrees with its normalized range",
            ),
            (
                DataRefusal::ObservedCoverage {
                    ordinal: 1,
                    count: 0,
                    next: false,
                },
                "text-data-observed-coverage",
                vec![
                    ("ordinal", Unsigned(1)),
                    ("count", Unsigned(0)),
                    ("next", Boolean(false)),
                ],
                "observed source coverage population is inconsistent",
            ),
            (
                DataRefusal::CoverageOverflow {
                    ordinal: 1,
                    count: WIDE,
                    added: 3,
                },
                "text-data-coverage-overflow",
                vec![
                    ("ordinal", Unsigned(1)),
                    ("count", Unsigned(WIDE)),
                    ("added", Unsigned(3)),
                ],
                "source coverage population overflow",
            ),
            (
                DataRefusal::SourceChangeOverflow {
                    hash: expected,
                    count: i128::MAX,
                    amount: 1,
                },
                "text-data-source-change-overflow",
                vec![
                    ("hash", Bytes(&expected)),
                    ("count", Field::Signed(i128::MAX)),
                    ("amount", Field::Signed(1)),
                ],
                "text source change count overflow",
            ),
            (
                DataRefusal::DocumentPartition {
                    document: 4,
                    ordinal: 9,
                },
                "text-data-document-partition",
                vec![("document", Unsigned(4)), ("ordinal", Unsigned(9))],
                "document names an absent partition",
            ),
            (
                DataRefusal::OccurrenceGap { ordinal: 5 },
                "text-data-occurrence-gap",
                vec![("ordinal", Unsigned(5))],
                "source occurrence order contains a missing document",
            ),
            (
                DataRefusal::OccurrenceDocument { document: 6 },
                "text-data-occurrence-document",
                vec![("document", Unsigned(6))],
                "source occurrence order names an absent document",
            ),
            (
                DataRefusal::DictionaryOccurrenceOrder {
                    begin: 1,
                    end: Some(4),
                    at: 3,
                },
                "text-data-dictionary-occurrence-order",
                vec![
                    ("begin", Unsigned(1)),
                    ("end", Unsigned(4)),
                    ("at", Unsigned(3)),
                ],
                "dictionary occurrence order is incomplete",
            ),
            (
                DataRefusal::DictionaryOrdinal { ordinal: 8 },
                "text-data-dictionary-ordinal",
                vec![("ordinal", Unsigned(8))],
                "source term dictionary contains a missing ordinal",
            ),
            (
                DataRefusal::PartitionDisappeared { partition: 2 },
                "text-data-partition-disappeared",
                vec![("partition", Unsigned(2))],
                "source partition disappeared",
            ),
            (
                DataRefusal::PostingSeek {
                    document: Some(5),
                    target: None,
                },
                "text-data-posting-seek",
                vec![("document", Unsigned(5)), ("target", Field::Absent)],
                "ranked posting seek did not reach its target",
            ),
            (
                DataRefusal::PostingWindow {
                    document: 9,
                    block_end: 3,
                    fields: 2,
                    block: 1,
                    suffix: 2,
                },
                "text-data-posting-window",
                vec![
                    ("document", Unsigned(9)),
                    ("block_end", Unsigned(3)),
                    ("fields", Unsigned(2)),
                    ("block", Unsigned(1)),
                    ("suffix", Unsigned(2)),
                ],
                "ranked posting window has malformed bounds",
            ),
            (
                IndexInvariant::SurfaceMembership.into(),
                "text-data-invariant",
                vec![("invariant", Code("surface-membership"))],
                "a removed surface document membership is absent",
            ),
            (
                DataRefusal::CursorHead {
                    document: 4,
                    ordinal: 2,
                },
                "text-data-cursor-head",
                vec![("document", Unsigned(4)), ("ordinal", Unsigned(2))],
                "ranked cursor head is absent",
            ),
            (
                DataRefusal::ConflictingAnalyses { identity: expected },
                "text-data-conflicting-analyses",
                vec![("identity", Bytes(&expected))],
                "one source identity names conflicting analyses",
            ),
            (
                DataRefusal::SurfaceTermIdentifiers {
                    terms: 5_000_000_000,
                },
                "text-data-surface-term-identifiers",
                vec![("terms", Unsigned(5_000_000_000))],
                "surface index exceeds u32 distinct-term identifiers",
            ),
            (
                DataRefusal::TermOrdinals {
                    terms: 5_000_000_000,
                },
                "text-data-term-ordinals",
                vec![("terms", Unsigned(5_000_000_000))],
                "term dictionary exceeds the u32 ordinal space",
            ),
            (
                DataRefusal::DocumentTokenPositions { position: u32::MAX },
                "text-data-document-token-positions",
                vec![("position", Unsigned(u128::from(u32::MAX)))],
                "document exceeds the u32 token position space",
            ),
            (
                DataRefusal::PartitionPopulation {
                    before: 0,
                    amount: 1,
                    added: false,
                },
                "text-data-partition-population",
                vec![
                    ("before", Unsigned(0)),
                    ("amount", Unsigned(1)),
                    ("added", Boolean(false)),
                ],
                "partition population or token count is inconsistent",
            ),
            (
                DataRefusal::PartitionFieldShape {
                    expected: 2,
                    actual: 3,
                },
                "text-data-partition-field-shape",
                vec![("expected", Unsigned(2)), ("actual", Unsigned(3))],
                "partition field shape is inconsistent",
            ),
            (
                DataRefusal::PartitionFieldTotal {
                    before: 1,
                    amount: WIDE,
                    added: false,
                },
                "text-data-partition-field-total",
                vec![
                    ("before", Unsigned(1)),
                    ("amount", Unsigned(WIDE)),
                    ("added", Boolean(false)),
                ],
                "partition field token total is inconsistent",
            ),
            (
                DataRefusal::SubjectPartition { document: 6 },
                "text-data-subject-partition",
                vec![("document", Unsigned(6))],
                "source subject index names an absent document partition",
            ),
            (
                DataRefusal::DictionaryPartition { document: 7 },
                "text-data-dictionary-partition",
                vec![("document", Unsigned(7))],
                "dictionary document has no partition",
            ),
            (
                DataRefusal::CursorHeadChanged {
                    expected: 1,
                    read: 2,
                },
                "text-data-cursor-head-changed",
                vec![("expected", Unsigned(1)), ("read", Unsigned(2))],
                "ranked cursor head changed within its snapshot",
            ),
            (
                DataRefusal::CursorAdvance {
                    prior: 3,
                    current: 2,
                },
                "text-data-cursor-advance",
                vec![("prior", Unsigned(3)), ("current", Unsigned(2))],
                "ranked posting cursor did not advance past its head",
            ),
            (
                DataRefusal::PostingFrequencyOverflow {
                    total: u64::MAX,
                    count: 1,
                },
                "text-data-posting-frequency-overflow",
                vec![
                    ("total", Unsigned(u128::from(u64::MAX))),
                    ("count", Unsigned(1)),
                ],
                "source posting frequency overflow",
            ),
        ];
        let mut seen = [false; VARIANTS];
        for (refusal, code, fields, message) in &cases {
            seen[ordinal(refusal)] = true;
            let captured = Capture::read(refusal);
            assert_eq!(captured.code, *code);
            for (name, value) in fields {
                assert_eq!(field(captured.field(name)), *value, "{code}.{name}");
            }
            assert!(refusal.to_string().contains(message), "{code}: {refusal}");
        }
        assert!(seen.iter().all(|seen| *seen), "every variant has a case");

        // The empty-source refusal reports each nonzero ordinal and count.
        let (empty, ..) = cases
            .iter()
            .find(|case| case.1 == "text-data-empty-source-coverage")
            .expect("the empty-source case");
        let empty = Capture::read(empty);
        let lists: Vec<_> = empty
            .events
            .iter()
            .filter_map(|event| match event {
                Event::BeginList(name, length) => Some((*name, *length)),
                _ => None,
            })
            .collect();
        assert_eq!(lists, [(Some("ordinals"), 1), (Some("counts"), 1)]);
        let entries: Vec<_> = empty
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Value(None, ErrorValue::Unsigned(value)) => Some(*value),
                _ => None,
            })
            .collect();
        assert_eq!(entries, [1, WIDE]);

        // The predicate list arrives as RDF terms, not as their Debug text.
        let (uncovered, ..) = cases
            .iter()
            .find(|case| case.1 == "text-data-uncovered-predicates")
            .expect("the uncovered-predicates case");
        let predicates = Capture::read(uncovered).records("predicates");
        assert_eq!(predicates.len(), 1);

        // Lists keep their length and their entries' original order.
        let (lengths, ..) = cases
            .iter()
            .find(|case| case.1 == "text-data-field-lengths-disagree")
            .expect("the field-lengths case");
        let lengths = Capture::read(lengths);
        // Both lists keep their names, lengths, entries and order.
        let lists: Vec<_> = lengths
            .events
            .iter()
            .filter_map(|event| match event {
                Event::BeginList(name, length) => Some((*name, *length)),
                _ => None,
            })
            .collect();
        assert_eq!(lists, [(Some("first"), 2), (Some("found"), 2)]);
        let entries: Vec<_> = lengths
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Value(None, ErrorValue::Unsigned(value)) => Some(*value),
                _ => None,
            })
            .collect();
        assert_eq!(entries, [3, u128::from(u64::MAX), 3, 4]);
    }

    /// Each retained-structure invariant has its own stable code and message.
    #[test]
    fn every_index_invariant_has_a_distinct_code() {
        let mut codes: Vec<_> = IndexInvariant::ALL
            .iter()
            .map(|value| value.code())
            .collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), IndexInvariant::ALL.len());
        for invariant in IndexInvariant::ALL {
            let refusal = DataRefusal::Invariant(*invariant);
            let captured = Capture::read(&refusal);
            assert_eq!(captured.code, "text-data-invariant");
            assert_eq!(
                field(captured.field("invariant")),
                Field::Code(invariant.code())
            );
        }
    }
}
